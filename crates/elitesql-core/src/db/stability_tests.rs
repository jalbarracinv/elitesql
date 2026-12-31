//! Regression tests for the stability plan of 2026-12-13
//! (`docs/plan-estabilidad-escalabilidad-2026-12-13.md`). They live inside
//! the crate because they arm fault points and inspect private state.

use super::*;
use crate::{Column, ColumnType, TableSchema};
use std::sync::mpsc;

/// Fails the test instead of hanging the binary when `f` deadlocks.
fn with_deadline<T: Send + 'static>(
    what: &str,
    timeout: Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        let _ = tx.send(result);
    });
    match rx.recv_timeout(timeout) {
        Ok(Ok(value)) => value,
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(_) => panic!("possible deadlock: {what} did not finish within {timeout:?}"),
    }
}

const DEADLINE: Duration = Duration::from_secs(60);
const BATCHES: u64 = 12;
const BATCH_ROWS: u64 = 1_500;

fn tagged_table(db: &Db) {
    db.create_table(TableSchema::new(
        "docs",
        vec![Column::new("tag", ColumnType::Text)],
    ))
    .unwrap();
    db.create_index("docs", "tag", false).unwrap();
}

fn tagged(id: String, tag: String) -> Record {
    let mut record = Record::new();
    record.insert("id", Value::Text(id));
    record.insert("tag", Value::Text(tag));
    record
}

fn count_rows(db: &Db, table: &str) -> i64 {
    match db.query(&format!("SELECT count(*) FROM {table}")).unwrap() {
        crate::QueryOutput::Rows { rows, .. } => match rows[0][0] {
            Value::Int64(count) => count,
            ref other => panic!("count(*) returned {other:?}"),
        },
        other => panic!("count(*) returned {other:?}"),
    }
}

fn background_checkpoint_running(db: &Db) -> bool {
    db.shared.background_checkpoint.lock().unwrap().running
}

/// E02. A commit under hard index-pool pressure used to wait for the
/// maintenance exclusion while holding the commit mutex. The background
/// checkpoint holds that exclusion and needs the commit mutex to swap the
/// WAL: neither could proceed.
#[test]
fn commit_under_index_pressure_does_not_deadlock_with_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let mut opts = DbOptions {
        durability: Durability::Fast,
        memtable_max_bytes: 64 * 1024,
        ..DbOptions::default()
    };
    opts.memory.index_delta_pool_bytes = 1024 * 1024;
    opts.auto_compaction.enabled = false;
    let db = Arc::new(Db::create_with(dir.path().join("e02.esql"), opts).unwrap());
    tagged_table(&db);

    // Hold the next background checkpoint after it took the maintenance
    // exclusion and before it locks the commit mutex.
    let pause = db.shared.faults.pause("checkpoint_before_wal_swap");
    let mut n = 0u64;
    while !background_checkpoint_running(&db) {
        db.insert("docs", tagged(format!("a{n:08}"), format!("tag-{}", n % 7)))
            .unwrap();
        n += 1;
        assert!(n < 1_000_000, "no background checkpoint was scheduled");
    }
    assert!(pause.wait_reached(DEADLINE));

    // One transaction whose index growth exceeds what the pool has left:
    // it takes the hard-pressure path while the checkpoint is paused.
    let writer_db = db.clone();
    let writer = std::thread::spawn(move || -> Result<()> {
        // Successive transactions, each well inside the staging budget, grow
        // the derived overlays until one of them meets hard pool pressure.
        for batch in 0..BATCHES {
            let mut txn = writer_db.begin();
            for i in 0..BATCH_ROWS {
                txn.insert(
                    "docs",
                    tagged(
                        format!("b{batch:04}{i:06}"),
                        format!("wide-tag-value-{batch:04}-{i:06}"),
                    ),
                )?;
            }
            txn.commit()?;
        }
        Ok(())
    });
    std::thread::sleep(Duration::from_millis(200));
    drop(pause);

    let result = with_deadline("pressured commit", DEADLINE, move || writer.join());
    result
        .expect("writer thread panicked")
        .expect("pressured commit failed");
    let db_for_checkpoint = db.clone();
    with_deadline("explicit checkpoint", DEADLINE, move || {
        db_for_checkpoint.checkpoint().unwrap()
    });
    assert_eq!(
        count_rows(&db, "docs"),
        n as i64 + (BATCHES * BATCH_ROWS) as i64
    );
}

fn blob_db(path: &std::path::Path) -> Db {
    let db = Db::create_with(
        path,
        DbOptions {
            external_blob_threshold: 1,
            ..DbOptions::default()
        },
    )
    .unwrap();
    db.create_table(TableSchema::new(
        "docs",
        vec![Column::new("payload", ColumnType::Blob)],
    ))
    .unwrap();
    db
}

fn blob_record(id: &str, byte: u8) -> Record {
    let mut record = Record::new();
    record.insert("id", Value::Text(id.into()));
    record.insert("payload", Value::Blob(vec![byte; 4 * 1024]));
    record
}

fn blob_files(path: &std::path::Path) -> usize {
    fs::read_dir(path.join(BLOBS_DIR))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "blob"))
        .count()
}

/// E05. Blob GC treated a failed reference lookup as "unreferenced" and
/// deleted a live chunk.
#[test]
fn blob_gc_lookup_error_keeps_every_blob() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("e05.esql");
    let db = blob_db(&path);
    for i in 0..5u8 {
        db.insert("docs", blob_record(&format!("b{i}"), i)).unwrap();
    }
    db.checkpoint().unwrap();
    let before = blob_files(&path);
    assert_eq!(before, 5);

    db.shared.faults.fail_once("blob_gc_ref_lookup");
    db.compact().unwrap();
    assert_eq!(blob_files(&path), before, "a lookup error must keep blobs");
    assert_eq!(db.maintenance_stats().blob_gc_aborted, 1);
    for i in 0..5u8 {
        assert_eq!(
            db.get("docs", &format!("b{i}")).unwrap().unwrap()["payload"],
            Value::Blob(vec![i; 4 * 1024])
        );
    }
    drop(db);
    assert!(crate::check(&path).unwrap().is_ok());
}

