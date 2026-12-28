//! `date_trunc('unit', column [, 'offset'])` in SELECT and GROUP BY.

use elitesql_core::{Db, DbOptions, MemoryOptions, QueryOutput, Value};
use tempfile::TempDir;

fn rows(db: &Db, sql: &str) -> Vec<Vec<Value>> {
    match db.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}")) {
        QueryOutput::Rows { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

fn at(text: &str) -> Value {
    Value::parse_timestamp(text).unwrap()
}

fn error(db: &Db, sql: &str) -> String {
    match db.query(sql) {
        Err(e) => e.to_string(),
        Ok(out) => panic!("{sql} should fail, got {out:?}"),
    }
}

fn seeded() -> (TempDir, Db) {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create(dir.path().join("t.esql")).unwrap();
    db.query("CREATE TABLE brands (name text, code int64)")
        .unwrap();
    db.query("CREATE TABLE m (brand int64, at timestamp, day date, tone int64)")
        .unwrap();
    db.query("INSERT INTO brands (name, code) VALUES ('uno', 1), ('dos', 2)")
        .unwrap();
    db.query(
        "INSERT INTO m (brand, at, day, tone) VALUES \
         (1, '2026-01-31 23:59:59.999999', '2026-01-31', 1), \
         (1, '2026-02-01 00:00:00', '2026-02-01', -1), \
         (1, '2026-02-01 04:59:59', '2026-02-01', -1), \
         (1, '2026-02-01 05:00:00', '2026-02-01', 0), \
         (2, '2026-12-31 12:30:00', '2026-12-31', 1), \
         (2, NULL, NULL, 1)",
    )
    .unwrap();
    (dir, db)
}

#[test]
fn groups_by_month_in_utc_and_with_an_offset() {
    let (_d, db) = seeded();
    let n = Value::Int64;
    let utc = "SELECT date_trunc('month', at) AS month, COUNT(*) AS n FROM m GROUP BY month ORDER BY month";
    let got = rows(&db, utc);
    let mut want = vec![
        vec![at("2026-01-01"), n(1)],
        vec![at("2026-02-01"), n(3)],
        vec![at("2026-12-01"), n(1)],
    ];
    assert_eq!(
        got.iter()
            .filter(|r| !r[0].is_null())
            .cloned()
            .collect::<Vec<_>>(),
        want
    );
    assert_eq!(
        got.iter().filter(|r| r[0].is_null()).count(),
        1,
        "NULLs group together"
    );

    // In Lima, February starts at 05:00 UTC: two rows go back to January.
    let lima = "SELECT date_trunc('month', at, '-05:00') AS month, COUNT(*) FROM m \
                WHERE at IS NOT NULL GROUP BY date_trunc('month', at, '-05:00') ORDER BY month";
    want = vec![
        vec![at("2026-01-01 05:00:00"), n(3)],
        vec![at("2026-02-01 05:00:00"), n(1)],
        vec![at("2026-12-01 05:00:00"), n(1)],
    ];
    assert_eq!(rows(&db, lima), want);
}

#[test]
fn every_unit_finds_the_start_of_its_bucket() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create(dir.path().join("u.esql")).unwrap();
    db.query("CREATE TABLE t (at timestamp)").unwrap();
    for (value, unit, offset, want) in [
        (
            "2026-08-16 13:45:59.5",
            "minute",
            None,
            "2026-08-16 13:45:00",
        ),
        ("2026-08-16 13:45:59.5", "HOUR", None, "2026-08-16 13:00:00"),
        (
            "2026-08-16 13:45:59.5",
            "hour",
            Some("+05:30"),
            "2026-08-16 13:30:00",
        ),
        ("2026-08-16 13:45:59.5", "day", None, "2026-08-16"),
        (
            "2026-08-16 03:00:00",
            "day",
            Some("-05"),
            "2026-08-15 05:00:00",
        ),
        // 2026-08-16 is a Sunday: its week began on Monday the 10th.
        ("2026-08-16 23:59:59", "week", None, "2026-08-10"),
        ("2026-08-17 00:00:00", "week", None, "2026-08-17"),
        (
            "2026-08-17 04:59:59",
            "week",
            Some("-05:00"),
            "2026-08-10 05:00:00",
        ),
        ("2027-01-01 10:00:00", "week", None, "2026-12-28"),
        ("2026-08-16 13:45:59", "quarter", None, "2026-07-01"),
        ("2026-12-31 23:59:59", "quarter", None, "2026-10-01"),
        ("2024-02-29 12:00:00", "month", Some("UTC"), "2024-02-01"),
        ("2024-02-29 12:00:00", "year", None, "2024-01-01"),
        // Before the epoch, truncation still goes back in time.
        ("1969-12-31 23:59:59", "hour", None, "1969-12-31 23:00:00"),
        ("1969-12-31 23:59:59", "day", None, "1969-12-31"),
        ("1969-12-31 23:59:59", "week", None, "1969-12-29"),
        ("1969-12-31 23:59:59", "year", None, "1969-01-01"),
    ] {
        db.query("DELETE FROM t").unwrap();
        db.query(&format!("INSERT INTO t (at) VALUES ('{value}')"))
            .unwrap();
        let offset = offset.map(|o| format!(", '{o}'")).unwrap_or_default();
        let call = format!("date_trunc('{unit}', at{offset})");
        let got = rows(
            &db,
            &format!("SELECT {call}, COUNT(*) FROM t GROUP BY {call}"),
        );
        assert_eq!(got, vec![vec![at(want), Value::Int64(1)]], "{value} {call}");
    }
}

