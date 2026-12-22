use elitesql_core::{
    Db, DbOptions, Error, MemoryOptions, QueryOutput, Record, Value, VectorIndexOptions,
    VectorSearchOptions,
};
use std::fs;
use std::sync::{mpsc, Arc};
use std::time::Duration;

fn rows(output: QueryOutput) -> Vec<Vec<Value>> {
    match output {
        QueryOutput::Rows { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

#[test]
fn top_k_keeps_only_the_best_rows_without_spilling_the_input() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create_with(
        dir.path().join("topk"),
        DbOptions {
            memory: MemoryOptions {
                query_working_bytes: 4096,
                ..MemoryOptions::default()
            },
            ..DbOptions::default()
        },
    )
    .unwrap();
    db.query("CREATE TABLE items(n int)").unwrap();
    let mut txn = db.begin();
    for n in (0..1000).rev() {
        let mut row = Record::new();
        row.insert("n", Value::Int64(n));
        txn.insert("items", row).unwrap();
    }
    txn.commit().unwrap();
    assert_eq!(
        rows(
            db.query("SELECT n FROM items ORDER BY n LIMIT 3 OFFSET 2")
                .unwrap()
        ),
        vec![
            vec![Value::Int64(2)],
            vec![Value::Int64(3)],
            vec![Value::Int64(4)]
        ]
    );
    assert_eq!(db.query_memory_stats().spill_files, 0);
    assert!(db.query_memory_stats().peak_buffer_bytes <= 4096);
}

#[test]
fn ingest_performance_profile_is_valid_and_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let options = DbOptions::ingest_performance();
    assert_eq!(options.memtable_max_bytes, 128 * 1024 * 1024);
    assert_eq!(options.memory.total_memory_bytes, 512 * 1024 * 1024);
    assert_eq!(options.memory.index_delta_pool_bytes, 192 * 1024 * 1024);
    assert_eq!(options.memory.maintenance_pool_bytes, 192 * 1024 * 1024);

    let db = Db::create_with(dir.path().join("profile.esql"), options).unwrap();
    let stats = db.global_memory_stats();
    assert_eq!(stats.total_bytes, 512 * 1024 * 1024);
    assert_eq!(stats.index_delta_capacity_bytes, 192 * 1024 * 1024);
    assert_eq!(stats.maintenance_capacity_bytes, 192 * 1024 * 1024);
}

#[test]
fn default_profile_matches_the_measured_vector_restart_budget() {
    let options = DbOptions::default();
    assert_eq!(options.memtable_max_bytes, 64 * 1024 * 1024);
    assert_eq!(options.memory.index_delta_pool_bytes, 128 * 1024 * 1024);
    assert_eq!(options.memory.maintenance_pool_bytes, 128 * 1024 * 1024);
    // The query pool bounds how many statements run at once, so it follows
    // the cores that can run them, between 64 and 512 MiB. Everything else in
    // the default profile is fixed, and the envelope has to hold the sum.
    let query = options.memory.query_pool_bytes;
    assert!(
        (64 * 1024 * 1024..=512 * 1024 * 1024).contains(&query),
        "query pool out of its range: {query}"
    );
    assert!(query >= 24 * 1024 * 1024 || query == 64 * 1024 * 1024);
    assert_eq!(
        options.memory.total_memory_bytes,
        query + 128 * 1024 * 1024 + 128 * 1024 * 1024 + 8 * 1024 * 1024 + 64 * 1024 * 1024
    );
}

#[test]
fn order_by_spills_under_a_tiny_budget_and_cleans_up() {
    let dir = tempfile::tempdir().unwrap();
    let spill_dir = dir.path().join("query-spill");
    let db = Db::create_with(
        dir.path().join("memory.esql"),
        DbOptions {
            memory: MemoryOptions {
                query_working_bytes: 512,
                query_admission_timeout_ms: 5_000,
                scan_batch_rows: 4,
                spill_directory: Some(spill_dir.clone()),
                ..MemoryOptions::default()
            },
            ..DbOptions::default()
        },
    )
    .unwrap();
    db.query("CREATE TABLE items (name text NOT NULL, score int64 NOT NULL)")
        .unwrap();
    for chunk in 0..10 {
        let values = (0..20)
            .map(|i| {
                let n = chunk * 20 + i;
                format!("('item-{n:03}', {})", 199 - n)
            })
            .collect::<Vec<_>>()
            .join(",");
        db.query(&format!("INSERT INTO items (name, score) VALUES {values}"))
            .unwrap();
    }

    let result = rows(
        db.query("SELECT name, score FROM items ORDER BY score DESC LIMIT 7 OFFSET 3")
            .unwrap(),
    );
    assert_eq!(result.len(), 7);
    assert_eq!(result[0][1], Value::Int64(196));
    assert_eq!(result[6][1], Value::Int64(190));

    let stats = db.query_memory_stats();
    assert!(stats.spill_files > 0, "tiny budget must exercise spill");
    assert!(stats.spilled_bytes > 0);
    assert!(stats.peak_buffer_bytes >= 512);
    assert!(
        spill_dir.read_dir().unwrap().next().is_none(),
        "temporary runs must be removed when the query finishes"
    );
}

#[test]
fn cursor_streams_batches_from_one_stable_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create_with(
        dir.path().join("cursor.esql"),
        DbOptions {
            memory: MemoryOptions {
                query_working_bytes: 4 * 1024,
                query_admission_timeout_ms: 5_000,
                scan_batch_rows: 3,
                spill_directory: None,
                ..MemoryOptions::default()
            },
            ..DbOptions::default()
        },
    )
    .unwrap();
    db.query("CREATE TABLE items (n int64 NOT NULL)").unwrap();
    for n in 0..20 {
        db.query(&format!(
            "INSERT INTO items (id, n) VALUES ('r-{n:03}', {n})"
        ))
        .unwrap();
    }

    let mut cursor = db
        .query_cursor("SELECT id, n FROM items WHERE n >= 5 LIMIT 10")
        .unwrap();
    assert_eq!(cursor.columns(), ["id", "n"]);
    // The cursor owns a snapshot. A later id must not appear between batches.
    db.query("INSERT INTO items (id, n) VALUES ('r-999', 999)")
        .unwrap();

    let first = cursor.next_batch(4).unwrap();
    let second = cursor.next_batch(20).unwrap();
    assert_eq!(first.len(), 4);
    assert_eq!(second.len(), 6);
    assert_eq!(first[0][1], Value::Int64(5));
    assert_eq!(second[5][1], Value::Int64(14));
    assert!(cursor.next().is_none());
}