/// E05 regression: without a failure, GC still removes unreferenced chunks.
#[test]
fn blob_gc_still_removes_unreferenced_blobs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("e05-gc.esql");
    let db = blob_db(&path);
    for i in 0..3u8 {
        db.insert("docs", blob_record(&format!("b{i}"), i)).unwrap();
    }
    db.delete("docs", "b1").unwrap();
    db.checkpoint().unwrap();
    db.compact().unwrap();
    assert_eq!(blob_files(&path), 2);
    assert_eq!(db.maintenance_stats().blob_gc_aborted, 0);
}

fn value_record(id: &str, value: i64) -> Record {
    let mut record = Record::new();
    record.insert("id", Value::Text(id.into()));
    record.insert("value", Value::Int64(value));
    record
}

fn value_table(db: &Db) {
    db.create_table(TableSchema::new(
        "docs",
        vec![Column::new("value", ColumnType::Int64)],
    ))
    .unwrap();
}

/// E03. A failed sync poisons the writer: nothing may be appended behind
/// records whose pages the kernel may already have dropped.
#[test]
fn wal_sync_failure_poisons_the_writer() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create(dir.path().join("e03-poison.esql")).unwrap();
    value_table(&db);
    db.shared.commit.lock().wal().fail_next_sync_for_test();
    assert!(matches!(
        db.insert("docs", value_record("a", 1)),
        Err(Error::CommitUnknown(_))
    ));
    let appended = db
        .shared
        .commit
        .lock()
        .wal()
        .append_commit_unflushed(b"never written");
    assert!(appended.is_err(), "a poisoned writer must refuse appends");
}

/// E03. A commit already queued on the commit mutex when the previous
/// group's sync fails used to append behind the failure and, because the
/// next fsync succeeds, return Ok.
#[test]
fn queued_commit_after_a_sync_failure_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("e03-queued.esql");
    let db = Arc::new(
        Db::create_with(
            &path,
            DbOptions {
                durability: Durability::Safe,
                ..DbOptions::default()
            },
        )
        .unwrap(),
    );
    value_table(&db);
    db.insert("docs", value_record("before", 0)).unwrap();

    let pause = db.shared.faults.pause("commit_before_group_sync");
    db.shared.commit.lock().wal().fail_next_sync_for_test();
    let first_db = db.clone();
    let first = std::thread::spawn(move || first_db.insert("docs", value_record("a", 1)));
    assert!(pause.wait_reached(DEADLINE));
    // The leader holds the commit mutex at its barrier: this commit passes
    // its fence check and queues behind it.
    let second_db = db.clone();
    let second = std::thread::spawn(move || second_db.insert("docs", value_record("b", 2)));
    std::thread::sleep(Duration::from_millis(200));
    drop(pause);

    let first = first.join().unwrap();
    let second = second.join().unwrap();
    assert!(matches!(first, Err(Error::CommitUnknown(_))), "{first:?}");
    assert!(second.is_err(), "queued commit acknowledged: {second:?}");
    drop(db);

    // Reopen re-validates the chain; whatever reached the WAL is complete.
    let reopened = Db::open(&path).unwrap();
    assert!(reopened.get("docs", "before").unwrap().is_some());
    drop(reopened);
    assert!(crate::check(&path).unwrap().is_ok());
}

/// E03, Balanced: the timer's failed barrier also poisons the writer.
#[test]
fn balanced_timer_sync_failure_poisons_the_writer() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create_with(
        dir.path().join("e03-balanced.esql"),
        DbOptions {
            durability: Durability::Balanced,
            balanced_sync_interval_ms: 5,
            ..DbOptions::default()
        },
    )
    .unwrap();
    value_table(&db);
    db.shared.faults.fail_once("timer_wal_sync");
    db.insert("docs", value_record("a", 1)).unwrap();
    let deadline = Instant::now() + DEADLINE;
    while ensure_canonical_writable(&db.shared).is_ok() {
        assert!(Instant::now() < deadline, "timer never fenced the database");
        std::thread::sleep(Duration::from_millis(5));
    }
    let appended = db
        .shared
        .commit
        .lock()
        .wal()
        .append_commit_unflushed(b"never written");
    assert!(appended.is_err());
    assert!(db.insert("docs", value_record("b", 2)).is_err());
}

/// E04. A failed sync of the old WAL during rotation fenced nothing: later
/// commits went to the successor and a crash left an unopenable chain.
#[test]
fn old_wal_sync_failure_during_rotation_fences_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("e04.esql");
    let mut opts = DbOptions {
        durability: Durability::Balanced,
        ..DbOptions::default()
    };
    opts.auto_compaction.enabled = false;
    let db = Db::create_with(&path, opts).unwrap();
    value_table(&db);
    for i in 0..50 {
        db.insert("docs", value_record(&format!("r{i:03}"), i))
            .unwrap();
    }
    db.shared.faults.fail_once("old_wal_sync");
    assert!(db.checkpoint().is_err());
    assert!(
        matches!(
            db.insert("docs", value_record("after", 1)),
            Err(Error::CommitUnknown(_))
        ),
        "writes must be fenced after the old WAL failed to sync"
    );
    drop(db);

    let reopened = Db::open(&path).unwrap();
    for i in 0..50 {
        assert!(reopened.get("docs", &format!("r{i:03}")).unwrap().is_some());
    }
    reopened.insert("docs", value_record("after", 1)).unwrap();
    reopened.checkpoint().unwrap();
    drop(reopened);
    assert!(crate::check(&path).unwrap().is_ok());
}

fn quiet_opts(durability: Durability) -> DbOptions {
    let mut opts = DbOptions {
        durability,
        ..DbOptions::default()
    };
    opts.auto_compaction.enabled = false;
    opts
}

