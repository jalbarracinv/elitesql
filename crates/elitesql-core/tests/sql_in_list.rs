//! S06 (plan 2026-12-13): `id IN (...)` uses point lookups.
//!
//! The planner only knew `col = value`, so the ORM-style `WHERE id IN (...)`
//! scanned the whole table and compared every row against every list value.

mod common;

use common::scale;
use elitesql_core::{Db, QueryOutput, Value};
use rusqlite::Connection;

fn rows(output: QueryOutput) -> Vec<Vec<Value>> {
    match output {
        QueryOutput::Rows { rows, .. } => rows,
        other => panic!("{other:?}"),
    }
}

fn plan(db: &Db, sql: &str) -> String {
    rows(db.query(&format!("EXPLAIN {sql}")).unwrap())
        .into_iter()
        .flatten()
        .map(|value| match value {
            Value::Text(text) => text,
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn seeded(rows_count: usize) -> (tempfile::TempDir, Db) {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create(dir.path().join("in.esql")).unwrap();
    db.query("CREATE TABLE docs (n int64, tag text)").unwrap();
    let mut txn = db.begin();
    for i in 0..rows_count {
        txn.query(&format!(
            "INSERT INTO docs (id, n, tag) VALUES ('d{i:06}', {i}, 't{}')",
            i % 4
        ))
        .unwrap();
    }
    txn.commit().unwrap();
    (dir, db)
}

#[test]
fn id_in_list_plans_point_lookups() {
    let (_dir, db) = seeded(100);
    let explain = plan(
        &db,
        "SELECT n FROM docs WHERE id IN ('d000003', 'd000050', 'zz')",
    );
    assert!(
        explain.contains("POINT LOOKUPS docs.id IN (3 ids)"),
        "{explain}"
    );
    let negated = plan(&db, "SELECT n FROM docs WHERE id NOT IN ('d000003')");
    assert!(negated.contains("SCAN"), "{negated}");
}

#[test]
fn id_in_list_returns_exactly_the_listed_rows_on_every_path() {
    let (_dir, db) = seeded(scale(2_000, 200_000));
    let wanted = [
        "d000007", "d000003", "d000007", "missing", "d001999", "d000500",
    ];
    let list = wanted
        .iter()
        .map(|id| format!("'{id}'"))
        .collect::<Vec<_>>()
        .join(", ");

    let selected = rows(
        db.query(&format!(
            "SELECT n FROM docs WHERE id IN ({list}) ORDER BY n"
        ))
        .unwrap(),
    );
    assert_eq!(
        selected,
        vec![
            vec![Value::Int64(3)],
            vec![Value::Int64(7)],
            vec![Value::Int64(500)],
            vec![Value::Int64(1999)],
        ]
    );
    // With a residual predicate, LIMIT and a streaming cursor.
    let filtered = rows(
        db.query(&format!(
            "SELECT n FROM docs WHERE id IN ({list}) AND tag = 't3' LIMIT 5"
        ))
        .unwrap(),
    );
    assert_eq!(
        filtered,
        vec![
            vec![Value::Int64(3)],
            vec![Value::Int64(7)],
            vec![Value::Int64(1999)]
        ]
    );
    let cursor = db
        .query_cursor(&format!("SELECT n FROM docs WHERE id IN ({list})"))
        .unwrap();
    let mut streamed = Vec::new();
    for row in cursor {
        streamed.push(row.unwrap());
    }
    assert_eq!(streamed.len(), 4);

    // Writes use the same driver.
    let QueryOutput::Affected(updated) = db
        .query(&format!("UPDATE docs SET tag = 'x' WHERE id IN ({list})"))
        .unwrap()
    else {
        panic!("affected expected")
    };
    assert_eq!(updated, 4);
    let mut txn = db.begin();
    let QueryOutput::Affected(deleted) = txn
        .query(&format!("DELETE FROM docs WHERE id IN ({list})"))
        .unwrap()
    else {
        panic!("affected expected")
    };
    assert_eq!(deleted, 4);
    txn.commit().unwrap();
    assert!(rows(
        db.query(&format!("SELECT n FROM docs WHERE id IN ({list})"))
            .unwrap()
    )
    .is_empty());
}

#[test]
fn identity_keys_in_list() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create(dir.path().join("identity.esql")).unwrap();
    db.query("CREATE TABLE users (id int AUTO_INCREMENT PRIMARY KEY, name text)")
        .unwrap();
    for i in 0..50 {
        db.query(&format!("INSERT INTO users (name) VALUES ('u{i}')"))
            .unwrap();
    }
    let sql = "SELECT name FROM users WHERE id IN (3, 1, 3, -5, 0, 999) ORDER BY id";
    assert!(plan(&db, sql).contains("POINT LOOKUPS users.id IN (3 ids)"));
    assert_eq!(
        rows(db.query(sql).unwrap()),
        vec![
            vec![Value::Text("u0".into())],
            vec![Value::Text("u2".into())]
        ]
    );
}

/// A list value of another type must answer exactly what row-by-row
/// evaluation answers: `5.0` equals identity 5 (as `id = 5.0` does), and an
/// incomparable value is the same error as on a scan, never silently ignored.
#[test]
fn id_in_list_with_other_types_keeps_row_by_row_semantics() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create(dir.path().join("mixed.esql")).unwrap();
    db.query("CREATE TABLE users (id int AUTO_INCREMENT PRIMARY KEY, name text)")
        .unwrap();
    for i in 0..10 {
        db.query(&format!("INSERT INTO users (name) VALUES ('u{i}')"))
            .unwrap();
    }
    let float = "SELECT name FROM users WHERE id IN (5.0)";
    assert_eq!(
        rows(db.query(float).unwrap()),
        rows(db.query("SELECT name FROM users WHERE id = 5.0").unwrap()),
    );
    assert_eq!(
        rows(db.query(float).unwrap()),
        vec![vec![Value::Text("u4".into())]]
    );
    assert!(db
        .query("SELECT name FROM users WHERE id IN (1, 'x')")
        .is_err());
    // NULL never matches and keeps the point lookups.
    let with_null = "SELECT name FROM users WHERE id IN (2, NULL)";
    assert!(plan(&db, with_null).contains("POINT LOOKUPS users.id IN (1 ids)"));
    assert_eq!(
        rows(db.query(with_null).unwrap()),
        vec![vec![Value::Text("u1".into())]]
    );

    let (_dir, docs) = seeded(10);
    assert!(docs
        .query("SELECT n FROM docs WHERE id IN ('d000001', 7)")
        .is_err());
}

#[test]
fn id_in_list_matches_sqlite() {
    let (_dir, db) = seeded(300);
    let sqlite = Connection::open_in_memory().unwrap();
    sqlite
        .execute("CREATE TABLE docs (id TEXT, n INTEGER, tag TEXT)", [])
        .unwrap();
    for i in 0..300 {
        sqlite
            .execute(
                &format!(
                    "INSERT INTO docs (id, n, tag) VALUES ('d{i:06}', {i}, 't{}')",
                    i % 4
                ),
                [],
            )
            .unwrap();
    }
    let mut seed = 7u64;
    for _ in 0..30 {
        let mut values = Vec::new();
        for _ in 0..(1 + seed % 40) {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            match (seed >> 33) % 10 {
                0 => values.push("NULL".to_owned()),
                1 => values.push("'nope'".to_owned()),
                _ => values.push(format!("'d{:06}'", (seed >> 40) % 320)),
            }
        }
        let sql = format!(
            "SELECT n FROM docs WHERE id IN ({}) AND n >= 10 ORDER BY n",
            values.join(", ")
        );
        let expected: Vec<i64> = sqlite
            .prepare(&sql)
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let ours: Vec<i64> = rows(db.query(&sql).unwrap())
            .into_iter()
            .map(|row| match row[0] {
                Value::Int64(n) => n,
                ref other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(ours, expected, "{sql}");
    }
}
