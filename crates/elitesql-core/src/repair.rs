//! Salvage: extract every recoverable record from a (possibly corrupt)
//! database into a fresh one. Never silent — everything skipped is counted
//! and reported. The golden rule applies: data files are canonical, so
//! salvage reads segments and WAL directly and rebuilds the rest.

use std::collections::btree_map::Entry;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::backup::{lock_destination, parent_of, partial_path, remove_partial_creation_lock};
use crate::db::{acquire_lock, decode_record_for, Db, CATALOG_FILE, SEGMENTS_DIR};
use crate::error::{Error, Result};
use crate::manifest::fsync_dir;
use crate::manifest::Manifest;
use crate::schema::Catalog;
use crate::segment::scan_segment;
use crate::wal::{scan_wal, WAL_DIR};

type RecordKey = (String, String);
type LatestRecord = (u64, Option<Vec<u8>>);

#[derive(Debug, Default)]
pub struct SalvageReport {
    pub tables: Vec<String>,
    pub recovered_records: u64,
    /// Records whose latest version was a tombstone (correctly absent).
    pub deleted_records: u64,
    /// Records or entries that could not be recovered or re-inserted.
    pub skipped: u64,
    pub segments_scanned: usize,
    pub wal_files_scanned: usize,
    pub notes: Vec<String>,
}