#[test]
fn high_cardinality_group_by_uses_bounded_sorted_runs() {
    let dir = tempfile::tempdir().unwrap();
    let spill_dir = dir.path().join("aggregate-spill");
    let db = Db::create_with(
        dir.path().join("groups.esql"),
        DbOptions {
            memory: MemoryOptions {
                query_working_bytes: 768,
                query_admission_timeout_ms: 5_000,
                scan_batch_rows: 5,
                spill_directory: Some(spill_dir.clone()),
                ..MemoryOptions::default()
            },
            ..DbOptions::default()
        },
    )
    .unwrap();
    db.query("CREATE TABLE events (category text NOT NULL, amount int64 NOT NULL)")
        .unwrap();
    for n in 0..120 {
        db.query(&format!(
            "INSERT INTO events (id, category, amount) VALUES ('e-{n:03}', 'c-{:03}', 1)",
            n % 40
        ))
        .unwrap();
    }

    let result = rows(
        db.query("SELECT category, count(*) AS n FROM events GROUP BY category ORDER BY category")
            .unwrap(),
    );
    assert_eq!(result.len(), 40);
    assert_eq!(result[0], [Value::Text("c-000".into()), Value::Int64(3)]);
    assert_eq!(result[39], [Value::Text("c-039".into()), Value::Int64(3)]);
    assert!(db.query_memory_stats().spill_files > 0);
    assert!(spill_dir.read_dir().unwrap().next().is_none());
}

#[test]
fn count_distinct_spills_under_the_query_budget() {
    let dir = tempfile::tempdir().unwrap();
    let spill_dir = dir.path().join("distinct-spill");
    let db = Db::create_with(
        dir.path().join("distinct.esql"),
        DbOptions {
            memory: MemoryOptions {
                query_working_bytes: 512,
                query_admission_timeout_ms: 5_000,
                scan_batch_rows: 4,
                spill_directory: Some(spill_dir.clone()),
                ..MemoryOptions::default()
            },
            ..DbOptions::default()
        },
    )
    .unwrap();
    db.query("CREATE TABLE events (actor text)").unwrap();
    for n in 0..160 {
        db.query(&format!(
            "INSERT INTO events (id, actor) VALUES ('e-{n:03}', 'actor-{:03}')",
            n % 80
        ))
        .unwrap();
    }
    db.query("INSERT INTO events (id, actor) VALUES ('null-row', NULL)")
        .unwrap();

    assert_eq!(
        rows(
            db.query("SELECT count(DISTINCT actor) AS actors FROM events")
                .unwrap()
        ),
        vec![vec![Value::Int64(80)]]
    );
    assert!(db.query_memory_stats().spill_files > 0);
    assert!(spill_dir.read_dir().unwrap().next().is_none());
}

