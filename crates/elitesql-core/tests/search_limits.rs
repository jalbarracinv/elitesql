//! S04/S05 (plan 2026-12-13): search work honours the statement deadline.
//!
//! A BM25 query for a term in every document, and a vector search whose
//! metadata filter matches almost nothing, can each take a long time; neither
//! checked `QueryControl` before.

use std::time::{Duration, Instant};

/// Runs `search` once to time it, then again under a deadline a quarter of
/// that duration. A deadline of zero would be caught when the statement is
/// admitted, before any of the loops these tests are about; this one expires
/// part way through, so only a check inside the search can notice it.
/// Returns `None` when the search is too fast to observe on this machine.
fn interrupted_mid_search<T>(
    mut search: impl FnMut() -> Result<T, Error>,
) -> Option<Result<T, Error>> {
    let started = Instant::now();
    search().unwrap();
    let full = started.elapsed();
    if full < Duration::from_millis(20) {
        eprintln!("search took {full:?}; too fast to interrupt part way, skipping");
        return None;
    }
    let control = QueryControl::with_timeout(full / 4).unwrap();
    Some(control.run(&mut search))
}

use elitesql_core::{
    Column, ColumnType, Db, DbOptions, Error, QueryControl, Record, TableSchema, Value,
    VectorSearchOptions,
};

#[test]
fn a_common_term_search_honours_the_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create(dir.path().join("bm25.esql")).unwrap();
    db.create_table(TableSchema::new(
        "docs",
        vec![Column::new("body", ColumnType::Text)],
    ))
    .unwrap();
    db.create_text_index("docs", "body").unwrap();
    // More postings than the in-memory collection path takes, so the
    // streaming merge runs.
    let mut txn = db.begin();
    for i in 0..40_000 {
        let mut record = Record::new();
        record.insert("id", Value::Text(format!("d{i:06}")));
        record.insert("body", Value::Text(format!("common words in document {i}")));
        txn.insert("docs", record).unwrap();
        if i % 5_000 == 4_999 {
            txn.commit().unwrap();
            txn = db.begin();
        }
    }
    txn.commit().unwrap();
    db.checkpoint().unwrap();

    if let Some(result) =
        interrupted_mid_search(|| db.search_text("docs", "body", "common", 10, None))
    {
        assert!(
            matches!(result, Err(Error::QueryInterrupted(_))),
            "{:?}",
            result.map(|hits| hits.len())
        );
    }
    // Without a deadline the same search completes.
    assert_eq!(
        db.search_text("docs", "body", "common", 10, None)
            .unwrap()
            .len(),
        10
    );
}

#[test]
fn a_selective_filtered_vector_search_honours_the_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create_with(dir.path().join("vector.esql"), DbOptions::default()).unwrap();
    db.create_table(TableSchema::new(
        "docs",
        vec![
            Column::new("tenant", ColumnType::Text),
            Column::vector("embedding", 4),
        ],
    ))
    .unwrap();
    db.create_vector_index("docs", "embedding", Default::default())
        .unwrap();
    let mut txn = db.begin();
    for i in 0..20_000u32 {
        let mut record = Record::new();
        record.insert("id", Value::Text(format!("d{i:05}")));
        let tenant = if i == 19_999 { "small" } else { "big" };
        record.insert("tenant", Value::Text(tenant.into()));
        let f = i as f32;
        record.insert(
            "embedding",
            Value::Vector(vec![1.0 + f, 2.0 + f % 7.0, 3.0 + f % 11.0, 4.0]),
        );
        txn.insert("docs", record).unwrap();
    }
    txn.commit().unwrap();
    let mut filter = Record::new();
    filter.insert("tenant", Value::Text("small".into()));
    let options = VectorSearchOptions {
        filter: Some(filter),
        ..Default::default()
    };
    if let Some(result) = interrupted_mid_search(|| {
        db.search_vector("docs", "embedding", &[1.0, 2.0, 3.0, 4.0], 5, &options)
    }) {
        assert!(
            matches!(result, Err(Error::QueryInterrupted(_))),
            "{:?}",
            result.map(|hits| hits.len())
        );
    }
    let hits = db
        .search_vector("docs", "embedding", &[1.0, 2.0, 3.0, 4.0], 5, &options)
        .unwrap();
    assert!(hits.iter().all(|hit| hit.id == "d19999"));
}
