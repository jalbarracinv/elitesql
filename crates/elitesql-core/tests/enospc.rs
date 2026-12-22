//! E09 (plan 2026-12-13): a real full disk.
//!
//! Runs only when `ELITESQL_ENOSPC_DIR` names a directory on a small,
//! dedicated file system (the nightly workflow mounts a 64 MiB tmpfs);
//! otherwise it returns at once. The test fills that file system through the
//! engine until writes fail, then checks the database stays readable, that a
//! failed compaction gave its space back, and that writes resume once space
//! is freed.

use std::path::PathBuf;

use elitesql_core::{check, Db, DbOptions, Durability, Error, QueryOutput, Value};

/// The tests fill the same small file system: one at a time.
static DISK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn count(db: &Db) -> i64 {
    match db.query("SELECT count(*) FROM t").unwrap() {
        QueryOutput::Rows { rows, .. } => match rows[0][0] {
            Value::Int64(n) => n,
            ref other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_full_disk_degrades_and_recovers() {
    let Ok(root) = std::env::var("ELITESQL_ENOSPC_DIR") else {
        return;
    };
    let _disk = DISK.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = PathBuf::from(root);
    let path = root.join("full.esql");
    let ballast = root.join("ballast");
    let options = DbOptions {
        durability: Durability::Safe,
        memtable_max_bytes: 1024 * 1024,
        // This test is about running out for real, past any reserve.
        min_free_bytes: Some(0),
        ..DbOptions::default()
    };
    // Space set aside now and freed at the end, as an operator would.
    std::fs::write(&ballast, vec![0u8; 4 * 1024 * 1024]).unwrap();
    let db = Db::create_with(&path, options.clone()).unwrap();
    db.query("CREATE TABLE t (body text)").unwrap();
    let body = "z".repeat(4096);
    let mut acknowledged = 0i64;
    let mut failure = None;
    for i in 0..1_000_000 {
        match db.query(&format!(
            "INSERT INTO t (id, body) VALUES ('r{i:08}', '{body}')"
        )) {
            Ok(_) => acknowledged += 1,
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    let failure = failure.expect("the file system never filled up");
    eprintln!("first failure after {acknowledged} rows: {failure}");
    assert!(
        matches!(failure, Error::Io(_) | Error::CommitUnknown(_)),
        "{failure:?}"
    );
    // Reads keep working on a full disk, and nothing acknowledged is lost.
    assert!(count(&db) >= acknowledged);

    // A compaction on the full disk fails up front or part way, and in
    // either case gives back what it wrote.
    let free_before = fs_free(&root);
    let _ = db.compact();
    assert!(
        fs_free(&root) >= free_before,
        "compaction kept partial output"
    );
    drop(db);

    // Free space (a ballast file is the operator deleting something), then
    // reopen: recovery re-validates the WAL and writes resume.
    std::fs::remove_file(&ballast).unwrap();
    let db = Db::open_with(&path, options).unwrap();
    assert!(count(&db) >= acknowledged);
    db.query("INSERT INTO t (id, body) VALUES ('after', 'x')")
        .unwrap();
    drop(db);
    assert!(check(&path).unwrap().is_ok());
}

/// The default reserve stops a filling database before the disk does: no
/// fence, no reopen, and deleting rows is enough to go on.
#[test]
fn the_default_reserve_stops_before_the_disk_is_full() {
    let Ok(root) = std::env::var("ELITESQL_ENOSPC_DIR") else {
        return;
    };
    let _disk = DISK.lock().unwrap_or_else(|poison| poison.into_inner());
    let path = PathBuf::from(root).join("reserve.esql");
    let db = Db::create_with(
        &path,
        DbOptions {
            memtable_max_bytes: 1024 * 1024,
            ..DbOptions::default()
        },
    )
    .unwrap();
    db.query("CREATE TABLE t (body text)").unwrap();
    let body = "z".repeat(4096);
    let failure = (0..1_000_000)
        .find_map(|_| {
            db.query(&format!("INSERT INTO t (body) VALUES ('{body}')"))
                .err()
        })
        .expect("the reserve never applied");
    assert!(matches!(failure, Error::DiskFull(_)), "{failure:?}");
    assert!(db.write_fence().is_none());
    assert!(count(&db) > 0);
    db.query("DELETE FROM t").unwrap();
    drop(db);
    std::fs::remove_dir_all(&path).unwrap();
}

fn fs_free(path: &std::path::Path) -> u64 {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: valid NUL-terminated path and out pointer.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) }, 0);
    #[allow(clippy::unnecessary_cast)]
    let free = (stat.f_bavail as u64) * (stat.f_frsize as u64);
    free
}