#[test]
fn indexed_join_streams_probes_and_spills_only_the_sort() {
    let dir = tempfile::tempdir().unwrap();
    let spill_dir = dir.path().join("join-spill");
    let db = Db::create_with(
        dir.path().join("join.esql"),
        DbOptions {
            memory: MemoryOptions {
                query_working_bytes: 640,
                query_admission_timeout_ms: 5_000,
                scan_batch_rows: 4,
                spill_directory: Some(spill_dir.clone()),
                ..MemoryOptions::default()
            },
            ..DbOptions::default()
        },
    )
    .unwrap();
    db.query("CREATE TABLE users (name text NOT NULL)").unwrap();
    db.query("CREATE TABLE orders (user_id text NOT NULL, score int64 NOT NULL)")
        .unwrap();
    db.query("CREATE INDEX ON orders (user_id)").unwrap();
    for user in 0..20 {
        db.query(&format!(
            "INSERT INTO users (id, name) VALUES ('u-{user:03}', 'user-{user:03}')"
        ))
        .unwrap();
        for order in 0..5 {
            let score = user * 10 + order;
            db.query(&format!(
                "INSERT INTO orders (id, user_id, score) VALUES \
                 ('o-{user:03}-{order}', 'u-{user:03}', {score})"
            ))
            .unwrap();
        }
    }

    let result = rows(
        db.query(
            "SELECT u.name, o.score FROM users u \
             JOIN orders o ON o.user_id = u.id \
             ORDER BY o.score DESC LIMIT 5",
        )
        .unwrap(),
    );
    assert_eq!(result.len(), 5);
    assert_eq!(result[0][1], Value::Int64(194));
    assert_eq!(result[4][1], Value::Int64(190));
    assert!(db.query_memory_stats().spill_files > 0);
    assert!(spill_dir.read_dir().unwrap().next().is_none());
}

#[test]
fn unindexed_grace_hash_join_is_bounded_even_for_a_hot_key() {
    let dir = tempfile::tempdir().unwrap();
    let spill_dir = dir.path().join("grace-join-spill");
    let db = Db::create_with(
        dir.path().join("grace.esql"),
        DbOptions {
            memory: MemoryOptions {
                query_working_bytes: 384,
                query_admission_timeout_ms: 5_000,
                scan_batch_rows: 3,
                spill_directory: Some(spill_dir.clone()),
                ..MemoryOptions::default()
            },
            ..DbOptions::default()
        },
    )
    .unwrap();
    db.query("CREATE TABLE lhs (k int64, label text NOT NULL)")
        .unwrap();
    db.query("CREATE TABLE rhs (k int64, payload text NOT NULL)")
        .unwrap();
    for n in 0..8 {
        db.query(&format!(
            "INSERT INTO lhs (id, k, label) VALUES ('l-{n:02}', 7, 'left-{n:02}')"
        ))
        .unwrap();
    }
    db.query("INSERT INTO lhs (id, k, label) VALUES ('l-null', NULL, 'null-key')")
        .unwrap();
    for n in 0..25 {
        db.query(&format!(
            "INSERT INTO rhs (id, k, payload) VALUES ('r-{n:02}', 7, 'right-{n:02}')"
        ))
        .unwrap();
    }
    db.query("INSERT INTO rhs (id, k, payload) VALUES ('r-orphan', 99, 'orphan')")
        .unwrap();

    let joined = rows(
        db.query("SELECT l.id, r.id FROM lhs l JOIN rhs r ON r.k = l.k")
            .unwrap(),
    );
    assert_eq!(joined.len(), 8 * 25);
    assert!(joined
        .iter()
        .all(|row| row[0] != Value::Text("l-null".into())));

    let left = rows(
        db.query("SELECT l.id, r.id FROM lhs l LEFT JOIN rhs r ON r.k = l.k")
            .unwrap(),
    );
    assert_eq!(left.len(), 8 * 25 + 1);
    assert!(left
        .iter()
        .any(|row| row == &[Value::Text("l-null".into()), Value::Null]));

    let right = rows(
        db.query("SELECT l.id, r.id FROM lhs l RIGHT JOIN rhs r ON r.k = l.k")
            .unwrap(),
    );
    assert_eq!(right.len(), 8 * 25 + 1);
    assert!(right
        .iter()
        .any(|row| row == &[Value::Null, Value::Text("r-orphan".into())]));

    let stats = db.query_memory_stats();
    assert!(stats.spill_files > 0);
    assert!(stats.spilled_bytes > 0);
    assert!(spill_dir.read_dir().unwrap().next().is_none());
}