/// E06. A panic in the leader of a coordinated batch used to leave every
/// member, and every later coordinated commit, waiting forever.
#[test]
fn leader_panic_completes_every_member_with_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("e06-leader.esql");
    let db = Arc::new(Db::create_with(&path, quiet_opts(Durability::Safe)).unwrap());
    value_table(&db);
    db.insert("docs", value_record("before", 0)).unwrap();
    db.shared.faults.panic_once("coordinator_leader");

    let results = with_deadline("coordinated commits after a leader panic", DEADLINE, {
        let db = db.clone();
        move || {
            let handles: Vec<_> = (0..10)
                .map(|i| {
                    let db = db.clone();
                    std::thread::spawn(move || db.insert("docs", value_record(&format!("w{i}"), i)))
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("commit thread panicked"))
                .collect::<Vec<_>>()
        }
    });
    assert!(
        results
            .iter()
            .any(|result| matches!(result, Err(Error::CommitUnknown(_)))),
        "{results:?}"
    );
    // The panic fenced writes; reads keep working.
    assert!(matches!(
        db.insert("docs", value_record("later", 1)),
        Err(Error::CommitUnknown(_))
    ));
    assert!(db.get("docs", "before").unwrap().is_some());
    let db = Arc::try_unwrap(db).ok().expect("no other handle");
    with_deadline("close after a leader panic", DEADLINE, move || drop(db));

    let reopened = Db::open(&path).unwrap();
    assert!(reopened.get("docs", "before").unwrap().is_some());
    reopened.insert("docs", value_record("after", 2)).unwrap();
    drop(reopened);
    assert!(crate::check(&path).unwrap().is_ok());
}

/// E06. A panic between creating a Safe sync group and completing it used to
/// leave followers and maintenance waiting on the group forever.
#[test]
fn sync_group_leader_panic_releases_waiters() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("e06-group.esql");
    let db = Arc::new(Db::create_with(&path, quiet_opts(Durability::Safe)).unwrap());
    // A text index keeps these commits off the coordinated batch path, which
    // syncs on its own: they go through the elected sync group.
    db.create_table(TableSchema::new(
        "docs",
        vec![Column::new("body", ColumnType::Text)],
    ))
    .unwrap();
    db.create_text_index("docs", "body").unwrap();
    db.shared.faults.panic_once("commit_before_group_sync");
    let results = with_deadline("commits after a sync-group panic", DEADLINE, {
        let db = db.clone();
        move || {
            let handles: Vec<_> = (0..6)
                .map(|i| {
                    let db = db.clone();
                    std::thread::spawn(move || {
                        let mut record = Record::new();
                        record.insert("id", Value::Text(format!("t{i}")));
                        record.insert("body", Value::Text(format!("note number {i}")));
                        let mut txn = db.begin();
                        txn.insert("docs", record)?;
                        txn.commit()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("commit thread panicked"))
                .collect::<Vec<_>>()
        }
    });
    assert!(results.iter().any(|result| result.is_err()), "{results:?}");
    assert!(db.shared.faults.hits("commit_before_group_sync") > 0);
    let db = Arc::try_unwrap(db).ok().expect("no other handle");
    with_deadline("close after a sync-group panic", DEADLINE, move || drop(db));
    let reopened = Db::open(&path).unwrap();
    drop(reopened);
    assert!(crate::check(&path).unwrap().is_ok());
}

/// E06. A panicking checkpoint is reported, fences writes, and the explicit
/// checkpoint returns an error instead of `Ok` without doing anything.
#[test]
fn checkpoint_worker_panic_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("e06-checkpoint.esql");
    let db = Db::create_with(&path, quiet_opts(Durability::Fast)).unwrap();
    value_table(&db);
    for i in 0..20 {
        db.insert("docs", value_record(&format!("r{i}"), i))
            .unwrap();
    }
    db.shared.faults.panic_once("checkpoint_job");
    assert!(db.checkpoint().is_err());
    let stats = db.maintenance_stats();
    assert_eq!(stats.checkpoint_failures, 1);
    let message = db.last_maintenance_error().unwrap_or_default();
    assert!(message.contains("panicked"), "{message}");
    assert!(db.checkpoint().is_err(), "writes stay fenced until reopen");
    for i in 0..20 {
        assert!(db.get("docs", &format!("r{i}")).unwrap().is_some());
    }
    drop(db);
    let reopened = Db::open(&path).unwrap();
    for i in 0..20 {
        assert!(reopened.get("docs", &format!("r{i}")).unwrap().is_some());
    }
    reopened.checkpoint().unwrap();
}

/// E06. When the checkpoint worker cannot take a job, an explicit
/// checkpoint does the work itself.
#[test]
fn explicit_checkpoint_without_a_worker_still_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create_with(
        dir.path().join("e06-no-worker.esql"),
        quiet_opts(Durability::Fast),
    )
    .unwrap();
    value_table(&db);
    for i in 0..20 {
        db.insert("docs", value_record(&format!("r{i}"), i))
            .unwrap();
    }
    let segments_before = db.shared.state.read().unwrap().segments.len();
    // Simulate a worker that is gone: nothing receives jobs any more.
    *db.shared.checkpoint_tx.lock().unwrap() = None;
    db.checkpoint().unwrap();
    let state = db.shared.state.read().unwrap();
    assert!(
        state.index.delta.is_empty(),
        "checkpoint did not drain the delta"
    );
    assert!(state.segments.len() > segments_before);
}

/// E06. A panicking derived-index publication is reported without fencing
/// canonical writes: derived indexes are disposable.
#[test]
fn derived_worker_panic_does_not_fence_writes() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create_with(
        dir.path().join("e06-derived.esql"),
        quiet_opts(Durability::Fast),
    )
    .unwrap();
    tagged_table(&db);
    for i in 0..20 {
        db.insert("docs", tagged(format!("r{i}"), format!("t{}", i % 3)))
            .unwrap();
    }
    db.shared.faults.panic_once("derived_job");
    let _ = db.checkpoint();
    let message = db.last_maintenance_error().unwrap_or_default();
    assert!(message.contains("panicked"), "{message}");
    db.insert("docs", tagged("after".into(), "t0".into()))
        .unwrap();
    db.checkpoint().unwrap();
}

