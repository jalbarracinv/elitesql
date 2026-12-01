use std::fs;

use elitesql_core::{Column, ColumnType, Db, Record, TableSchema, Value};

#[test]
fn corrupt_secondary_and_text_manifests_rebuild_from_canonical_data() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("corrupt-derived-manifests.esql");
    {
        let db = Db::create(&path).unwrap();
        db.create_table(TableSchema::new(
            "docs",
            vec![
                Column::new("group", ColumnType::Text),
                Column::new("body", ColumnType::Text),
            ],
        ))
        .unwrap();
        db.create_index("docs", "group", false).unwrap();
        db.create_text_index("docs", "body").unwrap();
        let mut txn = db.begin();
        for row in 0..100 {
            let mut record = Record::new();
            record.insert("id", Value::Text(format!("id-{row:03}")));
            record.insert("group", Value::Text("hot".into()));
            record.insert("body", Value::Text("alpha common".into()));
            txn.insert("docs", record).unwrap();
        }
        txn.commit().unwrap();
        db.checkpoint().unwrap();
    }

    let manifests: Vec<_> = fs::read_dir(path.join("indexes"))
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".sidx.runs") || name.ends_with(".tidx.runs"))
        })
        .collect();
    assert_eq!(manifests.len(), 2);
    for manifest in manifests {
        fs::write(manifest, b"damaged").unwrap();
    }

    let reopened = Db::open(&path).unwrap();
    assert_eq!(
        reopened
            .find_eq("docs", "group", &Value::Text("hot".into()))
            .unwrap()
            .len(),
        100
    );
    assert_eq!(
        reopened
            .search_text("docs", "body", "alpha", 200, None)
            .unwrap()
            .len(),
        100
    );
    drop(reopened);

    let reopened_again = Db::open(&path).unwrap();
    assert_eq!(
        reopened_again
            .find_eq("docs", "group", &Value::Text("hot".into()))
            .unwrap()
            .len(),
        100
    );
    assert_eq!(
        reopened_again
            .search_text("docs", "body", "alpha", 200, None)
            .unwrap()
            .len(),
        100
    );
}

#[test]
fn stale_secondary_and_text_manifests_catch_up_incrementally_without_rebuilding_base_runs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("incremental-derived-recovery.esql");
    {
        let db = Db::create(&path).unwrap();
        db.create_table(TableSchema::new(
            "docs",
            vec![
                Column::new("group", ColumnType::Text),
                Column::new("body", ColumnType::Text),
            ],
        ))
        .unwrap();
        db.create_index("docs", "group", false).unwrap();
        db.create_text_index("docs", "body").unwrap();
        let mut txn = db.begin();
        for row in 0..200 {
            let mut record = Record::new();
            record.insert("id", Value::Text(format!("id-{row:03}")));
            record.insert("group", Value::Text("base".into()));
            record.insert("body", Value::Text("alpha baseline".into()));
            txn.insert("docs", record).unwrap();
        }
        txn.commit().unwrap();
        db.checkpoint().unwrap();
    }

    // Snapshot the published derived manifests and base run files at the clean
    // checkpoint generation so we can simulate a crash after subsequent commits.
    let indexes_dir = path.join("indexes");
    let saved_manifests: Vec<(std::path::PathBuf, Vec<u8>)> = fs::read_dir(&indexes_dir)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".sidx.runs") || n.ends_with(".tidx.runs"))
        })
        .map(|p| {
            let bytes = fs::read(&p).unwrap();
            (p, bytes)
        })
        .collect();
    assert_eq!(saved_manifests.len(), 2);

    // Apply inserts, updates, and deletes in new commits (living in the WAL),
    // then restore the older derived manifests to simulate a crash before
    // derived-index consolidation ran.
    {
        let db = Db::open(&path).unwrap();
        let mut txn = db.begin();
        // Update id-000 from group="base", body="alpha baseline" -> group="moved", body="gamma updated"
        let mut patch = Record::new();
        patch.insert("group", Value::Text("moved".into()));
        patch.insert("body", Value::Text("gamma updated".into()));
        txn.update("docs", "id-000", patch).unwrap();
        // Delete id-001
        txn.delete("docs", "id-001").unwrap();
        // Insert a brand-new row
        let mut fresh = Record::new();
        fresh.insert("id", Value::Text("id-999".into()));
        fresh.insert("group", Value::Text("moved".into()));
        fresh.insert("body", Value::Text("gamma fresh".into()));
        txn.insert("docs", fresh).unwrap();
        txn.commit().unwrap();
    }
    // Restore the pre-WAL derived manifests so open sees index_gen < committed_version.
    for (manifest_path, bytes) in &saved_manifests {
        fs::write(manifest_path, bytes).unwrap();
    }

    let reopened = Db::open(&path).unwrap();
    assert_eq!(
        reopened
            .find_eq("docs", "group", &Value::Text("base".into()))
            .unwrap()
            .len(),
        198
    );
    assert_eq!(
        reopened
            .find_eq("docs", "group", &Value::Text("moved".into()))
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        reopened
            .search_text("docs", "body", "alpha", 300, None)
            .unwrap()
            .len(),
        198
    );
    assert_eq!(
        reopened
            .search_text("docs", "body", "gamma", 10, None)
            .unwrap()
            .len(),
        2
    );
    // Clean close consolidates the caught-up delta into runs and advances manifests.
    drop(reopened);

    let report = elitesql_core::check(&path).unwrap();
    assert!(
        report.errors.is_empty() && report.warnings.is_empty(),
        "expected clean check after incremental recovery + close, got errors={:?} warnings={:?}",
        report.errors,
        report.warnings
    );
}