/// A key repeated on both sides makes the output quadratic. It used to be
/// materialized without any bound, whatever the memory options said.
#[test]
fn a_join_cannot_outgrow_the_memory_envelope() {
    let dir = tempfile::tempdir().unwrap();
    let mib = 1024 * 1024;
    let db = Db::create_with(
        dir.path().join("join-limit.esql"),
        DbOptions {
            memory: MemoryOptions {
                total_memory_bytes: 16 * mib,
                query_pool_bytes: 4 * mib,
                query_working_bytes: mib,
                index_delta_pool_bytes: 4 * mib,
                maintenance_pool_bytes: 4 * mib,
                reserved_memory_bytes: mib,
                ..MemoryOptions::default()
            },
            ..DbOptions::default()
        },
    )
    .unwrap();
    for table in ["hashed", "indexed"] {
        db.query(&format!("CREATE TABLE {table} (k int, n int)"))
            .unwrap();
        let values: Vec<String> = (0..1_000).map(|n| format!("(1, {n})")).collect();
        db.query(&format!(
            "INSERT INTO {table} (k, n) VALUES {}",
            values.join(",")
        ))
        .unwrap();
    }
    db.query("CREATE INDEX ON indexed (k)").unwrap();
    for table in ["hashed", "indexed"] {
        let error = db
            .query(&format!(
                "SELECT count(*) FROM {table} x JOIN {table} y ON x.k = y.k"
            ))
            .unwrap_err();
        assert!(matches!(error, Error::MemoryLimit(_)), "{table}: {error}");
        // The same join, selective enough to fit, still works.
        let few = rows(
            db.query(&format!(
                "SELECT count(*) FROM {table} x JOIN {table} y ON x.k = y.k WHERE x.n = 5"
            ))
            .unwrap(),
        );
        assert_eq!(few, vec![vec![Value::Int64(1_000)]]);
    }
}

/// The cap covers what is on disk at once, and a refused query gives it back.
#[test]
fn temporary_files_stay_under_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let spill_dir = dir.path().join("spill");
    let path = dir.path().join("spill-cap.esql");
    let open = |max_spill_bytes| {
        Db::open_or_create_with(
            &path,
            DbOptions {
                memory: MemoryOptions {
                    query_working_bytes: 4096,
                    spill_directory: Some(spill_dir.clone()),
                    ..MemoryOptions::default()
                },
                max_spill_bytes,
                ..DbOptions::default()
            },
        )
        .unwrap()
    };
    let sort = "SELECT n, body FROM t ORDER BY body";
    let join = "SELECT count(*) FROM t x JOIN t y ON x.n = y.n";
    let spilled = {
        let db = open(Some(0));
        db.query("CREATE TABLE t (n int, body text)").unwrap();
        let values: Vec<String> = (0..500)
            .map(|n| format!("({n}, '{:0>100}')", (n * 7919) % 500))
            .collect();
        db.query(&format!(
            "INSERT INTO t (n, body) VALUES {}",
            values.join(",")
        ))
        .unwrap();
        assert_eq!(rows(db.query(sort).unwrap()).len(), 500);
        db.query(join).unwrap();
        db.query_memory_stats().spilled_bytes
    };
    assert!(spilled > 20_000, "the queries must spill: {spilled}");
    let db = open(Some(20_000));
    for sql in [sort, join] {
        // Twice: what the first refusal held must be free again.
        for _ in 0..2 {
            let error = db.query(sql).unwrap_err();
            assert!(matches!(error, Error::MemoryLimit(_)), "{sql}: {error}");
        }
    }
    assert!(spill_dir.read_dir().unwrap().next().is_none());
    // One query under the cap can run any number of times.
    for _ in 0..5 {
        db.query("SELECT n, body FROM t WHERE n < 40 ORDER BY body")
            .unwrap();
    }
}

/// Below the reserve only what adds data is refused.
#[test]
fn a_disk_inside_the_reserve_refuses_only_growth() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reserve.esql");
    let options = |min_free_bytes| DbOptions {
        min_free_bytes: Some(min_free_bytes),
        ..DbOptions::default()
    };
    {
        let db = Db::create_with(&path, options(1)).unwrap();
        db.query("CREATE TABLE t (n int)").unwrap();
        db.query("INSERT INTO t (n) VALUES (1), (2)").unwrap();
    }
    let db = Db::open_with(&path, options(u64::MAX)).unwrap();
    for sql in ["INSERT INTO t (n) VALUES (3)", "UPDATE t SET n = 9"] {
        let error = db.query(sql).unwrap_err();
        assert!(matches!(error, Error::DiskFull(_)), "{sql}: {error}");
        assert_eq!(error.code(), 19);
    }
    assert!(
        db.write_fence().is_none(),
        "the database must not be fenced"
    );
    db.query("DELETE FROM t WHERE n = 1").unwrap();
    db.compact().unwrap();
    let left = rows(db.query("SELECT n FROM t").unwrap());
    assert_eq!(left, vec![vec![Value::Int64(2)]]);
}

