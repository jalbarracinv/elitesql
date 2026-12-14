//! Crash tests with injected faults (plan 2026-12-13, E04 and E08).
//!
//! The parent re-runs this binary as a worker with `ELITESQL_FAULT` set, lets
//! the fault fire, kills the worker with SIGKILL and checks that the database
//! reopens with every acknowledged commit. Needs `--features fault-injection`.
#![cfg(feature = "fault-injection")]

use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use elitesql_core::{
    check, Column, ColumnType, Db, DbOptions, Durability, Record, TableSchema, Value,
};

const ENV_WORKER: &str = "ELITESQL_FAULT_CRASH_WORKER";
const ENV_SCENARIO: &str = "ELITESQL_FAULT_CRASH_SCENARIO";

/// `reopen`: the options of the process that recovers after the crash.
fn opts(scenario: &str, reopen: bool) -> DbOptions {
    let mut opts = DbOptions {
        durability: Durability::Balanced,
        memtable_max_bytes: 32 * 1024,
        ..DbOptions::default()
    };
    opts.auto_compaction.enabled = false;
    if scenario == "slow_checkpoint" {
        // The crashed process ran with a large pool and its checkpoint never
        // finished; the one that recovers has a small pool (a smaller
        // deployment, or `--memory-mib` lowered after the incident).
        opts.memory.index_delta_pool_bytes = if reopen { 64 * 1024 } else { 64 * 1024 * 1024 };
    }
    opts
}

/// Commits rows forever, appending each acknowledged id to an fsync'd log.
/// After a fence it keeps trying (every attempt must be refused).
#[test]
fn fault_crash_worker() {
    let (Ok(dir), Ok(scenario)) = (std::env::var(ENV_WORKER), std::env::var(ENV_SCENARIO)) else {
        return;
    };
    let db = Db::open_or_create_with(&dir, opts(&scenario, false)).unwrap();
    if !db.tables().contains(&"docs".to_string()) {
        db.create_table(TableSchema::new(
            "docs",
            vec![
                Column::new("n", ColumnType::Int64),
                Column::new("tag", ColumnType::Text),
            ],
        ))
        .unwrap();
        db.create_index("docs", "tag", false).unwrap();
    }
    let mut ack = OpenOptions::new()
        .create(true)
        .append(true)
        .open(Path::new(&dir).join("ack.log"))
        .unwrap();
    let mut n: i64 = 0;
    loop {
        // Batches of 100 rows: enough volume in a short run to exceed the
        // small recovery pool.
        let mut txn = db.begin();
        let mut ids = Vec::with_capacity(100);
        let mut staged = Ok(());
        for _ in 0..100 {
            n += 1;
            let id = format!("r{n:09}");
            let mut record = Record::new();
            record.insert("id", Value::Text(id.clone()));
            record.insert("n", Value::Int64(n));
            record.insert("tag", Value::Text(format!("tag-{}", n % 97)));
            if let Err(error) = txn.insert("docs", record) {
                staged = Err(error);
                break;
            }
            ids.push(id);
        }
        match staged.and_then(|()| txn.commit()) {
            Ok(_) => {
                ack.write_all(format!("{}\n", ids.join("\n")).as_bytes())
                    .unwrap();
                ack.sync_data().unwrap();
            }
            Err(_) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

fn run_and_kill(scenario: &str, fault: &str, run_for: Duration) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let db_dir = tmp.path().join("fault.esql");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "fault_crash_worker", "--nocapture"])
        .env(ENV_WORKER, &db_dir)
        .env(ENV_SCENARIO, scenario)
        .env("ELITESQL_FAULT", fault)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(run_for);
    child.kill().unwrap();
    child.wait().unwrap();
    tmp
}

fn assert_recovers(tmp: &tempfile::TempDir, scenario: &str) {
    let db_dir = tmp.path().join("fault.esql");
    let started = Instant::now();
    let db = Db::open_with(&db_dir, opts(scenario, true))
        .unwrap_or_else(|error| panic!("{scenario}: recovery failed: {error}"));
    let acked: Vec<String> = std::fs::read_to_string(db_dir.join("ack.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(
        !acked.is_empty(),
        "{scenario}: the worker acknowledged nothing"
    );
    for id in &acked {
        assert!(
            db.get("docs", id).unwrap().is_some(),
            "{scenario}: acknowledged {id} lost (process crash loses nothing)"
        );
    }
    // Writable again after the reopen re-validated the WAL chain.
    let mut record = Record::new();
    record.insert("id", Value::Text("after-recovery".into()));
    record.insert("n", Value::Int64(-1));
    db.insert("docs", record).unwrap();
    db.checkpoint().unwrap();
    drop(db);
    assert!(
        check(&db_dir).unwrap().is_ok(),
        "{scenario}: check failed after recovery ({:?})",
        started.elapsed()
    );
}

/// E04: the old WAL fails to sync during a rotation, then the process dies.
/// A process kill keeps the page cache, so this cannot show the power-loss
/// hazard itself (the unit test `old_wal_sync_failure_during_rotation_fences_writes`
/// checks the fence); it guards that recovery after the fault path is clean.
#[test]
fn crash_after_old_wal_sync_failure_reopens() {
    if std::env::var(ENV_WORKER).is_ok() {
        return;
    }
    let tmp = run_and_kill("old_wal_sync", "old_wal_sync", Duration::from_millis(1500));
    assert_recovers(&tmp, "old_wal_sync");
}

/// E08: a crash while a slow checkpoint is in flight leaves its whole
/// generation, plus everything after it, to replay. Recovery with a smaller
/// index-delta pool than the crashed process had must still open.
#[test]
fn crash_during_a_slow_checkpoint_reopens_within_the_same_pool() {
    if std::env::var(ENV_WORKER).is_ok() {
        return;
    }
    let tmp = run_and_kill(
        "slow_checkpoint",
        "checkpoint_before_wal_swap:sleep=3000",
        Duration::from_millis(2000),
    );
    assert_recovers(&tmp, "slow_checkpoint");
}
