//! What a whole-table read hands to a query: the implicit id only when it is
//! named, dates in the filter written as text, and an equality without an
//! index. Each answer is checked against a second way of asking for it.

use elitesql_core::{Db, QueryOutput, Value};
use tempfile::TempDir;

fn rows(db: &Db, sql: &str) -> Vec<Vec<Value>> {
    match db.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}")) {
        QueryOutput::Rows { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

/// 300 rows of a table without a declared key; the first 100 were written
/// before its last column existed.
fn seeded() -> (TempDir, Db) {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create(dir.path().join("s.esql")).unwrap();
    db.query("CREATE TABLE t (k int64, at timestamp, day date, hour time, who text)")
        .unwrap();
    let insert = |from: i64, to: i64, extra: bool| {
        let list: Vec<String> = (from..to)
            .map(|n| {
                format!(
                    "({}, '2026-03-{:02} {:02}:00:00', '2026-03-{:02}', '{:02}:30:00', 'w{}'{})",
                    n % 7,
                    n % 28 + 1,
                    n % 24,
                    n % 28 + 1,
                    n % 24,
                    n % 11,
                    if extra { ", 5" } else { "" }
                )
            })
            .collect();
        let columns = if extra { ", late" } else { "" };
        db.query(&format!(
            "INSERT INTO t (k, at, day, hour, who{columns}) VALUES {}",
            list.join(", ")
        ))
        .unwrap();
    };
    insert(0, 100, false);
    db.query("ALTER TABLE t ADD COLUMN late int64").unwrap();
    insert(100, 300, true);
    (dir, db)
}

#[test]
fn the_implicit_id_is_there_whenever_it_is_named() {
    let (_d, db) = seeded();
    for round in 0..2 {
        let all = rows(&db, "SELECT id, k, late FROM t");
        assert_eq!(all.len(), 300);
        assert!(all
            .iter()
            .all(|row| matches!(&row[0], Value::Text(id) if id.len() == 26)));
        assert_eq!(all.iter().filter(|row| row[2].is_null()).count(), 100);
        let star = rows(&db, "SELECT * FROM t WHERE k = 3");
        assert!(star.iter().all(|row| row.len() == 7));

        let n = |sql: &str| rows(&db, sql)[0][0].clone();
        assert_eq!(
            n("SELECT COUNT(DISTINCT id) AS n FROM t"),
            Value::Int64(300)
        );
        assert_eq!(
            n("SELECT COUNT(id) AS n FROM t WHERE k = 3"),
            Value::Int64(43)
        );
        assert_eq!(
            rows(&db, "SELECT id, COUNT(*) AS n FROM t GROUP BY id").len(),
            300
        );
        let Value::Text(middle) = &all[150][0] else {
            unreachable!()
        };
        let after = all
            .iter()
            .filter(|row| matches!(&row[0], Value::Text(id) if id > middle))
            .count();
        assert_eq!(
            n(&format!(
                "SELECT COUNT(*) AS n FROM t WHERE id > '{middle}'"
            )),
            Value::Int64(after as i64)
        );
        if round == 0 {
            db.checkpoint().unwrap();
        }
    }
}

#[test]
fn an_equality_without_an_index_counts_what_an_index_finds() {
    let (_d, db) = seeded();
    let queries = [
        "SELECT COUNT(*) AS n FROM t WHERE k = 3",
        "SELECT who, COUNT(*) AS n, SUM(late) AS s, MIN(at) AS a FROM t WHERE k = 3 GROUP BY who ORDER BY who",
        "SELECT COUNT(DISTINCT who) AS n FROM t WHERE k = 3 AND at >= '2026-03-10'",
        "SELECT COUNT(*) AS n FROM t WHERE k = 99",
        "SELECT COUNT(*) AS n FROM t WHERE k = NULL",
        "SELECT COUNT(*) AS n FROM t WHERE late = 5 AND k = 2",
        "SELECT COUNT(*) AS n FROM t WHERE who = 'w4' AND late = 5",
    ];
    let scanned: Vec<_> = queries.iter().map(|sql| rows(&db, sql)).collect();
    for column in ["k", "late", "who"] {
        db.query(&format!("CREATE INDEX ON t ({column})")).unwrap();
    }
    for (sql, scanned) in queries.iter().zip(scanned) {
        assert_eq!(rows(&db, sql), scanned, "{sql}");
    }
}

#[test]
fn dates_written_as_text_filter_like_typed_values() {
    let (_d, db) = seeded();
    let typed = |sql: &str, params: &[Value]| match db.query_params(sql, params).unwrap() {
        QueryOutput::Rows { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
    };
    let (at, day, hour) = (
        Value::parse_timestamp("2026-03-10 05:00:00").unwrap(),
        Value::parse_date("2026-03-10").unwrap(),
        Value::parse_time("05:30:00").unwrap(),
    );
    for shape in [
        "{c} >= ?",
        "{c} < ?",
        "? <= {c}",
        "{c} = ?",
        "{c} <> ?",
        "NOT ({c} < ?)",
        "({c} < ? OR k = 1)",
        "{c} IN (?)",
        "{c} NOT IN (?)",
    ] {
        for (column, text, value) in [
            ("at", "'2026-03-10 05:00:00'", &at),
            ("at", "'2026-03-10T05:00:00Z'", &at),
            ("day", "'2026-03-10'", &day),
            ("hour", "'05:30:00'", &hour),
        ] {
            for select in ["SELECT COUNT(*) AS n FROM t", "SELECT k, who, at FROM t"] {
                let sql = format!("{select} WHERE {}", shape.replace("{c}", column));
                assert_eq!(
                    rows(&db, &sql.replace('?', text)),
                    typed(&sql, std::slice::from_ref(value)),
                    "{sql} with {text}"
                );
            }
        }
    }
    // A text that is not a date is an error, not an empty answer.
    for sql in [
        "SELECT COUNT(*) AS n FROM t WHERE at >= 'ayer'",
        "SELECT COUNT(*) AS n FROM t WHERE day = '2026-02-30'",
        "SELECT k FROM t WHERE hour IN ('25:00:00')",
    ] {
        assert!(db.query(sql).is_err(), "{sql}");
    }
}
