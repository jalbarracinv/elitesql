//! Peak memory of a large DELETE and UPDATE (plan 2026-12-13, S03 gate).
//!
//! UPDATE and DELETE used to materialize the whole table before filtering.
//! The functional tests cannot see memory, so the nightly workflow runs this
//! in two processes and bounds the peak heap of the second:
//!
//! ```text
//! cargo run --release -p elitesql-core --example write_rss -- fill <dir> <rows>
//! ELITESQL_MAX_HEAP_MIB=290 \
//!   cargo run --release -p elitesql-core --example write_rss -- write <dir>
//! ```
//!
//! `write` prints its peak heap and exits non-zero above `ELITESQL_MAX_HEAP_MIB`.
//! Heap, not RSS: RSS also counts the clean mmap pages of every segment the
//! statements read, which the OS reclaims at will and which hid the
//! difference this gate is about.

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

/// Counts live heap bytes and their high-water mark.
struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(live, Ordering::Relaxed);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let moved = unsafe { System.realloc(pointer, layout, new_size) };
        if !moved.is_null() {
            if new_size >= layout.size() {
                let grown = new_size - layout.size();
                let live = LIVE.fetch_add(grown, Ordering::Relaxed) + grown;
                PEAK.fetch_max(live, Ordering::Relaxed);
            } else {
                LIVE.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        moved
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

use elitesql_core::{Db, DbOptions, Durability, QueryOutput};

fn options() -> DbOptions {
    DbOptions {
        durability: Durability::Fast,
        ..DbOptions::default()
    }
}

fn mib(bytes: usize) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn fill(dir: &Path, rows: usize) {
    let db = Db::create_with(dir.join("rss.esql"), options()).unwrap();
    db.query("CREATE TABLE events (ts int64 NOT NULL, kind text, payload text)")
        .unwrap();
    let payload = "p".repeat(400);
    let started = Instant::now();
    let mut txn = db.begin();
    for i in 0..rows {
        txn.query(&format!(
            "INSERT INTO events (ts, kind, payload) VALUES ({i}, 'k{}', '{payload}')",
            i % 3
        ))
        .unwrap();
        if i % 10_000 == 9_999 {
            txn.commit().unwrap();
            txn = db.begin();
        }
    }
    txn.commit().unwrap();
    db.checkpoint().unwrap();
    eprintln!("filled {rows} rows in {:?}", started.elapsed());
}

fn write(dir: &Path) -> bool {
    let db = Db::open_with(dir.join("rss.esql"), options()).unwrap();
    // Measure the statements alone, not the open.
    PEAK.store(LIVE.load(Ordering::Relaxed), Ordering::Relaxed);
    let baseline = LIVE.load(Ordering::Relaxed);
    let started = Instant::now();
    let QueryOutput::Affected(updated) = db
        .query("UPDATE events SET kind = 'x' WHERE kind = 'k1'")
        .unwrap()
    else {
        unreachable!()
    };
    let QueryOutput::Affected(deleted) = db.query("DELETE FROM events WHERE kind = 'k0'").unwrap()
    else {
        unreachable!()
    };
    let heap = mib(PEAK.load(Ordering::Relaxed).saturating_sub(baseline));
    println!(
        "updated={updated} deleted={deleted} elapsed={:?} peak_heap_mib={heap:.1}",
        started.elapsed()
    );
    match std::env::var("ELITESQL_MAX_HEAP_MIB")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
    {
        Some(limit) if heap > limit => {
            eprintln!("peak heap {heap:.1} MiB exceeds the {limit} MiB gate");
            false
        }
        _ => true,
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["fill", dir, rows] => fill(Path::new(dir), rows.parse().expect("row count")),
        ["write", dir] => {
            if !write(Path::new(dir)) {
                std::process::exit(1);
            }
        }
        _ => {
            eprintln!("usage: write_rss fill <dir> <rows> | write_rss write <dir>");
            std::process::exit(2);
        }
    }
}