/// E06. A panic while the state write lock is held used to poison it, and
/// every later `.unwrap()` on the lock panicked in turn. Now writes are
/// fenced and reads keep working.
#[test]
fn poisoned_state_lock_fences_instead_of_cascading() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create_with(
        dir.path().join("e06-poison.esql"),
        quiet_opts(Durability::Fast),
    )
    .unwrap();
    value_table(&db);
    db.insert("docs", value_record("before", 1)).unwrap();
    let shared = db.shared.clone();
    let _ = std::thread::spawn(move || {
        let _state = shared.state.write().unwrap();
        panic!("injected panic while holding the state lock");
    })
    .join();
    assert!(db.shared.state.is_poisoned());
    assert!(db.get("docs", "before").unwrap().is_some());
    assert_eq!(count_rows(&db, "docs"), 1);
    assert!(matches!(
        db.insert("docs", value_record("after", 2)),
        Err(Error::CommitUnknown(_))
    ));
    assert!(db.write_fence().is_some());
}

/// E06/S04. A panic indexing one vector is contained: the worker survives
/// and, since it now holds the state lock only for reading, nothing is
/// poisoned and writes continue.
#[test]
fn vector_worker_panic_is_contained() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create_with(
        dir.path().join("e06-vector.esql"),
        quiet_opts(Durability::Fast),
    )
    .unwrap();
    db.create_table(TableSchema::new(
        "docs",
        vec![Column::vector("embedding", 2)],
    ))
    .unwrap();
    db.create_vector_index(
        "docs",
        "embedding",
        crate::VectorIndexOptions {
            mode: crate::IndexingMode::Async,
            ..Default::default()
        },
    )
    .unwrap();
    db.shared.faults.panic_once("vector_job");
    for (id, vector) in [("v1", vec![1.0, 0.0]), ("v2", vec![0.0, 1.0])] {
        let mut record = Record::new();
        record.insert("id", Value::Text(id.into()));
        record.insert("embedding", Value::Vector(vector));
        db.insert("docs", record).unwrap();
    }
    let deadline = Instant::now() + DEADLINE;
    while db.shared.vector_backlog.load(AtomicOrdering::SeqCst) > 0 {
        assert!(Instant::now() < deadline, "vector jobs never finished");
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(!db.shared.state.is_poisoned());
    assert!(db.shared.vector_worker_alive.load(AtomicOrdering::Acquire));
    assert!(db
        .last_maintenance_error()
        .unwrap_or_default()
        .contains("vector indexing panicked"));
    let mut record = Record::new();
    record.insert("id", Value::Text("v3".into()));
    record.insert("embedding", Value::Vector(vec![1.0, 1.0]));
    db.insert("docs", record).unwrap();
}

/// E06. A panicking maintenance job is counted and the worker keeps serving.
#[test]
fn maintenance_job_panic_keeps_the_worker_alive() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create(dir.path().join("e06-maintenance.esql")).unwrap();
    value_table(&db);
    db.shared.faults.panic_once("maintenance_job");
    let send = |db: &Db| {
        db.shared
            .maintenance_tx
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .send(MaintenanceJob::Compact)
            .unwrap();
    };
    send(&db);
    let deadline = Instant::now() + DEADLINE;
    while db.maintenance_stats().maintenance_panics == 0 {
        assert!(Instant::now() < deadline, "the job never ran");
        std::thread::sleep(Duration::from_millis(2));
    }
    // Read the counter before sending: a fast worker can run the job between
    // the send and the read, and the wait would then expect one hit too many.
    let hits = db.shared.faults.hits("maintenance_job");
    send(&db);
    let deadline = Instant::now() + DEADLINE;
    while db.shared.faults.hits("maintenance_job") == hits {
        assert!(
            Instant::now() < deadline,
            "the worker stopped after a panic"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(db
        .shared
        .maintenance_worker_alive
        .load(AtomicOrdering::Acquire));
    assert_eq!(db.maintenance_stats().maintenance_panics, 1);
}

/// E06. After a failed background checkpoint the thawed generation counts
/// toward the soft threshold again, so the retry is prompt.
#[test]
fn failed_checkpoint_keeps_the_soft_trigger() {
    let dir = tempfile::tempdir().unwrap();
    let mut opts = quiet_opts(Durability::Fast);
    opts.memtable_max_bytes = 32 * 1024;
    let db = Db::create_with(dir.path().join("e06-trigger.esql"), opts).unwrap();
    value_table(&db);
    db.shared
        .primary_test_fail_before_manifest_rename
        .store(true, AtomicOrdering::Release);
    let mut i = 0;
    while db.maintenance_stats().checkpoint_failures == 0 {
        db.insert("docs", value_record(&format!("r{i:06}"), i))
            .unwrap_or_default();
        i += 1;
        assert!(i < 1_000_000, "no checkpoint failed");
    }
    db.shared
        .primary_test_fail_before_manifest_rename
        .store(false, AtomicOrdering::Release);
    wait_for_background_checkpoint(&db.shared).ok();
    assert!(
        db.shared.commit.lock().memtable_bytes > 0,
        "the thawed generation no longer counts toward the threshold"
    );
}

/// E08. Recovery replaying more than the index-delta pool used to refuse a
/// writable open with `MemoryLimit`, although the memory was already used.
#[test]
fn writable_open_over_the_pool_consolidates_instead_of_refusing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("e08.esql");
    let mut large = quiet_opts(Durability::Fast);
    large.memtable_max_bytes = 512 * 1024 * 1024;
    {
        let db = Db::create_with(&path, large).unwrap();
        tagged_table(&db);
        let mut txn = db.begin();
        for i in 0..20_000u64 {
            txn.insert(
                "docs",
                tagged(format!("r{i:08}"), format!("tag-value-{i:08}")),
            )
            .unwrap();
        }
        txn.commit().unwrap();
        // Dropped without a checkpoint: everything is replayed on open.
    }
    let mut small = quiet_opts(Durability::Fast);
    small.memory.index_delta_pool_bytes = 256 * 1024;

    let read_only = DbOptions {
        read_only: true,
        ..small.clone()
    };
    assert!(matches!(
        Db::open_with(&path, read_only),
        Err(Error::MemoryLimit(_))
    ));

    let db = Db::open_with(&path, small).unwrap();
    assert!(db.shared.state.read().unwrap().index.delta.is_empty());
    assert_eq!(count_rows(&db, "docs"), 20_000);
    db.insert("docs", tagged("after".into(), "x".into()))
        .unwrap();
    drop(db);
    assert!(crate::check(&path).unwrap().is_ok());
}

