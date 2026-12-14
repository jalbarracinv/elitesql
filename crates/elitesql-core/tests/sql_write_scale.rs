//! S03 (plan 2026-12-13): UPDATE and DELETE over many rows.
//!
//! Both used to materialize every row of the table (or of a low-cardinality
//! key) before filtering, then charge it to the statement's working memory:
//! a large table either failed with `MemoryLimit` or, past the budget's
//! estimate, simply exhausted memory. They now stream bounded batches.

mod common;

use common::scale;
use elitesql_core::{Db, DbOptions, MemoryOptions, QueryOutput, Value};
use rusqlite::{types::ValueRef, Connection};

fn small_budget_db(dir: &std::path::Path) -> Db {
    Db::create_with(
        dir.join("writes.esql"),
        DbOptions {
            memory: MemoryOptions {
                query_working_bytes: 256 * 1024,
                spill_directory: Some(dir.join("spill")),
                // The test bounds statement working memory, not the size of
                // one transaction: at the large scale a single statement
                // touches 250,000 rows, whose index delta (~136 MB) exceeds
                // the default pool and is refused (correctly) with
                // MemoryLimit. The ingest profile's 192 MiB pool holds it.
                ..MemoryOptions::ingest_performance()
            },
            ..DbOptions::default()
        },
    )
    .unwrap()
}