/// Salvage `src` into a brand-new database at `dst` (must not exist).
/// Requires a readable catalog; everything else is best-effort per entry.
pub fn salvage(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> Result<SalvageReport> {
    let src = src.as_ref();
    let dst = dst.as_ref();
    let mut report = SalvageReport::default();

    // Prevent a concurrent writer/compactor from replacing the files while
    // salvage enumerates them. Read-only handles may coexist safely.
    let _source_lock = acquire_lock(src, true)?;
    let _destination_lock = lock_destination(dst)?;
    if dst.exists() {
        return Err(Error::InvalidArgument(format!(
            "salvage destination already exists: {}",
            dst.display()
        )));
    }
    let partial = partial_path(dst)?;

    let manifest = Manifest::load(src).ok().map(|(manifest, _)| manifest);
    let mut identities = manifest
        .as_ref()
        .map(|manifest| manifest.identity_high_water.clone())
        .unwrap_or_default();
    let catalog = manifest.as_ref()
        .and_then(|manifest| manifest.catalog.clone())
        .map(Ok)
        .unwrap_or_else(|| Catalog::load(&src.join(CATALOG_FILE)))
        .map_err(|e| {
        Error::Corrupt(format!(
            "salvage requires a readable catalog.json ({e}); without the schema records cannot be re-typed"
        ))
    })?;

    identities.retain(|table, _| {
        catalog
            .table(table)
            .is_some_and(|schema| schema.columns.iter().any(|column| column.identity))
    });

    // Latest version per (table, id): version + payload (None = tombstone).
    // Entries the catalog does not own are skipped, exactly as `open` skips
    // them: a table that was dropped, or a record written by an earlier table
    // of a name that has since been re-created. Segments keep those bytes until
    // a compaction, and salvage must not resurrect them.
    let mut latest: BTreeMap<RecordKey, LatestRecord> = BTreeMap::new();
    let mut ignored: BTreeMap<String, u64> = BTreeMap::new();
    let mut push = |table: String, id: String, version: u64, payload: Option<Vec<u8>>| match catalog
        .table(&table)
    {
        Some(schema) if version > schema.epoch => match latest.entry((table, id)) {
            Entry::Vacant(entry) => {
                entry.insert((version, payload));
            }
            Entry::Occupied(mut entry) if version > entry.get().0 => {
                entry.insert((version, payload));
            }
            Entry::Occupied(_) => {}
        },
        _ => *ignored.entry(table).or_default() += 1,
    };

    // Segments: valid prefix of every file, in id order.
    let mut seg_files: Vec<_> = list_numbered(&src.join(SEGMENTS_DIR), ".seg");
    seg_files.sort();
    for path in &seg_files {
        let Ok(data) = fs::read(path) else {
            report
                .notes
                .push(format!("unreadable segment {}", path.display()));
            continue;
        };
        let mut entries = Vec::new();
        let outcome = scan_segment(&data, &mut entries);
        if !outcome.clean {
            report.notes.push(format!(
                "{}: {} bytes discarded after a corrupt entry at offset {}",
                path.file_name().unwrap_or_default().to_string_lossy(),
                data.len() as u64 - outcome.valid_len,
                outcome.valid_len
            ));
        }
        for e in entries {
            let payload = if e.tombstone {
                None
            } else {
                Some(
                    data[e.payload_offset as usize
                        ..(e.payload_offset + e.payload_len as u64) as usize]
                        .to_vec(),
                )
            };
            push(e.table, e.id, e.version, payload);
        }
        report.segments_scanned += 1;
    }

    // WAL files: every valid commit record.
    let mut wal_files: Vec<_> = list_numbered(&src.join(WAL_DIR), ".wal");
    wal_files.sort();
    for path in &wal_files {
        let Ok(data) = fs::read(path) else {
            report
                .notes
                .push(format!("unreadable wal {}", path.display()));
            continue;
        };
        let scan = scan_wal(&data);
        if !scan.clean {
            report.notes.push(format!(
                "{}: torn tail at offset {}",
                path.file_name().unwrap_or_default().to_string_lossy(),
                scan.valid_len
            ));
        }
        for rec in scan.records {
            for (table, value) in rec.identity_high_water {
                if catalog.table(&table).is_some_and(|schema| {
                    rec.version > schema.epoch
                        && schema.columns.iter().any(|column| column.identity)
                }) {
                    let high = identities.entry(table).or_default();
                    *high = (*high).max(value);
                }
            }
            for ch in rec.changes {
                push(ch.table, ch.id, rec.version, ch.payload);
            }
        }
        report.wal_files_scanned += 1;
    }

    for (table, count) in &ignored {
        report.notes.push(format!(
            "{count} entr{} for '{table}' skipped: not owned by the catalog (dropped table, or \
             written before the current one of that name)",
            if *count == 1 { "y" } else { "ies" }
        ));
    }

    // Rebuild under a private sibling and publish only after verification.
    let rebuilt = (|| -> Result<()> {
        let out = Db::create(&partial)?;
        for table in &catalog.tables {
            let mut loading_schema = table.clone();
            loading_schema.foreign_keys.clear();
            out.create_table(loading_schema)?;
            report.tables.push(table.name.clone());
        }

        let mut txn = out.begin();
        let mut in_batch = 0usize;
        for ((table, id), (_, payload)) in latest {
            let Some(payload) = payload else {
                report.deleted_records += 1;
                continue;
            };
            // A payload written at format_version 3 or later stores no column
            // names: its table is what says which value is which.
            let Some(schema) = catalog.table(&table) else {
                report.skipped += 1;
                report
                    .notes
                    .push(format!("{table}/{id}: no such table in the catalog"));
                continue;
            };
            let record =
                match decode_record_for(schema, &payload, Some(&src.join(crate::db::BLOBS_DIR))) {
                    Ok(r) => r,
                    Err(e) => {
                        report.skipped += 1;
                        report
                            .notes
                            .push(format!("{table}/{id}: undecodable payload ({e})"));
                        continue;
                    }
                };
            match txn.insert_restored(&table, &id, record) {
                Ok(_) => {
                    report.recovered_records += 1;
                    in_batch += 1;
                }
                Err(e) => {
                    report.skipped += 1;
                    report
                        .notes
                        .push(format!("{table}/{id}: not re-inserted ({e})"));
                }
            }
            if in_batch >= 1000 {
                txn.commit()?;
                txn = out.begin();
                in_batch = 0;
            }
        }
        txn.commit()?;
        out.restore_foreign_keys(&catalog.tables)?;
        out.wait_vector_indexing()?;
        out.checkpoint()?;
        out.restore_identity_high_water(&identities)?;
        drop(out);
        Ok(())
    })();
    remove_partial_creation_lock(&partial);
    if let Err(error) = rebuilt {
        let _ = fs::remove_dir_all(&partial);
        return Err(error);
    }
    fs::rename(&partial, dst)?;
    if let Err(error) = fsync_dir(parent_of(dst)) {
        return Err(Error::CommitUnknown(format!(
            "salvage was renamed to {}, but syncing its parent failed: {error}",
            dst.display()
        )));
    }
    Ok(report)
}

fn list_numbered(dir: &Path, suffix: &str) -> Vec<std::path::PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.to_string_lossy().ends_with(suffix))
        .collect()
}