#[test]
fn zero_memory_settings_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let result = Db::create_with(
        dir.path().join("bad.esql"),
        DbOptions {
            memory: MemoryOptions {
                query_working_bytes: 0,
                query_admission_timeout_ms: 5_000,
                ..MemoryOptions::default()
            },
            ..DbOptions::default()
        },
    );
    assert!(matches!(result, Err(Error::InvalidArgument(_))));
}

#[test]
fn database_query_pool_applies_backpressure_across_threads() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(
        Db::create_with(
            dir.path().join("global-query-budget.esql"),
            DbOptions {
                memory: MemoryOptions {
                    total_memory_bytes: 16 * 1024,
                    query_pool_bytes: 1024,
                    query_working_bytes: 1024,
                    query_admission_timeout_ms: 5_000,
                    index_delta_pool_bytes: 4 * 1024,
                    maintenance_pool_bytes: 8 * 1024,
                    reserved_memory_bytes: 3 * 1024,
                    scan_batch_rows: 2,
                    spill_directory: None,
                },
                ..DbOptions::default()
            },
        )
        .unwrap(),
    );
    db.query("CREATE TABLE items (n int64 NOT NULL)").unwrap();
    db.query("INSERT INTO items (id, n) VALUES ('a', 1), ('b', 2)")
        .unwrap();

    let mut cursor = db.query_cursor("SELECT id, n FROM items").unwrap();
    assert_eq!(
        db.global_memory_stats().query_in_use_bytes,
        0,
        "an unopened batch owns no working reservation"
    );
    cursor.next().unwrap().unwrap();
    let retained = db.global_memory_stats().query_in_use_bytes;
    assert!(retained > 0 && retained <= 1024);
    assert_eq!(
        db.get("items", "a").unwrap().unwrap()["n"],
        Value::Int64(1),
        "a point lookup returns only caller-owned result memory and must not wait for an operator slot"
    );
    assert_eq!(db.global_memory_stats().query_in_use_bytes, retained);

    let worker_db = db.clone();
    let (tx, rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result = worker_db.query("SELECT n FROM items WHERE id = 'a'");
        tx.send(result).unwrap();
    });
    assert!(
        rx.recv_timeout(Duration::from_millis(75)).is_err(),
        "the second query must wait while the only query permit is held"
    );
    drop(cursor);
    assert!(rx.recv_timeout(Duration::from_secs(2)).unwrap().is_ok());
    worker.join().unwrap();

    let stats = db.global_memory_stats();
    assert_eq!(stats.query_in_use_bytes, 0);
    assert_eq!(stats.query_peak_bytes, 1024);
    assert!(stats.query_waits >= 1);
}

#[test]
fn index_delta_pool_consolidates_to_mmap_bases() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("global-index-budget.esql");
    let options = DbOptions {
        memory: MemoryOptions {
            total_memory_bytes: 32 * 1024,
            query_pool_bytes: 4 * 1024,
            query_working_bytes: 2 * 1024,
            query_admission_timeout_ms: 5_000,
            index_delta_pool_bytes: 3 * 1024,
            maintenance_pool_bytes: 20 * 1024,
            reserved_memory_bytes: 5 * 1024,
            scan_batch_rows: 3,
            spill_directory: Some(dir.path().join("spill")),
        },
        ..DbOptions::default()
    };
    {
        let db = Db::create_with(&path, options.clone()).unwrap();
        db.query("CREATE TABLE docs (tag text NOT NULL, body text NOT NULL)")
            .unwrap();
        db.query("CREATE INDEX ON docs (tag)").unwrap();
        db.create_text_index("docs", "body").unwrap();
        for n in 0..18 {
            db.query(&format!(
                "INSERT INTO docs (id, tag, body) VALUES ('d-{n:02}', 'hot', 'memory budget token {n}')"
            ))
            .unwrap();
        }
        let stats = db.global_memory_stats();
        assert!(stats.index_consolidations > 0);
        assert!(stats.index_delta_bytes <= stats.index_delta_capacity_bytes);
        assert!(stats.maintenance_peak_bytes > 0);
        assert_eq!(
            db.find_eq("docs", "tag", &Value::Text("hot".into()))
                .unwrap()
                .len(),
            18
        );
        assert_eq!(
            db.search_text("docs", "body", "budget", 20, None)
                .unwrap()
                .len(),
            18
        );
    }

    // Consolidation publishes exact, reopenable bases rather than discarding
    // state merely to make an accounting counter smaller.
    let db = Db::open_with(&path, options).unwrap();
    assert_eq!(
        db.find_eq("docs", "tag", &Value::Text("hot".into()))
            .unwrap()
            .len(),
        18
    );
    assert_eq!(
        db.search_text("docs", "body", "budget", 20, None)
            .unwrap()
            .len(),
        18
    );
}

