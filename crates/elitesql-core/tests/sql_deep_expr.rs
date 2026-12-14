//! E01 (plan 2026-12-13): long flat AND/OR chains.
//!
//! A chain of N terms used to parse into a left-deep binary tree whose every
//! traversal (bind, resolve, evaluate, EXPLAIN, clone, drop) recursed N
//! levels. 15 000 terms overflowed an 8 MiB stack and aborted the host
//! process; an embedded caller cannot catch that. Chains are now n-ary and
//! the total number of predicate terms per statement is bounded.

mod common;

use common::run_on_small_stack;
use elitesql_core::{Db, Error, QueryOutput, Value};
use tempfile::TempDir;

/// The stack of a Python worker thread on macOS.
const SMALL_STACK: usize = 512 * 1024;
const TERMS: usize = 100_000;

fn seeded() -> (TempDir, Db) {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create(dir.path().join("deep.esql")).unwrap();
    db.query("CREATE TABLE t (a int64, b int64)").unwrap();
    for i in 0..20 {
        db.query(&format!("INSERT INTO t (a, b) VALUES ({i}, {})", i % 3))
            .unwrap();
    }
    (dir, db)
}

fn chain(op: &str, terms: usize, term: impl Fn(usize) -> String) -> String {
    let mut out = String::with_capacity(terms * 12);
    for i in 0..terms {
        if i > 0 {
            out.push(' ');
            out.push_str(op);
            out.push(' ');
        }
        out.push_str(&term(i));
    }
    out
}

fn count(output: QueryOutput) -> i64 {
    match output {
        QueryOutput::Rows { rows, .. } => match rows[0][0] {
            Value::Int64(n) => n,
            ref other => panic!("unexpected count {other:?}"),
        },
        other => panic!("unexpected output {other:?}"),
    }
}

fn affected(output: QueryOutput) -> u64 {
    match output {
        QueryOutput::Affected(n) => n,
        other => panic!("unexpected output {other:?}"),
    }
}

#[test]
fn long_and_chain_runs_on_a_small_stack() {
    run_on_small_stack(SMALL_STACK, || {
        let (_dir, db) = seeded();
        let predicate = chain("AND", TERMS, |_| "a >= 0".into());
        let sql = format!("SELECT count(*) FROM t WHERE {predicate}");
        assert_eq!(count(db.query(&sql).unwrap()), 20);
        let explain = format!("EXPLAIN SELECT a FROM t WHERE {predicate}");
        db.query(&explain).unwrap();
        let update = format!("UPDATE t SET b = 7 WHERE {predicate}");
        assert_eq!(affected(db.query(&update).unwrap()), 20);
    });
}

#[test]
fn long_or_chain_runs_on_a_small_stack() {
    run_on_small_stack(SMALL_STACK, || {
        let (_dir, db) = seeded();
        // The ORM-style batch: `id = ? OR id = ? OR ...`.
        let predicate = chain("OR", TERMS, |i| format!("a = {}", i + 10));
        let sql = format!("SELECT count(*) FROM t WHERE {predicate}");
        assert_eq!(count(db.query(&sql).unwrap()), 10);
        let delete = format!("DELETE FROM t WHERE {predicate}");
        assert_eq!(affected(db.query(&delete).unwrap()), 10);
        assert_eq!(count(db.query("SELECT count(*) FROM t").unwrap()), 10);
    });
}

#[test]
fn mixed_chains_inside_parentheses_and_having() {
    run_on_small_stack(SMALL_STACK, || {
        let (_dir, db) = seeded();
        let ors = chain("OR", 20_000, |i| format!("a = {i}"));
        let ands = chain("AND", 20_000, |_| "b >= 0".into());
        let sql = format!("SELECT count(*) FROM t WHERE ({ors}) AND ({ands}) AND NOT (a = 3)");
        assert_eq!(count(db.query(&sql).unwrap()), 19);
        let having = chain("OR", 20_000, |i| format!("b = {}", i % 3));
        let grouped = format!("SELECT b, count(*) FROM t GROUP BY b HAVING {having}");
        match db.query(&grouped).unwrap() {
            QueryOutput::Rows { rows, .. } => assert_eq!(rows.len(), 3),
            other => panic!("unexpected output {other:?}"),
        }
    });
}

#[test]
fn cached_statement_clone_and_drop_stay_shallow() {
    run_on_small_stack(SMALL_STACK, || {
        let (_dir, db) = seeded();
        // Small enough for the parse cache, so the second run clones it.
        let predicate = chain("OR", 4_000, |i| format!("a = {i}"));
        let sql = format!("SELECT count(*) FROM t WHERE {predicate}");
        for _ in 0..3 {
            assert_eq!(count(db.query(&sql).unwrap()), 20);
        }
    });
}

#[test]
fn too_many_predicate_terms_is_a_clean_error() {
    run_on_small_stack(SMALL_STACK, || {
        let (_dir, db) = seeded();
        let predicate = chain("OR", TERMS + 1, |i| format!("a = {i}"));
        let err = db
            .query(&format!("SELECT count(*) FROM t WHERE {predicate}"))
            .unwrap_err();
        assert!(
            matches!(&err, Error::Sql(message) if message.contains("too many")),
            "{err:?}"
        );
    });
}

#[test]
fn chain_inside_a_transaction() {
    run_on_small_stack(SMALL_STACK, || {
        let (_dir, db) = seeded();
        let predicate = chain("OR", 20_000, |i| format!("a = {i}"));
        let mut txn = db.begin();
        let update = format!("UPDATE t SET b = 9 WHERE {predicate}");
        assert_eq!(affected(txn.query(&update).unwrap()), 20);
        txn.commit().unwrap();
    });
}

/// Random chain lengths and operator mixes agree with a direct evaluation.
#[test]
fn random_chains_match_a_direct_evaluation() {
    run_on_small_stack(SMALL_STACK, || {
        let (_dir, db) = seeded();
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move |bound: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % bound
        };
        for _ in 0..25 {
            let terms = 1 + next(30_000) as usize;
            let op = if next(2) == 0 { "AND" } else { "OR" };
            let values: Vec<u64> = (0..terms).map(|_| next(40)).collect();
            let predicate = chain(op, terms, |i| format!("a <> {}", values[i]));
            // a ranges over 0..20; `a <> v` is false only for a == v.
            let expected = (0..20u64)
                .filter(|a| {
                    if op == "AND" {
                        values.iter().all(|v| v != a)
                    } else {
                        values.iter().any(|v| v != a)
                    }
                })
                .count() as i64;
            let sql = format!("SELECT count(*) FROM t WHERE {predicate}");
            assert_eq!(count(db.query(&sql).unwrap()), expected, "{op} x {terms}");
        }
    });
}