fn count(db: &Db, sql: &str) -> i64 {
    match db.query(sql).unwrap() {
        QueryOutput::Rows { rows, .. } => match rows[0][0] {
            Value::Int64(n) => n,
            ref other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

fn affected(output: QueryOutput) -> u64 {
    match output {
        QueryOutput::Affected(n) => n,
        other => panic!("{other:?}"),
    }
}

fn fill(db: &Db, rows: usize) {
    db.query("CREATE TABLE events (ts int64 NOT NULL, kind text, payload text)")
        .unwrap();
    db.query("CREATE INDEX ON events (kind)").unwrap();
    let payload = "x".repeat(200);
    let mut txn = db.begin();
    for i in 0..rows {
        txn.query(&format!(
            "INSERT INTO events (ts, kind, payload) VALUES ({i}, 'k{}', '{payload}')",
            i % 3
        ))
        .unwrap();
        if i % 2_000 == 1_999 {
            txn.commit().unwrap();
            txn = db.begin();
        }
    }
    txn.commit().unwrap();
}

#[test]
fn delete_and_update_far_beyond_the_working_budget() {
    let dir = tempfile::tempdir().unwrap();
    let db = small_budget_db(dir.path());
    let rows = scale(20_000, 500_000);
    // ~250 bytes a row: the table is many times the 256 KiB budget.
    fill(&db, rows);
    db.checkpoint().unwrap();

    // Range predicate: no index drives it, so it scans.
    let half = rows / 2;
    let deleted = affected(
        db.query(&format!("DELETE FROM events WHERE ts < {half}"))
            .unwrap(),
    );
    assert_eq!(deleted as usize, half);
    assert_eq!(
        count(&db, "SELECT count(*) FROM events") as usize,
        rows - half
    );

    // Low-cardinality equality: the index matches a third of the table.
    let updated = affected(
        db.query("UPDATE events SET payload = 'y' WHERE kind = 'k1'")
            .unwrap(),
    );
    assert_eq!(
        updated as i64,
        count(&db, "SELECT count(*) FROM events WHERE kind = 'k1'")
    );
    assert_eq!(
        count(&db, "SELECT count(*) FROM events WHERE payload = 'y'"),
        updated as i64
    );
    // Arithmetic over every remaining row.
    let all = affected(db.query("UPDATE events SET ts = ts + 1").unwrap());
    assert_eq!(all as usize, rows - half);
    assert_eq!(
        count(&db, "SELECT count(*) FROM events WHERE ts <= 0"),
        0,
        "every row was shifted exactly once"
    );
}

fn sqlite_rows(sqlite: &Connection, sql: &str) -> Vec<Vec<Value>> {
    let mut statement = sqlite.prepare(sql).unwrap();
    let columns = statement.column_count();
    statement
        .query_map([], |row| {
            Ok((0..columns)
                .map(|column| match row.get_ref(column).unwrap() {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(n) => Value::Int64(n),
                    ValueRef::Text(text) => Value::Text(String::from_utf8_lossy(text).into()),
                    other => panic!("unexpected fixture type {other:?}"),
                })
                .collect())
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Random UPDATE and DELETE statements agree with SQLite, under a budget
/// small enough that every statement spans many batches.
#[test]
fn random_updates_and_deletes_match_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let db = small_budget_db(dir.path());
    let sqlite = Connection::open_in_memory().unwrap();
    let create = "CREATE TABLE t (n int64 NOT NULL, g int64, label text)";
    db.query(create).unwrap();
    db.query("CREATE INDEX ON t (g)").unwrap();
    sqlite
        .execute(
            "CREATE TABLE t (n INTEGER NOT NULL, g INTEGER, label TEXT)",
            [],
        )
        .unwrap();
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = move |bound: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % bound
    };
    let rows = scale(3_000, 50_000);
    let mut txn = db.begin();
    for i in 0..rows {
        let g = next(7);
        let sql = format!(
            "INSERT INTO t (n, g, label) VALUES ({i}, {g}, 'l{}')",
            i % 11
        );
        txn.query(&sql).unwrap();
        sqlite.execute(&sql, []).unwrap();
    }
    txn.commit().unwrap();

    for step in 0..40 {
        let sql = match next(5) {
            0 => format!("DELETE FROM t WHERE g = {}", next(7)),
            1 => format!(
                "DELETE FROM t WHERE n > {} AND n < {}",
                next(rows as u64),
                next(rows as u64)
            ),
            2 => format!("UPDATE t SET n = n + {} WHERE g = {}", next(5) + 1, next(7)),
            3 => format!(
                "UPDATE t SET label = 'u{step}' WHERE n < {}",
                next(rows as u64)
            ),
            _ => format!("UPDATE t SET g = {} WHERE label = 'l{}'", next(7), next(11)),
        };
        db.query(&sql).unwrap();
        sqlite.execute(&sql, []).unwrap();
        let check = "SELECT n, g, label FROM t ORDER BY n, g, label";
        let QueryOutput::Rows { rows: ours, .. } = db.query(check).unwrap() else {
            panic!("rows expected");
        };
        assert_eq!(
            ours,
            sqlite_rows(&sqlite, check),
            "after step {step}: {sql}"
        );
    }
}

/// S03. A join on a skewed key produces rows quadratically; its probe loops
/// had no deadline check, so a statement deadline could not stop it.
#[test]
fn a_skewed_join_honours_the_statement_deadline() {
    use elitesql_core::{Error, QueryControl};
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    let db = small_budget_db(dir.path());
    db.query("CREATE TABLE a (k int64)").unwrap();
    db.query("CREATE TABLE b (k int64)").unwrap();
    for table in ["a", "b"] {
        let mut txn = db.begin();
        for _ in 0..3_000 {
            txn.query(&format!("INSERT INTO {table} (k) VALUES (1)"))
                .unwrap();
        }
        txn.commit().unwrap();
    }
    let control = QueryControl::with_timeout(Duration::from_millis(100)).unwrap();
    let started = Instant::now();
    let result = control.run(|| db.query("SELECT count(*) FROM a JOIN b ON a.k = b.k"));
    assert!(
        matches!(result, Err(Error::QueryInterrupted(_))),
        "{:?}",
        result.map(|_| "completed")
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "the deadline was noticed only after {:?}",
        started.elapsed()
    );
    assert_eq!(db.global_memory_stats().query_in_use_bytes, 0);
}

/// S03. An interrupted DELETE publishes nothing.
#[test]
fn an_interrupted_delete_deletes_nothing() {
    use elitesql_core::{Error, QueryControl};
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let db = small_budget_db(dir.path());
    fill(&db, 5_000);
    let control = QueryControl::with_timeout(Duration::ZERO).unwrap();
    let result = control.run(|| db.query("DELETE FROM events WHERE ts >= 0"));
    assert!(
        matches!(result, Err(Error::QueryInterrupted(_))),
        "{result:?}"
    );
    assert_eq!(count(&db, "SELECT count(*) FROM events"), 5_000);
}