#[test]
fn invalid_global_pool_layout_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let result = Db::create_with(
        dir.path().join("bad-global.esql"),
        DbOptions {
            memory: MemoryOptions {
                total_memory_bytes: 1024,
                query_pool_bytes: 512,
                query_working_bytes: 256,
                query_admission_timeout_ms: 5_000,
                index_delta_pool_bytes: 512,
                maintenance_pool_bytes: 512,
                reserved_memory_bytes: 128,
                scan_batch_rows: 1,
                spill_directory: None,
            },
            ..DbOptions::default()
        },
    );
    assert!(matches!(result, Err(Error::InvalidArgument(_))));
}

#[test]
fn oversized_transaction_is_rejected_before_commit() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create_with(
        dir.path().join("transaction-budget.esql"),
        DbOptions {
            memory: MemoryOptions {
                total_memory_bytes: 16 * 1024,
                query_pool_bytes: 2 * 1024,
                query_working_bytes: 1024,
                query_admission_timeout_ms: 5_000,
                index_delta_pool_bytes: 2 * 1024,
                maintenance_pool_bytes: 8 * 1024,
                reserved_memory_bytes: 4 * 1024,
                scan_batch_rows: 2,
                spill_directory: None,
            },
            ..DbOptions::default()
        },
    )
    .unwrap();
    db.query("CREATE TABLE payloads (body blob NOT NULL)")
        .unwrap();
    let mut transaction = db.begin();
    let mut record = Record::new();
    record.insert("body", Value::Blob(vec![7; 4096]));
    assert!(matches!(
        transaction.insert("payloads", record),
        Err(Error::MemoryLimit(_))
    ));
    assert!(db.scan("payloads").unwrap().is_empty());
}

#[test]
fn vector_deltas_freeze_into_mmap_runs_under_pressure() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vector-delta-budget.esql");
    let options = DbOptions {
        memory: MemoryOptions {
            total_memory_bytes: 32 * 1024,
            query_pool_bytes: 4 * 1024,
            query_working_bytes: 4 * 1024,
            query_admission_timeout_ms: 5_000,
            index_delta_pool_bytes: 3 * 1024,
            maintenance_pool_bytes: 20 * 1024,
            reserved_memory_bytes: 5 * 1024,
            scan_batch_rows: 2,
            spill_directory: Some(dir.path().join("spill")),
        },
        ..DbOptions::default()
    };
    let mut ids = Vec::new();
    {
        let db = Db::create_with(&path, options.clone()).unwrap();
        db.query("CREATE TABLE vectors (embedding vector(16))")
            .unwrap();
        db.create_vector_index("vectors", "embedding", VectorIndexOptions::default())
            .unwrap();
        for n in 0..20 {
            let mut vector = vec![0.0; 16];
            vector[n % 16] = 1.0;
            let mut record = Record::new();
            record.insert("embedding", Value::Vector(vector));
            ids.push(db.insert("vectors", record).unwrap());
        }
        let stats = db.global_memory_stats();
        assert!(stats.index_consolidations > 0);
        assert!(stats.index_delta_bytes <= stats.index_delta_capacity_bytes);
        db.delete("vectors", &ids[0]).unwrap();
        let hits = db
            .search_vector(
                "vectors",
                "embedding",
                &[
                    1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
                ],
                10,
                &VectorSearchOptions::default(),
            )
            .unwrap();
        assert!(hits.iter().all(|hit| hit.id != ids[0]));
    }
    let db = Db::open_with(&path, options).unwrap();
    let hits = db
        .search_vector(
            "vectors",
            "embedding",
            &[
                1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
            ],
            10,
            &VectorSearchOptions::default(),
        )
        .unwrap();
    assert!(hits.iter().all(|hit| hit.id != ids[0]));
}