#[test]
fn groups_with_other_columns_joins_having_and_limit() {
    let (_d, db) = seeded();
    assert_eq!(
        rows(
            &db,
            "SELECT b.name, date_trunc('month', m.at, '-05:00') AS month, COUNT(*) AS n, SUM(m.tone) AS tone \
             FROM m JOIN brands b ON b.code = m.brand WHERE m.at >= '2026-01-01' \
             GROUP BY b.name, month HAVING COUNT(*) > 1 ORDER BY month DESC LIMIT 1"
        ),
        vec![vec![
            Value::Text("uno".into()),
            at("2026-01-01 05:00:00"),
            Value::Int64(3),
            Value::Int64(-1)
        ]]
    );
    // HAVING still names the plain grouped columns.
    assert_eq!(
        rows(
            &db,
            "SELECT brand, date_trunc('year', at) AS y, COUNT(*) FROM m WHERE at IS NOT NULL GROUP BY brand, y HAVING brand = 2"
        ),
        vec![vec![Value::Int64(2), at("2026-01-01"), Value::Int64(1)]]
    );
}

#[test]
fn a_date_column_gives_dates() {
    let (_d, db) = seeded();
    let day = |text| Value::parse_date(text).unwrap();
    assert_eq!(
        rows(&db, "SELECT date_trunc('month', day) AS d, COUNT(*) FROM m WHERE day IS NOT NULL GROUP BY d ORDER BY d"),
        vec![
            vec![day("2026-01-01"), Value::Int64(1)],
            vec![day("2026-02-01"), Value::Int64(3)],
            vec![day("2026-12-01"), Value::Int64(1)],
        ]
    );
    assert!(error(
        &db,
        "SELECT date_trunc('hour', day), COUNT(*) FROM m GROUP BY date_trunc('hour', day)"
    )
    .contains("needs a timestamp"));
    assert!(error(
        &db,
        "SELECT date_trunc('day', day, '-05:00') AS d, COUNT(*) FROM m GROUP BY d"
    )
    .contains("takes no offset"));
}

#[test]
fn group_by_an_alias_and_a_column_wins_over_it() {
    let (_d, db) = seeded();
    assert_eq!(
        rows(
            &db,
            "SELECT brand AS marca, COUNT(*) AS n FROM m GROUP BY marca ORDER BY marca"
        )
        .len(),
        2
    );
    // `at` is a column, so this groups by the raw instant and the call is not grouped.
    assert!(error(
        &db,
        "SELECT date_trunc('month', at) AS at, COUNT(*) FROM m GROUP BY at"
    )
    .contains("date_trunc('month', at) must appear in GROUP BY"));
    assert!(error(&db, "SELECT date_trunc('month', at, '-05:00'), COUNT(*) FROM m GROUP BY date_trunc('month', at)")
        .contains("must appear in GROUP BY"));
    assert!(error(&db, "SELECT COUNT(*) AS n FROM m GROUP BY n").contains("n"));
}