fn segment_files(path: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(path.join(SEGMENTS_DIR))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn filled(path: &std::path::Path) -> Db {
    let db = Db::create_with(path, quiet_opts(Durability::Fast)).unwrap();
    value_table(&db);
    for i in 0..200 {
        db.insert("docs", value_record(&format!("r{i:04}"), i))
            .unwrap();
    }
    db.checkpoint().unwrap();
    for i in 0..100 {
        db.delete("docs", &format!("r{i:04}")).unwrap();
    }
    db.checkpoint().unwrap();
    db
}

/// E09. A compaction failing mid-copy used to leave its partial segment,
/// possibly as large as the database, until the next open.
#[test]
fn failed_compaction_leaves_no_partial_output() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("e09-partial.esql");
    let db = filled(&path);
    let before = segment_files(&path);
    db.shared.faults.fail_once("compaction_mid_copy");
    assert!(db.compact().is_err());
    assert_eq!(segment_files(&path), before);
    assert!(!path.join(INDEXES_DIR).join("blob-gc.refs.tmp").exists());
    assert!(!path.join(INDEXES_DIR).join("primary.pidx.tmp").exists());
    // Nothing was published, so nothing was fenced: compaction can retry.
    db.compact().unwrap();
    assert_eq!(count_rows(&db, "docs"), 100);
}

/// E09. Compaction refuses to start when the disk cannot hold its output.
#[test]
fn compaction_refuses_without_free_space() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("e09-space.esql");
    let db = filled(&path);
    let before = segment_files(&path);
    db.shared.faults.fail_once("compaction_free_space");
    let error = db.compact().unwrap_err();
    assert!(error.to_string().contains("free space"), "{error}");
    assert_eq!(segment_files(&path), before);
    db.insert("docs", value_record("after", 1)).unwrap();
}

/// E09. Temporary files a crash leaves behind are removed on open; database
/// files are untouched.
#[test]
fn open_sweeps_stale_temporary_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("e09-sweep.esql");
    drop(filled(&path));
    let segments = segment_files(&path);
    let stray = [
        path.join(INDEXES_DIR)
            .join("tmp")
            .join("paged-sort-01J.run"),
        path.join(INDEXES_DIR)
            .join("tmp")
            .join("paged-merge-01J.run"),
        path.join(INDEXES_DIR).join("blob-gc.refs.tmp"),
        path.join(INDEXES_DIR).join("primary-L0-01J.pidx.bulk.tmp"),
        path.join(INDEXES_DIR).join("primary.pidx.tmp"),
        path.join(SEGMENTS_DIR).join("000099.seg.bulk.tmp"),
    ];
    fs::create_dir_all(path.join(INDEXES_DIR).join("tmp")).unwrap();
    for file in &stray {
        fs::write(file, b"left by a crash").unwrap();
    }
    let db = Db::open(&path).unwrap();
    for file in &stray {
        assert!(!file.exists(), "{} survived the open", file.display());
    }
    assert_eq!(segment_files(&path), segments);
    assert_eq!(count_rows(&db, "docs"), 100);
}

/// E09. A shared spill directory keeps fresh files: another process may be
/// using them.
#[test]
fn shared_spill_directory_keeps_recent_files() {
    let dir = tempfile::tempdir().unwrap();
    let spill = dir.path().join("spill");
    fs::create_dir_all(&spill).unwrap();
    let fresh = spill.join("query-01J.run");
    let foreign = spill.join("someone-else.tmp");
    fs::write(&fresh, b"in use").unwrap();
    fs::write(&foreign, b"not ours").unwrap();
    let mut opts = quiet_opts(Durability::Fast);
    opts.memory.spill_directory = Some(spill.clone());
    drop(Db::create_with(dir.path().join("e09-spill.esql"), opts).unwrap());
    let mut opts = quiet_opts(Durability::Fast);
    opts.memory.spill_directory = Some(spill.clone());
    drop(Db::open_with(dir.path().join("e09-spill.esql"), opts).unwrap());
    assert!(fresh.exists());
    assert!(foreign.exists());
}

/// E10. An explicit checkpoint waiting for maintenance memory (held by a
/// vector run merge) used to wait with the commit mutex held, stalling every
/// commit for the whole merge.
#[test]
fn explicit_maintenance_waiting_for_memory_does_not_stall_commits() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(
        Db::create_with(dir.path().join("e10.esql"), quiet_opts(Durability::Fast)).unwrap(),
    );
    value_table(&db);
    db.insert("docs", value_record("seed", 0)).unwrap();
    // What a running vector merge holds: plain maintenance-pool memory.
    let pool = db.shared.opts.memory.maintenance_pool_bytes;
    let merge_memory = db
        .shared
        .memory_governor
        .acquire(crate::memory::MemoryPool::Maintenance, pool / 2);

    let checkpoint_db = db.clone();
    let checkpoint = std::thread::spawn(move || checkpoint_db.checkpoint());
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !checkpoint.is_finished(),
        "checkpoint should wait for memory"
    );

    with_deadline("commits during a waiting checkpoint", DEADLINE, {
        let db = db.clone();
        move || {
            for i in 0..50 {
                db.insert("docs", value_record(&format!("w{i}"), i))
                    .unwrap();
            }
        }
    });
    drop(merge_memory);
    with_deadline("checkpoint after the merge", DEADLINE, move || {
        checkpoint.join().unwrap()
    })
    .unwrap();
    assert_eq!(count_rows(&db, "docs"), 51);
}

fn searchable_db(path: &std::path::Path, opts: DbOptions, rows: usize, dim: usize) -> Db {
    let db = Db::create_with(path, opts).unwrap();
    db.create_table(TableSchema::new(
        "docs",
        vec![
            Column::new("body", ColumnType::Text),
            Column::new("label", ColumnType::Text),
            Column::vector("embedding", dim),
        ],
    ))
    .unwrap();
    db.create_text_index("docs", "body").unwrap();
    db.create_vector_index("docs", "embedding", crate::VectorIndexOptions::default())
        .unwrap();
    let mut txn = db.begin();
    for i in 0..rows {
        let mut record = Record::new();
        record.insert("id", Value::Text(format!("d{i:06}")));
        record.insert(
            "body",
            Value::Text(format!("document number {i} about topic{}", i % 13)),
        );
        record.insert("label", Value::Text(format!("l{}", i % 5)));
        record.insert("embedding", Value::Vector(unit_vector(i, dim)));
        txn.insert("docs", record).unwrap();
        if i % 2_000 == 1_999 {
            txn.commit().unwrap();
            txn = db.begin();
        }
    }
    txn.commit().unwrap();
    db
}