#[test]
fn index_creation_and_primary_recovery_spill_with_a_tiny_maintenance_pool() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bounded-rebuild.esql");
    let options = DbOptions {
        memory: MemoryOptions {
            total_memory_bytes: 20 * 1024,
            query_pool_bytes: 4 * 1024,
            query_working_bytes: 2 * 1024,
            query_admission_timeout_ms: 5_000,
            index_delta_pool_bytes: 4 * 1024,
            maintenance_pool_bytes: 8 * 1024,
            reserved_memory_bytes: 4 * 1024,
            scan_batch_rows: 4,
            spill_directory: Some(dir.path().join("spill")),
        },
        ..DbOptions::default()
    };
    {
        let db = Db::create_with(&path, options.clone()).unwrap();
        db.query("CREATE TABLE docs (tag text NOT NULL, body text NOT NULL)")
            .unwrap();
        for n in 0..300 {
            let mut record = Record::new();
            record.insert("id", Value::Text(format!("d-{n:04}")));
            record.insert("tag", Value::Text(format!("g-{}", n % 7)));
            record.insert(
                "body",
                Value::Text(format!("bounded external index construction token {n}")),
            );
            db.insert("docs", record).unwrap();
        }
        db.create_index("docs", "tag", false).unwrap();
        db.create_text_index("docs", "body").unwrap();
        assert_eq!(
            db.find_eq("docs", "tag", &Value::Text("g-3".into()))
                .unwrap()
                .len(),
            43
        );
        db.checkpoint().unwrap();
    }

    // Force the writable-open recovery path. It streams segment entries into
    // external sorted runs instead of rebuilding a record-count-sized map.
    fs::remove_file(path.join("indexes/primary.pidx")).unwrap();
    let db = Db::open_with(&path, options).unwrap();
    assert_eq!(db.scan_batch("docs", None, 7).unwrap().len(), 7);
    assert_eq!(
        db.search_text("docs", "body", "construction", 5, None)
            .unwrap()
            .len(),
        5
    );
    assert!(db.global_memory_stats().index_delta_bytes <= 4 * 1024);
}

#[test]
fn global_aggregates_stream_without_the_full_budget() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create(dir.path().join("dashboard")).unwrap();
    db.query("CREATE TABLE orders(total int, created int, kind text)")
        .unwrap();
    let mut txn = db.begin();
    for n in 0..5_000 {
        let mut row = Record::new();
        row.insert("total", Value::Int64(n));
        row.insert("created", Value::Int64(n));
        row.insert("kind", Value::Text(format!("k{}", n % 7)));
        txn.insert("orders", row).unwrap();
    }
    txn.commit().unwrap();
    let working = MemoryOptions::default().query_working_bytes as u64;
    // The reservation of a key-bounded statement.
    let small = 256 * 1024;

    // count/sum over a filtered scan keep one state per aggregate and hold a
    // scan batch of narrow rows: twice that fits the small reservation.
    assert_eq!(
        rows(
            db.query_params(
                "SELECT count(*), sum(total) FROM orders WHERE created >= ?",
                &[Value::Int64(4_990)],
            )
            .unwrap()
        ),
        vec![vec![Value::Int64(10), Value::Int64((4_990..5_000).sum())]]
    );
    let peak = db.global_memory_stats().query_peak_bytes;
    assert!(
        peak > 0 && peak <= small,
        "global aggregate reserved {peak}"
    );

    // A GROUP BY with few groups hashes them within the same reservation.
    assert_eq!(
        rows(
            db.query("SELECT kind, count(*) FROM orders GROUP BY kind ORDER BY kind")
                .unwrap()
        )
        .len(),
        7
    );
    let peak = db.global_memory_stats().query_peak_bytes;
    assert!(peak <= small, "a small GROUP BY reserved {peak}");

    // A full scan streams its rows to the aggregate one at a time, so wide
    // rows do not add up: the reservation covers the row in hand and stays
    // in the small tier.
    let dir_wide = tempfile::tempdir().unwrap();
    let wide = Db::create(dir_wide.path().join("wide")).unwrap();
    wide.query("CREATE TABLE notes(body text)").unwrap();
    let mut txn = wide.begin();
    for _ in 0..2_000 {
        let mut row = Record::new();
        row.insert("body", Value::Text("x".repeat(2_000)));
        txn.insert("notes", row).unwrap();
    }
    txn.commit().unwrap();
    assert_eq!(
        rows(
            wide.query("SELECT count(*) FROM notes WHERE body >= 'x'")
                .unwrap()
        ),
        vec![vec![Value::Int64(2_000)]]
    );
    let stats = wide.global_memory_stats();
    assert!(
        stats.query_peak_bytes > 0 && stats.query_peak_bytes <= small,
        "wide global aggregate reserved {}",
        stats.query_peak_bytes
    );

    assert_eq!(stats.query_in_use_bytes, 0);

    // COUNT(DISTINCT) keeps the full budget from the start.
    let dir = tempfile::tempdir().unwrap();
    let fresh = Db::create(dir.path().join("fresh")).unwrap();
    fresh
        .query("CREATE TABLE orders(total int, created int, kind text)")
        .unwrap();
    fresh
        .query("INSERT INTO orders (total, created, kind) VALUES (1, 1, 'a')")
        .unwrap();
    fresh
        .query("SELECT count(DISTINCT kind) FROM orders")
        .unwrap();
    assert_eq!(fresh.global_memory_stats().query_peak_bytes, working);
}

