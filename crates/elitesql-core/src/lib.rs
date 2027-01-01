//! EliteSQL core engine — Phase 1: MVP storage.
//!
//! A tiny operational database for AI-native apps. Phase 1 delivers the
//! fail-safe storage core from the spec:
//!
//! - Durable WAL with per-record CRC32 and idempotent replay.
//! - Atomic, self-contained data/schema manifest plus redundant
//!   `manifest.prev` recovery copy (temp file + rename).
//! - MVCC: transactions read from a stable snapshot; writers stage in
//!   parallel and only meet at commit (optimistic validation, `Conflict`
//!   means retry).
//! - Secondary and unique indexes validated at commit.
//! - Durability modes: `Safe` (strict sync per acknowledged commit group),
//!   `Balanced`, `Fast`.
//! - Checkpoints drain the WAL into immutable segments; compaction rewrites
//!   segments while preserving versions needed by live snapshots.
//! - Process exclusion via lock file; `check()` for offline validation.
//!
//! After a crash, the database opens to the last fully committed state:
//! a commit is visible completely or not at all.
//!
//! ```
//! use elitesql_core::{Column, ColumnType, Db, Record, TableSchema, Value};
//!
//! let dir = tempfile::tempdir().unwrap();
//! let db = Db::create(dir.path().join("app.esql")).unwrap();
//! db.create_table(TableSchema::new(
//!     "docs",
//!     vec![
//!         Column::new("title", ColumnType::Text).not_null(),
//!         Column::new("score", ColumnType::Int64),
//!     ],
//! ))
//! .unwrap();
//!
//! // Auto-commit write, then a multi-op transaction.
//! let id = {
//!     let mut r = Record::new();
//!     r.insert("title", Value::Text("hello".into()));
//!     db.insert("docs", r).unwrap()
//! };
//! let mut txn = db.begin();
//! let mut patch = Record::new();
//! patch.insert("score", Value::Int64(42));
//! txn.update("docs", &id, patch).unwrap();
//! txn.commit().unwrap();
//!
//! let read = db.get("docs", &id).unwrap().unwrap();
//! assert_eq!(read["score"], Value::Int64(42));
//! ```

mod backup;
mod check;
#[cfg(any(test, feature = "fault-injection"))]
pub mod fault;
#[cfg(not(any(test, feature = "fault-injection")))]
mod fault;
mod lock_probe;
mod query_control;
pub use query_control::QueryControl;
mod analysis;
mod collate;
mod db;
mod ddl;
mod distance;
mod durable;
mod error;
pub mod jsonio;
mod manifest;
mod memory;
mod paged;
mod record;
mod repair;
mod run_manifest;
mod schema;
mod segment;
mod sql;
mod text;
mod text_query;
mod value;
mod vector;
mod wal;

pub use analysis::TextAnalyzer;
pub use backup::{restore, BackupOptions, BackupReport, RestoreReport};
pub use check::{check, CheckReport};
pub use collate::Collation;
pub use db::{
    AutoCompactionOptions, Db, DbOptions, HybridHit, HybridQuery, MaintenanceStats, MemoryOptions,
    QueryMemoryStats, RangeFilter, Record, Snapshot, TextSearchOptions, Txn,
};
pub use error::{Error, Result};
pub use memory::GlobalMemoryStats;
pub use repair::{salvage, SalvageReport};
pub use schema::{Column, ForeignKeyDef, IndexDef, ReferentialAction, TableSchema};
pub use sql::{statement_kind, QueryCursor, QueryOutput, StatementKind};
pub use text::{TextHit, TextIndexDef, TextIndexOptions};
pub use text_query::HighlightOptions;
pub use value::{ColumnType, Value};
pub use vector::{
    IndexingMode, VectorHit, VectorIndexDef, VectorIndexOptions, VectorMetric, VectorSearchOptions,
};
pub use wal::Durability;