fn unit_vector(i: usize, dim: usize) -> Vec<f32> {
    // A hash of (i, d): distinct rows get distinct vectors.
    let mut v: Vec<f32> = (0..dim)
        .map(|d| {
            let mut x = (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (d as u64 + 1);
            x ^= x >> 33;
            x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
            x ^= x >> 33;
            (x % 10_000) as f32 / 10_000.0 + 0.001
        })
        .collect();
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.iter_mut().for_each(|x| *x /= norm);
    v
}

fn vector_ids(db: &Db, query: &[f32]) -> Vec<String> {
    db.search_vector("docs", "embedding", query, 10, &Default::default())
        .unwrap()
        .into_iter()
        .map(|hit| hit.id)
        .collect()
}

fn text_ids(db: &Db) -> Vec<String> {
    db.search_text("docs", "body", "topic7", 10, None)
        .unwrap()
        .into_iter()
        .map(|hit| hit.id)
        .collect()
}

fn vector_and_text_files(path: &std::path::Path) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::new();
    for dir in [VECTORS_DIR, INDEXES_DIR] {
        for entry in fs::read_dir(path.join(dir)).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".vidx") || name.ends_with(".vidx.run") || name.contains(".tidx") {
                names.insert(name);
            }
        }
    }
    names
}

/// S02. A plain compaction used to drop every BM25 and vector index and
/// rebuild them from scratch.
#[test]
fn plain_compaction_keeps_vector_and_text_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s02-keep.esql");
    let db = searchable_db(&path, quiet_opts(Durability::Fast), 600, 8);
    for i in 0..100 {
        db.delete("docs", &format!("d{i:06}")).unwrap();
    }
    db.checkpoint().unwrap();
    let query = unit_vector(321, 8);
    let vectors_before = vector_ids(&db, &query);
    let text_before = text_ids(&db);
    let files_before = vector_and_text_files(&path);

    db.compact().unwrap();
    assert_eq!(vector_ids(&db, &query), vectors_before);
    assert_eq!(text_ids(&db), text_before);
    let files_after = vector_and_text_files(&path);
    assert!(
        files_before.is_subset(&files_after),
        "compaction rewrote derived runs: before {files_before:?}, after {files_after:?}"
    );
    drop(db);
    let reopened = Db::open(&path).unwrap();
    assert_eq!(vector_ids(&reopened, &query), vectors_before);
    assert_eq!(text_ids(&reopened), text_before);
}

/// S02. Searches during a compaction used to fail with "no vector index"
/// because the indexes were cleared before the rebuild. Checked at two
/// points: mid-copy, and after the new canonical generation went live.
#[test]
fn searches_keep_working_during_a_compaction() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s02-during.esql");
    let db = Arc::new(searchable_db(&path, quiet_opts(Durability::Fast), 400, 8));
    let query = unit_vector(200, 8);
    for (round, point) in ["compaction_mid_copy", "compaction_before_derived"]
        .into_iter()
        .enumerate()
    {
        // Leave something for the compaction to reclaim.
        for i in 0..50 {
            db.delete("docs", &format!("d{:06}", round * 50 + i))
                .unwrap();
        }
        db.checkpoint().unwrap();
        let expected = vector_ids(&db, &query);
        let pause = db.shared.faults.pause(point);
        let compacting = {
            let db = db.clone();
            std::thread::spawn(move || db.compact())
        };
        assert!(pause.wait_reached(DEADLINE), "{point} not reached");
        let searched = {
            let db = db.clone();
            let query = query.clone();
            with_deadline("search during compaction", DEADLINE, move || {
                (
                    db.search_vector("docs", "embedding", &query, 10, &Default::default())
                        .map(|hits| hits.into_iter().map(|hit| hit.id).collect::<Vec<_>>()),
                    db.search_text("docs", "body", "topic7", 10, None),
                )
            })
        };
        assert_eq!(
            searched.0.as_ref().ok(),
            Some(&expected),
            "at {point}: {:?}",
            searched.0
        );
        assert!(
            searched.1.as_ref().is_ok_and(|hits| !hits.is_empty()),
            "at {point}: {:?}",
            searched.1.as_ref().err()
        );
        drop(pause);
        with_deadline("compaction", DEADLINE, move || compacting.join().unwrap()).unwrap();
        assert_eq!(vector_ids(&db, &query), expected);
    }
}

