//! Ranges on an indexed column. Every statement runs against two tables with
//! the same rows, one indexed and one not: both must always agree, whatever
//! access path the planner took.

use elitesql_core::{Db, DbOptions, MemoryOptions, QueryOutput, Value};
use tempfile::TempDir;

const ROWS: i64 = 3_000;
const COLUMNS: &str =
    "id int64 AUTO_INCREMENT PRIMARY KEY, n int64, at timestamp, day date, hour time, g int64, \
     name text, x float64";

struct Rng(u64);

impl Rng {
    fn below(&mut self, limit: i64) -> i64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as i64
    }
}

fn run(db: &Db, sql: &str) -> QueryOutput {
    db.query(sql).unwrap_or_else(|e| panic!("{e}: {sql:.300}"))
}

fn rows(db: &Db, sql: &str) -> Vec<Vec<Value>> {
    match run(db, sql) {
        QueryOutput::Rows { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

fn plan(db: &Db, sql: &str) -> String {
    rows(db, &format!("EXPLAIN {sql}"))
        .into_iter()
        .map(|row| match &row[0] {
            Value::Text(line) => format!("{line}\n"),
            other => panic!("expected text, got {other:?}"),
        })
        .collect()
}

/// `{t}` names the table; returns how many rows both gave.
fn same(db: &Db, sql: &str) -> usize {
    let fast = rows(db, &sql.replace("{t}", "fast"));
    let slow = rows(db, &sql.replace("{t}", "slow"));
    assert_eq!(
        fast,
        slow,
        "{sql}\n{}",
        plan(db, &sql.replace("{t}", "fast"))
    );
    fast.len()
}

fn both(db: &Db, sql: &str) {
    let fast = format!("{:?}", run(db, &sql.replace("{t}", "fast")));
    let slow = format!("{:?}", run(db, &sql.replace("{t}", "slow")));
    assert_eq!(fast, slow, "{sql}");
}

/// A moment of 2026 out of 0..10_000, as the literal of each column.
fn literal(column: &str, k: i64) -> String {
    match column {
        "n" => (k - 5_000).to_string(),
        "at" => format!(
            "'2026-{:02}-{:02} {:02}:{:02}:00'",
            k / 840 + 1,
            k / 30 % 28 + 1,
            k % 24,
            k % 60
        ),
        "day" => format!("'2026-{:02}-{:02}'", k / 840 + 1, k / 30 % 28 + 1),
        "hour" => format!("'{:02}:{:02}:{:02}'", k / 420, k / 7 % 60, k % 60),
        _ => unreachable!(),
    }
}

fn values(rng: &mut Rng, id: i64) -> String {
    let mut cell = |column: &str| match rng.below(12) {
        0 => "NULL".to_string(),
        _ => literal(column, rng.below(10_000)),
    };
    let (n, at, day, hour) = (cell("n"), cell("at"), cell("day"), cell("hour"));
    format!(
        "({id}, {n}, {at}, {day}, {hour}, {}, 'name{}', {}.5)",
        rng.below(5),
        rng.below(40),
        rng.below(100)
    )
}

fn insert(db: &Db, rng: &mut Rng, ids: std::ops::Range<i64>) {
    let ids: Vec<i64> = ids.collect();
    for chunk in ids.chunks(500) {
        let list: Vec<String> = chunk.iter().map(|id| values(rng, *id)).collect();
        both(
            db,
            &format!(
                "INSERT INTO {{t}} (id, n, at, day, hour, g, name, x) VALUES {}",
                list.join(", ")
            ),
        );
    }
}

fn seeded_with(opts: DbOptions, rng: &mut Rng) -> (TempDir, Db) {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create_with(dir.path().join("r.esql"), opts).unwrap();
    for table in ["fast", "slow"] {
        run(&db, &format!("CREATE TABLE {table} ({COLUMNS})"));
    }
    for column in ["n", "at", "day", "hour", "g"] {
        run(&db, &format!("CREATE INDEX ON fast ({column})"));
    }
    insert(&db, rng, 1..ROWS + 1);
    (dir, db)
}

fn seeded(rng: &mut Rng) -> (TempDir, Db) {
    seeded_with(DbOptions::default(), rng)
}

/// A random condition with at least one range on an indexed column.
fn condition(rng: &mut Rng) -> String {
    let column = ["n", "at", "day", "hour"][rng.below(4) as usize];
    let width = [0, 5, 60, 600, 2_400, 9_000][rng.below(6) as usize];
    let from = rng.below(10_000 - width);
    let (lo, hi) = (literal(column, from), literal(column, from + width));
    let ge = [">", ">="][rng.below(2) as usize];
    let lt = ["<", "<="][rng.below(2) as usize];
    let mut out = match rng.below(7) {
        0 => format!("{column} {ge} {hi}"),
        1 => format!("{column} {lt} {lo}"),
        2 => format!("{lo} {lt} {column} AND {hi} {ge} {column}"),
        3 => format!("{column} {ge} {hi} AND {column} {lt} {lo}"),
        _ => format!("{column} {ge} {lo} AND {column} {lt} {hi}"),
    };
    match rng.below(8) {
        0 => out += &format!(" AND g = {}", rng.below(6)),
        1 => out += " AND name <> 'name3'",
        2 => out += " AND g IN (1, 3)",
        3 => out += &format!(" AND n > {}", rng.below(4_000) - 5_000),
        4 => out += " AND (g = 1 OR x > 50)",
        _ => {}
    }
    out
}

fn compare(db: &Db, rng: &mut Rng, times: usize) {
    for _ in 0..times {
        let c = condition(rng);
        same(db, &format!("SELECT * FROM {{t}} WHERE {c}"));
        same(
            db,
            &format!("SELECT COUNT(*) AS c, SUM(n) AS s, MIN(at) AS m FROM {{t}} WHERE {c}"),
        );
        same(
            db,
            &format!(
                "SELECT g, COUNT(*) AS c, COUNT(DISTINCT name) AS d FROM {{t}} WHERE {c} \
                 GROUP BY g ORDER BY g"
            ),
        );
        same(
            db,
            &format!("SELECT id, name FROM {{t}} WHERE {c} ORDER BY x DESC, id LIMIT 7 OFFSET 3"),
        );
        same(db, &format!("SELECT id FROM {{t}} WHERE {c} LIMIT 5"));
        same(
            db,
            &format!("SELECT id, at FROM {{t}} WHERE {c} ORDER BY at, id LIMIT 9"),
        );
        same(
            db,
            &format!(
                "SELECT a.id, b.id AS other FROM {{t}} a JOIN {{t}} b ON a.id = b.g \
                 WHERE {} ORDER BY a.id, b.id LIMIT 50",
                // Every column named, so the range lands on the joined side.
                c.replace("(g", "(b.g")
                    .split(' ')
                    .map(|word| match word {
                        "n" | "at" | "day" | "hour" | "g" | "name" | "x" => format!("b.{word}"),
                        _ => word.to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
        );
    }
}

#[test]
fn a_narrow_range_uses_the_index_and_a_wide_one_scans() {
    let mut rng = Rng(11);
    let (_d, db) = seeded(&mut rng);
    for column in ["n", "at", "day", "hour"] {
        let (a, b, z) = (
            literal(column, 4_000),
            literal(column, 4_600),
            literal(column, 9_900),
        );
        let narrow = format!("SELECT id FROM fast WHERE {column} >= {a} AND {column} < {b}");
        assert!(
            plan(&db, &narrow).starts_with(&format!("INDEX RANGE fast.{column}  (")),
            "{}",
            plan(&db, &narrow)
        );
        assert!(same(&db, &narrow.replace("fast", "{t}")) > 0);
        let open = format!("SELECT id FROM fast WHERE {column} > {z}");
        assert!(plan(&db, &open).starts_with("INDEX RANGE"), "{column}");
        let wide = format!("SELECT id FROM fast WHERE {column} < {z}");
        assert!(plan(&db, &wide).starts_with("SCAN fast"), "{column}");
        assert!(plan(&db, &narrow.replace("fast", "slow")).starts_with("SCAN slow"));
    }
    // The range is still printed as a filter: it is checked on every row.
    let text = plan(&db, "SELECT id FROM fast WHERE n >= 4990");
    assert!(text.contains("filter: fast.n >= 4990"), "{text}");
}

#[test]
fn the_most_selective_of_equality_and_range_drives() {
    let mut rng = Rng(12);
    let (_d, db) = seeded(&mut rng);
    let sql = "SELECT id FROM {t} WHERE g = 2 AND n >= 0 AND n < 50";
    assert!(plan(&db, &sql.replace("{t}", "fast")).starts_with("INDEX RANGE fast.n"));
    assert!(same(&db, sql) > 0);
    // g = 9 matches nothing, so the range cannot do better.
    both(&db, "UPDATE {t} SET g = 9 WHERE id < 20");
    let sql = "SELECT id FROM {t} WHERE g = 9 AND n >= -2000 AND n < 100";
    assert!(!plan(&db, &sql.replace("{t}", "fast")).contains("INDEX RANGE"));
    same(&db, sql);
}

#[test]
fn a_small_table_is_scanned() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create(dir.path().join("s.esql")).unwrap();
    run(&db, "CREATE TABLE t (n int64)");
    run(&db, "CREATE INDEX ON t (n)");
    run(&db, "INSERT INTO t (n) VALUES (1), (2), (3)");
    assert!(plan(&db, "SELECT n FROM t WHERE n > 2").starts_with("SCAN t"));
}

#[test]
fn bounds_at_the_edges_of_the_type_and_of_other_types() {
    let mut rng = Rng(13);
    let (_d, db) = seeded(&mut rng);
    both(
        &db,
        "INSERT INTO {t} (id, n) VALUES (90001, 9223372036854775807), \
         (90002, -9223372036854775807), (90003, 0), (90004, -1)",
    );
    for (condition, least) in [
        ("n >= 9223372036854775807", 1),
        ("n > 9223372036854775807", 0),
        ("n <= -9223372036854775807", 1),
        ("n < -9223372036854775807", 0),
        ("n >= -1 AND n <= 0", 2),
        ("n > -1 AND n < 0", 0),
        ("n > 4990.5", 0),
        ("n >= 4990.0", 0),
        ("n >= 4990.5 AND n < 4995", 0),
        ("n > NULL", 0),
        ("n > 10 AND n > 4900 AND n < 5000 AND n < 4950", 0),
        ("NOT (n < 4900)", 0),
        ("n > 4900 OR n < -4900", 1),
        ("at >= '2026-03-02'", 1),
        ("at >= '2026-03-02' AND at < '2026-03-03'", 0),
        ("day > '2026-03-02' AND day <= '2026-03-03'", 0),
    ] {
        let got = same(&db, &format!("SELECT * FROM {{t}} WHERE {condition}"));
        assert!(got >= least, "{condition}: {got}");
    }
}

#[test]
fn agrees_through_writes_checkpoints_compaction_and_reopening() {
    for seed in [21, 22, 23] {
        let mut rng = Rng(seed);
        let (dir, db) = seeded(&mut rng);
        let mut next = ROWS + 1;
        compare(&db, &mut rng, 12);
        for round in 0..6 {
            for _ in 0..6 {
                let c = condition(&mut rng);
                let column = ["n", "at", "day", "hour"][rng.below(4) as usize];
                let to = literal(column, rng.below(10_000));
                match rng.below(5) {
                    0 => both(&db, &format!("DELETE FROM {{t}} WHERE {c} AND g = 3")),
                    1 => both(
                        &db,
                        &format!("UPDATE {{t}} SET {column} = NULL WHERE {c} AND g = 1"),
                    ),
                    2 => {
                        insert(&db, &mut rng, next..next + 90);
                        next += 90;
                    }
                    _ => both(
                        &db,
                        &format!("UPDATE {{t}} SET {column} = {to}, x = 1.5 WHERE {c} AND g = 2"),
                    ),
                }
            }
            compare(&db, &mut rng, 5);
            match round % 3 {
                0 => db.checkpoint().unwrap(),
                1 => db.compact().unwrap(),
                _ => {}
            }
            compare(&db, &mut rng, 5);
        }
        drop(db);
        let db = Db::open(dir.path().join("r.esql")).unwrap();
        compare(&db, &mut rng, 15);
    }
}

#[test]
fn an_open_cursor_keeps_its_snapshot() {
    let mut rng = Rng(31);
    let (_d, db) = seeded(&mut rng);
    let sql = "SELECT id, n FROM fast WHERE n >= 0 AND n < 900";
    assert!(plan(&db, sql).starts_with("INDEX RANGE"));
    let before = rows(&db, sql);
    let mut cursor = db.query_cursor(sql).unwrap();
    let mut got = vec![cursor.next().unwrap().unwrap()];
    // Rows leave the range, enter it and disappear under the cursor.
    run(&db, "UPDATE fast SET n = -4000 WHERE n >= 0 AND n < 300");
    run(&db, "DELETE FROM fast WHERE n >= 300 AND n < 500");
    run(&db, "UPDATE fast SET n = 10 WHERE n > 4000");
    db.checkpoint().unwrap();
    got.extend(cursor.map(|row| row.unwrap()));
    assert_eq!(got, before);
    assert_ne!(rows(&db, sql), before);
}

#[test]
fn a_transaction_sees_its_own_writes() {
    let mut rng = Rng(32);
    let (_d, db) = seeded(&mut rng);
    let count = |sql: &str| rows(&db, sql)[0][0].clone();
    let sql = "SELECT COUNT(*) AS c FROM fast WHERE n >= 100 AND n < 200";
    let before = count(sql);
    let mut txn = db.begin();
    txn.query("UPDATE fast SET n = 9000 WHERE n >= 100 AND n < 200")
        .unwrap();
    match txn
        .query("SELECT id FROM fast WHERE n >= 100 AND n < 200")
        .unwrap()
    {
        QueryOutput::Rows { rows, .. } => assert!(rows.is_empty(), "{rows:?}"),
        other => panic!("expected rows, got {other:?}"),
    }
    assert_eq!(count(sql), before);
    txn.commit().unwrap();
    assert_eq!(count(sql), Value::Int64(0));
    assert_eq!(
        count("SELECT COUNT(*) AS c FROM fast WHERE n = 9000"),
        before
    );
}

#[test]
fn readers_agree_while_a_writer_moves_rows() {
    let mut rng = Rng(33);
    let (_d, db) = seeded(&mut rng);
    // Two groups trade places in one commit, so a range over one of the places
    // always holds 150 rows, never the same ones twice in a row.
    run(&db, "UPDATE fast SET n = -100");
    run(&db, "UPDATE fast SET n = 100 WHERE id <= 150");
    run(&db, "UPDATE fast SET n = 300 WHERE id > 150 AND id <= 300");
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    let got = rows(
                        &db,
                        "SELECT COUNT(*) AS c FROM fast WHERE n >= 50 AND n < 200",
                    );
                    assert_eq!(got[0][0], Value::Int64(150));
                }
            });
        }
        for round in 0..120 {
            let (first, second) = if round % 2 == 0 {
                (300, 100)
            } else {
                (100, 300)
            };
            let mut txn = db.begin();
            txn.query(&format!("UPDATE fast SET n = {first} WHERE id <= 150"))
                .unwrap();
            txn.query(&format!(
                "UPDATE fast SET n = {second} WHERE id > 150 AND id <= 300"
            ))
            .unwrap();
            txn.commit().unwrap();
            if round % 30 == 0 {
                db.checkpoint().unwrap();
            }
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
    });
}

#[test]
fn little_memory_falls_back_to_the_scan() {
    let mut rng = Rng(41);
    let opts = DbOptions {
        memory: MemoryOptions {
            query_working_bytes: 64 * 1024,
            ..MemoryOptions::default()
        },
        ..DbOptions::default()
    };
    let (_d, db) = seeded_with(opts, &mut rng);
    // 64 KiB leave room for 256 ids.
    let wide = "SELECT id FROM {t} WHERE n >= 0 AND n < 1500";
    assert!(plan(&db, &wide.replace("{t}", "fast")).starts_with("SCAN"));
    assert!(same(&db, wide) > 256);
    let narrow = "SELECT id FROM {t} WHERE n >= 0 AND n < 200";
    assert!(plan(&db, &narrow.replace("{t}", "fast")).starts_with("INDEX RANGE"));
    same(&db, narrow);
}