#[test]
fn unsupported_uses_say_what_to_do() {
    let (_d, db) = seeded();
    for (sql, says) in [
        ("SELECT date_trunc('month', at, 'America/Lima') AS x, COUNT(*) FROM m GROUP BY x", "fixed offset"),
        ("SELECT date_trunc('month', at, '-15:00') AS x, COUNT(*) FROM m GROUP BY x", "fixed offset"),
        ("SELECT date_trunc('month', at, '-05:60') AS x, COUNT(*) FROM m GROUP BY x", "fixed offset"),
        ("SELECT date_trunc('month', at, 'é') AS x, COUNT(*) FROM m GROUP BY x", "fixed offset"),
        ("SELECT date_trunc('decade', at) AS x, COUNT(*) FROM m GROUP BY x", "unit 'decade'"),
        ("SELECT date_trunc(month, at) AS x, COUNT(*) FROM m GROUP BY x", "unit as a string"),
        ("SELECT date_trunc('month', tone) AS x, COUNT(*) FROM m GROUP BY x", "timestamp or date column"),
        ("SELECT date_trunc('month', nope) AS x, COUNT(*) FROM m GROUP BY x", "nope"),
        ("SELECT date_trunc('month', at) FROM m", "requires a GROUP BY"),
        ("SELECT brand FROM m WHERE date_trunc('month', at) = '2026-01-01'", "range"),
        ("SELECT COUNT(*) FROM m GROUP BY date_trunc('month', at) ORDER BY date_trunc('month', at)", "alias"),
        ("SELECT COUNT(*) FROM m GROUP BY upper(brand)", "GROUP BY only accepts"),
    ] {
        let got = error(&db, sql);
        assert!(got.contains(says), "{sql}\n  said: {got}");
    }
    let mut txn = db.begin();
    assert!(txn
        .query("SELECT date_trunc('month', at) AS x, COUNT(*) FROM m GROUP BY x")
        .is_err());
}

#[test]
fn explain_names_the_call() {
    let (_d, db) = seeded();
    let plan = format!(
        "{:?}",
        rows(
            &db,
            "EXPLAIN SELECT date_trunc('month', at, '-05:00') AS x, COUNT(*) FROM m GROUP BY x"
        )
    );
    assert!(
        plan.contains("GROUP BY date_trunc('month', m.at, '-05:00')"),
        "{plan}"
    );
}

/// The external sort used past the memory budget must agree with the hash
/// table, and both with a count per range, which is how it was done before.
#[test]
fn spilled_groups_match_hashed_groups_and_range_counts() {
    let load = |options: DbOptions, dir: &TempDir| {
        let db = Db::create_with(dir.path().join("s.esql"), options).unwrap();
        db.query("CREATE TABLE t (at timestamp, pad text)").unwrap();
        let start = match at("2026-01-01") {
            Value::Timestamp(micros) => micros,
            _ => unreachable!(),
        };
        for block in 0..40i64 {
            let values: Vec<String> = (0..500i64)
                .map(|i| {
                    let n = block * 500 + i;
                    format!("({}, 'x{n}')", start + n * 7_919 % 525_600 * 60_000_000)
                })
                .collect();
            db.query(&format!(
                "INSERT INTO t (at, pad) VALUES {}",
                values.join(", ")
            ))
            .unwrap();
        }
        db
    };
    let (big, small) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let roomy = load(DbOptions::default(), &big);
    let tight = load(
        DbOptions {
            memory: MemoryOptions {
                query_working_bytes: 64 * 1024,
                ..MemoryOptions::default()
            },
            ..DbOptions::default()
        },
        &small,
    );
    for unit in ["hour", "day", "month"] {
        let sql = format!(
            "SELECT date_trunc('{unit}', at, '-05:00') AS x, COUNT(*) FROM t GROUP BY x ORDER BY x"
        );
        let got = rows(&roomy, &sql);
        assert_eq!(got, rows(&tight, &sql), "{unit}");
        let total: i64 = got
            .iter()
            .map(|r| match r[1] {
                Value::Int64(n) => n,
                _ => panic!(),
            })
            .sum();
        assert_eq!(total, 20_000);
        for pair in got.windows(2).step_by(97) {
            let (Value::Timestamp(a), Value::Timestamp(b)) = (&pair[0][0], &pair[1][0]) else {
                panic!()
            };
            assert_eq!(
                rows(
                    &roomy,
                    &format!("SELECT COUNT(*) FROM t WHERE at >= {a} AND at < {b}")
                )[0][0],
                pair[0][1]
            );
        }
    }
}