/// S02/S04. Building a graph larger than the maintenance pool used to fail
/// with `MemoryLimit`: on a DDL rewrite that fenced writes, and CREATE
/// VECTOR INDEX refused outright. It is now built as bounded runs.
#[test]
fn vector_indexes_larger_than_the_maintenance_pool_build_as_runs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s02-large.esql");
    let mut opts = quiet_opts(Durability::Fast);
    opts.memory.maintenance_pool_bytes = 2 * 1024 * 1024;
    opts.memory.index_delta_pool_bytes = 2 * 1024 * 1024;
    let rows = 6_000;
    let dim = 64; // ~1.5 MiB of raw vectors plus graph links: over half the pool
    let db = Db::create_with(&path, opts.clone()).unwrap();
    db.create_table(TableSchema::new(
        "docs",
        vec![
            Column::new("label", ColumnType::Text),
            Column::vector("embedding", dim),
        ],
    ))
    .unwrap();
    let mut txn = db.begin();
    for i in 0..rows {
        let mut record = Record::new();
        record.insert("id", Value::Text(format!("d{i:06}")));
        record.insert("label", Value::Text(format!("l{}", i % 5)));
        record.insert("embedding", Value::Vector(unit_vector(i, dim)));
        txn.insert("docs", record).unwrap();
        if i % 1_000 == 999 {
            txn.commit().unwrap();
            txn = db.begin();
        }
    }
    txn.commit().unwrap();
    db.checkpoint().unwrap();

    db.create_vector_index("docs", "embedding", crate::VectorIndexOptions::default())
        .unwrap();
    assert!(
        db.maintenance_stats().vector_runs >= 2,
        "the build should have been split into runs"
    );
    let query = unit_vector(4_321, dim);
    let hits = vector_ids(&db, &query);
    assert_eq!(hits.first().map(String::as_str), Some("d004321"));

    // A DDL rewrite rebuilds derived indexes the same bounded way.
    db.rename_column("docs", "label", "tag").unwrap();
    assert!(db.write_fence().is_none(), "{:?}", db.write_fence());
    assert_eq!(
        vector_ids(&db, &query).first().map(String::as_str),
        Some("d004321")
    );
    let mut after = Record::new();
    after.insert("id", Value::Text("after".into()));
    after.insert("embedding", Value::Vector(unit_vector(1, dim)));
    db.insert("docs", after).unwrap();
    drop(db);
    let reopened = Db::open_with(&path, opts).unwrap();
    assert_eq!(
        vector_ids(&reopened, &query).first().map(String::as_str),
        Some("d004321")
    );
}

/// S01. Closing used to wait for a running automatic compaction to rewrite
/// the whole database. It is now cancelled, leaving nothing behind.
#[test]
fn closing_cancels_a_running_automatic_compaction() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s01-close.esql");
    let db = filled(&path);
    let segments = segment_files(&path);
    let pause = db.shared.faults.pause("compaction_mid_copy");
    // Queue an automatic compaction directly (its policy is disabled here).
    db.shared
        .auto_compaction_state
        .lock()
        .unwrap()
        .estimated_reclaimable_bytes = u64::MAX;
    let shared = db.shared.clone();
    let compacting =
        std::thread::spawn(move || Db::rewrite_segments_shared(&shared, &Rewrite::None));
    assert!(pause.wait_reached(DEADLINE));
    db.shared
        .stability
        .closing
        .store(true, AtomicOrdering::Release);
    drop(pause);
    let result = with_deadline("cancelled compaction", DEADLINE, move || {
        compacting.join().unwrap()
    });
    let error = result.expect_err("a closing database must stop compacting");
    assert!(error.to_string().contains("closing"), "{error}");
    assert_eq!(segment_files(&path), segments, "partial output left behind");
    assert!(!auto_compaction_needed(&db.shared));
    drop(db);
    let reopened = Db::open(&path).unwrap();
    assert_eq!(count_rows(&reopened, "docs"), 100);
}

/// What every test below checks after a panic with an engine lock held:
/// writes are fenced (and say which lock), nothing panics in turn, reads
/// keep working, and a reopen recovers a writable database.
fn assert_fenced_then_recovers(db: Db, path: &std::path::Path, lock: &str, opts: DbOptions) {
    let fence = db.write_fence().expect("writes must be fenced");
    assert!(fence.contains(&format!("the {lock} lock")), "{fence}");
    assert!(matches!(
        db.insert("docs", value_record("after", 2)),
        Err(Error::CommitUnknown(_))
    ));
    assert!(db
        .create_table(TableSchema::new(
            "other",
            vec![Column::new("n", ColumnType::Int64)],
        ))
        .is_err());
    assert!(db.checkpoint().is_err());
    assert!(db.get("docs", "before").unwrap().is_some());
    assert_eq!(count_rows(&db, "docs"), 1);
    let path = path.to_owned();
    with_deadline(
        "close and reopen after a poisoned lock",
        DEADLINE,
        move || {
            drop(db);
            let reopened = Db::open_with(&path, opts).unwrap();
            assert!(reopened.write_fence().is_none());
            assert!(reopened.get("docs", "before").unwrap().is_some());
            reopened.insert("docs", value_record("after", 2)).unwrap();
            assert_eq!(count_rows(&reopened, "docs"), 2);
        },
    );
}

/// A panic inside a DDL used to poison the DDL mutex without fencing
/// anything: every later DDL, bulk load and backup panicked on `.unwrap()`
/// while `write_fence()` reported a healthy database.
#[test]
fn panic_during_ddl_fences_writes_instead_of_cascading() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ddl-panic.esql");
    let opts = quiet_opts(Durability::Fast);
    let db = Db::create_with(&path, opts.clone()).unwrap();
    value_table(&db);
    db.insert("docs", value_record("before", 1)).unwrap();
    db.faults().panic_once("ddl_locked");
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        db.create_table(TableSchema::new(
            "victim",
            vec![Column::new("n", ColumnType::Int64)],
        ))
    }));
    assert!(
        panicked.is_err(),
        "the injected panic must reach the caller"
    );
    assert!(db.shared.ddl.is_poisoned());
    assert_fenced_then_recovers(db, &path, "ddl", opts);
}

/// The Fast/Balanced commit mutex is a parking_lot mutex, which never
/// poisons: a panic while holding it outside a commit (here an explicit
/// checkpoint) used to leave no trace at all. Safe mode is checked too.
#[test]
fn panic_holding_the_commit_mutex_fences_writes_in_every_mode() {
    for durability in [Durability::Safe, Durability::Balanced, Durability::Fast] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("commit-panic.esql");
        let opts = quiet_opts(durability);
        let db = Db::create_with(&path, opts.clone()).unwrap();
        value_table(&db);
        db.insert("docs", value_record("before", 1)).unwrap();
        db.faults().panic_once("maintenance_commit_locked");
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| db.checkpoint()));
        assert!(
            panicked.is_err(),
            "{durability:?}: the injected panic must reach the caller"
        );
        assert!(db.shared.commit.panicked(), "{durability:?}");
        assert!(!db.shared.ddl.is_poisoned(), "{durability:?}");
        assert_fenced_then_recovers(db, &path, "commit", opts);
    }
}