/// Groups that outgrow the medium reservation take the full budget and
/// still produce every group, whether they then fit in memory or spill.
#[test]
fn grouped_aggregates_escalate_when_their_groups_outgrow_the_reservation() {
    for (working, groups) in [(64 * 1024, 2_000), (8 * 1024, 2_000)] {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create_with(
            dir.path().join("groups"),
            DbOptions {
                memory: MemoryOptions {
                    query_working_bytes: working,
                    ..MemoryOptions::default()
                },
                ..DbOptions::default()
            },
        )
        .unwrap();
        db.query("CREATE TABLE events(user_id int, amount int)")
            .unwrap();
        let mut txn = db.begin();
        for n in 0..(groups * 3) {
            let mut row = Record::new();
            row.insert("user_id", Value::Int64((n % groups) as i64));
            row.insert("amount", Value::Int64(1));
            txn.insert("events", row).unwrap();
        }
        txn.commit().unwrap();
        let result = rows(
            db.query("SELECT user_id, sum(amount) AS total FROM events GROUP BY user_id ORDER BY user_id")
                .unwrap(),
        );
        assert_eq!(result.len(), groups, "working {working}");
        for (index, row) in result.iter().enumerate() {
            assert_eq!(row, &vec![Value::Int64(index as i64), Value::Int64(3)]);
        }
        let stats = db.global_memory_stats();
        assert_eq!(stats.query_in_use_bytes, 0);
        assert!(
            stats.query_peak_bytes > working as u64 / 8,
            "working {working}: the groups had to take more than the medium tier"
        );
    }
}

/// Key-bounded and equality reads reserve about twice what they hold, not a
/// fixed tier: a point lookup stays at the admission floor, and a category
/// page sorted by price stays far below the 2 MiB it used to hold.
#[test]
fn equality_reads_reserve_what_they_hold() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create(dir.path().join("catalogue")).unwrap();
    db.query("CREATE TABLE products(category text, price int, name text)")
        .unwrap();
    db.query("CREATE INDEX ON products (category)").unwrap();
    let mut txn = db.begin();
    for n in 0..3_390 {
        let mut row = Record::new();
        row.insert("category", Value::Text(format!("c{}", n % 10)));
        row.insert("price", Value::Int64(n));
        row.insert("name", Value::Text(format!("product {n}")));
        txn.insert("products", row).unwrap();
    }
    txn.commit().unwrap();
    let id = match db.query("SELECT id FROM products LIMIT 1").unwrap() {
        QueryOutput::Rows { rows, .. } => match &rows[0][0] {
            Value::Text(id) => id.clone(),
            other => panic!("unexpected id {other:?}"),
        },
        other => panic!("unexpected output {other:?}"),
    };
    drop(db);
    // Reopened, so the peak below counts only these two reads.
    let fresh = Db::open(dir.path().join("catalogue")).unwrap();
    fresh
        .query_params("SELECT name FROM products WHERE id = ?", &[Value::Text(id)])
        .unwrap();
    let point = fresh.global_memory_stats().query_peak_bytes;
    assert!(point <= 32 * 1024, "a point lookup reserved {point}");

    let page = rows(
        fresh
            .query_params(
                "SELECT name, price FROM products WHERE category = ? ORDER BY price LIMIT 20 OFFSET 40",
                &[Value::Text("c3".into())],
            )
            .unwrap(),
    );
    assert_eq!(page.len(), 20);
    assert_eq!(page[0][1], Value::Int64(403));
    let peak = fresh.global_memory_stats().query_peak_bytes;
    assert!(
        peak < 1024 * 1024,
        "a category page of 339 rows reserved {peak}"
    );
    assert_eq!(fresh.global_memory_stats().query_in_use_bytes, 0);
}