/// The ordinary path stays unfenced: no lock is reported after normal use.
#[test]
fn no_lock_is_reported_poisoned_after_normal_use() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create_with(
        dir.path().join("healthy.esql"),
        quiet_opts(Durability::Balanced),
    )
    .unwrap();
    value_table(&db);
    for i in 0..100 {
        db.insert("docs", value_record(&format!("r{i}"), i))
            .unwrap();
    }
    db.checkpoint().unwrap();
    db.compact().unwrap();
    assert_eq!(db.shared.poisoned_lock(), None);
    assert!(db.write_fence().is_none());
}

/// A maintenance error recorded while an explicit checkpoint holds the
/// commit mutex makes the scheduler refuse, so the checkpoint runs inline.
/// The error must still be reported by that checkpoint (its derived phase
/// collects it), not left behind to fail the next unrelated commit after
/// the checkpoint returned `Ok`.
#[test]
fn explicit_checkpoint_reports_an_error_recorded_while_it_runs() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(
        Db::create_with(
            dir.path().join("stale-checkpoint-error.esql"),
            quiet_opts(Durability::Fast),
        )
        .unwrap(),
    );
    value_table(&db);
    for i in 0..20 {
        db.insert("docs", value_record(&format!("r{i}"), i))
            .unwrap();
    }
    let pause = db.shared.faults.pause("checkpoint_commit_locked");
    let checkpoint_db = db.clone();
    let checkpoint = std::thread::spawn(move || checkpoint_db.checkpoint());
    assert!(pause.wait_reached(DEADLINE));
    // What a concurrent commit records when its post-commit maintenance
    // fails after this checkpoint collected earlier errors.
    db.shared.background_checkpoint.lock().unwrap().last_error =
        Some("post-commit maintenance failed: injected".into());
    drop(pause);

    let error = checkpoint.join().unwrap().unwrap_err();
    assert!(error.to_string().contains("injected"), "{error}");
    db.insert("docs", value_record("after", 99))
        .expect("the error was reported once, by the checkpoint");
    db.checkpoint().unwrap();
    assert_eq!(count_rows(&db, "docs"), 21);
}

/// Waiting for an execution slot counts against the statement's deadline.
#[test]
fn a_statement_waiting_for_a_slot_honours_its_deadline() {
    let slots = StatementSlots::new(1);
    let held = slots.acquire().unwrap();
    let control = crate::QueryControl::with_timeout(Duration::from_millis(20)).unwrap();
    let waited = control.run(|| slots.acquire().map(|_| ()));
    assert!(matches!(waited, Err(Error::QueryInterrupted(_))));
    drop(held);
    assert!(slots.acquire().unwrap().is_some(), "the slot was returned");
}

/// The automatic reserve must not take over a small volume.
#[test]
fn the_automatic_reserve_scales_down_with_the_disk() {
    let mib = 1024 * 1024;
    assert_eq!(automatic_reserve(500 * 1024 * mib), 64 * mib);
    assert_eq!(automatic_reserve(100 * mib), 5 * mib);
    assert_eq!(automatic_reserve(0), 0);
}

/// By default the temporary files may take as much as they leave free.
#[test]
fn the_automatic_spill_limit_is_half_of_the_free_disk() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create(dir.path().join("spill.esql")).unwrap();
    let free = 1024 * AUTOMATIC_DISK_MARGIN;
    let sample = || {
        *db.shared.spill_space_sample.0.lock_unpoisoned() = Some((
            Instant::now() + DEADLINE,
            Some(DiskSpace {
                free,
                total: 2 * free,
            }),
        ));
    };
    sample();
    db.charge_query_spill(free).unwrap();
    assert!(matches!(
        db.charge_query_spill(1),
        Err(Error::MemoryLimit(_))
    ));
    db.release_query_spill(free + 1);
    // An almost full disk still leaves room for ordinary queries.
    *db.shared.spill_space_sample.0.lock_unpoisoned() = Some((
        Instant::now() + DEADLINE,
        Some(DiskSpace {
            free: 0,
            total: free,
        }),
    ));
    db.charge_query_spill(AUTOMATIC_DISK_MARGIN).unwrap();
    db.release_query_spill(AUTOMATIC_DISK_MARGIN);
}

/// A commit may land between taking a snapshot and opening its range: the
/// index already forgot the old values, so the candidates must also hold the
/// rows changed since. Forced here because the window is too small to hit.
#[test]
fn range_candidates_cover_a_snapshot_older_than_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create(dir.path().join("range.esql")).unwrap();
    db.query("CREATE TABLE t (n int64)").unwrap();
    db.query("CREATE INDEX ON t (n)").unwrap();
    let list: Vec<String> = (0..2_000).map(|n| format!("({n})")).collect();
    db.query(&format!("INSERT INTO t (n) VALUES {}", list.join(", ")))
        .unwrap();
    let range = IndexReach::Range {
        column: "n".into(),
        lo: Some(Value::Int64(100)),
        hi: Some(Value::Int64(149)),
    };
    let listed = IndexReach::Values {
        column: "n".into(),
        values: (100..150).map(Value::Int64).collect(),
    };
    let candidates = |snapshot: &Snapshot, reach: &IndexReach| {
        db.index_candidates_at(snapshot, "t", std::slice::from_ref(reach), None)
            .unwrap()
            .expect("a narrow reach")
            .1
    };
    let visible = |snapshot: &Snapshot, ids: &[String]| {
        db.rows_by_ids_at(snapshot, "t", ids, None, 10_000, None, true)
            .unwrap()
            .rows
            .len()
    };
    let old = db.snapshot();
    let before = candidates(&old, &range);
    assert_eq!(before.len(), 50);
    db.query("UPDATE t SET n = 5000 WHERE n >= 100 AND n < 120")
        .unwrap();
    db.query("DELETE FROM t WHERE n >= 120 AND n < 130")
        .unwrap();
    db.query("INSERT INTO t (n) VALUES (101)").unwrap();
    for _ in 0..2 {
        for reach in [&range, &listed] {
            let after = candidates(&old, reach);
            assert!(before.iter().all(|id| after.contains(id)));
            // The row inserted later is a candidate but not visible.
            assert_eq!((after.len(), visible(&old, &after)), (51, 50));
            assert_eq!(candidates(&db.snapshot(), reach).len(), 21);
        }
        db.checkpoint().unwrap();
    }
}
