mod commit;
mod cow;
mod maintenance;
mod reads;
mod secondary;
#[cfg(test)]
mod stability_tests;
use commit::*;
use maintenance::*;
pub(crate) use reads::json_heap_bytes;
use reads::*;
pub(crate) use reads::{push_id, IdSpan};
pub(crate) use reads::{RowHandles, ScanBatch};
use secondary::*;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::{Deref, DerefMut};
use std::os::unix::fs::FileExt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, OnceLock, RwLock};
use std::time::{Duration, Instant};

use memmap2::{Advice, Mmap, MmapOptions};
use parking_lot::{Mutex as ParkingMutex, MutexGuard as ParkingMutexGuard};
use ulid::Ulid;

use crate::ddl::{DdlIntent, Rewrite};
use crate::error::{Error, Result};
use crate::manifest::PublishOutcome;
use crate::manifest::{fsync_dir, Manifest, SegmentMeta};
use crate::memory::{GlobalMemoryStats, MemoryGovernor, MemoryLimits, MemoryPermit, MemoryPool};
use crate::paged::{
    merge_paged_indexes, merge_paged_indexes_latest_value, ExternalPagedWriter, PagedIndex,
    PagedPrefixCursor, PagedWriter,
};
use crate::run_manifest::{
    DerivedRunKind, DerivedRunManifest, DerivedRunMeta, PreparedDerivedRunManifest,
    PrimaryRunManifest, PrimaryRunMeta,
};
use crate::schema::{
    validate_short_string, Catalog, Column, IndexDef, ReferentialAction, TableSchema,
    FORMAT_VERSION, ID_COLUMN,
};
use crate::segment::{
    encode_entry_into, segment_file_name, validate_segment, visit_segment, KIND_PUT, KIND_TOMBSTONE,
};
use crate::text::{
    validate_run as validate_text_run, FrozenTextDelta, TextHit, TextIdx, TextIndexDef,
    TextIndexOptions, TextRun, TextSpec,
};
use crate::text_query::{HighlightOptions, ParsedQuery};
use crate::value::{
    decode_value, encode_blob_ref, encode_value, encoded_value_eq, read_u16, read_u32, read_u64,
    read_u8, skip_value, write_blob_file_bytes, BlobRef, ColumnType, Value, TAG_NULL,
};
use crate::vector::{
    IndexingMode, LiveLabels, MappedRunSummary, VecIdx, VectorHit, VectorIndexDef,
    VectorIndexOptions, VectorSearchOptions,
};
use crate::wal::{
    encode_commit, scan_wal, set_encoded_commit_version, wal_path, Durability, WalAppendOutcome,
    WalWriter, WAL_DIR,
};

pub(crate) const MARKER_FILE: &str = "ELITESQL";
pub(crate) const CATALOG_FILE: &str = "catalog.json";
pub(crate) const SEGMENTS_DIR: &str = "segments";
pub(crate) const BLOBS_DIR: &str = "blobs";
const VECTORS_DIR: &str = "vectors";
const INDEXES_DIR: &str = "indexes";
pub(crate) const LOCK_FILE: &str = "LOCK";
const CREATION_FILE: &str = ".ELITESQL.creating";
const CREATION_MAGIC: &[u8] = b"elitesql creation journal v1\n";

// Primary runs are compact and range-pruned. A wider tier reduces rewrite
// amplification for append-heavy ingest while keeping the number of searched
// runs logarithmically bounded.
const PRIMARY_LEVEL_FANOUT: usize = 16;
const PRIMARY_BASE_LEVEL: u8 = u8::MAX;
const DERIVED_LEVEL_FANOUT: usize = 8;
const DERIVED_BASE_LEVEL: u8 = u8::MAX;
const MAX_MAINTENANCE_WAIT_RETRIES: u64 = 8;
/// Bound one coordinated publication so a sustained producer stream cannot
/// monopolize the commit mutex indefinitely.
const COMMIT_COORDINATOR_MAX_BATCH: usize = 64;

/// Optimistic-conflict retries per backfill batch during `ADD COLUMN`.
const BACKFILL_RETRIES: usize = 3;

/// Which of the three index kinds a DDL statement targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IndexKind {
    Secondary,
    Vector,
    Text,
}

pub use crate::record::Record;
use crate::record::{build_row, NameError};

/// Engine tuning options.
#[derive(Debug, Clone)]
pub struct DbOptions {
    pub durability: Durability,
    /// Checkpoint (drain WAL into a segment) once this much committed data
    /// accumulates in memory.
    pub memtable_max_bytes: u64,
    /// Max time between WAL fsyncs in `Balanced` mode.
    pub balanced_sync_interval_ms: u64,
    /// Maximum time a contended `Safe` commit leader waits for peer commits
    /// before issuing the strict WAL durability barrier. `0` disables the
    /// intentional coalescing window without changing durability semantics.
    pub safe_group_commit_delay_us: u64,
    /// Open read-only: shared lock, tolerant loading (valid prefixes of
    /// corrupt files are exposed instead of failing), zero writes to disk,
    /// every write operation returns `Error::ReadOnly`. This is the
    /// last-resort mode for inspecting a damaged database before `salvage`.
    pub read_only: bool,
    /// Blob values at or above this size are stored out-of-line in `blobs/`
    /// (checksummed chunk files) instead of inline in segments/WAL.
    pub external_blob_threshold: usize,
    /// Flush the drive's volatile write cache at every durability barrier
    /// (`F_FULLFSYNC` on macOS, where plain `fsync` does not). Required for
    /// `Safe` to survive a power loss on macOS; roughly an order of magnitude
    /// slower per barrier, so it is opt-in as in SQLite. Process-wide once
    /// enabled. No effect on Linux, where `fsync` already reaches the medium.
    pub full_fsync: bool,
    /// Policy for reclaiming obsolete versions and merging excessive segment
    /// counts without application intervention.
    pub auto_compaction: AutoCompactionOptions,
    /// Memory policy shared by traditional SQL execution. The returned result
    /// itself is owned by the caller and is not charged to this working-set
    /// budget; use a cursor/streaming API for an unbounded result set.
    pub memory: MemoryOptions,
    /// Read statements executing at the same time inside the engine; further
    /// callers queue outside every lock (writes are never held back: they
    /// serialize on the commit mutex anyway). An opt-in lever for
    /// thread-per-connection servers with far more clients than cores.
    /// 0 (the default) = unbounded.
    pub max_concurrent_statements: usize,
    /// Refuse to insert or update rows (`Error::DiskFull`) while the file
    /// system has less than this free, instead of running it down to a failed
    /// WAL write, which fences the database. The free space is sampled a few
    /// times per second. `None` (the default) reserves 64 MiB, or 5 % of the
    /// file system when that is less; `Some(0)` reserves nothing.
    pub min_free_bytes: Option<u64>,
    /// Most disk that the temporary files of all running queries may take
    /// together; a query that needs more fails with `MemoryLimit`. `None` (the
    /// default) allows half of the disk that would be free without them, and
    /// never less than 64 MiB; `Some(0)` sets no limit.
    pub max_spill_bytes: Option<u64>,
}

/// Bounded working-memory policy for query execution.
///
/// Operators that cannot stay within `query_working_bytes` must switch to a
/// bounded algorithm (top-k, batching, or temporary spill files) instead of
/// growing in proportion to the table size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryOptions {
    /// Total engine-owned working-memory envelope for one open database.
    /// Clean file-backed mmap pages and result values already returned to the
    /// caller are controlled by the OS/caller and are not charged here.
    pub total_memory_bytes: usize,
    /// Shared capacity for all concurrent SQL, text and vector searches.
    pub query_pool_bytes: usize,
    /// Working memory available to one SQL query, excluding rows returned to
    /// the caller. This is deliberately per-query; a global concurrent-query
    /// governor admits only as many simultaneous reservations as fit in
    /// `query_pool_bytes`.
    pub query_working_bytes: usize,
    /// Maximum wait for a query memory reservation before returning MemoryLimit.
    pub query_admission_timeout_ms: u64,
    /// Maximum retained estimate for WAL/primary and derived-index deltas.
    /// Crossing the threshold consolidates mutable state into mmap bases.
    pub index_delta_pool_bytes: usize,
    /// Capacity reserved for one checkpoint, index consolidation or
    /// compaction. Maintenance and queries therefore cannot consume each
    /// other's guaranteed pool.
    pub maintenance_pool_bytes: usize,
    /// Deliberately unused headroom for allocator/runtime overhead and error
    /// handling. It belongs to the total but to no allocatable pool.
    pub reserved_memory_bytes: usize,
    /// Maximum number of records decoded by a table scan at once.
    pub scan_batch_rows: usize,
    /// Directory for ephemeral query runs. `None` uses the operating system's
    /// temporary directory. Spill files are removed on success and error.
    pub spill_directory: Option<PathBuf>,
}

impl MemoryOptions {
    /// Opt-in 512 MiB profile for sustained transactional ingestion. Query
    /// memory stays conservative; the extra budget goes to larger mutable
    /// deltas and maintenance batches.
    pub fn ingest_performance() -> Self {
        Self {
            total_memory_bytes: 512 * 1024 * 1024,
            query_pool_bytes: 64 * 1024 * 1024,
            query_working_bytes: 16 * 1024 * 1024,
            query_admission_timeout_ms: 5_000,
            index_delta_pool_bytes: 192 * 1024 * 1024,
            maintenance_pool_bytes: 192 * 1024 * 1024,
            reserved_memory_bytes: 8 * 1024 * 1024,
            scan_batch_rows: 512,
            spill_directory: None,
        }
    }

    fn validate(&self) -> Result<()> {
        if self.total_memory_bytes == 0 {
            return Err(Error::InvalidArgument(
                "memory.total_memory_bytes must be positive".into(),
            ));
        }
        if self.query_pool_bytes == 0
            || self.index_delta_pool_bytes == 0
            || self.maintenance_pool_bytes == 0
        {
            return Err(Error::InvalidArgument(
                "memory query/index/maintenance pools must be positive".into(),
            ));
        }
        if self.query_working_bytes == 0 {
            return Err(Error::InvalidArgument(
                "memory.query_working_bytes must be positive".into(),
            ));
        }
        if self.scan_batch_rows == 0 {
            return Err(Error::InvalidArgument(
                "memory.scan_batch_rows must be positive".into(),
            ));
        }
        if self.query_working_bytes > self.query_pool_bytes {
            return Err(Error::InvalidArgument(
                "memory.query_working_bytes cannot exceed memory.query_pool_bytes".into(),
            ));
        }
        if self.index_delta_pool_bytes > self.maintenance_pool_bytes {
            return Err(Error::InvalidArgument(
                "memory.index_delta_pool_bytes cannot exceed memory.maintenance_pool_bytes".into(),
            ));
        }
        let assigned = self
            .query_pool_bytes
            .checked_add(self.index_delta_pool_bytes)
            .and_then(|bytes| bytes.checked_add(self.maintenance_pool_bytes))
            .and_then(|bytes| bytes.checked_add(self.reserved_memory_bytes))
            .ok_or_else(|| Error::InvalidArgument("memory pool sizes overflow usize".into()))?;
        if assigned > self.total_memory_bytes {
            return Err(Error::InvalidArgument(format!(
                "memory pools plus reserve ({assigned} bytes) exceed total_memory_bytes ({})",
                self.total_memory_bytes
            )));
        }
        Ok(())
    }

    fn limits(&self) -> MemoryLimits {
        MemoryLimits {
            total: self.total_memory_bytes,
            query: self.query_pool_bytes,
            index_delta: self.index_delta_pool_bytes,
            maintenance: self.maintenance_pool_bytes,
            reserve: self.reserved_memory_bytes,
        }
    }
}

/// Default ceiling on the working memory of all concurrent statements.
///
/// What this pool bounds is how many statements run at once, so it scales
/// with the cores that can run them rather than sitting at a fixed number.
/// It is a ceiling the governor accounts against, not an allocation: on a
/// ten-core machine, raising it fourfold moved the shop simulation's peak
/// resident memory from 149–190 MiB to 184–259 and its throughput at 500
/// in-flight requests by 35 %, because statements had been queueing for a
/// reservation before they queued for anything else.
fn default_query_pool_bytes() -> usize {
    let cores = std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
    (24 * 1024 * 1024 * cores).clamp(64 * 1024 * 1024, 512 * 1024 * 1024)
}

impl Default for MemoryOptions {
    fn default() -> Self {
        let query_pool_bytes = default_query_pool_bytes();
        let index_delta_pool_bytes = 128 * 1024 * 1024;
        let maintenance_pool_bytes = 128 * 1024 * 1024;
        let reserved_memory_bytes = 8 * 1024 * 1024;
        Self {
            total_memory_bytes: query_pool_bytes
                + index_delta_pool_bytes
                + maintenance_pool_bytes
                + reserved_memory_bytes
                + 64 * 1024 * 1024,
            query_pool_bytes,
            query_working_bytes: 16 * 1024 * 1024,
            query_admission_timeout_ms: 5_000,
            index_delta_pool_bytes,
            maintenance_pool_bytes,
            reserved_memory_bytes,
            scan_batch_rows: 512,
            spill_directory: None,
        }
    }
}

/// Conservative automatic-compaction policy.
///
/// Superseding writes accumulate a compaction debt. After a checkpoint, the
/// background maintenance worker compacts when the operation threshold and
/// reclaimable-byte ratio agree, when the absolute reclaimable-byte limit is
/// reached, or when too many immutable segments have accumulated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoCompactionOptions {
    pub enabled: bool,
    /// Superseding committed row operations before evaluating the reclaim
    /// ratio. Multi-row statements count affected rows, not statements.
    pub min_obsolete_operations: u64,
    /// Minimum estimated obsolete share of segment bytes, from 0 through 100.
    pub min_reclaim_ratio_percent: u8,
    /// Compact regardless of operation count once this many segment bytes are
    /// estimated to be reclaimable.
    pub force_reclaim_bytes: u64,
    /// Merge segments at this count even for an insert-only workload, while
    /// the segments total at most `max_segments_rewrite_bytes` (see there).
    pub max_segments: usize,
    /// Minimum delay after one automatic attempt before another can be queued.
    pub min_interval_ms: u64,
    /// A segment-count compaction rewrites the whole database. Below this
    /// size that is cheap; above it, an insert-only database would be
    /// rewritten again every `max_segments` checkpoints, which grows the
    /// total write volume quadratically and blocks commits for each rewrite.
    /// Past it, the count alone triggers only at 16 x `max_segments`, to
    /// bound open descriptors; reclaimable space still triggers as usual.
    pub max_segments_rewrite_bytes: u64,
}

impl AutoCompactionOptions {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }

    fn validate(&self) -> Result<()> {
        if self.min_reclaim_ratio_percent > 100 {
            return Err(Error::InvalidArgument(
                "auto_compaction.min_reclaim_ratio_percent must be between 0 and 100".into(),
            ));
        }
        if self.enabled && self.min_obsolete_operations == 0 {
            return Err(Error::InvalidArgument(
                "auto_compaction.min_obsolete_operations must be positive".into(),
            ));
        }
        if self.enabled && self.force_reclaim_bytes == 0 {
            return Err(Error::InvalidArgument(
                "auto_compaction.force_reclaim_bytes must be positive".into(),
            ));
        }
        if self.enabled && self.max_segments < 2 {
            return Err(Error::InvalidArgument(
                "auto_compaction.max_segments must be at least 2".into(),
            ));
        }
        Ok(())
    }
}

impl Default for AutoCompactionOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            min_obsolete_operations: 10_000,
            min_reclaim_ratio_percent: 25,
            force_reclaim_bytes: 256 * 1024 * 1024,
            max_segments: 64,
            min_interval_ms: 60_000,
            max_segments_rewrite_bytes: 256 * 1024 * 1024,
        }
    }
}

impl Default for DbOptions {
    fn default() -> Self {
        DbOptions {
            durability: Durability::Safe,
            // The measured 100K x 64-dimensional vector workload stays below
            // the default 128 MiB mutable-index pool and publishes one complete
            // restartable graph. A 64 MiB memtable avoids an earlier checkpoint.
            memtable_max_bytes: 64 * 1024 * 1024,
            balanced_sync_interval_ms: 25,
            safe_group_commit_delay_us: 200,
            read_only: false,
            external_blob_threshold: 256 * 1024,
            full_fsync: false,
            auto_compaction: AutoCompactionOptions::default(),
            memory: MemoryOptions::default(),
            // Measured on the mini-SaaS workload: bounding readers cost 20 %
            // at 200 users and gained 15 % at 1 000, so it stays opt-in.
            max_concurrent_statements: 0,
            min_free_bytes: None,
            max_spill_bytes: None,
        }
    }
}

impl DbOptions {
    /// Opt-in bounded profile for faster sustained ingestion. The 384 MiB
    /// profile remains [`Default`].
    pub fn ingest_performance() -> Self {
        Self {
            memtable_max_bytes: 128 * 1024 * 1024,
            memory: MemoryOptions::ingest_performance(),
            ..Self::default()
        }
    }
}

/// Cumulative memory-pressure counters for SQL queries on this handle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueryMemoryStats {
    /// Temporary sorted/partitioned runs created by queries.
    pub spill_files: u64,
    /// Bytes written to temporary query runs.
    pub spilled_bytes: u64,
    /// Largest estimated operator buffer observed before flushing/truncating.
    pub peak_buffer_bytes: u64,
}

/// Cumulative maintenance work performed by this database handle.
///
/// The scalable benchmark uses this to separate time spent committing rows
/// from automatic and explicit checkpoints. Counters start at zero whenever
/// a database is created or opened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MaintenanceStats {
    /// Successful non-empty commits observed by this handle.
    pub commits: u64,
    /// End-to-end time inside `Txn::commit`, including lock wait and any
    /// synchronous checkpoint triggered by memory thresholds.
    pub commit_time: Duration,
    pub commit_lock_wait_time: Duration,
    /// Time spent owning the serialization mutex in the main commit phase.
    pub commit_lock_hold_time: Duration,
    /// Conflict checks, record encoding, unique validation and memory sizing.
    pub commit_prepare_time: Duration,
    /// Conflict/constraint validation performed while serialization is held.
    pub commit_locked_prepare_time: Duration,
    /// Transaction preparation excluding record/WAL encoding and validation.
    /// Together with the other `commit_phase_*` counters this is an
    /// intentionally non-overlapping decomposition of commit work.
    pub commit_phase_prepare_time: Duration,
    /// Canonical row-payload encoding performed before WAL publication.
    pub commit_phase_record_encode_time: Duration,
    /// WAL frame construction and version/CRC patching, excluding append.
    pub commit_phase_wal_encode_time: Duration,
    /// Conflict, schema, uniqueness, foreign-key and identity validation.
    pub commit_phase_validation_time: Duration,
    /// WAL encoding and append time (including the configured durability sync).
    pub commit_wal_time: Duration,
    /// Version patching and WAL append, excluding group-sync wait.
    pub commit_wal_append_time: Duration,
    /// Logical bytes appended to WAL files by successful commit writes.
    pub wal_appended_bytes: u64,
    /// Per-commit wait for its required durability barrier. Unlike
    /// `wal_sync_time`, followers waiting on a group barrier are represented.
    pub commit_phase_sync_wait_time: Duration,
    /// Physical WAL sync calls. In Safe/Balanced modes this may be lower than
    /// `commits` because concurrent commits share one group sync.
    pub wal_syncs: u64,
    /// Total wall time spent inside physical WAL sync calls.
    pub wal_sync_time: Duration,
    /// WAL bytes covered by physical sync calls and the largest observed
    /// commits/bytes group for one call.
    pub wal_synced_bytes: u64,
    pub wal_sync_max_group_commits: u64,
    pub wal_sync_max_group_bytes: u64,
    /// Intentional Safe coalescing delay and time subsequently spent waiting
    /// to reacquire the commit mutex as group leader.
    pub wal_group_coalesce_time: Duration,
    pub wal_group_leader_lock_wait_time: Duration,
    /// Commits that joined a WAL sync group containing at least two commits.
    pub grouped_commits: u64,
    /// Eligible insert batches published by the commit coordinator and
    /// the number of individual transactions they contained.
    pub coordinated_batches: u64,
    pub coordinated_commits: u64,
    /// Times a coordinator leader handed the baton to a queued commit, and
    /// the total time until that commit's thread started draining the queue.
    pub coordinator_handoffs: u64,
    pub coordinator_handoff_time: Duration,
    /// Rows whose delta update (`col = col ± value`) was recomputed at commit
    /// against a newer committed version instead of failing the transaction
    /// with a write-write conflict.
    pub delta_rebased_rows: u64,
    /// Point reads that yielded because active state writers had already
    /// filled the CPU-aware mixed-workload reader allowance.
    pub point_read_throttles: u64,
    /// In-memory publication to primary and derived mutable indexes.
    pub commit_apply_time: Duration,
    /// Part of `commit_apply_time` spent waiting for the state write lock
    /// while readers drained, with the commit mutex held.
    pub commit_state_write_wait_time: Duration,
    /// Time spent waiting for or scheduling maintenance from the commit path.
    pub commit_phase_maintenance_wait_time: Duration,
    pub checkpoints: u64,
    pub checkpoint_time: Duration,
    pub automatic_compactions: u64,
    pub automatic_compaction_time: Duration,
    pub automatic_compaction_failures: u64,
    pub automatic_compaction_bytes_reclaimed: u64,
    /// Current committed operations/obsolete entries awaiting reclamation.
    pub compaction_debt_operations: u64,
    /// Current conservative estimate based on immutable segment bytes.
    pub estimated_reclaimable_bytes: u64,
    pub segments: usize,
    /// Immutable mmap runs currently searched by the primary MVCC directory.
    pub primary_runs: usize,
    /// Completed background level promotions for primary-index runs.
    pub primary_run_compactions: u64,
    pub primary_run_compaction_time: Duration,
    pub primary_run_compaction_bytes_read: u64,
    pub primary_run_compaction_bytes_written: u64,
    /// Bytes written when checkpoints publish their primary-index delta runs.
    pub primary_checkpoint_bytes_written: u64,
    /// Immutable runs across every secondary equality index.
    pub secondary_runs: usize,
    pub secondary_run_compactions: u64,
    pub secondary_run_compaction_time: Duration,
    pub secondary_run_compaction_bytes_read: u64,
    pub secondary_run_compaction_bytes_written: u64,
    pub secondary_checkpoint_bytes_written: u64,
    pub text_runs: usize,
    pub text_run_compactions: u64,
    pub text_run_compaction_time: Duration,
    pub text_run_compaction_bytes_read: u64,
    pub text_run_compaction_bytes_written: u64,
    pub text_checkpoint_bytes_written: u64,
    /// Immutable HNSW graphs currently searched across every vector index.
    pub vector_runs: usize,
    /// Estimated resident heap of those graphs' navigation caches and id
    /// maps. Like the base graph always was, this is proportional to the
    /// indexed vectors and is not part of the mutable index-delta pool.
    pub vector_run_metadata_bytes: usize,
    /// Completed background merges of comparably sized vector runs.
    pub vector_run_merges: u64,
    pub vector_run_merge_time: Duration,
    pub vector_run_merge_bytes_read: u64,
    pub vector_run_merge_bytes_written: u64,
    /// Frozen secondary/text/vector generations successfully serialized and
    /// published by the dedicated background worker.
    pub derived_publications: u64,
    pub derived_publication_time: Duration,
    /// Times the commit path measured the size of the derived overlays
    /// exactly, which costs a walk of every posting they hold. It used to do
    /// so on every commit; see `DERIVED_BYTES_SAMPLE_COMMITS`.
    pub derived_size_walks: u64,
    /// Blob GC passes abandoned because a reference lookup failed. Nothing
    /// is deleted on such a pass; the space is reclaimed by a later one.
    /// [`Db::last_maintenance_error`] carries the cause.
    pub blob_gc_aborted: u64,
    /// Background primary checkpoints that failed or panicked.
    pub checkpoint_failures: u64,
    /// Maintenance jobs that panicked. The worker survives each one.
    pub maintenance_panics: u64,
}

/// Where one committed record version lives.
#[derive(Debug, Clone)]
struct MemPayload {
    /// All canonical row payloads produced by one transaction. Sharing this
    /// allocation removes one heap buffer and one Arc allocation per row.
    bytes: Arc<Vec<u8>>,
    start: u32,
    len: u32,
}

impl MemPayload {
    fn whole(bytes: Arc<Vec<u8>>) -> Self {
        Self {
            len: u32::try_from(bytes.len()).expect("record payload is bounded by the WAL format"),
            bytes,
            start: 0,
        }
    }

    fn from_range(bytes: Arc<Vec<u8>>, range: (u32, u32)) -> Self {
        Self {
            bytes,
            start: range.0,
            len: range.1,
        }
    }

    fn as_slice(&self) -> &[u8] {
        let start = self.start as usize;
        &self.bytes[start..start + self.len as usize]
    }

    fn len(&self) -> usize {
        self.len as usize
    }
}

impl Deref for MemPayload {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

#[derive(Debug, Clone)]
enum VKind {
    /// Committed via WAL, not yet checkpointed into a segment.
    MemPut(MemPayload),
    SegPut {
        segment: u32,
        payload_offset: u64,
        payload_len: u32,
    },
    MemTombstone,
    SegTombstone,
}

#[derive(Debug, Clone)]
struct VersionEntry {
    version: u64,
    kind: VKind,
}

impl VersionEntry {
    fn is_tombstone(&self) -> bool {
        matches!(self.kind, VKind::MemTombstone | VKind::SegTombstone)
    }
}

/// Immutable primary MVCC directory plus changes since its publication.
/// Canonical payloads remain in segments/WAL; this only pages the lookup
/// metadata that used to require one heap allocation per record/version.
struct PrimaryIdx {
    generation: u64,
    /// Shared with readers the same way as the delta; replaced on
    /// publication and compaction.
    runs: Arc<Vec<PrimaryRun>>,
    delta: PrimaryDelta,
    /// Immutable resident generation currently being written by the
    /// background checkpoint thread. Readers merge it with the new active
    /// delta until canonical publication replaces it with an mmap run.
    frozen: Option<FrozenPrimary>,
}

/// Versions per block of a `VersionList`: what one write to a shared list
/// copies at most.
const VERSION_BLOCK: usize = 16;

/// One row's resident versions in ascending commit order, stored as blocks
/// newest first, each behind an `Arc`.
///
/// The published read view shares every list with the state, so the next
/// write to a row finds its list shared. A plain vector was copied whole
/// there: every update of a hot row copied the row's entire history since
/// the last checkpoint, and after forty thousand updates of one row each
/// update cost ten times the first. Here a write copies the newest block
/// alone and shares the older ones, and a lookup of the newest visible
/// version starts at the front.
#[derive(Clone, Default)]
struct VersionList {
    head: Option<Arc<VersionBlock>>,
    len: usize,
}

#[derive(Clone)]
struct VersionBlock {
    /// Ascending, never empty, at most `VERSION_BLOCK` entries.
    entries: Vec<VersionEntry>,
    older: Option<Arc<VersionBlock>>,
}

impl Drop for VersionBlock {
    // Released iteratively: a long history is a long chain of blocks, and
    // dropping it recursively could exhaust the stack.
    fn drop(&mut self) {
        let mut older = self.older.take();
        while let Some(block) = older {
            match Arc::try_unwrap(block) {
                Ok(mut block) => older = block.older.take(),
                Err(_) => break,
            }
        }
    }
}

impl VersionList {
    fn one(entry: VersionEntry) -> Self {
        let mut list = Self::default();
        list.push(entry);
        list
    }

    fn from_ascending(entries: impl IntoIterator<Item = VersionEntry>) -> Self {
        let mut list = Self::default();
        for entry in entries {
            list.push(entry);
        }
        list
    }

    fn len(&self) -> usize {
        self.len
    }

    fn push(&mut self, entry: VersionEntry) {
        self.len += 1;
        if let Some(head) = self.head.as_mut() {
            if head.entries.len() < VERSION_BLOCK {
                Arc::make_mut(head).entries.push(entry);
                return;
            }
        }
        let mut entries = Vec::with_capacity(VERSION_BLOCK);
        entries.push(entry);
        self.head = Some(Arc::new(VersionBlock {
            entries,
            older: self.head.take(),
        }));
    }

    /// Newest first, without allocating.
    fn newest_first(&self) -> impl Iterator<Item = &VersionEntry> + '_ {
        std::iter::successors(self.head.as_deref(), |block| block.older.as_deref())
            .flat_map(|block| block.entries.iter().rev())
    }

    /// The newest version at or below `max_version`.
    fn newest_at(&self, max_version: u64) -> Option<&VersionEntry> {
        self.newest_first()
            .find(|entry| entry.version <= max_version)
    }

    /// Ascending commit order.
    fn iter(&self) -> impl DoubleEndedIterator<Item = &VersionEntry> + Clone + '_ {
        // Almost every row has one block, which is walked in place; only a
        // longer history collects its blocks to reverse them.
        let single = match self.head.as_deref() {
            None => Some(&[][..]),
            Some(block) if block.older.is_none() => Some(block.entries.as_slice()),
            Some(_) => None,
        };
        let mut blocks: Vec<&[VersionEntry]> = Vec::new();
        if single.is_none() {
            blocks.extend(
                std::iter::successors(self.head.as_deref(), |block| block.older.as_deref())
                    .map(|block| block.entries.as_slice()),
            );
            blocks.reverse();
        }
        single.into_iter().chain(blocks).flatten()
    }

    /// Merge `other` in, ordered by version, one entry per version.
    fn merge(&mut self, other: &VersionList) {
        let mut all: Vec<VersionEntry> = self.iter().chain(other.iter()).cloned().collect();
        all.sort_by_key(|entry| entry.version);
        all.dedup_by_key(|entry| entry.version);
        *self = Self::from_ascending(all);
    }
}

/// Per table, shared with readers that took it out of the state lock
/// (`PrimaryIdx::table_snapshot`); a write copies what they still hold.
type PrimaryDelta = HashMap<String, Arc<PrimaryTableDelta>>;

/// An append-oriented in-memory primary run. Monotonic ids stay contiguous;
/// the first out-of-order id converts once to the fully general tree.
/// Leading bytes of a record id, held beside the array they index.
///
/// Finding a row in the resident delta is a binary search, and probing a
/// `String` per step is a random heap read: a profile of a category page put
/// a third of the whole statement in that one comparison. Sixteen bytes an
/// entry keep most probes inside the array. Shorter ids are padded with
/// zeroes, which orders them exactly as the full strings do, and a tie falls
/// back to the strings so the order is never an approximation.
const ID_PREFIX_BYTES: usize = 16;

type IdPrefix = [u8; ID_PREFIX_BYTES];

fn id_prefix(id: &str) -> IdPrefix {
    let mut prefix = [0u8; ID_PREFIX_BYTES];
    let bytes = id.as_bytes();
    let take = bytes.len().min(ID_PREFIX_BYTES);
    prefix[..take].copy_from_slice(&bytes[..take]);
    prefix
}

/// Entries per chunk of a resident primary delta; a chunk splits in two past
/// twice this. Small enough that copying one chunk costs little, large enough
/// that a delta of a hundred thousand rows is under a thousand chunks.
const DELTA_CHUNK_ENTRIES: usize = 128;

/// One row of a resident delta: its id and its versions, shared between the
/// chunks that hold it.
type DeltaEntry = Arc<(String, VersionList)>;

/// A sorted run of a resident delta's entries, shared between versions of
/// the delta (see `PrimaryTableDelta`). Copying a shared chunk copies one
/// reference per entry; only the entry a write changes is copied in full.
/// Copying the entries themselves put every commit to a hot table behind
/// a hundred allocations whenever a reader held the chunk, which it almost
/// always did.
#[derive(Clone, Default)]
struct DeltaChunk {
    entries: Vec<DeltaEntry>,
    /// `prefixes[i]` is the prefix of `entries[i].0`.
    prefixes: Vec<IdPrefix>,
}

impl DeltaChunk {
    /// Position of `id` in this chunk, or where it would be inserted.
    fn search(&self, id: &str) -> std::result::Result<usize, usize> {
        debug_assert_eq!(self.prefixes.len(), self.entries.len());
        let wanted = id_prefix(id);
        let mut low = 0usize;
        let mut high = self.prefixes.len();
        while low < high {
            let mid = low + (high - low) / 2;
            let order = match self.prefixes[mid].cmp(&wanted) {
                std::cmp::Ordering::Equal => self.entries[mid].0.as_str().cmp(id),
                other => other,
            };
            match order {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => return Ok(mid),
            }
        }
        Err(low)
    }

    fn insert(&mut self, at: usize, id: String, versions: VersionList) {
        self.prefixes.insert(at, id_prefix(&id));
        self.entries.insert(at, Arc::new((id, versions)));
    }
}

/// One table's changes since the last published primary run: id -> versions
/// in ascending commit order, sorted by id.
///
/// The entries live in chunks behind `Arc`, so a copy of the delta shares
/// them: cloning costs one reference count per chunk, and a write to a
/// shared chunk copies that chunk alone. That lets a reader take the delta
/// out of the state lock and walk it after releasing the lock, while the
/// next commit keeps writing to its own version. Ids almost always arrive in
/// increasing order, so a write is usually an append to the last chunk; an
/// id out of order is inserted into its chunk, which splits when it doubles.
#[derive(Clone, Default)]
struct PrimaryTableDelta {
    chunks: Vec<Arc<DeltaChunk>>,
    /// `firsts[c]` is the prefix of the first id of `chunks[c]`. Chunks are
    /// never empty.
    firsts: Vec<IdPrefix>,
}

impl PrimaryTableDelta {
    /// The chunk that holds `id` if any chunk does: the last one whose first
    /// id is not greater than `id`, or the first chunk.
    fn chunk_for(&self, id: &str) -> usize {
        let wanted = id_prefix(id);
        let mut low = 0usize;
        let mut high = self.chunks.len();
        // Count the chunks whose first id is <= `id`.
        while low < high {
            let mid = low + (high - low) / 2;
            let first_not_greater = match self.firsts[mid].cmp(&wanted) {
                std::cmp::Ordering::Equal => self.chunks[mid].entries[0].0.as_str() <= id,
                std::cmp::Ordering::Less => true,
                std::cmp::Ordering::Greater => false,
            };
            if first_not_greater {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        low.saturating_sub(1)
    }

    /// `(chunk, position)` of `id`, or where it would be inserted.
    fn locate(&self, id: &str) -> std::result::Result<(usize, usize), (usize, usize)> {
        if self.chunks.is_empty() {
            return Err((0, 0));
        }
        let chunk = self.chunk_for(id);
        match self.chunks[chunk].search(id) {
            Ok(at) => Ok((chunk, at)),
            Err(at) => Err((chunk, at)),
        }
    }

    fn get(&self, id: &str) -> Option<&VersionList> {
        let (chunk, at) = self.locate(id).ok()?;
        Some(&self.chunks[chunk].entries[at].1)
    }

    fn get_mut(&mut self, id: &str) -> Option<&mut VersionList> {
        let (chunk, at) = self.locate(id).ok()?;
        Some(&mut Arc::make_mut(&mut Arc::make_mut(&mut self.chunks[chunk]).entries[at]).1)
    }

    fn push(&mut self, id: String, entry: VersionEntry) {
        // The common case: an id past every id so far, or the last one again.
        if let Some(last_chunk) = self.chunks.last() {
            let (last, _) = &**last_chunk.entries.last().expect("chunks are never empty");
            match last.as_str().cmp(id.as_str()) {
                std::cmp::Ordering::Less => {
                    if last_chunk.entries.len() >= DELTA_CHUNK_ENTRIES {
                        self.push_chunk(id, VersionList::one(entry));
                    } else {
                        let chunk = Arc::make_mut(self.chunks.last_mut().expect("checked above"));
                        chunk.prefixes.push(id_prefix(&id));
                        chunk.entries.push(Arc::new((id, VersionList::one(entry))));
                    }
                    return;
                }
                std::cmp::Ordering::Equal => {
                    let chunk = Arc::make_mut(self.chunks.last_mut().expect("checked above"));
                    Arc::make_mut(chunk.entries.last_mut().expect("never empty"))
                        .1
                        .push(entry);
                    return;
                }
                std::cmp::Ordering::Greater => {}
            }
        } else {
            self.push_chunk(id, VersionList::one(entry));
            return;
        }
        match self.locate(&id) {
            Ok((chunk, at)) => {
                Arc::make_mut(&mut Arc::make_mut(&mut self.chunks[chunk]).entries[at])
                    .1
                    .push(entry);
            }
            Err((chunk, at)) => {
                let target = Arc::make_mut(&mut self.chunks[chunk]);
                target.insert(at, id, VersionList::one(entry));
                if at == 0 {
                    self.firsts[chunk] = target.prefixes[0];
                }
                if target.entries.len() > 2 * DELTA_CHUNK_ENTRIES {
                    self.split(chunk);
                }
            }
        }
    }

    fn push_chunk(&mut self, id: String, versions: VersionList) {
        let prefix = id_prefix(&id);
        self.firsts.push(prefix);
        self.chunks.push(Arc::new(DeltaChunk {
            entries: vec![Arc::new((id, versions))],
            prefixes: vec![prefix],
        }));
    }

    fn split(&mut self, chunk: usize) {
        let target = Arc::make_mut(&mut self.chunks[chunk]);
        let half = target.entries.len() / 2;
        let upper = DeltaChunk {
            entries: target.entries.split_off(half),
            prefixes: target.prefixes.split_off(half),
        };
        self.firsts.insert(chunk + 1, upper.prefixes[0]);
        self.chunks.insert(chunk + 1, Arc::new(upper));
    }

    fn merge_versions(&mut self, id: String, versions: &VersionList) {
        if self.get(&id).is_none() {
            for version in versions.iter() {
                self.push(id.clone(), version.clone());
            }
            return;
        }
        self.get_mut(&id).expect("checked above").merge(versions);
    }

    fn iter(&self) -> impl Iterator<Item = (&String, &VersionList)> + '_ {
        self.chunks
            .iter()
            .flat_map(|chunk| chunk.entries.iter().map(|entry| (&entry.0, &entry.1)))
    }

    fn keys(&self) -> impl Iterator<Item = &String> + '_ {
        self.iter().map(|(id, _)| id)
    }

    fn values(&self) -> impl Iterator<Item = &VersionList> + '_ {
        self.iter().map(|(_, versions)| versions)
    }

    fn contains_key(&self, id: &str) -> bool {
        self.get(id).is_some()
    }

    fn range_after<'a>(
        &'a self,
        after: Option<&str>,
    ) -> impl Iterator<Item = (&'a String, &'a VersionList)> + 'a {
        let (first_chunk, first_at) = match after {
            None => (0, 0),
            Some(after) => match self.locate(after) {
                Ok((chunk, at)) => (chunk, at + 1),
                Err((chunk, at)) => (chunk, at),
            },
        };
        self.chunks
            .iter()
            .enumerate()
            .skip(first_chunk)
            .flat_map(move |(index, chunk)| {
                let skip = if index == first_chunk { first_at } else { 0 };
                chunk.entries[skip..]
                    .iter()
                    .map(|entry| (&entry.0, &entry.1))
            })
    }
}

#[cfg(test)]
mod primary_delta_tests {
    use super::*;

    fn entry(version: u64) -> VersionEntry {
        VersionEntry {
            version,
            kind: VKind::MemTombstone,
        }
    }

    /// A copy taken before a write keeps its versions, the writer sees every
    /// version in order, and a long history drops without deep recursion.
    #[test]
    fn version_list_shares_old_blocks_and_orders_versions() {
        let mut list = VersionList::default();
        let mut frozen = Vec::new();
        for version in 1..=200u64 {
            list.push(entry(version));
            if version % 37 == 0 {
                frozen.push((version, list.clone()));
            }
        }
        let ascending: Vec<u64> = list.iter().map(|e| e.version).collect();
        assert_eq!(ascending, (1..=200).collect::<Vec<_>>());
        let descending: Vec<u64> = list.newest_first().map(|e| e.version).collect();
        assert_eq!(descending, (1..=200).rev().collect::<Vec<_>>());
        assert_eq!(list.iter().next_back().map(|e| e.version), Some(200));
        assert_eq!(list.len(), 200);
        for (upto, copy) in &frozen {
            assert_eq!(copy.len() as u64, *upto);
            assert_eq!(
                copy.iter().map(|e| e.version).collect::<Vec<_>>(),
                (1..=*upto).collect::<Vec<_>>()
            );
            assert_eq!(copy.newest_at(u64::MAX).map(|e| e.version), Some(*upto));
        }
        assert_eq!(list.newest_at(100).map(|e| e.version), Some(100));
        assert!(list.newest_at(0).is_none());

        let mut other = VersionList::from_ascending([entry(0), entry(50), entry(250)]);
        other.merge(&list);
        let merged: Vec<u64> = other.iter().map(|e| e.version).collect();
        let mut want: Vec<u64> = (0..=200).collect();
        want.push(250);
        assert_eq!(merged, want);

        let mut long = VersionList::default();
        for version in 0..2_000_000u64 {
            long.push(entry(version));
        }
        drop(long);
    }

    /// Random pushes, merges and range reads agree with a `BTreeMap`, and a
    /// clone taken halfway keeps what it saw while the original moves on.
    #[test]
    fn chunked_delta_matches_a_sorted_map_and_clones_are_stable() {
        let mut delta = PrimaryTableDelta::default();
        let mut model: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut frozen: Option<(PrimaryTableDelta, BTreeMap<String, Vec<u64>>)> = None;
        for step in 0..20_000u64 {
            // Mostly increasing ids, like row keys, with some out of order
            // and some repeats.
            let id = match next() % 10 {
                0..=6 => format!("k{:08}", step),
                7 | 8 => format!("k{:08}", next() % (step + 1)),
                _ => format!("q{:03}", next() % 50),
            };
            delta.push(id.clone(), entry(step));
            model.entry(id).or_default().push(step);
            if step == 10_000 {
                frozen = Some((delta.clone(), model.clone()));
            }
        }
        let check = |delta: &PrimaryTableDelta, model: &BTreeMap<String, Vec<u64>>| {
            let got: Vec<(String, Vec<u64>)> = delta
                .iter()
                .map(|(id, versions)| (id.clone(), versions.iter().map(|v| v.version).collect()))
                .collect();
            let want: Vec<(String, Vec<u64>)> = model
                .iter()
                .map(|(id, v)| (id.clone(), v.clone()))
                .collect();
            assert_eq!(got, want);
            for (id, versions) in model.iter().step_by(37) {
                let found: Vec<u64> = delta.get(id).unwrap().iter().map(|v| v.version).collect();
                assert_eq!(&found, versions);
                let after: Vec<&String> = delta
                    .range_after(Some(id))
                    .map(|(id, _)| id)
                    .take(3)
                    .collect();
                let want_after: Vec<&String> = model
                    .range::<str, _>((
                        std::ops::Bound::Excluded(id.as_str()),
                        std::ops::Bound::Unbounded,
                    ))
                    .map(|(id, _)| id)
                    .take(3)
                    .collect();
                assert_eq!(after, want_after);
            }
            assert!(delta.get("zzz").is_none());
            assert_eq!(delta.range_after(None).count(), model.len());
            assert_eq!(delta.range_after(Some("a")).count(), model.len());
            assert_eq!(delta.range_after(Some("zzz")).count(), 0);
            for chunk in &delta.chunks {
                assert!(
                    !chunk.entries.is_empty() && chunk.entries.len() <= 2 * DELTA_CHUNK_ENTRIES
                );
            }
        };
        check(&delta, &model);
        let (frozen_delta, frozen_model) = frozen.unwrap();
        check(&frozen_delta, &frozen_model);
        // Merging into the live delta leaves the clone alone.
        let id = model.keys().nth(5).unwrap().clone();
        delta.merge_versions(id.clone(), &VersionList::one(entry(1)));
        let versions = model.get_mut(&id).unwrap();
        versions.push(1);
        versions.sort_unstable();
        versions.dedup();
        check(&delta, &model);
        check(&frozen_delta, &frozen_model);
    }
}

/// The identity value stored in a row's payload, for the conversion that
/// re-keys a table by it. `ordinal` is the identity column's position in the
/// schema, which is what a positional payload is indexed by.
fn payload_identity(payload: &[u8], schema: &TableSchema, ordinal: usize) -> Result<i64> {
    let name = schema.columns[ordinal].name.as_str();
    let wanted = [name];
    let projection = RowProjection::new(Some(schema), Some(&wanted));
    // An identity is an int, never out of line, so no blob directory is
    // needed to read it.
    let record = decode_record_keep(payload, None, &projection)?;
    match record.get(name) {
        Some(Value::Int64(value)) if *value >= 1 => Ok(*value),
        other => Err(Error::Corrupt(format!(
            "row of '{}' has no usable identity in '{name}': {other:?}",
            schema.name
        ))),
    }
}

/// The physical key of a row whose table declares its own identity.
///
/// The key has to sort exactly as the identity does, because the primary
/// directory is sorted by it and a scan hands rows back in that order. Zero
/// padding to nineteen digits does that, but every comparison then reads
/// nineteen bytes, and a sampled profile of an indexed read put `memcmp`
/// first among named costs, ahead of the directory lookup itself.
///
/// So the digit count leads instead of padding: a longer number is a larger
/// one, and two numbers of the same length compare digit by digit exactly as
/// they compare numerically. An identity under ten million is eight bytes
/// rather than nineteen, which also fits more entries in a page and makes the
/// directory shallower. Identities are positive (`identity_request` rejects
/// the rest), so no sign has to be encoded.
pub(crate) fn identity_key(identity: i64) -> String {
    let digits = identity.to_string();
    let mut key = String::with_capacity(digits.len() + 1);
    // A letter, so the marker stays one byte for all nineteen possible
    // lengths and still orders by length.
    key.push((b'a' + digits.len() as u8) as char);
    key.push_str(&digits);
    key
}

/// The identity a record asks for, if any. `None` means "generate one".
fn identity_request(record: &Record, identity_name: &str) -> Result<Option<i64>> {
    match record.get(identity_name) {
        None => Ok(None),
        Some(Value::Int64(value)) if *value >= 1 => Ok(Some(*value)),
        Some(Value::Int64(_)) => Err(Error::SchemaViolation(format!(
            "identity column '{identity_name}' requires a positive int"
        ))),
        Some(_) => Err(Error::SchemaViolation(format!(
            "identity column '{identity_name}' requires an int"
        ))),
    }
}

fn key_prefix_len(table: &str) -> usize {
    4 + table.len()
}

/// One table's slice of the primary directory. See `PrimaryIdx::table_view`.
struct PrimaryTableView<'a> {
    runs: &'a [PrimaryRun],
    frozen: Option<&'a PrimaryTableDelta>,
    active: Option<&'a PrimaryTableDelta>,
    /// Key buffer already holding the table prefix; only the id is replaced.
    key: &'a mut Vec<u8>,
    prefix_len: usize,
}

impl PrimaryTableView<'_> {
    fn newest(&mut self, id: &str, max_version: u64) -> Result<Option<VersionEntry>> {
        // The overlays hold what was committed after the runs were published,
        // so every version in them is newer than every version in a run. A
        // visible version found here is therefore the answer, and the runs do
        // not have to be traversed at all — which for a row written since the
        // last checkpoint is the whole cost of reaching it.
        //
        // Version lists are kept in ascending commit order, so the newest
        // visible entry is the first one found walking backwards.
        let mut newest: Option<VersionEntry> = None;
        for versions in [self.frozen, self.active]
            .into_iter()
            .flatten()
            .filter_map(|delta| delta.get(id))
        {
            if let Some(entry) = versions.newest_at(max_version) {
                if newest
                    .as_ref()
                    .is_none_or(|current| entry.version > current.version)
                {
                    newest = Some(entry.clone());
                }
            }
        }
        if let Some(entry) = newest {
            debug_assert!(
                self.newest_in_runs(id, max_version)
                    .is_ok_and(|in_runs| in_runs.is_none_or(|run| run.version < entry.version)),
                "an overlay version must be newer than any run version of the same row"
            );
            return Ok(Some(entry));
        }
        self.newest_in_runs(id, max_version)
    }

    fn newest_in_runs(&mut self, id: &str, max_version: u64) -> Result<Option<VersionEntry>> {
        self.key.truncate(self.prefix_len);
        self.key.extend_from_slice(id.as_bytes());
        let mut newest: Option<VersionEntry> = None;
        for run in self.runs {
            if !run.index.may_contain_key(self.key) {
                continue;
            }
            run.index.visit_table_key(self.key, |value| {
                let entry = decode_primary_entry(value)?;

                if entry.version <= max_version
                    && newest
                        .as_ref()
                        .is_none_or(|current| entry.version > current.version)
                {
                    newest = Some(entry);
                }
                Ok(true)
            })?;
        }
        Ok(newest)
    }
}

struct FrozenPrimary {
    version: u64,
    delta: Arc<PrimaryDelta>,
}

#[derive(Clone)]
struct PrimaryRun {
    meta: PrimaryRunMeta,
    index: Arc<PagedIndex>,
}

/// One table's primary directory taken out of the state lock by
/// `PrimaryIdx::table_snapshot`. Holding it costs the writers nothing: they
/// copy only the delta chunks they change while it is alive.
#[derive(Clone)]
struct PrimaryTableSnapshot {
    runs: Arc<Vec<PrimaryRun>>,
    frozen: Option<Arc<PrimaryTableDelta>>,
    active: Option<Arc<PrimaryTableDelta>>,
}

impl PrimaryTableSnapshot {
    /// `PrimaryIdx::table_view` over this snapshot.
    fn view<'a>(&'a self, table: &str, key: &'a mut Vec<u8>) -> PrimaryTableView<'a> {
        key.clear();
        key.extend_from_slice(&(table.len() as u32).to_be_bytes());
        key.extend_from_slice(table.as_bytes());
        PrimaryTableView {
            runs: self.runs.as_slice(),
            frozen: self.frozen.as_deref(),
            active: self.active.as_deref(),
            key,
            prefix_len: key_prefix_len(table),
        }
    }

    /// `PrimaryIdx::visit_table` over this snapshot.
    fn visit(
        &self,
        table: &str,
        after_id: Option<&str>,
        visit: impl FnMut(&str, &[VersionEntry]) -> Result<bool>,
    ) -> Result<()> {
        visit_primary_table(
            table,
            &self.runs,
            self.frozen.as_deref(),
            self.active.as_deref(),
            after_id,
            visit,
        )
    }
}

/// Visit one table's rows in id order, merging the runs with the frozen and
/// active deltas; `visit` gets every version of a row and returns `false`
/// to stop.
fn visit_primary_table(
    table: &str,
    runs: &[PrimaryRun],
    frozen: Option<&PrimaryTableDelta>,
    active: Option<&PrimaryTableDelta>,
    after_id: Option<&str>,
    mut visit: impl FnMut(&str, &[VersionEntry]) -> Result<bool>,
) -> Result<()> {
    let prefix = primary_table_prefix(table);
    let after_key = after_id.map(|after| primary_key(table, after));
    let mut cursors: Vec<_> = runs
        .iter()
        .map(|run| {
            PrimaryTableCursor::new(
                run.index.prefix_cursor_after(&prefix, after_key.as_deref()),
                table,
            )
        })
        .collect();
    let mut heads: Vec<_> = cursors
        .iter_mut()
        .map(|cursor| cursor.next_group_into(Vec::new()))
        .collect::<Result<_>>()?;
    let mut deltas = Vec::with_capacity(2);
    for ids in [frozen, active].into_iter().flatten() {
        deltas.push(ids.range_after(after_id));
    }
    let mut delta_heads: Vec<_> = deltas.iter_mut().map(Iterator::next).collect();

    // Ids are borrowed from the mapped runs and the delta chunks, both alive
    // for the whole walk, and the merge reuses one version buffer across
    // rows while every run cursor recycles its own, so a steady scan neither
    // copies an id nor allocates per visited record.
    let mut versions: Vec<VersionEntry> = Vec::new();
    let control = crate::QueryControl::current();
    let mut visited = 0usize;
    loop {
        if visited.is_multiple_of(256) {
            if let Some(control) = &control {
                control.check()?;
            }
        }
        visited = visited.wrapping_add(1);
        let run_id = heads
            .iter()
            .filter_map(|head| head.as_ref().map(|(id, _)| *id))
            .min();
        let delta_id = delta_heads
            .iter()
            .filter_map(|head| head.map(|(id, _)| id.as_str()))
            .min();
        let next_id = match (run_id, delta_id) {
            (None, None) => break,
            (Some(id), None) | (None, Some(id)) => id,
            (Some(run), Some(delta)) => run.min(delta),
        };
        versions.clear();
        for (cursor, head) in cursors.iter_mut().zip(&mut heads) {
            if head.as_ref().is_some_and(|(id, _)| *id == next_id) {
                let (_, mut run_versions) = head.take().expect("matching run head");
                versions.append(&mut run_versions);
                *head = cursor.next_group_into(run_versions)?;
            }
        }
        for (delta, head) in deltas.iter_mut().zip(&mut delta_heads) {
            if head.is_some_and(|(id, _)| id.as_str() == next_id) {
                let (_, delta_versions) = head.take().expect("matching delta head");
                versions.extend(delta_versions.iter().cloned());
                *head = delta.next();
            }
        }
        if after_id.is_some_and(|after| next_id <= after) {
            continue;
        }
        // After a compaction almost every row has exactly one version,
        // and sources hand theirs over in ascending order, so the merge
        // is only needed when they actually interleave.
        if versions
            .windows(2)
            .any(|pair| pair[0].version >= pair[1].version)
        {
            versions.sort_unstable_by_key(|entry| entry.version);
            versions.dedup_by_key(|entry| entry.version);
        }
        if !visit(next_id, &versions)? {
            break;
        }
    }
    Ok(())
}

impl PrimaryIdx {
    fn empty() -> Self {
        Self {
            generation: 0,
            runs: Arc::new(Vec::new()),
            delta: HashMap::new(),
            frozen: None,
        }
    }

    fn resident(delta: PrimaryDelta) -> Self {
        Self {
            generation: 0,
            runs: Arc::new(Vec::new()),
            delta,
            frozen: None,
        }
    }

    #[cfg(test)]
    fn paged(base: PagedIndex) -> Self {
        let generation = base.dump_version();
        Self::paged_named(
            base,
            "primary.pidx".into(),
            PRIMARY_BASE_LEVEL,
            0,
            generation,
        )
    }

    fn paged_named(base: PagedIndex, file: String, level: u8, bytes: u64, generation: u64) -> Self {
        Self::paged_runs(
            generation,
            vec![PrimaryRun {
                meta: PrimaryRunMeta {
                    file,
                    level,
                    bytes,
                    generation,
                },
                index: Arc::new(base),
            }],
        )
    }

    fn paged_runs(generation: u64, runs: Vec<PrimaryRun>) -> Self {
        Self {
            generation,
            runs: Arc::new(runs),
            delta: HashMap::new(),
            frozen: None,
        }
    }

    fn run_metas(&self) -> Vec<PrimaryRunMeta> {
        self.runs.iter().map(|run| run.meta.clone()).collect()
    }

    fn push(&mut self, table: &str, id: String, entry: VersionEntry) {
        if let Some(ids) = self.delta.get_mut(table) {
            Arc::make_mut(ids).push(id, entry);
        } else {
            let mut ids = PrimaryTableDelta::default();
            ids.push(id, entry);
            self.delta.insert(table.to_owned(), Arc::new(ids));
        }
    }

    fn remove_delta_table(&mut self, table: &str) {
        self.delta.remove(table);
    }

    fn delta_memory_bytes(&self) -> usize {
        Self::map_memory_bytes(&self.delta)
    }

    fn map_memory_bytes(delta: &PrimaryDelta) -> usize {
        delta
            .iter()
            .map(|(table, ids)| {
                table.len()
                    + 96
                    + ids
                        .iter()
                        .map(|(id, versions)| {
                            id.len()
                                + 96
                                + ID_PREFIX_BYTES
                                + versions
                                    .iter()
                                    .map(|entry| match &entry.kind {
                                        VKind::MemPut(payload) => payload.len() + 40,
                                        _ => 40,
                                    })
                                    .sum::<usize>()
                        })
                        .sum::<usize>()
            })
            .sum()
    }

    fn visible(&self, table: &str, id: &str, max_version: u64) -> Result<Option<VersionEntry>> {
        self.newest_at_or_before(table, id, max_version)
    }

    fn newest_at_or_before(
        &self,
        table: &str,
        id: &str,
        max_version: u64,
    ) -> Result<Option<VersionEntry>> {
        let mut key = Vec::with_capacity(4 + table.len() + id.len());
        self.newest_at_or_before_with(table, id, max_version, &mut key)
    }

    /// `newest_at_or_before` reusing the caller's key buffer. Resolving a
    /// batch of ids from a secondary index calls this once per id, and the
    /// per-call key allocation was a measurable part of it.
    /// One table's view of the directory, resolved once for a batch of ids.
    ///
    /// Resolving a candidate row used to re-find the table in two hash maps
    /// and rebuild its key prefix, per id. A batch out of a secondary index
    /// does that hundreds of times for the same table.
    fn table_view<'a>(&'a self, table: &str, key: &'a mut Vec<u8>) -> PrimaryTableView<'a> {
        key.clear();
        key.extend_from_slice(&(table.len() as u32).to_be_bytes());
        key.extend_from_slice(table.as_bytes());
        PrimaryTableView {
            runs: self.runs.as_slice(),
            frozen: self
                .frozen
                .as_ref()
                .and_then(|frozen| frozen.delta.get(table))
                .map(Arc::as_ref),
            active: self.delta.get(table).map(Arc::as_ref),
            key,
            prefix_len: key_prefix_len(table),
        }
    }

    fn newest_at_or_before_with(
        &self,
        table: &str,
        id: &str,
        max_version: u64,
        key: &mut Vec<u8>,
    ) -> Result<Option<VersionEntry>> {
        // The overlays hold what was committed after the runs were published,
        // so every version in them is newer than every version in a run: one
        // found here is the answer and the runs need not be searched at all.
        // This is what `PrimaryTableView::newest` does, and this function was
        // missed when that landed. A hot row, a stock counter that every
        // checkout writes, is always answered from the overlay, and the run
        // search it used to pay first was most of what an update cost.
        //
        // Version lists are kept in ascending commit order, so the newest
        // visible entry is the first one found walking backwards.
        let mut newest: Option<VersionEntry> = None;
        for delta in [
            self.frozen
                .as_ref()
                .and_then(|frozen| frozen.delta.get(table))
                .and_then(|table| table.get(id)),
            self.delta.get(table).and_then(|table| table.get(id)),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(entry) = delta.newest_at(max_version) {
                if newest
                    .as_ref()
                    .is_none_or(|current| entry.version > current.version)
                {
                    newest = Some(entry.clone());
                }
            }
        }
        encode_primary_key_into(table, id, key);
        let key = &key[..];
        if let Some(entry) = newest {
            debug_assert!(
                self.newest_in_runs_at(key, max_version)
                    .is_ok_and(|in_runs| in_runs.is_none_or(|run| run.version < entry.version)),
                "an overlay version must be newer than any run version of the same row"
            );
            return Ok(Some(entry));
        }
        self.newest_in_runs_at(key, max_version)
    }

    /// The newest version of an encoded key at or before `max_version` that
    /// the published runs hold.
    fn newest_in_runs_at(&self, key: &[u8], max_version: u64) -> Result<Option<VersionEntry>> {
        let mut newest: Option<VersionEntry> = None;
        for run in self.runs.iter() {
            if !run.index.may_contain_key(key) {
                continue;
            }
            run.index.visit_key(key, |value| {
                let entry = decode_primary_entry(value)?;
                if entry.version <= max_version
                    && newest
                        .as_ref()
                        .is_none_or(|current| entry.version > current.version)
                {
                    newest = Some(entry);
                }
                Ok(true)
            })?;
        }
        Ok(newest)
    }

    fn visit_table(
        &self,
        table: &str,
        after_id: Option<&str>,
        visit: impl FnMut(&str, &[VersionEntry]) -> Result<bool>,
    ) -> Result<()> {
        visit_primary_table(
            table,
            &self.runs,
            self.frozen
                .as_ref()
                .and_then(|frozen| frozen.delta.get(table))
                .map(Arc::as_ref),
            self.delta.get(table).map(Arc::as_ref),
            after_id,
            visit,
        )
    }

    /// One table's directory as of now, detached from the state lock: the
    /// caller releases the lock and walks it (`PrimaryTableSnapshot`). The
    /// directory is multi-version, so rows committed afterwards only add
    /// versions newer than any snapshot taken before them, which readers
    /// already skip.
    fn table_snapshot(&self, table: &str) -> PrimaryTableSnapshot {
        PrimaryTableSnapshot {
            runs: self.runs.clone(),
            frozen: self
                .frozen
                .as_ref()
                .and_then(|frozen| frozen.delta.get(table))
                .cloned(),
            active: self.delta.get(table).cloned(),
        }
    }

    #[cfg(test)]
    fn write_paged_for_catalog(
        &self,
        target: &Path,
        temp_dir: &Path,
        dump_version: u64,
        budget: usize,
        catalog: &Catalog,
    ) -> Result<()> {
        let mut writer = ExternalPagedWriter::new(target, temp_dir, dump_version, budget)?;
        for schema in &catalog.tables {
            self.visit_table(&schema.name, None, |id, versions| {
                let key = primary_key(&schema.name, id);
                for entry in versions.iter().filter(|entry| entry.version > schema.epoch) {
                    writer.add(&key, &encode_primary_entry(entry)?)?;
                }
                Ok(true)
            })?;
        }
        writer.finish()
    }
}

struct PrimaryTableCursor<'a> {
    cursor: PagedPrefixCursor<'a>,
    table: &'a str,
    pending: Option<(&'a str, VersionEntry)>,
}

impl<'a> PrimaryTableCursor<'a> {
    fn new(cursor: PagedPrefixCursor<'a>, table: &'a str) -> Self {
        Self {
            cursor,
            table,
            pending: None,
        }
    }

    /// Next record id with all of its versions in this run. The id borrows
    /// the mapped run; `versions` is a caller-provided buffer whose capacity
    /// is reused, and the returned pair owns it until the caller hands it
    /// back.
    fn next_group_into(
        &mut self,
        mut versions: Vec<VersionEntry>,
    ) -> Result<Option<(&'a str, Vec<VersionEntry>)>> {
        versions.clear();
        let first = match self.pending.take() {
            Some(entry) => Some(entry),
            None => self.next_entry()?,
        };
        let Some((id, first)) = first else {
            return Ok(None);
        };
        versions.push(first);
        while let Some((next_id, entry)) = self.next_entry()? {
            if next_id != id {
                self.pending = Some((next_id, entry));
                break;
            }
            versions.push(entry);
        }
        Ok(Some((id, versions)))
    }

    fn next_entry(&mut self) -> Result<Option<(&'a str, VersionEntry)>> {
        let Some((key, value)) = self.cursor.next()? else {
            return Ok(None);
        };
        let (table, id) = split_primary_key(key)?;
        if table != self.table.as_bytes() {
            return Err(Error::Corrupt(
                "primary index: table prefix mismatch".into(),
            ));
        }
        Ok(Some((primary_id_str(id)?, decode_primary_entry(value)?)))
    }
}

/// A primary id read back from a run. Ids are almost always ASCII, and an
/// ASCII check is a few word compares where full UTF-8 validation was an
/// eighth of a full-table walk.
#[inline]
fn primary_id_str(id: &[u8]) -> Result<&str> {
    if id.is_ascii() {
        // SAFETY: every ASCII byte string is valid UTF-8.
        return Ok(unsafe { std::str::from_utf8_unchecked(id) });
    }
    std::str::from_utf8(id).map_err(|_| Error::Corrupt("primary index: invalid id utf8".into()))
}

fn primary_table_prefix(table: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(4 + table.len());
    key.extend_from_slice(&(table.len() as u32).to_be_bytes());
    key.extend_from_slice(table.as_bytes());
    key
}

fn primary_key(table: &str, id: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(4 + table.len() + id.len());
    encode_primary_key_into(table, id, &mut key);
    key
}

fn encode_primary_key_into(table: &str, id: &str, key: &mut Vec<u8>) {
    key.clear();
    key.extend_from_slice(&(table.len() as u32).to_be_bytes());
    key.extend_from_slice(table.as_bytes());
    key.extend_from_slice(id.as_bytes());
}

/// Split a primary key into its table and id halves without validating
/// either: a scan compares the table as bytes and only the id becomes a
/// string, so validating both once per index entry was pure overhead.
fn split_primary_key(key: &[u8]) -> Result<(&[u8], &[u8])> {
    if key.len() < 4 {
        return Err(Error::Corrupt("primary index: truncated key".into()));
    }
    let table_len = u32::from_be_bytes(key[..4].try_into().expect("four bytes")) as usize;
    let table_end = 4usize
        .checked_add(table_len)
        .filter(|end| *end <= key.len())
        .ok_or_else(|| Error::Corrupt("primary index: invalid table length".into()))?;
    Ok((&key[4..table_end], &key[table_end..]))
}

fn encode_primary_entry(entry: &VersionEntry) -> Result<Vec<u8>> {
    let mut value = Vec::with_capacity(25);
    encode_primary_entry_into(entry, &mut value)?;
    Ok(value)
}

fn encode_primary_entry_into(entry: &VersionEntry, value: &mut Vec<u8>) -> Result<()> {
    value.clear();
    value.reserve(25);
    value.extend_from_slice(&entry.version.to_be_bytes());
    match entry.kind {
        VKind::SegPut {
            segment,
            payload_offset,
            payload_len,
        } => {
            value.push(0);
            value.extend_from_slice(&segment.to_le_bytes());
            value.extend_from_slice(&payload_offset.to_le_bytes());
            value.extend_from_slice(&payload_len.to_le_bytes());
        }
        VKind::SegTombstone => value.push(1),
        VKind::MemPut(_) | VKind::MemTombstone => {
            return Err(Error::InvalidArgument(
                "primary index base cannot contain memtable entries".into(),
            ))
        }
    }
    Ok(())
}

fn decode_primary_entry(value: &[u8]) -> Result<VersionEntry> {
    if value.len() < 9 {
        return Err(Error::Corrupt("primary index: truncated entry".into()));
    }
    let version = u64::from_be_bytes(value[..8].try_into().expect("eight bytes"));
    let kind = match value[8] {
        0 if value.len() == 25 => VKind::SegPut {
            segment: u32::from_le_bytes(value[9..13].try_into().expect("four bytes")),
            payload_offset: u64::from_le_bytes(value[13..21].try_into().expect("eight bytes")),
            payload_len: u32::from_le_bytes(value[21..25].try_into().expect("four bytes")),
        },
        1 if value.len() == 9 => VKind::SegTombstone,
        _ => return Err(Error::Corrupt("primary index: invalid entry".into())),
    };
    Ok(VersionEntry { version, kind })
}

fn primary_index_path(dir: &Path) -> PathBuf {
    dir.join(INDEXES_DIR).join("primary.pidx")
}

fn load_primary_runs(dir: &Path, generation: u64) -> Result<PrimaryIdx> {
    let indexes_dir = dir.join(INDEXES_DIR);
    let manifest = PrimaryRunManifest::load(&indexes_dir, generation)?;
    let mut seen = HashSet::new();
    let mut runs = Vec::with_capacity(manifest.runs.len());
    for meta in manifest.runs {
        if !seen.insert(meta.file.clone()) {
            return Err(Error::Corrupt(
                "primary run manifest: duplicate filename".into(),
            ));
        }
        let path = indexes_dir.join(&meta.file);
        if fs::metadata(&path)?.len() != meta.bytes {
            return Err(Error::Corrupt(format!(
                "primary run {} has the wrong length",
                meta.file
            )));
        }
        let index = PagedIndex::open(&path)?;
        if index.dump_version() != meta.generation {
            return Err(Error::Corrupt(format!(
                "primary run {} has the wrong generation",
                meta.file
            )));
        }
        index.validate_pages()?;
        runs.push(PrimaryRun {
            index: Arc::new(index),
            meta,
        });
    }
    Ok(PrimaryIdx::paged_runs(manifest.generation, runs))
}

fn publish_primary_run_manifest(dir: &Path, generation: u64, index: &PrimaryIdx) -> Result<()> {
    PrimaryRunManifest::new(generation, index.run_metas()).publish(&dir.join(INDEXES_DIR))
}

fn cleanup_primary_run_orphans(dir: &Path) {
    let indexes_dir = dir.join(INDEXES_DIR);
    // An unreadable manifest must not be mistaken for an empty run set: that
    // would sweep every live run and force a full rebuild on the next open.
    let Some(referenced) = PrimaryRunManifest::referenced_files(&indexes_dir) else {
        return;
    };
    let keep: HashSet<_> = referenced.into_iter().collect();
    let Ok(entries) = fs::read_dir(&indexes_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let is_run = name.starts_with("primary-L") && name.ends_with(".pidx.run");
        let is_partial = name.starts_with("primary-L") && name.ends_with(".run.tmp");
        if (is_run && !keep.contains(name)) || is_partial {
            let _ = fs::remove_file(path);
        }
    }
}

fn primary_compaction_level(index: &PrimaryIdx) -> Option<u8> {
    let mut counts = BTreeMap::<u8, usize>::new();
    for run in index.runs.iter() {
        if run.meta.level != PRIMARY_BASE_LEVEL {
            *counts.entry(run.meta.level).or_default() += 1;
        }
    }
    counts
        .into_iter()
        .find_map(|(level, count)| (count >= PRIMARY_LEVEL_FANOUT).then_some(level))
}

fn primary_compaction_needed(shared: &Shared) -> bool {
    !shared.opts.read_only
        && primary_compaction_level(&shared.state.read().unwrap().index).is_some()
}

fn maybe_schedule_primary_compaction(shared: &Shared) {
    if !primary_compaction_needed(shared)
        || shared
            .primary_compaction_scheduled
            .compare_exchange(false, true, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
            .is_err()
    {
        return;
    }
    let sent = shared
        .maintenance_tx
        .lock_unpoisoned()
        .as_ref()
        .is_some_and(|sender| sender.send(MaintenanceJob::CompactPrimaryRuns).is_ok());
    if !sent {
        shared
            .primary_compaction_scheduled
            .store(false, AtomicOrdering::Release);
    }
}

/// Merge one size tier without holding the commit or state locks while files
/// are scanned. Publication rechecks the selected immutable inputs: a
/// concurrent checkpoint may append another L0 safely, while canonical data
/// compaction replaces the selected set and makes this output disposable.
fn compact_one_primary_level(shared: &Arc<Shared>) -> Result<()> {
    let started = Instant::now();
    let (generation, level, selected) = {
        let state = shared.state.read().unwrap();
        let Some(level) = primary_compaction_level(&state.index) else {
            return Ok(());
        };
        let selected = state
            .index
            .runs
            .iter()
            .filter(|run| run.meta.level == level)
            .take(PRIMARY_LEVEL_FANOUT)
            .map(|run| (run.meta.clone(), run.index.clone()))
            .collect::<Vec<_>>();
        (state.index.generation, level, selected)
    };
    let indexes_dir = shared.dir.join(INDEXES_DIR);
    let next_level = level.saturating_add(1).min(PRIMARY_BASE_LEVEL - 1);
    let file = format!("primary-L{next_level}-{}.pidx.run", Ulid::new());
    let path = indexes_dir.join(&file);
    // Keep the merge under a name that runtime orphan cleanup deliberately
    // ignores. It becomes a normal run only after acquiring the publication
    // mutex, so a concurrent checkpoint cannot delete an in-flight output.
    let pending = path.with_file_name(format!("{file}.primary-pending"));
    let tmp = path.with_file_name(format!("{file}.primary-pending.tmp"));
    let inputs: Vec<&PagedIndex> = selected.iter().map(|(_, index)| index.as_ref()).collect();
    if let Err(error) = merge_paged_indexes(&tmp, &inputs, generation) {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    fs::rename(&tmp, &pending)?;
    fsync_dir(&indexes_dir)?;
    let output_bytes = fs::metadata(&pending)?.len();
    let output_meta = PrimaryRunMeta {
        file,
        level: next_level,
        bytes: output_bytes,
        generation,
    };
    let directory_estimate = usize::try_from(output_bytes / 32)
        .unwrap_or(usize::MAX)
        .clamp(4096, shared.opts.memory.maintenance_pool_bytes);
    let maintenance_memory = shared
        .memory_governor
        .acquire(MemoryPool::Maintenance, directory_estimate);
    let output_index = Arc::new(PagedIndex::open(&pending)?);

    // Commit paths acquire the commit mutex before maintenance admission.
    // Release the working-set permit before publication to preserve that
    // global lock order; publication itself allocates no database-sized set.
    drop(maintenance_memory);
    let _publication = shared.primary_manifest_publication.lock_unpoisoned();
    fs::rename(&pending, &path)?;
    fsync_dir(&indexes_dir)?;
    let selected_names: HashSet<_> = selected
        .iter()
        .map(|(meta, _)| meta.file.as_str())
        .collect();
    let (expected_generation, metas) = {
        let _commit = shared.commit.lock();
        let state = shared.state.read().unwrap();
        // A checkpoint may append another immutable L0 while this merge runs.
        // Those selected inputs remain valid. A canonical segment rewrite, on
        // the other hand, replaces them and makes this predicate fail.
        let still_current = selected
            .iter()
            .all(|(meta, _)| state.index.runs.iter().any(|run| run.meta == *meta));
        if !still_current {
            drop(state);
            let _ = fs::remove_file(&path);
            return Ok(());
        }
        let mut metas: Vec<_> = state
            .index
            .runs
            .iter()
            .filter(|run| !selected_names.contains(run.meta.file.as_str()))
            .map(|run| run.meta.clone())
            .collect();
        metas.push(output_meta.clone());
        (state.index.generation, metas)
    };
    PrimaryRunManifest::new(expected_generation, metas)
        .prepare(&indexes_dir)?
        .publish()?;

    let _commit = shared.commit.lock();
    let mut state = shared.state.write().unwrap();
    let still_current = state.index.generation == expected_generation
        && selected
            .iter()
            .all(|(meta, _)| state.index.runs.iter().any(|run| run.meta == *meta));
    if !still_current {
        // A canonical rewrite does not depend on this disposable manifest and
        // may race the unlocked rename. Restore the run set matching its new
        // generation before deleting our unused output.
        PrimaryRunManifest::new(state.index.generation, state.index.run_metas())
            .publish(&indexes_dir)?;
        drop(state);
        let _ = fs::remove_file(&path);
        return Ok(());
    }
    Arc::make_mut(&mut state.index.runs)
        .retain(|run| !selected_names.contains(run.meta.file.as_str()));
    Arc::make_mut(&mut state.index.runs).push(PrimaryRun {
        meta: output_meta,
        index: output_index,
    });
    drop(state);
    shared
        .primary_run_compaction_count
        .fetch_add(1, AtomicOrdering::Relaxed);
    shared.primary_run_compaction_nanos.fetch_add(
        started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
        AtomicOrdering::Relaxed,
    );
    shared.primary_run_compaction_bytes_read.fetch_add(
        selected.iter().map(|(meta, _)| meta.bytes).sum(),
        AtomicOrdering::Relaxed,
    );
    shared
        .primary_run_compaction_bytes_written
        .fetch_add(output_bytes, AtomicOrdering::Relaxed);
    cleanup_primary_run_orphans(&shared.dir);
    Ok(())
}

fn secondary_compaction_target(state: &State) -> Option<((String, String), u8)> {
    state.secondary.iter().find_map(|(key, index)| {
        let mut counts = BTreeMap::<u8, usize>::new();
        for run in index.runs.iter() {
            if run.meta.level != DERIVED_BASE_LEVEL {
                *counts.entry(run.meta.level).or_default() += 1;
            }
        }
        counts.into_iter().find_map(|(level, count)| {
            (count >= DERIVED_LEVEL_FANOUT).then(|| (key.clone(), level))
        })
    })
}

fn secondary_compaction_needed(shared: &Shared) -> bool {
    !shared.opts.read_only && secondary_compaction_target(&shared.state.read().unwrap()).is_some()
}

fn maybe_schedule_secondary_compaction(shared: &Shared) {
    if !secondary_compaction_needed(shared)
        || shared
            .secondary_compaction_scheduled
            .compare_exchange(false, true, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
            .is_err()
    {
        return;
    }
    let sent = shared
        .maintenance_tx
        .lock_unpoisoned()
        .as_ref()
        .is_some_and(|sender| sender.send(MaintenanceJob::CompactSecondaryRuns).is_ok());
    if !sent {
        shared
            .secondary_compaction_scheduled
            .store(false, AtomicOrdering::Release);
    }
}

/// Compact one equality-index level. Operation versions are embedded in each
/// value, so the streaming merge can retain exactly the newest add/tombstone
/// for every `(indexed value, id)` pair regardless of overlapping levels.
fn compact_one_secondary_level(shared: &Arc<Shared>) -> Result<()> {
    let started = Instant::now();
    let (key, generation, level, selected) = {
        let state = shared.state.read().unwrap();
        let Some((key, level)) = secondary_compaction_target(&state) else {
            return Ok(());
        };
        let index = state
            .secondary
            .get(&key)
            .expect("secondary compaction target exists");
        let selected = index
            .runs
            .iter()
            .filter(|run| run.meta.level == level)
            .take(DERIVED_LEVEL_FANOUT)
            .map(|run| (run.meta.clone(), run.index.clone()))
            .collect::<Vec<_>>();
        (key, index.generation, level, selected)
    };
    let indexes_dir = shared.dir.join(INDEXES_DIR);
    let next_level = level.saturating_add(1).min(DERIVED_BASE_LEVEL - 1);
    let file = sidx_run_filename(&shared.dir, &key.0, &key.1, next_level);
    let path = indexes_dir.join(&file);
    let tmp = path.with_file_name(format!("{file}.tmp"));
    let inputs: Vec<&PagedIndex> = selected.iter().map(|(_, index)| index.as_ref()).collect();
    if let Err(error) = merge_paged_indexes_latest_value(&tmp, &inputs, generation) {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    fs::rename(&tmp, &path)?;
    fsync_dir(&indexes_dir)?;
    let output_bytes = fs::metadata(&path)?.len();
    let output_meta = DerivedRunMeta {
        file,
        level: next_level,
        bytes: output_bytes,
        generation,
    };
    let output_index = Arc::new(PagedIndex::open(&path)?);
    validate_secondary_run(&output_index)?;
    let _publication = shared.derived_manifest_publication.lock_unpoisoned();

    let selected_names: HashSet<_> = selected
        .iter()
        .map(|(meta, _)| meta.file.as_str())
        .collect();
    let manifest = {
        let _commit = shared.commit.lock();
        let state = shared.state.read().unwrap();
        let Some(index) = state.secondary.get(&key) else {
            drop(state);
            let _ = fs::remove_file(&path);
            return Ok(());
        };
        let still_current = index.generation == generation
            && selected
                .iter()
                .all(|(meta, _)| index.runs.iter().any(|run| run.meta == *meta));
        if !still_current {
            drop(state);
            let _ = fs::remove_file(&path);
            return Ok(());
        }
        let mut metas: Vec<_> = index
            .runs
            .iter()
            .filter(|run| !selected_names.contains(run.meta.file.as_str()))
            .map(|run| run.meta.clone())
            .collect();
        metas.push(output_meta.clone());
        DerivedRunManifest::new(
            DerivedRunKind::Secondary,
            &key.0,
            &key.1,
            generation,
            metas,
            [0, 0],
        )
    };
    let manifest_outcome = manifest
        .prepare(&sidx_manifest_path(&shared.dir, &key.0, &key.1))?
        .publish()?;
    if let PublishOutcome::SyncFailed(error) = manifest_outcome {
        return Err(error.into());
    }

    let _commit = shared.commit.lock();
    let mut state = shared.state.write().unwrap();
    let Some(index) = state.secondary.get_mut(&key) else {
        drop(state);
        let _ = fs::remove_file(&path);
        return Ok(());
    };
    let still_current = index.generation == generation
        && selected
            .iter()
            .all(|(meta, _)| index.runs.iter().any(|run| run.meta == *meta));
    if !still_current {
        publish_secondary_manifest(&shared.dir, &key.0, &key.1, index.generation, index)?;
        drop(state);
        let _ = fs::remove_file(&path);
        return Ok(());
    }
    Arc::make_mut(&mut index.runs).retain(|run| !selected_names.contains(run.meta.file.as_str()));
    Arc::make_mut(&mut index.runs).push(SecRun {
        meta: output_meta,
        index: output_index,
    });
    let catalog = state.catalog.clone();
    drop(state);

    shared
        .secondary_run_compaction_count
        .fetch_add(1, AtomicOrdering::Relaxed);
    shared.secondary_run_compaction_nanos.fetch_add(
        started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
        AtomicOrdering::Relaxed,
    );
    shared.secondary_run_compaction_bytes_read.fetch_add(
        selected.iter().map(|(meta, _)| meta.bytes).sum(),
        AtomicOrdering::Relaxed,
    );
    shared
        .secondary_run_compaction_bytes_written
        .fetch_add(output_bytes, AtomicOrdering::Relaxed);
    if !shared.background_derived.lock_unpoisoned().running {
        cleanup_orphan_sidx(&shared.dir, &catalog);
    }
    Ok(())
}

fn text_compaction_target(state: &State) -> Option<((String, String), u8)> {
    state.text.iter().find_map(|(key, index)| {
        let index = index.read();
        let mut counts = BTreeMap::<u8, usize>::new();
        for run in &index.runs {
            if run.meta.level != DERIVED_BASE_LEVEL {
                *counts.entry(run.meta.level).or_default() += 1;
            }
        }
        counts.into_iter().find_map(|(level, count)| {
            (count >= DERIVED_LEVEL_FANOUT).then(|| (key.clone(), level))
        })
    })
}

fn text_compaction_needed(shared: &Shared) -> bool {
    !shared.opts.read_only && text_compaction_target(&shared.state.read().unwrap()).is_some()
}

fn maybe_schedule_text_compaction(shared: &Shared) {
    if !text_compaction_needed(shared)
        || shared
            .text_compaction_scheduled
            .compare_exchange(false, true, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
            .is_err()
    {
        return;
    }
    let sent = shared
        .maintenance_tx
        .lock_unpoisoned()
        .as_ref()
        .is_some_and(|sender| sender.send(MaintenanceJob::CompactTextRuns).is_ok());
    if !sent {
        shared
            .text_compaction_scheduled
            .store(false, AtomicOrdering::Release);
    }
}

fn compact_one_text_level(shared: &Arc<Shared>) -> Result<()> {
    let started = Instant::now();
    let (key, generation, level, selected, spec) = {
        let state = shared.state.read().unwrap();
        let Some((key, level)) = text_compaction_target(&state) else {
            return Ok(());
        };
        let index = state
            .text
            .get(&key)
            .expect("text compaction target exists")
            .read();
        let selected = index
            .runs
            .iter()
            .filter(|run| run.meta.level == level)
            .take(DERIVED_LEVEL_FANOUT)
            .map(|run| (run.meta.clone(), run.index.clone()))
            .collect::<Vec<_>>();
        (key, index.generation, level, selected, index.spec)
    };
    let indexes_dir = shared.dir.join(INDEXES_DIR);
    let next_level = level.saturating_add(1).min(DERIVED_BASE_LEVEL - 1);
    let file = tidx_run_filename(&shared.dir, &key.0, &key.1, next_level);
    let path = indexes_dir.join(&file);
    let tmp = path.with_file_name(format!("{file}.tmp"));
    let inputs: Vec<&PagedIndex> = selected.iter().map(|(_, index)| index.as_ref()).collect();
    if let Err(error) = merge_paged_indexes_latest_value(&tmp, &inputs, generation) {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    fs::rename(&tmp, &path)?;
    fsync_dir(&indexes_dir)?;
    let output_bytes = fs::metadata(&path)?.len();
    let output_meta = DerivedRunMeta {
        file,
        level: next_level,
        bytes: output_bytes,
        generation,
    };
    let output_index = Arc::new(PagedIndex::open(&path)?);
    validate_text_run(&output_index, spec)?;
    let _publication = shared.derived_manifest_publication.lock_unpoisoned();

    let selected_names: HashSet<_> = selected
        .iter()
        .map(|(meta, _)| meta.file.as_str())
        .collect();
    let manifest = {
        let _commit = shared.commit.lock();
        let state = shared.state.read().unwrap();
        let Some(index) = state.text.get(&key).map(IndexCell::read) else {
            drop(state);
            let _ = fs::remove_file(&path);
            return Ok(());
        };
        let still_current = index.generation == generation
            && selected
                .iter()
                .all(|(meta, _)| index.runs.iter().any(|run| run.meta == *meta));
        if !still_current {
            drop(index);
            drop(state);
            let _ = fs::remove_file(&path);
            return Ok(());
        }
        let mut metas: Vec<_> = index
            .runs
            .iter()
            .filter(|run| !selected_names.contains(run.meta.file.as_str()))
            .map(|run| run.meta.clone())
            .collect();
        metas.push(output_meta.clone());
        let (doc_count, total_len) = index.doc_stats();
        DerivedRunManifest::new(
            DerivedRunKind::Text,
            &key.0,
            &key.1,
            generation,
            metas,
            [doc_count, total_len],
        )
    };
    let manifest_outcome = manifest
        .prepare(&tidx_manifest_path(&shared.dir, &key.0, &key.1))?
        .publish()?;
    if let PublishOutcome::SyncFailed(error) = manifest_outcome {
        return Err(error.into());
    }

    let _commit = shared.commit.lock();
    let state = shared.state.write().unwrap();
    let Some(mut index) = state.text.get(&key).map(IndexCell::write) else {
        drop(state);
        let _ = fs::remove_file(&path);
        return Ok(());
    };
    let still_current = index.generation == generation
        && selected
            .iter()
            .all(|(meta, _)| index.runs.iter().any(|run| run.meta == *meta));
    if !still_current {
        let current_generation = index.generation;
        publish_text_manifest(&shared.dir, &key.0, &key.1, current_generation, &index)?;
        drop(index);
        drop(state);
        let _ = fs::remove_file(&path);
        return Ok(());
    }
    index
        .runs
        .retain(|run| !selected_names.contains(run.meta.file.as_str()));
    index.runs.push(TextRun {
        meta: output_meta,
        index: output_index,
    });
    drop(index);
    let catalog = state.catalog.clone();

    drop(state);

    shared
        .text_run_compaction_count
        .fetch_add(1, AtomicOrdering::Relaxed);
    shared.text_run_compaction_nanos.fetch_add(
        started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
        AtomicOrdering::Relaxed,
    );
    shared.text_run_compaction_bytes_read.fetch_add(
        selected.iter().map(|(meta, _)| meta.bytes).sum(),
        AtomicOrdering::Relaxed,
    );
    shared
        .text_run_compaction_bytes_written
        .fetch_add(output_bytes, AtomicOrdering::Relaxed);
    if !shared.background_derived.lock_unpoisoned().running {
        cleanup_orphan_tidx(&shared.dir, &catalog);
    }
    Ok(())
}

fn primary_generation(committed_version: u64, segments: &[SegmentMeta], catalog: &Catalog) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut mix = |byte: u8| {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100_0000_01b3);
    };
    for byte in committed_version.to_le_bytes() {
        mix(byte);
    }
    for segment in segments {
        for byte in segment
            .id
            .to_le_bytes()
            .into_iter()
            .chain(segment.len.to_le_bytes())
        {
            mix(byte);
        }
    }
    for table in &catalog.tables {
        for byte in (table.name.len() as u64)
            .to_le_bytes()
            .into_iter()
            .chain(table.name.bytes())
            .chain(table.epoch.to_le_bytes())
        {
            mix(byte);
        }
    }
    hash
}

/// Table name -> shared schema entry of one catalog.
type SchemaMap = HashMap<String, Arc<TableSchema>>;

/// What the reads need of the state, published at every release of the
/// state's write lock (`Shared::state.view()`).
///
/// A reader that takes it holds the state as of that release without the
/// lock: the directory of every table, every secondary index, the text and
/// vector index cells, the segment handles. The structures are shared with
/// the state (`PrimaryTableDelta`, `super::cow`), so publishing costs a few
/// reference counts per table and index, and the next write copies only what
/// it changes. The directory is multi-version, so a view also answers reads
/// at any version up to its own.
pub(crate) struct ReadView {
    version: u64,
    schemas: Arc<SchemaMap>,
    tables: HashMap<String, PrimaryTableSnapshot>,
    secondary: HashMap<(String, String), secondary::SecIdxView>,
    text: HashMap<(String, String), IndexCell<TextIdx>>,
    vector: HashMap<(String, String), IndexCell<VecIdx>>,
    readers: Arc<SegmentReaders>,
    /// The identity counters, the same objects the state holds.
    identities: Arc<HashMap<String, Arc<AtomicI64>>>,
    /// See `State::table_high_ids`.
    table_high_ids: HashMap<String, String>,
    /// The recent end of the state's change log.
    change_tail: ChangeLogTail,
}

/// The read view once it covers `version`. A version a reader has seen is
/// committed and was published inside the write section whose release
/// publishes the view, so this waits a moment at most; `None` after that
/// sends the caller to the locked path.
fn view_covering(shared: &Shared, version: u64) -> Option<Arc<ReadView>> {
    // `u64::MAX` asks for the newest committed state, which is what the
    // current view holds: it is replaced before the write lock is released,
    // so no reader of the lock could see anything newer. No view ever
    // reaches that version, and waiting for one only cost 64 yields per read.
    if version == u64::MAX {
        return Some(shared.state.view());
    }
    for _ in 0..64 {
        let view = shared.state.view();
        if view.version >= version {
            return Some(view);
        }
        std::thread::yield_now();
    }
    None
}

impl ReadView {
    fn of(st: &State) -> Self {
        Self {
            version: st.committed_version,
            schemas: st.schemas.clone(),
            tables: st
                .catalog
                .tables
                .iter()
                .map(|table| (table.name.clone(), st.index.table_snapshot(&table.name)))
                .collect(),
            secondary: st
                .secondary
                .iter()
                .map(|(key, index)| (key.clone(), index.view()))
                .collect(),
            text: st.text.clone(),
            vector: st.vector.clone(),
            readers: st.readers.clone(),
            identities: st.identity_high_water.clone(),
            table_high_ids: st.table_high_ids.clone(),
            change_tail: st.change_log.tail(),
        }
    }

    /// `State::latest_owned` as of this view.
    fn latest_owned(&self, table: &str, id: &str) -> Result<Option<VersionEntry>> {
        let (Some(schema), Some(directory)) = (self.schemas.get(table), self.tables.get(table))
        else {
            return Ok(None);
        };
        let mut key = Vec::new();
        Ok(directory
            .view(table, &mut key)
            .newest(id, u64::MAX)?
            .filter(|entry| entry.version > schema.epoch))
    }

    /// `State::id_is_above_high_watermark` as of this view.
    fn id_is_above_high_watermark(&self, table: &str, id: &str) -> bool {
        self.table_high_ids
            .get(table)
            .is_none_or(|high| id > high.as_str())
    }
}

/// A derived index behind its own lock, inside the state.
///
/// A search takes the state lock only to find the index and snapshot the
/// table's directory, then walks the index holding this lock alone. A commit
/// takes it for writing only when it changes that index, so the commits that
/// do not (a checkout touching a product's stock, a session touch) no longer
/// wait for searches in progress. Lock order: state, then index; a search
/// never asks for the state lock while it holds an index.
struct IndexCell<T>(Arc<RwLock<T>>);

impl<T> IndexCell<T> {
    fn new(index: T) -> Self {
        Self(Arc::new(RwLock::new(index)))
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, T> {
        self.0.read().unwrap_or_else(|poison| poison.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, T> {
        self.0.write().unwrap_or_else(|poison| poison.into_inner())
    }
}

impl<T> Clone for IndexCell<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

struct State {
    catalog: Catalog,
    /// The catalog's table entries, shared. Resolving a statement used to
    /// clone the whole schema out of the catalog before it could look at a
    /// column, which on a three-column table was 130 ns of a 1.8 µs point
    /// read and more on a wide one. Rebuilt whenever the catalog is replaced,
    /// which happens on DDL and on open, never on a statement.
    schemas: Arc<SchemaMap>,
    committed_version: u64,
    last_compaction_version: Option<u64>,
    /// Highest reserved integer identity per table. Committed values are
    /// carried in the WAL and checkpoints copy the map into the manifest.
    /// Atomic so a reservation is a `fetch_add` under the shared lock: taking
    /// the exclusive lock per inserted row stalled every reader and committer.
    identity_high_water: Arc<HashMap<String, Arc<AtomicI64>>>,
    /// table -> id -> versions in ascending commit order.
    index: PrimaryIdx,
    /// Greatest primary key observed in the current table epoch. Keys above
    /// this watermark are provably absent, which avoids run lookups for
    /// ordered imports and the normal monotonically increasing ULID path.
    table_high_ids: HashMap<String, String>,
    /// Segments containing at least one put superseded by a newer version.
    /// Clean append-only segments can be filtered sequentially without one
    /// primary-index lookup per row.
    superseded_segments: HashSet<u32>,
    /// (table, column) -> equality index over the latest committed state.
    secondary: HashMap<(String, String), SecIdx>,
    /// (table, column) -> ANN index over the latest committed state.
    vector: HashMap<(String, String), IndexCell<VecIdx>>,
    /// (table, column) -> full-text index over the latest committed state.
    text: HashMap<(String, String), IndexCell<TextIdx>>,
    /// Directory for out-of-line blob chunks.
    blobs: PathBuf,
    /// Shared with readers that take it out of the state lock; changed only
    /// when segments are added or replaced.
    readers: Arc<SegmentReaders>,
    segments: Vec<SegmentMeta>,
    next_segment_id: u32,
    /// Ids touched by recent commits; see `ChangeLog`.
    change_log: ChangeLog,
}

/// Ids touched by recent commits, oldest first, bounded by `CHANGE_LOG_MAX_IDS`.
///
/// The secondary indexes describe the *latest* committed state. A transaction
/// reads at an older snapshot, so an indexed lookup through a transaction takes
/// the index's ids as candidates, adds every id changed by commits after its
/// snapshot (which may have carried the searched value at that snapshot), and
/// re-reads each candidate at the snapshot version. When the snapshot predates
/// what the log still holds, callers fall back to a scan.
///
/// Entries are kept in chunks behind `Arc` so the read view can hold the
/// most recent ones (`ChangeLog::tail`) for a few reference counts.
#[derive(Default)]
struct ChangeLog {
    chunks: VecDeque<LogChunk>,
    total_ids: usize,
    /// Highest commit version whose ids were evicted or never recorded.
    unlogged_max: u64,
}

/// Entries per change-log chunk.
const CHANGE_LOG_CHUNK: usize = 64;

/// Chunks of the change log the read view holds: about two thousand recent
/// commits, a few hundred milliseconds at the busiest measured load, which a
/// statement inside a transaction rarely outlives.
const CHANGE_LOG_VIEW_CHUNKS: usize = 32;

type LogChunk = Arc<Vec<Arc<ChangeLogEntry>>>;

/// The recent end of the change log, as the read view holds it. It answers
/// `changed_after` for any version from where it starts on; older versions
/// count as unlogged, which sends the caller to the locked path.
#[derive(Clone, Default)]
struct ChangeLogTail {
    chunks: Vec<LogChunk>,
    unlogged_max: u64,
}

/// Ids of `table` changed by the entries newer than `version`, newest first.
fn changed_after_in<'a>(
    chunks: impl DoubleEndedIterator<Item = &'a LogChunk>,
    unlogged_max: u64,
    table: &str,
    version: u64,
) -> Option<Vec<&'a str>> {
    if unlogged_max > version {
        return None;
    }
    let mut out = Vec::new();
    for chunk in chunks.rev() {
        for entry in chunk.iter().rev() {
            if entry.version <= version {
                return Some(out);
            }
            if entry.table == table {
                out.extend(entry.ids.iter().map(String::as_str));
            }
        }
    }
    Some(out)
}

impl ChangeLogTail {
    fn changed_after(&self, table: &str, version: u64) -> Option<Vec<&str>> {
        changed_after_in(self.chunks.iter(), self.unlogged_max, table, version)
    }
}

#[cfg(test)]
mod change_log_tests {
    use super::*;

    /// The view's tail answers exactly like the whole log for versions it
    /// covers, refuses older ones, and a tail taken earlier keeps its answers
    /// while the log moves on.
    #[test]
    fn tail_matches_the_log_where_it_reaches_and_refuses_before() {
        let mut log = ChangeLog::default();
        for version in 1..=5_000u64 {
            let table = if version % 3 == 0 { "b" } else { "a" };
            log.push(version, table, vec![format!("id{version}")]);
        }
        let tail = log.tail();
        // The tail starts after the last version of the chunk before it; the
        // newest chunk may be partial, so that is a little later than 32
        // full chunks back.
        let reach = tail.unlogged_max;
        assert!(reach >= 5_000 - (CHANGE_LOG_CHUNK * CHANGE_LOG_VIEW_CHUNKS) as u64);
        assert!(reach <= 5_000 - (CHANGE_LOG_CHUNK * (CHANGE_LOG_VIEW_CHUNKS - 1)) as u64);

        for version in [4_999, 4_900, reach + 1, reach] {
            assert_eq!(
                tail.changed_after("a", version),
                log.changed_after("a", version),
                "version {version}"
            );
        }
        assert!(tail.changed_after("a", reach - 1).is_none());
        assert!(log.changed_after("a", reach - 1).is_some());
        let earlier = log.tail();
        for version in 5_001..=5_100u64 {
            log.push(version, "a", vec![format!("id{version}")]);
        }
        assert_eq!(earlier.changed_after("a", 4_990).unwrap().len(), 7);
        assert_eq!(log.changed_after("a", 4_990).unwrap().len(), 107);
    }
}

struct ChangeLogEntry {
    version: u64,
    table: String,
    ids: Vec<String>,
}

const CHANGE_LOG_MAX_IDS: usize = 200_000;

/// Largest posting volume a text query copies out of the index to rank without
/// the state lock; bigger queries rank under the lock, streaming.
const TEXT_COLLECT_MAX_POSTINGS: usize = 32_768;

/// Ids taken per step from a detached index snapshot: the lock is not held,
/// so a step only bounds the ids buffered at once.
const INDEX_SNAPSHOT_CHUNK_IDS: usize = 512;

/// What a statement asks of one indexed column, for `index_candidates_at`.
/// Values have the column's own type and are never NULL.
pub(crate) enum IndexReach {
    /// Both bounds inclusive; at least one is there.
    Range {
        column: String,
        lo: Option<Value>,
        hi: Option<Value>,
    },
    /// `column IN (...)`.
    Values { column: String, values: Vec<Value> },
}

impl IndexReach {
    pub(crate) fn column(&self) -> &str {
        match self {
            IndexReach::Range { column, .. } | IndexReach::Values { column, .. } => column,
        }
    }
}

/// A range on an indexed column drives a statement when it reaches at most
/// one row in this many; past that, reading the whole table costs less than
/// looking each row up.
const RANGE_MAX_FRACTION: usize = 4;
/// Below this many rows a scan is immediate and an index saves nothing.
const RANGE_MIN_ENTRIES: usize = 512;
/// An equality on another index that matches fewer rows than this is used
/// without measuring the range.
const RANGE_RIVAL_ROWS: usize = 256;
/// Share of the query's working memory the ids of a range may take: a
/// quarter, at some 64 bytes per id.
const RANGE_BYTES_PER_ID: usize = 4 * 64;

/// Every id that may hold `column = value` at `version`: the current members
/// of the column's secondary index plus the rows changed after `version`.
/// `None` without such an index, or when the change log no longer reaches
/// back to `version`.
fn historical_eq_candidates(
    st: &State,
    table: &str,
    column: &str,
    value: &Value,
    version: u64,
) -> Result<Option<BTreeSet<String>>> {
    let Some(index) = st.secondary.get(&single_secondary_index_key(table, column)) else {
        return Ok(None);
    };
    let mut candidates = index.ids(&index_key(value))?;
    // An identity column never changes after insert, so the index alone is
    // exact for it.
    let immutable = st
        .catalog
        .table(table)
        .and_then(|schema| schema.column(column))
        .is_some_and(|definition| definition.identity);
    if !immutable {
        let Some(changed) = st.change_log.changed_after(table, version) else {
            return Ok(None);
        };
        candidates.extend(changed.into_iter().map(str::to_owned));
    }
    Ok(Some(candidates))
}

/// Retain the segment handles the prepared entries live in, so their
/// payloads can be decoded after the state lock is released.
fn retain_segment_readers(
    st: &State,
    prepared: &[(IdSpan, VKind)],
    readers: &mut SegmentReaders,
) -> Result<()> {
    retain_segment_readers_from(&st.readers, prepared, readers)
}

/// `retain_segment_readers` from handles already taken out of the state.
fn retain_segment_readers_from(
    all: &SegmentReaders,
    prepared: &[(IdSpan, VKind)],
    readers: &mut SegmentReaders,
) -> Result<()> {
    for (_, kind) in prepared {
        if let VKind::SegPut { segment, .. } = kind {
            if !readers.contains_key(segment) {
                let reader = all
                    .get(segment)
                    .ok_or_else(|| Error::Corrupt(format!("missing segment {segment}")))?;
                readers.insert(*segment, reader.clone());
            }
        }
    }
    Ok(())
}

/// Decode the rows an equality batch resolved, with the state lock released,
/// stopping where the byte budget is spent. The caller resumes strictly
/// after the last row it received.
#[allow(clippy::too_many_arguments)]
fn decode_prepared_batch(
    blobs: &Path,
    readers: &SegmentReaders,
    projection: &RowProjection<'_>,
    implicit_id: bool,
    prepared: &[(IdSpan, VKind)],
    prepared_ids: &str,
    want_ids: bool,
    byte_budget: Option<usize>,
) -> Result<ScanBatch> {
    let mut rows = Vec::with_capacity(prepared.len());
    let mut ids = Vec::with_capacity(if want_ids { prepared.len() } else { 0 });
    let mut retained_bytes = 0usize;
    for (span, kind) in prepared {
        let id = span.of(prepared_ids);
        let mut record = read_record_kind_keep(blobs, readers, kind, projection)?;
        if implicit_id {
            projection.attach_id(&mut record, id);
        }
        if !record_fits_batch(&record, id, byte_budget, &mut retained_bytes)? {
            break;
        }
        if want_ids {
            ids.push(id.to_owned());
        }
        rows.push(record);
    }
    let next = prepared
        .get(rows.len().wrapping_sub(1))
        .map(|(span, _)| span.of(prepared_ids).to_owned());
    Ok(ScanBatch {
        rows,
        ids,
        next,
        handles: None,
    })
}

/// Query-memory reservation of a key-bounded statement (see `Db::query_admission_small_bytes`).
const QUERY_ADMISSION_SMALL_BYTES: usize = 256 * 1024;

impl ChangeLog {
    fn push(&mut self, version: u64, table: &str, ids: Vec<String>) {
        if ids.is_empty() {
            return;
        }
        self.total_ids = self.total_ids.saturating_add(ids.len());
        let entry = Arc::new(ChangeLogEntry {
            version,
            table: table.to_owned(),
            ids,
        });
        match self.chunks.back_mut() {
            Some(chunk) if chunk.len() < CHANGE_LOG_CHUNK => Arc::make_mut(chunk).push(entry),
            _ => self.chunks.push_back(Arc::new(vec![entry])),
        }
        while self.total_ids > CHANGE_LOG_MAX_IDS {
            let Some(front) = self.chunks.front_mut() else {
                break;
            };
            let oldest = Arc::make_mut(front).remove(0);
            if front.is_empty() {
                self.chunks.pop_front();
            }
            self.total_ids = self.total_ids.saturating_sub(oldest.ids.len());
            self.unlogged_max = self.unlogged_max.max(oldest.version);
        }
    }

    /// The most recent `CHANGE_LOG_VIEW_CHUNKS` chunks, for the read view.
    fn tail(&self) -> ChangeLogTail {
        let skip = self.chunks.len().saturating_sub(CHANGE_LOG_VIEW_CHUNKS);
        // Everything before the tail counts as unlogged for its reader.
        let before = skip
            .checked_sub(1)
            .and_then(|last| self.chunks[last].last())
            .map_or(0, |entry| entry.version);
        ChangeLogTail {
            chunks: self.chunks.iter().skip(skip).cloned().collect(),
            unlogged_max: self.unlogged_max.max(before),
        }
    }

    /// Record that `version` changed rows without logging their ids.
    fn note_unlogged(&mut self, version: u64) {
        self.unlogged_max = self.unlogged_max.max(version);
    }

    /// Ids of `table` changed by commits newer than `version`, or `None` when
    /// some such commit is no longer (or was never) recorded.
    fn changed_after(&self, table: &str, version: u64) -> Option<Vec<&str>> {
        changed_after_in(self.chunks.iter(), self.unlogged_max, table, version)
    }
}

/// Read handle for one immutable canonical segment. Payload reads go through
/// a lazily created read-only mapping, so point reads and scans avoid one
/// `pread` system call plus a heap copy per record. The file handle stays
/// available for metadata and as a fallback when the segment cannot be mapped
/// (for example an empty file). Segments are write-once after publication, so
/// a mapping never observes a change in length or content.
struct SegmentReader {
    file: File,
    map: OnceLock<Option<Mmap>>,
}

impl SegmentReader {
    fn new(file: File) -> Self {
        Self {
            file,
            map: OnceLock::new(),
        }
    }

    fn mapped(&self) -> Option<&Mmap> {
        self.map
            .get_or_init(|| {
                let len = self.file.metadata().ok()?.len();
                if len == 0 {
                    return None;
                }
                // SAFETY: canonical segment files are immutable after manifest
                // publication. Compaction writes a new inode and only removes
                // this one after snapshots/readers can no longer reference it.
                unsafe { MmapOptions::new().map(&self.file) }.ok()
            })
            .as_ref()
    }

    /// Runs `f` over one payload, borrowing it from the mapping when present.
    fn with_payload<R>(
        &self,
        offset: u64,
        len: u32,
        f: impl FnOnce(&[u8]) -> Result<R>,
    ) -> Result<R> {
        let len = len as usize;
        if let Some(map) = self.mapped() {
            let start = usize::try_from(offset)
                .map_err(|_| Error::Corrupt("segment payload offset overflow".into()))?;
            let bytes = start
                .checked_add(len)
                .and_then(|end| map.get(start..end))
                .ok_or_else(|| Error::Corrupt("segment payload out of range".into()))?;
            return f(bytes);
        }
        let mut buf = vec![0u8; len];
        self.file.read_exact_at(&mut buf, offset)?;
        f(&buf)
    }
}

/// Open immutable segment handles. Keeping them behind `Arc` lets read paths
/// retain exactly the readers they need after releasing the global state lock.
/// Compaction may unlink an old segment meanwhile, but the open descriptor and
/// its mapping remain valid until the last in-flight reader drops its clone.
/// Segment handles a statement has retained. The key is a segment id, and a
/// batched read looks one up per row, so the default SipHash showed up in a
/// scan profile at ~5 % of the statement. A multiply-shift over four bytes is
/// all a dense small-integer key needs.
type SegmentReaders = HashMap<u32, Arc<SegmentReader>, BuildSegmentHasher>;

#[derive(Default, Clone, Copy)]
pub(crate) struct BuildSegmentHasher;

impl std::hash::BuildHasher for BuildSegmentHasher {
    type Hasher = SegmentHasher;

    fn build_hasher(&self) -> SegmentHasher {
        SegmentHasher(0)
    }
}

pub(crate) struct SegmentHasher(u64);

impl std::hash::Hasher for SegmentHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = (self.0 ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn write_u32(&mut self, value: u32) {
        self.0 = u64::from(value).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

impl State {
    /// Whether every secondary, text and vector index declared by the catalog
    /// has an in-memory structure. Commit validation treats a declared but
    /// absent unique index as corruption, so writable handles must satisfy
    /// this before serving writes.
    fn derived_indexes_complete(&self) -> bool {
        self.catalog.tables.iter().all(|table| {
            table.indexes.iter().all(|def| {
                self.secondary
                    .contains_key(&secondary_index_key(&table.name, def))
            }) && table.text_indexes.iter().all(|def| {
                self.text
                    .contains_key(&(table.name.clone(), def.column.clone()))
            }) && table.vector_indexes.iter().all(|def| {
                self.vector
                    .contains_key(&(table.name.clone(), def.column.clone()))
            })
        })
    }

    fn id_is_above_high_watermark(&self, table: &str, id: &str) -> bool {
        self.table_high_ids
            .get(table)
            .is_none_or(|high| id > high.as_str())
    }

    fn record_high_id(&mut self, table: &str, id: &str) {
        match self.table_high_ids.entry(table.to_owned()) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if id > entry.get().as_str() {
                    *entry.get_mut() = id.to_owned();
                }
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(id.to_owned());
            }
        }
    }

    fn latest_owned(&self, table: &str, id: &str) -> Result<Option<VersionEntry>> {
        let mut key = Vec::new();
        self.latest_owned_with(table, id, &mut key)
    }

    /// `latest_owned` reusing the caller's key buffer.
    /// A view of one table's directory that a batch of ids can reuse, with
    /// the schema epoch the caller must apply.
    fn table_view<'a>(
        &'a self,
        table: &str,
        key: &'a mut Vec<u8>,
    ) -> Option<(PrimaryTableView<'a>, u64)> {
        let epoch = self.catalog.table(table)?.epoch;
        Some((self.index.table_view(table, key), epoch))
    }

    fn latest_owned_with(
        &self,
        table: &str,
        id: &str,
        key: &mut Vec<u8>,
    ) -> Result<Option<VersionEntry>> {
        let Some(schema) = self.catalog.table(table) else {
            return Ok(None);
        };
        Ok(self
            .index
            .newest_at_or_before_with(table, id, u64::MAX, key)?
            .filter(|entry| entry.version > schema.epoch))
    }

    fn visible_owned(
        &self,
        table: &str,
        id: &str,
        max_version: u64,
    ) -> Result<Option<VersionEntry>> {
        let Some(schema) = self.catalog.table(table) else {
            return Ok(None);
        };
        Ok(self
            .index
            .visible(table, id, max_version)?
            .filter(|entry| entry.version > schema.epoch))
    }

    /// Replace the catalog and the shared entries derived from it, and
    /// republish those entries for lookups that skip the state lock. Every
    /// assignment to `catalog` must go through here, under the state write
    /// guard.
    fn set_catalog(&mut self, catalog: Catalog, published: &RwLock<Arc<SchemaMap>>) {
        self.schemas = Arc::new(
            catalog
                .tables
                .iter()
                .map(|schema| (schema.name.clone(), Arc::new(schema.clone())))
                .collect(),
        );
        self.catalog = catalog;
        *published.write_unpoisoned() = self.schemas.clone();
    }

    fn index_delta_memory_bytes(&self) -> usize {
        self.index
            .delta_memory_bytes()
            .saturating_add(self.derived_delta_memory_bytes())
    }

    fn derived_delta_memory_bytes(&self) -> usize {
        self.secondary
            .values()
            .map(SecIdx::delta_memory_bytes)
            .sum::<usize>()
            .saturating_add(
                self.text
                    .values()
                    .map(|index| index.read().delta_memory_bytes())
                    .sum(),
            )
            .saturating_add(
                self.vector
                    .values()
                    .map(|index| index.read().delta_memory_bytes())
                    .sum(),
            )
    }

    fn derived_delta_memory_bytes_including_frozen(&self) -> usize {
        self.derived_delta_memory_bytes()
            .saturating_add(
                self.secondary
                    .values()
                    .map(SecIdx::frozen_delta_memory_bytes)
                    .sum(),
            )
            .saturating_add(
                self.text
                    .values()
                    .map(|index| index.read().frozen_delta_memory_bytes())
                    .sum(),
            )
            .saturating_add(
                self.vector
                    .values()
                    .map(|index| index.read().frozen_delta_memory_bytes())
                    .sum(),
            )
    }

    fn has_frozen_derived(&self) -> bool {
        self.secondary.values().any(|index| index.frozen.is_some())
            || self
                .text
                .values()
                .any(|index| index.read().frozen_delta().is_some())
            || self
                .vector
                .values()
                .any(|index| index.read().frozen_delta().is_some())
    }
}

fn identity_manifest(state: &State) -> BTreeMap<String, i64> {
    state
        .identity_high_water
        .iter()
        .map(|(table, value)| (table.clone(), value.load(AtomicOrdering::Relaxed)))
        .collect()
}

/// A vector waiting to be indexed in background (Async mode).
struct VecJob {
    version: u64,
    table: String,
    column: String,
    id: String,
    vector: Vec<f32>,
}

struct CommitState {
    /// None only in read-only mode, where every write path is guarded.
    wal: Option<WalWriter>,
    memtable_bytes: u64,
    /// The current group accepts commits during its short coalescing window.
    /// Its own condition variable lets waiters sleep without retaining the
    /// global commit mutex.
    wal_sync_group: Option<Arc<WalSyncGroup>>,
}

#[derive(Default)]
struct CommitCoordinatorState {
    active: bool,
    queue: VecDeque<Arc<CoordinatedCommit>>,
    /// When the last leader handed the baton on; the next leader measures
    /// the gap in which nobody drained the queue.
    promoted_at: Option<Instant>,
}

struct CoordinatedCommit {
    prepared: Mutex<Option<PreparedCommit>>,
    result: Mutex<Option<Result<u64>>>,
    changed: Condvar,
    lead: AtomicBool,
    /// Set once a result was stored, so an interrupted batch completes only
    /// the members it never reached.
    completed: AtomicBool,
    queued_at: Instant,
}

impl CoordinatedCommit {
    fn new(prepared: PreparedCommit) -> Self {
        Self {
            prepared: Mutex::new(Some(prepared)),
            result: Mutex::new(None),
            changed: Condvar::new(),
            lead: AtomicBool::new(false),
            completed: AtomicBool::new(false),
            queued_at: Instant::now(),
        }
    }

    fn complete(&self, result: Result<u64>) {
        let mut slot = self
            .result
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.completed.store(true, AtomicOrdering::Release);
        *slot = Some(result);
        self.changed.notify_one();
    }

    /// Completes a member the interrupted batch never reached. A member
    /// that already has its result keeps it.
    fn complete_if_pending(&self, error: impl FnOnce() -> Error) {
        let mut result = self
            .result
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !self.completed.swap(true, AtomicOrdering::AcqRel) {
            *result = Some(Err(error()));
            self.changed.notify_one();
        }
    }

    fn promote_to_leader(&self) {
        // Hold the same mutex used by the waiter while publishing the baton.
        // Otherwise a notify between the waiter's predicate check and its
        // actual sleep could be lost and leave the coordinator stalled.
        let _result = self.result.lock_unpoisoned();
        self.lead.store(true, AtomicOrdering::Release);
        self.changed.notify_one();
    }

    fn take_result(&self) -> Option<Result<u64>> {
        self.result.lock_unpoisoned().take()
    }

    fn wait_for_result_or_lead(&self) -> Option<Result<u64>> {
        let mut result = self.result.lock_unpoisoned();
        while result.is_none() && !self.lead.swap(false, AtomicOrdering::AcqRel) {
            result = self
                .changed
                .wait(result)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        result.take()
    }
}

struct ActiveStateWriter<'a>(&'a Shared);

impl<'a> ActiveStateWriter<'a> {
    fn enter(shared: &'a Shared) -> Self {
        shared
            .active_state_writers
            .fetch_add(1, AtomicOrdering::Relaxed);
        Self(shared)
    }
}

impl Drop for ActiveStateWriter<'_> {
    fn drop(&mut self) {
        self.0
            .active_state_writers
            .fetch_sub(1, AtomicOrdering::Relaxed);
    }
}

/// Bounded number of statements executing at once (see
/// `DbOptions::max_concurrent_statements`). Waiters park FIFO-ish on a
/// condition variable and hold no engine lock, so a thread-per-connection
/// server with a thousand clients keeps only a few statements inside the
/// state lock at any time and a committer waits for at most that many readers.
struct StatementSlots {
    limit: usize,
    free: ParkingMutex<usize>,
    available: parking_lot::Condvar,
}

impl StatementSlots {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            free: ParkingMutex::new(limit),
            available: parking_lot::Condvar::new(),
        }
    }

    /// Waits for a slot no longer than the statement's own deadline: slow
    /// statements holding every slot must not hang the ones behind them.
    fn acquire(&self) -> Result<Option<StatementSlot<'_>>> {
        if self.limit == 0 {
            return Ok(None);
        }
        let mut free = self.free.lock();
        if *free == 0 {
            let control = crate::QueryControl::current();
            while *free == 0 {
                let Some(control) = &control else {
                    self.available.wait(&mut free);
                    continue;
                };
                if let Err(error) = control.check() {
                    // The wakeup this waiter may have taken belongs to the next.
                    drop(free);
                    self.available.notify_one();
                    return Err(error);
                }
                // Cancellation does not signal this condition: poll for it.
                let poll = Duration::from_millis(50);
                let wait = control.remaining().unwrap_or(poll).min(poll);
                self.available.wait_for(&mut free, wait);
            }
        }
        *free -= 1;
        Ok(Some(StatementSlot { slots: self }))
    }
}

/// One execution slot; released on drop.
pub(crate) struct StatementSlot<'a> {
    slots: &'a StatementSlots,
}

impl Drop for StatementSlot<'_> {
    fn drop(&mut self) {
        let mut free = self.slots.free.lock();
        *free += 1;
        drop(free);
        self.slots.available.notify_one();
    }
}

struct PointReadAdmission<'a> {
    shared: &'a Shared,
    counted: bool,
}

impl<'a> PointReadAdmission<'a> {
    fn enter(shared: &'a Shared) -> Self {
        let mut throttled = false;
        loop {
            let writers = shared.state_write_waiting.load(AtomicOrdering::Relaxed);
            if writers == 0 {
                return Self {
                    shared,
                    counted: false,
                };
            }
            let parallelism = shared.point_read_parallelism.max(1);
            let writer_slots = usize::try_from(writers)
                .unwrap_or(usize::MAX)
                .min(parallelism.saturating_sub(1));
            let reader_limit = parallelism.saturating_sub(writer_slots).max(1);
            let previous = shared
                .admitted_point_reads
                .fetch_add(1, AtomicOrdering::Relaxed);
            if shared.state_write_waiting.load(AtomicOrdering::Relaxed) == 0
                || previous < reader_limit as u64
            {
                return Self {
                    shared,
                    counted: true,
                };
            }
            shared
                .admitted_point_reads
                .fetch_sub(1, AtomicOrdering::Relaxed);
            if !throttled {
                shared
                    .point_read_throttle_count
                    .fetch_add(1, AtomicOrdering::Relaxed);
                throttled = true;
            }
            std::thread::yield_now();
        }
    }
}

impl Drop for PointReadAdmission<'_> {
    fn drop(&mut self) {
        if self.counted {
            self.shared
                .admitted_point_reads
                .fetch_sub(1, AtomicOrdering::Relaxed);
        }
    }
}

/// Engine mutexes never turn poisoning into a panic. A panic while one was
/// held may have left what it guards half changed, so it fences writes
/// instead (`Shared::poisoned_lock`, checked by `ensure_canonical_writable`);
/// every later caller gets a clean error or, for reads, the last state,
/// rather than a cascade of panics through `.unwrap()`.
trait LockUnpoisoned<T> {
    fn lock_unpoisoned(&self) -> MutexGuard<'_, T>;
}

impl<T> LockUnpoisoned<T> for Mutex<T> {
    fn lock_unpoisoned(&self) -> MutexGuard<'_, T> {
        self.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// [`LockUnpoisoned`] for the engine's standard `RwLock`s.
trait RwLockUnpoisoned<T> {
    fn read_unpoisoned(&self) -> std::sync::RwLockReadGuard<'_, T>;
    fn write_unpoisoned(&self) -> std::sync::RwLockWriteGuard<'_, T>;
}

impl<T> RwLockUnpoisoned<T> for RwLock<T> {
    fn read_unpoisoned(&self) -> std::sync::RwLockReadGuard<'_, T> {
        self.read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_unpoisoned(&self) -> std::sync::RwLockWriteGuard<'_, T> {
        self.write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

struct CommitMutex {
    kind: CommitMutexKind,
    /// Set when a guard was dropped by a panic: whatever it was changing
    /// (the WAL writer, the memtable accounting) may be half done. The
    /// parking_lot mutex never poisons, so this is the one record of it for
    /// both kinds; `ensure_canonical_writable` fences writes on it.
    panicked: AtomicBool,
}

enum CommitMutexKind {
    /// Preserve the standard mutex's scheduling behavior for Safe group
    /// commit, where short bursts should append before one elected fsync.
    Safe(Mutex<CommitState>),
    /// Adaptive spinning plus explicit fair handoff bounds the queue for
    /// Fast/Balanced commits that do not require an fsync every time.
    Concurrent(ParkingMutex<CommitState>),
}

// `CommitHeld` comes first so it drops first: a panic is recorded while the
// mutex is still held, before another thread can take it.
enum CommitGuard<'a> {
    Safe(CommitHeld<'a>, MutexGuard<'a, CommitState>),
    Concurrent(CommitHeld<'a>, ParkingMutexGuard<'a, CommitState>),
}

thread_local! {
    /// How many commit-mutex guards this thread holds (debug builds check
    /// the lock order with it; see [`assert_commit_not_held`]).
    static COMMIT_HELD: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Marks the current thread as holding the commit mutex for as long as the
/// guard that owns it lives, and records a panic that drops it. Like std's
/// poison flag, only a panic that started while the mutex was held counts,
/// not a lock taken and released during an unrelated unwind.
struct CommitHeld<'a> {
    panicked: &'a AtomicBool,
    panicking_at_lock: bool,
}

impl<'a> CommitHeld<'a> {
    fn mark(panicked: &'a AtomicBool) -> Self {
        COMMIT_HELD.with(|held| held.set(held.get() + 1));
        CommitHeld {
            panicked,
            panicking_at_lock: std::thread::panicking(),
        }
    }
}

impl Drop for CommitHeld<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() && !self.panicking_at_lock {
            self.panicked.store(true, AtomicOrdering::Release);
        }
        COMMIT_HELD.with(|held| held.set(held.get().saturating_sub(1)));
    }
}

/// Lock order: the maintenance exclusion (and the maintenance pool) before
/// the commit mutex, never the reverse. A background checkpoint holds the
/// exclusion and then needs the commit mutex to swap the WAL, so waiting for
/// the exclusion with the commit mutex held can deadlock every writer.
/// Non-blocking `try_acquire` is always allowed.
fn assert_commit_not_held(what: &str) {
    debug_assert!(
        COMMIT_HELD.with(|held| held.get()) == 0,
        "lock order violation: {what} waited with the commit mutex held"
    );
}

impl CommitMutex {
    fn new(state: CommitState, durability: Durability) -> Self {
        let kind = if durability == Durability::Safe {
            CommitMutexKind::Safe(Mutex::new(state))
        } else {
            CommitMutexKind::Concurrent(ParkingMutex::new(state))
        };
        Self {
            kind,
            panicked: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> CommitGuard<'_> {
        match &self.kind {
            // A panic under this mutex fences writes (see `panicked`); the
            // lock itself stays usable so reads, close and recovery do not
            // panic in turn.
            CommitMutexKind::Safe(mutex) => {
                let guard = mutex.lock().unwrap_or_else(|poison| poison.into_inner());
                CommitGuard::Safe(CommitHeld::mark(&self.panicked), guard)
            }
            CommitMutexKind::Concurrent(mutex) => {
                let guard = mutex.lock();
                CommitGuard::Concurrent(CommitHeld::mark(&self.panicked), guard)
            }
        }
    }

    /// Whether a panic dropped a guard of this mutex.
    fn panicked(&self) -> bool {
        self.panicked.load(AtomicOrdering::Acquire)
    }
}

impl Deref for CommitGuard<'_> {
    type Target = CommitState;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Safe(_, guard) => guard,
            Self::Concurrent(_, guard) => guard,
        }
    }
}

impl DerefMut for CommitGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Safe(_, guard) => guard,
            Self::Concurrent(_, guard) => guard,
        }
    }
}

impl CommitGuard<'_> {
    fn unlock_fair(self) {
        match self {
            Self::Safe(held, guard) => {
                drop(held);
                drop(guard);
            }
            Self::Concurrent(held, guard) => {
                drop(held);
                ParkingMutexGuard::unlock_fair(guard);
            }
        }
    }
}

type WalGroupResult = std::result::Result<(), String>;

struct WalSyncGroup {
    result: Mutex<Option<WalGroupResult>>,
    done: Condvar,
    commits: AtomicU64,
    bytes: AtomicU64,
}

struct TimedCommitGuard<'a> {
    guard: Option<CommitGuard<'a>>,
    started: Instant,
    total_nanos: &'a AtomicU64,
    waiters: &'a AtomicU64,
    fair_handoff: bool,
}

impl Deref for TimedCommitGuard<'_> {
    type Target = CommitState;

    fn deref(&self) -> &Self::Target {
        self.guard.as_deref().expect("commit guard is held")
    }
}

impl DerefMut for TimedCommitGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.guard.as_deref_mut().expect("commit guard is held")
    }
}

impl Drop for TimedCommitGuard<'_> {
    fn drop(&mut self) {
        self.total_nanos.fetch_add(
            self.started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
            AtomicOrdering::Relaxed,
        );
        let guard = self.guard.take().expect("commit guard is held");
        if self.fair_handoff && self.waiters.load(AtomicOrdering::Acquire) > 0 {
            guard.unlock_fair();
        }
    }
}

impl WalSyncGroup {
    fn new(bytes: u64) -> Self {
        Self {
            result: Mutex::new(None),
            done: Condvar::new(),
            commits: AtomicU64::new(1),
            bytes: AtomicU64::new(bytes),
        }
    }

    fn join(&self, bytes: u64) {
        self.commits.fetch_add(1, AtomicOrdering::Relaxed);
        self.bytes.fetch_add(bytes, AtomicOrdering::Relaxed);
    }

    fn complete(&self, result: WalGroupResult) {
        *self.result.lock_unpoisoned() = Some(result);
        self.done.notify_all();
    }

    fn wait(&self) -> WalGroupResult {
        let mut result = self.result.lock_unpoisoned();
        while result.is_none() {
            result = self
                .done
                .wait(result)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        result.as_ref().expect("group completion stored").clone()
    }
}

struct FrozenCheckpointJob {
    frozen: Arc<PrimaryDelta>,
    version: u64,
    segments: Vec<SegmentMeta>,
    next_segment_id: u32,
    catalog: Catalog,
    identity_high_water: BTreeMap<String, i64>,
    first_primary_run: bool,
    wal_id: u32,
    wal_cutoff: u64,
    memory: Option<MaintenanceLease>,
}

/// Mutual exclusion between checkpoints, derived publications and explicit
/// maintenance (compaction, index builds, DDL rewrites). Reserving the whole
/// maintenance pool used to provide it implicitly; frozen heaps are now
/// accounted without blocking, so the exclusion is explicit here instead.
/// Background run merges only share the memory pool and never take this.
struct MaintenanceSerial {
    busy: Mutex<bool>,
    idle: Condvar,
}

impl MaintenanceSerial {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            busy: Mutex::new(false),
            idle: Condvar::new(),
        })
    }

    fn acquire(self: &Arc<Self>) -> SerialLease {
        assert_commit_not_held("the maintenance exclusion");
        let mut busy = self
            .busy
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        while *busy {
            busy = self
                .idle
                .wait(busy)
                .unwrap_or_else(|poison| poison.into_inner());
        }
        *busy = true;
        SerialLease(self.clone())
    }

    /// Waits until no maintenance task holds the exclusion, without taking
    /// it. Callers that found it busy release the commit mutex first, wait
    /// here, and retry.
    fn wait_idle(&self) {
        assert_commit_not_held("the maintenance exclusion");
        let mut busy = self
            .busy
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        while *busy {
            busy = self
                .idle
                .wait(busy)
                .unwrap_or_else(|poison| poison.into_inner());
        }
    }

    fn try_acquire(self: &Arc<Self>) -> Option<SerialLease> {
        let mut busy = self
            .busy
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if *busy {
            return None;
        }
        *busy = true;
        Some(SerialLease(self.clone()))
    }
}

struct SerialLease(Arc<MaintenanceSerial>);

impl Drop for SerialLease {
    fn drop(&mut self) {
        let mut busy = self
            .0
            .busy
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *busy = false;
        self.0.idle.notify_all();
    }
}

/// One maintenance task's right to run: the serial exclusion plus its memory
/// accounting. Explicit maintenance reserves the whole pool and waits for it;
/// a frozen heap scheduled from the commit path is accounted at its own size
/// without waiting, because that memory already exists and only the
/// consolidation it is waiting for can free it.
pub(crate) struct MaintenanceLease {
    _serial: SerialLease,
    _memory: MemoryPermit,
}

struct FrozenSecondaryJob {
    key: (String, String),
    frozen: Arc<FrozenSecDelta>,
}

struct FrozenTextJob {
    key: (String, String),
    frozen: Arc<FrozenTextDelta>,
}

struct FrozenVectorJob {
    table: String,
    def: VectorIndexDef,
    frozen: Arc<VecIdx>,
    generation: u64,
}

struct DerivedCheckpointJob {
    secondary: Vec<FrozenSecondaryJob>,
    text: Vec<FrozenTextJob>,
    vector: Vec<FrozenVectorJob>,
    memory: Option<MaintenanceLease>,
}

#[derive(Debug, Default)]
struct BackgroundCheckpointState {
    running: bool,
    last_error: Option<String>,
    commit_unknown: bool,
}

#[derive(Debug, Default)]
struct BackgroundDerivedState {
    running: bool,
    last_error: Option<String>,
}

#[derive(Debug, Default)]
struct AutoCompactionState {
    debt_operations: u64,
    estimated_reclaimable_bytes: u64,
    scheduled: bool,
    last_attempt: Option<Instant>,
}

enum MaintenanceJob {
    Compact,
    CompactPrimaryRuns,
    CompactSecondaryRuns,
    CompactTextRuns,
    MergeVectorRuns,
}

impl CommitState {
    fn wal(&mut self) -> &mut WalWriter {
        self.wal
            .as_mut()
            .expect("write paths are guarded by read_only")
    }
}

/// Counters for failures that degrade maintenance without stopping the
/// database. Exposed through [`MaintenanceStats`].
#[derive(Default)]
struct StabilityCounters {
    /// Blob GC passes abandoned because a reference lookup failed.
    blob_gc_aborted: AtomicU64,
    /// Background primary checkpoints that failed or panicked.
    checkpoint_failures: AtomicU64,
    /// Maintenance jobs (compaction, run merges) that panicked.
    maintenance_panics: AtomicU64,
    /// Set when the handle starts closing: queued automatic compactions are
    /// skipped and a running one stops early, so closing does not wait for a
    /// full rewrite of the database.
    closing: AtomicBool,
}

struct Shared {
    dir: PathBuf,
    /// `dir/blobs`, resolved once so read paths that release the state lock
    /// before decoding do not rebuild the path per record.
    blobs: PathBuf,
    opts: DbOptions,
    memory_governor: Arc<MemoryGovernor>,
    /// Armed fault points (tests and the `fault-injection` feature only;
    /// a zero-sized no-op otherwise).
    faults: crate::fault::Faults,
    /// Failure and degradation counters added by the 2026-12 stability plan.
    stability: StabilityCounters,
    /// Held for the lifetime of the Db: process-level exclusion.
    _lock_file: File,
    /// std's queue-based lock: measured against `parking_lot::RwLock` on the
    /// mini-SaaS workload, the adaptive spinning of the latter burned the
    /// CPU of 1 000 oversubscribed client threads (2 900 vs 4 500 ops/s).
    state: crate::lock_probe::ProbedRwLock<State, ReadView>,
    /// Serializes commits, checkpoints and compaction. Writers stage in
    /// parallel without this lock and only meet here, at commit.
    commit: CommitMutex,
    /// Prepared transactions queue here before one elected caller drains a
    /// bounded batch. Complex transactions retain the general serialized
    /// path; disjoint inserts share WAL and publication overhead.
    commit_coordinator: Mutex<CommitCoordinatorState>,
    /// A canonical rename completed but its directory sync did not. Reads may
    /// continue over the adopted generation, but no later write may extend an
    /// outcome whose crash durability is unknown.
    canonical_error: Mutex<Option<String>>,
    /// What a tolerant (read-only) open had to skip or truncate: a missing or
    /// damaged segment, an unreadable WAL. Empty for a healthy database.
    recovery_warnings: Mutex<Vec<String>>,
    /// Stops the `Balanced` sync timer on close.
    sync_timer_stop: AtomicBool,
    /// Blob filenames made durable before their WAL record is appended.
    /// Compaction GC preserves these while commit validation runs without the
    /// global commit mutex.
    pending_blob_publications: Mutex<HashSet<String>>,
    /// Serializes catalog changes from validation through durable intent,
    /// application and intent cleanup. The commit mutex alone is insufficient
    /// for multi-phase DDL because backfills deliberately release it.
    ddl: Mutex<()>,
    commit_count: AtomicU64,
    commit_nanos: AtomicU64,
    commit_lock_wait_nanos: AtomicU64,
    commit_lock_hold_nanos: AtomicU64,
    commit_prepare_nanos: AtomicU64,
    commit_locked_prepare_nanos: AtomicU64,
    commit_phase_prepare_nanos: AtomicU64,
    commit_phase_record_encode_nanos: AtomicU64,
    commit_phase_wal_encode_nanos: AtomicU64,
    commit_phase_validation_nanos: AtomicU64,
    commit_wal_nanos: AtomicU64,
    commit_wal_append_nanos: AtomicU64,
    wal_appended_bytes: AtomicU64,
    commit_phase_sync_wait_nanos: AtomicU64,
    commit_apply_nanos: AtomicU64,
    /// Time the commit path spent waiting for the state write lock (readers draining).
    commit_state_write_wait_nanos: AtomicU64,
    commit_phase_maintenance_wait_nanos: AtomicU64,
    /// Committers currently queued for the serialization mutex. A group
    /// leader only opens a coalescing window when contention already exists,
    /// preserving single-writer latency.
    pub(super) commit_waiters: AtomicU64,
    wal_sync_count: AtomicU64,
    wal_sync_nanos: AtomicU64,
    wal_synced_bytes: AtomicU64,
    wal_sync_max_group_commits: AtomicU64,
    wal_sync_max_group_bytes: AtomicU64,
    wal_group_coalesce_nanos: AtomicU64,
    wal_group_leader_lock_wait_nanos: AtomicU64,
    grouped_commit_count: AtomicU64,
    coordinated_batch_count: AtomicU64,
    coordinated_commit_count: AtomicU64,
    delta_rebased_rows: AtomicU64,
    coordinator_handoffs: AtomicU64,
    coordinator_handoff_nanos: AtomicU64,
    /// CPU-aware admission used only while commits or identity reservations
    /// are active. Read-only workloads retain an unthrottled point-read path.
    point_read_parallelism: usize,
    statement_slots: StatementSlots,
    active_state_writers: AtomicU64,
    /// Short-lived memory that a concurrent Safe burst was observed. Leaders
    /// consume it only after direct concurrency is no longer visible.
    safe_coalesce_budget: AtomicU64,
    admitted_point_reads: AtomicU64,
    point_read_throttle_count: AtomicU64,
    /// version -> live snapshot refcount; compaction preserves these.
    ///
    /// A leaf lock: nothing waits for another lock while holding it. Taking
    /// it inside a state guard is allowed (state -> snapshots); holding it
    /// while waiting for the state lock is not, since a reader parked behind
    /// a queued writer would stall every other snapshot and drop behind it.
    snapshots: SnapshotRegistry,
    /// The schema entries of the current catalog, republished by
    /// `State::set_catalog`. Schema lookups read them here so they do not
    /// queue for the state lock behind a waiting committer.
    published_schemas: RwLock<Arc<SchemaMap>>,
    /// Committers currently waiting for the state write guard.
    state_write_waiting: AtomicU64,
    /// Mirror of `State::committed_version`, stored under the state write
    /// guard whenever that field changes. `Db::snapshot` registers from it
    /// without taking the state lock.
    published_version: AtomicU64,
    /// Last generated or observed ULID, used to keep implicit ids increasing.
    /// It is initialized from the largest persisted ULID when the database opens.
    last_generated_id: Mutex<Ulid>,
    /// Queue into the background vector-indexing thread (Async mode).
    vector_tx: Mutex<Option<mpsc::Sender<VecJob>>>,
    /// Vectors enqueued but not yet searchable.
    vector_backlog: AtomicU64,
    vector_worker_alive: AtomicBool,
    vector_worker_error: Mutex<Option<String>>,
    /// Queue into the single background compaction worker.
    maintenance_tx: Mutex<Option<mpsc::Sender<MaintenanceJob>>>,
    maintenance_worker_alive: AtomicBool,
    maintenance_worker_error: Mutex<Option<String>>,
    /// Failed primary/derived run promotions. Waiters permit bounded retries:
    /// publication races may be transient, persistent I/O errors must not spin.
    index_maintenance_failures: AtomicU64,
    /// Dedicated writer for one frozen primary memtable. It is separate from
    /// the compaction queue because the queued job owns the maintenance pool
    /// while its resident generation remains visible to readers.
    checkpoint_tx: Mutex<Option<mpsc::Sender<FrozenCheckpointJob>>>,
    derived_tx: Mutex<Option<mpsc::Sender<DerivedCheckpointJob>>>,
    background_checkpoint: Mutex<BackgroundCheckpointState>,
    background_checkpoint_done: Condvar,
    background_derived: Mutex<BackgroundDerivedState>,
    background_derived_done: Condvar,
    /// Orders equality/BM25 run-set replacements without making ordinary
    /// commits wait for manifest writes or directory syncs.
    derived_manifest_publication: Mutex<()>,
    /// See [`MaintenanceSerial`].
    maintenance_serial: Arc<MaintenanceSerial>,
    /// Run files whose merge exceeded its memory estimate in this process;
    /// they are not selected again, so a mis-estimate costs one rebuild.
    vector_merge_rejected: Mutex<HashSet<String>>,
    derived_publication_count: AtomicU64,
    /// Last sampled size of the derived overlays, and the commit version it
    /// was taken at. See `sampled_derived_delta_bytes`.
    derived_delta_bytes_sample: std::sync::atomic::AtomicUsize,
    derived_delta_bytes_sampled_at: AtomicU64,
    derived_delta_size_walks: AtomicU64,
    derived_publication_nanos: AtomicU64,
    #[cfg(test)]
    derived_test_pause_before_publish: AtomicBool,
    #[cfg(test)]
    derived_test_reached_publish: AtomicBool,
    #[cfg(test)]
    derived_test_fail_before_manifest_rename: AtomicBool,
    #[cfg(test)]
    derived_test_fail_after_manifest_rename: AtomicBool,
    #[cfg(test)]
    blob_test_pause_after_publish: AtomicBool,
    #[cfg(test)]
    blob_test_reached_publish: AtomicBool,
    #[cfg(test)]
    primary_test_pause_before_manifest: AtomicBool,
    #[cfg(test)]
    primary_test_reached_manifest: AtomicBool,
    #[cfg(test)]
    primary_test_fail_before_manifest_rename: AtomicBool,
    #[cfg(test)]
    primary_test_fail_after_manifest_rename: AtomicBool,
    primary_compaction_scheduled: AtomicBool,
    /// Orders primary run-set replacements while their manifests are written
    /// without holding the commit mutex.
    primary_manifest_publication: Mutex<()>,
    primary_run_compaction_count: AtomicU64,
    primary_run_compaction_nanos: AtomicU64,
    primary_run_compaction_bytes_read: AtomicU64,
    primary_run_compaction_bytes_written: AtomicU64,
    primary_checkpoint_bytes_written: AtomicU64,
    secondary_compaction_scheduled: AtomicBool,
    secondary_run_compaction_count: AtomicU64,
    secondary_run_compaction_nanos: AtomicU64,
    secondary_run_compaction_bytes_read: AtomicU64,
    secondary_run_compaction_bytes_written: AtomicU64,
    secondary_checkpoint_bytes_written: AtomicU64,
    text_compaction_scheduled: AtomicBool,
    text_run_compaction_count: AtomicU64,
    text_run_compaction_nanos: AtomicU64,
    text_run_compaction_bytes_read: AtomicU64,
    text_run_compaction_bytes_written: AtomicU64,
    text_checkpoint_bytes_written: AtomicU64,
    vector_merge_scheduled: AtomicBool,
    vector_run_merge_count: AtomicU64,
    vector_run_merge_nanos: AtomicU64,
    vector_run_merge_bytes_read: AtomicU64,
    vector_run_merge_bytes_written: AtomicU64,
    auto_compaction_state: Mutex<AutoCompactionState>,
    checkpoint_count: AtomicU64,
    checkpoint_nanos: AtomicU64,
    automatic_compaction_count: AtomicU64,
    automatic_compaction_nanos: AtomicU64,
    automatic_compaction_failures: AtomicU64,
    automatic_compaction_bytes_reclaimed: AtomicU64,
    /// Snapshot versions that forced the most recently compacted segment set
    /// to retain an otherwise obsolete record version.
    compaction_retained_snapshots: Mutex<HashSet<u64>>,
    /// Whether `compaction_retained_snapshots` may be non-empty.
    compaction_retained_any: AtomicBool,
    /// A released snapshot can make a previously retained version obsolete.
    /// Recompute that debt once at the next maintenance boundary, rather than
    /// rescanning the full primary index after every checkpoint.
    compaction_refresh_needed: AtomicBool,
    query_spill_files: AtomicU64,
    /// Bytes of query temporary files on disk now.
    query_spill_live_bytes: AtomicU64,
    /// Last free-space sample for `min_free_bytes`: when, and how much.
    free_space_sample: DiskSample,
    /// The same for the directory of query temporary files.
    spill_space_sample: DiskSample,
    query_spilled_bytes: AtomicU64,
    query_peak_buffer_bytes: AtomicU64,
}

impl Shared {
    /// The first engine lock a panic dropped while it was held, if any: what
    /// it guards may be half changed, so writes stay fenced until reopen.
    /// Locks taken only by readers and the error records themselves are not
    /// listed: a reader cannot leave shared state half written.
    fn poisoned_lock(&self) -> Option<&'static str> {
        let locks: [(&'static str, bool); 18] = [
            ("commit", self.commit.panicked()),
            ("state", self.state.is_poisoned()),
            ("ddl", self.ddl.is_poisoned()),
            ("commit coordinator", self.commit_coordinator.is_poisoned()),
            (
                "pending blob publications",
                self.pending_blob_publications.is_poisoned(),
            ),
            ("published schemas", self.published_schemas.is_poisoned()),
            ("last generated id", self.last_generated_id.is_poisoned()),
            ("vector queue", self.vector_tx.is_poisoned()),
            ("maintenance queue", self.maintenance_tx.is_poisoned()),
            ("checkpoint queue", self.checkpoint_tx.is_poisoned()),
            ("derived queue", self.derived_tx.is_poisoned()),
            (
                "background checkpoint",
                self.background_checkpoint.is_poisoned(),
            ),
            ("background derived", self.background_derived.is_poisoned()),
            (
                "derived manifest publication",
                self.derived_manifest_publication.is_poisoned(),
            ),
            (
                "primary manifest publication",
                self.primary_manifest_publication.is_poisoned(),
            ),
            (
                "rejected vector merges",
                self.vector_merge_rejected.is_poisoned(),
            ),
            ("auto compaction", self.auto_compaction_state.is_poisoned()),
            (
                "compaction snapshots",
                self.compaction_retained_snapshots.is_poisoned(),
            ),
        ];
        locks
            .into_iter()
            .find_map(|(name, poisoned)| poisoned.then_some(name))
    }
}

/// A stable read position. Reads through a snapshot see the database exactly
/// as it was at this commit version. While the snapshot is alive, compaction
/// keeps the versions it needs.
pub struct Snapshot {
    version: u64,
    /// The registry shard this snapshot is counted in.
    shard: u8,
    shared: Arc<Shared>,
}

/// One bounded page requested from a current secondary-index ordered walk.
/// The request keeps the continuation as a complete physical pair, never an
/// id alone, so equal tuple values paginate without gaps or duplicates.
pub(crate) struct OrderedSecondaryRead<'a> {
    pub(crate) table: &'a str,
    pub(crate) columns: &'a [String],
    pub(crate) tuple_prefix: &'a [u8],
    pub(crate) after: Option<&'a [u8]>,
    pub(crate) limit: usize,
    /// Live index members to count without retrieving their canonical rows.
    /// The caller must prove the tuple prefix enforces every SQL predicate.
    pub(crate) skip: usize,
    pub(crate) max_bytes: usize,
    pub(crate) keep: Option<&'a [&'a str]>,
}

pub(crate) struct OrderedSecondaryBatch {
    pub(crate) rows: Vec<Record>,
    pub(crate) next: Option<Vec<u8>>,
    pub(crate) skipped: usize,
}

impl Snapshot {
    pub fn version(&self) -> u64 {
        self.version
    }
}

impl Snapshot {
    /// Register a read position at `version` and hold it until dropped.
    fn register(shared: &Arc<Shared>, version: u64) -> Self {
        let shard = shared.snapshots.register(version);
        Snapshot {
            version,
            shard,
            shared: shared.clone(),
        }
    }
}

impl Clone for Snapshot {
    fn clone(&self) -> Self {
        Snapshot::register(&self.shared, self.version)
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        release_snapshot(&self.shared, self.shard, self.version);
    }
}

impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapshot")
            .field("version", &self.version)
            .finish()
    }
}

/// Shards of the snapshot registry. Every statement registers a snapshot
/// and releases it, and one mutex for all of them was a fifth of an indexed
/// point read and the busiest lock left on the read path. Each thread counts
/// its snapshots in its own shard; the rare readers of the registry
/// (compaction and its debt estimate) take the union.
const SNAPSHOT_SHARDS: usize = 16;

/// Live read positions: how many snapshots hold each version.
pub(crate) struct SnapshotRegistry {
    shards: [Mutex<BTreeMap<u64, usize>>; SNAPSHOT_SHARDS],
}

impl SnapshotRegistry {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| Mutex::new(BTreeMap::new())),
        }
    }

    fn shard_of_this_thread() -> u8 {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        thread_local! {
            static SHARD: u8 = (NEXT.fetch_add(1, AtomicOrdering::Relaxed) % SNAPSHOT_SHARDS) as u8;
        }
        SHARD.with(|shard| *shard)
    }

    /// Count one snapshot at `version`; returns the shard to release it in.
    fn register(&self, version: u64) -> u8 {
        let shard = Self::shard_of_this_thread();
        *self.shards[shard as usize]
            .lock_unpoisoned()
            .entry(version)
            .or_insert(0) += 1;
        shard
    }

    /// Release one snapshot; true when its shard holds `version` no more.
    fn release(&self, shard: u8, version: u64) -> bool {
        let mut snaps = self.shards[shard as usize].lock_unpoisoned();
        match snaps.get_mut(&version) {
            Some(count) => {
                *count -= 1;
                if *count == 0 {
                    snaps.remove(&version);
                    true
                } else {
                    false
                }
            }
            None => false,
        }
    }

    /// Whether any snapshot still holds `version`.
    fn holds(&self, version: u64) -> bool {
        self.shards
            .iter()
            .any(|shard| shard.lock_unpoisoned().contains_key(&version))
    }

    /// Every version some snapshot holds, ascending and without repeats.
    fn versions(&self) -> Vec<u64> {
        let mut versions: Vec<u64> = self
            .shards
            .iter()
            .flat_map(|shard| shard.lock_unpoisoned().keys().copied().collect::<Vec<_>>())
            .collect();
        versions.sort_unstable();
        versions.dedup();
        versions
    }
}

fn release_snapshot(shared: &Shared, shard: u8, version: u64) {
    if !shared.snapshots.release(shard, version) {
        return;
    }
    // The set is empty unless a compaction estimate is tracking retained
    // versions, so the common release does not take its lock.
    if !shared.compaction_retained_any.load(AtomicOrdering::Acquire)
        || shared.snapshots.holds(version)
    {
        return;
    }
    if shared
        .compaction_retained_snapshots
        .lock_unpoisoned()
        .remove(&version)
    {
        shared
            .compaction_refresh_needed
            .store(true, AtomicOrdering::Release);
    }
}

/// Parameters for [`Db::search_hybrid`]: one or both modalities.
#[derive(Debug, Clone, Default)]
pub struct HybridQuery<'a> {
    /// (text column, query string).
    pub text: Option<(&'a str, &'a str)>,
    /// (vector column, query embedding).
    pub vector: Option<(&'a str, &'a [f32])>,
    pub top_k: usize,
    pub ef_search: Option<usize>,
    /// Equality filters on other columns.
    pub filter: Option<Record>,
    /// Range conditions on other columns, applied to both modalities.
    pub ranges: Vec<RangeFilter>,
    /// Text side: every clause must match (see [`Db::search_text_with`]).
    pub match_all: bool,
}

/// A range condition on one column of a search filter: `column >= x`,
/// `column < y`, `column BETWEEN a AND b`. Values compare as in SQL `WHERE`
/// (numbers across int/float, timestamps, dates and times also against
/// their text form); a row whose value is NULL, missing or not comparable
/// fails the condition.
#[derive(Debug, Clone, PartialEq)]
pub struct RangeFilter {
    pub column: String,
    pub lower: std::ops::Bound<Value>,
    pub upper: std::ops::Bound<Value>,
}

impl RangeFilter {
    pub fn new(
        column: impl Into<String>,
        lower: std::ops::Bound<Value>,
        upper: std::ops::Bound<Value>,
    ) -> RangeFilter {
        RangeFilter {
            column: column.into(),
            lower,
            upper,
        }
    }

    /// `column BETWEEN low AND high` (both inclusive).
    pub fn between(column: impl Into<String>, low: Value, high: Value) -> RangeFilter {
        Self::new(
            column,
            std::ops::Bound::Included(low),
            std::ops::Bound::Included(high),
        )
    }

    /// `column >= value`.
    pub fn at_least(column: impl Into<String>, value: Value) -> RangeFilter {
        Self::new(
            column,
            std::ops::Bound::Included(value),
            std::ops::Bound::Unbounded,
        )
    }

    /// `column > value`.
    pub fn greater_than(column: impl Into<String>, value: Value) -> RangeFilter {
        Self::new(
            column,
            std::ops::Bound::Excluded(value),
            std::ops::Bound::Unbounded,
        )
    }

    /// `column <= value`.
    pub fn at_most(column: impl Into<String>, value: Value) -> RangeFilter {
        Self::new(
            column,
            std::ops::Bound::Unbounded,
            std::ops::Bound::Included(value),
        )
    }

    /// `column < value`.
    pub fn less_than(column: impl Into<String>, value: Value) -> RangeFilter {
        Self::new(
            column,
            std::ops::Bound::Unbounded,
            std::ops::Bound::Excluded(value),
        )
    }

    /// Whether `value` satisfies the condition.
    pub fn accepts(&self, value: &Value) -> bool {
        use std::cmp::Ordering::{Equal, Greater, Less};
        use std::ops::Bound::{Excluded, Included, Unbounded};
        if value.is_null() {
            return false;
        }
        let lower_ok = match &self.lower {
            Unbounded => true,
            Included(b) => matches!(crate::sql::cmp_vals(value, b), Some(Greater | Equal)),
            Excluded(b) => matches!(crate::sql::cmp_vals(value, b), Some(Greater)),
        };
        lower_ok
            && match &self.upper {
                Unbounded => true,
                Included(b) => matches!(crate::sql::cmp_vals(value, b), Some(Less | Equal)),
                Excluded(b) => matches!(crate::sql::cmp_vals(value, b), Some(Less)),
            }
    }
}

/// Every option of [`Db::search_text_with`].
#[derive(Debug, Clone, Default)]
pub struct TextSearchOptions {
    /// Equality constraints on other columns.
    pub filter: Option<Record>,
    /// Range constraints on other columns.
    pub ranges: Vec<RangeFilter>,
    /// Columns each hit carries; `None` is the whole row, `Some(vec![])`
    /// ids and scores alone.
    pub columns: Option<Vec<String>>,
    /// Every clause (or `OR` group) must match.
    pub match_all: bool,
    /// Return a highlighted fragment of the indexed column with each hit.
    pub highlight: Option<HighlightOptions>,
}

/// Borrowed form of [`TextSearchOptions`] used internally.
#[derive(Clone, Copy, Default)]
struct TextSearchArgs<'a> {
    filter: Option<&'a Record>,
    ranges: &'a [RangeFilter],
    columns: Option<&'a [String]>,
    match_all: bool,
    highlight: Option<&'a HighlightOptions>,
}

impl<'a> TextSearchArgs<'a> {
    fn from_options(options: &'a TextSearchOptions) -> Self {
        TextSearchArgs {
            filter: options.filter.as_ref(),
            ranges: &options.ranges,
            columns: options.columns.as_deref(),
            match_all: options.match_all,
            highlight: options.highlight.as_ref(),
        }
    }
}

/// Rejects filter and range columns the table does not have.
fn validate_search_filters(
    schema: &TableSchema,
    filter: Option<&Record>,
    ranges: &[RangeFilter],
) -> Result<()> {
    let keys = filter
        .into_iter()
        .flat_map(|f| f.keys())
        .chain(ranges.iter().map(|r| r.column.as_str()));
    for key in keys {
        if key != ID_COLUMN && schema.column(key).is_none() {
            return Err(Error::SchemaViolation(format!(
                "unknown filter column '{key}'"
            )));
        }
    }
    Ok(())
}

/// Equality and range conditions of a search against one row.
fn row_passes_filters(
    id: &str,
    rec: &Record,
    filter: Option<&Record>,
    ranges: &[RangeFilter],
) -> bool {
    let equal = filter.is_none_or(|f| {
        f.iter().all(|(k, want)| {
            if k == ID_COLUMN {
                matches!(want, Value::Text(t) if t == id)
            } else {
                rec.get(k).unwrap_or(&Value::Null) == want
            }
        })
    });
    equal
        && ranges.iter().all(|range| {
            if range.column == ID_COLUMN && rec.get(ID_COLUMN).is_none() {
                range.accepts(&Value::Text(id.to_owned()))
            } else {
                range.accepts(rec.get(&range.column).unwrap_or(&Value::Null))
            }
        })
}

/// One hybrid hit; higher `score` (RRF) is better.
#[derive(Debug, Clone)]
pub struct HybridHit {
    pub id: String,
    pub score: f32,
    pub record: Record,
}

/// A read-write transaction. Reads see a stable snapshot plus this
/// transaction's own staged writes. Writes are buffered locally and only
/// meet other writers at `commit`, where optimistic validation either
/// publishes them atomically or fails with `Error::Conflict`.
pub struct Txn {
    shared: Arc<Shared>,
    snapshot: Snapshot,
    started_at: Instant,
    /// One interned table name/schema plus its staged operations. Keeping IDs
    /// in a per-table map avoids allocating and hashing the table name once
    /// per row during large transactions.
    staged: Vec<(String, StagedTable)>,
    staged_bytes: usize,
    statement_savepoint: Option<StatementSavepoint>,
    /// Rows this transaction returned to its caller; see `ObservedRows`.
    observed: Mutex<ObservedRows>,
}

/// Past this many returned ids, a table counts as read in full.
const OBSERVED_ROWS_PER_TABLE: usize = 1024;

/// The rows a transaction handed back to its caller. A delta update of such
/// a row is never recomputed at commit: the caller may have acted on the
/// value it saw, so a newer committed version has to be a conflict, exactly
/// as without delta updates. Reads a statement makes for its own purposes
/// (the rows an UPDATE rewrites, the lookups of `update` and `delete`) are
/// not observations.
#[derive(Default)]
struct ObservedRows {
    tables: HashMap<String, ObservedTable>,
}

#[derive(Default)]
struct ObservedTable {
    all: bool,
    ids: HashSet<String>,
}

impl ObservedRows {
    fn mark<'a>(&mut self, table: &str, ids: impl ExactSizeIterator<Item = &'a str>) {
        if ids.len() == 0 {
            return;
        }
        if !self.tables.contains_key(table) {
            self.tables
                .insert(table.to_owned(), ObservedTable::default());
        }
        let observed = self.tables.get_mut(table).expect("inserted above");
        if observed.all {
            return;
        }
        if observed.ids.len().saturating_add(ids.len()) > OBSERVED_ROWS_PER_TABLE {
            observed.all = true;
            observed.ids = HashSet::new();
            return;
        }
        observed.ids.extend(ids.map(str::to_owned));
    }

    fn contains(&self, table: &str, id: &str) -> bool {
        self.tables
            .get(table)
            .is_some_and(|observed| observed.all || observed.ids.contains(id))
    }
}

struct StatementSavepoint {
    tables: Vec<StatementTableUndo>,
    staged_bytes: usize,
    undo_bytes: usize,
}

struct StatementTableUndo {
    next_position: usize,
    operations: HashMap<String, Option<StagedOperation>>,
}

struct StatementGuard<'a> {
    txn: &'a mut Txn,
    success: bool,
}

impl Drop for StatementGuard<'_> {
    fn drop(&mut self) {
        self.txn.finish_statement(self.success);
    }
}

struct StagedTable {
    schema: TableSchema,
    /// `schema` shared with the statements of this transaction, built on
    /// first use. Every statement used to copy the whole schema before it
    /// could resolve a column.
    shared_schema: Option<Arc<TableSchema>>,
    /// High watermark observed at the transaction's first insert into the
    /// table (`None` until then; the inner `None` for a table with no rows).
    /// It is no lower than the watermark at the snapshot, so IDs above it
    /// were absent from this transaction's snapshot and monotonic inserts do
    /// not need to reacquire the shared state lock per row. Commit validation
    /// still catches a concurrent writer that inserts the same ID. It is read
    /// lazily so statements that only read or update never take the state
    /// lock to stage a table.
    snapshot_high_id: Option<Option<String>>,
    operations: StagedOperations,
    next_position: usize,
}

/// A staged row as commit consumes it: id, final record (`None` deletes) and
/// the delta updates to replay if the row changed after the snapshot.
type OrderedOperation = (String, Option<Record>, Option<Vec<RebaseStep>>);

/// Keeps the common append-only transaction in a compact ordered vector.
/// The first out-of-order insertion converts once to the general hash-map
/// representation required by updates, deletes and statement rollback.
#[derive(Default)]
struct StagedOperations {
    monotonic: Vec<(String, StagedOperation)>,
    general: Option<HashMap<String, StagedOperation>>,
}

impl StagedOperations {
    fn new() -> Self {
        Self::default()
    }

    fn len(&self) -> usize {
        self.general
            .as_ref()
            .map_or(self.monotonic.len(), HashMap::len)
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn get(&self, id: &str) -> Option<&StagedOperation> {
        if let Some(general) = &self.general {
            return general.get(id);
        }
        if self
            .monotonic
            .last()
            .is_none_or(|(last, _)| last.as_str() < id)
        {
            return None;
        }
        self.monotonic
            .binary_search_by(|(candidate, _)| candidate.as_str().cmp(id))
            .ok()
            .map(|index| &self.monotonic[index].1)
    }

    fn get_mut(&mut self, id: &str) -> Option<&mut StagedOperation> {
        if let Some(general) = &mut self.general {
            return general.get_mut(id);
        }
        if self
            .monotonic
            .last()
            .is_none_or(|(last, _)| last.as_str() < id)
        {
            return None;
        }
        self.monotonic
            .binary_search_by(|(candidate, _)| candidate.as_str().cmp(id))
            .ok()
            .map(|index| &mut self.monotonic[index].1)
    }

    fn make_general(&mut self) -> &mut HashMap<String, StagedOperation> {
        if self.general.is_none() {
            self.general = Some(self.monotonic.drain(..).collect());
        }
        self.general.as_mut().expect("general staging initialized")
    }

    fn insert(&mut self, id: String, operation: StagedOperation) -> Option<StagedOperation> {
        if let Some(general) = &mut self.general {
            return general.insert(id, operation);
        }
        match self
            .monotonic
            .last()
            .map(|(last, _)| last.as_str().cmp(id.as_str()))
        {
            None | Some(std::cmp::Ordering::Less) => {
                self.monotonic.push((id, operation));
                None
            }
            Some(std::cmp::Ordering::Equal) => Some(std::mem::replace(
                &mut self.monotonic.last_mut().unwrap().1,
                operation,
            )),
            Some(std::cmp::Ordering::Greater) => self.make_general().insert(id, operation),
        }
    }

    fn remove(&mut self, id: &str) -> Option<StagedOperation> {
        if let Some(general) = &mut self.general {
            return general.remove(id);
        }
        let index = self
            .monotonic
            .binary_search_by(|(candidate, _)| candidate.as_str().cmp(id))
            .ok()?;
        Some(self.monotonic.remove(index).1)
    }

    fn iter(&self) -> Box<dyn Iterator<Item = (&String, &StagedOperation)> + '_> {
        match &self.general {
            Some(general) => Box::new(general.iter()),
            None => Box::new(self.monotonic.iter().map(|(id, operation)| (id, operation))),
        }
    }

    fn values(&self) -> Box<dyn Iterator<Item = &StagedOperation> + '_> {
        Box::new(self.iter().map(|(_, operation)| operation))
    }

    fn into_ordered(self) -> Vec<OrderedOperation> {
        if let Some(general) = self.general {
            let operation_count = general.len();
            let mut ordered: Vec<Option<OrderedOperation>> = std::iter::repeat_with(|| None)
                .take(operation_count)
                .collect();
            for (id, operation) in general {
                ordered[operation.position] = Some((id, operation.operation, operation.rebase));
            }
            let mut ordered = ordered
                .into_iter()
                .map(|entry| entry.expect("staged positions are contiguous"))
                .collect::<Vec<_>>();
            if !ordered.windows(2).all(|pair| pair[0].0 < pair[1].0) {
                ordered.sort_unstable_by(|left, right| left.0.cmp(&right.0));
            }
            ordered
        } else {
            self.monotonic
                .into_iter()
                .map(|(id, operation)| (id, operation.operation, operation.rebase))
                .collect()
        }
    }
}

#[derive(Clone)]
struct StagedOperation {
    /// Original insertion order. Monotonic batches can be reconstructed in
    /// linear time at commit instead of sorting every row by primary key.
    position: usize,
    operation: Option<Record>,
    /// Transaction-visible value that was removed. Cascades need this even
    /// when the row was inserted or updated earlier in the same transaction.
    deleted_record: Option<Record>,
    /// Set only while every write to this row in the transaction was a delta
    /// update (`Txn::update_with_rebase`), in statement order. Commit then
    /// replays them over a newer committed version of the row instead of
    /// failing with a write-write conflict. Any other write clears it.
    rebase: Option<Vec<RebaseStep>>,
}

/// One delta update, re-run at commit over the latest committed version of
/// its row. It receives the physical id and the committed record (without
/// the implicit id column) and returns the updated record, or `None` when the
/// statement's WHERE no longer holds for that version, which makes the
/// commit a conflict as before.
///
/// A step must be a commutative change of the row (adding to or subtracting
/// from numeric columns): the transaction's other reads stay at its snapshot,
/// and only an order-independent change keeps "this update ran at commit"
/// consistent with them.
pub(crate) type RebaseStep = Arc<dyn Fn(&str, &Record) -> Result<Option<Record>> + Send + Sync>;

struct PreparedTable {
    name: String,
    schema: TableSchema,
    changes: Vec<PreparedChange>,
}

struct PreparedChange {
    id: String,
    operation: Option<Record>,
    /// Delta updates to replay if the row changed after the snapshot.
    rebase: Option<Vec<RebaseStep>>,
    /// `(offset, length)` into `PreparedCommit::payload_arena`.
    payload: Option<(u32, u32)>,
}

struct PreparedCommit {
    snap_version: u64,
    staged: Vec<PreparedTable>,
    payload_arena: Arc<Vec<u8>>,
    preencoded_wal: Option<Vec<u8>>,
    optimistic_prior_records: Vec<Vec<Option<(u64, Record)>>>,
    incoming_index_bytes: usize,
    outside_prepare_time: Duration,
    phase_prepare_time: Duration,
    record_encode_time: Duration,
    wal_encode_time: Duration,
    commit_started: Instant,
    _pending_blobs: PendingBlobPublications,
}

struct ApplyRecordState<'a> {
    put: Option<(&'a MemPayload, &'a Record)>,
    prior: Option<Record>,
}

/// Owned `(table, column)` keys for one table's derived indexes, built once
/// per applied table. The per-record loop runs under the global state write
/// lock, so it must not allocate two strings per index per record just to
/// probe the index maps.
struct DerivedIndexKeys {
    secondary: Vec<(String, String)>,
    text: Vec<(String, String)>,
    vector: Vec<(String, String)>,
}

impl DerivedIndexKeys {
    fn new(table: &str, schema: &TableSchema) -> Self {
        let key = |column: &str| (table.to_owned(), column.to_owned());
        Self {
            secondary: schema
                .indexes
                .iter()
                .map(|def| secondary_index_key(table, def))
                .collect(),
            text: schema
                .text_indexes
                .iter()
                .map(|def| key(&def.column))
                .collect(),
            vector: schema
                .vector_indexes
                .iter()
                .map(|def| key(&def.column))
                .collect(),
        }
    }
}

/// An embedded EliteSQL database backed by a self-contained directory.
///
/// Storage: commits are appended to a durable WAL (fsync per the
/// durability mode) and applied to an in-memory MVCC index; checkpoints
/// drain committed data into immutable segments and publish an atomic
/// self-contained data/schema manifest (with a redundant `manifest.prev`
/// recovery copy). On open, the manifest chain is loaded, segments are scanned, and the WAL is replayed
/// idempotently; a torn WAL tail is truncated. Vector (ANN) indexes are
/// derived structures rebuilt from canonical data on open and compaction.
pub struct Db {
    shared: Arc<Shared>,
    vector_thread: Option<std::thread::JoinHandle<()>>,
    maintenance_thread: Option<std::thread::JoinHandle<()>>,
    checkpoint_thread: Option<std::thread::JoinHandle<()>>,
    derived_thread: Option<std::thread::JoinHandle<()>>,
    sync_timer_thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Db {
    fn drop(&mut self) {
        self.shared
            .stability
            .closing
            .store(true, AtomicOrdering::Release);
        // A frozen generation remains necessary for reads and WAL recovery
        // until its publication finishes, so drain it before other workers.
        *self.shared.checkpoint_tx.lock_unpoisoned() = None;
        if let Some(handle) = self.checkpoint_thread.take() {
            let _ = handle.join();
        }
        *self.shared.derived_tx.lock_unpoisoned() = None;
        if let Some(handle) = self.derived_thread.take() {
            let _ = handle.join();
        }
        // Finish an already queued/running compaction before releasing the
        // process lock. No new jobs can be queued once this sender is gone.
        *self.shared.maintenance_tx.lock_unpoisoned() = None;
        if let Some(handle) = self.maintenance_thread.take() {
            let _ = handle.join();
        }
        // Close the channel so the background indexer exits, then join it
        // so every pending async vector lands before the graph is dumped.
        *self.shared.vector_tx.lock_unpoisoned() = None;
        if let Some(handle) = self.vector_thread.take() {
            let _ = handle.join();
        }
        self.shared
            .sync_timer_stop
            .store(true, AtomicOrdering::Release);
        if let Some(handle) = self.sync_timer_thread.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
        // A transaction may outlive its originating handle, so preserve the
        // normal commit -> state lock order while publishing final deltas.
        let mut commit = self.shared.commit.lock();
        // A clean close makes every acknowledged commit durable in all
        // modes: `Fast`/`Balanced` defer the barrier, not the promise that
        // closing the handle leaves nothing in the page cache alone.
        if let Some(wal) = commit.wal.as_mut() {
            if wal.has_unsynced_appends() {
                if let WalAppendOutcome::SyncFailed(error) = wal.sync_data() {
                    fence_after_wal_sync_failure(&self.shared, &error);
                }
            }
        }
        let _ = consolidate_derived_indexes(&self.shared);
    }
}

fn record_maintenance_error(shared: &Shared, message: impl Into<String>) {
    *shared
        .maintenance_worker_error
        .lock()
        .unwrap_or_else(|poison| poison.into_inner()) = Some(message.into());
}

fn reset_after_maintenance_panic(shared: &Shared, message: &str) {
    record_maintenance_error(shared, format!("maintenance job panicked: {message}"));
    shared
        .index_maintenance_failures
        .fetch_add(1, AtomicOrdering::Relaxed);
    shared
        .stability
        .maintenance_panics
        .fetch_add(1, AtomicOrdering::Relaxed);
    shared
        .primary_compaction_scheduled
        .store(false, AtomicOrdering::Release);
    shared
        .secondary_compaction_scheduled
        .store(false, AtomicOrdering::Release);
    shared
        .text_compaction_scheduled
        .store(false, AtomicOrdering::Release);
    shared
        .vector_merge_scheduled
        .store(false, AtomicOrdering::Release);
    shared
        .auto_compaction_state
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .scheduled = false;
}

fn maintenance_wait_error(shared: &Shared, operation: &str) -> Error {
    let message = shared
        .maintenance_worker_error
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone()
        .unwrap_or_else(|| format!("{operation} did not complete after bounded retries"));
    Error::Io(std::io::Error::other(message))
}

/// Attach the background vector-indexing thread and produce the handle.
fn finish_db(shared: Arc<Shared>) -> Db {
    if !shared.opts.read_only {
        cleanup_derived_pending_files(&shared.dir);
    }
    let initial_delta_bytes = shared.state.read().unwrap().index_delta_memory_bytes();
    shared
        .memory_governor
        .set_index_delta_bytes(initial_delta_bytes);
    // Pending vector payloads are admitted through and charged to the bounded
    // index-delta pool before commit. An unbounded channel is therefore safe:
    // the memory governor supplies the bound, while `send` never parks the
    // global commit mutex behind a slower indexing worker.
    let (tx, rx) = mpsc::channel::<VecJob>();
    *shared.vector_tx.lock_unpoisoned() = Some(tx);
    let sh = shared.clone();
    let handle = std::thread::spawn(move || {
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            while let Ok(job) = rx.recv() {
                let mut inserting = false;
                let indexed = catch_unwind(AssertUnwindSafe(|| {
                    // Read is enough: commits take the state lock for
                    // writing, so none can change this row meanwhile, while
                    // readers no longer queue behind every graph insert. The
                    // graph has its own lock.
                    let st = sh.state.read().unwrap();
                    // A newer update/delete can commit before this background
                    // job runs. Never let an old queued vector resurrect or
                    // overwrite that newer canonical state.
                    let still_current = st
                        .latest_owned(&job.table, &job.id)
                        .ok()
                        .flatten()
                        .is_some_and(|entry| entry.version == job.version && !entry.is_tombstone());
                    if still_current {
                        sh.faults.panic_point("vector_job");
                        if let Some(vidx) = st.vector.get(&(job.table, job.column)) {
                            inserting = true;
                            vidx.write().insert(&job.id, &job.vector);
                        }
                    }
                }));
                if let Err(panic) = indexed {
                    if inserting {
                        // Mid-insert, the graph may hold half-linked nodes:
                        // stop the worker as before, so the backlog stays
                        // charged and checkpoints refuse to persist it.
                        std::panic::resume_unwind(panic);
                    }
                    // Before the insert, the graph only misses this vector
                    // until the index is rebuilt; the worker keeps going.
                    record_maintenance_error(
                        &sh,
                        format!(
                            "vector indexing panicked: {}",
                            panic_message(panic.as_ref())
                        ),
                    );
                }
                sh.vector_backlog.fetch_sub(1, AtomicOrdering::SeqCst);
            }
        }));
        if outcome.is_err() {
            *sh.vector_worker_error
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) =
                Some("vector indexing worker panicked".into());
        }
        sh.vector_worker_alive.store(false, AtomicOrdering::Release);
    });

    let (maintenance_tx, maintenance_rx) = mpsc::channel::<MaintenanceJob>();
    *shared.maintenance_tx.lock_unpoisoned() = Some(maintenance_tx);
    let maintenance_shared = shared.clone();
    let maintenance_handle = std::thread::spawn(move || {
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            while let Ok(job) = maintenance_rx.recv() {
                let job_outcome = catch_unwind(AssertUnwindSafe(|| {
                    maintenance_shared.faults.panic_point("maintenance_job");
                    match job {
                        MaintenanceJob::Compact => {
                            let should_run = auto_compaction_needed(&maintenance_shared);
                            if should_run {
                                let before = segment_bytes(&maintenance_shared);
                                let started = Instant::now();
                                let result = Db::rewrite_segments_shared(
                                    &maintenance_shared,
                                    &Rewrite::None,
                                );
                                let nanos =
                                    started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
                                if let Err(error) = &result {
                                    record_maintenance_error(
                                        &maintenance_shared,
                                        format!("automatic segment compaction failed: {error}"),
                                    );
                                }
                                if result.is_ok() {
                                    let after = segment_bytes(&maintenance_shared);
                                    maintenance_shared
                                        .automatic_compaction_count
                                        .fetch_add(1, AtomicOrdering::Relaxed);
                                    maintenance_shared
                                        .automatic_compaction_nanos
                                        .fetch_add(nanos, AtomicOrdering::Relaxed);
                                    maintenance_shared
                                        .automatic_compaction_bytes_reclaimed
                                        .fetch_add(
                                            before.saturating_sub(after),
                                            AtomicOrdering::Relaxed,
                                        );
                                } else {
                                    maintenance_shared
                                        .automatic_compaction_failures
                                        .fetch_add(1, AtomicOrdering::Relaxed);
                                }
                            }
                            let mut auto =
                                maintenance_shared.auto_compaction_state.lock_unpoisoned();
                            auto.scheduled = false;
                            if should_run {
                                auto.last_attempt = Some(Instant::now());
                            }
                        }
                        MaintenanceJob::CompactPrimaryRuns => {
                            let mut failed = false;
                            while primary_compaction_needed(&maintenance_shared) {
                                if let Err(error) = compact_one_primary_level(&maintenance_shared) {
                                    record_maintenance_error(
                                        &maintenance_shared,
                                        format!("primary run compaction failed: {error}"),
                                    );
                                    failed = true;
                                    maintenance_shared
                                        .index_maintenance_failures
                                        .fetch_add(1, AtomicOrdering::Relaxed);
                                    break;
                                }
                            }
                            maintenance_shared
                                .primary_compaction_scheduled
                                .store(false, AtomicOrdering::Release);
                            if !failed {
                                maybe_schedule_primary_compaction(&maintenance_shared);
                            }
                        }
                        MaintenanceJob::CompactSecondaryRuns => {
                            let mut failed = false;
                            while secondary_compaction_needed(&maintenance_shared) {
                                if let Err(error) = compact_one_secondary_level(&maintenance_shared)
                                {
                                    record_maintenance_error(
                                        &maintenance_shared,
                                        format!("secondary run compaction failed: {error}"),
                                    );
                                    failed = true;
                                    maintenance_shared
                                        .index_maintenance_failures
                                        .fetch_add(1, AtomicOrdering::Relaxed);
                                    break;
                                }
                            }
                            maintenance_shared
                                .secondary_compaction_scheduled
                                .store(false, AtomicOrdering::Release);
                            if !failed {
                                maybe_schedule_secondary_compaction(&maintenance_shared);
                            }
                        }
                        MaintenanceJob::CompactTextRuns => {
                            let mut failed = false;
                            while text_compaction_needed(&maintenance_shared) {
                                if let Err(error) = compact_one_text_level(&maintenance_shared) {
                                    record_maintenance_error(
                                        &maintenance_shared,
                                        format!("text run compaction failed: {error}"),
                                    );
                                    failed = true;
                                    maintenance_shared
                                        .index_maintenance_failures
                                        .fetch_add(1, AtomicOrdering::Relaxed);
                                    break;
                                }
                            }
                            maintenance_shared
                                .text_compaction_scheduled
                                .store(false, AtomicOrdering::Release);
                            if !failed {
                                maybe_schedule_text_compaction(&maintenance_shared);
                            }
                        }
                        MaintenanceJob::MergeVectorRuns => {
                            // A merge that made no progress (the run set changed
                            // under it) is not retried in a loop; the next
                            // publication schedules it again.
                            let mut reschedule = true;
                            while vector_merge_needed(&maintenance_shared) {
                                match merge_one_vector_run_group(&maintenance_shared) {
                                    Ok(true) => {}
                                    Ok(false) => {
                                        reschedule = false;
                                        break;
                                    }
                                    Err(error) => {
                                        record_maintenance_error(
                                            &maintenance_shared,
                                            format!("vector run merge failed: {error}"),
                                        );
                                        reschedule = false;
                                        maintenance_shared
                                            .index_maintenance_failures
                                            .fetch_add(1, AtomicOrdering::Relaxed);
                                        break;
                                    }
                                }
                            }
                            maintenance_shared
                                .vector_merge_scheduled
                                .store(false, AtomicOrdering::Release);
                            if reschedule {
                                maybe_schedule_vector_merge(&maintenance_shared);
                            }
                        }
                    }
                }));
                // A panic is contained to its job: the worker keeps serving
                // later ones instead of silently stopping all maintenance.
                if let Err(panic) = job_outcome {
                    reset_after_maintenance_panic(
                        &maintenance_shared,
                        &panic_message(panic.as_ref()),
                    );
                }
            }
        }));
        maintenance_shared
            .maintenance_worker_alive
            .store(false, AtomicOrdering::Release);
        if let Err(panic) = outcome {
            reset_after_maintenance_panic(&maintenance_shared, &panic_message(panic.as_ref()));
        }
    });

    let (checkpoint_tx, checkpoint_rx) = mpsc::channel::<FrozenCheckpointJob>();
    *shared.checkpoint_tx.lock_unpoisoned() = Some(checkpoint_tx);
    let checkpoint_shared = shared.clone();
    let checkpoint_handle = std::thread::spawn(move || {
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            while let Ok(job) = checkpoint_rx.recv() {
                // A panic is contained to its job so the worker keeps
                // serving: a dead worker would silently stop checkpoints.
                let result = catch_unwind(AssertUnwindSafe(|| {
                    checkpoint_shared.faults.panic_point("checkpoint_job");
                    flush_frozen_checkpoint(&checkpoint_shared, job)
                }))
                .unwrap_or_else(|panic| {
                    let message = format!(
                        "background checkpoint panicked: {}",
                        panic_message(panic.as_ref())
                    );
                    // Its publication may have stopped half way.
                    fence_writes(&checkpoint_shared, message.clone());
                    let _ = catch_unwind(AssertUnwindSafe(|| {
                        thaw_frozen_checkpoint(&checkpoint_shared)
                    }));
                    Err(Error::Io(std::io::Error::other(message)))
                });
                if let Err(error) = &result {
                    checkpoint_shared
                        .stability
                        .checkpoint_failures
                        .fetch_add(1, AtomicOrdering::Relaxed);
                    record_maintenance_error(
                        &checkpoint_shared,
                        format!("background checkpoint failed: {error}"),
                    );
                }
                let mut status = checkpoint_shared
                    .background_checkpoint
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                status.running = false;
                status.commit_unknown = matches!(&result, Err(Error::CommitUnknown(_)));
                status.last_error = result.err().map(|error| error.to_string());
                checkpoint_shared.background_checkpoint_done.notify_all();
            }
        }));
        if outcome.is_err() {
            let mut status = checkpoint_shared
                .background_checkpoint
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            status.running = false;
            status.commit_unknown = false;
            status.last_error = Some("background checkpoint worker panicked".into());
            checkpoint_shared.background_checkpoint_done.notify_all();
            drop(status);
            let _ = catch_unwind(AssertUnwindSafe(|| {
                thaw_frozen_checkpoint(&checkpoint_shared)
            }));
        }
    });

    let (derived_tx, derived_rx) = mpsc::channel::<DerivedCheckpointJob>();
    *shared.derived_tx.lock_unpoisoned() = Some(derived_tx);
    let derived_shared = shared.clone();
    let derived_handle = std::thread::spawn(move || {
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            while let Ok(job) = derived_rx.recv() {
                let started = Instant::now();
                let result = catch_unwind(AssertUnwindSafe(|| {
                    derived_shared.faults.panic_point("derived_job");
                    flush_frozen_derived(&derived_shared, job)
                }))
                .unwrap_or_else(|panic| {
                    Err(Error::Io(std::io::Error::other(format!(
                        "background derived-index publication panicked: {}",
                        panic_message(panic.as_ref())
                    ))))
                });
                if let Err(error) = &result {
                    record_maintenance_error(
                        &derived_shared,
                        format!("derived index publication failed: {error}"),
                    );
                }
                if result.is_err() {
                    // The failed job no longer owns its maintenance permit,
                    // but its frozen generation remains queryable for retry.
                    // Transfer that resident memory back to the delta pool.
                    let _commit = derived_shared.commit.lock();
                    let state = derived_shared.state.read().unwrap();
                    let retained = state
                        .index
                        .delta_memory_bytes()
                        .saturating_add(state.derived_delta_memory_bytes_including_frozen());
                    drop(state);
                    derived_shared
                        .memory_governor
                        .set_index_delta_bytes(retained);
                }
                if result.is_ok() {
                    derived_shared
                        .derived_publication_count
                        .fetch_add(1, AtomicOrdering::Relaxed);
                    derived_shared.derived_publication_nanos.fetch_add(
                        started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                        AtomicOrdering::Relaxed,
                    );
                }
                let mut status = derived_shared
                    .background_derived
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                status.running = false;
                status.last_error = result.err().map(|error| error.to_string());
                if status.last_error.is_some() {
                    derived_shared
                        .index_maintenance_failures
                        .fetch_add(1, AtomicOrdering::Relaxed);
                }
                derived_shared.background_derived_done.notify_all();
            }
        }));
        if outcome.is_err() {
            let mut status = derived_shared
                .background_derived
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            status.running = false;
            status.last_error = Some("background derived-index worker panicked".into());
            derived_shared.background_derived_done.notify_all();
        }
    });

    // `Balanced` promises a bounded window between an acknowledged commit and
    // its barrier. Commits themselves only sync when a *later* commit arrives
    // after the interval, so an idle writer needs this timer. It syncs only
    // when appends are pending and the interval has elapsed: under steady
    // load the commit path already keeps the writer synced and the timer
    // finds nothing to do.
    let sync_timer_handle =
        (shared.opts.durability == Durability::Balanced && !shared.opts.read_only).then(|| {
            let timer_shared = shared.clone();
            std::thread::spawn(move || {
                let interval =
                    Duration::from_millis(timer_shared.opts.balanced_sync_interval_ms.max(1));
                while !timer_shared.sync_timer_stop.load(AtomicOrdering::Acquire) {
                    std::thread::park_timeout(interval);
                    if timer_shared.sync_timer_stop.load(AtomicOrdering::Acquire) {
                        break;
                    }
                    // The barrier runs on a duplicated handle with the commit
                    // mutex released, so committers keep appending meanwhile;
                    // the writer is reconciled afterwards.
                    let cs = lock_commit_after_group_sync(&timer_shared);
                    let pending = cs.wal.as_ref().and_then(|wal| {
                        (wal.has_unsynced_appends()
                            && wal.sync_due(
                                Durability::Balanced,
                                timer_shared.opts.balanced_sync_interval_ms,
                            ))
                        .then(|| wal.begin_unlocked_sync())
                    });
                    drop(cs);
                    let Some(pending) = pending else {
                        continue;
                    };
                    let pending = match pending {
                        Ok(pending) => pending,
                        Err(error) => {
                            fence_after_wal_sync_failure(&timer_shared, &error);
                            continue;
                        }
                    };
                    let synced = if timer_shared.faults.fail("timer_wal_sync") {
                        Err(std::io::Error::other("injected WAL sync failure"))
                    } else {
                        pending.sync()
                    };
                    match synced {
                        Ok(()) => {
                            let mut cs = timer_shared.commit.lock();
                            if let Some(wal) = cs.wal.as_mut() {
                                wal.finish_unlocked_sync(&pending);
                            }
                        }
                        Err(error) => {
                            fence_after_wal_sync_failure(&timer_shared, &error);
                            // Commits that passed the fence check before it
                            // was raised must not append behind the failure.
                            let mut cs = timer_shared.commit.lock();
                            if let Some(wal) = cs.wal.as_mut() {
                                wal.poison_after_sync_failure(&error);
                            }
                        }
                    }
                }
            })
        });

    Db {
        shared,
        vector_thread: Some(handle),
        maintenance_thread: Some(maintenance_handle),
        checkpoint_thread: Some(checkpoint_handle),
        derived_thread: Some(derived_handle),
        sync_timer_thread: sync_timer_handle,
    }
}

fn cleanup_derived_pending_files(dir: &Path) {
    for child in [INDEXES_DIR, VECTORS_DIR] {
        let Ok(entries) = fs::read_dir(dir.join(child)) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let pending = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.ends_with(".derived-pending")
                        || name.ends_with(".derived-pending.tmp")
                        || name.ends_with(".primary-pending")
                        || name.ends_with(".primary-pending.tmp")
                });
            if pending {
                let _ = fs::remove_file(path);
            }
        }
    }
}

impl Db {
    pub(crate) fn acquire_ddl_guard(&self) -> MutexGuard<'_, ()> {
        self.shared.ddl.lock_unpoisoned()
    }

    pub fn create(path: impl AsRef<Path>) -> Result<Db> {
        Db::create_with(path, DbOptions::default())
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Db> {
        Db::open_with(path, DbOptions::default())
    }

    pub fn open_or_create(path: impl AsRef<Path>) -> Result<Db> {
        Db::open_or_create_with(path, DbOptions::default())
    }

    pub fn open_or_create_with(path: impl AsRef<Path>, opts: DbOptions) -> Result<Db> {
        let path = path.as_ref();
        if path.join(MARKER_FILE).exists() {
            Db::open_with(path, opts)
        } else {
            match Db::create_with(path, opts.clone()) {
                Ok(db) => Ok(db),
                // Another creator may have won between the initial probe and
                // our exclusive lock. `create_with` rechecks under that lock
                // and refuses to overwrite; reopen through the normal path.
                Err(_) if path.join(MARKER_FILE).exists() => Db::open_with(path, opts),
                Err(error) => Err(error),
            }
        }
    }

    /// Open read-only: reads work (over the valid prefix of any damaged
    /// file), nothing on disk is touched, every write returns
    /// [`Error::ReadOnly`]. Several read-only handles may coexist.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Db> {
        Db::open_with(
            path,
            DbOptions {
                read_only: true,
                ..DbOptions::default()
            },
        )
    }

    pub fn create_with(path: impl AsRef<Path>, opts: DbOptions) -> Result<Db> {
        opts.auto_compaction.validate()?;
        opts.memory.validate()?;
        let memory_governor = MemoryGovernor::new(opts.memory.limits());
        if opts.read_only {
            return Err(Error::InvalidArgument(
                "cannot create a database in read-only mode".into(),
            ));
        }
        let dir = path.as_ref().to_path_buf();
        let _creation_lock = lock_creation_destination(&dir)?;
        prepare_creation_directory(&dir)?;
        fs::create_dir_all(dir.join(SEGMENTS_DIR))?;
        fs::create_dir_all(dir.join(WAL_DIR))?;
        fs::create_dir_all(dir.join(VECTORS_DIR))?;
        fs::create_dir_all(dir.join(INDEXES_DIR))?;
        fs::create_dir_all(dir.join(BLOBS_DIR))?;
        let lock_file = acquire_lock(&dir, false)?;
        // The pre-lock check is only an early error. A concurrent creator can
        // publish the marker before this process acquires LOCK, so the
        // authoritative existence check must happen while exclusion is held.
        if dir.join(MARKER_FILE).exists() {
            return Err(Error::InvalidArgument(format!(
                "database already exists at {}",
                dir.display()
            )));
        }

        Catalog::new().save(&dir.join(CATALOG_FILE))?;
        let manifest = Manifest::initial();
        if let PublishOutcome::SyncFailed(error) = manifest.publish(&dir)? {
            return Err(Error::CommitUnknown(format!(
                "database manifest was created, but syncing its directory failed: {error}"
            )));
        }
        File::create(wal_path(&dir, manifest.wal_id))?.sync_all()?;
        fsync_dir(&dir.join(WAL_DIR))?;
        // The marker is the creation commit record: publish it only after all
        // mandatory files are durable. A crash before this point leaves an
        // unmarked directory that a later creator may safely initialize; a
        // visible marker always names a complete database.
        let marker_path = dir.join(MARKER_FILE);
        let marker_tmp = dir.join(format!(".{MARKER_FILE}.tmp"));
        let mut marker = File::create(&marker_tmp)?;
        marker.write_all(format!("elitesql format_version={FORMAT_VERSION}\n").as_bytes())?;
        marker.sync_all()?;
        fs::rename(&marker_tmp, &marker_path)?;
        if let Err(error) = fsync_dir(&dir) {
            return Err(Error::CommitUnknown(format!(
                "database marker was renamed into place, but syncing its directory failed: {error}"
            )));
        }
        match fs::remove_file(dir.join(CREATION_FILE)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        fsync_dir(&dir)?;

        let wal = Some(WalWriter::open(&dir, manifest.wal_id)?);
        let blobs_dir = dir.join(BLOBS_DIR);
        let db = finish_db(Arc::new(Shared {
            blobs: dir.join(BLOBS_DIR),
            dir,
            opts: opts.clone(),
            memory_governor,
            faults: crate::fault::Faults::from_env(),
            stability: StabilityCounters::default(),
            _lock_file: lock_file,
            state: crate::lock_probe::ProbedRwLock::new(
                State {
                    catalog: Catalog::new(),
                    schemas: Arc::default(),
                    committed_version: 0,
                    last_compaction_version: Some(0),
                    identity_high_water: Arc::default(),
                    index: PrimaryIdx::empty(),
                    table_high_ids: HashMap::new(),
                    superseded_segments: HashSet::new(),
                    secondary: HashMap::new(),
                    vector: HashMap::new(),
                    text: HashMap::new(),
                    blobs: blobs_dir,
                    readers: Arc::default(),
                    segments: Vec::new(),
                    next_segment_id: 1,
                    change_log: ChangeLog::default(),
                },
                ReadView::of,
            ),
            commit: CommitMutex::new(
                CommitState {
                    wal,
                    memtable_bytes: 0,
                    wal_sync_group: None,
                },
                opts.durability,
            ),
            commit_coordinator: Mutex::new(CommitCoordinatorState::default()),
            canonical_error: Mutex::new(None),
            recovery_warnings: Mutex::new(Vec::new()),
            sync_timer_stop: AtomicBool::new(false),
            pending_blob_publications: Mutex::new(HashSet::new()),
            ddl: Mutex::new(()),
            commit_count: AtomicU64::new(0),
            commit_nanos: AtomicU64::new(0),
            commit_lock_wait_nanos: AtomicU64::new(0),
            commit_lock_hold_nanos: AtomicU64::new(0),
            commit_prepare_nanos: AtomicU64::new(0),
            commit_locked_prepare_nanos: AtomicU64::new(0),
            commit_phase_prepare_nanos: AtomicU64::new(0),
            commit_phase_record_encode_nanos: AtomicU64::new(0),
            commit_phase_wal_encode_nanos: AtomicU64::new(0),
            commit_phase_validation_nanos: AtomicU64::new(0),
            commit_wal_nanos: AtomicU64::new(0),
            commit_wal_append_nanos: AtomicU64::new(0),
            wal_appended_bytes: AtomicU64::new(0),
            commit_phase_sync_wait_nanos: AtomicU64::new(0),
            commit_apply_nanos: AtomicU64::new(0),
            commit_state_write_wait_nanos: AtomicU64::new(0),
            commit_phase_maintenance_wait_nanos: AtomicU64::new(0),
            commit_waiters: AtomicU64::new(0),
            wal_sync_count: AtomicU64::new(0),
            wal_sync_nanos: AtomicU64::new(0),
            wal_synced_bytes: AtomicU64::new(0),
            wal_sync_max_group_commits: AtomicU64::new(0),
            wal_sync_max_group_bytes: AtomicU64::new(0),
            wal_group_coalesce_nanos: AtomicU64::new(0),
            wal_group_leader_lock_wait_nanos: AtomicU64::new(0),
            grouped_commit_count: AtomicU64::new(0),
            coordinated_batch_count: AtomicU64::new(0),
            coordinated_commit_count: AtomicU64::new(0),
            delta_rebased_rows: AtomicU64::new(0),
            coordinator_handoffs: AtomicU64::new(0),
            coordinator_handoff_nanos: AtomicU64::new(0),
            point_read_parallelism: std::thread::available_parallelism()
                .map_or(1, std::num::NonZeroUsize::get),
            statement_slots: StatementSlots::new(opts.max_concurrent_statements),
            active_state_writers: AtomicU64::new(0),
            safe_coalesce_budget: AtomicU64::new(0),
            admitted_point_reads: AtomicU64::new(0),
            point_read_throttle_count: AtomicU64::new(0),
            snapshots: SnapshotRegistry::new(),
            published_schemas: RwLock::new(Arc::default()),
            state_write_waiting: AtomicU64::new(0),
            published_version: AtomicU64::new(0),
            last_generated_id: Mutex::new(Ulid::nil()),
            vector_tx: Mutex::new(None),
            vector_backlog: AtomicU64::new(0),
            vector_worker_alive: AtomicBool::new(true),
            vector_worker_error: Mutex::new(None),
            maintenance_tx: Mutex::new(None),
            maintenance_worker_alive: AtomicBool::new(true),
            maintenance_worker_error: Mutex::new(None),
            index_maintenance_failures: AtomicU64::new(0),
            checkpoint_tx: Mutex::new(None),
            derived_tx: Mutex::new(None),
            background_checkpoint: Mutex::new(BackgroundCheckpointState::default()),
            background_checkpoint_done: Condvar::new(),
            background_derived: Mutex::new(BackgroundDerivedState::default()),
            background_derived_done: Condvar::new(),
            derived_manifest_publication: Mutex::new(()),
            maintenance_serial: MaintenanceSerial::new(),
            vector_merge_rejected: Mutex::new(HashSet::new()),
            derived_publication_count: AtomicU64::new(0),
            derived_delta_bytes_sample: std::sync::atomic::AtomicUsize::new(0),
            derived_delta_bytes_sampled_at: AtomicU64::new(0),
            derived_delta_size_walks: AtomicU64::new(0),
            derived_publication_nanos: AtomicU64::new(0),
            #[cfg(test)]
            derived_test_pause_before_publish: AtomicBool::new(false),
            #[cfg(test)]
            derived_test_reached_publish: AtomicBool::new(false),
            #[cfg(test)]
            derived_test_fail_before_manifest_rename: AtomicBool::new(false),
            #[cfg(test)]
            derived_test_fail_after_manifest_rename: AtomicBool::new(false),
            #[cfg(test)]
            blob_test_pause_after_publish: AtomicBool::new(false),
            #[cfg(test)]
            blob_test_reached_publish: AtomicBool::new(false),
            #[cfg(test)]
            primary_test_pause_before_manifest: AtomicBool::new(false),
            #[cfg(test)]
            primary_test_reached_manifest: AtomicBool::new(false),
            #[cfg(test)]
            primary_test_fail_before_manifest_rename: AtomicBool::new(false),
            #[cfg(test)]
            primary_test_fail_after_manifest_rename: AtomicBool::new(false),
            primary_compaction_scheduled: AtomicBool::new(false),
            primary_manifest_publication: Mutex::new(()),
            primary_run_compaction_count: AtomicU64::new(0),
            primary_run_compaction_nanos: AtomicU64::new(0),
            primary_run_compaction_bytes_read: AtomicU64::new(0),
            primary_run_compaction_bytes_written: AtomicU64::new(0),
            primary_checkpoint_bytes_written: AtomicU64::new(0),
            secondary_compaction_scheduled: AtomicBool::new(false),
            secondary_run_compaction_count: AtomicU64::new(0),
            secondary_run_compaction_nanos: AtomicU64::new(0),
            secondary_run_compaction_bytes_read: AtomicU64::new(0),
            secondary_run_compaction_bytes_written: AtomicU64::new(0),
            secondary_checkpoint_bytes_written: AtomicU64::new(0),
            text_compaction_scheduled: AtomicBool::new(false),
            text_run_compaction_count: AtomicU64::new(0),
            text_run_compaction_nanos: AtomicU64::new(0),
            text_run_compaction_bytes_read: AtomicU64::new(0),
            text_run_compaction_bytes_written: AtomicU64::new(0),
            text_checkpoint_bytes_written: AtomicU64::new(0),
            vector_merge_scheduled: AtomicBool::new(false),
            vector_run_merge_count: AtomicU64::new(0),
            vector_run_merge_nanos: AtomicU64::new(0),
            vector_run_merge_bytes_read: AtomicU64::new(0),
            vector_run_merge_bytes_written: AtomicU64::new(0),
            auto_compaction_state: Mutex::new(AutoCompactionState::default()),
            checkpoint_count: AtomicU64::new(0),
            checkpoint_nanos: AtomicU64::new(0),
            automatic_compaction_count: AtomicU64::new(0),
            automatic_compaction_nanos: AtomicU64::new(0),
            automatic_compaction_failures: AtomicU64::new(0),
            automatic_compaction_bytes_reclaimed: AtomicU64::new(0),
            compaction_retained_snapshots: Mutex::new(HashSet::new()),
            compaction_retained_any: AtomicBool::new(false),
            compaction_refresh_needed: AtomicBool::new(false),
            query_spill_files: AtomicU64::new(0),
            query_spill_live_bytes: AtomicU64::new(0),
            free_space_sample: DiskSample::default(),
            spill_space_sample: DiskSample::default(),
            query_spilled_bytes: AtomicU64::new(0),
            query_peak_buffer_bytes: AtomicU64::new(0),
        }));
        refresh_compaction_debt(&db.shared);
        maybe_schedule_auto_compaction(&db.shared);
        maybe_schedule_primary_compaction(&db.shared);
        maybe_schedule_vector_merge(&db.shared);
        maybe_schedule_secondary_compaction(&db.shared);
        maybe_schedule_text_compaction(&db.shared);
        Ok(db)
    }

    pub fn open_with(path: impl AsRef<Path>, opts: DbOptions) -> Result<Db> {
        Self::open_inner(path.as_ref(), opts, true)
    }

    /// A read-only view for the offline check, which compares rows and the
    /// primary and secondary indexes but never searches: without the text and
    /// vector indexes, a copy that leaves them out needs no memory for them.
    pub(crate) fn open_for_check(path: &Path) -> Result<Db> {
        let opts = DbOptions {
            read_only: true,
            ..DbOptions::default()
        };
        Self::open_inner(path, opts, false)
    }

    fn open_inner(path: &Path, opts: DbOptions, search_indexes: bool) -> Result<Db> {
        opts.auto_compaction.validate()?;
        opts.memory.validate()?;
        if opts.full_fsync {
            crate::durable::enable_full_fsync();
        }
        let memory_governor = MemoryGovernor::new(opts.memory.limits());
        let dir = path.to_path_buf();
        let ro = opts.read_only;
        let mut recovery_warnings: Vec<String> = Vec::new();
        if !dir.join(MARKER_FILE).exists() {
            return Err(Error::InvalidArgument(format!(
                "not a elitesql database: {}",
                dir.display()
            )));
        }
        if !ro {
            let _ = fs::remove_file(dir.join(CREATION_FILE));
        }
        let lock_file = acquire_lock(&dir, ro)?;
        let (mut manifest, used_prev) = Manifest::load(&dir)?;
        crate::wal::validate_wal_chain(
            &dir,
            manifest.wal_id,
            manifest.required_wal_id,
            manifest.committed_version,
        )?;
        let mut catalog = match manifest.catalog.clone() {
            Some(catalog) => catalog,
            None => Catalog::load(&dir.join(CATALOG_FILE))?,
        };
        if !search_indexes {
            debug_assert!(ro, "a writable handle would publish a catalog without them");
            for table in &mut catalog.tables {
                table.vector_indexes.clear();
                table.text_indexes.clear();
            }
        }
        let catalog_has_legacy_secondary_indexes =
            catalog_mirror_has_legacy_secondary_indexes(&dir);
        if used_prev && !ro {
            // The primary manifest was unreadable; re-establish it from the
            // fallback without ever rotating the corrupt file over the good one.
            if let PublishOutcome::SyncFailed(error) = manifest.heal(&dir)? {
                return Err(Error::CommitUnknown(format!(
                    "fallback manifest was restored, but syncing its directory failed: {error}"
                )));
            }
        }
        if !ro && (manifest.catalog.is_none() || catalog_has_legacy_secondary_indexes) {
            // Upgrade legacy manifests and index definitions before serving
            // writes. From this point both primary and fallback generations
            // carry the ordered column list that describes every index.
            catalog.save(&dir.join(CATALOG_FILE))?;
            manifest.catalog = Some(catalog.clone());
            if let PublishOutcome::SyncFailed(error) = manifest.publish(&dir)? {
                return Err(Error::CommitUnknown(format!(
                    "catalog migration was published, but syncing its directory failed: {error}"
                )));
            }
        }
        if !ro
            && Manifest::previous(&dir)
                .is_none_or(|previous| previous.encode() != manifest.encode())
        {
            if let PublishOutcome::SyncFailed(error) = manifest.refresh_previous(&dir)? {
                return Err(Error::CommitUnknown(format!(
                    "manifest fallback refresh was incomplete: {error}"
                )));
            }
        }
        if !ro {
            fs::create_dir_all(dir.join(VECTORS_DIR))?;
            fs::create_dir_all(dir.join(INDEXES_DIR))?;
            fs::create_dir_all(dir.join(BLOBS_DIR))?;
            cleanup_blob_staging(&dir);
            cleanup_wal_bridge_staging(&dir);
            cleanup_stale_temporaries(&dir, opts.memory.spill_directory.as_deref());
            cleanup_orphans(&dir, &manifest)?;
            cleanup_orphan_vidx(&dir, &catalog);
            cleanup_orphan_sidx(&dir, &catalog);
            cleanup_orphan_tidx(&dir, &catalog);
        }
        let pending_ddl = if ro { None } else { DdlIntent::load(&dir)? };
        let expected_primary_generation =
            primary_generation(manifest.committed_version, &manifest.segments, &catalog);
        let preloaded_primary = load_primary_runs(&dir, expected_primary_generation)
            .ok()
            .or_else(|| {
                let path = primary_index_path(&dir);
                let bytes = fs::metadata(&path).ok()?.len();
                PagedIndex::open(&path)
                    .ok()
                    .filter(|index| index.dump_version() == expected_primary_generation)
                    .filter(|index| index.validate_pages().is_ok())
                    .map(|index| {
                        PrimaryIdx::paged_named(
                            index,
                            "primary.pidx".into(),
                            PRIMARY_BASE_LEVEL,
                            bytes,
                            expected_primary_generation,
                        )
                    })
            });
        let mut preloaded_primary_valid = preloaded_primary.is_some();

        // Load segments listed in the manifest. Read-only mode exposes the
        // valid prefix of a damaged segment instead of refusing to open.
        let mut index: PrimaryDelta = HashMap::new();
        let primary_path = primary_index_path(&dir);
        let primary_tmp = primary_path.with_extension("pidx.tmp");
        let temp_dir = opts
            .memory
            .spill_directory
            .clone()
            .unwrap_or_else(|| dir.join(INDEXES_DIR).join("tmp"));
        let mut primary_writer = if preloaded_primary.is_none() && !ro {
            Some(ExternalPagedWriter::new(
                &primary_tmp,
                &temp_dir,
                expected_primary_generation,
                opts.memory.maintenance_pool_bytes,
            )?)
        } else {
            None
        };
        let mut read_only_index_bytes = 0usize;
        let mut readers = SegmentReaders::default();
        for meta in &manifest.segments {
            let seg_path = dir.join(SEGMENTS_DIR).join(segment_file_name(meta.id));
            let file = match File::open(&seg_path) {
                Ok(file) => file,
                Err(e) if ro => {
                    recovery_warnings.push(format!(
                        "segment {} is unreadable ({e}); its records are not exposed",
                        segment_file_name(meta.id)
                    ));
                    preloaded_primary_valid = false;
                    continue; // missing segment: expose what the rest holds
                }
                Err(e) => return Err(e.into()),
            };
            let file_len = file.metadata()?.len();
            if file_len < meta.len && !ro {
                return Err(Error::Corrupt(format!(
                    "segment {} shorter than manifest ({} < {})",
                    segment_file_name(meta.id),
                    file_len,
                    meta.len
                )));
            }
            // SAFETY: segments are immutable while referenced by the manifest;
            // compaction publishes new inodes and drops these mappings first.
            let data = unsafe { MmapOptions::new().map(&file) }?;
            let _ = data.advise(Advice::Sequential);
            let valid = &data[..meta.len.min(file_len) as usize];
            let outcome = if preloaded_primary.is_some() {
                validate_segment(valid)
            } else {
                visit_segment(valid, |entry| {
                    if pending_ddl.is_none() {
                        let Some(schema) = catalog.table(&entry.table) else {
                            return Ok(());
                        };
                        if schema.epoch != 0 && entry.version <= schema.epoch {
                            return Ok(());
                        }
                    }
                    let version = VersionEntry {
                        version: entry.version,
                        kind: if entry.tombstone {
                            VKind::SegTombstone
                        } else {
                            VKind::SegPut {
                                segment: meta.id,
                                payload_offset: entry.payload_offset,
                                payload_len: entry.payload_len,
                            }
                        },
                    };
                    if let Some(writer) = primary_writer.as_mut() {
                        writer.add(
                            &primary_key(&entry.table, &entry.id),
                            &encode_primary_entry(&version)?,
                        )?;
                    } else {
                        read_only_index_bytes = read_only_index_bytes
                            .saturating_add(entry.table.len())
                            .saturating_add(entry.id.len())
                            .saturating_add(160);
                        if read_only_index_bytes > opts.memory.index_delta_pool_bytes {
                            return Err(Error::MemoryLimit(format!(
                                "read-only recovery needs more than {} bytes for a missing/stale primary index; open writable once to rebuild its mmap index or raise memory.index_delta_pool_bytes",
                                opts.memory.index_delta_pool_bytes
                            )));
                        }
                        Arc::make_mut(index.entry(entry.table).or_default())
                            .push(entry.id, version);
                    }
                    Ok(())
                })?
            };
            if (!outcome.clean || outcome.valid_len != meta.len) && !ro {
                return Err(Error::Corrupt(format!(
                    "segment {} failed validation",
                    segment_file_name(meta.id)
                )));
            }
            if !outcome.clean || outcome.valid_len != meta.len {
                preloaded_primary_valid = false;
                recovery_warnings.push(format!(
                    "segment {} is damaged past offset {}; only its valid prefix is exposed",
                    segment_file_name(meta.id),
                    outcome.valid_len
                ));
            }
            readers.insert(meta.id, Arc::new(SegmentReader::new(file)));
        }
        if ro && preloaded_primary.is_some() && !preloaded_primary_valid {
            // The persisted directory may reference bytes beyond a damaged
            // segment's valid prefix. Reconstruct only that validated prefix;
            // healthy read-only opens keep the zero-copy mmap fast path.
            index.clear();
            read_only_index_bytes = 0;
            for meta in &manifest.segments {
                let Some(reader) = readers.get(&meta.id) else {
                    continue;
                };
                let file_len = reader.file.metadata()?.len();
                let data = unsafe { MmapOptions::new().map(&reader.file) }?;
                let valid = &data[..meta.len.min(file_len) as usize];
                visit_segment(valid, |entry| {
                    let Some(schema) = catalog.table(&entry.table) else {
                        return Ok(());
                    };
                    if schema.epoch != 0 && entry.version <= schema.epoch {
                        return Ok(());
                    }
                    read_only_index_bytes = read_only_index_bytes
                        .saturating_add(entry.table.len())
                        .saturating_add(entry.id.len())
                        .saturating_add(160);
                    if read_only_index_bytes > opts.memory.index_delta_pool_bytes {
                        return Err(Error::MemoryLimit(format!(
                            "read-only recovery needs more than {} bytes for a damaged primary index; open writable from a repaired copy or raise memory.index_delta_pool_bytes",
                            opts.memory.index_delta_pool_bytes
                        )));
                    }
                    Arc::make_mut(index.entry(entry.table).or_default()).push(
                        entry.id,
                        VersionEntry {
                            version: entry.version,
                            kind: if entry.tombstone {
                                VKind::SegTombstone
                            } else {
                                VKind::SegPut {
                                    segment: meta.id,
                                    payload_offset: entry.payload_offset,
                                    payload_len: entry.payload_len,
                                }
                            },
                        },
                    );
                    Ok(())
                })?;
            }
        }
        let mut primary = if preloaded_primary_valid {
            preloaded_primary.expect("validated preloaded primary")
        } else if ro {
            PrimaryIdx::resident(index)
        } else {
            let writer = primary_writer
                .take()
                .expect("writable rebuild has a primary writer");
            if let Err(error) = writer.finish() {
                let _ = fs::remove_file(&primary_tmp);
                return Err(error);
            }
            fs::rename(&primary_tmp, &primary_path)?;
            fsync_dir(&dir.join(INDEXES_DIR))?;
            let rebuilt = PrimaryIdx::paged_named(
                PagedIndex::open(&primary_path)?,
                "primary.pidx".into(),
                PRIMARY_BASE_LEVEL,
                fs::metadata(&primary_path)?.len(),
                expected_primary_generation,
            );
            publish_primary_run_manifest(&dir, expected_primary_generation, &rebuilt)?;
            rebuilt
        };

        if !ro
            && PrimaryRunManifest::load(&dir.join(INDEXES_DIR), expected_primary_generation)
                .is_err()
        {
            publish_primary_run_manifest(&dir, expected_primary_generation, &primary)?;
        }
        if !ro {
            cleanup_primary_run_orphans(&dir);
        }

        // Replay the WAL chain idempotently. Checkpoint publication may rotate
        // writers before its manifest becomes visible, so consecutive WALs
        // after the manifest's anchor are part of the same recoverable log.
        // Bridge WALs may duplicate records already present in the anchor;
        // versions at/below the recovered watermark are skipped.
        let mut committed_version = manifest.committed_version;
        let mut identity_high_water: HashMap<String, i64> = manifest
            .identity_high_water
            .iter()
            .map(|(table, value)| (table.clone(), *value))
            .collect();
        let mut memtable_bytes = 0u64;
        let anchor_wal = wal_path(&dir, manifest.wal_id);
        if !anchor_wal.exists() {
            return Err(Error::Corrupt(format!(
                "active WAL {} is missing; it may have contained commits above manifest version {}",
                manifest.wal_id, manifest.committed_version
            )));
        }
        let mut active_wal_id = manifest.wal_id;
        let mut replay_wal_id = manifest.wal_id;
        let mut wal_touched: HashMap<String, HashSet<String>> = HashMap::new();
        loop {
            let wal_file = wal_path(&dir, replay_wal_id);
            if !wal_file.exists() {
                break;
            }
            let data = match fs::read(&wal_file) {
                Ok(data) => data,
                Err(error) if ro => {
                    recovery_warnings.push(format!(
                        "wal {replay_wal_id} is unreadable ({error}); its commits are not exposed"
                    ));
                    Vec::new()
                }
                Err(error) => return Err(error.into()),
            };
            let scan = scan_wal(&data);
            let clean = scan.clean;
            if !clean && ro {
                recovery_warnings.push(format!(
                    "wal {replay_wal_id} ends in an incomplete record at offset {}",
                    scan.valid_len
                ));
            }
            if !clean && !ro {
                let file = OpenOptions::new().write(true).open(&wal_file)?;
                file.set_len(scan.valid_len)?;
                file.sync_all()?;
            }
            for rec in scan.records {
                if rec.version <= committed_version {
                    continue;
                }
                let expected = committed_version.checked_add(1).ok_or_else(|| {
                    Error::Corrupt("commit version exhausted while replaying WAL".into())
                })?;
                if rec.version != expected {
                    return Err(Error::Corrupt(format!(
                        "WAL commit version gap: expected {expected}, found {}",
                        rec.version
                    )));
                }
                for (table, value) in rec.identity_high_water {
                    identity_high_water
                        .entry(table)
                        .and_modify(|high| *high = (*high).max(value))
                        .or_insert(value);
                }
                for ch in rec.changes {
                    let kind = match ch.payload {
                        Some(payload) => {
                            memtable_bytes += payload.len() as u64;
                            VKind::MemPut(MemPayload::whole(Arc::new(payload)))
                        }
                        None => VKind::MemTombstone,
                    };
                    wal_touched
                        .entry(ch.table.clone())
                        .or_default()
                        .insert(ch.id.clone());
                    primary.push(
                        &ch.table,
                        ch.id,
                        VersionEntry {
                            version: rec.version,
                            kind,
                        },
                    );
                }
                committed_version = rec.version;
            }
            active_wal_id = replay_wal_id;
            if !clean {
                // A torn tail with successors is accepted only while every
                // successor is empty: they were reserved by a checkpoint
                // that never synced this WAL. Resume in the last of them, as
                // a clean chain does. Staying here left them on disk and
                // every later checkpoint failed trying to create them again.
                if !ro {
                    while let Some(next) = active_wal_id.checked_add(1) {
                        let successor = wal_path(&dir, next);
                        match fs::metadata(&successor) {
                            Ok(meta) if meta.len() == 0 => active_wal_id = next,
                            Ok(_) => {
                                return Err(Error::Corrupt(format!(
                                    "WAL {replay_wal_id} ends in an incomplete record but its successor {next} holds commits"
                                )));
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                            Err(error) => return Err(error.into()),
                        }
                    }
                }
                break;
            }
            let Some(next) = replay_wal_id.checked_add(1) else {
                break;
            };
            replay_wal_id = next;
        }
        if !ro && active_wal_id > manifest.required_wal_id {
            // Successors reserved by an interrupted checkpoint become this
            // handle's active writer. Record that extent before the first
            // commit lands there, so a later loss of the file is detectable
            // instead of looking like an older, shorter chain.
            manifest.required_wal_id = active_wal_id;
            if let PublishOutcome::SyncFailed(error) = manifest.publish(&dir)? {
                return Err(Error::CommitUnknown(format!(
                    "WAL chain extent was recorded, but syncing its directory failed: {error}"
                )));
            }
        }

        // A DDL operation interrupted by a crash is finished below, once the
        // handle exists. Until then nothing may be pruned: the half that did
        // land may be data written under a name the catalog does not know yet.
        let blobs_dir_open = dir.join(BLOBS_DIR);
        // Only the intents that rewrite every segment rebuild the derived
        // indexes themselves. An interrupted ADD COLUMN completes through
        // ordinary commits, whose UNIQUE/FK validation must see every index
        // the catalog declares; loading them here is what makes that true.
        let ddl_rebuilds_indexes = matches!(
            pending_ddl,
            Some(
                DdlIntent::RenameTable { .. }
                    | DdlIntent::RenameColumn { .. }
                    | DdlIntent::DropColumn { .. }
            )
        );
        let derived_ctx = DerivedCatchUpContext {
            committed_version,
            segment_watermark: manifest.committed_version,
            safe_floor: manifest
                .last_compaction_version
                .unwrap_or(manifest.committed_version),
            wal_touched: &wal_touched,
        };
        let (secondary, vector, text) = if ddl_rebuilds_indexes {
            (HashMap::new(), HashMap::new(), HashMap::new())
        } else {
            (
                load_or_build_secondary_indexes(
                    &dir,
                    &blobs_dir_open,
                    &catalog,
                    &primary,
                    &readers,
                    &derived_ctx,
                    ro,
                    &opts.memory,
                )?,
                load_or_build_vector_indexes(
                    &dir,
                    &blobs_dir_open,
                    &catalog,
                    &primary,
                    &readers,
                    committed_version,
                    ro,
                    &opts.memory,
                )?,
                load_or_build_text_indexes(
                    &dir,
                    &blobs_dir_open,
                    &catalog,
                    &primary,
                    &readers,
                    &derived_ctx,
                    ro,
                    &opts.memory,
                )?,
            )
        };
        if !ro {
            cleanup_orphan_sidx(&dir, &catalog);
            cleanup_orphan_tidx(&dir, &catalog);
        }
        let retained_index_bytes = primary
            .delta_memory_bytes()
            .saturating_add(
                secondary
                    .values()
                    .map(SecIdx::delta_memory_bytes)
                    .sum::<usize>(),
            )
            .saturating_add(
                vector
                    .values()
                    .map(VecIdx::delta_memory_bytes)
                    .sum::<usize>(),
            )
            .saturating_add(
                text.values()
                    .map(TextIdx::delta_memory_bytes)
                    .sum::<usize>(),
            );
        // The replayed state is already resident: refusing now saves no
        // memory. A writable handle opens over the pool and consolidates at
        // once (below). At runtime a frozen generation lives outside the
        // pool, so a crash during a slow checkpoint can leave about twice the
        // pool to replay; that must not make the database unopenable.
        let recovery_overdraft = retained_index_bytes > opts.memory.index_delta_pool_bytes;
        if recovery_overdraft && ro {
            return Err(Error::MemoryLimit(format!(
                "opening retained an estimated {retained_index_bytes} index-delta bytes, exceeding memory.index_delta_pool_bytes ({}); open writable to consolidate recovery state",
                opts.memory.index_delta_pool_bytes
            )));
        }
        let next_segment_id = manifest.segments.iter().map(|s| s.id).max().unwrap_or(0) + 1;
        let wal = if ro {
            None
        } else {
            Some(WalWriter::open(&dir, active_wal_id)?)
        };
        let blobs_dir = dir.join(BLOBS_DIR);
        let mut last_generated_id = Ulid::nil();
        let mut table_high_ids = HashMap::new();
        let mut superseded_segments = HashSet::new();
        for table in &catalog.tables {
            primary.visit_table(&table.name, None, |id, versions| {
                let latest = versions
                    .iter()
                    .rev()
                    .find(|entry| entry.version > table.epoch);
                if let Some(latest) = latest {
                    table_high_ids.insert(table.name.clone(), id.to_owned());
                    for entry in versions.iter().filter(|entry| entry.version > table.epoch) {
                        if entry.version != latest.version {
                            if let VKind::SegPut { segment, .. } = &entry.kind {
                                superseded_segments.insert(*segment);
                            }
                        }
                    }
                }
                if let Ok(parsed) = Ulid::from_string(id) {
                    last_generated_id = last_generated_id.max(parsed);
                }
                Ok(true)
            })?;
        }
        let db = finish_db(Arc::new(Shared {
            blobs: dir.join(BLOBS_DIR),
            dir,
            opts: opts.clone(),
            memory_governor,
            faults: crate::fault::Faults::from_env(),
            stability: StabilityCounters::default(),
            _lock_file: lock_file,
            state: crate::lock_probe::ProbedRwLock::new(
                State {
                    schemas: Arc::new(
                        catalog
                            .tables
                            .iter()
                            .map(|schema| (schema.name.clone(), Arc::new(schema.clone())))
                            .collect(),
                    ),
                    catalog,
                    committed_version,
                    last_compaction_version: manifest.last_compaction_version,
                    identity_high_water: Arc::new(
                        identity_high_water
                            .into_iter()
                            .map(|(table, value)| (table, Arc::new(AtomicI64::new(value))))
                            .collect(),
                    ),
                    index: primary,
                    table_high_ids,
                    superseded_segments,
                    secondary,
                    vector: vector
                        .into_iter()
                        .map(|(key, index)| (key, IndexCell::new(index)))
                        .collect(),
                    text: text
                        .into_iter()
                        .map(|(key, index)| (key, IndexCell::new(index)))
                        .collect(),
                    blobs: blobs_dir,
                    readers: Arc::new(readers),
                    segments: manifest.segments,
                    next_segment_id,
                    change_log: ChangeLog::default(),
                },
                ReadView::of,
            ),
            commit: CommitMutex::new(
                CommitState {
                    wal,
                    memtable_bytes,
                    wal_sync_group: None,
                },
                opts.durability,
            ),
            commit_coordinator: Mutex::new(CommitCoordinatorState::default()),
            canonical_error: Mutex::new(None),
            recovery_warnings: Mutex::new(recovery_warnings),
            sync_timer_stop: AtomicBool::new(false),
            pending_blob_publications: Mutex::new(HashSet::new()),
            ddl: Mutex::new(()),
            commit_count: AtomicU64::new(0),
            commit_nanos: AtomicU64::new(0),
            commit_lock_wait_nanos: AtomicU64::new(0),
            commit_lock_hold_nanos: AtomicU64::new(0),
            commit_prepare_nanos: AtomicU64::new(0),
            commit_locked_prepare_nanos: AtomicU64::new(0),
            commit_phase_prepare_nanos: AtomicU64::new(0),
            commit_phase_record_encode_nanos: AtomicU64::new(0),
            commit_phase_wal_encode_nanos: AtomicU64::new(0),
            commit_phase_validation_nanos: AtomicU64::new(0),
            commit_wal_nanos: AtomicU64::new(0),
            commit_wal_append_nanos: AtomicU64::new(0),
            wal_appended_bytes: AtomicU64::new(0),
            commit_phase_sync_wait_nanos: AtomicU64::new(0),
            commit_apply_nanos: AtomicU64::new(0),
            commit_state_write_wait_nanos: AtomicU64::new(0),
            commit_phase_maintenance_wait_nanos: AtomicU64::new(0),
            commit_waiters: AtomicU64::new(0),
            wal_sync_count: AtomicU64::new(0),
            wal_sync_nanos: AtomicU64::new(0),
            wal_synced_bytes: AtomicU64::new(0),
            wal_sync_max_group_commits: AtomicU64::new(0),
            wal_sync_max_group_bytes: AtomicU64::new(0),
            wal_group_coalesce_nanos: AtomicU64::new(0),
            wal_group_leader_lock_wait_nanos: AtomicU64::new(0),
            grouped_commit_count: AtomicU64::new(0),
            coordinated_batch_count: AtomicU64::new(0),
            coordinated_commit_count: AtomicU64::new(0),
            delta_rebased_rows: AtomicU64::new(0),
            coordinator_handoffs: AtomicU64::new(0),
            coordinator_handoff_nanos: AtomicU64::new(0),
            point_read_parallelism: std::thread::available_parallelism()
                .map_or(1, std::num::NonZeroUsize::get),
            statement_slots: StatementSlots::new(opts.max_concurrent_statements),
            active_state_writers: AtomicU64::new(0),
            safe_coalesce_budget: AtomicU64::new(0),
            admitted_point_reads: AtomicU64::new(0),
            point_read_throttle_count: AtomicU64::new(0),
            snapshots: SnapshotRegistry::new(),
            published_schemas: RwLock::new(Arc::default()),
            state_write_waiting: AtomicU64::new(0),
            published_version: AtomicU64::new(committed_version),
            last_generated_id: Mutex::new(last_generated_id),
            vector_tx: Mutex::new(None),
            vector_backlog: AtomicU64::new(0),
            vector_worker_alive: AtomicBool::new(true),
            vector_worker_error: Mutex::new(None),
            maintenance_tx: Mutex::new(None),
            maintenance_worker_alive: AtomicBool::new(true),
            maintenance_worker_error: Mutex::new(None),
            index_maintenance_failures: AtomicU64::new(0),
            checkpoint_tx: Mutex::new(None),
            derived_tx: Mutex::new(None),
            background_checkpoint: Mutex::new(BackgroundCheckpointState::default()),
            background_checkpoint_done: Condvar::new(),
            background_derived: Mutex::new(BackgroundDerivedState::default()),
            background_derived_done: Condvar::new(),
            derived_manifest_publication: Mutex::new(()),
            maintenance_serial: MaintenanceSerial::new(),
            vector_merge_rejected: Mutex::new(HashSet::new()),
            derived_publication_count: AtomicU64::new(0),
            derived_delta_bytes_sample: std::sync::atomic::AtomicUsize::new(0),
            derived_delta_bytes_sampled_at: AtomicU64::new(0),
            derived_delta_size_walks: AtomicU64::new(0),
            derived_publication_nanos: AtomicU64::new(0),
            #[cfg(test)]
            derived_test_pause_before_publish: AtomicBool::new(false),
            #[cfg(test)]
            derived_test_reached_publish: AtomicBool::new(false),
            #[cfg(test)]
            derived_test_fail_before_manifest_rename: AtomicBool::new(false),
            #[cfg(test)]
            derived_test_fail_after_manifest_rename: AtomicBool::new(false),
            #[cfg(test)]
            blob_test_pause_after_publish: AtomicBool::new(false),
            #[cfg(test)]
            blob_test_reached_publish: AtomicBool::new(false),
            #[cfg(test)]
            primary_test_pause_before_manifest: AtomicBool::new(false),
            #[cfg(test)]
            primary_test_reached_manifest: AtomicBool::new(false),
            #[cfg(test)]
            primary_test_fail_before_manifest_rename: AtomicBool::new(false),
            #[cfg(test)]
            primary_test_fail_after_manifest_rename: AtomicBool::new(false),
            primary_compaction_scheduled: AtomicBool::new(false),
            primary_manifest_publication: Mutex::new(()),
            primary_run_compaction_count: AtomicU64::new(0),
            primary_run_compaction_nanos: AtomicU64::new(0),
            primary_run_compaction_bytes_read: AtomicU64::new(0),
            primary_run_compaction_bytes_written: AtomicU64::new(0),
            primary_checkpoint_bytes_written: AtomicU64::new(0),
            secondary_compaction_scheduled: AtomicBool::new(false),
            secondary_run_compaction_count: AtomicU64::new(0),
            secondary_run_compaction_nanos: AtomicU64::new(0),
            secondary_run_compaction_bytes_read: AtomicU64::new(0),
            secondary_run_compaction_bytes_written: AtomicU64::new(0),
            secondary_checkpoint_bytes_written: AtomicU64::new(0),
            text_compaction_scheduled: AtomicBool::new(false),
            text_run_compaction_count: AtomicU64::new(0),
            text_run_compaction_nanos: AtomicU64::new(0),
            text_run_compaction_bytes_read: AtomicU64::new(0),
            text_run_compaction_bytes_written: AtomicU64::new(0),
            text_checkpoint_bytes_written: AtomicU64::new(0),
            vector_merge_scheduled: AtomicBool::new(false),
            vector_run_merge_count: AtomicU64::new(0),
            vector_run_merge_nanos: AtomicU64::new(0),
            vector_run_merge_bytes_read: AtomicU64::new(0),
            vector_run_merge_bytes_written: AtomicU64::new(0),
            auto_compaction_state: Mutex::new(AutoCompactionState::default()),
            checkpoint_count: AtomicU64::new(0),
            checkpoint_nanos: AtomicU64::new(0),
            automatic_compaction_count: AtomicU64::new(0),
            automatic_compaction_nanos: AtomicU64::new(0),
            automatic_compaction_failures: AtomicU64::new(0),
            automatic_compaction_bytes_reclaimed: AtomicU64::new(0),
            compaction_retained_snapshots: Mutex::new(HashSet::new()),
            compaction_retained_any: AtomicBool::new(false),
            compaction_refresh_needed: AtomicBool::new(false),
            query_spill_files: AtomicU64::new(0),
            query_spill_live_bytes: AtomicU64::new(0),
            free_space_sample: DiskSample::default(),
            spill_space_sample: DiskSample::default(),
            query_spilled_bytes: AtomicU64::new(0),
            query_peak_buffer_bytes: AtomicU64::new(0),
        }));
        {
            let st = db.shared.state.read().unwrap();
            *db.shared.published_schemas.write_unpoisoned() = st.schemas.clone();
        }
        if let Some(intent) = pending_ddl {
            db.apply_ddl(&intent)?;
            DdlIntent::clear(&db.shared.dir)?;
            db.finish_ddl_recovery()?;
        }
        // A database written before identity keying reaches a declared `id`
        // through a unique secondary index and then the primary directory.
        // Convert it once, here, so it gets the single hop; the conversion
        // records its intent first, so a crash part way through is replayed
        // by the block above on the next open.
        if !ro && db.needs_identity_rekey() {
            let intent = DdlIntent::RekeyByIdentity;
            intent.write(&db.shared.dir)?;
            db.apply_ddl(&intent)?;
            DdlIntent::clear(&db.shared.dir)?;
            db.finish_ddl_recovery()?;
        }
        if recovery_overdraft {
            db.checkpoint()?;
        }
        refresh_compaction_debt(&db.shared);
        maybe_schedule_auto_compaction(&db.shared);
        maybe_schedule_primary_compaction(&db.shared);
        maybe_schedule_vector_merge(&db.shared);
        maybe_schedule_secondary_compaction(&db.shared);
        maybe_schedule_text_compaction(&db.shared);
        Ok(db)
    }

    /// Whether any table still carries ULID keys while declaring its own
    /// `id`. True only for a database written before identity keying.
    fn needs_identity_rekey(&self) -> bool {
        let st = self.shared.state.read().unwrap();
        st.catalog
            .tables
            .iter()
            .any(|table| !table.has_implicit_id() && !table.identity_keyed)
    }

    // --- schema ------------------------------------------------------------

    pub fn create_table(&self, mut schema: TableSchema) -> Result<()> {
        if self.shared.opts.read_only {
            return Err(Error::ReadOnly);
        }
        let _ddl = self.shared.ddl.lock_unpoisoned();
        self.shared.faults.panic_point("ddl_locked");
        schema.validate()?;
        // Tables made from here on are keyed by their declared `id`. Older
        // ones keep the ULID keys their rows are stored under until a
        // conversion rewrites them.
        schema.identity_keyed = !schema.has_implicit_id();
        if let Some(identity_name) = schema
            .columns
            .iter()
            .find(|column| column.identity)
            .map(|column| column.name.clone())
        {
            match schema
                .indexes
                .iter_mut()
                .find(|index| index.column == identity_name)
            {
                Some(index) => index.unique = true,
                None => schema.indexes.push(IndexDef::single(identity_name, true)),
            }
        }
        // A local equality index is part of the FK contract. It bounds parent
        // delete checks and cascade discovery without requiring callers to
        // remember a second DDL statement.
        for foreign_key in &schema.foreign_keys {
            if !schema
                .indexes
                .iter()
                .any(|index| index.column == foreign_key.column)
            {
                schema
                    .indexes
                    .push(IndexDef::single(foreign_key.column.clone(), false));
            }
        }
        let mut cs = lock_commit_for_maintenance(&self.shared)?;
        let mut st = self.shared.state.write().unwrap();
        // This incarnation of the table only owns data committed from now on.
        // Anything older under the same name belongs to a table that was
        // dropped and is filtered while rebuilding the primary mmap index.
        schema.epoch = st.committed_version;
        if st.catalog.table(&schema.name).is_some() {
            return Err(Error::TableExists(schema.name));
        }
        for foreign_key in &schema.foreign_keys {
            let target = if foreign_key.referenced_table == schema.name {
                &schema
            } else {
                st.catalog
                    .table(&foreign_key.referenced_table)
                    .ok_or_else(|| {
                        Error::SchemaViolation(format!(
                            "foreign key {}.{} references unknown table '{}'",
                            schema.name, foreign_key.column, foreign_key.referenced_table
                        ))
                    })?
            };
            let local_type = schema
                .column(&foreign_key.column)
                .expect("schema validation checked the local column")
                .ty;
            let referenced_type =
                if foreign_key.referenced_column == ID_COLUMN && target.has_implicit_id() {
                    ColumnType::Text
                } else {
                    target
                        .column(&foreign_key.referenced_column)
                        .ok_or_else(|| {
                            Error::SchemaViolation(format!(
                                "foreign key {}.{} references unknown column {}.{}",
                                schema.name,
                                foreign_key.column,
                                foreign_key.referenced_table,
                                foreign_key.referenced_column
                            ))
                        })?
                        .ty
                };
            if local_type != referenced_type {
                return Err(Error::SchemaViolation(format!(
                    "foreign key {}.{} ({local_type}) does not match {}.{} ({referenced_type})",
                    schema.name,
                    foreign_key.column,
                    foreign_key.referenced_table,
                    foreign_key.referenced_column
                )));
            }
            let implicit_primary =
                foreign_key.referenced_column == ID_COLUMN && target.has_implicit_id();
            let unique_index = target
                .indexes
                .iter()
                .any(|index| index.column == foreign_key.referenced_column && index.unique);
            if !implicit_primary && !unique_index {
                return Err(Error::SchemaViolation(format!(
                    "foreign key target {}.{} must have a unique index",
                    foreign_key.referenced_table, foreign_key.referenced_column
                )));
            }
        }
        for def in &schema.indexes {
            if schema.column(&def.column).is_none() {
                return Err(Error::SchemaViolation(format!(
                    "index over unknown column '{}'",
                    def.column
                )));
            }
        }
        for def in &schema.vector_indexes {
            match schema.column(&def.column) {
                Some(col) if col.ty == ColumnType::Vector => {}
                _ => {
                    return Err(Error::SchemaViolation(format!(
                        "vector index over non-vector column '{}'",
                        def.column
                    )))
                }
            }
        }
        for def in &schema.text_indexes {
            match schema.column(&def.column) {
                Some(col) if col.ty == ColumnType::Text => {}
                _ => {
                    return Err(Error::SchemaViolation(format!(
                        "text index over non-text column '{}'",
                        def.column
                    )))
                }
            }
        }
        let mut next_catalog = st.catalog.clone();
        next_catalog.tables.push(schema.clone());
        let publication_error =
            publish_catalog_generation_locked(&self.shared, &mut cs, &mut st, next_catalog)?;
        for def in &schema.indexes {
            st.secondary.insert(
                secondary_index_key(&schema.name, def),
                SecIdx::resident(BTreeMap::new()),
            );
        }
        for def in &schema.vector_indexes {
            st.vector.insert(
                (schema.name.clone(), def.column.clone()),
                IndexCell::new(VecIdx::new(def.clone())),
            );
        }
        for def in &schema.text_indexes {
            st.text.insert(
                (schema.name.clone(), def.column.clone()),
                IndexCell::new(TextIdx::new(def.spec())),
            );
        }
        publication_error.map_or(Ok(()), Err)
    }

    /// Backward-compatible single-column adapter.
    pub fn create_index(&self, table: &str, column: &str, unique: bool) -> Result<()> {
        self.create_index_columns(table, &[column.to_owned()], unique)
    }

    /// Create a secondary (optionally unique) index over an ordered column
    /// list, built from the current committed state.
    pub fn create_index_columns(
        &self,
        table: &str,
        columns: &[String],
        unique: bool,
    ) -> Result<()> {
        if columns.is_empty() {
            return Err(Error::InvalidArgument(
                "secondary index needs a column".into(),
            ));
        }
        let label = columns.join(", ");
        if self.shared.opts.read_only {
            return Err(Error::ReadOnly);
        }
        let _ddl = self.shared.ddl.lock_unpoisoned();
        let (mut cs, _memory) = lock_commit_with_maintenance_lease(&self.shared)?;
        let mut st = self.shared.state.write().unwrap();
        {
            let schema = st
                .catalog
                .table(table)
                .ok_or_else(|| Error::TableNotFound(table.into()))?;
            for (position, column) in columns.iter().enumerate() {
                let Some(col) = schema.column(column) else {
                    return Err(Error::SchemaViolation(format!("unknown column '{column}'")));
                };
                if col.ty == ColumnType::Vector {
                    return Err(Error::SchemaViolation(format!(
                        "{table}.{column} is a vector column; use create_vector_index"
                    )));
                }
                if columns[..position]
                    .iter()
                    .any(|previous| previous == column)
                {
                    return Err(Error::InvalidArgument(format!(
                        "index on {table} repeats column '{column}'"
                    )));
                }
            }
            if schema.indexes.iter().any(|d| d.columns() == columns) {
                return Err(Error::InvalidArgument(format!(
                    "index on {table} ({label}) already exists"
                )));
            }
        }
        let new_def = IndexDef::new(columns.to_vec(), unique);
        let secondary_key = secondary_index_key(table, &new_def);
        let path = sidx_path(&self.shared.dir, table, &secondary_key.1);
        let tmp = path.with_extension("sidx.tmp");
        let temp_dir = self
            .shared
            .opts
            .memory
            .spill_directory
            .clone()
            .unwrap_or_else(|| self.shared.dir.join(INDEXES_DIR).join("tmp"));
        if let Err(error) = write_secondary_from_canonical(
            &tmp,
            &temp_dir,
            st.committed_version,
            self.shared.opts.memory.maintenance_pool_bytes,
            &st.blobs,
            st.catalog
                .table(table)
                .ok_or_else(|| Error::TableNotFound(table.into()))?,
            &new_def,
            &st.index,
            &st.readers,
        ) {
            let _ = fs::remove_file(&tmp);
            return Err(error);
        }
        if unique {
            if let Err(error) = validate_unique_secondary_from_canonical(
                &st.blobs,
                st.catalog.table(table).expect("table checked above"),
                &new_def,
                &st.index,
                &st.readers,
                table,
                &label,
            ) {
                let _ = fs::remove_file(&tmp);
                return Err(error);
            }
        }
        let mut next_catalog = st.catalog.clone();
        next_catalog
            .table_mut(table)
            .expect("checked above")
            .indexes
            .push(new_def);
        let publication_error =
            match publish_catalog_generation_locked(&self.shared, &mut cs, &mut st, next_catalog) {
                Ok(error) => error,
                Err(error) => {
                    let _ = fs::remove_file(&tmp);
                    return Err(error);
                }
            };
        let post_publish = (|| -> Result<()> {
            fs::rename(&tmp, &path)?;
            fsync_dir(&self.shared.dir.join(INDEXES_DIR))?;
            let meta = DerivedRunMeta {
                file: path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .expect("secondary path has utf8 filename")
                    .to_owned(),
                level: DERIVED_BASE_LEVEL,
                bytes: fs::metadata(&path)?.len(),
                generation: st.committed_version,
            };
            DerivedRunManifest::new(
                DerivedRunKind::Secondary,
                table,
                &secondary_key.1,
                st.committed_version,
                vec![meta.clone()],
                [0, 0],
            )
            .publish(&sidx_manifest_path(
                &self.shared.dir,
                table,
                &secondary_key.1,
            ))?;
            let version = st.committed_version;
            st.secondary.insert(
                secondary_key,
                SecIdx::paged_runs(
                    version,
                    vec![SecRun {
                        meta,
                        index: Arc::new(PagedIndex::open(&path)?),
                    }],
                )?,
            );
            Ok(())
        })();
        if let Err(error) = post_publish {
            fence_writes(
                &self.shared,
                format!("catalog published for {table} ({label}), but secondary index setup failed: {error}"),
            );
            return Err(error);
        }
        publication_error.map_or(Ok(()), Err)
    }

    /// Create an ANN (HNSW) index over a vector column, built from the
    /// current committed state. The index is a derived structure: it is
    /// rebuilt from canonical data on open and on compaction.
    pub fn create_vector_index(
        &self,
        table: &str,
        column: &str,
        opts: VectorIndexOptions,
    ) -> Result<()> {
        if self.shared.opts.read_only {
            return Err(Error::ReadOnly);
        }
        let _ddl = self.shared.ddl.lock_unpoisoned();
        let (mut cs, _memory) = lock_commit_with_maintenance_lease(&self.shared)?;
        let mut st = self.shared.state.write().unwrap();
        {
            let schema = st
                .catalog
                .table(table)
                .ok_or_else(|| Error::TableNotFound(table.into()))?;
            let Some(col) = schema.column(column) else {
                return Err(Error::SchemaViolation(format!("unknown column '{column}'")));
            };
            if col.ty != ColumnType::Vector {
                return Err(Error::SchemaViolation(format!(
                    "{table}.{column} is not a vector column"
                )));
            }
            if schema.vector_indexes.iter().any(|d| d.column == column) {
                return Err(Error::InvalidArgument(format!(
                    "vector index on {table}.{column} already exists"
                )));
            }
            if opts.m == 0 || opts.m > 256 {
                return Err(Error::InvalidArgument("m must be between 1 and 256".into()));
            }
        }
        let def = VectorIndexDef {
            column: column.into(),
            metric: opts.metric,
            m: opts.m,
            ef_construction: opts.ef_construction,
            mode: opts.mode,
            quantized: opts.quantized,
        };
        // Durable runs are written before the catalog names the index: a
        // failure leaves orphan files the next open removes, never a catalog
        // entry without its index. Only the indexed column is decoded.
        let vidx = build_vector_index_runs(
            &self.shared.dir,
            &st.blobs,
            st.catalog
                .table(table)
                .ok_or_else(|| Error::TableNotFound(table.into()))?,
            &def,
            &st.index,
            &st.readers,
            self.shared.opts.memory.maintenance_pool_bytes,
            st.committed_version,
        )?;
        let mut next_catalog = st.catalog.clone();
        next_catalog
            .table_mut(table)
            .expect("checked above")
            .vector_indexes
            .push(def);
        let publication_error =
            publish_catalog_generation_locked(&self.shared, &mut cs, &mut st, next_catalog)?;
        // An empty graph stays mutable so subsequent inserts are included in
        // its first durable base at close/consolidation.
        st.vector
            .insert((table.into(), column.into()), IndexCell::new(vidx));
        publication_error.map_or(Ok(()), Err)
    }

    /// Create a basic full-text index (inverted index + BM25) over a text
    /// column, built from the current committed state, with the default
    /// analyzer and no positions.
    pub fn create_text_index(&self, table: &str, column: &str) -> Result<()> {
        self.create_text_index_with(table, column, TextIndexOptions::default())
    }

    /// [`Db::create_text_index`] with a choice of analyzer (for instance
    /// [`crate::TextAnalyzer::Spanish`]: accents folded, stop words dropped,
    /// Snowball stems) and of whether postings store positions, which makes
    /// phrase queries answerable from the index. The choice is recorded in
    /// the catalog and in the index files and cannot be changed afterwards
    /// except by dropping and recreating the index.
    pub fn create_text_index_with(
        &self,
        table: &str,
        column: &str,
        options: TextIndexOptions,
    ) -> Result<()> {
        let spec = TextSpec {
            analyzer: options.analyzer,
            positions: options.positions,
        };
        if self.shared.opts.read_only {
            return Err(Error::ReadOnly);
        }
        let _ddl = self.shared.ddl.lock_unpoisoned();
        let (mut cs, _memory) = lock_commit_with_maintenance_lease(&self.shared)?;
        let mut st = self.shared.state.write().unwrap();
        {
            let schema = st
                .catalog
                .table(table)
                .ok_or_else(|| Error::TableNotFound(table.into()))?;
            let Some(col) = schema.column(column) else {
                return Err(Error::SchemaViolation(format!("unknown column '{column}'")));
            };
            if col.ty != ColumnType::Text {
                return Err(Error::SchemaViolation(format!(
                    "{table}.{column} is not a text column"
                )));
            }
            if schema.text_indexes.iter().any(|d| d.column == column) {
                return Err(Error::InvalidArgument(format!(
                    "text index on {table}.{column} already exists"
                )));
            }
        }
        let path = tidx_path(&self.shared.dir, table, column);
        let tmp = path.with_extension("tidx.tmp");
        let temp_dir = self
            .shared
            .opts
            .memory
            .spill_directory
            .clone()
            .unwrap_or_else(|| self.shared.dir.join(INDEXES_DIR).join("tmp"));
        let version = st.committed_version;
        let (doc_count, total_len) = match write_text_from_canonical(
            &tmp,
            &temp_dir,
            version,
            self.shared.opts.memory.maintenance_pool_bytes,
            spec,
            &st.blobs,
            st.catalog
                .table(table)
                .ok_or_else(|| Error::TableNotFound(table.into()))?,
            column,
            &st.index,
            &st.readers,
        ) {
            Ok(stats) => stats,
            Err(error) => {
                let _ = fs::remove_file(&tmp);
                return Err(error);
            }
        };
        let mut next_catalog = st.catalog.clone();
        next_catalog
            .table_mut(table)
            .expect("checked above")
            .text_indexes
            .push(TextIndexDef {
                column: column.into(),
                analyzer: spec.analyzer,
                positions: spec.positions,
            });
        let publication_error =
            match publish_catalog_generation_locked(&self.shared, &mut cs, &mut st, next_catalog) {
                Ok(error) => error,
                Err(error) => {
                    let _ = fs::remove_file(&tmp);
                    return Err(error);
                }
            };
        let post_publish = (|| -> Result<()> {
            fs::rename(&tmp, &path)?;
            fsync_dir(&self.shared.dir.join(INDEXES_DIR))?;
            let meta = DerivedRunMeta {
                file: path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .expect("text path has utf8 filename")
                    .to_owned(),
                level: DERIVED_BASE_LEVEL,
                bytes: fs::metadata(&path)?.len(),
                generation: version,
            };
            let text = TextIdx::paged_runs(
                spec,
                version,
                vec![TextRun {
                    meta,
                    index: Arc::new(PagedIndex::open(&path)?),
                }],
                doc_count,
                total_len,
            )?;
            publish_text_manifest(&self.shared.dir, table, column, version, &text)?;
            st.text
                .insert((table.into(), column.into()), IndexCell::new(text));
            Ok(())
        })();
        if let Err(error) = post_publish {
            fence_writes(
                &self.shared,
                format!(
                    "catalog published for {table}.{column}, but text index setup failed: {error}"
                ),
            );
            return Err(error);
        }
        publication_error.map_or(Ok(()), Err)
    }

    // --- DDL: DROP and ALTER -------------------------------------------------
    //
    // The catalog is the authority on what exists. Unlinking a table or an
    // index from it is therefore a complete, durable operation on its own, and
    // costs the same whether the table holds one record or a billion: the
    // records left in existing segments become unreachable (`open` ignores
    // entries whose table is not in the catalog, or that predate the current
    // incarnation of a re-created one) and their space is reclaimed by the
    // next compaction.
    //
    // Changes that must also touch data — renaming a table or column, dropping
    // a column, backfilling a new column's default — rewrite it, and are made
    // crash-safe by a `ddl.json` record replayed on the next open (see
    // `crate::ddl`).

    /// Drop a table with every index and record in it. Immediate and durable;
    /// the disk space is returned by the next [`Db::compact`].
    ///
    /// DDL is not transactional: the drop is visible at once to every reader,
    /// including open snapshots and in-flight transactions (whose commits then
    /// fail with [`Error::TableNotFound`]).
    pub fn drop_table(&self, table: &str) -> Result<()> {
        if self.shared.opts.read_only {
            return Err(Error::ReadOnly);
        }
        let _ddl = self.shared.ddl.lock_unpoisoned();
        let mut cs = lock_commit_for_maintenance(&self.shared)?;
        let mut st = self.shared.state.write().unwrap();
        let schema = st
            .catalog
            .table(table)
            .ok_or_else(|| Error::TableNotFound(table.into()))?;
        if let Some((child, foreign_key)) = st.catalog.tables.iter().find_map(|child| {
            if child.name == table {
                return None;
            }
            child
                .foreign_keys
                .iter()
                .find(|foreign_key| foreign_key.referenced_table == table)
                .map(|foreign_key| (child, foreign_key))
        }) {
            return Err(Error::SchemaViolation(format!(
                "cannot drop table '{table}': referenced by {}.{}",
                child.name, foreign_key.column
            )));
        }
        let vector_columns: Vec<String> = schema
            .vector_indexes
            .iter()
            .map(|d| d.column.clone())
            .collect();
        let mut dropped_rows = 0u64;
        st.index.visit_table(table, None, |_id, versions| {
            if versions.last().is_some_and(|entry| !entry.is_tombstone()) {
                dropped_rows = dropped_rows.saturating_add(1);
            }
            Ok(true)
        })?;
        let mut next = st.catalog.clone();
        next.tables.retain(|t| t.name != table);
        let publication_error =
            publish_catalog_generation_locked(&self.shared, &mut cs, &mut st, next)?;
        Arc::make_mut(&mut st.identity_high_water).remove(table);
        // Immutable primary pages may keep unreachable keys until compaction;
        // dropping only the bounded mutable delta avoids materializing the
        // complete mmap-backed primary index in RAM.
        st.index.remove_delta_table(table);
        st.secondary.retain(|key, _| key.0 != table);
        st.vector.retain(|key, _| key.0 != table);
        st.text.retain(|key, _| key.0 != table);
        let cleanup_catalog = st.catalog.clone();
        let retained_delta_bytes = st.index_delta_memory_bytes();
        drop(st);
        self.shared
            .memory_governor
            .set_index_delta_bytes(retained_delta_bytes);
        drop(cs);
        for column in &vector_columns {
            remove_vector_index_files(&self.shared.dir, table, column);
        }
        cleanup_orphan_sidx(&self.shared.dir, &cleanup_catalog);
        cleanup_orphan_tidx(&self.shared.dir, &cleanup_catalog);
        // The catalog changed without advancing the commit version. Its
        // generation no longer matches `primary.runs`, so reopen will rebuild
        // if no later checkpoint republishes the still-immutable run set.
        // Keep the base inode: a later delta publication may safely reference
        // it while table epochs filter the now-unreachable keys.
        {
            let mut auto = self.shared.auto_compaction_state.lock_unpoisoned();
            auto.debt_operations = auto.debt_operations.saturating_add(dropped_rows);
        }
        refresh_compaction_debt(&self.shared);
        maybe_schedule_auto_compaction(&self.shared);
        publication_error.map_or(Ok(()), Err)
    }

    /// Drop the secondary (equality) index on a column. The column and its
    /// data are untouched; queries fall back to a scan.
    pub fn drop_index(&self, table: &str, column: &str) -> Result<()> {
        self.drop_index_columns(table, &[column.to_owned()])
    }

    /// Drop a secondary index identified by its full ordered column list.
    pub fn drop_index_columns(&self, table: &str, columns: &[String]) -> Result<()> {
        if self.shared.opts.read_only {
            return Err(Error::ReadOnly);
        }
        let _ddl = self.shared.ddl.lock_unpoisoned();
        let mut cs = lock_commit_for_maintenance(&self.shared)?;
        let mut st = self.shared.state.write().unwrap();
        let schema = st
            .catalog
            .table(table)
            .ok_or_else(|| Error::TableNotFound(table.into()))?;
        let def = schema
            .indexes
            .iter()
            .find(|def| def.columns() == columns)
            .cloned()
            .ok_or_else(|| Error::IndexNotFound {
                table: table.into(),
                column: columns.join(", "),
            })?;
        if def.columns().len() == 1 {
            let column = &def.column;
            if schema.column(column).is_some_and(|column| column.identity) {
                return Err(Error::SchemaViolation(format!(
                    "cannot drop unique index on {table}.{column}: required by an identity/primary key"
                )));
            }
            if schema
                .foreign_keys
                .iter()
                .any(|foreign_key| foreign_key.column == *column)
                || st.catalog.tables.iter().any(|child| {
                    child.foreign_keys.iter().any(|foreign_key| {
                        foreign_key.referenced_table == table
                            && foreign_key.referenced_column == *column
                    })
                })
            {
                return Err(Error::SchemaViolation(format!(
                    "cannot drop index on {table}.{column}: required by a foreign key"
                )));
            }
        }
        let key = secondary_index_key(table, &def);
        let mut next = st.catalog.clone();
        next.table_mut(table)
            .expect("table exists")
            .indexes
            .retain(|candidate| candidate.columns() != columns);
        let publication_error =
            publish_catalog_generation_locked(&self.shared, &mut cs, &mut st, next)?;
        st.secondary.remove(&key);
        let retained_delta_bytes = st.index_delta_memory_bytes();
        let cleanup_catalog = st.catalog.clone();
        drop(st);
        self.shared
            .memory_governor
            .set_index_delta_bytes(retained_delta_bytes);
        cleanup_orphan_sidx(&self.shared.dir, &cleanup_catalog);
        publication_error.map_or(Ok(()), Err)
    }

    /// Drop the ANN (HNSW) index on a vector column, including its persisted
    /// graph.
    pub fn drop_vector_index(&self, table: &str, column: &str) -> Result<()> {
        self.drop_index_of_kind(table, column, IndexKind::Vector)
    }

    /// Drop the full-text (BM25) index on a text column.
    pub fn drop_text_index(&self, table: &str, column: &str) -> Result<()> {
        self.drop_index_of_kind(table, column, IndexKind::Text)
    }

    fn drop_index_of_kind(&self, table: &str, column: &str, kind: IndexKind) -> Result<()> {
        if self.shared.opts.read_only {
            return Err(Error::ReadOnly);
        }
        let _ddl = self.shared.ddl.lock_unpoisoned();
        let mut cs = lock_commit_for_maintenance(&self.shared)?;
        let mut st = self.shared.state.write().unwrap();
        let schema = st
            .catalog
            .table(table)
            .ok_or_else(|| Error::TableNotFound(table.into()))?;
        let present = match kind {
            IndexKind::Secondary => schema.indexes.iter().any(|d| d.column == column),
            IndexKind::Vector => schema.vector_indexes.iter().any(|d| d.column == column),
            IndexKind::Text => schema.text_indexes.iter().any(|d| d.column == column),
        };
        if !present {
            return Err(Error::IndexNotFound {
                table: table.into(),
                column: column.into(),
            });
        }
        let secondary_key = (kind == IndexKind::Secondary)
            .then(|| {
                schema
                    .indexes
                    .iter()
                    .find(|def| def.columns().len() == 1 && def.column == column)
                    .map(|def| secondary_index_key(table, def))
            })
            .flatten();
        if kind == IndexKind::Secondary {
            if schema.column(column).is_some_and(|column| column.identity) {
                return Err(Error::SchemaViolation(format!(
                    "cannot drop unique index on {table}.{column}: required by an identity/primary key"
                )));
            }
            if schema
                .foreign_keys
                .iter()
                .any(|foreign_key| foreign_key.column == column)
            {
                return Err(Error::SchemaViolation(format!(
                    "cannot drop index on {table}.{column}: required by a foreign key"
                )));
            }
            if st.catalog.tables.iter().any(|child| {
                child.foreign_keys.iter().any(|foreign_key| {
                    foreign_key.referenced_table == table && foreign_key.referenced_column == column
                })
            }) {
                return Err(Error::SchemaViolation(format!(
                    "cannot drop unique index on {table}.{column}: it is a foreign key target"
                )));
            }
        }
        let mut next = st.catalog.clone();
        let schema = next.table_mut(table).expect("checked above");
        match kind {
            IndexKind::Secondary => schema.indexes.retain(|d| d.column != column),
            IndexKind::Vector => schema.vector_indexes.retain(|d| d.column != column),
            IndexKind::Text => schema.text_indexes.retain(|d| d.column != column),
        }
        let publication_error =
            publish_catalog_generation_locked(&self.shared, &mut cs, &mut st, next)?;
        let key = (table.to_owned(), column.to_owned());
        match kind {
            IndexKind::Secondary => {
                st.secondary.remove(
                    &secondary_key.expect("single-column index was present before publication"),
                );
            }
            IndexKind::Vector => {
                st.vector.remove(&key);
            }
            IndexKind::Text => {
                st.text.remove(&key);
            }
        }
        let retained_delta_bytes = st.index_delta_memory_bytes();
        let cleanup_catalog = st.catalog.clone();
        drop(st);
        self.shared
            .memory_governor
            .set_index_delta_bytes(retained_delta_bytes);
        match kind {
            IndexKind::Secondary => {
                cleanup_orphan_sidx(&self.shared.dir, &cleanup_catalog);
            }
            IndexKind::Vector => {
                remove_vector_index_files(&self.shared.dir, table, column);
            }
            IndexKind::Text => {
                cleanup_orphan_tidx(&self.shared.dir, &cleanup_catalog);
            }
        }
        publication_error.map_or(Ok(()), Err)
    }

    /// Add a column.
    ///
    /// Without a default this is a catalog-only change that takes effect
    /// immediately, whatever the size of the table: records written earlier
    /// simply read the new column as NULL. With a default, those records are
    /// backfilled with it in bounded batches, and `NOT NULL` is applied only
    /// once every one of them has a value — so an interrupted `ADD COLUMN`
    /// leaves a nullable column, never a schema its own data violates.
    pub fn add_column(&self, table: &str, column: Column) -> Result<()> {
        if self.shared.opts.read_only {
            return Err(Error::ReadOnly);
        }
        let _ddl = self.shared.ddl.lock_unpoisoned();
        column.validate()?;
        {
            let st = self.shared.state.read().unwrap();
            let schema = st
                .catalog
                .table(table)
                .ok_or_else(|| Error::TableNotFound(table.into()))?;
            if schema.column(&column.name).is_some() {
                return Err(Error::InvalidArgument(format!(
                    "column {table}.{} already exists",
                    column.name
                )));
            }
            if column.identity && schema.columns.iter().any(|column| column.identity) {
                return Err(Error::SchemaViolation(format!(
                    "table '{table}' can have at most one identity column"
                )));
            }
        }
        if column.default.is_none() {
            // Keep writers excluded from the emptiness check through catalog
            // publication; otherwise an insert using the old schema could
            // land between them and violate a new NOT NULL column.
            let mut cs = lock_commit_for_maintenance(&self.shared)?;
            if !column.nullable && !self.table_is_empty(table) {
                return Err(Error::SchemaViolation(format!(
                    "column {table}.{} is NOT NULL: give it a DEFAULT so the records already \
                     stored can be backfilled",
                    column.name
                )));
            }
            // One durable catalog write, atomic on its own: no intent needed.
            let mut st = self.shared.state.write().unwrap();
            let mut next = st.catalog.clone();
            let schema = next
                .table_mut(table)
                .ok_or_else(|| Error::TableNotFound(table.into()))?;
            if schema.column(&column.name).is_some() {
                return Err(Error::InvalidArgument(format!(
                    "column {table}.{} already exists",
                    column.name
                )));
            }
            let identity_key = column
                .identity
                .then(|| single_secondary_index_key(table, &column.name));
            if column.identity {
                schema
                    .indexes
                    .push(IndexDef::single(column.name.clone(), true));
            }
            schema.columns.push(column);
            let publication_error =
                publish_catalog_generation_locked(&self.shared, &mut cs, &mut st, next)?;
            if let Some(key) = identity_key {
                st.secondary.insert(key, SecIdx::resident(BTreeMap::new()));
            }
            return publication_error.map_or(Ok(()), Err);
        }
        let not_null = !column.nullable;
        let intent = DdlIntent::AddColumn {
            table: table.to_owned(),
            column,
            not_null,
        };
        self.run_ddl_intent(&intent)
    }

    /// Drop a column, its data and any index over it. The table's records are
    /// rewritten to reclaim the space, so this costs a compaction.
    pub fn drop_column(&self, table: &str, column: &str) -> Result<()> {
        if self.shared.opts.read_only {
            return Err(Error::ReadOnly);
        }
        let _ddl = self.shared.ddl.lock_unpoisoned();
        {
            let st = self.shared.state.read().unwrap();
            let schema = st
                .catalog
                .table(table)
                .ok_or_else(|| Error::TableNotFound(table.into()))?;
            let Some(dropped) = schema.column(column) else {
                return Err(Error::ColumnNotFound {
                    table: table.into(),
                    column: column.into(),
                });
            };
            if dropped.identity {
                return Err(Error::SchemaViolation(format!(
                    "cannot drop {table}.{column}: it is the table's identity (PRIMARY KEY) column"
                )));
            }
            if schema
                .foreign_keys
                .iter()
                .any(|foreign_key| foreign_key.column == column)
                || st.catalog.tables.iter().any(|child| {
                    child.foreign_keys.iter().any(|foreign_key| {
                        foreign_key.referenced_table == table
                            && foreign_key.referenced_column == column
                    })
                })
            {
                return Err(Error::SchemaViolation(format!(
                    "cannot drop {table}.{column}: it participates in a foreign key"
                )));
            }
            if schema.columns.len() == 1 {
                return Err(Error::InvalidArgument(format!(
                    "{column} is the only column of {table}; drop the table instead"
                )));
            }
        }
        let intent = DdlIntent::DropColumn {
            table: table.to_owned(),
            column: column.to_owned(),
        };
        self.run_ddl_intent(&intent)
    }

    /// Rename a table. Records are keyed by table name on disk, so this
    /// rewrites them under the new name: it costs a compaction.
    pub fn rename_table(&self, table: &str, new_name: &str) -> Result<()> {
        if self.shared.opts.read_only {
            return Err(Error::ReadOnly);
        }
        let _ddl = self.shared.ddl.lock_unpoisoned();
        {
            let st = self.shared.state.read().unwrap();
            if st.catalog.table(table).is_none() {
                return Err(Error::TableNotFound(table.into()));
            }
            if new_name.is_empty() {
                return Err(Error::InvalidArgument(
                    "table name must not be empty".into(),
                ));
            }
            validate_short_string("table name", new_name)?;
            if new_name == table {
                return Ok(());
            }
            if st.catalog.table(new_name).is_some() {
                return Err(Error::TableExists(new_name.into()));
            }
            if st.catalog.tables.iter().any(|schema| {
                (schema.name == table && !schema.foreign_keys.is_empty())
                    || schema
                        .foreign_keys
                        .iter()
                        .any(|foreign_key| foreign_key.referenced_table == table)
            }) {
                return Err(Error::SchemaViolation(format!(
                    "cannot rename table '{table}' while it participates in a foreign key"
                )));
            }
        }
        let intent = DdlIntent::RenameTable {
            table: table.to_owned(),
            to: new_name.to_owned(),
        };
        self.run_ddl_intent(&intent)
    }

    /// Rename a column, carrying any index over it. Column names live in every
    /// record payload, so this rewrites them: it costs a compaction.
    pub fn rename_column(&self, table: &str, column: &str, new_name: &str) -> Result<()> {
        if self.shared.opts.read_only {
            return Err(Error::ReadOnly);
        }
        let _ddl = self.shared.ddl.lock_unpoisoned();
        {
            let st = self.shared.state.read().unwrap();
            let schema = st
                .catalog
                .table(table)
                .ok_or_else(|| Error::TableNotFound(table.into()))?;
            if schema.column(column).is_none() {
                return Err(Error::ColumnNotFound {
                    table: table.into(),
                    column: column.into(),
                });
            }
            if new_name == column {
                return Ok(());
            }
            if new_name.is_empty() {
                return Err(Error::InvalidArgument(
                    "column name must not be empty".into(),
                ));
            }
            validate_short_string("column name", new_name)?;
            if new_name == ID_COLUMN {
                return Err(Error::InvalidArgument(format!(
                    "column name '{ID_COLUMN}' is reserved for the implicit primary key"
                )));
            }
            if schema.column(new_name).is_some() {
                return Err(Error::InvalidArgument(format!(
                    "column {table}.{new_name} already exists"
                )));
            }
            if schema
                .foreign_keys
                .iter()
                .any(|foreign_key| foreign_key.column == column)
                || st.catalog.tables.iter().any(|child| {
                    child.foreign_keys.iter().any(|foreign_key| {
                        foreign_key.referenced_table == table
                            && foreign_key.referenced_column == column
                    })
                })
            {
                return Err(Error::SchemaViolation(format!(
                    "cannot rename {table}.{column} while it participates in a foreign key"
                )));
            }
        }
        let intent = DdlIntent::RenameColumn {
            table: table.to_owned(),
            column: column.to_owned(),
            to: new_name.to_owned(),
        };
        self.run_ddl_intent(&intent)
    }

    /// Run one DDL operation to completion. Every step is idempotent, so this
    /// is both the normal path and the crash-recovery path replayed by `open`.
    fn apply_ddl(&self, intent: &DdlIntent) -> Result<()> {
        match intent {
            DdlIntent::RenameTable { table, to } => {
                self.rewrite_segments(&Rewrite::RenameTable { from: table, to })
            }
            DdlIntent::RenameColumn { table, column, to } => {
                self.rewrite_segments(&Rewrite::RenameColumn {
                    table,
                    from: column,
                    to,
                })
            }
            DdlIntent::DropColumn { table, column } => {
                self.rewrite_segments(&Rewrite::DropColumn { table, column })
            }
            DdlIntent::AddColumn {
                table,
                column,
                not_null,
            } => self.apply_add_column(table, column, *not_null),
            DdlIntent::RekeyByIdentity => self.rewrite_segments(&Rewrite::RekeyByIdentity),
        }
    }

    fn run_ddl_intent(&self, intent: &DdlIntent) -> Result<()> {
        ensure_canonical_writable(&self.shared)?;
        if let Some(pending) = DdlIntent::load(&self.shared.dir)? {
            fence_writes(
                &self.shared,
                format!(
                    "pending DDL must be recovered before another schema change: {}",
                    pending.describe()
                ),
            );
            return Err(Error::CommitUnknown(
                "a previous DDL intent is still pending; reopen the database to recover it".into(),
            ));
        }
        if let Err(error) = intent.write(&self.shared.dir) {
            if self.shared.dir.join(crate::ddl::DDL_FILE).exists() {
                fence_writes(
                    &self.shared,
                    format!(
                        "DDL intent may have been published despite a sync failure; reopen to recover: {error}"
                    ),
                );
            }
            return Err(error);
        }
        if let Err(error) = self.apply_ddl(intent) {
            fence_writes(
                &self.shared,
                format!("DDL application failed with a durable pending intent: {error}"),
            );
            return Err(error);
        }
        if let Err(error) = DdlIntent::clear(&self.shared.dir) {
            fence_writes(
                &self.shared,
                format!("DDL completed but intent cleanup was uncertain: {error}"),
            );
            return Err(error);
        }
        Ok(())
    }

    /// Three durable steps, each one leaving a consistent database behind:
    /// publish the column as nullable, backfill it, then enforce `NOT NULL`.
    fn apply_add_column(&self, table: &str, column: &Column, not_null: bool) -> Result<()> {
        {
            let mut cs = lock_commit_for_maintenance(&self.shared)?;
            let mut st = self.shared.state.write().unwrap();
            let mut next = st.catalog.clone();
            let schema = next
                .table_mut(table)
                .ok_or_else(|| Error::TableNotFound(table.into()))?;
            let mut staged = column.clone();
            staged.nullable = true;
            match schema.columns.iter_mut().find(|c| c.name == column.name) {
                Some(existing) => *existing = staged,
                None => schema.columns.push(staged),
            }
            if let Some(error) =
                publish_catalog_generation_locked(&self.shared, &mut cs, &mut st, next)?
            {
                return Err(error);
            }
        }
        let fill = column.default_value()?;
        self.backfill_column(table, &column.name, &fill)?;
        if not_null {
            // Concurrent writers may have inserted an explicit NULL (or a row
            // below the backfill cursor) after the last batch. Re-check under
            // the commit mutex, which excludes further commits, and backfill
            // again while anything is left; NOT NULL is published only over
            // a table that satisfies it.
            let mut attempts = 0;
            let mut cs = loop {
                let cs = lock_commit_for_maintenance(&self.shared)?;
                let pending = {
                    let st = self.shared.state.read().unwrap();
                    Self::ids_needing_fill_in(&st, table, &column.name, 1, None)?
                };
                if pending.is_empty() {
                    break cs;
                }
                drop(cs);
                if fill.is_null() {
                    return Err(Error::SchemaViolation(format!(
                        "cannot add NOT NULL column '{}' to {table}: a row holds NULL and no default is declared",
                        column.name
                    )));
                }
                attempts += 1;
                if attempts > BACKFILL_RETRIES {
                    return Err(Error::Conflict(format!(
                        "ADD COLUMN {}.{} NOT NULL: concurrent writers kept inserting NULL rows; retry",
                        table, column.name
                    )));
                }
                self.backfill_column(table, &column.name, &fill)?;
            };
            let mut st = self.shared.state.write().unwrap();
            let mut next = st.catalog.clone();
            let schema = next
                .table_mut(table)
                .ok_or_else(|| Error::TableNotFound(table.into()))?;
            if let Some(existing) = schema.columns.iter_mut().find(|c| c.name == column.name) {
                existing.nullable = false;
            }
            if let Some(error) =
                publish_catalog_generation_locked(&self.shared, &mut cs, &mut st, next)?
            {
                return Err(error);
            }
        }
        Ok(())
    }

    /// Write `fill` into every record that predates the column or holds NULL
    /// in it, through ordinary commits so indexes and durability follow. Runs
    /// in bounded batches: memory stays flat whatever the size of the table.
    fn backfill_column(&self, table: &str, column: &str, fill: &Value) -> Result<()> {
        if fill.is_null() {
            return Ok(());
        }
        // Leave conservative room for the old/new record and every derived
        // index entry charged by `Txn::stage`; a single unusually large row
        // still receives the normal explicit `MemoryLimit` error.
        let batch_rows = (self.shared.opts.memory.index_delta_pool_bytes / 1024).clamp(1, 512);
        let mut patch = Record::new();
        patch.insert(column.to_owned(), fill.clone());
        let mut cursor: Option<String> = None;
        loop {
            let batch = self.ids_needing_fill(table, column, batch_rows, cursor.as_deref())?;
            let Some(last) = batch.last() else {
                return Ok(());
            };
            cursor = Some(last.clone());
            let mut attempts = 0;
            loop {
                let mut txn = self.begin();
                for id in &batch {
                    match txn.update(table, id, patch.clone()) {
                        Ok(()) => {}
                        // Deleted while the backfill was running: nothing to fill.
                        Err(Error::RecordNotFound { .. }) => {}
                        Err(e) => return Err(e),
                    }
                }
                match txn.commit() {
                    Ok(_) => break,
                    Err(Error::Conflict(_)) if attempts < BACKFILL_RETRIES => attempts += 1,
                    Err(e) => return Err(e),
                }
            }
        }
    }

    /// The next ids (in key order, after `cursor`) whose stored record has no
    /// value for `column`. Only the payload's field names and value tags are
    /// inspected, so nothing large is decoded.
    fn ids_needing_fill(
        &self,
        table: &str,
        column: &str,
        limit: usize,
        cursor: Option<&str>,
    ) -> Result<Vec<String>> {
        let st = self.shared.state.read().unwrap();
        Self::ids_needing_fill_in(&st, table, column, limit, cursor)
    }

    fn ids_needing_fill_in(
        st: &State,
        table: &str,
        column: &str,
        limit: usize,
        cursor: Option<&str>,
    ) -> Result<Vec<String>> {
        let mut out = Vec::new();
        let ordinal = st.catalog.table(table).and_then(|schema| {
            schema
                .columns
                .iter()
                .position(|candidate| candidate.name == column)
        });
        st.index.visit_table(table, cursor, |id, versions| {
            let Some(last) = versions.last() else {
                return Ok(true);
            };
            if last.is_tombstone() {
                return Ok(true);
            }
            let payload = payload_bytes(&st.readers, &last.kind)?.expect("put has payload");
            if encoded_column_needs_fill(&payload, column, ordinal)? {
                out.push(id.to_owned());
                if out.len() == limit {
                    return Ok(false);
                }
            }
            Ok(true)
        })?;
        Ok(out)
    }

    fn table_is_empty(&self, table: &str) -> bool {
        let st = self.shared.state.read().unwrap();
        let mut empty = true;
        let _ = st.index.visit_table(table, None, |_, versions| {
            if versions.last().is_some_and(|entry| !entry.is_tombstone()) {
                empty = false;
                return Ok(false);
            }
            Ok(true)
        });
        empty
    }

    /// After replaying a pending DDL record on open: drop what the published
    /// catalog no longer owns and rebuild every derived index from canonical
    /// data.
    fn finish_ddl_recovery(&self) -> Result<()> {
        let (mut cs, _memory) = lock_commit_with_maintenance_lease(&self.shared)?;
        // `apply_ddl` has already completed the idempotent data/catalog step.
        // Drain any batched backfill writes, then publish/remap their derived
        // deltas instead of materializing the complete primary directory.
        checkpoint_measured(&self.shared, &mut cs)?;
        // Every index the catalog declares must exist in memory before this
        // handle accepts writes: a missing unique index would otherwise be
        // skipped by commit validation instead of enforced.
        if !self.shared.state.read().unwrap().derived_indexes_complete() {
            rebuild_derived_indexes_after_rewrite(&self.shared, true)?;
        }
        let retained = self.shared.state.read().unwrap().index_delta_memory_bytes();
        self.shared.memory_governor.set_index_delta_bytes(retained);
        let catalog = self.shared.state.read().unwrap().catalog.clone();
        cleanup_orphan_sidx(&self.shared.dir, &catalog);
        cleanup_orphan_tidx(&self.shared.dir, &catalog);
        cleanup_orphan_vidx(&self.shared.dir, &catalog);
        Ok(())
    }

    /// BM25 full-text search over an indexed text column. Results are the
    /// latest committed records, best score first. `filter` applies equality
    /// constraints on other columns.
    ///
    /// The query understands `"phrases"`, `-exclusions` and `OR` (see
    /// [`Db::search_text_with`]); a query with none of them ranks documents
    /// that contain any of its words, exactly as before.
    pub fn search_text(
        &self,
        table: &str,
        column: &str,
        query: &str,
        top_k: usize,
        filter: Option<&Record>,
    ) -> Result<Vec<TextHit>> {
        self.search_text_columns(table, column, query, top_k, filter, None)
    }

    /// `search_text` decoding only `columns` of each hit.
    ///
    /// A hit used to carry the whole row, indexed text column included, which
    /// for a caller that ranks by relevance and then reads one field made the
    /// per-hit cost twelve times a point read's. `Some(&[])` returns the ids
    /// and scores alone.
    #[allow(clippy::too_many_arguments)]
    pub fn search_text_columns(
        &self,
        table: &str,
        column: &str,
        query: &str,
        top_k: usize,
        filter: Option<&Record>,
        columns: Option<&[String]>,
    ) -> Result<Vec<TextHit>> {
        let _slot = self.statement_slot()?;
        let _memory = self.acquire_query_memory_bytes(self.query_admission_medium_bytes())?;
        let args = TextSearchArgs {
            filter,
            columns,
            ..TextSearchArgs::default()
        };
        self.search_text_inner(table, column, query, top_k, &args)
    }

    /// Full-text search with every option: equality `filter`, range
    /// conditions (`ranges`, e.g. `started_at BETWEEN a AND b`), projected
    /// `columns`, `match_all` and a highlighted fragment per hit
    /// (`highlight`).
    ///
    /// Query syntax: `"words in a row"` is a phrase, `-word` or
    /// `-"a phrase"` excludes, `a OR b` accepts either (`OR` in capitals).
    /// Without `match_all`, documents matching any clause are ranked by
    /// BM25; with it, every clause (or `OR` group) must match, as in
    /// PostgreSQL's `websearch_to_tsquery`. A phrase is checked on the
    /// positions stored in the index when it was created with them,
    /// otherwise on the stored text of each candidate that would enter the
    /// top-k.
    pub fn search_text_with(
        &self,
        table: &str,
        column: &str,
        query: &str,
        top_k: usize,
        options: &TextSearchOptions,
    ) -> Result<Vec<TextHit>> {
        let _slot = self.statement_slot()?;
        let _memory = self.acquire_query_memory_bytes(self.query_admission_medium_bytes())?;
        let args = TextSearchArgs::from_options(options);
        self.search_text_inner(table, column, query, top_k, &args)
    }

    fn search_text_inner(
        &self,
        table: &str,
        column: &str,
        query: &str,
        top_k: usize,
        args: &TextSearchArgs<'_>,
    ) -> Result<Vec<TextHit>> {
        let TextSearchArgs {
            filter,
            ranges,
            columns,
            match_all,
            highlight,
        } = *args;
        if top_k == 0 {
            return Ok(Vec::new());
        }
        let candidate_cap = (self.shared.opts.memory.query_working_bytes / 64).max(1);
        if top_k > candidate_cap || query.len() > self.shared.opts.memory.query_working_bytes {
            return Err(Error::MemoryLimit(format!(
                "text search request exceeds its per-query budget (top_k capacity {candidate_cap})"
            )));
        }
        // Everything below comes from the read view: no state lock.
        let read_view = self.shared.state.view();
        let snapshot_version = read_view.version;
        let _snapshot_guard = Snapshot::register(&self.shared, snapshot_version);

        let schema: &TableSchema = read_view
            .schemas
            .get(table)
            .ok_or_else(|| Error::TableNotFound(table.into()))?;
        validate_search_filters(schema, filter, ranges)?;
        let text_key = (table.to_owned(), column.to_owned());
        let tidx = read_view
            .text
            .get(&text_key)
            .ok_or_else(|| {
                Error::InvalidArgument(format!(
                    "no text index on {table}.{column}; create one with create_text_index"
                ))
            })?
            .clone();
        // Copy the query's postings out with the text index's own lock and
        // rank them with no lock at all: BM25 over every posting of a common
        // term used to be one of the longest read sections, and every
        // committer waited behind it. The survivors are validated against a
        // snapshot of the table's directory taken now and decoded from the
        // segment handles taken with it. The directory is multi-version and
        // the registered snapshot keeps the segments alive.
        let directory = read_view
            .tables
            .get(table)
            .ok_or_else(|| Error::TableNotFound(table.into()))?;
        let all_readers = &read_view.readers;
        let blobs = self.shared.blobs.clone();
        let epoch = schema.epoch;
        let implicit_id = schema.has_implicit_id();
        let filter_projection = RowProjection::all(Some(schema));
        // The public list is owned for callers' convenience; the projection
        // wants slices, which costs one conversion per search, not per hit.
        let mut wanted: Option<Vec<&str>> =
            columns.map(|names| names.iter().map(String::as_str).collect());
        // A fragment needs the indexed text even when the caller did not ask
        // for it; it is read, used and dropped from the hit.
        let mut strip_text = false;
        if highlight.is_some() {
            if let Some(names) = wanted.as_mut() {
                if !names.contains(&column) {
                    names.push(column);
                    strip_text = true;
                }
            }
        }
        let projection = RowProjection::new(Some(schema), wanted.as_deref());
        let text_only = [column];
        let text_projection = RowProjection::new(Some(schema), Some(&text_only));
        // The state lock is never requested while the index is held.
        let index = tidx.read();
        let analyzer = index.spec.analyzer;
        let parsed = ParsedQuery::parse(query, analyzer, match_all)?;
        let collected = if parsed.plain {
            index.collect_query(query, TEXT_COLLECT_MAX_POSTINGS)?
        } else {
            None
        };

        drop(index);
        let mut key = Vec::new();
        let mut view = directory.view(table, &mut key);
        let check_row = filter.is_some() || !ranges.is_empty();
        // Visibility and filter check for one candidate against the snapshot.
        // The accepted version travels back with the answer: resolving it
        // again to decode the hit was a second full directory lookup for
        // every row returned.
        let mut accept = |id: &str| -> Result<Option<VKind>> {
            let Some(entry) = view
                .newest(id, u64::MAX)?
                .filter(|entry| entry.version > epoch && !entry.is_tombstone())
            else {
                return Ok(None);
            };
            if check_row {
                let rec =
                    read_record_kind_keep(&blobs, all_readers, &entry.kind, &filter_projection)?;
                if !row_passes_filters(id, &rec, filter, ranges) {
                    return Ok(None);
                }
            }
            Ok(Some(entry.kind))
        };
        let ranked: Vec<(String, f32, VKind)> = match collected {
            None if !parsed.plain => {
                // Operators: one streaming pass under the index lock, as the
                // fallback below. A phrase on an index without positions is
                // checked on the candidate's stored text, read from the same
                // snapshot.
                let mut text_key_buf = Vec::new();
                let mut text_view = directory.view(table, &mut text_key_buf);
                let mut doc_terms = |id: &str| -> Result<Option<Vec<(String, u32)>>> {
                    let Some(entry) = text_view
                        .newest(id, u64::MAX)?
                        .filter(|entry| entry.version > epoch && !entry.is_tombstone())
                    else {
                        return Ok(None);
                    };
                    let rec =
                        read_record_kind_keep(&blobs, all_readers, &entry.kind, &text_projection)?;
                    Ok(Some(match rec.get(column) {
                        Some(Value::Text(text)) => analyzer.positioned_terms(text),
                        _ => Vec::new(),
                    }))
                };
                let index = tidx.read();
                let mut kinds = HashMap::new();
                let ranked = index.search_query_top_k(&parsed, top_k, &mut doc_terms, |id| {
                    Ok(match accept(id)? {
                        Some(kind) => {
                            kinds.insert(id.to_owned(), kind);
                            true
                        }
                        None => false,
                    })
                })?;
                drop(index);
                ranked
                    .into_iter()
                    .map(|(id, score)| {
                        let kind = kinds.remove(&id).expect("ranked ids were accepted");
                        (id, score, kind)
                    })
                    .collect()
            }
            Some(collected) => {
                let mut candidates = collected.ranked();
                let mut ranked = Vec::with_capacity(top_k.min(candidates.len()));
                while ranked.len() < top_k {
                    let Some((id, score)) = candidates.next_best() else {
                        break;
                    };
                    if let Some(kind) = accept(id)? {
                        // Only the handful that survives is copied out of
                        // the query's arena.
                        ranked.push((id.to_owned(), score, kind));
                    }
                }
                ranked
            }
            None => {
                // A query whose postings would not fit the copy streams its
                // top-k under the index lock instead, validating as it goes.
                let index = tidx.read();
                let mut kinds = HashMap::new();
                let ranked = index.search_top_k(query, top_k, |id| {
                    Ok(match accept(id)? {
                        Some(kind) => {
                            kinds.insert(id.to_owned(), kind);
                            true
                        }
                        None => false,
                    })
                })?;
                drop(index);
                ranked
                    .into_iter()
                    .map(|(id, score)| {
                        let kind = kinds.remove(&id).expect("ranked ids were accepted");
                        (id, score, kind)
                    })
                    .collect()
            }
        };
        let highlight_terms = highlight.map(|_| parsed.highlight_terms());
        let mut hits = Vec::with_capacity(ranked.len());
        for (id, score, kind) in ranked {
            let mut record = read_record_kind_keep(&blobs, all_readers, &kind, &projection)?;
            let snippet = match (highlight, &highlight_terms) {
                (Some(options), Some(terms)) => {
                    let snippet = match record.get(column) {
                        Some(Value::Text(text)) => {
                            crate::text_query::highlight(analyzer, text, terms, options)
                        }
                        _ => String::new(),
                    };
                    if strip_text {
                        record.remove(column);
                    }
                    Some(snippet)
                }
                _ => None,
            };
            // Only a table that declares no id of its own surfaces the
            // physical key as `id`. Putting it on every hit overwrote the
            // declared column with a ULID, which is what hypothesis 41 fixed
            // in the three other read paths and missed here.
            if implicit_id {
                record.insert(ID_COLUMN, Value::Text(id.clone()));
            }
            hits.push(TextHit {
                id,
                score,
                record,
                snippet,
            });
        }
        Ok(hits)
    }

    /// Hybrid search: fuse BM25 text ranking and ANN vector ranking with
    /// Reciprocal Rank Fusion (RRF, k=60). At least one modality is
    /// required; both columns must be indexed.
    pub fn search_hybrid(&self, table: &str, query: &HybridQuery<'_>) -> Result<Vec<HybridHit>> {
        let _slot = self.statement_slot()?;
        let _memory = self.acquire_query_memory_bytes(self.query_admission_medium_bytes())?;
        if query.text.is_none() && query.vector.is_none() {
            return Err(Error::InvalidArgument(
                "hybrid search needs a text query, a vector, or both".into(),
            ));
        }
        if query.top_k == 0 {
            return Ok(Vec::new());
        }
        let candidate_cap = (self.shared.opts.memory.query_working_bytes / 128).max(1);
        if query.top_k > candidate_cap {
            return Err(Error::MemoryLimit(format!(
                "hybrid top_k={} exceeds its per-query capacity {candidate_cap}",
                query.top_k
            )));
        }
        let fetch_k = query.top_k.saturating_mul(4).max(50).min(candidate_cap);
        const RRF_K: f32 = 60.0;

        let mut fused: BTreeMap<String, (f32, Option<Record>)> = BTreeMap::new();
        if let Some((column, text)) = query.text {
            let args = TextSearchArgs {
                filter: query.filter.as_ref(),
                ranges: &query.ranges,
                match_all: query.match_all,
                ..TextSearchArgs::default()
            };
            let hits = self.search_text_inner(table, column, text, fetch_k, &args)?;
            for (rank, hit) in hits.into_iter().enumerate() {
                let entry = fused.entry(hit.id).or_insert((0.0, None));
                entry.0 += 1.0 / (RRF_K + rank as f32 + 1.0);
                entry.1.get_or_insert(hit.record);
            }
        }
        if let Some((column, vector)) = query.vector {
            let opts = VectorSearchOptions {
                ef_search: query.ef_search,
                filter: query.filter.clone(),
                ranges: query.ranges.clone(),
            };
            let hits = self.search_vector_inner(table, column, vector, fetch_k, &opts)?;
            for (rank, hit) in hits.into_iter().enumerate() {
                let entry = fused.entry(hit.id).or_insert((0.0, None));
                entry.0 += 1.0 / (RRF_K + rank as f32 + 1.0);
                entry.1.get_or_insert(hit.record);
            }
        }
        let mut out: Vec<HybridHit> = fused
            .into_iter()
            .map(|(id, (score, record))| HybridHit {
                id,
                score,
                record: record.expect("record captured from at least one modality"),
            })
            .collect();
        out.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
        out.truncate(query.top_k);
        Ok(out)
    }

    /// Approximate nearest-neighbour search over an indexed vector column.
    /// Results are the latest committed records, closest first (lower
    /// distance = closer). Deleted records never appear; with `Async`
    /// indexing, very recent vectors may not be searchable yet (see
    /// [`Db::wait_vector_indexing`]).
    pub fn search_vector(
        &self,
        table: &str,
        column: &str,
        query: &[f32],
        top_k: usize,
        opts: &VectorSearchOptions,
    ) -> Result<Vec<VectorHit>> {
        let _slot = self.statement_slot()?;
        let _memory = self.acquire_query_memory_bytes(self.query_admission_medium_bytes())?;
        self.search_vector_inner(table, column, query, top_k, opts)
    }

    fn search_vector_inner(
        &self,
        table: &str,
        column: &str,
        query: &[f32],
        top_k: usize,
        opts: &VectorSearchOptions,
    ) -> Result<Vec<VectorHit>> {
        if query.iter().any(|component| !component.is_finite()) {
            return Err(Error::InvalidArgument(
                "vector query components must be finite float32 values".into(),
            ));
        }
        if top_k == 0 {
            return Ok(Vec::new());
        }
        // Everything below comes from the read view: no state lock.
        let read_view = self.shared.state.view();
        let schema: &TableSchema = read_view
            .schemas
            .get(table)
            .ok_or_else(|| Error::TableNotFound(table.into()))?;
        let Some(col) = schema.column(column) else {
            return Err(Error::SchemaViolation(format!("unknown column '{column}'")));
        };
        if col.ty != ColumnType::Vector {
            return Err(Error::SchemaViolation(format!(
                "{table}.{column} is not a vector column"
            )));
        }
        if let Some(dim) = col.dim {
            if query.len() != dim {
                return Err(Error::InvalidArgument(format!(
                    "query has dimension {}, column expects {dim}",
                    query.len()
                )));
            }
        }
        validate_search_filters(schema, opts.filter.as_ref(), &opts.ranges)?;
        let vcell = read_view
            .vector
            .get(&(table.to_owned(), column.to_owned()))
            .ok_or_else(|| {
                Error::InvalidArgument(format!(
                    "no vector index on {table}.{column}; create one with create_vector_index"
                ))
            })?
            .clone();

        // Candidate ids, distance heaps and the visited set are private query
        // memory. Metadata filtering may require over-fetching, but it must
        // stop at the admitted query reservation instead of escalating to the
        // complete index.
        const ESTIMATED_VECTOR_CANDIDATE_BYTES: usize = 128;
        let candidate_cap =
            (self.shared.opts.memory.query_working_bytes / ESTIMATED_VECTOR_CANDIDATE_BYTES).max(1);
        if top_k > candidate_cap {
            return Err(Error::MemoryLimit(format!(
                "vector top_k={top_k} exceeds the per-query candidate capacity {candidate_cap}"
            )));
        }
        let requested_ef = opts
            .ef_search
            .unwrap_or_else(|| top_k.saturating_mul(2).max(64));
        // Larger memory defaults reduced the number of independently searched
        // HNSW generations and silently cut aggregate graph exploration at the
        // same public ef_search. Calibrate the internal beam so the public
        // quality curve remains at least as strong as the historical default,
        // while keeping construction cost and persisted graph size unchanged.
        let ef_base = requested_ef.saturating_mul(2).min(candidate_cap);
        // The graph walk runs under the vector index's own lock, and the
        // candidates are checked against a snapshot of the table's directory
        // taken with it: a commit that does not change this index no longer
        // waits for a search in progress. Decoding runs with no lock; an
        // escalation walks the graph again under a fresh hold, and a row
        // indexed after the snapshot is skipped, as a row committed after
        // the search began would be. The registered snapshot keeps the
        // segments alive.
        let directory = read_view
            .tables
            .get(table)
            .ok_or_else(|| Error::TableNotFound(table.into()))?;
        let all_readers = &read_view.readers;
        let blobs = self.shared.blobs.clone();
        let epoch = schema.epoch;
        let projection = RowProjection::all(Some(schema));
        // As in `search_text_inner`: the physical key is surfaced as `id`
        // only for a table that declares none of its own.
        let implicit_id = schema.has_implicit_id();
        let _snapshot_guard = Snapshot::register(&self.shared, read_view.version);
        // The state lock is never requested while the index is held.
        let vidx = vcell.read();

        if vidx.live_len() == 0 {
            return Ok(Vec::new());
        }
        // Over-fetch to survive tombstones and metadata filtering, escalating
        // until enough hits pass or every backend label has been considered.
        let total = vidx.total_len();
        let search_limit = total.min(candidate_cap);
        let mut fetch = top_k.saturating_mul(4).max(32).min(search_limit);
        let mut raw = vidx.search_raw(query, fetch, ef_base.max(fetch));
        drop(vidx);
        let mut key = Vec::new();
        let mut view = directory.view(table, &mut key);
        loop {
            // A selective filter escalates to near-complete walks of every
            // run, each candidate decoded: honour the statement deadline.
            crate::query_control::check_current()?;
            let mut hits: Vec<VectorHit> = Vec::with_capacity(top_k);
            for (id, distance) in raw {
                let Some(entry) = view
                    .newest(&id, u64::MAX)?
                    .filter(|entry| entry.version > epoch && !entry.is_tombstone())
                else {
                    continue;
                };
                let mut rec = read_record_kind_keep(&blobs, all_readers, &entry.kind, &projection)?;
                if !row_passes_filters(&id, &rec, opts.filter.as_ref(), &opts.ranges) {
                    continue;
                }
                if implicit_id {
                    rec.insert(ID_COLUMN, Value::Text(id.clone()));
                }
                hits.push(VectorHit {
                    id,
                    distance,
                    record: rec,
                });
                if hits.len() == top_k {
                    break;
                }
            }
            if hits.len() >= top_k || fetch >= search_limit {
                return Ok(hits);
            }
            fetch = fetch.saturating_mul(4).min(search_limit);
            raw = vcell.read().search_raw(query, fetch, ef_base.max(fetch));
        }
    }

    /// Vectors committed in `Async` mode that are not yet searchable.
    pub fn vector_indexing_backlog(&self) -> u64 {
        self.shared.vector_backlog.load(AtomicOrdering::SeqCst)
    }

    /// Block until every async-committed vector is searchable.
    pub fn wait_vector_indexing(&self) -> Result<()> {
        wait_vector_indexing_shared(&self.shared)
    }

    /// What a tolerant open had to skip. A writable open refuses damaged
    /// canonical files, so this is only ever non-empty for a read-only handle
    /// whose exposed state is a prefix of the committed one: check it before
    /// treating an `--read-only` export as a complete copy.
    pub fn recovery_warnings(&self) -> Vec<String> {
        self.shared.recovery_warnings.lock_unpoisoned().clone()
    }

    pub fn tables(&self) -> Vec<String> {
        let st = self.shared.state.read().unwrap();
        st.catalog.tables.iter().map(|t| t.name.clone()).collect()
    }

    /// The schema of a table, if it exists.
    pub fn table_schema(&self, table: &str) -> Option<Arc<TableSchema>> {
        self.shared
            .published_schemas
            .read_unpoisoned()
            .get(table)
            .cloned()
    }

    /// Execute one SQL statement from the deliberately small V1 dialect.
    ///
    /// SELECT reads the latest committed state (read committed); for
    /// snapshot-consistent reads use [`Db::scan_at`]/[`Db::get_at`].
    /// UPDATE/DELETE apply their write set through a transaction, retrying a
    /// bounded number of times on optimistic conflict. Multi-row INSERTs are
    /// a single atomic commit.
    /// Take one of the bounded execution slots (None when unbounded).
    pub(crate) fn statement_slot(&self) -> Result<Option<StatementSlot<'_>>> {
        self.shared.statement_slots.acquire()
    }

    /// The memory envelope, without cloning every option.
    pub(crate) fn shared_total_memory_bytes(&self) -> usize {
        self.shared.opts.memory.total_memory_bytes
    }

    pub fn query(&self, sql: &str) -> Result<crate::sql::QueryOutput> {
        // Query memory and an execution slot are taken by the executor once
        // the statement is parsed (see `sql::admit_statement`).
        crate::sql::execute(self, sql)
    }

    /// Execute SQL with positional `?` or `%s` placeholders. Values remain
    /// typed and are bound after parsing; they are never interpolated into the
    /// SQL string.
    pub fn query_params(&self, sql: &str, params: &[Value]) -> Result<crate::sql::QueryOutput> {
        crate::sql::execute_positional(self, sql, params)
    }

    /// Execute SQL with DB-API-style `%(name)s` placeholders.
    pub fn query_named_params(
        &self,
        sql: &str,
        params: &Record,
    ) -> Result<crate::sql::QueryOutput> {
        crate::sql::execute_named(self, sql, params)
    }

    pub(crate) fn query_params_bounded(
        &self,
        sql: &str,
        params: &[Value],
        max_rows: usize,
    ) -> Result<crate::sql::QueryOutput> {
        crate::sql::execute_positional_bounded(self, sql, params, max_rows)
    }

    pub(crate) fn query_named_params_bounded(
        &self,
        sql: &str,
        params: &Record,
        max_rows: usize,
    ) -> Result<crate::sql::QueryOutput> {
        crate::sql::execute_named_bounded(self, sql, params, max_rows)
    }

    /// Stream a snapshot-consistent single-table SELECT without materializing
    /// the complete result. WHERE, projection, OFFSET and LIMIT are supported;
    /// blocking operators currently use [`Db::query`] and its spill path.
    pub fn query_cursor<'db>(&'db self, sql: &str) -> Result<crate::sql::QueryCursor<'db>> {
        crate::sql::execute_cursor(self, sql)
    }

    /// Streaming SELECT with positional parameters.
    pub fn query_cursor_params<'db>(
        &'db self,
        sql: &str,
        params: &[Value],
    ) -> Result<crate::sql::QueryCursor<'db>> {
        crate::sql::execute_cursor_positional(self, sql, params)
    }

    /// Streaming SELECT with named parameters.
    pub fn query_cursor_named_params<'db>(
        &'db self,
        sql: &str,
        params: &Record,
    ) -> Result<crate::sql::QueryCursor<'db>> {
        crate::sql::execute_cursor_named(self, sql, params)
    }

    // --- transactions --------------------------------------------------------

    /// Begin a transaction reading from a stable snapshot of the current
    /// committed state. Multiple transactions stage writes in parallel; they
    /// only meet at commit.
    pub fn begin(&self) -> Txn {
        Txn {
            shared: self.shared.clone(),
            snapshot: self.snapshot(),
            started_at: Instant::now(),
            staged: Vec::new(),
            staged_bytes: 0,
            statement_savepoint: None,
            observed: Mutex::new(ObservedRows::default()),
        }
    }

    /// Take a stable read position at the current committed version.
    pub fn snapshot(&self) -> Snapshot {
        // Registered without the state lock, so a snapshot never waits behind
        // a queued writer. Compaction reads the committed version and then the
        // registry while holding the commit lock, so a version that is still
        // the published one after its registration is either in the registry
        // compaction read or equal to the committed version it kept. When a
        // commit published in between, retry at the newer version.
        let shared = &self.shared;
        let mut version = shared.published_version.load(AtomicOrdering::Acquire);
        loop {
            let snapshot = Snapshot::register(shared, version);
            let current = shared.published_version.load(AtomicOrdering::Acquire);
            if current == version {
                return snapshot;
            }
            version = current;
        }
    }

    pub(crate) fn snapshot_with_identities(&self) -> (Snapshot, BTreeMap<String, i64>) {
        let state = self.shared.state.read().unwrap();
        let version = state.committed_version;
        (
            Snapshot::register(&self.shared, version),
            identity_manifest(&state),
        )
    }

    pub(crate) fn secondary_contains_key(
        &self,
        table: &str,
        def: &IndexDef,
        key: &[u8],
        id: &str,
    ) -> Result<bool> {
        let state = self.shared.state.read().unwrap();
        match state.secondary.get(&secondary_index_key(table, def)) {
            Some(index) => index.contains_pair(key, id),
            None => Ok(false),
        }
    }

    pub(crate) fn primary_version(&self, table: &str, id: &str) -> Result<Option<u64>> {
        Ok(self
            .shared
            .state
            .read()
            .unwrap()
            .latest_owned(table, id)?
            .filter(|entry| !entry.is_tombstone())
            .map(|entry| entry.version))
    }

    pub(crate) fn visit_secondary_entries(
        &self,
        mut visit: impl FnMut(&str, &IndexDef, &[u8], &str) -> Result<()>,
    ) -> Result<()> {
        let state = self.shared.state.read().unwrap();
        for ((table, index_id), index) in &state.secondary {
            let schema = state.catalog.table(table).ok_or_else(|| {
                Error::Corrupt(format!("secondary index has unknown table {table}"))
            })?;
            let def = schema
                .indexes
                .iter()
                .find(|def| secondary_index_id(def.columns()) == *index_id)
                .ok_or_else(|| {
                    Error::Corrupt(format!(
                        "secondary index {table}.{index_id} is absent from catalog"
                    ))
                })?;
            for run in index.runs.iter() {
                run.index.scan(|pair, _| {
                    if pair == SECONDARY_FORMAT_KEY {
                        return Ok(());
                    }
                    let (key, id) = secondary_pair_parts(pair)?;
                    if index.contains_pair(key, id)? {
                        visit(table, def, key, id)?;
                    }
                    Ok(())
                })?;
            }
            for map in std::iter::once(&index.delta)
                .chain(index.frozen.as_ref().map(|frozen| &frozen.delta))
            {
                for (key, ids) in map {
                    for id in ids.iter() {
                        if index.contains_pair(key, id)? {
                            visit(table, def, key, id)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Install copy constraints only after every batch is present. The target
    /// is private until its final rename; invalid copies are never published.
    pub(crate) fn restore_foreign_keys(&self, schemas: &[TableSchema]) -> Result<()> {
        let _ddl = self.acquire_ddl_guard();
        let mut catalog = self.shared.state.read().unwrap().catalog.clone();
        for schema in schemas {
            let target = catalog
                .tables
                .iter_mut()
                .find(|table| table.name == schema.name)
                .ok_or_else(|| Error::TableNotFound(schema.name.clone()))?;
            target.foreign_keys = schema.foreign_keys.clone();
        }
        catalog.validate()?;
        let snapshot = self.snapshot();
        for schema in &catalog.tables {
            if schema.foreign_keys.is_empty() {
                continue;
            }
            let mut cursor = None;
            loop {
                let rows = self.scan_batch_at(&snapshot, &schema.name, cursor.as_deref(), 256)?;
                if rows.is_empty() {
                    break;
                }
                for (id, record) in &rows {
                    for foreign_key in &schema.foreign_keys {
                        let value = record.get(&foreign_key.column).unwrap_or(&Value::Null);
                        if value.is_null() {
                            continue;
                        }
                        let target = catalog
                            .table(&foreign_key.referenced_table)
                            .expect("validated catalog");
                        let exists = if target.has_implicit_id()
                            && foreign_key.referenced_column == ID_COLUMN
                        {
                            match value {
                                Value::Text(id) => self.get(&target.name, id)?.is_some(),
                                _ => false,
                            }
                        } else {
                            !self
                                .find_eq_batch(
                                    &foreign_key.referenced_table,
                                    &foreign_key.referenced_column,
                                    value,
                                    None,
                                    1,
                                )?
                                .is_empty()
                        };
                        if !exists {
                            return Err(Error::SchemaViolation(format!(
                                "copy contains orphan {}.{} at physical id {id}",
                                schema.name, foreign_key.column
                            )));
                        }
                    }
                }
                cursor = rows.last().map(|(id, _)| id.clone());
            }
        }
        let mut commit = lock_commit_for_maintenance(&self.shared)?;
        let mut state = self.shared.state.write().unwrap();
        if let Some(error) =
            publish_catalog_generation_locked(&self.shared, &mut commit, &mut state, catalog)?
        {
            return Err(error);
        }
        Ok(())
    }

    /// Declare the text and vector indexes of a private copy target that was
    /// loaded without them. Nothing builds them here: the first writable open
    /// does. It must be the last write to the target, whose open handle does
    /// not hold the indexes its catalog now names.
    pub(crate) fn declare_search_indexes(&self, schemas: &[TableSchema]) -> Result<()> {
        let _ddl = self.acquire_ddl_guard();
        let mut catalog = self.shared.state.read().unwrap().catalog.clone();
        for schema in schemas {
            let target = catalog
                .tables
                .iter_mut()
                .find(|table| table.name == schema.name)
                .ok_or_else(|| Error::TableNotFound(schema.name.clone()))?;
            target.vector_indexes = schema.vector_indexes.clone();
            target.text_indexes = schema.text_indexes.clone();
        }
        catalog.validate()?;
        let mut commit = lock_commit_for_maintenance(&self.shared)?;
        let mut state = self.shared.state.write().unwrap();
        match publish_catalog_generation_locked(&self.shared, &mut commit, &mut state, catalog)? {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Persist recovered sequence metadata even when there are no live rows
    /// and checkpoint has nothing to flush. Used only on private copy targets.
    pub(crate) fn restore_identity_high_water(
        &self,
        recovered: &BTreeMap<String, i64>,
    ) -> Result<()> {
        if self.shared.opts.read_only {
            return Err(Error::ReadOnly);
        }
        let _ddl = self.acquire_ddl_guard();
        let _commit = lock_commit_for_maintenance(&self.shared)?;
        let mut state = self.shared.state.write().unwrap();
        let (mut manifest, _) = Manifest::load(&self.shared.dir)?;
        for (table, value) in recovered {
            if *value < 0
                || !state
                    .catalog
                    .table(table)
                    .is_some_and(|schema| schema.columns.iter().any(|column| column.identity))
            {
                return Err(Error::Corrupt(format!(
                    "invalid recovered identity sequence for '{table}'"
                )));
            }
            let high = manifest
                .identity_high_water
                .entry(table.clone())
                .or_default();
            *high = (*high).max(*value).max(
                state
                    .identity_high_water
                    .get(table)
                    .map_or(0, |high| high.load(AtomicOrdering::Relaxed)),
            );
        }
        let outcome = manifest.publish(&self.shared.dir)?;
        for (table, value) in manifest.identity_high_water {
            Arc::make_mut(&mut state.identity_high_water)
                .entry(table)
                .or_default()
                .fetch_max(value, AtomicOrdering::Relaxed);
        }
        if let Some(error) =
            publication_sync_error(&self.shared, "recovered identities manifest", outcome)
        {
            return Err(error);
        }
        Ok(())
    }

    // --- auto-commit convenience ops ----------------------------------------
    // Each wraps a single-op transaction and retries a bounded number of
    // times on optimistic conflict.

    pub fn insert(&self, table: &str, record: Record) -> Result<String> {
        let mut last_err = None;
        for _ in 0..3 {
            let mut txn = self.begin();
            let id = txn.insert(table, record.clone())?;
            match txn.commit() {
                Ok(_) => return Ok(id),
                Err(Error::Conflict(m)) => last_err = Some(Error::Conflict(m)),
                Err(e) => return Err(e),
            }
        }
        Err(last_err.expect("loop ran"))
    }

    /// Stream a strictly primary-key-ordered append directly into one
    /// canonical segment and one immutable primary run.
    ///
    /// This is the bounded-memory path for initial imports. Every record must
    /// carry an explicit text `id`; ids must be strictly increasing and above
    /// the table's existing high watermark. The complete input becomes
    /// visible atomically at one commit version. Build secondary, text or
    /// vector indexes after loading; a table with existing derived indexes is
    /// rejected so their queryable state can never lag canonical data.
    pub fn bulk_insert_sorted<I>(&self, table: &str, records: I) -> Result<usize>
    where
        I: IntoIterator<Item = Record>,
    {
        if self.shared.opts.read_only {
            return Err(Error::ReadOnly);
        }
        let (mut cs, _memory) = lock_commit_with_maintenance_lease(&self.shared)?;

        // Start from an empty mutable generation. This preserves earlier WAL
        // commits before the direct-manifest publication below.
        checkpoint_measured(&self.shared, &mut cs)?;
        let mut records = records.into_iter().peekable();

        let (
            schema,
            committed_version,
            next_segment_id,
            old_segments,
            old_generation,
            old_run_metas,
            first_run,
            existing_high,
        ) = {
            let st = self.shared.state.read().unwrap();
            let schema = st
                .catalog
                .table(table)
                .ok_or_else(|| Error::TableNotFound(table.into()))?
                .clone();
            if !schema.indexes.is_empty()
                || !schema.text_indexes.is_empty()
                || !schema.vector_indexes.is_empty()
            {
                return Err(Error::InvalidArgument(format!(
                    "bulk_insert_sorted requires {table} to have no derived indexes; create them after the load"
                )));
            }
            (
                schema,
                st.committed_version,
                st.next_segment_id,
                st.segments.clone(),
                st.index.generation,
                st.index.run_metas(),
                st.index.runs.is_empty(),
                st.table_high_ids.get(table).cloned(),
            )
        };
        if records.peek().is_none() {
            return Ok(0);
        }

        let version = committed_version.saturating_add(1);
        let segment_name = segment_file_name(next_segment_id);
        let segment_path = self.shared.dir.join(SEGMENTS_DIR).join(&segment_name);
        let segment_tmp = self
            .shared
            .dir
            .join(SEGMENTS_DIR)
            .join(format!("{segment_name}.bulk.tmp"));
        let run_file = if first_run {
            "primary.pidx".to_owned()
        } else {
            format!("primary-L0-{}.pidx.run", Ulid::new())
        };
        let run_level = if first_run { PRIMARY_BASE_LEVEL } else { 0 };
        let run_path = self.shared.dir.join(INDEXES_DIR).join(&run_file);
        let run_tmp = run_path.with_extension("bulk.tmp");

        let load_result = (|| -> Result<(usize, u64, String, PagedIndex)> {
            let segment_file = File::create(&segment_tmp)?;
            let mut segment = BufWriter::with_capacity(
                self.shared
                    .opts
                    .memory
                    .maintenance_pool_bytes
                    .clamp(1, 1024 * 1024),
                segment_file,
            );
            let mut primary = PagedWriter::create(&run_tmp, 0, None)?;
            let mut blob_sink =
                BlobSink::new(&self.shared.dir, self.shared.opts.external_blob_threshold);
            let mut previous_id = existing_high;
            let mut segment_entry = Vec::new();
            let mut primary_key_buf = Vec::new();
            let mut primary_value = Vec::with_capacity(25);
            let mut position = 0u64;
            let mut rows = 0usize;

            for record in records {
                let id = match record.get(ID_COLUMN) {
                    Some(Value::Text(id)) if !id.is_empty() => id.clone(),
                    Some(Value::Text(_)) => {
                        return Err(Error::InvalidArgument("id must not be empty".into()))
                    }
                    Some(_) => {
                        return Err(Error::SchemaViolation(
                            "bulk_insert_sorted requires a text id".into(),
                        ))
                    }
                    None => {
                        return Err(Error::InvalidArgument(
                            "bulk_insert_sorted requires an explicit id".into(),
                        ))
                    }
                };
                validate_short_string("record id", &id)?;
                if previous_id
                    .as_deref()
                    .is_some_and(|previous| id.as_str() <= previous)
                {
                    return Err(Error::InvalidArgument(format!(
                        "bulk_insert_sorted ids must be strictly increasing and above existing ids: '{id}' follows '{}'; no rows were published",
                        previous_id.as_deref().unwrap_or("")
                    )));
                }
                let normalized = normalize_record(&schema, record)?;
                let payload = encode_record_ordered(&schema, &normalized, Some(&mut blob_sink))?;
                let payload_len = u32::try_from(payload.len()).map_err(|_| {
                    Error::InvalidArgument("bulk record payload exceeds 4 GiB".into())
                })?;
                let payload_rel =
                    encode_entry_into(&mut segment_entry, version, table, &id, Some(&payload))?;
                encode_primary_key_into(table, &id, &mut primary_key_buf);
                encode_primary_entry_into(
                    &VersionEntry {
                        version,
                        kind: VKind::SegPut {
                            segment: next_segment_id,
                            payload_offset: position + payload_rel,
                            payload_len,
                        },
                    },
                    &mut primary_value,
                )?;
                primary.add(&primary_key_buf, &primary_value)?;
                segment.write_all(&segment_entry)?;
                position = position.saturating_add(segment_entry.len() as u64);
                previous_id = Some(id);
                rows = rows.saturating_add(1);
            }
            segment.flush()?;
            let segment_file = segment
                .into_inner()
                .map_err(|error| Error::Io(error.into_error()))?;
            crate::durable::sync_all(&segment_file)?;
            blob_sink.publish()?;

            let mut new_segments = old_segments.clone();
            new_segments.push(SegmentMeta {
                id: next_segment_id,
                len: position,
            });
            let generation = primary_generation(version, &new_segments, &{
                let st = self.shared.state.read().unwrap();
                st.catalog.clone()
            });
            primary.set_dump_version(generation);
            primary.finish()?;
            fs::rename(&segment_tmp, &segment_path)?;
            fs::rename(&run_tmp, &run_path)?;
            fsync_dir(&self.shared.dir.join(SEGMENTS_DIR))?;
            fsync_dir(&self.shared.dir.join(INDEXES_DIR))?;
            let index = PagedIndex::open(&run_path)?;
            Ok((
                rows,
                generation,
                previous_id.expect("non-empty bulk load has a final id"),
                index,
            ))
        })();

        let (rows, generation, final_id, index) = match load_result {
            Ok(result) => result,
            Err(error) => {
                let _ = fs::remove_file(&segment_tmp);
                let _ = fs::remove_file(&run_tmp);
                let _ = fs::remove_file(&segment_path);
                let _ = fs::remove_file(&run_path);
                return Err(error);
            }
        };
        let (segment_bytes, run_bytes, segment_reader) = match (|| -> Result<(u64, u64, File)> {
            Ok((
                fs::metadata(&segment_path)?.len(),
                fs::metadata(&run_path)?.len(),
                File::open(&segment_path)?,
            ))
        })() {
            Ok(files) => files,
            Err(error) => {
                let _ = fs::remove_file(&segment_path);
                let _ = fs::remove_file(&run_path);
                return Err(error);
            }
        };
        let run_meta = PrimaryRunMeta {
            file: run_file,
            level: run_level,
            bytes: run_bytes,
            generation,
        };
        let mut new_run_metas = old_run_metas.clone();
        new_run_metas.push(run_meta.clone());
        let indexes_dir = self.shared.dir.join(INDEXES_DIR);
        if let Err(error) = PrimaryRunManifest::new(generation, new_run_metas).publish(&indexes_dir)
        {
            let _ = fs::remove_file(&segment_path);
            let _ = fs::remove_file(&run_path);
            return Err(error);
        }
        let mut new_segments = old_segments;
        new_segments.push(SegmentMeta {
            id: next_segment_id,
            len: segment_bytes,
        });
        let (identity_high_water, last_compaction_version) = {
            let st = self.shared.state.read().unwrap();
            (identity_manifest(&st), st.last_compaction_version)
        };
        let manifest_outcome = match (Manifest {
            format_version: FORMAT_VERSION,
            committed_version: version,
            segments: new_segments.clone(),
            wal_id: cs.wal().id,
            required_wal_id: cs.wal().id,
            identity_high_water,
            catalog: Some(self.shared.state.read().unwrap().catalog.clone()),
            last_compaction_version,
        })
        .publish(&self.shared.dir)
        {
            Ok(outcome) => outcome,
            Err(error) => {
                let _ =
                    PrimaryRunManifest::new(old_generation, old_run_metas).publish(&indexes_dir);
                let _ = fs::remove_file(&segment_path);
                let _ = fs::remove_file(&run_path);
                return Err(error);
            }
        };

        let final_ulid = Ulid::from_string(&final_id).ok();
        {
            let mut st = self.shared.state.write().unwrap();
            st.committed_version = version;
            self.shared
                .published_version
                .store(version, AtomicOrdering::Release);
            st.change_log.note_unlogged(version);
            st.segments = new_segments;
            Arc::make_mut(&mut st.readers).insert(
                next_segment_id,
                Arc::new(SegmentReader::new(segment_reader)),
            );
            st.next_segment_id = next_segment_id.saturating_add(1);
            st.index.generation = generation;
            Arc::make_mut(&mut st.index.runs).push(PrimaryRun {
                meta: run_meta,
                index: Arc::new(index),
            });
            st.table_high_ids.insert(table.to_owned(), final_id);
        }
        if let Some(final_ulid) = final_ulid {
            let mut previous = self.shared.last_generated_id.lock_unpoisoned();
            *previous = (*previous).max(final_ulid);
        }
        let publication_error =
            publication_sync_error(&self.shared, "bulk insert manifest", manifest_outcome);
        self.shared
            .primary_checkpoint_bytes_written
            .fetch_add(run_bytes, AtomicOrdering::Relaxed);
        cleanup_primary_run_orphans(&self.shared.dir);
        maybe_schedule_primary_compaction(&self.shared);
        if publication_error.is_none() {
            cleanup_orphans(
                &self.shared.dir,
                &Manifest {
                    format_version: FORMAT_VERSION,
                    committed_version: version,
                    segments: self.shared.state.read().unwrap().segments.clone(),
                    wal_id: cs.wal().id,
                    required_wal_id: cs.wal().id,
                    identity_high_water: identity_manifest(&self.shared.state.read().unwrap()),
                    catalog: Some(self.shared.state.read().unwrap().catalog.clone()),
                    last_compaction_version,
                },
            )?;
        }
        publication_error.map_or(Ok(rows), Err)
    }

    pub fn update(&self, table: &str, id: &str, patch: Record) -> Result<()> {
        let mut last_err = None;
        for _ in 0..3 {
            let mut txn = self.begin();
            txn.update(table, id, patch.clone())?;
            match txn.commit() {
                Ok(_) => return Ok(()),
                Err(Error::Conflict(m)) => last_err = Some(Error::Conflict(m)),
                Err(e) => return Err(e),
            }
        }
        Err(last_err.expect("loop ran"))
    }

    pub fn delete(&self, table: &str, id: &str) -> Result<bool> {
        let mut last_err = None;
        for _ in 0..3 {
            let mut txn = self.begin();
            let deleted = txn.delete(table, id)?;
            if !deleted {
                return Ok(false);
            }
            match txn.commit() {
                Ok(_) => return Ok(true),
                Err(Error::Conflict(m)) => last_err = Some(Error::Conflict(m)),
                Err(e) => return Err(e),
            }
        }
        Err(last_err.expect("loop ran"))
    }

    // --- reads ---------------------------------------------------------------

    /// Latest committed version of a record, or `None` if absent or deleted.
    pub fn get(&self, table: &str, id: &str) -> Result<Option<Record>> {
        // A point lookup has no query operator or candidate buffer: its only
        // material allocation is the Record returned to the caller, which is
        // explicitly outside the working-set budget. Reserving a full
        // query_working_bytes slot here needlessly capped default concurrency
        // at four readers.
        self.get_unbudgeted(table, id)
    }

    pub(crate) fn get_unbudgeted(&self, table: &str, id: &str) -> Result<Option<Record>> {
        shared_get_at(&self.shared, table, id, u64::MAX)
    }

    /// Read a record as of a snapshot.
    pub fn get_at(&self, snapshot: &Snapshot, table: &str, id: &str) -> Result<Option<Record>> {
        self.get_at_unbudgeted(snapshot, table, id)
    }

    pub(crate) fn get_at_unbudgeted(
        &self,
        snapshot: &Snapshot,
        table: &str,
        id: &str,
    ) -> Result<Option<Record>> {
        self.validate_snapshot_owner(snapshot)?;
        shared_get_at(&self.shared, table, id, snapshot.version)
    }

    /// `get_at_unbudgeted` decoding only the columns in `keep`.
    pub(crate) fn get_at_keep_unbudgeted(
        &self,
        snapshot: &Snapshot,
        table: &str,
        id: &str,
        keep: Option<&[&str]>,
    ) -> Result<Option<Record>> {
        self.validate_snapshot_owner(snapshot)?;
        shared_get_at_keep(&self.shared, table, id, snapshot.version, keep)
    }

    /// All visible records of a table, ordered by id.
    pub fn scan(&self, table: &str) -> Result<Vec<(String, Record)>> {
        let _memory = self.acquire_query_memory()?;
        self.scan_unbudgeted(table)
    }

    pub(crate) fn scan_unbudgeted(&self, table: &str) -> Result<Vec<(String, Record)>> {
        let snapshot = self.snapshot();
        shared_scan_at(&self.shared, table, snapshot.version)
    }

    /// At most `limit` visible records, ordered by id and strictly after
    /// `after_id`. This is the bounded primitive used by streaming SQL scans.
    /// Passing `None` starts at the beginning of the table.
    pub fn scan_batch(
        &self,
        table: &str,
        after_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, Record)>> {
        let _memory = self.acquire_query_memory()?;
        let snapshot = self.snapshot();
        shared_scan_batch_at(&self.shared, table, snapshot.version, after_id, limit)
    }

    /// All records of a table as of a snapshot, ordered by id.
    pub fn scan_at(&self, snapshot: &Snapshot, table: &str) -> Result<Vec<(String, Record)>> {
        let _memory = self.acquire_query_memory()?;
        self.validate_snapshot_owner(snapshot)?;
        shared_scan_at(&self.shared, table, snapshot.version)
    }

    /// Snapshot-consistent bounded scan. Repeated calls with the same snapshot
    /// and the last returned id form a stable cursor without retaining all rows.
    pub fn scan_batch_at(
        &self,
        snapshot: &Snapshot,
        table: &str,
        after_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, Record)>> {
        let _memory = self.acquire_query_memory()?;
        self.scan_batch_at_unbudgeted(snapshot, table, after_id, limit)
    }

    /// Snapshot scan bounded by both row count and estimated decoded bytes.
    /// A row too large for the requested budget returns MemoryLimit; callers
    /// can retry from the same exclusive physical key with a larger budget.
    pub fn scan_batch_at_bytes(
        &self,
        snapshot: &Snapshot,
        table: &str,
        after_id: Option<&str>,
        limit: usize,
        max_bytes: usize,
    ) -> Result<Vec<(String, Record)>> {
        let _memory = self.acquire_query_memory()?;
        self.scan_batch_at_bytes_unbudgeted(snapshot, table, after_id, limit, max_bytes)
    }

    pub(crate) fn scan_batch_at_bytes_unbudgeted(
        &self,
        snapshot: &Snapshot,
        table: &str,
        after_id: Option<&str>,
        limit: usize,
        max_bytes: usize,
    ) -> Result<Vec<(String, Record)>> {
        self.validate_snapshot_owner(snapshot)?;
        if max_bytes == 0 || max_bytes > self.shared.opts.memory.query_working_bytes {
            return Err(Error::InvalidArgument(
                "scan byte budget must be positive and fit query_working_bytes".into(),
            ));
        }
        shared_scan_batch_at_bytes(
            &self.shared,
            table,
            snapshot.version,
            after_id,
            limit,
            Some(max_bytes),
        )
    }

    /// `scan_batch_at_bytes_unbudgeted` decoding only the columns in `keep`.
    pub(crate) fn scan_batch_at_bytes_keep_unbudgeted(
        &self,
        snapshot: &Snapshot,
        table: &str,
        after_id: Option<&str>,
        limit: usize,
        max_bytes: usize,
        keep: Option<&[&str]>,
    ) -> Result<ScanBatch> {
        self.validate_snapshot_owner(snapshot)?;
        if max_bytes == 0 || max_bytes > self.shared.opts.memory.query_working_bytes {
            return Err(Error::InvalidArgument(
                "scan byte budget must be positive and fit query_working_bytes".into(),
            ));
        }
        reads::shared_scan_batch(
            &self.shared,
            table,
            snapshot.version,
            after_id,
            limit,
            Some(max_bytes),
            None,
            keep,
            false,
        )
    }

    pub(crate) fn scan_batch_at_unbudgeted(
        &self,
        snapshot: &Snapshot,
        table: &str,
        after_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, Record)>> {
        self.validate_snapshot_owner(snapshot)?;
        shared_scan_batch_at(&self.shared, table, snapshot.version, after_id, limit)
    }

    /// `scan_batch_at_unbudgeted` with a pushed comparison evaluated on the
    /// encoded rows before decoding (see `ScanFilter`).
    pub(crate) fn scan_batch_at_filtered_unbudgeted(
        &self,
        snapshot: &Snapshot,
        table: &str,
        after_id: Option<&str>,
        limit: usize,
        filter: Option<&ScanFilter>,
        keep: Option<&[&str]>,
    ) -> Result<ScanBatch> {
        self.validate_snapshot_owner(snapshot)?;
        reads::shared_scan_batch(
            &self.shared,
            table,
            snapshot.version,
            after_id,
            limit,
            None,
            filter,
            keep,
            false,
        )
    }

    /// `scan_batch_at_filtered_unbudgeted` that also returns each row's
    /// physical id (`ScanBatch::ids`), for statements that write the rows.
    pub(crate) fn scan_batch_at_filtered_ids_unbudgeted(
        &self,
        snapshot: &Snapshot,
        table: &str,
        after_id: Option<&str>,
        limit: usize,
        filter: Option<&ScanFilter>,
    ) -> Result<ScanBatch> {
        self.validate_snapshot_owner(snapshot)?;
        reads::shared_scan_batch(
            &self.shared,
            table,
            snapshot.version,
            after_id,
            limit,
            None,
            filter,
            None,
            true,
        )
    }

    /// Every visible row of `table` as of `snapshot` that may pass `filter`,
    /// streamed to `visit` without batching; see `reads::shared_scan_visit`.
    pub(crate) fn scan_visit_at_unbudgeted(
        &self,
        snapshot: &Snapshot,
        table: &str,
        filter: Option<&ScanFilter>,
        keep: Option<&[&str]>,
        visit: impl FnMut(Record) -> Result<bool>,
    ) -> Result<()> {
        self.validate_snapshot_owner(snapshot)?;
        reads::shared_scan_visit(&self.shared, table, snapshot.version, filter, keep, visit)
    }

    fn validate_snapshot_owner(&self, snapshot: &Snapshot) -> Result<()> {
        if Arc::ptr_eq(&self.shared, &snapshot.shared) {
            Ok(())
        } else {
            Err(Error::InvalidArgument(
                "snapshot belongs to a different database handle".into(),
            ))
        }
    }

    /// Equality lookup over the latest committed state. Uses the secondary
    /// index when one exists on the column; falls back to a full scan.
    pub fn find_eq(
        &self,
        table: &str,
        column: &str,
        value: &Value,
    ) -> Result<Vec<(String, Record)>> {
        let _memory = self.acquire_query_memory_bytes(self.query_admission_medium_bytes())?;
        self.find_eq_unbudgeted(table, column, value)
    }

    pub(crate) fn find_eq_unbudgeted(
        &self,
        table: &str,
        column: &str,
        value: &Value,
    ) -> Result<Vec<(String, Record)>> {
        // An indexed column is answered from the read view, with no lock.
        let view = self.shared.state.view();
        if let (Some(schema), Some(index), Some(directory)) = (
            view.schemas.get(table),
            view.secondary
                .get(&single_secondary_index_key(table, column)),
            view.tables.get(table),
        ) {
            if schema.column(column).is_some() {
                if value.is_null() {
                    return Ok(Vec::new());
                }
                let _snapshot_guard = Snapshot::register(&self.shared, view.version);
                let mut ids = IdBatch::default();
                index.ids_batch_into(&index_key(value), None, usize::MAX, &mut ids)?;
                let mut key_buffer = Vec::new();
                let mut table_view = directory.view(table, &mut key_buffer);
                let mut prepared = Vec::with_capacity(ids.len());
                for id in ids.iter() {
                    if let Some(last) = table_view
                        .newest(id, view.version)?
                        .filter(|entry| entry.version > schema.epoch && !entry.is_tombstone())
                    {
                        prepared.push((id.to_owned(), last.kind));
                    }
                }
                let projection = RowProjection::all(Some(schema));
                let mut out = Vec::with_capacity(prepared.len());
                for (id, kind) in prepared {
                    let mut record = read_record_kind_keep(
                        &self.shared.blobs,
                        &view.readers,
                        &kind,
                        &projection,
                    )?;
                    if schema.has_implicit_id() {
                        record.insert(ID_COLUMN, Value::Text(id.clone()));
                    }
                    out.push((id, record));
                }
                out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                return Ok(out);
            }
        }
        drop(view);
        // Register the exact generation under the state guard (state ->
        // snapshots, the registry being a leaf lock). This lets record
        // decoding continue after the state lock is released without
        // blob/segment GC invalidating the captured sources.
        let _snapshot_guard: Snapshot;
        let st = self.shared.state.read().unwrap();
        let version = st.committed_version;

        _snapshot_guard = Snapshot::register(&self.shared, version);
        let schema = st
            .catalog
            .table(table)
            .ok_or_else(|| Error::TableNotFound(table.into()))?;
        if schema.column(column).is_none() {
            return Err(Error::SchemaViolation(format!("unknown column '{column}'")));
        }
        if value.is_null() {
            return Ok(Vec::new());
        }
        if let Some(idx) = st.secondary.get(&single_secondary_index_key(table, column)) {
            let ids = idx.ids(&index_key(value))?;
            let blobs = st.blobs.clone();
            let implicit_id = schema.has_implicit_id();
            let projection = RowProjection::all(st.catalog.table(table));
            let mut readers = SegmentReaders::default();
            let mut prepared = Vec::with_capacity(ids.len());
            let mut key_buffer = Vec::new();
            let mut view = st.index.table_view(table, &mut key_buffer);
            let epoch = schema.epoch;
            for id in ids {
                if let Some(last) = view
                    .newest(&id, version)?
                    .filter(|entry| entry.version > epoch)
                {
                    if !last.is_tombstone() {
                        if let VKind::SegPut { segment, .. } = &last.kind {
                            let reader = st.readers.get(segment).ok_or_else(|| {
                                Error::Corrupt(format!("missing segment {segment}"))
                            })?;
                            readers.entry(*segment).or_insert_with(|| reader.clone());
                        }
                        prepared.push((id, last.kind));
                    }
                }
            }
            drop(st);
            let mut out = Vec::with_capacity(prepared.len());
            for (id, kind) in prepared {
                let mut record = read_record_kind_keep(&blobs, &readers, &kind, &projection)?;
                // Only a table without a declared `id` needs the physical key
                // surfaced. Putting it on a row that already has an `id`
                // column shadows the declared value, and the insert copies the
                // row's shared column names out of the layout they came from.
                if implicit_id {
                    record.insert(ID_COLUMN, Value::Text(id.clone()));
                }
                out.push((id, record));
            }
            out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            return Ok(out);
        }

        if self.shared.opts.read_only {
            let mut out = Vec::new();
            find_eq_via_primary_index(&st, table, column, value, &mut out)?;
            out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            return Ok(out);
        }

        // Walk immutable segments in physical order and decode only matching
        // records. Holding the shared state view keeps its segment set and
        // latest-version directory stable for the duration; the scan is
        // read-only and therefore remains concurrent with other readers.
        let mut out = Vec::new();
        find_eq_streaming(&st, table, column, value, &mut out)?;
        out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// Bounded equality lookup ordered by id. A secondary index is used when
    /// present; otherwise the primary directory is scanned without
    /// materializing the complete match set.
    pub fn find_eq_batch(
        &self,
        table: &str,
        column: &str,
        value: &Value,
        after_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, Record)>> {
        let _memory = self.acquire_query_memory_bytes(self.query_admission_medium_bytes())?;
        self.find_eq_batch_unbudgeted(table, column, value, after_id, limit)
    }

    pub(crate) fn find_eq_batch_unbudgeted(
        &self,
        table: &str,
        column: &str,
        value: &Value,
        after_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, Record)>> {
        let batch = self.find_eq_batch_version(
            table, column, value, after_id, limit, None, None, true, false,
        )?;
        Ok(batch.ids.into_iter().zip(batch.rows).collect())
    }

    /// `find_eq_batch_unbudgeted` decoding only the columns in `keep`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn find_eq_batch_keep_unbudgeted(
        &self,
        table: &str,
        column: &str,
        value: &Value,
        after_id: Option<&str>,
        limit: usize,
        keep: Option<&[&str]>,
        want_ids: bool,
    ) -> Result<ScanBatch> {
        self.find_eq_batch_version(
            table, column, value, after_id, limit, None, keep, want_ids, false,
        )
    }

    /// `find_eq_batch_keep_unbudgeted` that also hands back, when it can,
    /// what each row was decoded from (`ScanBatch::handles`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn find_eq_batch_keep_handles(
        &self,
        table: &str,
        column: &str,
        value: &Value,
        after_id: Option<&str>,
        limit: usize,
        keep: Option<&[&str]>,
    ) -> Result<ScanBatch> {
        self.find_eq_batch_version(
            table, column, value, after_id, limit, None, keep, true, true,
        )
    }

    /// Snapshot-bound `find_eq_batch_keep_unbudgeted`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn find_eq_batch_at_keep_unbudgeted(
        &self,
        snapshot: &Snapshot,
        table: &str,
        column: &str,
        value: &Value,
        after_id: Option<&str>,
        limit: usize,
        keep: Option<&[&str]>,
        want_ids: bool,
    ) -> Result<ScanBatch> {
        self.validate_snapshot_owner(snapshot)?;
        self.find_eq_batch_version(
            table,
            column,
            value,
            after_id,
            limit,
            Some(snapshot.version),
            keep,
            want_ids,
            false,
        )
    }

    /// The rows the narrowest of `reaches` can match, as physical ids sorted
    /// and distinct, with its position, or `None` when the table is better
    /// read whole.
    ///
    /// The answer is a superset: the caller still evaluates every predicate
    /// on each row, at its own snapshot. It holds every id the index gives
    /// for the condition in the newest state, plus every row changed after the
    /// snapshot, whose older value the index may no longer know.
    ///
    /// `rival` is an equality on another indexed column that could drive the
    /// statement instead; a reach is preferred only if it holds fewer rows.
    pub(crate) fn index_candidates_at(
        &self,
        snapshot: &Snapshot,
        table: &str,
        reaches: &[IndexReach],
        rival: Option<(&str, &Value)>,
    ) -> Result<Option<(usize, Vec<String>)>> {
        self.validate_snapshot_owner(snapshot)?;
        let Some(view) = view_covering(&self.shared, snapshot.version) else {
            return Ok(None);
        };
        let rival = match rival {
            Some((column, value)) => {
                let Some(index) = view
                    .secondary
                    .get(&single_secondary_index_key(table, column))
                else {
                    return Ok(None);
                };
                let key = index_key(value);
                let mut ids = IdBatch::default();
                // A selective equality wins without looking at the others.
                index.ids_batch_into(&key, None, RANGE_RIVAL_ROWS, &mut ids)?;
                if ids.len() < RANGE_RIVAL_ROWS {
                    return Ok(None);
                }
                Some((index, key))
            }
            None => None,
        };
        let mut best: Option<(usize, Vec<String>)> = None;
        for (position, reach) in reaches.iter().enumerate() {
            let Some(index) = view
                .secondary
                .get(&single_secondary_index_key(table, reach.column()))
            else {
                continue;
            };
            let entries = index.approximate_entries();
            if entries < RANGE_MIN_ENTRIES {
                return Ok(None);
            }
            // The ids are held for the whole statement, outside its measured
            // batches, so they get a bounded share of its memory. Past the
            // first reach, only a narrower one is worth finishing.
            let mut cap = (entries / RANGE_MAX_FRACTION)
                .min(self.shared.opts.memory.query_working_bytes / RANGE_BYTES_PER_ID);
            if let Some((_, ids)) = &best {
                cap = cap.min(ids.len());
            }
            let found = match reach {
                IndexReach::Range { lo, hi, .. } => {
                    let (lo, hi) = (lo.as_ref().map(index_key), hi.as_ref().map(index_key));
                    let Some(tag) = lo.as_ref().or(hi.as_ref()).and_then(|key| key.first()) else {
                        continue;
                    };
                    index.range_candidates(lo.as_deref(), hi.as_deref(), *tag, cap)?
                }
                IndexReach::Values { values, .. } => {
                    // Each value costs a descent of the index, so a list is
                    // held to the same bound as the rows it may find.
                    if values.len() > entries / RANGE_MAX_FRACTION {
                        continue;
                    }
                    let mut keys: Vec<Vec<u8>> = values.iter().map(index_key).collect();
                    keys.sort_unstable();
                    keys.dedup();
                    index.values_candidates(&keys, cap)?
                }
            };
            if let Some(ids) = found {
                best = Some((position, ids));
            }
        }
        let Some((position, mut ids)) = best else {
            return Ok(None);
        };
        if view.version != snapshot.version {
            let Some(changed) = view.change_tail.changed_after(table, snapshot.version) else {
                return Ok(None);
            };
            ids.extend(changed.into_iter().map(str::to_owned));
        }
        ids.sort_unstable();
        ids.dedup();
        if let Some((index, key)) = rival {
            let mut equal = IdBatch::default();
            index.ids_batch_into(&key, None, ids.len() + 1, &mut equal)?;
            if equal.len() <= ids.len() {
                return Ok(None);
            }
        }
        Ok(Some((position, ids)))
    }

    /// One batch of the given rows as of `snapshot`: the next `limit` ids
    /// after `after_id`, those that exist then. `next` advances over ids with
    /// no visible row too, so a run of them does not end the iteration.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn rows_by_ids_at(
        &self,
        snapshot: &Snapshot,
        table: &str,
        ids: &[String],
        after_id: Option<&str>,
        limit: usize,
        keep: Option<&[&str]>,
        want_ids: bool,
    ) -> Result<ScanBatch> {
        self.validate_snapshot_owner(snapshot)?;
        reads::shared_rows_by_ids(
            &self.shared,
            table,
            snapshot.version,
            ids,
            after_id,
            limit,
            keep,
            want_ids,
        )
    }

    /// `find_eq_batch_version` through the read view, with no state lock:
    /// `None` when the view cannot answer (a snapshot other than the view's
    /// version, a column without an index, an unknown table or column, for
    /// which the locked path reports the error).
    #[allow(clippy::too_many_arguments)]
    fn find_eq_batch_from_view(
        &self,
        table: &str,
        column: &str,
        value: &Value,
        after_id: Option<&str>,
        limit: usize,
        version: Option<u64>,
        keep: Option<&[&str]>,
        want_ids: bool,
        want_handles: bool,
    ) -> Result<Option<ScanBatch>> {
        let view = self.shared.state.view();
        // The index describes the latest committed state only.
        if version.is_some_and(|version| version != view.version) {
            return Ok(None);
        }
        let Some(schema) = view.schemas.get(table) else {
            return Ok(None);
        };
        if schema.column(column).is_none() {
            return Ok(None);
        }
        if value.is_null() || limit == 0 {
            return Ok(Some(ScanBatch {
                rows: Vec::new(),
                ids: Vec::new(),
                next: None,
                handles: None,
            }));
        }
        let (Some(index), Some(directory)) = (
            view.secondary
                .get(&single_secondary_index_key(table, column)),
            view.tables.get(table),
        ) else {
            return Ok(None);
        };
        let _snapshot_guard = version
            .is_none()
            .then(|| Snapshot::register(&self.shared, view.version));
        let byte_budget = version.map(|_| (self.shared.opts.memory.query_working_bytes / 2).max(1));
        let epoch = schema.epoch;
        let key = index_key(value);
        let mut prepared_ids = String::new();
        let mut prepared: Vec<(IdSpan, VKind)> = Vec::new();
        let mut readers = SegmentReaders::default();
        let mut cursor: Option<String> = after_id.map(str::to_owned);
        let mut key_buffer: Vec<u8> = Vec::new();
        let mut ids = IdBatch::default();
        loop {
            let chunk = INDEX_SNAPSHOT_CHUNK_IDS.min(limit - prepared.len());
            index.ids_batch_into(&key, cursor.as_deref(), chunk, &mut ids)?;
            let exhausted = ids.len() < chunk;
            let before = prepared.len();
            let last_seen = ids.last().map(str::to_owned);
            let mut table_view = directory.view(table, &mut key_buffer);
            for id in ids.iter() {
                let Some(entry) = table_view
                    .newest(id, u64::MAX)?
                    .filter(|entry| entry.version > epoch)
                else {
                    continue;
                };
                if entry.is_tombstone() {
                    continue;
                }
                let span = push_id(&mut prepared_ids, id);
                prepared.push((span, entry.kind));
            }
            if last_seen.is_some() {
                cursor = last_seen;
            }
            retain_segment_readers_from(&view.readers, &prepared[before..], &mut readers)?;
            if exhausted || prepared.len() >= limit {
                break;
            }
        }
        let projection = RowProjection::new(Some(schema), keep);
        let mut batch = decode_prepared_batch(
            &self.shared.blobs,
            &readers,
            &projection,
            schema.has_implicit_id(),
            &prepared,
            &prepared_ids,
            want_ids || want_handles,
            byte_budget,
        )?;
        if want_handles {
            let rows = batch.rows.len();
            batch.handles = Some(Box::new(reads::RowHandles {
                blobs: self.shared.blobs.clone(),
                readers,
                schemas: view.schemas.clone(),
                table: table.to_owned(),
                kinds: prepared
                    .into_iter()
                    .take(rows)
                    .map(|(_, kind)| kind)
                    .collect(),
                ids: batch.ids.clone(),
            }));
        }
        Ok(Some(batch))
    }

    #[allow(clippy::too_many_arguments)]
    fn find_eq_batch_version(
        &self,
        table: &str,
        column: &str,
        value: &Value,
        after_id: Option<&str>,
        limit: usize,
        version: Option<u64>,
        keep: Option<&[&str]>,
        want_ids: bool,
        want_handles: bool,
    ) -> Result<ScanBatch> {
        if let Some(batch) = self.find_eq_batch_from_view(
            table,
            column,
            value,
            after_id,
            limit,
            version,
            keep,
            want_ids,
            want_handles,
        )? {
            return Ok(batch);
        }
        // Without a caller snapshot, register one at the committed version so
        // decoding after the state lock is released cannot race segment GC
        // (same lock order as `find_eq_unbudgeted`: state, then snapshots).
        let _snapshot_guard: Option<Snapshot>;
        let st = self.shared.state.read().unwrap();
        _snapshot_guard = version.is_none().then(|| {
            let version = st.committed_version;
            Snapshot::register(&self.shared, version)
        });
        let schema = st
            .catalog
            .table(table)
            .ok_or_else(|| Error::TableNotFound(table.into()))?;
        if schema.column(column).is_none() {
            return Err(Error::SchemaViolation(format!("unknown column '{column}'")));
        }
        if value.is_null() || limit == 0 {
            return Ok(ScanBatch {
                rows: Vec::new(),
                ids: Vec::new(),
                next: None,
                handles: None,
            });
        }
        // Equality probes (index nested-loop joins issue one per outer row)
        // usually yield a few rows, so the output grows on demand instead of
        // reserving a full batch of `(String, Record)` slots per call.
        //
        // Only directory work runs under the shared state lock, in short
        // chunks with the lock released between them (`INDEX_LOCK_CHUNK_IDS`):
        // a wide equality such as a category page used to hold the lock for
        // hundreds of lookups while every committer queued behind it. Records
        // are decoded after the lock is released from retained segment
        // handles. Between chunks a commit may move `committed_version`; a
        // snapshot-bound caller then finishes through the directory walk.
        let byte_budget = version.map(|_| (self.shared.opts.memory.query_working_bytes / 2).max(1));
        let epoch = schema.epoch;
        let indexed_key = single_secondary_index_key(table, column);
        let index_usable = |st: &State| {
            st.secondary.contains_key(&indexed_key)
                && version.is_none_or(|version| version == st.committed_version)
        };
        // Ids of the rows that are visible, packed end to end; `prepared`
        // holds the span of each one.
        let mut prepared_ids = String::new();
        let mut prepared: Vec<(IdSpan, VKind)> = Vec::new();
        let mut readers = SegmentReaders::default();
        let mut cursor: Option<String> = after_id.map(str::to_owned);
        let mut key_buffer: Vec<u8> = Vec::new();
        let mut complete = false;
        if index_usable(&st) {
            // Everything this path reads is taken out of the lock at once:
            // the value's ids in the index, the table's directory, the
            // segment handles. The index lookups and the directory probes
            // then run without it; they used to hold it in chunks of 32 ids,
            // and committers waited for those chunks.
            let key = index_key(value);
            let index = st
                .secondary
                .get(&indexed_key)
                .expect("index_usable checked it")
                .key_snapshot(&key);
            let directory = st.index.table_snapshot(table);
            let all_readers = st.readers.clone();
            let blobs = st.blobs.clone();
            let implicit_id = schema.has_implicit_id();
            let projection = RowProjection::new(Some(schema), keep);
            drop(st);
            let mut ids = IdBatch::default();
            loop {
                let chunk = INDEX_SNAPSHOT_CHUNK_IDS.min(limit - prepared.len());
                index.ids_batch_into(cursor.as_deref(), chunk, &mut ids)?;
                let exhausted = ids.len() < chunk;
                let before = prepared.len();
                let last_seen = ids.last().map(str::to_owned);
                let mut view = directory.view(table, &mut key_buffer);
                for id in ids.iter() {
                    let Some(entry) = view
                        .newest(id, u64::MAX)?
                        .filter(|entry| entry.version > epoch)
                    else {
                        continue;
                    };
                    if entry.is_tombstone() {
                        continue;
                    }
                    let span = push_id(&mut prepared_ids, id);
                    prepared.push((span, entry.kind));
                }
                if last_seen.is_some() {
                    cursor = last_seen;
                }
                retain_segment_readers_from(&all_readers, &prepared[before..], &mut readers)?;
                if exhausted || prepared.len() >= limit {
                    break;
                }
            }
            return decode_prepared_batch(
                &blobs,
                &readers,
                &projection,
                implicit_id,
                &prepared,
                &prepared_ids,
                want_ids,
                byte_budget,
            );
        }
        // A snapshot that a commit has made historical cannot trust the
        // index alone, but the index plus every row changed since the
        // snapshot is a superset of its matches (the rule `Txn::find_eq`
        // follows). Each candidate is then checked at its version visible to
        // the snapshot, so only the directory lookups of that small set run
        // under the lock instead of a walk of the whole table.
        if !complete && prepared.len() < limit {
            if let Some(version) = version.filter(|version| *version != st.committed_version) {
                let predicate = encoded_eq_predicate(&st, table, column, value);
                if let Some(candidates) =
                    historical_eq_candidates(&st, table, column, value, version)?
                {
                    let before = prepared.len();
                    let mut view = st.index.table_view(table, &mut key_buffer);
                    for id in candidates.range::<str, _>((
                        cursor
                            .as_deref()
                            .map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded),
                        std::ops::Bound::Unbounded,
                    )) {
                        let Some(entry) = view
                            .newest(id, version)?
                            .filter(|entry| entry.version > epoch)
                        else {
                            continue;
                        };
                        if entry.is_tombstone() {
                            continue;
                        }
                        let matched = with_payload(&st.readers, &entry.kind, |payload| {
                            encoded_record_column_eq(payload, &predicate, &st.blobs)
                        })?
                        .unwrap_or(false);
                        if !matched {
                            continue;
                        }
                        let span = push_id(&mut prepared_ids, id);
                        prepared.push((span, entry.kind));
                        if prepared.len() >= limit {
                            break;
                        }
                    }
                    retain_segment_readers(&st, &prepared[before..], &mut readers)?;
                    complete = true;
                }
            }
        }
        if !complete && prepared.len() < limit {
            // Evaluate the equality on the encoded payload and decode only the
            // matching records; a non-matching row costs a cursor step and a
            // column probe instead of a full record materialization.
            let predicate = encoded_eq_predicate(&st, table, column, value);
            let before = prepared.len();
            let remaining = limit - before;
            let mut matched_count = 0usize;
            st.index
                .visit_table(table, cursor.as_deref(), |id, versions| {
                    let Some(entry) = versions.iter().rev().find(|entry| {
                        entry.version > epoch
                            && version.is_none_or(|version| entry.version <= version)
                    }) else {
                        return Ok(true);
                    };
                    if entry.is_tombstone() {
                        return Ok(true);
                    }
                    let matched = with_payload(&st.readers, &entry.kind, |payload| {
                        encoded_record_column_eq(payload, &predicate, &st.blobs)
                    })?
                    .unwrap_or(false);
                    if !matched {
                        return Ok(true);
                    }
                    let span = push_id(&mut prepared_ids, id);
                    prepared.push((span, entry.kind.clone()));
                    matched_count += 1;
                    Ok(matched_count < remaining)
                })?;
            retain_segment_readers(&st, &prepared[before..], &mut readers)?;
        }
        let blobs = st.blobs.clone();
        let implicit_id = st
            .catalog
            .table(table)
            .is_some_and(TableSchema::has_implicit_id);
        let projection = RowProjection::new(st.catalog.table(table), keep);
        drop(st);
        decode_prepared_batch(
            &blobs,
            &readers,
            &projection,
            implicit_id,
            &prepared,
            &prepared_ids,
            want_ids,
            byte_budget,
        )
    }

    /// Current-state ordered walk of a secondary index. Historical snapshots
    /// deliberately use the established scan/sort path because secondary runs
    /// only model the latest committed membership.
    #[cfg(test)]
    pub(crate) fn ordered_secondary_batch_current(
        &self,
        snapshot: &Snapshot,
        request: OrderedSecondaryRead<'_>,
    ) -> Result<Option<OrderedSecondaryBatch>> {
        Ok(self
            .ordered_secondary_batch_latest(Some(snapshot), request)?
            .map(|(batch, _)| batch))
    }

    /// [`Self::ordered_secondary_batch_current`] for a caller that may still
    /// choose its snapshot. With `pinned` absent the walk reads the latest
    /// version and returns a snapshot registered at it under the same state
    /// guard, so a commit cannot make the batch historical before it starts.
    pub(crate) fn ordered_secondary_batch_latest(
        &self,
        pinned: Option<&Snapshot>,
        request: OrderedSecondaryRead<'_>,
    ) -> Result<Option<(OrderedSecondaryBatch, Option<Snapshot>)>> {
        let st = self.shared.state.read().unwrap();
        // Secondary runs describe only the latest membership. A caller that
        // has become historical while waiting for this lock must fall back to
        // the snapshot-aware primary scan and sort, before yielding any rows.
        let fresh = match pinned {
            Some(snapshot) if st.committed_version != snapshot.version() => return Ok(None),
            Some(_) => None,
            None => Some(Snapshot::register(&self.shared, st.committed_version)),
        };
        // Equal to the pinned snapshot's version when there is one.
        let version = st.committed_version;
        if request.limit == 0 {
            return Ok(Some((
                OrderedSecondaryBatch {
                    rows: Vec::new(),
                    next: None,
                    skipped: 0,
                },
                fresh,
            )));
        }
        let schema = st
            .catalog
            .table(request.table)
            .ok_or_else(|| Error::TableNotFound(request.table.into()))?;
        let def = schema
            .indexes
            .iter()
            .find(|def| def.columns() == request.columns)
            .ok_or_else(|| Error::IndexNotFound {
                table: request.table.into(),
                column: request.columns.join(", "),
            })?;
        let index = st
            .secondary
            .get(&secondary_index_key(request.table, def))
            .ok_or_else(|| Error::Corrupt("ordered secondary index is not loaded".into()))?;
        let mut entries = Vec::new();
        index.ordered_entries_into(
            request.tuple_prefix,
            request.after,
            request.limit,
            &mut entries,
        )?;
        let skipped = request.skip.min(entries.len());
        let mut key_buffer = Vec::new();
        let mut prepared_ids = String::new();
        let mut prepared = Vec::new();
        let mut positions = Vec::new();
        let mut readers = SegmentReaders::default();
        if let Some((mut view, epoch)) = st.table_view(request.table, &mut key_buffer) {
            for (position, entry) in entries.iter().enumerate().skip(skipped) {
                let Some(version) = view
                    .newest(entry.id(), version)?
                    .filter(|version| version.version > epoch)
                else {
                    continue;
                };
                if version.is_tombstone() {
                    continue;
                }
                let span = push_id(&mut prepared_ids, entry.id());
                prepared.push((span, version.kind));
                positions.push(position);
            }
        }
        retain_segment_readers(&st, &prepared, &mut readers)?;
        let blobs = st.blobs.clone();
        let implicit_id = schema.has_implicit_id();
        let projection = RowProjection::new(Some(schema), request.keep);
        drop(st);
        let mut rows = Vec::with_capacity(prepared.len());
        let mut retained_bytes = 0usize;
        let mut last_returned = None;
        let mut truncated = false;
        for ((span, kind), position) in prepared.into_iter().zip(positions) {
            let id = span.of(&prepared_ids);
            let mut record = read_record_kind_keep(&blobs, &readers, &kind, &projection)?;
            if implicit_id {
                record.insert(ID_COLUMN, Value::Text(id.to_owned()));
            }
            if !record_fits_batch(&record, id, Some(request.max_bytes), &mut retained_bytes)? {
                truncated = true;
                break;
            }
            last_returned = Some(position);
            rows.push(record);
        }
        let next_position = if truncated {
            last_returned
        } else {
            entries.len().checked_sub(1)
        };
        let next = next_position.map(|position| std::mem::take(&mut entries[position].pair));
        // A stale index entry can produce no visible row; advancing through
        // it is still required to avoid repeating the empty batch forever.
        Ok(Some((
            OrderedSecondaryBatch {
                rows,
                next,
                skipped,
            },
            fresh,
        )))
    }

    // --- maintenance -----------------------------------------------------------

    /// Drain committed in-memory data into a new immutable segment, publish a
    /// new manifest, and rotate the WAL.
    pub fn checkpoint(&self) -> Result<()> {
        if self.shared.opts.read_only {
            return Err(Error::ReadOnly);
        }
        // Freeze each canonical generation while holding the commit mutex,
        // then perform segment/WAL/manifest I/O on the checkpoint worker. New
        // commits may proceed against the active generation while this method
        // remains a barrier for everything committed before its freeze.
        let primary_scheduled = {
            let (mut cs, memory) = lock_commit_with_maintenance_lease(&self.shared)?;
            self.shared.faults.pause_point("checkpoint_commit_locked");
            wait_vector_indexing_shared(&self.shared)?;
            let scheduled = schedule_frozen_checkpoint(&self.shared, &mut cs, memory)?;
            if !scheduled && !self.shared.state.read().unwrap().index.delta.is_empty() {
                // The background worker could not take the job. Never report
                // a checkpoint that did not happen: do it here instead.
                checkpoint_measured(&self.shared, &mut cs)?;
            }
            scheduled
        };
        if primary_scheduled {
            wait_for_background_checkpoint(&self.shared)?;
        }

        let derived_scheduled = {
            let (cs, memory) = lock_commit_with_maintenance_lease(&self.shared)?;
            wait_vector_indexing_shared(&self.shared)?;
            let scheduled = schedule_frozen_derived(&self.shared, memory)?;
            drop(cs);
            scheduled
        };
        if derived_scheduled {
            wait_for_background_derived(&self.shared)?;
        }
        refresh_compaction_debt_if_needed(&self.shared);
        maybe_schedule_auto_compaction(&self.shared);
        Ok(())
    }

    /// The fault points of this handle. Test builds and the
    /// `fault-injection` feature only.
    #[cfg(any(test, feature = "fault-injection"))]
    #[doc(hidden)]
    pub fn faults(&self) -> &crate::fault::Faults {
        &self.shared.faults
    }

    /// Cumulative checkpoint count and wall time for this open handle.
    pub fn maintenance_stats(&self) -> MaintenanceStats {
        let (compaction_debt_operations, estimated_reclaimable_bytes) = {
            let auto = self.shared.auto_compaction_state.lock_unpoisoned();
            (auto.debt_operations, auto.estimated_reclaimable_bytes)
        };
        let (segments, primary_runs, secondary_runs, text_runs, vector_runs, vector_metadata) = {
            let state = self.shared.state.read().unwrap();
            (
                state.segments.len(),
                state.index.runs.len(),
                state.secondary.values().map(|index| index.runs.len()).sum(),
                state
                    .text
                    .values()
                    .map(|index| index.read().runs.len())
                    .sum(),
                state
                    .vector
                    .values()
                    .map(|index| index.read().mapped_run_count())
                    .sum(),
                state
                    .vector
                    .values()
                    .map(|index| index.read().mapped_metadata_bytes())
                    .sum(),
            )
        };
        MaintenanceStats {
            commits: self.shared.commit_count.load(AtomicOrdering::Relaxed),
            commit_time: Duration::from_nanos(
                self.shared.commit_nanos.load(AtomicOrdering::Relaxed),
            ),
            commit_lock_wait_time: Duration::from_nanos(
                self.shared
                    .commit_lock_wait_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            commit_lock_hold_time: Duration::from_nanos(
                self.shared
                    .commit_lock_hold_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            commit_prepare_time: Duration::from_nanos(
                self.shared
                    .commit_prepare_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            commit_locked_prepare_time: Duration::from_nanos(
                self.shared
                    .commit_locked_prepare_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            commit_phase_prepare_time: Duration::from_nanos(
                self.shared
                    .commit_phase_prepare_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            commit_phase_record_encode_time: Duration::from_nanos(
                self.shared
                    .commit_phase_record_encode_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            commit_phase_wal_encode_time: Duration::from_nanos(
                self.shared
                    .commit_phase_wal_encode_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            commit_phase_validation_time: Duration::from_nanos(
                self.shared
                    .commit_phase_validation_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            commit_wal_time: Duration::from_nanos(
                self.shared.commit_wal_nanos.load(AtomicOrdering::Relaxed),
            ),
            commit_wal_append_time: Duration::from_nanos(
                self.shared
                    .commit_wal_append_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            wal_appended_bytes: self.shared.wal_appended_bytes.load(AtomicOrdering::Relaxed),
            commit_phase_sync_wait_time: Duration::from_nanos(
                self.shared
                    .commit_phase_sync_wait_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            wal_syncs: self.shared.wal_sync_count.load(AtomicOrdering::Relaxed),
            wal_sync_time: Duration::from_nanos(
                self.shared.wal_sync_nanos.load(AtomicOrdering::Relaxed),
            ),
            wal_synced_bytes: self.shared.wal_synced_bytes.load(AtomicOrdering::Relaxed),
            wal_sync_max_group_commits: self
                .shared
                .wal_sync_max_group_commits
                .load(AtomicOrdering::Relaxed),
            wal_sync_max_group_bytes: self
                .shared
                .wal_sync_max_group_bytes
                .load(AtomicOrdering::Relaxed),
            wal_group_coalesce_time: Duration::from_nanos(
                self.shared
                    .wal_group_coalesce_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            wal_group_leader_lock_wait_time: Duration::from_nanos(
                self.shared
                    .wal_group_leader_lock_wait_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            grouped_commits: self
                .shared
                .grouped_commit_count
                .load(AtomicOrdering::Relaxed),
            coordinated_batches: self
                .shared
                .coordinated_batch_count
                .load(AtomicOrdering::Relaxed),
            coordinated_commits: self
                .shared
                .coordinated_commit_count
                .load(AtomicOrdering::Relaxed),
            delta_rebased_rows: self.shared.delta_rebased_rows.load(AtomicOrdering::Relaxed),
            coordinator_handoffs: self
                .shared
                .coordinator_handoffs
                .load(AtomicOrdering::Relaxed),
            coordinator_handoff_time: Duration::from_nanos(
                self.shared
                    .coordinator_handoff_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            point_read_throttles: self
                .shared
                .point_read_throttle_count
                .load(AtomicOrdering::Relaxed),
            commit_apply_time: Duration::from_nanos(
                self.shared.commit_apply_nanos.load(AtomicOrdering::Relaxed),
            ),
            commit_state_write_wait_time: Duration::from_nanos(
                self.shared
                    .commit_state_write_wait_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            commit_phase_maintenance_wait_time: Duration::from_nanos(
                self.shared
                    .commit_phase_maintenance_wait_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            checkpoints: self.shared.checkpoint_count.load(AtomicOrdering::Relaxed),
            checkpoint_time: Duration::from_nanos(
                self.shared.checkpoint_nanos.load(AtomicOrdering::Relaxed),
            ),
            automatic_compactions: self
                .shared
                .automatic_compaction_count
                .load(AtomicOrdering::Relaxed),
            automatic_compaction_time: Duration::from_nanos(
                self.shared
                    .automatic_compaction_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            automatic_compaction_failures: self
                .shared
                .automatic_compaction_failures
                .load(AtomicOrdering::Relaxed),
            automatic_compaction_bytes_reclaimed: self
                .shared
                .automatic_compaction_bytes_reclaimed
                .load(AtomicOrdering::Relaxed),
            compaction_debt_operations,
            estimated_reclaimable_bytes,
            segments,
            primary_runs,
            primary_run_compactions: self
                .shared
                .primary_run_compaction_count
                .load(AtomicOrdering::Relaxed),
            primary_run_compaction_time: Duration::from_nanos(
                self.shared
                    .primary_run_compaction_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            primary_run_compaction_bytes_read: self
                .shared
                .primary_run_compaction_bytes_read
                .load(AtomicOrdering::Relaxed),
            primary_run_compaction_bytes_written: self
                .shared
                .primary_run_compaction_bytes_written
                .load(AtomicOrdering::Relaxed),
            primary_checkpoint_bytes_written: self
                .shared
                .primary_checkpoint_bytes_written
                .load(AtomicOrdering::Relaxed),
            secondary_runs,
            secondary_run_compactions: self
                .shared
                .secondary_run_compaction_count
                .load(AtomicOrdering::Relaxed),
            secondary_run_compaction_time: Duration::from_nanos(
                self.shared
                    .secondary_run_compaction_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            secondary_run_compaction_bytes_read: self
                .shared
                .secondary_run_compaction_bytes_read
                .load(AtomicOrdering::Relaxed),
            secondary_run_compaction_bytes_written: self
                .shared
                .secondary_run_compaction_bytes_written
                .load(AtomicOrdering::Relaxed),
            secondary_checkpoint_bytes_written: self
                .shared
                .secondary_checkpoint_bytes_written
                .load(AtomicOrdering::Relaxed),
            text_runs,
            text_run_compactions: self
                .shared
                .text_run_compaction_count
                .load(AtomicOrdering::Relaxed),
            text_run_compaction_time: Duration::from_nanos(
                self.shared
                    .text_run_compaction_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            text_run_compaction_bytes_read: self
                .shared
                .text_run_compaction_bytes_read
                .load(AtomicOrdering::Relaxed),
            text_run_compaction_bytes_written: self
                .shared
                .text_run_compaction_bytes_written
                .load(AtomicOrdering::Relaxed),
            text_checkpoint_bytes_written: self
                .shared
                .text_checkpoint_bytes_written
                .load(AtomicOrdering::Relaxed),
            vector_runs,
            vector_run_metadata_bytes: vector_metadata,
            vector_run_merges: self
                .shared
                .vector_run_merge_count
                .load(AtomicOrdering::Relaxed),
            vector_run_merge_time: Duration::from_nanos(
                self.shared
                    .vector_run_merge_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            vector_run_merge_bytes_read: self
                .shared
                .vector_run_merge_bytes_read
                .load(AtomicOrdering::Relaxed),
            vector_run_merge_bytes_written: self
                .shared
                .vector_run_merge_bytes_written
                .load(AtomicOrdering::Relaxed),
            derived_publications: self
                .shared
                .derived_publication_count
                .load(AtomicOrdering::Relaxed),
            derived_publication_time: Duration::from_nanos(
                self.shared
                    .derived_publication_nanos
                    .load(AtomicOrdering::Relaxed),
            ),
            derived_size_walks: self
                .shared
                .derived_delta_size_walks
                .load(AtomicOrdering::Relaxed),
            blob_gc_aborted: self
                .shared
                .stability
                .blob_gc_aborted
                .load(AtomicOrdering::Relaxed),
            checkpoint_failures: self
                .shared
                .stability
                .checkpoint_failures
                .load(AtomicOrdering::Relaxed),
            maintenance_panics: self
                .shared
                .stability
                .maintenance_panics
                .load(AtomicOrdering::Relaxed),
        }
    }

    /// Estimated resident bytes of the unpublished equality-index overlays
    /// (additions and tombstones) of `table`. Diagnostic: exposed so tests
    /// can bound tombstone growth without timing anything.
    #[doc(hidden)]
    pub fn secondary_delta_bytes(&self, table: &str) -> usize {
        let state = self.shared.state.read().unwrap();
        state
            .secondary
            .iter()
            .filter(|(key, _)| key.0 == table)
            .map(|(_, index)| index.delta_memory_bytes())
            .sum()
    }

    /// Why writes are refused until the database is reopened, or `None`
    /// while it is writable. Set after a failed WAL sync, an uncertain
    /// publication or an internal panic; reopening re-validates the WAL.
    /// A supervisor can poll this and restart the process.
    pub fn write_fence(&self) -> Option<String> {
        if self.shared.opts.read_only {
            return None;
        }
        match ensure_canonical_writable(&self.shared) {
            Ok(()) => None,
            Err(error) => Some(error.to_string()),
        }
    }

    /// The most recent background maintenance failure of this handle, with
    /// its real cause (for example `No space left on device`), or `None`.
    pub fn last_maintenance_error(&self) -> Option<String> {
        self.shared
            .maintenance_worker_error
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    /// Wait until every currently eligible background merge of vector runs
    /// has published. Searches keep working on the unmerged runs meanwhile.
    pub fn wait_for_vector_run_merge(&self) -> Result<()> {
        let initial_failures = self
            .shared
            .index_maintenance_failures
            .load(AtomicOrdering::Relaxed);
        loop {
            if !self
                .shared
                .maintenance_worker_alive
                .load(AtomicOrdering::Acquire)
                || self
                    .shared
                    .index_maintenance_failures
                    .load(AtomicOrdering::Relaxed)
                    .saturating_sub(initial_failures)
                    >= MAX_MAINTENANCE_WAIT_RETRIES
            {
                return Err(maintenance_wait_error(&self.shared, "vector run merge"));
            }
            maybe_schedule_vector_merge(&self.shared);
            let scheduled = self
                .shared
                .vector_merge_scheduled
                .load(AtomicOrdering::Acquire);
            if !scheduled && !vector_merge_needed(&self.shared) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Wait until the current primary-index level promotion has published.
    /// Checkpoints remain independently durable while this maintenance runs.
    pub fn wait_for_primary_compaction(&self) -> Result<()> {
        wait_for_background_checkpoint(&self.shared)?;
        let initial_failures = self
            .shared
            .index_maintenance_failures
            .load(AtomicOrdering::Relaxed);
        loop {
            if !self
                .shared
                .maintenance_worker_alive
                .load(AtomicOrdering::Acquire)
                || self
                    .shared
                    .index_maintenance_failures
                    .load(AtomicOrdering::Relaxed)
                    .saturating_sub(initial_failures)
                    >= MAX_MAINTENANCE_WAIT_RETRIES
            {
                return Err(maintenance_wait_error(&self.shared, "primary compaction"));
            }
            maybe_schedule_primary_compaction(&self.shared);
            let scheduled = self
                .shared
                .primary_compaction_scheduled
                .load(AtomicOrdering::Acquire);
            if !scheduled && !primary_compaction_needed(&self.shared) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Wait until every currently eligible secondary-index level promotion
    /// has published. Checkpoints remain independently durable.
    pub fn wait_for_secondary_compaction(&self) -> Result<()> {
        let initial_failures = self
            .shared
            .index_maintenance_failures
            .load(AtomicOrdering::Relaxed);
        loop {
            if !self
                .shared
                .maintenance_worker_alive
                .load(AtomicOrdering::Acquire)
                || self
                    .shared
                    .index_maintenance_failures
                    .load(AtomicOrdering::Relaxed)
                    .saturating_sub(initial_failures)
                    >= MAX_MAINTENANCE_WAIT_RETRIES
            {
                return Err(maintenance_wait_error(&self.shared, "secondary compaction"));
            }
            maybe_schedule_secondary_compaction(&self.shared);
            let scheduled = self
                .shared
                .secondary_compaction_scheduled
                .load(AtomicOrdering::Acquire);
            if !scheduled && !secondary_compaction_needed(&self.shared) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    pub fn wait_for_text_compaction(&self) -> Result<()> {
        let initial_failures = self
            .shared
            .index_maintenance_failures
            .load(AtomicOrdering::Relaxed);
        loop {
            if !self
                .shared
                .maintenance_worker_alive
                .load(AtomicOrdering::Acquire)
                || self
                    .shared
                    .index_maintenance_failures
                    .load(AtomicOrdering::Relaxed)
                    .saturating_sub(initial_failures)
                    >= MAX_MAINTENANCE_WAIT_RETRIES
            {
                return Err(maintenance_wait_error(&self.shared, "text compaction"));
            }
            maybe_schedule_text_compaction(&self.shared);
            let scheduled = self
                .shared
                .text_compaction_scheduled
                .load(AtomicOrdering::Acquire);
            if !scheduled && !text_compaction_needed(&self.shared) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Cumulative query spill and peak-buffer statistics for this open handle.
    pub fn query_memory_stats(&self) -> QueryMemoryStats {
        QueryMemoryStats {
            spill_files: self.shared.query_spill_files.load(AtomicOrdering::Relaxed),
            spilled_bytes: self
                .shared
                .query_spilled_bytes
                .load(AtomicOrdering::Relaxed),
            peak_buffer_bytes: self
                .shared
                .query_peak_buffer_bytes
                .load(AtomicOrdering::Relaxed),
        }
    }

    /// Current database-wide admission and retained-delta accounting.
    pub fn global_memory_stats(&self) -> GlobalMemoryStats {
        self.shared.memory_governor.stats()
    }

    pub(crate) fn acquire_query_memory(&self) -> Result<MemoryPermit> {
        self.acquire_query_memory_bytes(self.shared.opts.memory.query_working_bytes)
    }

    /// Reserve `bytes` of query working memory (clamped to the per-query
    /// budget), waiting up to the admission timeout. Statements that cannot
    /// materialize more than a few rows reserve one of the small tiers below
    /// instead of the whole budget, so a point lookup no longer occupies one of
    /// the few operator slots a large sort or aggregate needs.
    pub(crate) fn acquire_query_memory_bytes(&self, bytes: usize) -> Result<MemoryPermit> {
        crate::query_control::check_current()?;
        let working = self.shared.opts.memory.query_working_bytes;
        let bytes = bytes.clamp(1, working.max(1));
        // Full-budget statements (scans, sorts, aggregates, hash joins) may not
        // fill the whole pool: a lane stays free for the small and medium
        // tiers, so a few analytic scans cannot starve point lookups.
        let ceiling = if bytes >= working {
            let capacity = self.shared.opts.memory.query_pool_bytes;
            let lane = (capacity / 4).max(2 * self.query_admission_medium_bytes());
            capacity.saturating_sub(lane)
        } else {
            usize::MAX
        };
        self.shared.memory_governor.acquire_timeout_below(
            MemoryPool::Query,
            bytes,
            ceiling,
            Duration::from_millis(self.shared.opts.memory.query_admission_timeout_ms),
        )
    }

    /// Reservation for key-bounded work: a physical-id or unique-index probe,
    /// a small INSERT, DDL. Never above the per-query budget, so tiny test
    /// configurations keep their exact accounting.
    pub(crate) fn query_admission_small_bytes(&self) -> usize {
        QUERY_ADMISSION_SMALL_BYTES.min(self.shared.opts.memory.query_working_bytes)
    }

    /// Reservation for work bounded by an equality on a non-unique column or
    /// by a `top_k`: one eighth of the per-query budget.
    pub(crate) fn query_admission_medium_bytes(&self) -> usize {
        let working = self.shared.opts.memory.query_working_bytes;
        (working / 8)
            .max(self.query_admission_small_bytes())
            .min(working)
    }

    /// Exclusive maintenance with the whole pool reserved; waits for both.
    fn acquire_maintenance_memory(shared: &Arc<Shared>) -> MaintenanceLease {
        assert_commit_not_held("the maintenance pool");
        let serial = shared.maintenance_serial.acquire();
        let memory = shared.memory_governor.acquire(
            MemoryPool::Maintenance,
            shared.opts.memory.maintenance_pool_bytes,
        );
        MaintenanceLease {
            _serial: serial,
            _memory: memory,
        }
    }
}

/// Exclusive maintenance for a frozen heap of `bytes`: waits only for the
/// serial exclusion, never for pool capacity (see [`MaintenanceLease`]).
#[cfg(test)]
fn acquire_frozen_lease(shared: &Arc<Shared>, bytes: usize) -> MaintenanceLease {
    let serial = shared.maintenance_serial.acquire();
    let memory = shared
        .memory_governor
        .acquire_unbounded(MemoryPool::Maintenance, bytes);
    MaintenanceLease {
        _serial: serial,
        _memory: memory,
    }
}

/// Like [`acquire_frozen_lease`], but gives up when another maintenance task
/// holds the exclusion; callers on the commit path defer instead of waiting.
fn try_acquire_frozen_lease(shared: &Arc<Shared>, bytes: usize) -> Option<MaintenanceLease> {
    let serial = shared.maintenance_serial.try_acquire()?;
    let memory = shared
        .memory_governor
        .acquire_unbounded(MemoryPool::Maintenance, bytes);
    Some(MaintenanceLease {
        _serial: serial,
        _memory: memory,
    })
}

impl Db {
    /// Effective working-memory and admission limits for this database.
    pub fn memory_options(&self) -> MemoryOptions {
        self.shared.opts.memory.clone()
    }

    pub(crate) fn record_query_buffer(&self, bytes: usize) {
        self.shared
            .query_peak_buffer_bytes
            .fetch_max(bytes as u64, AtomicOrdering::Relaxed);
    }

    pub(crate) fn record_query_spill(&self, bytes: u64) {
        self.shared
            .query_spill_files
            .fetch_add(1, AtomicOrdering::Relaxed);
        self.shared
            .query_spilled_bytes
            .fetch_add(bytes, AtomicOrdering::Relaxed);
    }

    /// Account temporary bytes just written; `release_query_spill` gives them
    /// back, also when this refuses them.
    pub(crate) fn charge_query_spill(&self, bytes: u64) -> Result<()> {
        let live = self
            .shared
            .query_spill_live_bytes
            .fetch_add(bytes, AtomicOrdering::Relaxed)
            .saturating_add(bytes);
        let exceeded = match self.shared.opts.max_spill_bytes {
            Some(limit) => limit > 0 && live > limit,
            // Small spills never look at the disk.
            None if live <= AUTOMATIC_DISK_MARGIN => false,
            None => {
                let directory = &self.shared.opts.memory.spill_directory;
                let space = self.shared.spill_space_sample.get(|| match directory {
                    Some(directory) => disk_space(directory),
                    None => disk_space(&std::env::temp_dir()),
                });
                space.is_some_and(|space| live > space.free)
            }
        };
        if exceeded {
            return Err(Error::MemoryLimit(format!(
                "running queries need {live} bytes of temporary files, more than allowed \
                 (max_spill_bytes; by default, half of the free disk); add an index, a LIMIT or a \
                 more selective WHERE"
            )));
        }
        Ok(())
    }

    pub(crate) fn release_query_spill(&self, bytes: u64) {
        self.shared
            .query_spill_live_bytes
            .fetch_sub(bytes, AtomicOrdering::Relaxed);
    }

    /// Wait until a queued/running automatic compaction finishes. Primarily
    /// useful for graceful shutdown, tests, and maintenance observability.
    pub fn wait_for_automatic_compaction(&self) -> Result<()> {
        while self
            .shared
            .auto_compaction_state
            .lock_unpoisoned()
            .scheduled
        {
            if !self
                .shared
                .maintenance_worker_alive
                .load(AtomicOrdering::Acquire)
            {
                return Err(maintenance_wait_error(&self.shared, "automatic compaction"));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    /// Rewrite segments keeping only versions visible to the latest state or
    /// to a live snapshot. Blocks writers for the duration (Phase 1).
    pub fn compact(&self) -> Result<()> {
        self.rewrite_segments(&Rewrite::None)
    }

    /// The single data-rewriting primitive, shared by compaction and by the DDL
    /// statements that must touch data. It rebuilds every segment from the
    /// versions still needed (the latest state plus every live snapshot),
    /// applying `rw` on the way, then publishes the manifest, the catalog and
    /// the in-memory state. Readers are blocked only for that final swap, so
    /// they never observe a half-applied schema change; a crash before it is
    /// finished by replaying the `ddl.json` record on the next open.
    fn rewrite_segments(&self, rw: &Rewrite<'_>) -> Result<()> {
        Self::rewrite_segments_shared(&self.shared, rw)
    }

    fn rewrite_segments_shared(shared: &Arc<Shared>, rw: &Rewrite<'_>) -> Result<()> {
        if shared.opts.read_only {
            return Err(Error::ReadOnly);
        }
        let (mut cs, _memory) = lock_commit_with_maintenance_lease(shared)?;
        // Drain the WAL first so every record lives in a segment: the rewrite
        // below is the only thing that then has to be transformed.
        checkpoint_measured(shared, &mut cs)?;

        // The commit lock holds `committed_version` still, and a snapshot
        // registered after this read is at that version (see `Db::snapshot`).
        let watermarks: Vec<u64> = {
            let st = shared.state.read().unwrap();
            let mut w: Vec<u64> = shared.snapshots.versions();
            w.push(st.committed_version);
            w.sort_unstable();
            w.dedup();
            w
        };

        let (committed_version, seg_id, mut source_tables) = {
            let st = shared.state.read().unwrap();
            let mut tables: BTreeSet<String> = st
                .catalog
                .tables
                .iter()
                .map(|table| table.name.clone())
                .collect();
            if let Rewrite::RenameTable { to, .. } = *rw {
                // Crash replay may find that the data half already uses the
                // target name while the catalog still uses the source name.
                tables.insert(to.to_owned());
            }
            (st.committed_version, st.next_segment_id, tables)
        };
        let work_budget = (shared.opts.memory.maintenance_pool_bytes / 3).max(1);
        ensure_space_for_rewrite(shared)?;
        let seg_path = shared
            .dir
            .join(SEGMENTS_DIR)
            .join(segment_file_name(seg_id));
        let raw_segment = File::create(&seg_path)?;
        let primary_path = primary_index_path(&shared.dir);
        let primary_tmp = primary_path.with_extension("pidx.tmp");
        let blob_refs_path = shared.dir.join(INDEXES_DIR).join("blob-gc.refs.tmp");
        // On any error before publication the partial output (which can be
        // as large as the database) is removed at once, instead of holding a
        // full disk until the next open.
        let mut partial_output = RemoveOnDrop::new(vec![
            seg_path.clone(),
            primary_tmp.clone(),
            blob_refs_path.clone(),
        ]);
        let mut segment = BufWriter::with_capacity(work_budget.min(1024 * 1024), raw_segment);
        let temp_dir = shared
            .opts
            .memory
            .spill_directory
            .clone()
            .unwrap_or_else(|| shared.dir.join(INDEXES_DIR).join("tmp"));
        let mut primary_writer = ExternalPagedWriter::new(&primary_tmp, &temp_dir, 0, work_budget)?;
        let mut blob_refs_writer =
            ExternalPagedWriter::new(&blob_refs_path, &temp_dir, committed_version, work_budget)?;
        let mut segment_position = 0u64;
        let mut blob_refs = Vec::new();
        let mut encoded = Vec::new();
        let mut new_high_ids = HashMap::<String, String>::new();
        let mut new_segment_superseded = false;
        // Only the background policy's plain compaction stops for a close;
        // an explicit call or a DDL rewrite cannot overlap one (it borrows
        // the handle being dropped).
        let cancellable = !rw.is_ddl();

        {
            let st = shared.state.read().unwrap();
            for table in std::mem::take(&mut source_tables) {
                if cancellable && shared.stability.closing.load(AtomicOrdering::Relaxed) {
                    return Err(Error::Io(std::io::Error::other(
                        "compaction cancelled: the database is closing",
                    )));
                }
                let owner = st.catalog.table(&table).or(match *rw {
                    Rewrite::RenameTable { from, to } if to == table => st.catalog.table(from),
                    _ => None,
                });
                let Some(schema) = owner else { continue };
                let epoch = schema.epoch;
                let out_table = rw.output_table(&table);
                // When the rewrite re-keys, the row's new key comes from the
                // identity its payload carries. Tombstones have no payload,
                // so they reuse the key derived from the put they follow;
                // a tombstone with no retained put is skipped below anyway.
                let rekey_identity = matches!(rw, Rewrite::RekeyByIdentity)
                    .then(|| {
                        schema
                            .columns
                            .iter()
                            .position(|column| column.identity)
                            .filter(|_| !schema.has_implicit_id())
                    })
                    .flatten();
                let mut rekeyed = String::new();
                st.index.visit_table(&table, None, |id, versions| {
                    if cancellable && shared.stability.closing.load(AtomicOrdering::Relaxed) {
                        // Nothing is published yet; the partial output is
                        // removed on the way out.
                        return Err(Error::Io(std::io::Error::other(
                            "compaction cancelled: the database is closing",
                        )));
                    }
                    let mut keep_versions = BTreeSet::new();
                    for &watermark in &watermarks {
                        if let Some(version) = versions
                            .iter()
                            .rev()
                            .find(|entry| entry.version <= watermark && entry.version > epoch)
                        {
                            keep_versions.insert(version.version);
                        }
                    }
                    let mut have_put = false;
                    let latest_kept = keep_versions.iter().next_back().copied();
                    for version in versions {
                        if !keep_versions.contains(&version.version) {
                            continue;
                        }
                        if Some(version.version) != latest_kept && !version.is_tombstone() {
                            new_segment_superseded = true;
                        }
                        // Deferred: with a re-key the output key is only
                        // known once the payload has been read, just below.
                        if rekey_identity.is_none() {
                            new_high_ids
                                .entry(out_table.clone())
                                .and_modify(|high| {
                                    if id > high.as_str() {
                                        *high = id.to_owned();
                                    }
                                })
                                .or_insert_with(|| id.to_owned());
                        }
                        let payload = if version.is_tombstone() {
                            if !have_put {
                                continue;
                            }
                            None
                        } else {
                            have_put = true;
                            let bytes = payload_bytes(&st.readers, &version.kind)?
                                .expect("put has payload");
                            if let Some(ordinal) = rekey_identity {
                                rekeyed = identity_key(payload_identity(&bytes, schema, ordinal)?);
                            }
                            Some(transform_payload(rw, &table, schema, bytes)?)
                        };
                        if let Some(payload) = &payload {
                            blob_refs.clear();
                            scan_payload_blob_refs(payload, &mut blob_refs)?;
                            for blob in &blob_refs {
                                blob_refs_writer.add(blob.name.as_bytes(), b"")?;
                            }
                        }
                        let out_id = if rekey_identity.is_some() {
                            rekeyed.as_str()
                        } else {
                            id
                        };
                        if rekey_identity.is_some() {
                            new_high_ids
                                .entry(out_table.clone())
                                .and_modify(|high| {
                                    if out_id > high.as_str() {
                                        *high = out_id.to_owned();
                                    }
                                })
                                .or_insert_with(|| out_id.to_owned());
                        }
                        let payload_rel = encode_entry_into(
                            &mut encoded,
                            version.version,
                            &out_table,
                            out_id,
                            payload.as_deref(),
                        )?;
                        let kind = match &payload {
                            Some(payload) => VKind::SegPut {
                                segment: seg_id,
                                payload_offset: segment_position + payload_rel,
                                payload_len: payload.len() as u32,
                            },
                            None => VKind::SegTombstone,
                        };
                        segment.write_all(&encoded)?;
                        segment_position = segment_position.saturating_add(encoded.len() as u64);
                        primary_writer.add(
                            &primary_key(&out_table, out_id),
                            &encode_primary_entry(&VersionEntry {
                                version: version.version,
                                kind,
                            })?,
                        )?;
                    }
                    Ok(true)
                })?;
            }
        }
        if shared.faults.fail("compaction_mid_copy") {
            return Err(Error::Io(std::io::Error::other(
                "injected failure while writing the compacted segment",
            )));
        }
        if cancellable && shared.stability.closing.load(AtomicOrdering::Acquire) {
            return Err(Error::Io(std::io::Error::other(
                "compaction cancelled: the database is closing",
            )));
        }
        segment.flush()?;
        let segment_file = segment
            .into_inner()
            .map_err(|error| Error::Io(error.into_error()))?;
        crate::durable::sync_all(&segment_file)?;
        let mut new_segments = Vec::new();
        let mut new_readers = SegmentReaders::default();
        if segment_position == 0 {
            fs::remove_file(&seg_path)?;
        } else {
            new_segments.push(SegmentMeta {
                id: seg_id,
                len: segment_position,
            });
            new_readers.insert(seg_id, Arc::new(SegmentReader::new(File::open(&seg_path)?)));
        }
        fsync_dir(&shared.dir.join(SEGMENTS_DIR))?;

        let new_catalog = {
            let st = shared.state.read().unwrap();
            let mut next = st.catalog.clone();
            rw.apply_to_catalog(&mut next);
            next
        };
        let identity_high_water: BTreeMap<String, i64> = {
            let st = shared.state.read().unwrap();
            st.identity_high_water
                .iter()
                .map(|(table, value)| (rw.output_table(table), value.load(AtomicOrdering::Relaxed)))
                .collect()
        };
        let generation = primary_generation(committed_version, &new_segments, &new_catalog);
        primary_writer.set_dump_version(generation);
        primary_writer.finish()?;
        fs::rename(&primary_tmp, &primary_path)?;
        let new_primary = PrimaryIdx::paged_named(
            PagedIndex::open(&primary_path)?,
            "primary.pidx".into(),
            PRIMARY_BASE_LEVEL,
            fs::metadata(&primary_path)?.len(),
            generation,
        );
        blob_refs_writer.finish()?;
        let blob_refs_index = PagedIndex::open(&blob_refs_path)?;

        // Keep the human/tooling catalog mirror ahead of canonical publication.
        // Current engines pair schema and data through the embedded catalog in
        // the manifest, so a crash here still opens the old complete generation.
        if rw.is_ddl() {
            new_catalog.save(&shared.dir.join(CATALOG_FILE))?;
        }

        // From here the new segment may become referenced: an error past this
        // point leaves it to the open-time orphan sweep, which consults the
        // manifest actually on disk.
        partial_output.keep(&seg_path);
        // The manifest atomically publishes both transformed data and schema.
        let manifest_outcome = Manifest {
            format_version: FORMAT_VERSION,
            committed_version,
            segments: new_segments.clone(),
            wal_id: cs.wal().id,
            required_wal_id: cs.wal().id,
            identity_high_water: identity_high_water.clone(),
            catalog: Some(new_catalog.clone()),
            last_compaction_version: Some(committed_version),
        }
        .publish(&shared.dir)?;

        let primary_publish_error =
            publish_primary_run_manifest(&shared.dir, generation, &new_primary).err();
        // Canonical publication has completed. Adopt it in memory before
        // propagating any disposable-index error.
        {
            let mut st = shared.state.write().unwrap();
            st.last_compaction_version = Some(committed_version);
            st.set_catalog(new_catalog, &shared.published_schemas);
            // Identities are reserved under the state lock, not the commit
            // mutex, so statements kept reserving while this rewrite ran.
            // Overwriting the map with the snapshot taken above re-issued
            // those values and the second commit failed its unique index.
            // Keep the higher of the rewritten and the live mark per table.
            let mut merged: HashMap<String, i64> = identity_high_water.into_iter().collect();
            let live = std::mem::take(&mut st.identity_high_water);
            for (table, value) in live.iter() {
                let high = merged.entry(rw.output_table(table)).or_insert(0);
                *high = (*high).max(value.load(AtomicOrdering::Relaxed));
            }
            // A table keeps its counter object: a reader holding an older
            // read view reserves from the same counter, never a second one.
            st.identity_high_water = Arc::new(
                merged
                    .into_iter()
                    .map(|(table, value)| {
                        let counter = live
                            .get(&table)
                            .cloned()
                            .unwrap_or_else(|| Arc::new(AtomicI64::new(0)));
                        counter.fetch_max(value, AtomicOrdering::Relaxed);
                        (table, counter)
                    })
                    .collect(),
            );
            st.index = new_primary;
            st.table_high_ids = new_high_ids;
            st.superseded_segments = if new_segment_superseded && segment_position > 0 {
                HashSet::from([seg_id])
            } else {
                HashSet::new()
            };
            st.readers = Arc::new(new_readers);
            st.segments = new_segments;
            st.next_segment_id = seg_id + 1;
            // Derived indexes are logical (keyed by id, not by segment
            // position), and a plain compaction changes no row, so they stay
            // in place and searches keep working during and after it. Only
            // a DDL rewrite renames what they are keyed by.
            if rw.is_ddl() {
                st.secondary.clear();
                st.vector.clear();
                st.text.clear();
            }
        }
        let publication_error =
            publication_sync_error(shared, "compaction manifest", manifest_outcome);
        // The new canonical generation is live; derived indexes are next.
        shared.faults.pause_point("compaction_before_derived");
        if let Some(error) = primary_publish_error {
            if publication_error.is_none() {
                fence_writes(
                    shared,
                    format!(
                        "canonical rewrite published but primary index publication failed: {error}"
                    ),
                );
            }
            return Err(publication_error.unwrap_or(error));
        }
        if rw.is_ddl() {
            if let Err(error) = rebuild_derived_indexes_after_rewrite(shared, true) {
                if publication_error.is_none() {
                    fence_writes(
                        shared,
                        format!(
                            "canonical rewrite published but derived index rebuild failed: {error}"
                        ),
                    );
                }
                return Err(publication_error.unwrap_or(error));
            }
        } else if let Err(error) = consolidate_derived_indexes(shared) {
            // Publish the current derived state at the compaction's
            // generation, which recovery requires of a derived run. If that
            // fails, the runs only fall below the new floor and the next open
            // rebuilds them from canonical data: nothing canonical is at
            // stake, so writes are not fenced.
            shared
                .index_maintenance_failures
                .fetch_add(1, AtomicOrdering::Relaxed);
            record_maintenance_error(
                shared,
                format!("derived indexes will be rebuilt on reopen: {error}"),
            );
        }
        cleanup_primary_run_orphans(&shared.dir);
        let retained = shared.state.read().unwrap().index_delta_memory_bytes();
        shared.memory_governor.set_index_delta_bytes(retained);
        let catalog = shared.state.read().unwrap().catalog.clone();
        cleanup_orphan_sidx(&shared.dir, &catalog);
        cleanup_orphan_tidx(&shared.dir, &catalog);
        cleanup_orphan_vidx(&shared.dir, &catalog);
        if publication_error.is_none() {
            cleanup_orphans(
                &shared.dir,
                &Manifest {
                    format_version: FORMAT_VERSION,
                    committed_version,
                    segments: shared.state.read().unwrap().segments.clone(),
                    wal_id: cs.wal().id,
                    required_wal_id: cs.wal().id,
                    identity_high_water: identity_manifest(&shared.state.read().unwrap()),
                    catalog: Some(shared.state.read().unwrap().catalog.clone()),
                    last_compaction_version: Some(committed_version),
                },
            )?;
        }

        // Blob references were externally sorted while the segment streamed;
        // no HashSet proportional to the number of chunks is retained.
        let blobs_dir = shared.dir.join(BLOBS_DIR);
        if publication_error.is_none() {
            let pending = shared.pending_blob_publications.lock_unpoisoned();
            let gc = gc_blob_files(&blobs_dir, |stem| {
                if pending.contains(stem) {
                    return Ok(true);
                }
                if shared.faults.fail("blob_gc_ref_lookup") {
                    return Err(Error::Corrupt(
                        "injected blob reference lookup failure".into(),
                    ));
                }
                let mut found = false;
                blob_refs_index.visit_key(stem.as_bytes(), |_| {
                    found = true;
                    Ok(false)
                })?;
                Ok(found)
            });
            if let Err(error) = gc {
                // The compaction itself is published and correct; only the
                // space of unreferenced chunks is not reclaimed this time.
                shared
                    .stability
                    .blob_gc_aborted
                    .fetch_add(1, AtomicOrdering::Relaxed);
                record_maintenance_error(shared, format!("blob GC abandoned: {error}"));
            }
        }
        drop(blob_refs_index);
        let _ = fs::remove_file(&blob_refs_path);
        reset_compaction_debt(shared);
        publication_error.map_or(Ok(()), Err)
    }
}

impl Txn {
    /// Retain only the original operations touched by this statement. Errors
    /// and unwinding restore its writes without discarding earlier statements.
    pub(crate) fn with_statement_savepoint<T>(
        &mut self,
        execute: impl FnOnce(&mut Txn) -> Result<T>,
    ) -> Result<T> {
        if self.statement_savepoint.is_some() {
            return Err(Error::InvalidArgument("nested statement savepoint".into()));
        }
        self.statement_savepoint = Some(StatementSavepoint {
            tables: self
                .staged
                .iter()
                .map(|(_, table)| StatementTableUndo {
                    next_position: table.next_position,
                    operations: HashMap::new(),
                })
                .collect(),
            staged_bytes: self.staged_bytes,
            undo_bytes: 0,
        });
        let mut guard = StatementGuard {
            txn: self,
            success: false,
        };
        let result = execute(&mut *guard.txn);
        guard.success = result.is_ok();
        result
    }

    fn finish_statement(&mut self, success: bool) {
        let Some(savepoint) = self.statement_savepoint.take() else {
            return;
        };
        if success {
            return;
        }
        self.staged.truncate(savepoint.tables.len());
        for ((_, table), undo) in self.staged.iter_mut().zip(savepoint.tables) {
            for (id, original) in undo.operations {
                match original {
                    Some(operation) => {
                        table.operations.insert(id, operation);
                    }
                    None => {
                        table.operations.remove(&id);
                    }
                }
            }
            table.next_position = undo.next_position;
        }
        self.staged_bytes = savepoint.staged_bytes;
    }

    fn stage(&mut self, table: &str, id: String, operation: Option<Record>) -> Result<()> {
        let table_index = self
            .staged
            .iter()
            .position(|(name, _)| name == table)
            .expect("schema is cached before staging");
        let old_bytes = self.staged[table_index]
            .1
            .operations
            .get(&id)
            .map_or(0, |old| staged_operation_bytes(table, &id, &old.operation));
        let new_bytes = staged_operation_bytes(table, &id, &operation);
        let projected = self
            .staged_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        let limit = self.shared.opts.memory.index_delta_pool_bytes;
        let save_original = self
            .statement_savepoint
            .as_ref()
            .and_then(|savepoint| savepoint.tables.get(table_index))
            .is_some_and(|undo| !undo.operations.contains_key(&id));
        let extra_undo_bytes = if save_original {
            id.len()
                .saturating_add(64)
                .saturating_add(old_bytes)
                .saturating_add(
                    self.staged[table_index]
                        .1
                        .operations
                        .get(&id)
                        .filter(|old| old.deleted_record.is_some())
                        .map_or(0, |old| {
                            staged_operation_bytes(table, &id, &old.deleted_record)
                        }),
                )
        } else {
            0
        };
        let retained_undo = self
            .statement_savepoint
            .as_ref()
            .map_or(0, |s| s.undo_bytes);
        let required = projected
            .saturating_add(retained_undo)
            .saturating_add(extra_undo_bytes);
        if required > limit {
            return Err(Error::MemoryLimit(format!(
                "transaction staging and statement rollback need an estimated {required} bytes, but memory.index_delta_pool_bytes is {limit}; commit smaller batches"
            )));
        }
        if save_original {
            let original = self.staged[table_index].1.operations.get(&id).cloned();
            let savepoint = self.statement_savepoint.as_mut().expect("savepoint exists");
            savepoint.tables[table_index]
                .operations
                .insert(id.clone(), original);
            savepoint.undo_bytes = savepoint.undo_bytes.saturating_add(extra_undo_bytes);
        }
        let staged_table = &mut self.staged[table_index].1;
        if let Some(existing) = staged_table.operations.get_mut(&id) {
            existing.operation = operation;
            existing.deleted_record = None;
            existing.rebase = None;
        } else {
            let position = staged_table.next_position;
            staged_table.next_position = staged_table.next_position.saturating_add(1);
            staged_table.operations.insert(
                id,
                StagedOperation {
                    position,
                    operation,
                    deleted_record: None,
                    rebase: None,
                },
            );
        }
        self.staged_bytes = projected;
        Ok(())
    }

    pub fn snapshot_version(&self) -> u64 {
        self.snapshot.version
    }

    pub fn elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    /// Cached schema lookup: clones from the catalog once per table.
    fn schema(&mut self, table: &str) -> Result<&TableSchema> {
        let table_index =
            if let Some(index) = self.staged.iter().position(|(name, _)| name == table) {
                index
            } else {
                // The published schema entries, without the state lock.
                let shared_schema = self
                    .shared
                    .published_schemas
                    .read_unpoisoned()
                    .get(table)
                    .cloned()
                    .ok_or_else(|| Error::TableNotFound(table.into()))?;
                self.staged.push((
                    table.to_owned(),
                    StagedTable {
                        schema: (*shared_schema).clone(),
                        shared_schema: Some(shared_schema),
                        snapshot_high_id: None,
                        operations: StagedOperations::new(),
                        next_position: 0,
                    },
                ));
                self.staged.len() - 1
            };
        Ok(&self.staged[table_index].1.schema)
    }

    /// The staged schema of a table, shared. A transaction stages its own
    /// copy, so this is one allocation per table per transaction rather than
    /// one whole schema copied per statement.
    pub(crate) fn table_schema(&mut self, table: &str) -> Result<Arc<TableSchema>> {
        let index = {
            self.schema(table)?;
            self.staged
                .iter()
                .position(|(name, _)| name == table)
                .expect("schema was cached above")
        };
        let staged = &mut self.staged[index].1;
        Ok(match &staged.shared_schema {
            Some(shared) => shared.clone(),
            None => staged
                .shared_schema
                .insert(Arc::new(staged.schema.clone()))
                .clone(),
        })
    }

    /// Execute one SQL statement against this transaction's snapshot and
    /// staged writes. DDL and multi-table/aggregate SELECT are deliberately
    /// excluded from the transactional SQL surface.
    pub fn query(&mut self, sql: &str) -> Result<crate::sql::QueryOutput> {
        let shared = self.shared.clone();
        let _slot = shared.statement_slots.acquire();
        crate::sql::execute_txn(self, sql)
    }

    pub fn query_params(&mut self, sql: &str, params: &[Value]) -> Result<crate::sql::QueryOutput> {
        let shared = self.shared.clone();
        let _slot = shared.statement_slots.acquire();
        crate::sql::execute_txn_positional(self, sql, params)
    }

    pub fn query_named(&mut self, sql: &str, params: &Record) -> Result<crate::sql::QueryOutput> {
        let shared = self.shared.clone();
        let _slot = shared.statement_slots.acquire();
        crate::sql::execute_txn_named(self, sql, params)
    }

    pub(crate) fn query_params_bounded(
        &mut self,
        sql: &str,
        params: &[Value],
        max_rows: usize,
    ) -> Result<crate::sql::QueryOutput> {
        let shared = self.shared.clone();
        let _slot = shared.statement_slots.acquire();
        crate::sql::execute_txn_positional_bounded(self, sql, params, max_rows)
    }

    pub(crate) fn query_named_bounded(
        &mut self,
        sql: &str,
        params: &Record,
        max_rows: usize,
    ) -> Result<crate::sql::QueryOutput> {
        let shared = self.shared.clone();
        let _slot = shared.statement_slots.acquire();
        crate::sql::execute_txn_named_bounded(self, sql, params, max_rows)
    }

    /// Read through this transaction: staged writes first, then the snapshot.
    pub fn get(&self, table: &str, id: &str) -> Result<Option<Record>> {
        let record = self.get_unobserved(table, id)?;
        if record.is_some() {
            self.observe(table, std::iter::once(id));
        }
        Ok(record)
    }

    /// Record rows handed back to the caller (see `ObservedRows`).
    fn observe<'a>(&self, table: &str, ids: impl ExactSizeIterator<Item = &'a str>) {
        self.observed.lock_unpoisoned().mark(table, ids);
    }

    /// `observe` for rows a statement read without observing and then
    /// returned to the caller.
    pub(crate) fn observe_rows<'a>(
        &self,
        table: &str,
        ids: impl ExactSizeIterator<Item = &'a str>,
    ) {
        self.observe(table, ids);
    }

    /// `get` for the transaction's own use: the row is not handed back to
    /// the caller, so it does not count as observed.
    pub(crate) fn get_unobserved(&self, table: &str, id: &str) -> Result<Option<Record>> {
        let has_implicit_id = self
            .staged
            .iter()
            .find(|(name, _)| name == table)
            .map(|(_, staged)| staged.schema.has_implicit_id())
            .or_else(|| {
                self.shared
                    .state
                    .read()
                    .unwrap()
                    .catalog
                    .table(table)
                    .map(TableSchema::has_implicit_id)
            })
            .ok_or_else(|| Error::TableNotFound(table.into()))?;
        match self
            .staged
            .iter()
            .find(|(name, _)| name == table)
            .and_then(|(_, staged)| staged.operations.get(id))
            .map(|staged| &staged.operation)
        {
            Some(None) => Ok(None),
            Some(Some(rec)) => {
                let mut rec = rec.clone();
                if has_implicit_id {
                    rec.insert(ID_COLUMN, Value::Text(id.to_owned()));
                }
                Ok(Some(rec))
            }
            None => shared_get_at(&self.shared, table, id, self.snapshot.version),
        }
    }

    /// Scan through the transaction's stable snapshot with staged writes
    /// overlaid. This is also the view used to discover cascade targets.
    pub fn scan(&self, table: &str) -> Result<Vec<(String, Record)>> {
        let rows = self.scan_unobserved(table)?;
        self.observe(table, rows.iter().map(|(id, _)| id.as_str()));
        Ok(rows)
    }

    /// `scan` whose rows do not count as observed.
    pub(crate) fn scan_unobserved(&self, table: &str) -> Result<Vec<(String, Record)>> {
        let mut rows: BTreeMap<String, Record> =
            shared_scan_at(&self.shared, table, self.snapshot.version)?
                .into_iter()
                .collect();
        if let Some((_, staged)) = self.staged.iter().find(|(name, _)| name == table) {
            for (id, operation) in staged.operations.iter() {
                match &operation.operation {
                    Some(record) => {
                        let mut record = record.clone();
                        if staged.schema.has_implicit_id() {
                            record.insert(ID_COLUMN, Value::Text(id.clone()));
                        }
                        rows.insert(id.clone(), record);
                    }
                    None => {
                        rows.remove(id);
                    }
                }
            }
        }
        Ok(rows.into_iter().collect())
    }

    /// What `find_eq_unobserved` needs, from a read view covering the
    /// snapshot and without the state lock: `Some(None)` when the column has
    /// no index, `None` when the view cannot answer (it does not cover the
    /// snapshot, or its change-log tail does not reach back to it), which
    /// sends the caller to the locked path.
    #[allow(clippy::type_complexity)]
    fn find_eq_parts_from_view(
        &self,
        table: &str,
        column: &str,
        key: &[u8],
        version: u64,
    ) -> Result<
        Option<
            Option<(
                bool,
                Vec<(String, VKind)>,
                PathBuf,
                SegmentReaders,
                RowProjection<'static>,
            )>,
        >,
    > {
        let Some(view) = view_covering(&self.shared, version) else {
            return Ok(None);
        };
        let (Some(schema), Some(directory)) = (view.schemas.get(table), view.tables.get(table))
        else {
            return Ok(None);
        };
        let Some(definition) = schema.column(column) else {
            return Err(Error::SchemaViolation(format!("unknown column '{column}'")));
        };
        let Some(index) = view
            .secondary
            .get(&single_secondary_index_key(table, column))
        else {
            return Ok(Some(None));
        };
        let mut ids = IdBatch::default();
        index.ids_batch_into(key, None, usize::MAX, &mut ids)?;
        let mut candidates: BTreeSet<String> = ids.iter().map(str::to_owned).collect();
        // As on the locked path: an identity never changes, so the index alone
        // is exact for it.
        if !definition.identity {
            let Some(changed) = view.change_tail.changed_after(table, version) else {
                return Ok(None);
            };
            candidates.extend(changed.into_iter().map(str::to_owned));
        }
        let mut readers = SegmentReaders::default();
        let mut prepared = Vec::with_capacity(candidates.len());
        let mut key_buffer = Vec::new();
        let mut table_view = directory.view(table, &mut key_buffer);
        for id in candidates {
            let Some(entry) = table_view
                .newest(&id, version)?
                .filter(|entry| entry.version > schema.epoch && !entry.is_tombstone())
            else {
                continue;
            };
            if let VKind::SegPut { segment, .. } = &entry.kind {
                let reader = view
                    .readers
                    .get(segment)
                    .ok_or_else(|| Error::Corrupt(format!("missing segment {segment}")))?;
                readers.entry(*segment).or_insert_with(|| reader.clone());
            }
            prepared.push((id, entry.kind));
        }
        Ok(Some(Some((
            schema.has_implicit_id(),
            prepared,
            self.shared.blobs.clone(),
            readers,
            RowProjection::all(Some(schema)),
        ))))
    }

    /// Equality lookup through this transaction: the rows of `table` whose
    /// `column` equals `value` as of the snapshot, with staged writes
    /// overlaid, ordered by id. Returns `None` when the exact indexed path is
    /// unavailable (no secondary index on the column, or the snapshot is older
    /// than the change log reaches); callers then fall back to `scan`.
    ///
    /// The rows are not marked as observed: the SQL layer marks what it
    /// returns (`observe_rows`).
    pub(crate) fn find_eq_unobserved(
        &self,
        table: &str,
        column: &str,
        value: &Value,
    ) -> Result<Option<Vec<(String, Record)>>> {
        if value.is_null() {
            return Ok(Some(Vec::new()));
        }
        let version = self.snapshot.version;
        let key = index_key(value);
        let (implicit_id, prepared, blobs, readers, projection) =
            match self.find_eq_parts_from_view(table, column, &key, version)? {
                Some(Some(parts)) => parts,
                Some(None) => return Ok(None),
                None => {
                    let st = self.shared.state.read().unwrap();
                    let schema = st
                        .catalog
                        .table(table)
                        .ok_or_else(|| Error::TableNotFound(table.into()))?;
                    if schema.column(column).is_none() {
                        return Err(Error::SchemaViolation(format!("unknown column '{column}'")));
                    }
                    let Some(index) = st.secondary.get(&single_secondary_index_key(table, column))
                    else {
                        return Ok(None);
                    };
                    let mut candidates: BTreeSet<String> = index.ids(&key)?;
                    // An identity column never changes after insert, so no row can
                    // have carried this value at the snapshot and lost it since: the
                    // index alone is exact and the change log (which grows with the
                    // age of the snapshot) is not consulted for the hot `id = ?` case.
                    let immutable_column = schema
                        .column(column)
                        .is_some_and(|definition| definition.identity);
                    if !immutable_column {
                        let Some(changed) = st.change_log.changed_after(table, version) else {
                            return Ok(None);
                        };
                        candidates.extend(changed.into_iter().map(str::to_owned));
                    }
                    // Decoding runs after the state lock is released, like the
                    // autocommit lookup; the transaction's registered snapshot keeps
                    // the captured segments alive meanwhile.
                    let mut readers = SegmentReaders::default();
                    let mut prepared = Vec::with_capacity(candidates.len());
                    let mut key_buffer = Vec::new();
                    let epoch = schema.epoch;
                    let mut view = st.index.table_view(table, &mut key_buffer);
                    for id in candidates {
                        let Some(entry) = view
                            .newest(&id, version)?
                            .filter(|entry| entry.version > epoch)
                        else {
                            continue;
                        };
                        if entry.is_tombstone() {
                            continue;
                        }
                        if let VKind::SegPut { segment, .. } = &entry.kind {
                            let reader = st.readers.get(segment).ok_or_else(|| {
                                Error::Corrupt(format!("missing segment {segment}"))
                            })?;
                            readers.entry(*segment).or_insert_with(|| reader.clone());
                        }
                        prepared.push((id, entry.kind));
                    }
                    (
                        schema.has_implicit_id(),
                        prepared,
                        st.blobs.clone(),
                        readers,
                        RowProjection::all(Some(schema)),
                    )
                }
            };
        let mut rows: BTreeMap<String, Record> = BTreeMap::new();
        for (id, kind) in prepared {
            let mut record = read_record_kind_keep(&blobs, &readers, &kind, &projection)?;
            // A candidate from the index may have held another value at the
            // snapshot, and one from the change log may never have matched.
            if record
                .get(column)
                .is_none_or(|current| index_key(current) != key)
            {
                continue;
            }
            if implicit_id {
                record.insert(ID_COLUMN, Value::Text(id.clone()));
            }
            rows.insert(id, record);
        }
        if let Some((_, staged)) = self.staged.iter().find(|(name, _)| name == table) {
            for (id, operation) in staged.operations.iter() {
                match &operation.operation {
                    Some(record)
                        if record
                            .get(column)
                            .is_some_and(|current| index_key(current) == key) =>
                    {
                        let mut record = record.clone();
                        if staged.schema.has_implicit_id() {
                            record.insert(ID_COLUMN, Value::Text(id.clone()));
                        }
                        rows.insert(id.clone(), record);
                    }
                    _ => {
                        rows.remove(id);
                    }
                }
            }
        }
        Ok(Some(rows.into_iter().collect()))
    }

    pub fn insert(&mut self, table: &str, record: Record) -> Result<String> {
        self.insert_record(table, record, None)
    }

    /// Canonical copies preserve the physical key separately from a declared
    /// SQL column named `id`. All normal schema and uniqueness checks apply.
    pub(crate) fn insert_restored(
        &mut self,
        table: &str,
        id: &str,
        record: Record,
    ) -> Result<String> {
        self.insert_record(table, record, Some(id))
    }

    fn insert_record(
        &mut self,
        table: &str,
        record: Record,
        restored_id: Option<&str>,
    ) -> Result<String> {
        let mut record = record;
        self.schema(table)?;
        let table_index = self
            .staged
            .iter()
            .position(|(name, _)| name == table)
            .expect("schema was cached above");
        let schema = &self.staged[table_index].1.schema;
        // A table that declares its own `id` is keyed by it. The identity is
        // reserved before the physical key is chosen, so the key can be that
        // identity instead of a ULID nobody asked for; reaching such a row
        // used to be two index hops, the declared id through its unique
        // secondary index and the ULID through the primary directory.
        let declared_identity = if restored_id.is_none() && schema.keyed_by_identity() {
            let identity_name = schema
                .columns
                .iter()
                .find(|column| column.identity)
                .map(|column| column.name.clone())
                .ok_or_else(|| {
                    Error::SchemaViolation(format!(
                        "table '{table}' declares '{ID_COLUMN}' without making it an identity"
                    ))
                })?;
            let explicit = identity_request(&record, &identity_name)?;
            let generated = reserve_identity(&self.shared, table, explicit)?;
            record.insert(identity_name, Value::Int64(generated));
            Some(generated)
        } else {
            None
        };
        if self.staged[table_index].1.snapshot_high_id.is_none() {
            // From a read view at least as new as the snapshot, so the mark
            // is no lower than the snapshot's.
            let high = match view_covering(&self.shared, self.snapshot.version) {
                Some(view) => view.table_high_ids.get(table).cloned(),
                None => self
                    .shared
                    .state
                    .read()
                    .unwrap()
                    .table_high_ids
                    .get(table)
                    .cloned(),
            };
            self.staged[table_index].1.snapshot_high_id = Some(high);
        }

        let schema = &self.staged[table_index].1.schema;
        let id = if let Some(id) = restored_id {
            if id.is_empty() {
                return Err(Error::Corrupt(
                    "restored physical id must not be empty".into(),
                ));
            }
            validate_short_string("record id", id)?;
            if schema.has_implicit_id() {
                if record
                    .get(ID_COLUMN)
                    .is_some_and(|value| value != &Value::Text(id.into()))
                {
                    return Err(Error::Corrupt(
                        "restored implicit id differs from physical key".into(),
                    ));
                }
                record.insert(ID_COLUMN, Value::Text(id.into()));
            }
            if let Ok(explicit) = Ulid::from_string(id) {
                let mut previous = self.shared.last_generated_id.lock_unpoisoned();
                *previous = (*previous).max(explicit);
            }
            id.to_owned()
        } else if let Some(identity) = declared_identity {
            identity_key(identity)
        } else {
            {
                match (schema.has_implicit_id(), record.get(ID_COLUMN)) {
                    (true, None) => {
                        let mut previous = self.shared.last_generated_id.lock_unpoisoned();
                        let candidate = Ulid::new();
                        let next = if candidate > *previous {
                            candidate
                        } else {
                            previous.increment().ok_or_else(|| {
                                Error::InvalidArgument("cannot generate id: ULID overflow".into())
                            })?
                        };
                        *previous = next;
                        next.to_string()
                    }
                    (true, Some(Value::Text(s))) if !s.is_empty() => {
                        validate_short_string("record id", s)?;
                        if let Ok(explicit) = Ulid::from_string(s) {
                            let mut previous = self.shared.last_generated_id.lock_unpoisoned();
                            if explicit > *previous {
                                *previous = explicit;
                            }
                        }
                        s.clone()
                    }
                    (true, Some(Value::Text(_))) => {
                        return Err(Error::InvalidArgument("id must not be empty".into()))
                    }
                    (true, Some(_)) => {
                        return Err(Error::SchemaViolation("id must be a text value".into()))
                    }
                    // A table that declares `id` but was written before
                    // identity keying existed still carries ULID keys.
                    (false, _) => {
                        let mut previous = self.shared.last_generated_id.lock_unpoisoned();
                        let candidate = Ulid::new();
                        let next = if candidate > *previous {
                            candidate
                        } else {
                            previous.increment().ok_or_else(|| {
                                Error::InvalidArgument("cannot generate id: ULID overflow".into())
                            })?
                        };
                        *previous = next;
                        next.to_string()
                    }
                }
            }
        };
        // An identity column that is not the table's `id` still has to be
        // reserved; the one that is was handled before the key was chosen.
        if declared_identity.is_none() {
            let identity_name = schema
                .columns
                .iter()
                .find(|column| column.identity)
                .map(|column| column.name.clone());
            if let Some(identity_name) = identity_name {
                let explicit = identity_request(&record, &identity_name)?;
                let generated = reserve_identity(&self.shared, table, explicit)?;
                record.insert(identity_name, Value::Int64(generated));
            }
        }
        let normalized = normalize_record(schema, record)?;
        let staged_operation = self.staged[table_index]
            .1
            .operations
            .get(&id)
            .map(|staged| staged.operation.is_some());
        let exists = match staged_operation {
            Some(present) => present,
            None => {
                let above_snapshot_high = self.staged[table_index]
                    .1
                    .snapshot_high_id
                    .as_ref()
                    .and_then(Option::as_deref)
                    .is_none_or(|high| id.as_str() > high);
                if above_snapshot_high {
                    false
                } else {
                    self.shared
                        .state
                        .read()
                        .unwrap()
                        .visible_owned(table, &id, self.snapshot.version)?
                        .is_some_and(|entry| !entry.is_tombstone())
                }
            }
        };
        if exists {
            // For a table keyed by its declared identity the physical key and
            // the identity column are the same thing, so this is the unique
            // constraint on that column failing. Callers catch that error, and
            // an internal keying decision must not change which one they see.
            if let Some(identity_name) = schema
                .keyed_by_identity()
                .then(|| schema.columns.iter().find(|column| column.identity))
                .flatten()
            {
                return Err(Error::UniqueViolation {
                    table: table.into(),
                    column: identity_name.name.clone(),
                });
            }
            return Err(Error::DuplicateId {
                table: table.into(),
                id,
            });
        }
        self.stage(table, id.clone(), Some(normalized))?;
        Ok(id)
    }

    /// INSERT IGNORE's insert-only transaction keeps a bounded set of keys
    /// accepted earlier in the same statement. Concurrent uniqueness changes
    /// are still validated at commit; its caller retries the entire statement.
    pub(crate) fn insert_if_unique(
        &mut self,
        table: &str,
        record: Record,
        accepted: &mut HashSet<(String, Vec<u8>)>,
    ) -> Result<Option<String>> {
        let result = self.with_statement_savepoint(|txn| {
            let id = txn.insert(table, record)?;
            let staged = &txn
                .staged
                .iter()
                .find(|(name, _)| name == table)
                .expect("insert cached the table")
                .1;
            let record = staged
                .operations
                .get(&id)
                .expect("insert staged the id")
                .operation
                .as_ref()
                .expect("insert staged a put");
            let mut keys = Vec::new();
            {
                let state = txn.shared.state.read().unwrap();
                if state.catalog.table(table) != Some(&staged.schema) {
                    return Err(Error::Conflict(format!(
                        "schema for {table} changed during INSERT IGNORE"
                    )));
                }
                for def in staged.schema.indexes.iter().filter(|def| def.unique) {
                    if secondary_key_has_null(record, def.columns()) {
                        continue;
                    }
                    let key = (
                        secondary_index_id(def.columns()),
                        secondary_tuple_key(record, def.columns()),
                    );
                    let index = state
                        .secondary
                        .get(&secondary_index_key(table, def))
                        .ok_or_else(|| missing_unique_index(table, &def.column))?;
                    if accepted.contains(&key) || !index.ids(&key.1)?.is_empty() {
                        return Err(Error::UniqueViolation {
                            table: table.into(),
                            column: def.column.clone(),
                        });
                    }
                    keys.push(key);
                }
            }
            let key_bytes = keys.iter().fold(0usize, |bytes, (column, key)| {
                bytes
                    .saturating_add(column.len())
                    .saturating_add(key.len())
                    .saturating_add(96)
            });
            let projected = txn.staged_bytes.saturating_add(key_bytes);
            let undo_bytes = txn.statement_savepoint.as_ref().map_or(0, |s| s.undo_bytes);
            if projected.saturating_add(undo_bytes) > txn.shared.opts.memory.index_delta_pool_bytes
            {
                return Err(Error::MemoryLimit(
                    "INSERT IGNORE uniqueness tracking exceeds transaction memory budget".into(),
                ));
            }
            txn.staged_bytes = projected;
            Ok((id, keys))
        });
        match result {
            Ok((id, keys)) => {
                accepted.extend(keys);
                Ok(Some(id))
            }
            Err(Error::UniqueViolation { .. } | Error::DuplicateId { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn update(&mut self, table: &str, id: &str, patch: Record) -> Result<()> {
        self.schema(table)?; // cache + existence check
        let has_implicit_id = self
            .staged
            .iter()
            .find(|(name, _)| name == table)
            .expect("schema was cached above")
            .1
            .schema
            .has_implicit_id();
        if has_implicit_id && patch.contains_key(ID_COLUMN) {
            return Err(Error::InvalidArgument(
                "the primary key cannot be updated".into(),
            ));
        }
        {
            let view = self.shared.state.view();
            for schema in view.schemas.values() {
                for foreign_key in &schema.foreign_keys {
                    if foreign_key.referenced_table == table
                        && patch.contains_key(&foreign_key.referenced_column)
                    {
                        return Err(Error::SchemaViolation(format!(
                            "cannot update referenced key {table}.{}; ON UPDATE is not supported",
                            foreign_key.referenced_column
                        )));
                    }
                }
            }
        }
        let mut current = self
            .get_unobserved(table, id)?
            .ok_or_else(|| Error::RecordNotFound {
                table: table.into(),
                id: id.into(),
            })?;
        if has_implicit_id {
            current.remove(ID_COLUMN);
        }
        let schema = &self
            .staged
            .iter()
            .find(|(name, _)| name == table)
            .expect("cached above")
            .1
            .schema;
        for (name, value) in patch {
            let col = schema
                .column(&name)
                .ok_or_else(|| Error::SchemaViolation(format!("unknown column '{name}'")))?;
            if col.identity {
                return Err(Error::InvalidArgument(format!(
                    "identity column '{}' cannot be updated",
                    col.name
                )));
            }
            check_value(col, &value)?;
            current.insert(name, canonical_value(value));
        }
        self.stage(table, id.to_owned(), Some(current))
    }

    /// `update` for a delta update: `patch` is `step` applied to the row
    /// this transaction sees, and `step` can re-apply it at commit to a newer
    /// committed version (see `RebaseStep`). The row keeps that ability only
    /// while every write to it in this transaction is a delta update and the
    /// transaction never returns it to the caller.
    pub(crate) fn update_with_rebase(
        &mut self,
        table: &str,
        id: &str,
        patch: Record,
        step: RebaseStep,
    ) -> Result<()> {
        // `None`: first write to the row in this transaction.
        let earlier = self
            .staged
            .iter()
            .find(|(name, _)| name == table)
            .and_then(|(_, staged)| staged.operations.get(id))
            .map(|operation| operation.rebase.clone());
        self.update(table, id, patch)?;
        let rebase = match earlier {
            None => Some(vec![step]),
            Some(Some(mut steps)) => {
                steps.push(step);
                Some(steps)
            }
            Some(None) => None,
        };
        if let Some(operation) = self
            .staged
            .iter_mut()
            .find(|(name, _)| name == table)
            .and_then(|(_, staged)| staged.operations.get_mut(id))
        {
            operation.rebase = rebase;
        }
        Ok(())
    }

    pub fn delete(&mut self, table: &str, id: &str) -> Result<bool> {
        self.schema(table)?;
        let Some(current) = self.get_unobserved(table, id)? else {
            return Ok(false);
        };
        self.stage(table, id.to_owned(), None)?;
        let staged = self
            .staged
            .iter_mut()
            .find(|(name, _)| name == table)
            .and_then(|(_, staged)| staged.operations.get_mut(id))
            .expect("delete was just staged");
        staged.deleted_record = Some(current);
        Ok(true)
    }

    /// Validate optimistically and publish all staged writes as one atomic
    /// commit. Returns the commit version, or `Error::Conflict` if any
    /// touched record changed after this transaction began.
    pub fn commit(self) -> Result<u64> {
        // Cancellation may stop query/staging work, but must never interrupt
        // publication after it has crossed the durable commit boundary.
        crate::QueryControl::without(|| self.commit_uncontrolled())
    }

    fn commit_uncontrolled(mut self) -> Result<u64> {
        self.expand_delete_cascades()?;
        let observed = self.observed.get_mut().unwrap();
        for (table, staged) in &mut self.staged {
            if let Some(general) = &mut staged.operations.general {
                for (id, operation) in general.iter_mut() {
                    if operation.rebase.is_some() && observed.contains(table, id) {
                        operation.rebase = None;
                    }
                }
            } else {
                for (id, operation) in &mut staged.operations.monotonic {
                    if operation.rebase.is_some() && observed.contains(table, id) {
                        operation.rebase = None;
                    }
                }
            }
        }
        commit_staged(&self.shared, self.snapshot.version, self.staged)
    }

    /// Discard all staged writes.
    pub fn rollback(self) {}

    fn expand_delete_cascades(&mut self) -> Result<()> {
        const MAX_CASCADE_DEPTH: usize = 64;
        const MAX_CASCADE_ROWS: usize = 100_000;

        let mut queue = Vec::new();
        let mut visited = HashSet::new();
        for (table, staged) in &self.staged {
            for (id, operation) in staged.operations.iter() {
                if operation.operation.is_none() {
                    if let Some(record) = &operation.deleted_record {
                        queue.push((table.clone(), record.clone()));
                        visited.insert((table.clone(), id.clone()));
                    }
                }
            }
        }
        // Most commits delete nothing: skip the catalog copy and its lock.
        if queue.is_empty() {
            return Ok(());
        }
        let catalog = self.shared.state.read().unwrap().catalog.clone();

        // One level at a time: every parent of a level is matched in the same
        // pass over a child table. A pass per parent made deleting many
        // parents quadratic.
        let mut level = queue;
        let mut depth = 0usize;
        while !level.is_empty() {
            if depth >= MAX_CASCADE_DEPTH {
                return Err(Error::SchemaViolation(format!(
                    "ON DELETE CASCADE exceeded maximum depth {MAX_CASCADE_DEPTH}"
                )));
            }
            let mut next_level = Vec::new();
            for child_schema in &catalog.tables {
                for foreign_key in child_schema
                    .foreign_keys
                    .iter()
                    .filter(|foreign_key| foreign_key.on_delete == ReferentialAction::Cascade)
                {
                    let parents: Vec<&Value> = level
                        .iter()
                        .filter(|(table, _)| *table == foreign_key.referenced_table)
                        .filter_map(|(_, record)| record.get(&foreign_key.referenced_column))
                        .filter(|value| !value.is_null())
                        .collect();
                    if parents.is_empty() {
                        continue;
                    }
                    let matches =
                        self.cascade_children(&child_schema.name, &foreign_key.column, &parents)?;
                    for (child_id, child_record) in matches {
                        let key = (child_schema.name.clone(), child_id.clone());
                        if !visited.insert(key) {
                            continue;
                        }
                        if visited.len() > MAX_CASCADE_ROWS {
                            return Err(Error::MemoryLimit(format!(
                                "ON DELETE CASCADE exceeds {MAX_CASCADE_ROWS} rows"
                            )));
                        }
                        self.schema(&child_schema.name)?;
                        self.stage(&child_schema.name, child_id.clone(), None)?;
                        let operation = self
                            .staged
                            .iter_mut()
                            .find(|(name, _)| name == &child_schema.name)
                            .and_then(|(_, staged)| staged.operations.get_mut(&child_id))
                            .expect("cascade delete was just staged");
                        operation.deleted_record = Some(child_record.clone());
                        next_level.push((child_schema.name.clone(), child_record));
                    }
                }
            }
            level = next_level;
            depth += 1;
        }
        Ok(())
    }

    /// The rows of `table` whose `column` equals any of `parents`: through the
    /// index on that column when there is one and few parents, otherwise in a
    /// single pass over the table.
    fn cascade_children(
        &self,
        table: &str,
        column: &str,
        parents: &[&Value],
    ) -> Result<Vec<(String, Record)>> {
        const MAX_INDEX_LOOKUPS: usize = 1_024;
        if parents.len() <= MAX_INDEX_LOOKUPS {
            let mut found = Vec::new();
            let mut indexed = true;
            for parent in parents {
                match self.find_eq_unobserved(table, column, parent)? {
                    Some(rows) => found.extend(rows),
                    None => {
                        indexed = false;
                        break;
                    }
                }
            }
            if indexed {
                return Ok(found);
            }
        }
        let mut wanted: HashMap<Vec<u8>, Vec<&Value>> = HashMap::new();
        for parent in parents {
            wanted.entry(index_key(parent)).or_default().push(parent);
        }
        let mut rows = self.scan_unobserved(table)?;
        rows.retain(|(_, record)| {
            record.get(column).is_some_and(|value| {
                !value.is_null()
                    && wanted
                        .get(&index_key(value))
                        .is_some_and(|same_key| same_key.contains(&value))
            })
        });
        Ok(rows)
    }
}

fn reserve_identity(shared: &Shared, table: &str, explicit: Option<i64>) -> Result<i64> {
    // The common path reserves with one atomic, found through the read view:
    // the counters are shared with the state, so no lock is needed. Only a
    // table whose sequence has never been touched needs the exclusive lock,
    // once, to create its counter.
    if let Some(high) = shared.state.view().identities.get(table) {
        return reserve_from(high, table, explicit);
    }
    let _active_state_writer = ActiveStateWriter::enter(shared);
    let mut st = shared.state.write().unwrap();
    let high = Arc::make_mut(&mut st.identity_high_water)
        .entry(table.to_owned())
        .or_default()
        .clone();
    drop(st);
    reserve_from(&high, table, explicit)
}

fn reserve_from(high: &AtomicI64, table: &str, explicit: Option<i64>) -> Result<i64> {
    match explicit {
        Some(value) => {
            high.fetch_max(value, AtomicOrdering::AcqRel);
            Ok(value)
        }
        None => {
            let previous = high.fetch_add(1, AtomicOrdering::AcqRel);
            let next = previous.checked_add(1).ok_or_else(|| {
                // Undo the overflowing step so the sequence stays saturated.
                high.fetch_sub(1, AtomicOrdering::AcqRel);
                Error::SchemaViolation(format!("identity sequence for '{table}' is exhausted"))
            })?;
            Ok(next)
        }
    }
}

fn staged_operation_bytes(table: &str, id: &str, operation: &Option<Record>) -> usize {
    let record_bytes = operation.as_ref().map_or(0, |record| {
        record
            .iter()
            .map(|(name, value)| {
                name.len()
                    + 40
                    + match value {
                        Value::Text(text) => text.len() + 24,
                        Value::Blob(blob) => blob.len() + 24,
                        Value::Vector(vector) => vector.len() * std::mem::size_of::<f32>() + 24,
                        Value::Json(value) => json_heap_bytes(value),
                        _ => std::mem::size_of::<Value>(),
                    }
            })
            .sum::<usize>()
    });
    table
        .len()
        .saturating_add(id.len())
        .saturating_add(record_bytes)
        .saturating_add(128)
}

// --- internals ----------------------------------------------------------------

fn segment_bytes(shared: &Shared) -> u64 {
    shared
        .state
        .read()
        .unwrap()
        .segments
        .iter()
        .map(|segment| segment.len)
        .sum()
}

fn segment_entry_bytes(table: &str, id: &str, entry: &VersionEntry) -> u64 {
    let payload = match entry.kind {
        VKind::SegPut { payload_len, .. } => payload_len as u64,
        VKind::SegTombstone => 0,
        VKind::MemPut(_) | VKind::MemTombstone => return 0,
    };
    // kind + version + table framing + id framing + payload framing + crc
    1 + 8 + 2 + table.len() as u64 + 2 + id.len() as u64 + 4 + payload + 4
}

/// Approximate the immutable bytes that a superseded in-memory or segment
/// entry contributes after its next checkpoint. This is deliberately an
/// upper-bound trigger estimate: compaction still computes the exact
/// snapshot-safe reclaimable set before publishing anything.
fn obsolete_entry_bytes_estimate(table: &str, id: &str, entry: &VersionEntry) -> u64 {
    let payload = match &entry.kind {
        VKind::MemPut(payload) => payload.len() as u64,
        VKind::SegPut { payload_len, .. } => *payload_len as u64,
        VKind::MemTombstone | VKind::SegTombstone => 0,
    };
    1 + 8 + 2 + table.len() as u64 + 2 + id.len() as u64 + 4 + payload + 4
}

/// Estimate what a plain compaction could remove while preserving every live
/// snapshot. Segment lengths also account for catalog-unreachable entries
/// (for example a dropped table already pruned from the in-memory index).
fn compaction_debt_estimate(shared: &Shared, track_retained_snapshots: bool) -> (u64, u64) {
    let st = shared.state.read().unwrap();
    // Copy the registry and release it: the walk below visits every row and
    // must not hold up snapshot registration and release meanwhile.
    let mut watermarks: Vec<u64> = {
        let snapshots = shared.snapshots.versions();
        if track_retained_snapshots {
            let mut retained = shared.compaction_retained_snapshots.lock_unpoisoned();
            *retained = snapshots.iter().copied().collect();
            shared
                .compaction_retained_any
                .store(!retained.is_empty(), AtomicOrdering::Release);
        }
        snapshots
    };
    watermarks.push(st.committed_version);
    watermarks.sort_unstable();
    watermarks.dedup();

    let total_segment_bytes: u64 = st.segments.iter().map(|segment| segment.len).sum();
    let mut kept_segment_bytes = 0u64;
    let mut obsolete_entries = 0u64;
    for schema in &st.catalog.tables {
        let table = schema.name.as_str();
        let _ = st.index.visit_table(table, None, |id, versions| {
            let mut keep_versions = BTreeSet::new();
            for &watermark in &watermarks {
                if let Some(entry) = versions
                    .iter()
                    .rev()
                    .find(|entry| entry.version <= watermark && entry.version > schema.epoch)
                {
                    keep_versions.insert(entry.version);
                }
            }
            let mut have_put = false;
            for entry in versions {
                let selected = keep_versions.contains(&entry.version);
                let kept = if !selected {
                    false
                } else if entry.is_tombstone() {
                    have_put
                } else {
                    have_put = true;
                    true
                };
                if kept {
                    kept_segment_bytes =
                        kept_segment_bytes.saturating_add(segment_entry_bytes(table, id, entry));
                } else {
                    obsolete_entries = obsolete_entries.saturating_add(1);
                }
            }
            Ok(true)
        });
    }
    (
        obsolete_entries,
        total_segment_bytes.saturating_sub(kept_segment_bytes),
    )
}

fn refresh_compaction_debt(shared: &Shared) {
    let (operations, bytes) = compaction_debt_estimate(shared, false);
    let mut auto = shared.auto_compaction_state.lock_unpoisoned();
    auto.debt_operations = auto.debt_operations.max(operations);
    auto.estimated_reclaimable_bytes = bytes;
}

fn refresh_compaction_debt_if_needed(shared: &Shared) {
    if shared
        .compaction_refresh_needed
        .swap(false, AtomicOrdering::AcqRel)
    {
        refresh_compaction_debt(shared);
    }
}

fn reset_compaction_debt(shared: &Shared) {
    let (operations, bytes) = compaction_debt_estimate(shared, true);
    let mut auto = shared.auto_compaction_state.lock_unpoisoned();
    auto.debt_operations = operations;
    auto.estimated_reclaimable_bytes = bytes;
}

fn auto_compaction_needed(shared: &Shared) -> bool {
    let options = &shared.opts.auto_compaction;
    if shared.opts.read_only
        || !options.enabled
        || shared.stability.closing.load(AtomicOrdering::Acquire)
    {
        return false;
    }
    let (segments, total_bytes) = {
        let st = shared.state.read().unwrap();
        (
            st.segments.len(),
            st.segments.iter().map(|segment| segment.len).sum::<u64>(),
        )
    };
    let auto = shared.auto_compaction_state.lock_unpoisoned();
    if auto
        .last_attempt
        .is_some_and(|last| last.elapsed() < Duration::from_millis(options.min_interval_ms))
    {
        return false;
    }
    let reclaim_percent = if total_bytes == 0 {
        0
    } else {
        (auto.estimated_reclaimable_bytes as u128 * 100) / total_bytes as u128
    };
    if segments >= options.max_segments
        && (total_bytes <= options.max_segments_rewrite_bytes
            || reclaim_percent >= 5
            || segments >= options.max_segments.saturating_mul(16))
    {
        return true;
    }
    if auto.estimated_reclaimable_bytes >= options.force_reclaim_bytes {
        return true;
    }
    if auto.debt_operations < options.min_obsolete_operations || total_bytes == 0 {
        return false;
    }
    reclaim_percent >= options.min_reclaim_ratio_percent as u128
}

fn maybe_schedule_auto_compaction(shared: &Shared) {
    if !auto_compaction_needed(shared) {
        return;
    }
    let sender = shared.maintenance_tx.lock_unpoisoned().as_ref().cloned();
    let Some(sender) = sender else { return };
    {
        let mut auto = shared.auto_compaction_state.lock_unpoisoned();
        if auto.scheduled {
            return;
        }
        auto.scheduled = true;
    }
    if sender.send(MaintenanceJob::Compact).is_err() {
        shared.auto_compaction_state.lock_unpoisoned().scheduled = false;
    }
}

pub(crate) fn acquire_lock(dir: &Path, shared: bool) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK_FILE))?;
    let locked = if shared {
        file.try_lock_shared()
    } else {
        file.try_lock()
    };
    match locked {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(Error::DatabaseLocked(dir.display().to_string())),
        Err(TryLockError::Error(e)) => Err(Error::Io(e)),
    }
}

/// The sibling file that serializes concurrent creators of `dir`. It persists
/// after creation on purpose (see `backup::lock_destination`); only callers
/// that own a never-reused name, such as a unique `.partial`, may remove it.
pub(crate) fn creation_lock_path(dir: &Path) -> Result<PathBuf> {
    let parent = dir
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = dir.file_name().ok_or_else(|| {
        Error::InvalidArgument(format!("invalid database path: {}", dir.display()))
    })?;
    Ok(parent.join(format!(".{}.elitesql-create-lock", name.to_string_lossy())))
}

fn lock_creation_destination(dir: &Path) -> Result<File> {
    let path = creation_lock_path(dir)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    file.lock()?;
    Ok(file)
}

fn prepare_creation_directory(dir: &Path) -> Result<()> {
    if dir.join(MARKER_FILE).exists() {
        return Err(Error::InvalidArgument(format!(
            "database already exists at {}",
            dir.display()
        )));
    }
    if dir.exists() {
        if !dir.is_dir() {
            return Err(Error::InvalidArgument(format!(
                "database path is not a directory: {}",
                dir.display()
            )));
        }
        let entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
        if !entries.is_empty() {
            let owned_partial =
                fs::read(dir.join(CREATION_FILE)).is_ok_and(|bytes| bytes == CREATION_MAGIC);
            if !owned_partial {
                return Err(Error::InvalidArgument(format!(
                    "refusing to initialize non-empty directory without an EliteSQL creation journal: {}",
                    dir.display()
                )));
            }
            if let Some(entry) = entries
                .iter()
                .find(|entry| !is_creation_artifact(&entry.file_name()))
            {
                return Err(Error::InvalidArgument(format!(
                    "refusing to remove unknown file '{}' while recovering an incomplete database creation",
                    entry.path().display()
                )));
            }
            for entry in entries {
                if entry.file_type()?.is_dir() {
                    fs::remove_dir_all(entry.path())?;
                } else {
                    fs::remove_file(entry.path())?;
                }
            }
        }
    } else {
        fs::create_dir(dir)?;
    }
    let journal_path = dir.join(CREATION_FILE);
    let mut journal = File::create(journal_path)?;
    journal.write_all(CREATION_MAGIC)?;
    journal.sync_all()?;
    fsync_dir(dir)
}

fn is_creation_artifact(name: &std::ffi::OsStr) -> bool {
    matches!(
        name.to_str(),
        Some(
            CREATION_FILE
                | CATALOG_FILE
                | "catalog.json.tmp"
                | "manifest"
                | "manifest.prev"
                | "manifest.tmp"
                | "manifest.prev.tmp"
                | LOCK_FILE
                | SEGMENTS_DIR
                | WAL_DIR
                | VECTORS_DIR
                | INDEXES_DIR
                | BLOBS_DIR
                | ".ELITESQL.tmp"
        )
    )
}

fn cleanup_orphans(dir: &Path, manifest: &Manifest) -> Result<()> {
    let previous = Manifest::previous(dir);
    let mut listed: HashSet<u32> = manifest.segments.iter().map(|s| s.id).collect();
    if let Some(previous) = &previous {
        listed.extend(previous.segments.iter().map(|segment| segment.id));
    }
    for dirent in fs::read_dir(dir.join(SEGMENTS_DIR))? {
        let dirent = dirent?;
        let name = dirent.file_name();
        let name = name.to_string_lossy();
        if let Some(stem) = name.strip_suffix(".seg") {
            if let Ok(id) = stem.parse::<u32>() {
                if !listed.contains(&id) {
                    let _ = fs::remove_file(dirent.path());
                }
            }
        }
    }
    for dirent in fs::read_dir(dir.join(WAL_DIR))? {
        let dirent = dirent?;
        let name = dirent.file_name();
        let name = name.to_string_lossy();
        if let Some(stem) = name.strip_suffix(".wal") {
            if let Ok(id) = stem.parse::<u32>() {
                let is_previous = previous
                    .as_ref()
                    .is_some_and(|previous| id == previous.wal_id);
                if id < manifest.wal_id && !is_previous {
                    let _ = fs::remove_file(dirent.path());
                }
            }
        }
    }
    Ok(())
}

/// Removes the listed files when dropped, except those released with
/// [`RemoveOnDrop::keep`].
struct RemoveOnDrop(Vec<PathBuf>);

impl RemoveOnDrop {
    fn new(paths: Vec<PathBuf>) -> Self {
        Self(paths)
    }

    fn keep(&mut self, path: &Path) {
        self.0.retain(|candidate| candidate != path);
    }
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

/// Free bytes on the file system holding `path`, when the platform says.
fn disk_space(path: &Path) -> Option<DiskSpace> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: an all-zero `statvfs` is a valid value of this plain C struct.
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: `c_path` is NUL-terminated and `stat` is a valid out pointer.
        if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
            return None;
        }
        #[allow(clippy::unnecessary_cast)]
        let (free, total) = (
            (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64),
            (stat.f_blocks as u64).saturating_mul(stat.f_frsize as u64),
        );
        // Some virtual file systems report no sizes at all.
        (total > 0).then_some(DiskSpace { free, total })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

fn available_bytes(path: &Path) -> Option<u64> {
    disk_space(path).map(|space| space.free)
}

/// What the automatic disk limits hold back, or let through, at most.
const AUTOMATIC_DISK_MARGIN: u64 = 64 * 1024 * 1024;

/// The reserve when none was configured. On a small volume 64 MiB could be
/// most of it, and a database that has always lived there must keep working.
fn automatic_reserve(total: u64) -> u64 {
    AUTOMATIC_DISK_MARGIN.min(total / 20)
}

#[derive(Debug, Clone, Copy)]
struct DiskSpace {
    free: u64,
    total: u64,
}

/// The last look at a file system, reused for a moment: commits and spilled
/// rows ask far more often than the answer changes.
#[derive(Default)]
struct DiskSample(Mutex<Option<(Instant, Option<DiskSpace>)>>);

impl DiskSample {
    fn get(&self, measure: impl FnOnce() -> Option<DiskSpace>) -> Option<DiskSpace> {
        const INTERVAL: Duration = Duration::from_millis(100);
        let mut last = self.0.lock_unpoisoned();
        match *last {
            Some((at, space)) if at.elapsed() < INTERVAL => space,
            _ => {
                let space = measure();
                *last = Some((Instant::now(), space));
                space
            }
        }
    }
}

/// Refuses a commit that adds data when the disk is inside the reserve of
/// `min_free_bytes`. Deletes pass: they are how space is recovered.
fn ensure_free_space(shared: &Shared, staged_tables: &[(String, StagedTable)]) -> Result<()> {
    if shared.opts.min_free_bytes == Some(0)
        || !staged_tables.iter().any(|(_, table)| {
            table
                .operations
                .iter()
                .any(|(_, operation)| operation.operation.is_some())
        })
    {
        return Ok(());
    }
    // Not being able to tell is no reason to stop writing.
    let Some(space) = shared.free_space_sample.get(|| disk_space(&shared.dir)) else {
        return Ok(());
    };
    let reserve = shared
        .opts
        .min_free_bytes
        .unwrap_or_else(|| automatic_reserve(space.total));
    let free = space.free;
    if free < reserve {
        return Err(Error::DiskFull(format!(
            "{free} bytes free, below the reserve of {reserve} (min_free_bytes); the write was \
             not applied. Delete rows and compact, or free space"
        )));
    }
    Ok(())
}

/// A rewrite copies every live record version into a new segment and builds
/// a primary index beside it before anything old is freed. Starting one on a
/// nearly full disk only fills it; refuse up front instead.
fn ensure_space_for_rewrite(shared: &Shared) -> Result<()> {
    let segment_bytes: u64 = shared
        .state
        .read()
        .unwrap()
        .segments
        .iter()
        .map(|segment| segment.len)
        .sum();
    let reclaimable = shared
        .auto_compaction_state
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .estimated_reclaimable_bytes;
    let live = segment_bytes.saturating_sub(reclaimable);
    // Output segment, plus a quarter for the primary index and blob-reference
    // runs, plus a fixed margin for the WAL and manifests.
    let needed = live
        .saturating_add(live / 4)
        .saturating_add(16 * 1024 * 1024);
    let available = if shared.faults.fail("compaction_free_space") {
        Some(0)
    } else {
        available_bytes(&shared.dir)
    };
    match available {
        Some(available) if available < needed => Err(Error::Io(std::io::Error::other(format!(
            "not enough free space to compact: about {needed} bytes needed, {available} available"
        )))),
        _ => Ok(()),
    }
}

/// Temporary files a crash can leave behind. The database directory is
/// exclusively locked by this handle, so everything matching inside it is
/// stale.
fn cleanup_stale_temporaries(dir: &Path, spill_directory: Option<&Path>) {
    let remove_matching = |folder: &Path, matches: &dyn Fn(&str) -> bool| {
        let Ok(entries) = fs::read_dir(folder) else {
            return;
        };
        for entry in entries.flatten() {
            if entry.file_name().to_str().is_some_and(matches) {
                let _ = fs::remove_file(entry.path());
            }
        }
    };
    remove_matching(&dir.join(INDEXES_DIR).join("tmp"), &|_| true);
    remove_matching(&dir.join(INDEXES_DIR), &|name| {
        name == "blob-gc.refs.tmp" || name.ends_with(".bulk.tmp") || name.ends_with(".pidx.tmp")
    });
    remove_matching(&dir.join(SEGMENTS_DIR), &|name| name.ends_with(".bulk.tmp"));
    // A configured spill directory may be shared with other databases or
    // processes: only files of the engine's own patterns that nobody has
    // touched for a day are removed there.
    if let Some(spill) = spill_directory {
        let Ok(entries) = fs::read_dir(spill) else {
            return;
        };
        let stale = Duration::from_secs(24 * 60 * 60);
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let ours = name.ends_with(".run")
                && (name.starts_with("paged-") || name.starts_with("query-"));
            let old = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age >= stale);
            if ours && old {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

fn cleanup_blob_staging(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir.join(BLOBS_DIR)) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".blob.tmp"))
        {
            let _ = fs::remove_file(path);
        }
    }
}

fn cleanup_wal_bridge_staging(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir.join(WAL_DIR)) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".wal.bridge.tmp"))
        {
            let _ = fs::remove_file(path);
        }
    }
}

/// Removes the blob chunks `referenced` reports as unreferenced. A chunk is
/// canonical data: if a lookup fails, the pass stops and returns the error
/// without deleting anything else, because "could not tell" must never be
/// read as "unreferenced".
fn gc_blob_files(blobs_dir: &Path, mut referenced: impl FnMut(&str) -> Result<bool>) -> Result<()> {
    let Ok(entries) = fs::read_dir(blobs_dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // In-flight commits prepare `<name>.blob.tmp` without the commit
        // mutex. Only final chunks participate in GC; stale temporaries are
        // removed on the next writable open.
        if path.extension().is_none_or(|extension| extension != "blob") {
            continue;
        }
        let Some(stem) = path.file_stem() else {
            continue;
        };
        if !referenced(&stem.to_string_lossy())? {
            let _ = fs::remove_file(path);
        }
    }
    Ok(())
}

/// Apply a DDL rewrite to one record payload. Values are copied byte for byte,
/// so out-of-line blob references keep pointing at the chunks they already own.
///
/// `schema` is the table as the catalog still describes it: the catalog half
/// of a rewrite is published after this loop, and a crash replay that finds it
/// already published finds the payloads already rewritten too.
fn transform_payload(
    rw: &Rewrite<'_>,
    table: &str,
    schema: &TableSchema,
    payload: Vec<u8>,
) -> Result<Vec<u8>> {
    let rewritten = match *rw {
        Rewrite::RenameColumn { table: t, from, to } if t == table => {
            rewrite_payload_columns(&payload, schema, Some((from, to)), None)?
        }
        Rewrite::DropColumn { table: t, column } if t == table => {
            rewrite_payload_columns(&payload, schema, None, Some(column))?
        }
        _ => payload,
    };
    // Every segment rewrite is also the moment a payload written before
    // format_version 3 loses its inline column names, so a database converts
    // as it compacts instead of in one pass at open.
    strip_payload_names(rewritten)
}

/// Rebuild an encoded record with one field renamed and/or one field removed.
///
/// A payload that stores its values only has no name to rename, and the field
/// to remove is found by its position in `schema`. When the column is no
/// longer there the catalog half of this rewrite has already been published,
/// so the payload has already been rewritten and is returned untouched.
fn rewrite_payload_columns(
    payload: &[u8],
    schema: &TableSchema,
    rename: Option<(&str, &str)>,
    remove: Option<&str>,
) -> Result<Vec<u8>> {
    let mut pos = 0usize;
    let header = read_payload_header(payload, &mut pos)?;
    if header.positional {
        let Some(column) = remove else {
            return Ok(payload.to_vec());
        };
        let Some(ordinal) = schema
            .columns
            .iter()
            .position(|candidate| candidate.name == column)
            .filter(|ordinal| *ordinal < header.count)
        else {
            return Ok(payload.to_vec());
        };
        let mut buf = Vec::with_capacity(payload.len());
        buf.extend_from_slice(&((header.count as u16 - 1) | POSITIONAL_MARK).to_le_bytes());
        for current in 0..header.count {
            let value_start = pos;
            skip_value(payload, &mut pos, None)?;
            if current != ordinal {
                buf.extend_from_slice(&payload[value_start..pos]);
            }
        }
        return Ok(buf);
    }
    let count = header.count;
    let mut fields: Vec<(&str, &[u8])> = Vec::with_capacity(count);
    for _ in 0..count {
        let name = std::str::from_utf8(read_payload_column_name(payload, &mut pos)?)
            .map_err(|_| Error::Corrupt("invalid utf8 in column name".into()))?;
        let value_start = pos;
        skip_value(payload, &mut pos, None)?;
        if remove == Some(name) {
            continue;
        }
        let out_name = match rename {
            Some((from, to)) if from == name => to,
            _ => name,
        };
        fields.push((out_name, &payload[value_start..pos]));
    }
    let mut buf = Vec::with_capacity(payload.len());
    let field_count = u16::try_from(fields.len())
        .map_err(|_| Error::InvalidArgument("record has more than 65535 stored columns".into()))?;
    buf.extend_from_slice(&field_count.to_le_bytes());
    for (name, value) in &fields {
        let name_len = u16::try_from(name.len()).map_err(|_| {
            Error::InvalidArgument("column name exceeds the 65535-byte storage limit".into())
        })?;
        buf.extend_from_slice(&name_len.to_le_bytes());
        buf.extend_from_slice(name.as_bytes());
        buf.extend_from_slice(value);
    }
    Ok(buf)
}

/// Drop the inline column names of a payload written before format_version 3.
/// Values are already stored in schema order, so nothing but the names moves,
/// and a payload that already has none is returned as it is.
fn strip_payload_names(payload: Vec<u8>) -> Result<Vec<u8>> {
    let mut pos = 0usize;
    let header = read_payload_header(&payload, &mut pos)?;
    if header.positional {
        return Ok(payload);
    }
    if header.count > MAX_STORED_COLUMNS {
        return Err(Error::Corrupt(format!(
            "record payload carries {} columns, more than the {MAX_STORED_COLUMNS} supported",
            header.count
        )));
    }
    let mut buf = Vec::with_capacity(payload.len());
    buf.extend_from_slice(&((header.count as u16) | POSITIONAL_MARK).to_le_bytes());
    for _ in 0..header.count {
        read_payload_column_name(&payload, &mut pos)?;
        let value_start = pos;
        skip_value(&payload, &mut pos, None)?;
        buf.extend_from_slice(&payload[value_start..pos]);
    }
    if pos != payload.len() {
        return Err(Error::Corrupt("trailing bytes in record payload".into()));
    }
    Ok(buf)
}

/// Whether an encoded record has no value for a column: either the field is
/// absent (written before the column existed) or it holds NULL. Only the value
/// tag is read, so nothing large is decoded.
fn encoded_column_needs_fill(payload: &[u8], column: &str, ordinal: Option<usize>) -> Result<bool> {
    let Some(pos) = encoded_column_offset(payload, column, ordinal)? else {
        return Ok(true);
    };
    let tag = *payload
        .get(pos)
        .ok_or_else(|| Error::Corrupt("unexpected end of record".into()))?;
    Ok(tag == TAG_NULL)
}

/// Apply one committed change to the in-memory state, maintaining secondary
/// and vector indexes (which track the latest committed state only). Async
/// vector insertions are returned as jobs for the background thread.
#[allow(clippy::too_many_arguments)]
fn apply_one_owned(
    st: &mut State,
    version: u64,
    schema: &TableSchema,
    table: &str,
    id: String,
    records: ApplyRecordState<'_>,
    keys: &DerivedIndexKeys,
    jobs: &mut Vec<VecJob>,
) {
    let ApplyRecordState { put, prior } = records;
    let id_ref = id.as_str();
    let has_derived_indexes = !schema.indexes.is_empty()
        || !schema.text_indexes.is_empty()
        || !schema.vector_indexes.is_empty();
    if !has_derived_indexes {
        let kind = match put {
            Some((payload, _)) => VKind::MemPut(payload.clone()),
            None => VKind::MemTombstone,
        };
        st.index.push(table, id, VersionEntry { version, kind });
        return;
    }
    let defs = &schema.indexes;
    let tdefs = &schema.text_indexes;
    // An update that leaves an indexed column untouched (a stock counter on
    // a row with an indexed category, a text description, an embedding)
    // keeps its index entries: removing and re-adding them cost a tokenize
    // or an HNSW insert per unrelated update and left tombstones behind.
    let new_record = put.map(|(_, rec)| rec);
    let prior_record = prior.as_ref();
    let unchanged = |column: &str| -> bool {
        match (prior_record, new_record) {
            (Some(prior), Some(rec)) => prior.get(column) == rec.get(column),
            _ => false,
        }
    };
    if !defs.is_empty() || !tdefs.is_empty() {
        if let Some(prior) = prior_record {
            for (def, key) in defs.iter().zip(&keys.secondary) {
                if def.columns().iter().all(|column| unchanged(column)) {
                    continue;
                }
                if let Some(idx) = st.secondary.get_mut(key) {
                    idx.remove(&secondary_tuple_key(prior, def.columns()), id_ref);
                }
            }
            for (tdef, key) in tdefs.iter().zip(&keys.text) {
                if unchanged(&tdef.column) {
                    continue;
                }
                if let Some(Value::Text(old)) = prior.get(&tdef.column) {
                    if let Some(tidx) = st.text.get(key) {
                        tidx.write().remove(id_ref, old);
                    }
                }
            }
        }
    }
    let kind = match put {
        Some((payload, _)) => VKind::MemPut(payload.clone()),
        None => VKind::MemTombstone,
    };
    if let Some((_, rec)) = put {
        for (def, key) in defs.iter().zip(&keys.secondary) {
            if def.columns().iter().all(|column| unchanged(column)) {
                continue;
            }
            if let Some(idx) = st.secondary.get_mut(key) {
                idx.add(secondary_tuple_key(rec, def.columns()), id_ref);
            }
        }
        for (tdef, key) in tdefs.iter().zip(&keys.text) {
            if unchanged(&tdef.column) {
                continue;
            }
            if let Some(Value::Text(s)) = rec.get(&tdef.column) {
                if let Some(tidx) = st.text.get(key) {
                    tidx.write().add(id_ref, s);
                }
            }
        }
    }

    // Vector index maintenance. Inserting tombstones the previous label for
    // the same id; a put without a vector (or a delete) tombstones directly.
    // Synchronous indexing borrows the vector from the staged record; only
    // asynchronous jobs need their own copy.
    for (vdef, key) in schema.vector_indexes.iter().zip(&keys.vector) {
        if unchanged(&vdef.column) {
            continue;
        }
        let new_vec = put.and_then(|(_, rec)| match rec.get(&vdef.column) {
            Some(Value::Vector(v)) => Some(v),
            _ => None,
        });
        match new_vec {
            Some(v) => match vdef.mode {
                IndexingMode::Sync => {
                    if let Some(vidx) = st.vector.get(key) {
                        vidx.write().insert(id_ref, v);
                    }
                }
                IndexingMode::Async => jobs.push(VecJob {
                    version,
                    table: table.to_owned(),
                    column: vdef.column.clone(),
                    id: id_ref.to_owned(),
                    vector: v.clone(),
                }),
            },
            None => {
                if let Some(vidx) = st.vector.get(key) {
                    vidx.write().remove(id_ref);
                }
            }
        }
    }
    st.index.push(table, id, VersionEntry { version, kind });
}

/// A collision-free, filesystem-safe identity for the full ordered column
/// list. It deliberately differs from a display name: `(a)`, `(a, b)` and
/// `(a, c)` must never share a run or manifest.
fn catalog_mirror_has_legacy_secondary_indexes(dir: &Path) -> bool {
    let Ok(bytes) = fs::read(dir.join(CATALOG_FILE)) else {
        return false;
    };
    let Ok(catalog) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    catalog
        .get("tables")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|table| table.get("indexes").and_then(serde_json::Value::as_array))
        .flatten()
        .any(|index| index.get("columns").is_none())
}

pub(super) fn secondary_index_id(columns: &[String]) -> String {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&(columns.len() as u32).to_be_bytes());
    for column in columns {
        bytes.extend_from_slice(&(column.len() as u32).to_be_bytes());
        bytes.extend_from_slice(column.as_bytes());
    }
    let mut id = String::with_capacity(4 + bytes.len() * 2);
    id.push_str("idx-");
    for byte in bytes {
        use std::fmt::Write as _;
        write!(&mut id, "{byte:02x}").expect("writing into String cannot fail");
    }
    id
}

pub(super) fn secondary_index_key(table: &str, def: &IndexDef) -> (String, String) {
    (table.to_owned(), secondary_index_id(def.columns()))
}

pub(super) fn single_secondary_index_key(table: &str, column: &str) -> (String, String) {
    let columns = [column.to_owned()];
    (table.to_owned(), secondary_index_id(&columns))
}

fn sidx_path(dir: &Path, table: &str, index_id: &str) -> PathBuf {
    let key = format!("{table}\u{0}{index_id}");
    dir.join(INDEXES_DIR)
        .join(format!("{:08x}.sidx", crc32fast::hash(key.as_bytes())))
}

fn sidx_manifest_path(dir: &Path, table: &str, index_id: &str) -> PathBuf {
    sidx_path(dir, table, index_id).with_extension("sidx.runs")
}

fn sidx_run_filename(dir: &Path, table: &str, index_id: &str, level: u8) -> String {
    let stem = sidx_path(dir, table, index_id)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .expect("secondary path has utf8 stem")
        .to_owned();
    format!("{stem}-L{level}-{}.sidx.run", Ulid::new())
}

struct DerivedCatchUpContext<'a> {
    committed_version: u64,
    segment_watermark: u64,
    safe_floor: u64,
    wal_touched: &'a HashMap<String, HashSet<String>>,
}

fn load_secondary_runs_at_most(
    dir: &Path,
    table: &str,
    index_id: &str,
    committed_version: u64,
) -> Result<(SecIdx, u64)> {
    let manifest = DerivedRunManifest::load_at_most(
        &sidx_manifest_path(dir, table, index_id),
        DerivedRunKind::Secondary,
        table,
        index_id,
        committed_version,
    )?;
    let generation = manifest.generation;
    let mut seen = HashSet::new();
    let mut runs = Vec::with_capacity(manifest.runs.len());
    for meta in manifest.runs {
        if !seen.insert(meta.file.clone()) {
            return Err(Error::Corrupt(
                "secondary run manifest: duplicate filename".into(),
            ));
        }
        let path = dir.join(INDEXES_DIR).join(&meta.file);
        if fs::metadata(&path)?.len() != meta.bytes {
            return Err(Error::Corrupt(format!(
                "secondary run {} has the wrong length",
                meta.file
            )));
        }
        let index = PagedIndex::open(&path)?;
        if index.dump_version() != meta.generation {
            return Err(Error::Corrupt(format!(
                "secondary run {} has the wrong generation",
                meta.file
            )));
        }
        index.validate_pages()?;
        runs.push(SecRun {
            meta,
            index: Arc::new(index),
        });
    }
    Ok((SecIdx::paged_runs(generation, runs)?, generation))
}

#[allow(clippy::too_many_arguments)]
fn catch_up_secondary_index(
    blobs: &Path,
    sec: &mut SecIdx,
    index_gen: u64,
    table: &TableSchema,
    def: &IndexDef,
    primary: &PrimaryIdx,
    readers: &SegmentReaders,
    ctx: &DerivedCatchUpContext<'_>,
    budget: usize,
) -> Result<bool> {
    if index_gen == ctx.committed_version {
        return Ok(true);
    }
    if index_gen < table.epoch || index_gen < ctx.safe_floor || index_gen > ctx.committed_version {
        return Ok(false);
    }
    let wanted = def.columns().iter().map(String::as_str).collect::<Vec<_>>();
    let projection = RowProjection::new(Some(table), Some(&wanted));
    let mut apply_pair = |id: &str,
                          old_entry: Option<&VersionEntry>,
                          new_entry: Option<&VersionEntry>|
     -> Result<bool> {
        let old_key = match old_entry {
            Some(entry) if !entry.is_tombstone() => Some(secondary_tuple_key(
                &read_record_kind_keep(blobs, readers, &entry.kind, &projection)?,
                def.columns(),
            )),
            _ => None,
        };
        let new_key = match new_entry {
            Some(entry) if !entry.is_tombstone() => Some(secondary_tuple_key(
                &read_record_kind_keep(blobs, readers, &entry.kind, &projection)?,
                def.columns(),
            )),
            _ => None,
        };
        if old_key != new_key {
            if let Some(old) = old_key {
                sec.remove(&old, id);
            }
            if let Some(new) = new_key {
                sec.add(new, id);
            }
        }
        Ok(sec.delta_memory_bytes() <= budget)
    };

    if index_gen >= ctx.segment_watermark {
        let Some(ids) = ctx.wal_touched.get(&table.name) else {
            return Ok(true);
        };
        let mut key_buf = Vec::new();
        let mut view = primary.table_view(&table.name, &mut key_buf);
        for id in ids {
            let new_entry = view
                .newest(id, ctx.committed_version)?
                .filter(|entry| entry.version > table.epoch);
            if new_entry
                .as_ref()
                .is_none_or(|entry| entry.version <= index_gen)
            {
                continue;
            }
            let old_entry = view
                .newest(id, index_gen)?
                .filter(|entry| entry.version > table.epoch);
            if !apply_pair(id, old_entry.as_ref(), new_entry.as_ref())? {
                return Ok(false);
            }
        }
        return Ok(true);
    }

    let mut within_budget = true;
    primary.visit_table(&table.name, None, |id, versions| {
        let Some(new_entry) = versions.last().filter(|entry| entry.version > table.epoch) else {
            return Ok(true);
        };
        if new_entry.version <= index_gen {
            return Ok(true);
        }
        let old_entry = versions
            .iter()
            .rev()
            .find(|entry| entry.version <= index_gen && entry.version > table.epoch);
        if !apply_pair(id, old_entry, Some(new_entry))? {
            within_budget = false;
            return Ok(false);
        }
        Ok(true)
    })?;
    Ok(within_budget)
}

fn publish_secondary_manifest(
    dir: &Path,
    table: &str,
    index_id: &str,
    generation: u64,
    index: &SecIdx,
) -> Result<()> {
    DerivedRunManifest::new(
        DerivedRunKind::Secondary,
        table,
        index_id,
        generation,
        index.run_metas(),
        [0, 0],
    )
    .publish(&sidx_manifest_path(dir, table, index_id))
}

/// Load immutable secondary runs and catch up incrementally when their
/// generation is at or above the last compaction watermark. A missing,
/// damaged, or overly stale run set is rebuilt from canonical records.
#[allow(clippy::too_many_arguments)]
fn load_or_build_secondary_indexes(
    dir: &Path,
    blobs: &Path,
    catalog: &Catalog,
    index: &PrimaryIdx,
    readers: &SegmentReaders,
    ctx: &DerivedCatchUpContext<'_>,
    read_only: bool,
    memory: &MemoryOptions,
) -> Result<HashMap<(String, String), SecIdx>> {
    let committed_version = ctx.committed_version;
    let catch_up_budget = (memory.index_delta_pool_bytes / 4).max(1);
    let mut out = HashMap::new();
    for table in &catalog.tables {
        for def in &table.indexes {
            let key = secondary_index_key(&table.name, def);
            if let Ok((mut sec, index_gen)) =
                load_secondary_runs_at_most(dir, &table.name, &key.1, committed_version)
            {
                if catch_up_secondary_index(
                    blobs,
                    &mut sec,
                    index_gen,
                    table,
                    def,
                    index,
                    readers,
                    ctx,
                    catch_up_budget,
                )? {
                    out.insert(key, sec);
                    continue;
                }
            }
            if read_only {
                // Correctness is preserved by the primary-index scan
                // fallback. A read-only open never repairs derived data.
                continue;
            }
            let path = sidx_path(dir, &table.name, &key.1);
            let tmp = path.with_extension("sidx.tmp");
            let temp_dir = memory
                .spill_directory
                .clone()
                .unwrap_or_else(|| dir.join(INDEXES_DIR).join("tmp"));
            write_secondary_from_canonical(
                &tmp,
                &temp_dir,
                committed_version,
                memory.maintenance_pool_bytes,
                blobs,
                table,
                def,
                index,
                readers,
            )?;
            fs::rename(&tmp, &path)?;
            fsync_dir(&dir.join(INDEXES_DIR))?;
            let meta = DerivedRunMeta {
                file: path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .expect("secondary path has utf8 filename")
                    .to_owned(),
                level: DERIVED_BASE_LEVEL,
                bytes: fs::metadata(&path)?.len(),
                generation: committed_version,
            };
            let sec = SecIdx::paged_runs(
                committed_version,
                vec![SecRun {
                    meta,
                    index: Arc::new(PagedIndex::open(&path)?),
                }],
            )?;
            publish_secondary_manifest(dir, &table.name, &key.1, committed_version, &sec)?;
            out.insert(key, sec);
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn validate_unique_secondary_from_canonical(
    blobs: &Path,
    schema: &TableSchema,
    def: &IndexDef,
    index: &PrimaryIdx,
    readers: &SegmentReaders,
    table: &str,
    label: &str,
) -> Result<()> {
    let wanted = def.columns().iter().map(String::as_str).collect::<Vec<_>>();
    let projection = RowProjection::new(Some(schema), Some(&wanted));
    let mut seen = HashSet::new();
    index.visit_table(&schema.name, None, |_, versions| {
        let Some(last) = versions.last() else {
            return Ok(true);
        };
        if last.is_tombstone() {
            return Ok(true);
        }
        let record = read_record_kind_keep(blobs, readers, &last.kind, &projection)?;
        if !secondary_key_has_null(&record, def.columns())
            && !seen.insert(secondary_tuple_key(&record, def.columns()))
        {
            return Err(Error::UniqueViolation {
                table: table.into(),
                column: label.into(),
            });
        }
        Ok(true)
    })
}

#[allow(clippy::too_many_arguments)]
fn write_secondary_from_canonical(
    target: &Path,
    temp_dir: &Path,
    dump_version: u64,
    budget: usize,
    blobs: &Path,
    schema: &TableSchema,
    def: &IndexDef,
    index: &PrimaryIdx,
    readers: &SegmentReaders,
) -> Result<()> {
    let mut writer = ExternalPagedWriter::new(target, temp_dir, dump_version, budget)?;
    writer.add(SECONDARY_FORMAT_KEY, SECONDARY_FORMAT_VALUE)?;
    let wanted = def.columns().iter().map(String::as_str).collect::<Vec<_>>();
    let projection = RowProjection::new(Some(schema), Some(&wanted));
    index.visit_table(&schema.name, None, |id, versions| {
        let Some(last) = versions.last() else {
            return Ok(true);
        };
        if last.is_tombstone() {
            return Ok(true);
        }
        let record = read_record_kind_keep(blobs, readers, &last.kind, &projection)?;
        let key = secondary_tuple_key(&record, def.columns());
        writer.add(
            &secondary_pair_key(&key, id),
            &secondary_operation(dump_version, SECONDARY_ADD),
        )?;
        Ok(true)
    })?;
    writer.finish()
}

fn cleanup_orphan_sidx(dir: &Path, catalog: &Catalog) {
    let mut expected = HashSet::new();
    for table in &catalog.tables {
        for def in &table.indexes {
            let index_id = secondary_index_id(def.columns());
            let base = sidx_path(dir, &table.name, &index_id);
            let manifest = sidx_manifest_path(dir, &table.name, &index_id);
            expected.insert(base);
            expected.insert(manifest.clone());
            let Some(files) = DerivedRunManifest::referenced_files(
                &manifest,
                DerivedRunKind::Secondary,
                &table.name,
                &index_id,
            ) else {
                // Unreadable (not absent) manifest: leave this sweep to a
                // later publication instead of deleting live runs.
                return;
            };
            for file in files {
                expected.insert(dir.join(INDEXES_DIR).join(file));
            }
        }
    }
    if let Ok(entries) = fs::read_dir(dir.join(INDEXES_DIR)) {
        for entry in entries.flatten() {
            let path = entry.path();
            let is_file = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.ends_with(".sidx")
                        || name.ends_with(".sidx.runs")
                        || name.ends_with(".sidx.run")
                        || name.ends_with(".sidx.tmp")
                        || name.ends_with(".sidx.run.tmp")
                        || name.ends_with(".sidx.runs.tmp")
                });
            if is_file && !expected.contains(&path) {
                let _ = fs::remove_file(path);
            }
        }
    }
}

fn build_one_vector_index(
    blobs: &Path,
    schema: &TableSchema,
    def: &VectorIndexDef,
    index: &PrimaryIdx,
    readers: &SegmentReaders,
    budget: usize,
) -> Result<VecIdx> {
    let mut vidx = VecIdx::new(def.clone());
    let wanted = [def.column.as_str()];
    let projection = RowProjection::new(Some(schema), Some(&wanted));
    index.visit_table(&schema.name, None, |id, versions| {
        let Some(last) = versions.last() else {
            return Ok(true);
        };
        if last.is_tombstone() {
            return Ok(true);
        }
        let rec = read_record_kind_keep(blobs, readers, &last.kind, &projection)?;
        if let Some(Value::Vector(v)) = rec.get(&def.column) {
            vidx.insert(id, v);
            if vidx.delta_memory_bytes() > budget {
                return Err(Error::MemoryLimit(format!(
                    "building vector index {}.{} exceeds the {budget}-byte maintenance pool; raise memory.maintenance_pool_bytes",
                    schema.name, def.column
                )));
            }
        }
        Ok(true)
    })?;
    Ok(vidx)
}

/// Builds the graph of `def` from canonical data as durable mmap runs at
/// `version`, publishes their manifest and returns the mapped index. The
/// graph in memory is flushed as a run whenever it reaches half of `budget`,
/// so the index can be any size: building it used to need the whole graph
/// resident, and failed with `MemoryLimit` (fencing writes when it was a
/// compaction rebuild) once a table outgrew the maintenance pool. An empty
/// table yields an empty mutable index and writes nothing.
#[allow(clippy::too_many_arguments)]
fn build_vector_index_runs(
    dir: &Path,
    blobs: &Path,
    schema: &TableSchema,
    def: &VectorIndexDef,
    index: &PrimaryIdx,
    readers: &SegmentReaders,
    budget: usize,
    version: u64,
) -> Result<VecIdx> {
    fn flush(
        dir: &Path,
        table: &str,
        def: &VectorIndexDef,
        vidx: &mut VecIdx,
        version: u64,
    ) -> Result<()> {
        // Every flush, the first included, is a named run that only the
        // manifest published at the end makes reachable. The legacy base
        // name would be loaded on its own after an interrupted build, as if
        // it held every vector up to `version`, and the rest would never be
        // caught up.
        let path = dir
            .join(VECTORS_DIR)
            .join(vidx_run_filename(dir, table, &def.column));
        vidx.flush_delta_mmap(&path, table, &def.column, def, version)
    }
    let table = schema.name.as_str();
    let flush_at = (budget / 2).max(1);
    let mut vidx = VecIdx::new(def.clone());
    let wanted = [def.column.as_str()];
    let projection = RowProjection::new(Some(schema), Some(&wanted));
    index.visit_table(table, None, |id, versions| {
        let Some(last) = versions.last() else {
            return Ok(true);
        };
        if last.is_tombstone() {
            return Ok(true);
        }
        let rec = read_record_kind_keep(blobs, readers, &last.kind, &projection)?;
        if let Some(Value::Vector(v)) = rec.get(&def.column) {
            vidx.insert(id, v);
            if vidx.delta_memory_bytes() > flush_at {
                flush(dir, table, def, &mut vidx, version)?;
            }
        }
        Ok(true)
    })?;
    if vidx.total_len() == 0 {
        return Ok(vidx);
    }
    flush(dir, table, def, &mut vidx, version)?;
    fsync_dir(&dir.join(VECTORS_DIR))?;
    publish_vector_manifest(dir, table, &def.column, version, &mut vidx)?;
    cleanup_vector_run_orphans(dir, table, &def.column, &vidx);
    Ok(vidx)
}

fn vidx_path(dir: &Path, table: &str, column: &str) -> PathBuf {
    let key = format!("{table}\u{0}{column}");
    dir.join(VECTORS_DIR)
        .join(format!("{:08x}.vidx", crc32fast::hash(key.as_bytes())))
}

/// Hash stem shared by every file of one vector index (`<stem>.vidx`,
/// `<stem>-<ulid>.vidx.run`, `<stem>.vidx.runs`).
fn vidx_stem(dir: &Path, table: &str, column: &str) -> String {
    vidx_path(dir, table, column)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .expect("vector path has utf8 stem")
        .to_owned()
}

fn vidx_manifest_path(dir: &Path, table: &str, column: &str) -> PathBuf {
    vidx_path(dir, table, column).with_extension("vidx.runs")
}

fn vidx_run_filename(dir: &Path, table: &str, column: &str) -> String {
    format!("{}-{}.vidx.run", vidx_stem(dir, table, column), Ulid::new())
}

/// Stem of a file inside the vectors directory: the part before the first
/// `-` or `.`, which is the index hash for every file this module writes.
fn vidx_file_stem(name: &str) -> &str {
    name.split(['-', '.']).next().unwrap_or(name)
}

/// The run manifest describing `index` as complete up to `generation`, or
/// `None` when the index has no durable runs to describe.
fn vector_manifest_for(
    table: &str,
    column: &str,
    generation: u64,
    index: &VecIdx,
) -> Option<DerivedRunManifest> {
    let metas = index.mapped_run_metas();
    if metas.is_empty() || !index.mapped_runs_are_durable() {
        return None;
    }
    Some(DerivedRunManifest::new(
        DerivedRunKind::Vector,
        table,
        column,
        generation,
        metas,
        [0, 0],
    ))
}

/// Publish the run set of `index` as complete up to `generation`. Callers
/// guarantee the mutable overlay and the frozen generation are empty, so the
/// listed runs hold every vector committed at or before `generation`. An
/// index without durable runs removes any stale manifest instead.
fn publish_vector_manifest(
    dir: &Path,
    table: &str,
    column: &str,
    generation: u64,
    index: &mut VecIdx,
) -> Result<()> {
    let path = vidx_manifest_path(dir, table, column);
    match vector_manifest_for(table, column, generation, index) {
        Some(manifest) => {
            manifest.publish(&path)?;
            index.durable_generation = Some(generation);
            Ok(())
        }
        None => {
            index.durable_generation = None;
            match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.into()),
            }
        }
    }
}

/// Remove `<stem>-*.vidx.run` files of one index that `index` no longer maps.
/// In-flight `.derived-pending` files of the background publisher are not
/// touched; they are renamed into runs only after being written completely.
fn cleanup_vector_run_orphans(dir: &Path, table: &str, column: &str, index: &VecIdx) {
    let stem = vidx_stem(dir, table, column);
    let keep: HashSet<&str> = index.mapped_run_files().collect();
    let Ok(entries) = fs::read_dir(dir.join(VECTORS_DIR)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.ends_with(".vidx.run") && vidx_file_stem(name) == stem && !keep.contains(name) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Smallest number of comparably sized runs a background merge folds into one
/// graph, and the live-size ratio within which runs count as comparable.
/// Size tiering keeps the total re-insertion work at O(n log n) over an
/// index's life while bounding the runs a search visits to a few per tier.
const VECTOR_RUN_MERGE_FANOUT: usize = 4;
const VECTOR_RUN_MERGE_RATIO: usize = 2;

/// A background derived publication needs at least this share of the
/// index-delta pool in derived deltas; see the soft trigger in the commit
/// path. Four runs of this size fit one merge within half the maintenance
/// pool at the default profile.
const DERIVED_PUBLICATION_MIN_DIVISOR: u64 = 16;

/// Resident bytes of a rebuilt graph per on-disk byte of the runs it merges,
/// as measured on 64- and 384-dimensional f32 and int8 graphs (1.03-1.22x
/// the true footprint). The build itself may grow to 3/2 of the estimate
/// before it is abandoned.
const VECTOR_MERGE_ESTIMATE_NUM: usize = 5;
const VECTOR_MERGE_ESTIMATE_DEN: usize = 4;

/// The share of the maintenance pool one merge may reserve. Leaving the rest
/// keeps explicit maintenance able to start within one merge, and bounds the
/// transient overdraft when a frozen heap is accounted alongside a merge.
fn vector_merge_budget(shared: &Shared) -> usize {
    shared.opts.memory.maintenance_pool_bytes / 2
}

fn vector_merge_estimate(run: &MappedRunSummary) -> usize {
    (run.bytes as usize)
        .checked_div(run.nodes)
        .map_or(0, |per_node| {
            per_node
                .saturating_mul(run.live)
                .saturating_mul(VECTOR_MERGE_ESTIMATE_NUM)
                / VECTOR_MERGE_ESTIMATE_DEN
        })
}

/// Runs one background merge will rebuild, chosen from `runs` (any order).
/// Runs are sorted by live vectors and grouped while each stays within
/// `VECTOR_RUN_MERGE_RATIO` of the group's smallest member; the first group
/// with at least `VECTOR_RUN_MERGE_FANOUT` members whose merged graph fits
/// `budget` is returned with its estimate. Runs without live vectors are pure
/// garbage and merge with anything; runs in `rejected` are never considered.
fn select_vector_merge_group(
    runs: &[MappedRunSummary],
    budget: usize,
    rejected: &HashSet<String>,
) -> Option<(Vec<String>, usize)> {
    let mut order: Vec<&MappedRunSummary> = runs
        .iter()
        .filter(|run| !run.file.is_empty() && !rejected.contains(&run.file))
        .collect();
    order.sort_by_key(|run| run.live);
    let mut start = 0;
    while start < order.len() {
        let floor = order[start].live.max(1);
        let mut end = start + 1;
        while end < order.len() && order[end].live <= floor.saturating_mul(VECTOR_RUN_MERGE_RATIO) {
            end += 1;
        }
        let group = &order[start..end];
        if group.len() >= VECTOR_RUN_MERGE_FANOUT {
            let mut chosen = Vec::new();
            let mut total = 0usize;
            for run in group {
                let bytes = vector_merge_estimate(run);
                if total.saturating_add(bytes) > budget {
                    break;
                }
                total += bytes;
                chosen.push(run.file.clone());
            }
            if chosen.len() >= VECTOR_RUN_MERGE_FANOUT {
                return Some((chosen, total));
            }
        }
        start = end;
    }
    None
}

/// Everything a background merge needs, captured under one state lock.
struct VectorMergePlan {
    key: (String, String),
    def: VectorIndexDef,
    /// `(file, live labels)` per selected run.
    selected: Vec<(String, LiveLabels)>,
    bytes_read: u64,
    /// Resident bytes the rebuilt graph is expected to need; reserved from
    /// the maintenance pool while it is built.
    estimate_bytes: usize,
    /// Commit version the live snapshot reflects; the merged run is stamped
    /// with it, since every vector it holds committed at or before it.
    snapshot_version: u64,
}

fn vector_merge_target(
    state: &State,
    budget: usize,
    rejected: &HashSet<String>,
) -> Option<((String, String), Vec<String>, usize)> {
    state.vector.iter().find_map(|(key, index)| {
        let index = index.read();
        if index.durable_generation.is_none() || !index.mapped_runs_are_durable() {
            return None;
        }
        select_vector_merge_group(&index.mapped_run_summaries(), budget, rejected)
            .map(|(files, estimate)| (key.clone(), files, estimate))
    })
}

fn vector_merge_needed(shared: &Shared) -> bool {
    if shared.opts.read_only {
        return false;
    }
    let rejected = shared.vector_merge_rejected.lock_unpoisoned();
    vector_merge_target(
        &shared.state.read().unwrap(),
        vector_merge_budget(shared),
        &rejected,
    )
    .is_some()
}

fn maybe_schedule_vector_merge(shared: &Shared) {
    if !vector_merge_needed(shared)
        || shared
            .vector_merge_scheduled
            .compare_exchange(false, true, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
            .is_err()
    {
        return;
    }
    let sent = shared
        .maintenance_tx
        .lock_unpoisoned()
        .as_ref()
        .is_some_and(|sender| sender.send(MaintenanceJob::MergeVectorRuns).is_ok());
    if !sent {
        shared
            .vector_merge_scheduled
            .store(false, AtomicOrdering::Release);
    }
}

fn plan_vector_merge(shared: &Shared) -> Option<VectorMergePlan> {
    let rejected = shared.vector_merge_rejected.lock_unpoisoned().clone();
    let state = shared.state.read().unwrap();
    let (key, files, estimate_bytes) =
        vector_merge_target(&state, vector_merge_budget(shared), &rejected)?;
    let index = state.vector.get(&key)?.read();
    let def = state
        .catalog
        .table(&key.0)?
        .vector_indexes
        .iter()
        .find(|def| def.column == key.1)?
        .clone();
    let live = index.live_labels_of(&files)?;
    let bytes_read = index
        .mapped_run_summaries()
        .iter()
        .filter(|run| files.contains(&run.file))
        .map(|run| run.bytes)
        .sum();
    Some(VectorMergePlan {
        key,
        def,
        selected: files.into_iter().zip(live).collect(),
        bytes_read,
        estimate_bytes,
        snapshot_version: state.committed_version,
    })
}

/// Rebuild the planned runs into one durable graph without holding any lock.
/// Returns the new run's path and mapping, or `None` when no live vector
/// remained (the old runs are then simply dropped).
fn build_vector_merge(
    shared: &Arc<Shared>,
    plan: &VectorMergePlan,
) -> Result<Option<(PathBuf, VecIdx)>> {
    // Only the memory is reserved, at the planner's estimate: a merge shares
    // the pool with frozen heaps and never takes the maintenance exclusion,
    // so commits scheduling a checkpoint or publication do not wait for it.
    let pool = shared.opts.memory.maintenance_pool_bytes;
    let reserve = plan.estimate_bytes.clamp(1, pool);
    let _memory = shared
        .memory_governor
        .acquire(MemoryPool::Maintenance, reserve);
    let hard_limit = (plan.estimate_bytes / 2)
        .saturating_mul(3)
        .clamp(reserve, pool);
    let vectors_dir = shared.dir.join(VECTORS_DIR);
    let (table, column) = (&plan.key.0, &plan.key.1);
    let merged = match VecIdx::merge_runs_from_files(
        &vectors_dir,
        table,
        column,
        &plan.def,
        &plan.selected,
        hard_limit,
    ) {
        Ok(merged) => merged,
        Err(error @ Error::MemoryLimit(_)) => {
            // The estimate was too low for this data. Leave these runs alone
            // for the rest of the process rather than rebuilding them again.
            shared
                .vector_merge_rejected
                .lock_unpoisoned()
                .extend(plan.selected.iter().map(|(file, _)| file.clone()));
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    if merged.total_len() == 0 {
        return Ok(None);
    }
    let file = vidx_run_filename(&shared.dir, table, column);
    let path = vectors_dir.join(&file);
    let tmp = vectors_dir.join(format!("{file}.tmp"));
    if let Err(error) = merged.dump_file(&tmp, table, column, &plan.def, plan.snapshot_version) {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    fs::rename(&tmp, &path)?;
    fsync_dir(&vectors_dir)?;
    let (loaded, version) = match VecIdx::load_mmap_file(&path, table, column, &plan.def) {
        Ok(loaded) => loaded,
        Err(error) => {
            let _ = fs::remove_file(&path);
            return Err(error);
        }
    };
    if version != plan.snapshot_version {
        let _ = fs::remove_file(&path);
        return Err(Error::Corrupt(
            "merged vector run has the wrong generation".into(),
        ));
    }
    Ok(Some((path, loaded)))
}

/// Swap the planned runs for the merged graph and republish the manifest.
/// Returns `false` when the index's run set changed since the plan.
fn publish_vector_merge(
    shared: &Arc<Shared>,
    plan: &VectorMergePlan,
    built: Option<(PathBuf, VecIdx)>,
) -> Result<bool> {
    let (new_path, merged) = match built {
        Some((path, merged)) => (Some(path), Some(merged)),
        None => (None, None),
    };
    let files: Vec<String> = plan.selected.iter().map(|(file, _)| file.clone()).collect();
    let _publication = shared.derived_manifest_publication.lock_unpoisoned();
    // Held while the manifest is written, so this replacement can never
    // overtake a compaction rebuild that replaced the whole run set.
    let _commit = shared.commit.lock();
    let manifest = {
        let state = shared.state.write().unwrap();
        let replaced = state
            .vector
            .get(&plan.key)
            .is_some_and(|index| index.write().replace_mapped_runs(&files, merged));
        if !replaced {
            drop(state);
            if let Some(path) = new_path {
                let _ = fs::remove_file(path);
            }
            return Ok(false);
        }
        state.vector.get(&plan.key).and_then(|index| {
            let index = index.read();
            index.durable_generation.and_then(|generation| {
                vector_manifest_for(&plan.key.0, &plan.key.1, generation, &index)
            })
        })
    };
    // The old runs may only disappear once no on-disk manifest lists them:
    // either the replacement manifest was published, or the index had no
    // durable manifest to begin with. Otherwise leave them for the orphan
    // sweep of the next publication rather than forcing a rebuild on open.
    let durable_manifest = shared
        .state
        .read()
        .unwrap()
        .vector
        .get(&plan.key)
        .and_then(|index| index.read().durable_generation)
        .is_some();
    let published = match manifest {
        Some(manifest) => {
            manifest.publish(&vidx_manifest_path(&shared.dir, &plan.key.0, &plan.key.1))?;
            true
        }
        None => !durable_manifest,
    };
    if published {
        let vectors_dir = shared.dir.join(VECTORS_DIR);
        for file in &files {
            let _ = fs::remove_file(vectors_dir.join(file));
        }
    }
    Ok(true)
}

/// One background merge: plan under the state lock, rebuild without it,
/// publish under the commit mutex. `Ok(false)` means nothing was merged.
fn merge_one_vector_run_group(shared: &Arc<Shared>) -> Result<bool> {
    let started = Instant::now();
    let Some(plan) = plan_vector_merge(shared) else {
        return Ok(false);
    };
    let built = build_vector_merge(shared, &plan)?;
    let bytes_written = built
        .as_ref()
        .and_then(|(path, _)| fs::metadata(path).ok())
        .map_or(0, |metadata| metadata.len());
    if !publish_vector_merge(shared, &plan, built)? {
        return Ok(false);
    }
    shared
        .vector_run_merge_count
        .fetch_add(1, AtomicOrdering::Relaxed);
    shared.vector_run_merge_nanos.fetch_add(
        started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
        AtomicOrdering::Relaxed,
    );
    shared
        .vector_run_merge_bytes_read
        .fetch_add(plan.bytes_read, AtomicOrdering::Relaxed);
    shared
        .vector_run_merge_bytes_written
        .fetch_add(bytes_written, AtomicOrdering::Relaxed);
    Ok(true)
}

/// Remove every file of a dropped vector index.
fn remove_vector_index_files(dir: &Path, table: &str, column: &str) {
    let stem = vidx_stem(dir, table, column);
    let _ = fs::remove_file(vidx_manifest_path(dir, table, column));
    let _ = fs::remove_file(vidx_path(dir, table, column));
    let Ok(entries) = fs::read_dir(dir.join(VECTORS_DIR)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|name| name.ends_with(".vidx.run") && vidx_file_stem(name) == stem)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Map the durable run set described by the index's manifest. Returns the
/// assembled index with the generations of its oldest run and of the
/// manifest, or `None` when anything is missing or inconsistent, in which
/// case the caller falls back to the legacy base file or a rebuild.
fn load_vector_run_set(
    dir: &Path,
    table: &str,
    def: &VectorIndexDef,
    committed_version: u64,
) -> Option<(VecIdx, u64, u64)> {
    let manifest = DerivedRunManifest::load_at_most(
        &vidx_manifest_path(dir, table, &def.column),
        DerivedRunKind::Vector,
        table,
        &def.column,
        committed_version,
    )
    .ok()?;
    let first = manifest.runs.first()?;
    let vectors_dir = dir.join(VECTORS_DIR);
    let mut runs = Vec::with_capacity(manifest.runs.len());
    let mut previous = 0u64;
    for meta in &manifest.runs {
        // A merged run is stamped with the commit version of its snapshot,
        // which can exceed the manifest generation; only a run from a
        // rolled-back future is rejected.
        if meta.generation < previous || meta.generation > committed_version {
            return None;
        }
        previous = meta.generation;
        let (run, version) =
            VecIdx::load_mmap_file(&vectors_dir.join(&meta.file), table, &def.column, def).ok()?;
        if version != meta.generation {
            return None;
        }
        runs.push(run);
    }
    let mut index = VecIdx::from_mapped_runs(def, runs);
    index.durable_generation = Some(manifest.generation);
    // A merge can stamp the oldest surviving run with its snapshot version,
    // which exceeds the generation the manifest was republished at. Catch-up
    // must start where the *manifest* guarantees completeness, or the commits
    // in between would never be examined.
    Some((
        index,
        first.generation.min(manifest.generation),
        manifest.generation,
    ))
}

/// On open: load each persisted graph if valid, catching up incrementally
/// with everything committed after the dump; otherwise rebuild from scratch.
#[allow(clippy::too_many_arguments)]
fn load_or_build_vector_indexes(
    dir: &Path,
    blobs: &Path,
    catalog: &Catalog,
    index: &PrimaryIdx,
    readers: &SegmentReaders,
    committed_version: u64,
    read_only: bool,
    memory: &MemoryOptions,
) -> Result<HashMap<(String, String), VecIdx>> {
    let mut out: HashMap<(String, String), VecIdx> = HashMap::new();
    for table in &catalog.tables {
        for def in &table.vector_indexes {
            let schema_epoch = table.epoch;
            // Preferred: the complete durable run set from the manifest.
            // Fallback: the legacy single base file. Either way, everything
            // committed after the loaded generation is replayed below.
            let loaded =
                load_vector_run_set(dir, &table.name, def, committed_version).or_else(|| {
                    let path = vidx_path(dir, &table.name, &def.column);
                    let file = File::open(&path).ok()?;
                    // SAFETY: the dump is immutable while this process owns
                    // the database lock; writers publish a different temp
                    // inode and rename it only after the map has been dropped.
                    let bytes = unsafe { MmapOptions::new().map(&file) }.ok()?;
                    let is_mmap_format = bytes
                        .get(8..12)
                        .is_some_and(|format| format == 4u32.to_le_bytes());
                    let (mut vidx, dump_version) = if is_mmap_format {
                        drop(bytes);
                        VecIdx::load_mmap_file(&path, &table.name, &def.column, def).ok()?
                    } else {
                        VecIdx::load_bytes(&bytes, &table.name, &def.column, def).ok()?
                    };
                    vidx.durable_generation = Some(dump_version);
                    // A dump "from the future" can exist after a manifest.prev
                    // rollback; it must be discarded, not caught up.
                    (dump_version <= committed_version).then_some((
                        vidx,
                        dump_version,
                        dump_version,
                    ))
                });
            let vidx = match loaded {
                Some((mut vidx, floor, ceiling)) => {
                    if !read_only {
                        cleanup_vector_run_orphans(dir, &table.name, &def.column, &vidx);
                    }
                    catch_up_vector_index(
                        blobs,
                        &mut vidx,
                        VectorCatchUp {
                            floor,
                            ceiling,
                            committed_version,
                            schema_epoch,
                            read_only,
                        },
                        table,
                        def,
                        index,
                        readers,
                        dir,
                        memory.index_delta_pool_bytes,
                    )?;
                    vidx
                }
                None if read_only => build_one_vector_index(
                    blobs,
                    table,
                    def,
                    index,
                    readers,
                    memory.maintenance_pool_bytes,
                )?,
                None => build_vector_index_runs(
                    dir,
                    blobs,
                    table,
                    def,
                    index,
                    readers,
                    memory.maintenance_pool_bytes,
                    committed_version,
                )?,
            };
            let retained = out
                .values()
                .map(VecIdx::delta_memory_bytes)
                .sum::<usize>()
                .saturating_add(vidx.delta_memory_bytes());
            if retained > memory.index_delta_pool_bytes {
                return Err(Error::MemoryLimit(format!(
                    "vector index deltas need an estimated {retained} bytes, exceeding memory.index_delta_pool_bytes ({})",
                    memory.index_delta_pool_bytes
                )));
            }
            out.insert((table.name.clone(), def.column.clone()), vidx);
        }
    }
    Ok(out)
}

/// Where a loaded run set stands relative to the canonical data.
struct VectorCatchUp {
    /// Generation of the oldest run: nothing at or below it needs a look.
    floor: u64,
    /// Generation the run set covers completely (the manifest generation, or
    /// the dump version of a legacy base, in which case it equals `floor`).
    ceiling: u64,
    /// Version the catch-up brings the index to.
    committed_version: u64,
    /// Versions at or below the table epoch belong to a dropped incarnation.
    schema_epoch: u64,
    read_only: bool,
}

/// Re-apply everything committed after the loaded runs: changed/deleted
/// records, records that lost their vector while the runs were written, and
/// mapped ids whose canonical data was compacted away since.
#[allow(clippy::too_many_arguments)]
fn catch_up_vector_index(
    blobs: &Path,
    vidx: &mut VecIdx,
    bounds: VectorCatchUp,
    schema: &TableSchema,
    def: &VectorIndexDef,
    index: &PrimaryIdx,
    readers: &SegmentReaders,
    dir: &Path,
    budget: usize,
) -> Result<()> {
    let VectorCatchUp {
        floor,
        ceiling,
        committed_version,
        schema_epoch,
        read_only,
    } = bounds;
    let table = schema.name.as_str();
    let wanted = [def.column.as_str()];
    let projection = RowProjection::new(Some(schema), Some(&wanted));
    let mut liveness = vidx.begin_liveness();
    let mut flushed = false;
    index.visit_table(table, None, |id, versions| {
        let Some(last) = versions.last() else {
            return Ok(true);
        };
        if last.version > schema_epoch && !last.is_tombstone() {
            vidx.mark_alive(id, &mut liveness);
        }
        if last.version <= floor {
            return Ok(true);
        }
        if last.version <= ceiling {
            // Changed while the durable runs were being written. A vector
            // committed at this version lives in a run at least as new as the
            // change; otherwise the record lost its vector (or was deleted)
            // and the copy an older run still holds must go.
            if !vidx.mapped_holds_since(id, last.version) {
                vidx.remove(id);
            }
            return Ok(true);
        }
        if last.is_tombstone() {
            vidx.remove(id);
            return Ok(true);
        }
        let rec = read_record_kind_keep(blobs, readers, &last.kind, &projection)?;
        match rec.get(&def.column) {
            Some(Value::Vector(v)) => vidx.insert(id, v),
            _ => vidx.remove(id),
        }
        if vidx.delta_memory_bytes() >= budget {
            // Runs flushed mid-walk are stamped with the version the whole
            // catch-up reaches: every vector they hold committed at or before
            // it, which is the invariant `mapped_holds_since` relies on.
            let run = dir
                .join(VECTORS_DIR)
                .join(vidx_run_filename(dir, table, &def.column));
            vidx.flush_delta_mmap(&run, table, &def.column, def, committed_version)?;
            flushed = true;
        }
        Ok(true)
    })?;
    vidx.remove_unmarked(&liveness);
    if flushed && !read_only {
        // Make the replayed work durable, or the next open repeats it: flush
        // the remainder so the runs alone cover `committed_version`.
        let run = dir
            .join(VECTORS_DIR)
            .join(vidx_run_filename(dir, table, &def.column));
        vidx.flush_delta_mmap(&run, table, &def.column, def, committed_version)?;
        publish_vector_manifest(dir, table, &def.column, committed_version, vidx)?;
        fsync_dir(&dir.join(VECTORS_DIR))?;
    }
    Ok(())
}

/// Remove vector files (base, runs, manifests, temporaries) that no longer
/// correspond to a cataloged index. Files of live indexes are left alone:
/// their stale runs are pruned by `cleanup_vector_run_orphans` at points
/// where the mapped set is known.
fn cleanup_orphan_vidx(dir: &Path, catalog: &Catalog) {
    let expected: HashSet<String> = catalog
        .tables
        .iter()
        .flat_map(|t| {
            t.vector_indexes
                .iter()
                .map(|d| vidx_stem(dir, &t.name, &d.column))
        })
        .collect();
    if let Ok(entries) = fs::read_dir(dir.join(VECTORS_DIR)) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let managed = name.ends_with(".vidx")
                || name.ends_with(".vidx.run")
                || name.ends_with(".vidx.runs");
            // Temporaries are only written under the commit mutex or before
            // the workers start, so any that survive here are leftovers.
            if name.ends_with(".tmp") || (managed && !expected.contains(vidx_file_stem(name))) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

fn tidx_path(dir: &Path, table: &str, column: &str) -> PathBuf {
    let key = format!("{table}\u{0}{column}");
    dir.join(INDEXES_DIR)
        .join(format!("{:08x}.tidx", crc32fast::hash(key.as_bytes())))
}

fn tidx_manifest_path(dir: &Path, table: &str, column: &str) -> PathBuf {
    tidx_path(dir, table, column).with_extension("tidx.runs")
}

fn tidx_run_filename(dir: &Path, table: &str, column: &str, level: u8) -> String {
    let stem = tidx_path(dir, table, column)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .expect("text path has utf8 stem")
        .to_owned();
    format!("{stem}-L{level}-{}.tidx.run", Ulid::new())
}

fn load_text_runs_at_most(
    dir: &Path,
    table: &str,
    column: &str,
    spec: TextSpec,
    committed_version: u64,
) -> Result<(TextIdx, u64)> {
    let manifest = DerivedRunManifest::load_at_most(
        &tidx_manifest_path(dir, table, column),
        DerivedRunKind::Text,
        table,
        column,
        committed_version,
    )?;
    let generation = manifest.generation;
    let mut seen = HashSet::new();
    let mut runs = Vec::with_capacity(manifest.runs.len());
    for meta in manifest.runs {
        if !seen.insert(meta.file.clone()) {
            return Err(Error::Corrupt(
                "text run manifest: duplicate filename".into(),
            ));
        }
        let path = dir.join(INDEXES_DIR).join(&meta.file);
        if fs::metadata(&path)?.len() != meta.bytes {
            return Err(Error::Corrupt(format!(
                "text run {} has the wrong length",
                meta.file
            )));
        }
        let index = PagedIndex::open(&path)?;
        if index.dump_version() != meta.generation {
            return Err(Error::Corrupt(format!(
                "text run {} has the wrong generation",
                meta.file
            )));
        }
        index.validate_pages()?;
        runs.push(TextRun {
            meta,
            index: Arc::new(index),
        });
    }
    Ok((
        TextIdx::paged_runs(spec, generation, runs, manifest.aux[0], manifest.aux[1])?,
        generation,
    ))
}

#[allow(clippy::too_many_arguments)]
fn catch_up_text_index(
    blobs: &Path,
    text: &mut TextIdx,
    index_gen: u64,
    table: &TableSchema,
    column: &str,
    primary: &PrimaryIdx,
    readers: &SegmentReaders,
    ctx: &DerivedCatchUpContext<'_>,
    budget: usize,
) -> Result<bool> {
    if index_gen == ctx.committed_version {
        return Ok(true);
    }
    if index_gen < table.epoch || index_gen < ctx.safe_floor || index_gen > ctx.committed_version {
        return Ok(false);
    }
    let wanted = [column];
    let projection = RowProjection::new(Some(table), Some(&wanted));
    let mut apply_pair = |id: &str,
                          old_entry: Option<&VersionEntry>,
                          new_entry: Option<&VersionEntry>|
     -> Result<bool> {
        let old_text = match old_entry {
            Some(entry) if !entry.is_tombstone() => {
                match read_record_kind_keep(blobs, readers, &entry.kind, &projection)?.get(column) {
                    Some(Value::Text(s)) => Some(s.clone()),
                    _ => None,
                }
            }
            _ => None,
        };
        let new_text = match new_entry {
            Some(entry) if !entry.is_tombstone() => {
                match read_record_kind_keep(blobs, readers, &entry.kind, &projection)?.get(column) {
                    Some(Value::Text(s)) => Some(s.clone()),
                    _ => None,
                }
            }
            _ => None,
        };
        if old_text != new_text {
            if let Some(old) = old_text {
                text.remove(id, &old);
            }
            if let Some(new) = new_text {
                text.add(id, &new);
            }
        }
        Ok(text.delta_memory_bytes() <= budget)
    };

    if index_gen >= ctx.segment_watermark {
        let Some(ids) = ctx.wal_touched.get(&table.name) else {
            return Ok(true);
        };
        let mut key_buf = Vec::new();
        let mut view = primary.table_view(&table.name, &mut key_buf);
        for id in ids {
            let new_entry = view
                .newest(id, ctx.committed_version)?
                .filter(|entry| entry.version > table.epoch);
            if new_entry
                .as_ref()
                .is_none_or(|entry| entry.version <= index_gen)
            {
                continue;
            }
            let old_entry = view
                .newest(id, index_gen)?
                .filter(|entry| entry.version > table.epoch);
            if !apply_pair(id, old_entry.as_ref(), new_entry.as_ref())? {
                return Ok(false);
            }
        }
        return Ok(true);
    }

    let mut within_budget = true;
    primary.visit_table(&table.name, None, |id, versions| {
        let Some(new_entry) = versions.last().filter(|entry| entry.version > table.epoch) else {
            return Ok(true);
        };
        if new_entry.version <= index_gen {
            return Ok(true);
        }
        let old_entry = versions
            .iter()
            .rev()
            .find(|entry| entry.version <= index_gen && entry.version > table.epoch);
        if !apply_pair(id, old_entry, Some(new_entry))? {
            within_budget = false;
            return Ok(false);
        }
        Ok(true)
    })?;
    Ok(within_budget)
}

fn publish_text_manifest(
    dir: &Path,
    table: &str,
    column: &str,
    generation: u64,
    index: &TextIdx,
) -> Result<()> {
    let (doc_count, total_len) = index.doc_stats();
    DerivedRunManifest::new(
        DerivedRunKind::Text,
        table,
        column,
        generation,
        index.run_metas(),
        [doc_count, total_len],
    )
    .publish(&tidx_manifest_path(dir, table, column))
}

#[allow(clippy::too_many_arguments)]
fn load_or_build_text_indexes(
    dir: &Path,
    blobs: &Path,
    catalog: &Catalog,
    index: &PrimaryIdx,
    readers: &SegmentReaders,
    ctx: &DerivedCatchUpContext<'_>,
    read_only: bool,
    memory: &MemoryOptions,
) -> Result<HashMap<(String, String), TextIdx>> {
    let committed_version = ctx.committed_version;
    let catch_up_budget = (memory.index_delta_pool_bytes / 4).max(1);
    let mut out = HashMap::new();
    for table in &catalog.tables {
        for def in &table.text_indexes {
            let key = (table.name.clone(), def.column.clone());
            if let Ok((mut text, index_gen)) =
                load_text_runs_at_most(dir, &table.name, &def.column, def.spec(), committed_version)
            {
                if catch_up_text_index(
                    blobs,
                    &mut text,
                    index_gen,
                    table,
                    &def.column,
                    index,
                    readers,
                    ctx,
                    catch_up_budget,
                )? {
                    out.insert(key, text);
                    continue;
                }
            }
            if read_only {
                out.insert(
                    key,
                    build_one_text_index(
                        blobs,
                        table,
                        &def.column,
                        def.spec(),
                        index,
                        readers,
                        memory.index_delta_pool_bytes,
                    )?,
                );
                continue;
            }
            let path = tidx_path(dir, &table.name, &def.column);
            let tmp = path.with_extension("tidx.tmp");
            let temp_dir = memory
                .spill_directory
                .clone()
                .unwrap_or_else(|| dir.join(INDEXES_DIR).join("tmp"));
            let result = write_text_from_canonical(
                &tmp,
                &temp_dir,
                committed_version,
                memory.maintenance_pool_bytes,
                def.spec(),
                blobs,
                table,
                &def.column,
                index,
                readers,
            );
            let (doc_count, total_len) = match result {
                Ok(stats) => stats,
                Err(error) => {
                    let _ = fs::remove_file(&tmp);
                    return Err(error);
                }
            };
            fs::rename(&tmp, &path)?;
            fsync_dir(&dir.join(INDEXES_DIR))?;
            let meta = DerivedRunMeta {
                file: path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .expect("text path has utf8 filename")
                    .to_owned(),
                level: DERIVED_BASE_LEVEL,
                bytes: fs::metadata(&path)?.len(),
                generation: committed_version,
            };
            let text = TextIdx::paged_runs(
                def.spec(),
                committed_version,
                vec![TextRun {
                    meta,
                    index: Arc::new(PagedIndex::open(&path)?),
                }],
                doc_count,
                total_len,
            )?;
            publish_text_manifest(dir, &table.name, &def.column, committed_version, &text)?;
            out.insert(key, text);
        }
    }
    Ok(out)
}

fn build_one_text_index(
    blobs: &Path,
    schema: &TableSchema,
    column: &str,
    spec: TextSpec,
    index: &PrimaryIdx,
    readers: &SegmentReaders,
    budget: usize,
) -> Result<TextIdx> {
    let mut out = TextIdx::new(spec);
    let wanted = [column];
    let projection = RowProjection::new(Some(schema), Some(&wanted));
    index.visit_table(&schema.name, None, |id, versions| {
        let Some(last) = versions.last() else {
            return Ok(true);
        };
        if last.is_tombstone() {
            return Ok(true);
        }
        let record = read_record_kind_keep(blobs, readers, &last.kind, &projection)?;
        if let Some(Value::Text(text)) = record.get(column) {
            out.add(id, text);
            if out.delta_memory_bytes() > budget {
                return Err(Error::MemoryLimit(format!(
                    "read-only text-index recovery for {}.{column} exceeds memory.index_delta_pool_bytes ({budget}); open writable once to rebuild its mmap index",
                    schema.name
                )));
            }
        }
        Ok(true)
    })?;
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn write_text_from_canonical(
    target: &Path,
    temp_dir: &Path,
    dump_version: u64,
    budget: usize,
    spec: TextSpec,
    blobs: &Path,
    schema: &TableSchema,
    column: &str,
    index: &PrimaryIdx,
    readers: &SegmentReaders,
) -> Result<(u64, u64)> {
    let mut writer = ExternalPagedWriter::new(target, temp_dir, dump_version, budget)?;
    TextIdx::write_format(&mut writer, spec)?;
    let wanted = [column];
    let projection = RowProjection::new(Some(schema), Some(&wanted));
    let mut doc_count = 0u64;
    let mut total_len = 0u64;
    index.visit_table(&schema.name, None, |id, versions| {
        let Some(last) = versions.last() else {
            return Ok(true);
        };
        if last.is_tombstone() {
            return Ok(true);
        }
        let record = read_record_kind_keep(blobs, readers, &last.kind, &projection)?;
        if let Some(Value::Text(text)) = record.get(column) {
            if let Some(len) = TextIdx::write_document(&mut writer, spec, id, text, dump_version)? {
                doc_count += 1;
                total_len += len as u64;
            }
        }
        Ok(true)
    })?;
    writer.finish()?;
    Ok((doc_count, total_len))
}

fn cleanup_orphan_tidx(dir: &Path, catalog: &Catalog) {
    let mut expected = HashSet::new();
    for table in &catalog.tables {
        for def in &table.text_indexes {
            let base = tidx_path(dir, &table.name, &def.column);
            let manifest = tidx_manifest_path(dir, &table.name, &def.column);
            expected.insert(base);
            expected.insert(manifest.clone());
            let Some(files) = DerivedRunManifest::referenced_files(
                &manifest,
                DerivedRunKind::Text,
                &table.name,
                &def.column,
            ) else {
                // Unreadable (not absent) manifest: leave this sweep to a
                // later publication instead of deleting live runs.
                return;
            };
            for file in files {
                expected.insert(dir.join(INDEXES_DIR).join(file));
            }
        }
    }
    if let Ok(entries) = fs::read_dir(dir.join(INDEXES_DIR)) {
        for entry in entries.flatten() {
            let path = entry.path();
            let is_file = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.ends_with(".tidx")
                        || name.ends_with(".tidx.runs")
                        || name.ends_with(".tidx.run")
                        || name.ends_with(".tidx.tmp")
                        || name.ends_with(".tidx.run.tmp")
                        || name.ends_with(".tidx.runs.tmp")
                });
            if is_file && !expected.contains(&path) {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Runs `f` over the payload behind `kind` without copying it: resident
/// payloads are borrowed from the delta and segment payloads from the mapped
/// file. Tombstones yield `None`.
fn with_payload<R>(
    readers: &SegmentReaders,
    kind: &VKind,
    f: impl FnOnce(&[u8]) -> Result<R>,
) -> Result<Option<R>> {
    match kind {
        VKind::MemPut(p) => f(p).map(Some),
        VKind::SegPut {
            segment,
            payload_offset,
            payload_len,
        } => {
            let reader = readers
                .get(segment)
                .ok_or_else(|| Error::Corrupt(format!("missing segment {segment}")))?;
            reader
                .with_payload(*payload_offset, *payload_len, f)
                .map(Some)
        }
        VKind::MemTombstone | VKind::SegTombstone => Ok(None),
    }
}

fn payload_bytes(readers: &SegmentReaders, kind: &VKind) -> Result<Option<Vec<u8>>> {
    with_payload(readers, kind, |bytes| Ok(bytes.to_vec()))
}

/// Legacy logical scan used by tolerant read-only opens. Normal read-write
/// databases use `find_eq_streaming`, which walks segment files sequentially
/// and only materializes matching records.
fn find_eq_via_primary_index(
    st: &State,
    table: &str,
    column: &str,
    value: &Value,
    out: &mut Vec<(String, Record)>,
) -> Result<()> {
    let schema = st
        .catalog
        .table(table)
        .ok_or_else(|| Error::TableNotFound(table.into()))?;
    let epoch = schema.epoch;
    let implicit_id = schema.has_implicit_id();
    let projection = RowProjection::all(Some(schema));
    st.index.visit_table(table, None, |id, versions| {
        let Some(last) = versions.iter().rev().find(|entry| entry.version > epoch) else {
            return Ok(true);
        };
        if last.is_tombstone() {
            return Ok(true);
        }
        let rec = read_record_kind_keep(&st.blobs, &st.readers, &last.kind, &projection)?;
        if rec.get(column) == Some(value) {
            let mut rec = rec;
            if implicit_id {
                rec.insert(ID_COLUMN, Value::Text(id.to_owned()));
            }
            out.push((id.to_owned(), rec));
        }
        Ok(true)
    })?;
    Ok(())
}

/// Equality scan for an unindexed column. Immutable segments are visited in
/// file order through a buffered reader. For every latest visible record we
/// decode only the predicate column; a full Record is built only on a match.
/// Latest MemPut records are evaluated from their already-encoded payloads.
fn find_eq_streaming(
    st: &State,
    table: &str,
    column: &str,
    value: &Value,
    out: &mut Vec<(String, Record)>,
) -> Result<()> {
    let predicate = encoded_eq_predicate(st, table, column, value);
    // Only a table without a declared `id` needs the physical key surfaced;
    // adding it to a row that already has an `id` column would shadow the
    // declared value and copy the row's shared column names.
    let implicit_id = st
        .catalog
        .table(table)
        .is_some_and(TableSchema::has_implicit_id);
    let projection = RowProjection::all(st.catalog.table(table));
    for meta in &st.segments {
        scan_segment_for_eq(st, meta, table, &predicate, &projection, implicit_id, out)?;
    }

    // Segment entries have already been visited above. Only the bounded
    // resident delta can contain committed payloads that are not in a segment;
    // walking `visit_table` here would pointlessly merge every immutable
    // primary run and double-scan the complete database.
    let mut seen_active = HashSet::new();
    let resident_tables = [
        st.index.delta.get(table),
        st.index
            .frozen
            .as_ref()
            .and_then(|frozen| frozen.delta.get(table)),
    ];
    for (position, ids) in resident_tables.into_iter().enumerate() {
        let Some(ids) = ids else { continue };
        for (id, versions) in ids.iter() {
            if position == 0 {
                seen_active.insert(id.as_str());
            } else if seen_active.contains(id.as_str()) {
                continue;
            }
            let Some(VersionEntry {
                kind: VKind::MemPut(payload),
                ..
            }) = versions.newest_first().find(|entry| {
                st.catalog
                    .table(table)
                    .is_some_and(|schema| entry.version > schema.epoch)
            })
            else {
                continue;
            };
            if encoded_record_column_eq(payload, &predicate, &st.blobs)? {
                let mut rec = decode_record_keep(payload, Some(&st.blobs), &projection)?;
                if implicit_id {
                    rec.insert(ID_COLUMN, Value::Text(id.to_owned()));
                }
                out.push((id.to_owned(), rec));
            }
        }
    }
    Ok(())
}

/// Comparison operators a scan can evaluate on encoded payloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScanCmp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// One `column <op> literal` conjunct pushed into a scan and evaluated on the
/// encoded payload before the row is decoded. Only numeric comparisons
/// (int/timestamp against int/timestamp, float against float) are decided
/// here; anything else, including NULL handling by type, answers "maybe" and
/// the decoded evaluation keeps the final word. A scan over a wide table with
/// a selective range predicate otherwise materialized every row.
#[derive(Clone, Debug)]
pub(crate) struct ScanFilter {
    pub(crate) column: String,
    pub(crate) op: ScanCmp,
    pub(crate) value: Value,
}

impl ScanFilter {
    fn decide(&self, current: &Value) -> Option<bool> {
        use std::cmp::Ordering;
        let ordering = match (current, &self.value) {
            (Value::Int64(a) | Value::Timestamp(a), Value::Int64(b) | Value::Timestamp(b)) => {
                a.cmp(b)
            }
            (Value::Float64(a), Value::Float64(b)) => {
                let zero = |x: f64| if x == 0.0 { 0.0 } else { x };
                zero(*a).total_cmp(&zero(*b))
            }
            (Value::Null, _) => return Some(false),
            _ => return None,
        };
        Some(match self.op {
            ScanCmp::Eq => ordering == Ordering::Equal,
            ScanCmp::Ne => ordering != Ordering::Equal,
            ScanCmp::Lt => ordering == Ordering::Less,
            ScanCmp::Le => ordering != Ordering::Greater,
            ScanCmp::Gt => ordering == Ordering::Greater,
            ScanCmp::Ge => ordering != Ordering::Less,
        })
    }
}

/// Position of `column`'s encoded value inside a payload, trying the schema
/// ordinal first and falling back to a name match for older layouts.
fn encoded_column_offset(
    payload: &[u8],
    column: &str,
    ordinal: Option<usize>,
) -> Result<Option<usize>> {
    let mut pos = 0usize;
    let header = read_payload_header(payload, &mut pos)?;
    if header.positional {
        // Values only: the storage position is the schema ordinal. A column
        // the schema does not declare cannot be in the payload either.
        let Some(ordinal) = ordinal.filter(|ordinal| *ordinal < header.count) else {
            return Ok(None);
        };
        for _ in 0..ordinal {
            skip_value(payload, &mut pos, None)?;
        }
        return Ok(Some(pos));
    }
    if let Some(ordinal) = ordinal.filter(|ordinal| *ordinal < header.count) {
        for current in 0..=ordinal {
            let name = read_payload_column_name(payload, &mut pos)?;
            if current == ordinal {
                if name == column.as_bytes() {
                    return Ok(Some(pos));
                }
                break;
            }
            skip_value(payload, &mut pos, None)?;
        }
    }
    // Schemas can evolve while older payloads remain visible. If the ordinal
    // is absent or the encoded name does not agree, retain the name-based path
    // for correctness instead of assuming every record has the latest layout.
    let mut pos = 0usize;
    let header = read_payload_header(payload, &mut pos)?;
    for _ in 0..header.count {
        let name = read_payload_column_name(payload, &mut pos)?;
        if name == column.as_bytes() {
            return Ok(Some(pos));
        }
        skip_value(payload, &mut pos, None)?;
    }
    Ok(None)
}

/// `false` only when the encoded row certainly fails the filter.
pub(super) fn scan_filter_may_match(
    payload: &[u8],
    filter: &ScanFilter,
    ordinal: Option<usize>,
    blobs: &Path,
) -> Result<bool> {
    let Some(mut pos) = encoded_column_offset(payload, &filter.column, ordinal)? else {
        // A column the payload lacks reads as NULL: no comparison is true.
        return Ok(false);
    };
    let current = decode_value(payload, &mut pos, Some(blobs))?;
    Ok(filter.decide(&current).unwrap_or(true))
}

struct EncodedEqPredicate<'a> {
    column: &'a str,
    ordinal: Option<usize>,
    value: &'a Value,
}

/// Equality test evaluated directly on encoded payloads. The schema ordinal
/// lets the common case skip straight to the column; older layouts fall back
/// to a name match inside `encoded_record_column_eq`.
fn encoded_eq_predicate<'a>(
    st: &State,
    table: &str,
    column: &'a str,
    value: &'a Value,
) -> EncodedEqPredicate<'a> {
    let ordinal = st.catalog.table(table).and_then(|schema| {
        schema
            .columns
            .iter()
            .position(|candidate| candidate.name == column)
    });
    EncodedEqPredicate {
        column,
        ordinal,
        value,
    }
}

fn scan_segment_for_eq(
    st: &State,
    meta: &SegmentMeta,
    wanted_table: &str,
    predicate: &EncodedEqPredicate<'_>,
    projection: &RowProjection<'_>,
    implicit_id: bool,
    out: &mut Vec<(String, Record)>,
) -> Result<()> {
    let table_epoch = st
        .catalog
        .table(wanted_table)
        .ok_or_else(|| Error::TableNotFound(wanted_table.into()))?
        .epoch;
    let segment_len = usize::try_from(meta.len)
        .map_err(|_| Error::Corrupt("segment length exceeds address space".into()))?;
    if segment_len == 0 {
        return Ok(());
    }
    let reader = st
        .readers
        .get(&meta.id)
        .ok_or_else(|| Error::Corrupt(format!("missing segment {}", meta.id)))?;
    // This walk touches every byte of the segment exactly once, so it uses a
    // private mapping with sequential advice and drops it afterwards. The
    // shared point-read mapping is left alone: sequential advice would hurt
    // its random access pattern, and keeping multi-gigabyte scans resident in
    // that mapping would turn every full scan into process RSS.
    // SAFETY: canonical segment files are immutable after manifest
    // publication. Compaction writes a new inode and only removes this one
    // after snapshots/readers can no longer reference it.
    let mapped = unsafe { MmapOptions::new().map(&reader.file) }?;
    let _ = mapped.advise(Advice::Sequential);
    let data = mapped
        .get(..segment_len)
        .ok_or_else(|| Error::Corrupt(format!("segment {} is truncated", meta.id)))?;
    let mut pos = 0usize;

    while pos < data.len() {
        let kind = read_u8(data, &mut pos)?;
        if kind != KIND_PUT && kind != KIND_TOMBSTONE {
            return Err(Error::Corrupt(format!(
                "segment {}: unknown entry kind {kind}",
                meta.id
            )));
        }
        let version = read_u64(data, &mut pos)?;

        let table_len = read_u16(data, &mut pos)? as usize;
        let table_bytes = take_segment_slice(data, &mut pos, table_len)?;

        let id_len = read_u16(data, &mut pos)? as usize;
        let id_bytes = take_segment_slice(data, &mut pos, id_len)?;

        let payload_len = read_u32(data, &mut pos)? as usize;
        if kind == KIND_TOMBSTONE && payload_len != 0 {
            return Err(Error::Corrupt("tombstone with payload".into()));
        }
        let payload = take_segment_slice(data, &mut pos, payload_len)?;

        let current = kind == KIND_PUT
            && table_bytes == wanted_table.as_bytes()
            && version > table_epoch
            && (!st.superseded_segments.contains(&meta.id) || {
                let id = std::str::from_utf8(id_bytes)
                    .map_err(|_| Error::Corrupt("invalid utf8 in segment record id".into()))?;
                latest_is_segment_put(st, wanted_table, id, version, meta.id)
            });
        if current && encoded_record_column_eq(payload, predicate, &st.blobs)? {
            let id = std::str::from_utf8(id_bytes)
                .map_err(|_| Error::Corrupt("invalid utf8 in segment record id".into()))?;
            let mut rec = decode_record_keep(payload, Some(&st.blobs), projection)?;
            if implicit_id {
                rec.insert(ID_COLUMN, Value::Text(id.to_owned()));
            }
            out.push((id.to_owned(), rec));
        }

        // Segment CRCs were validated when the database was opened (and new
        // segments are produced under the commit lock). Consume the checksum
        // here without hashing every payload a second time.
        let _crc = read_u32(data, &mut pos)?;
    }
    Ok(())
}

fn take_segment_slice<'a>(data: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = pos
        .checked_add(len)
        .filter(|end| *end <= data.len())
        .ok_or_else(|| Error::Corrupt("truncated segment entry".into()))?;
    let value = &data[*pos..end];
    *pos = end;
    Ok(value)
}

fn latest_is_segment_put(st: &State, table: &str, id: &str, version: u64, segment: u32) -> bool {
    st.latest_owned(table, id)
        .ok()
        .flatten()
        .is_some_and(|latest| {
            latest.version == version
                && matches!(latest.kind, VKind::SegPut { segment: s, .. } if s == segment)
        })
}

fn encoded_record_column_eq(
    payload: &[u8],
    predicate: &EncodedEqPredicate<'_>,
    blobs: &Path,
) -> Result<bool> {
    // A column the payload lacks never compares equal, exactly as before:
    // this decides index maintenance, not SQL semantics.
    let Some(mut pos) = encoded_column_offset(payload, predicate.column, predicate.ordinal)? else {
        return Ok(false);
    };
    encoded_value_eq(payload, &mut pos, predicate.value, Some(blobs))
}

fn read_record_kind(
    blobs: &Path,
    readers: &SegmentReaders,
    kind: &VKind,
    schema: &TableSchema,
) -> Result<Record> {
    read_record_kind_keep(blobs, readers, kind, &RowProjection::all(Some(schema)))
}

/// The columns of `schema` that some derived index reads.
fn indexed_columns(schema: &TableSchema) -> Vec<&str> {
    let mut columns: Vec<&str> = Vec::new();
    let names = schema
        .indexes
        .iter()
        .flat_map(|def| def.columns().iter().map(String::as_str))
        .chain(schema.text_indexes.iter().map(|def| def.column.as_str()))
        .chain(schema.vector_indexes.iter().map(|def| def.column.as_str()));
    for name in names {
        if !columns.contains(&name) {
            columns.push(name);
        }
    }
    columns
}

/// The version a write supersedes, decoded only as far as the derived indexes
/// need it.
///
/// A commit reads the row it replaces to decide which index keys to drop and
/// which columns did not change. It used to decode the whole row for that: on
/// a product catalogue, `UPDATE products SET stock = ...` decoded the
/// description and the embedding vector, neither of which the answer depends
/// on, and both of which are the largest columns in the row.
fn read_prior_for_indexes(
    blobs: &Path,
    readers: &SegmentReaders,
    kind: &VKind,
    schema: &TableSchema,
) -> Result<Record> {
    let wanted = indexed_columns(schema);
    read_record_kind_keep(
        blobs,
        readers,
        kind,
        &RowProjection::new(Some(schema), Some(&wanted)),
    )
}

fn read_record_kind_keep(
    blobs: &Path,
    readers: &SegmentReaders,
    kind: &VKind,
    projection: &RowProjection<'_>,
) -> Result<Record> {
    match with_payload(readers, kind, |bytes| {
        decode_record_keep(bytes, Some(blobs), projection)
    })? {
        Some(record) => Ok(record),
        None => Err(Error::Corrupt("attempted to read a tombstone".into())),
    }
}

fn index_key(v: &Value) -> Vec<u8> {
    let mut buf = Vec::new();
    crate::value::encode_index_value(&mut buf, v);
    buf
}

/// Ordered tuple key shared by writes, uniqueness checks and canonical
/// rebuilds. Missing fields are SQL NULL, as they are in record decoding.
pub(crate) fn secondary_tuple_key(record: &Record, columns: &[String]) -> Vec<u8> {
    let mut key = Vec::new();
    for column in columns {
        crate::value::encode_index_value(&mut key, record.get(column).unwrap_or(&Value::Null));
    }
    key
}

fn secondary_key_has_null(record: &Record, columns: &[String]) -> bool {
    columns
        .iter()
        .any(|column| record.get(column).is_none_or(Value::is_null))
}

/// Storage form of a value: `-0.0` becomes `0.0` so equality, index keys and
/// ordering agree. Everything else is stored as given.
fn canonical_value(value: Value) -> Value {
    match value {
        Value::Float64(x) => Value::Float64(if x == 0.0 { 0.0 } else { x }),
        other => other,
    }
}

fn check_value(col: &crate::schema::Column, value: &Value) -> Result<()> {
    if value.is_null() {
        if !col.nullable {
            return Err(Error::SchemaViolation(format!(
                "column '{}' is not nullable",
                col.name
            )));
        }
        return Ok(());
    }
    if !value.matches(col.ty) {
        return Err(Error::SchemaViolation(format!(
            "column '{}' expects {}, got {:?}",
            col.name, col.ty, value
        )));
    }
    if let Value::Float64(x) = value {
        if x.is_nan() {
            return Err(Error::SchemaViolation(format!(
                "column '{}' does not accept NaN: it is not equal to itself and cannot be indexed or compared",
                col.name
            )));
        }
    }
    if let Value::Vector(v) = value {
        if v.iter().any(|component| !component.is_finite()) {
            return Err(Error::SchemaViolation(format!(
                "column '{}' requires finite float32 vector components",
                col.name
            )));
        }
        if let Some(dim) = col.dim.filter(|dim| v.len() != *dim) {
            return Err(Error::SchemaViolation(format!(
                "column '{}' expects vector<float32, {dim}>, got dimension {}",
                col.name,
                v.len()
            )));
        }
    }
    if let Value::Time(micros) = value {
        if !(0..86_400_000_000).contains(micros) {
            return Err(Error::SchemaViolation(format!(
                "column '{}' requires a time within one day",
                col.name
            )));
        }
    }
    if let Value::Text(text) = value {
        if let Some(max_length) = col.max_length {
            let actual = text.chars().count();
            if actual > max_length {
                return Err(Error::SchemaViolation(format!(
                    "column '{}' allows at most {max_length} characters, got {actual}",
                    col.name
                )));
            }
        }
        if let Some(values) = &col.enum_values {
            if !values.contains(text) {
                return Err(Error::SchemaViolation(format!(
                    "column '{}' does not allow enum value '{text}'",
                    col.name
                )));
            }
        }
    }
    Ok(())
}

/// Validate an insert against the schema, normalizing the caller's map in
/// place: unknown columns rejected, missing columns become Null (or error
/// when NOT NULL). No rebuild — the caller's allocations are reused.
pub(crate) fn normalize_record(schema: &TableSchema, mut record: Record) -> Result<Record> {
    // In the traditional schema `id` is only a transport field for the
    // physical ULID and is not encoded in the payload.  A declared `id`
    // (for example `id int AUTO_INCREMENT PRIMARY KEY`) is an ordinary
    // stored column and must survive normalization.
    if schema.has_implicit_id() {
        record.remove(ID_COLUMN);
    }
    for name in record.keys() {
        if schema.column(name).is_none() {
            return Err(Error::SchemaViolation(format!("unknown column '{name}'")));
        }
    }
    // The result is built in schema order against the table's shared column
    // names. Filling an omitted column with `insert` instead would allocate
    // its name and copy the row's names out of the layout they came from, and
    // a row that is not in schema order makes the encoder search for every
    // column by name rather than take them by position.
    let mut values = Vec::with_capacity(schema.columns.len());
    for col in &schema.columns {
        match record.remove(&col.name) {
            Some(mut value) => {
                check_value(col, &value)?;
                if matches!(value, Value::Float64(x) if x == 0.0) {
                    value = Value::Float64(0.0);
                }
                values.push(value);
            }
            None => {
                // An omitted column takes its declared default, or NULL.
                let value = col.default_value()?;
                if value.is_null() && !col.nullable {
                    return Err(Error::SchemaViolation(format!(
                        "column '{}' is not nullable",
                        col.name
                    )));
                }
                values.push(value);
            }
        }
    }
    Ok(Record::from_layout(schema.shared_layout(), values))
}

// Record payload layout: u16 field count, then per field a u16-length-prefixed
// column name followed by a tagged value. Self-describing so that schema
// evolution in later phases does not invalidate old segments.

/// Encode a normalized record directly in schema column order, borrowing
/// names and values (no intermediate field list).
/// Writes large blob values out-of-line into `blobs/` during encoding.
pub(crate) struct BlobSink {
    dir: PathBuf,
    threshold: usize,
    staged: Vec<(PathBuf, PathBuf)>,
}

struct PendingBlobPublications {
    shared: Arc<Shared>,
    names: Vec<String>,
}

impl PendingBlobPublications {
    fn new(shared: Arc<Shared>, sink: &BlobSink) -> Self {
        let names = sink
            .staged
            .iter()
            .filter_map(|(_, final_path)| {
                final_path
                    .file_name()?
                    .to_str()?
                    .strip_suffix(".blob")
                    .map(str::to_owned)
            })
            .collect::<Vec<_>>();
        if !names.is_empty() {
            let mut pending = shared.pending_blob_publications.lock_unpoisoned();
            pending.extend(names.iter().cloned());
        }
        Self { shared, names }
    }
}

impl Drop for PendingBlobPublications {
    fn drop(&mut self) {
        if !self.names.is_empty() {
            let mut pending = self.shared.pending_blob_publications.lock_unpoisoned();
            for name in &self.names {
                pending.remove(name);
            }
        }
    }
}

impl BlobSink {
    fn new(db_dir: &Path, threshold: usize) -> BlobSink {
        BlobSink {
            dir: db_dir.join(BLOBS_DIR),
            threshold,
            staged: Vec::new(),
        }
    }

    /// Externalize `content` if it crosses the threshold; the chunk file is
    /// fsynced before the WAL commit that references it.
    fn maybe_externalize(&mut self, content: &[u8]) -> Result<Option<(String, u32)>> {
        if content.len() < self.threshold {
            return Ok(None);
        }
        let name = Ulid::new().to_string();
        let (bytes, crc) = write_blob_file_bytes(content);
        let final_path = self.dir.join(format!("{name}.blob"));
        let temporary_path = self.dir.join(format!("{name}.blob.tmp"));
        let mut f = File::create(&temporary_path)?;
        f.write_all(&bytes)?;
        crate::durable::sync_all(&f)?;
        self.staged.push((temporary_path, final_path));
        Ok(Some((name, crc)))
    }

    /// Atomically expose every prepared chunk. Callers serialize this with
    /// blob GC through the database commit mutex.
    fn publish(&mut self) -> Result<()> {
        if self.staged.is_empty() {
            return Ok(());
        }
        for (temporary, final_path) in &self.staged {
            fs::rename(temporary, final_path)?;
        }
        fsync_dir(&self.dir)?;
        self.staged.clear();
        Ok(())
    }
}

impl Drop for BlobSink {
    fn drop(&mut self) {
        for (temporary, _) in &self.staged {
            let _ = fs::remove_file(temporary);
        }
    }
}

/// Leading word of a record payload.
///
/// A payload written at format_version 3 or later stores its values only, in
/// schema order, and the reader takes the column names from the catalog. One
/// written before it repeats every column name inline, ahead of its value: an
/// eight-column row stored its names on every version, and a projected read
/// compared each of them against the wanted list, which a profile of a full
/// scan put at 17 % of the whole statement. The high bit of the leading count
/// tells the two apart, so both forms stay readable and a database converts
/// as its rows are rewritten.
const POSITIONAL_MARK: u16 = 0x8000;

/// Columns a table may store. Below the mark, so no legacy count can be
/// mistaken for a positional payload.
pub(crate) const MAX_STORED_COLUMNS: usize = (POSITIONAL_MARK - 1) as usize;

struct PayloadHeader {
    count: usize,
    positional: bool,
}

fn read_payload_header(buf: &[u8], pos: &mut usize) -> Result<PayloadHeader> {
    let word = read_u16(buf, pos)?;
    Ok(PayloadHeader {
        count: usize::from(word & !POSITIONAL_MARK),
        positional: word & POSITIONAL_MARK != 0,
    })
}

/// Step over the inline column name a legacy payload stores before its value.
fn read_payload_column_name<'a>(buf: &'a [u8], pos: &mut usize) -> Result<&'a [u8]> {
    let name_len = usize::from(read_u16(buf, pos)?);
    let end = pos
        .checked_add(name_len)
        .ok_or_else(|| Error::Corrupt("length overflow".into()))?;
    let name = buf
        .get(*pos..end)
        .ok_or_else(|| Error::Corrupt("unexpected end of record".into()))?;
    *pos = end;
    Ok(name)
}

pub(crate) fn encode_record_ordered(
    schema: &TableSchema,
    record: &Record,
    sink: Option<&mut BlobSink>,
) -> Result<Vec<u8>> {
    // Size the payload up front: the encoding is a fixed function of the
    // values, so one exact reservation replaces the chain of doubling
    // reallocations that otherwise dominates encoding time.
    let mut buf = Vec::with_capacity(encoded_record_len_hint(schema, record));
    encode_record_ordered_into(&mut buf, schema, record, sink)?;
    Ok(buf)
}

#[cfg(test)]
thread_local! {
    /// Set by the migration test so a database can be filled in the pre-3
    /// payload form, which is the only way to produce one now.
    static WRITE_NAMED_PAYLOADS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn writing_named_payloads() -> bool {
    WRITE_NAMED_PAYLOADS.with(std::cell::Cell::get)
}

#[cfg(not(test))]
fn writing_named_payloads() -> bool {
    false
}

/// Append one canonical record to a transaction-owned payload arena.
pub(crate) fn encode_record_ordered_into(
    buf: &mut Vec<u8>,
    schema: &TableSchema,
    record: &Record,
    sink: Option<&mut BlobSink>,
) -> Result<()> {
    encode_record_ordered_as(buf, schema, record, sink, writing_named_payloads())
}

/// `encode_record_ordered_into`, optionally in the pre-3 named form. Only the
/// migration test writes the old form; everything else writes values only.
pub(crate) fn encode_record_ordered_as(
    buf: &mut Vec<u8>,
    schema: &TableSchema,
    record: &Record,
    mut sink: Option<&mut BlobSink>,
    named: bool,
) -> Result<()> {
    if schema.columns.len() > MAX_STORED_COLUMNS {
        return Err(Error::InvalidArgument(format!(
            "table {} has more than {MAX_STORED_COLUMNS} stored columns",
            schema.name
        )));
    }
    let column_count = schema.columns.len() as u16;
    let header = if named {
        column_count
    } else {
        column_count | POSITIONAL_MARK
    };
    buf.extend_from_slice(&header.to_le_bytes());
    // A record read from this table, or built in schema order, already holds
    // exactly the columns the encoder wants in the order it wants them. Then
    // the values are taken by position instead of searching the record once
    // per column, which is what a row read and written back pays otherwise.
    let positional = record
        .matches_layout(schema.columns.iter().map(|column| column.name.as_str()))
        .then(|| record.value_slice());
    for (position, col) in schema.columns.iter().enumerate() {
        if named {
            let name_len = u16::try_from(col.name.len()).map_err(|_| {
                Error::InvalidArgument("column name exceeds the 65535-byte storage limit".into())
            })?;
            buf.extend_from_slice(&name_len.to_le_bytes());
            buf.extend_from_slice(col.name.as_bytes());
        }
        let value = match positional {
            Some(values) => &values[position],
            None => record.get(&col.name).unwrap_or(&Value::Null),
        };
        match (value, sink.as_deref_mut()) {
            (Value::Blob(content), Some(sink)) => match sink.maybe_externalize(content)? {
                Some((name, crc)) => encode_blob_ref(buf, &name, content.len() as u64, crc)?,
                None => encode_value(buf, value),
            },
            _ => encode_value(buf, value),
        }
    }
    Ok(())
}

/// Encoded size of a record in schema order, or a generous estimate when a
/// value (JSON) only knows its size after serialization. Out-of-line blob
/// references are shorter than the inline value they replace, so the hint is
/// never too small for those.
fn encoded_record_len_hint(schema: &TableSchema, record: &Record) -> usize {
    let mut total = 2usize;
    for col in &schema.columns {
        total += match record.get(&col.name).unwrap_or(&Value::Null) {
            Value::Null => 1,
            Value::Bool(_) => 2,
            Value::Int64(_) | Value::Float64(_) | Value::Timestamp(_) | Value::Time(_) => 9,
            Value::Date(_) => 5,
            Value::Text(text) => 5 + text.len(),
            Value::Blob(blob) => 5 + blob.len(),
            Value::Vector(vector) => 5 + vector.len() * 4,
            Value::Json(_) => 64,
        };
    }
    total
}

/// The columns a read materializes, resolved once against the table's schema
/// instead of once per row.
///
/// This is what the named payload made impossible. A positional payload has
/// no names to match, so the decision "keep or skip position `i`" is taken
/// here, for the whole batch, and the shared column names of the rows it
/// produces are resolved here too. The plan is owned, so a batch can resolve
/// it under the state lock and decode after releasing it.
pub(crate) struct RowProjection<'a> {
    /// Wanted names, for payloads written before format_version 3.
    keep: Option<&'a [&'a str]>,
    plan: Option<PositionalPlan>,
    /// The layout of a complete row followed by the implicit id.
    layout_with_id: Option<Arc<[Box<str>]>>,
}

/// Which storage positions a projection keeps. Tables are narrower than 64
/// columns in practice, and then the mask costs no allocation at all.
enum KeptMask {
    Bits(u64),
    Many(Vec<bool>),
}

impl KeptMask {
    #[inline]
    fn keeps(&self, position: usize) -> bool {
        match self {
            KeptMask::Bits(bits) => bits & (1u64 << position) != 0,
            KeptMask::Many(kept) => kept[position],
        }
    }
}

struct PositionalPlan {
    kept: KeptMask,
    /// Names of the kept columns, in storage order, shared by every row.
    layout: Arc<[Box<str>]>,
    /// One past the last kept position: the payload's tail is dead weight.
    stop_after: usize,
    /// Columns the table declares; a payload may not exceed it.
    columns: usize,
}

impl<'a> RowProjection<'a> {
    /// Every column of `schema`.
    pub(crate) fn all(schema: Option<&TableSchema>) -> Self {
        Self::new(schema, None)
    }

    pub(crate) fn new(schema: Option<&TableSchema>, keep: Option<&'a [&'a str]>) -> Self {
        let plan = schema.map(|schema| {
            let keeps =
                |column: &Column| keep.is_none_or(|keep| keep.contains(&column.name.as_str()));
            let columns = schema.columns.len();
            let kept = if columns <= 64 {
                let mut bits = 0u64;
                for (position, column) in schema.columns.iter().enumerate() {
                    if keeps(column) {
                        bits |= 1u64 << position;
                    }
                }
                KeptMask::Bits(bits)
            } else {
                KeptMask::Many(schema.columns.iter().map(keeps).collect())
            };
            let stop_after = (0..columns)
                .rev()
                .find(|position| kept.keeps(*position))
                .map_or(0, |at| at + 1);
            let layout = crate::record::layout_for(
                schema
                    .columns
                    .iter()
                    .enumerate()
                    .filter(|(position, _)| kept.keeps(*position))
                    .map(|(_, column)| column.name.as_str()),
            );
            PositionalPlan {
                kept,
                layout,
                stop_after,
                columns,
            }
        });
        let layout_with_id = plan
            .as_ref()
            .filter(|_| schema.is_some_and(TableSchema::has_implicit_id))
            .map(|plan| {
                crate::record::layout_for(
                    plan.layout
                        .iter()
                        .map(|name| &**name)
                        .chain(std::iter::once(ID_COLUMN)),
                )
            });
        RowProjection {
            keep,
            plan,
            layout_with_id,
        }
    }

    /// Whether the projection names the id.
    pub(crate) fn wants_id(&self) -> bool {
        self.keep.is_none_or(|keep| keep.contains(&ID_COLUMN))
    }

    /// Add the implicit id, which is not in the payload, to a row. The names
    /// stay shared: copying them out per row was a third of a scan's cost.
    pub(crate) fn attach_id(&self, record: &mut Record, id: &str) {
        let value = Value::Text(id.to_owned());
        match &self.layout_with_id {
            Some(names) if names.len() == record.len() + 1 && !record.contains_key(ID_COLUMN) => {
                record.push_shared(names, value);
            }
            _ => {
                record.insert(ID_COLUMN, value);
            }
        }
    }

    /// True when the projection asked for no column at all (`SELECT count(*)`).
    fn wants_nothing(&self) -> bool {
        self.keep.is_some_and(<[&str]>::is_empty)
    }
}

/// Decode a whole record of a known table. Payloads written at
/// format_version 3 or later store no column names, so the table is what says
/// which value is which.
pub(crate) fn decode_record_for(
    schema: &TableSchema,
    buf: &[u8],
    blobs: Option<&Path>,
) -> Result<Record> {
    decode_record_keep(buf, blobs, &RowProjection::all(Some(schema)))
}

/// Decode a whole record whose table is unknown. Only payloads written before
/// format_version 3, which name their own columns, can be read this way.
#[cfg(test)]
pub(crate) fn decode_record(buf: &[u8], blobs: Option<&Path>) -> Result<Record> {
    decode_record_keep(buf, blobs, &RowProjection::all(None))
}

/// Decode a record keeping only the columns the projection asked for. Skipped
/// values are stepped over without allocating, so a scan or probe that needs
/// two columns of a wide row does not materialize its text and vector
/// columns.
pub(crate) fn decode_record_keep(
    buf: &[u8],
    blobs: Option<&Path>,
    projection: &RowProjection<'_>,
) -> Result<Record> {
    // A projection that needs no column at all (`SELECT count(*)`) does not
    // have to look at the payload: every byte of it would be skipped.
    if projection.wants_nothing() {
        return Ok(Record::new());
    }
    let mut pos = 0usize;
    let header = read_payload_header(buf, &mut pos)?;
    if header.positional {
        return decode_positional(buf, pos, header.count, blobs, projection);
    }
    decode_named(buf, pos, header.count, blobs, projection.keep)
}

/// A payload that stores values only. The column at storage position `i` is
/// the schema's column `i`; a row written before an `ADD COLUMN` is simply
/// shorter, and columns are only ever appended, so the prefix still lines up.
fn decode_positional(
    buf: &[u8],
    mut pos: usize,
    count: usize,
    blobs: Option<&Path>,
    projection: &RowProjection<'_>,
) -> Result<Record> {
    let Some(plan) = projection.plan.as_ref() else {
        return Err(Error::Corrupt(
            "a record payload without column names was decoded without its table schema".into(),
        ));
    };
    if count > plan.columns {
        return Err(Error::Corrupt(format!(
            "a record payload carries {count} columns, more than the {} its table declares",
            plan.columns
        )));
    }
    let stop_after = plan.stop_after.min(count);
    let mut values = Vec::with_capacity(plan.layout.len().min(stop_after));
    for position in 0..stop_after {
        if plan.kept.keeps(position) {
            values.push(decode_value(buf, &mut pos, blobs)?);
        } else {
            skip_value(buf, &mut pos, None)?;
        }
    }
    if stop_after == count && pos != buf.len() {
        return Err(Error::Corrupt("trailing bytes in record payload".into()));
    }
    if values.len() == plan.layout.len() {
        return Ok(Record::from_layout(plan.layout.clone(), values));
    }
    // Short row: the table has columns this version predates. Kept positions
    // keep their order, so its names are the first ones of the layout.
    Ok(Record::from_layout(
        Arc::from(&plan.layout[..values.len()]),
        values,
    ))
}

/// A payload written before format_version 3, with every column name inline.
fn decode_named(
    buf: &[u8],
    start: usize,
    count: usize,
    blobs: Option<&Path>,
    keep: Option<&[&str]>,
) -> Result<Record> {
    build_row(|matcher| {
        let mut pos = start;
        let wanted = keep.map_or(count, <[&str]>::len);
        let mut remaining = wanted;
        let mut values = Vec::with_capacity(count.min(wanted));
        for _ in 0..count {
            let name_bytes = read_payload_column_name(buf, &mut pos)?;
            // Compare the stored name as bytes: validating the UTF-8 of every
            // column of a wide row, only to skip most of them, was a
            // measurable part of a projected read.
            if keep.is_some_and(|keep| !keep.iter().any(|wanted| wanted.as_bytes() == name_bytes)) {
                skip_value(buf, &mut pos, None)?;
                continue;
            }
            matcher.observe(name_bytes).map_err(|why| match why {
                NameError::Duplicate => Error::Corrupt(format!(
                    "duplicate column '{}' in record payload",
                    String::from_utf8_lossy(name_bytes)
                )),
                NameError::InvalidUtf8 => Error::Corrupt("invalid utf8 in column name".into()),
            })?;
            values.push(decode_value(buf, &mut pos, blobs)?);
            // Payloads are written in schema order, so once every projected
            // column has been taken the rest of the row is dead weight: for a
            // page of products that is the description and the embedding.
            remaining -= 1;
            if remaining == 0 && keep.is_some() {
                return Ok(values);
            }
        }
        // Reached only when the walk consumed the payload, so it still
        // catches a record whose framing does not add up.
        if pos != buf.len() {
            return Err(Error::Corrupt("trailing bytes in record payload".into()));
        }
        Ok(values)
    })
}

/// Collect the out-of-line blob references inside an encoded record payload
/// without materializing any values (compaction GC and check()).
pub(crate) fn scan_payload_blob_refs(buf: &[u8], out: &mut Vec<BlobRef>) -> Result<()> {
    let mut pos = 0usize;
    let header = read_payload_header(buf, &mut pos)?;
    for _ in 0..header.count {
        if !header.positional {
            read_payload_column_name(buf, &mut pos)?;
        }
        skip_value(buf, &mut pos, Some(out))?;
    }
    Ok(())
}

#[cfg(test)]
mod primary_index_tests {
    use super::*;

    #[test]
    fn record_decoder_rejects_duplicate_fields_and_trailing_bytes() {
        let mut duplicate = 2u16.to_le_bytes().to_vec();
        for n in [1, 2] {
            duplicate.extend_from_slice(&1u16.to_le_bytes());
            duplicate.push(b'n');
            encode_value(&mut duplicate, &Value::Int64(n));
        }
        assert!(
            matches!(decode_record(&duplicate, None), Err(Error::Corrupt(message)) if message.contains("duplicate column"))
        );
        assert!(
            matches!(decode_record(&[0, 0, 42], None), Err(Error::Corrupt(message)) if message.contains("trailing bytes"))
        );
    }

    #[test]
    fn point_read_admission_is_inactive_without_writers_and_bounds_mixed_readers() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::create(dir.path().join("point-admission.esql")).unwrap());
        db.create_table(TableSchema::new(
            "docs",
            vec![Column::new("value", ColumnType::Int64)],
        ))
        .unwrap();

        let unthrottled = PointReadAdmission::enter(&db.shared);
        assert!(!unthrottled.counted);
        drop(unthrottled);
        assert_eq!(
            db.shared
                .point_read_throttle_count
                .load(AtomicOrdering::Relaxed),
            0
        );

        db.shared.state_write_waiting.store(
            db.shared.point_read_parallelism.max(1) as u64,
            AtomicOrdering::Release,
        );
        let held = PointReadAdmission::enter(&db.shared);
        assert!(held.counted);
        let worker_db = db.clone();
        let (done_tx, done_rx) = mpsc::channel();
        // A read of the newest state is answered by the read view and never
        // queues for the state lock, so it is not admitted at all. Only a
        // version the view does not cover yet takes the locked path this
        // throttle bounds.
        let worker = std::thread::spawn(move || {
            done_tx
                .send(shared_get_at(
                    &worker_db.shared,
                    "docs",
                    "missing",
                    u64::MAX - 1,
                ))
                .unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while db
            .shared
            .point_read_throttle_count
            .load(AtomicOrdering::Acquire)
            == 0
        {
            assert!(Instant::now() < deadline, "second reader was not throttled");
            std::thread::yield_now();
        }
        assert!(done_rx.recv_timeout(Duration::from_millis(50)).is_err());

        drop(held);
        assert!(done_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap()
            .is_none());
        worker.join().unwrap();
        db.shared
            .active_state_writers
            .store(0, AtomicOrdering::Release);
        assert_eq!(
            db.shared.admitted_point_reads.load(AtomicOrdering::Acquire),
            0
        );
    }

    #[test]
    fn paged_primary_roundtrips_many_ids_and_versions() {
        let dir = tempfile::tempdir().unwrap();
        let mut resident = HashMap::new();
        let mut ids = PrimaryTableDelta::default();
        for id in 0..200u32 {
            for version in 1..=5u64 {
                ids.push(
                    format!("{id:026}"),
                    VersionEntry {
                        version: version * 1000 + id as u64,
                        kind: VKind::SegPut {
                            segment: 7,
                            payload_offset: version * 10,
                            payload_len: id,
                        },
                    },
                );
            }
        }
        resident.insert("docs".to_owned(), Arc::new(ids));
        let path = dir.path().join("primary.pidx");
        let mut catalog = Catalog::new();
        catalog.tables.push(TableSchema::new("docs", Vec::new()));
        PrimaryIdx::resident(resident)
            .write_paged_for_catalog(&path, dir.path(), 99, 512, &catalog)
            .unwrap();
        let base = PagedIndex::open(&path).unwrap();
        let mut raw_entries = 0usize;
        let mut raw_ids = BTreeSet::new();
        base.scan(|key, _| {
            raw_entries += 1;
            raw_ids.insert(String::from_utf8(split_primary_key(key)?.1.to_vec()).expect("id utf8"));
            Ok(())
        })
        .unwrap();
        assert_eq!(raw_entries, 1000);
        assert_eq!(raw_ids.len(), 200);
        let index = PrimaryIdx::paged(base);
        let mut visited = BTreeSet::new();
        index
            .visit_table("docs", None, |id, versions| {
                visited.insert(id.to_owned());
                assert_eq!(versions.len(), 5);
                Ok(true)
            })
            .unwrap();
        let missing: Vec<_> = raw_ids.difference(&visited).cloned().collect();
        assert_eq!(visited.len(), 200, "missing {missing:?}");
    }

    #[test]
    fn blob_gc_ignores_commit_staging_files_until_publish() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(BLOBS_DIR)).unwrap();
        let mut sink = BlobSink::new(dir.path(), 1);
        let content = b"large durable payload";
        let (name, _) = sink
            .maybe_externalize(content)
            .unwrap()
            .expect("threshold externalizes");
        let temporary = dir.path().join(BLOBS_DIR).join(format!("{name}.blob.tmp"));
        let final_path = dir.path().join(BLOBS_DIR).join(format!("{name}.blob"));
        assert!(temporary.exists());

        gc_blob_files(&dir.path().join(BLOBS_DIR), |_| Ok(false)).unwrap();
        assert!(temporary.exists(), "GC must not remove an in-flight commit");
        sink.publish().unwrap();
        assert!(!temporary.exists());
        assert!(final_path.exists());
    }

    #[test]
    fn compaction_gc_preserves_blob_published_before_commit_lock() {
        struct ReleasePause(Arc<Shared>);
        impl Drop for ReleasePause {
            fn drop(&mut self) {
                self.0
                    .blob_test_pause_after_publish
                    .store(false, AtomicOrdering::Release);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending-blob-gc.esql");
        let db = Arc::new(
            Db::create_with(
                &path,
                DbOptions {
                    external_blob_threshold: 1,
                    ..DbOptions::default()
                },
            )
            .unwrap(),
        );
        db.create_table(TableSchema::new(
            "docs",
            vec![Column::new("payload", ColumnType::Blob)],
        ))
        .unwrap();
        db.shared
            .blob_test_pause_after_publish
            .store(true, AtomicOrdering::Release);
        let release = ReleasePause(db.shared.clone());
        let writer_db = db.clone();
        let writer = std::thread::spawn(move || {
            let mut record = Record::new();
            record.insert("id", Value::Text("blob".into()));
            record.insert("payload", Value::Blob(vec![7; 4 * 1024]));
            writer_db.insert("docs", record)
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !db
            .shared
            .blob_test_reached_publish
            .load(AtomicOrdering::Acquire)
        {
            assert!(Instant::now() < deadline, "blob publisher did not pause");
            std::thread::yield_now();
        }

        db.compact().unwrap();
        assert_eq!(
            fs::read_dir(path.join(BLOBS_DIR))
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "blob"))
                .count(),
            1,
            "GC must retain a durable blob whose WAL publication is pending"
        );
        drop(release);
        writer.join().unwrap().unwrap();
        assert_eq!(
            db.get("docs", "blob").unwrap().unwrap()["payload"],
            Value::Blob(vec![7; 4 * 1024])
        );
        drop(db);

        let reopened = Db::open(&path).unwrap();
        assert_eq!(
            reopened.get("docs", "blob").unwrap().unwrap()["payload"],
            Value::Blob(vec![7; 4 * 1024])
        );
    }

    #[test]
    fn sync_failure_is_reported_as_unknown_after_logical_publication() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync-unknown.esql");
        let db = Db::create(&path).unwrap();
        db.create_table(TableSchema::new(
            "docs",
            vec![Column::new("value", ColumnType::Int64)],
        ))
        .unwrap();
        db.shared.commit.lock().wal().fail_next_sync_for_test();

        let mut first = Record::new();
        first.insert("id", Value::Text("a".into()));
        first.insert("value", Value::Int64(1));
        assert!(matches!(
            db.insert("docs", first),
            Err(Error::CommitUnknown(_))
        ));
        assert_eq!(db.snapshot().version(), 1);
        assert_eq!(
            db.get("docs", "a").unwrap().unwrap()["value"],
            Value::Int64(1)
        );

        // The dirty pages of the framed record may already be gone; a later
        // successful sync would acknowledge a commit standing on lost bytes.
        // Writes stay fenced until the database is reopened and re-validated.
        let mut second = Record::new();
        second.insert("id", Value::Text("b".into()));
        second.insert("value", Value::Int64(2));
        assert!(matches!(
            db.insert("docs", second),
            Err(Error::CommitUnknown(_))
        ));
        assert_eq!(db.snapshot().version(), 1);
        drop(db);

        let reopened = Db::open(&path).unwrap();
        assert_eq!(reopened.scan("docs").unwrap().len(), 1);
        let mut third = Record::new();
        third.insert("id", Value::Text("c".into()));
        third.insert("value", Value::Int64(3));
        reopened.insert("docs", third).unwrap();
    }

    #[test]
    fn balanced_syncs_an_idle_writer_within_its_interval_and_on_close() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("balanced.esql");
        let db = Db::create_with(
            &path,
            DbOptions {
                durability: Durability::Balanced,
                balanced_sync_interval_ms: 40,
                ..DbOptions::default()
            },
        )
        .unwrap();
        db.create_table(TableSchema::new(
            "docs",
            vec![Column::new("value", ColumnType::Int64)],
        ))
        .unwrap();
        // The first commit may find a sync due (the interval started at
        // open); the one right behind it is inside the interval and stays
        // unsynced until the timer fires. Without the timer it would wait for
        // the next commit, which never comes.
        for value in [0, 1] {
            let mut record = Record::new();
            record.insert("value", Value::Int64(value));
            db.insert("docs", record).unwrap();
        }
        assert!(db.shared.commit.lock().wal().has_unsynced_appends());
        let deadline = Instant::now() + Duration::from_secs(5);
        while db.shared.commit.lock().wal().has_unsynced_appends() {
            assert!(
                Instant::now() < deadline,
                "the idle commit was never synced"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        // A commit right before close is synced by the close itself.
        let mut record = Record::new();
        record.insert("value", Value::Int64(2));
        db.insert("docs", record).unwrap();
        let wal = db
            .shared
            .dir
            .join(WAL_DIR)
            .join(crate::wal::wal_file_name(1));
        drop(db);
        // Close leaves the on-disk WAL complete: both commits parse.
        let scan = crate::wal::scan_wal(&fs::read(wal).unwrap());
        assert!(scan.clean);
        assert_eq!(scan.records.len(), 3);
    }

    #[test]
    fn vector_run_set_catch_up_starts_at_the_manifest_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vectors.esql");
        let db = Db::create(&path).unwrap();
        db.create_table(TableSchema::new(
            "docs",
            vec![Column::vector("embedding", 4)],
        ))
        .unwrap();
        db.create_vector_index("docs", "embedding", VectorIndexOptions::default())
            .unwrap();
        for i in 0..8 {
            let mut record = Record::new();
            record.insert("embedding", Value::Vector(vec![i as f32, 1.0, 0.0, 0.0]));
            db.insert("docs", record).unwrap();
        }
        let committed = db.snapshot().version();
        let def = db.table_schema("docs").unwrap().vector_indexes[0].clone();
        drop(db);
        // A merge stamps its run with the snapshot version and republishes the
        // manifest at the older generation the set is known to cover. Lower
        // the manifest generation to mimic that: catch-up must resume there.
        let manifest_path = vidx_manifest_path(&path, "docs", "embedding");
        let manifest = DerivedRunManifest::load_at_most(
            &manifest_path,
            DerivedRunKind::Vector,
            "docs",
            "embedding",
            committed,
        )
        .unwrap();
        assert_eq!(manifest.generation, committed);
        let older = committed - 3;
        DerivedRunManifest::new(
            DerivedRunKind::Vector,
            "docs",
            "embedding",
            older,
            manifest.runs.clone(),
            [0, 0],
        )
        .publish(&manifest_path)
        .unwrap();
        let (_, floor, ceiling) = load_vector_run_set(&path, "docs", &def, committed).unwrap();
        assert_eq!(ceiling, older);
        assert_eq!(
            floor, older,
            "a run stamped above the manifest generation must not hide the commits in between"
        );
    }

    #[test]
    fn orphan_sweeps_skip_an_index_whose_manifest_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orphans.esql");
        let db = Db::create(&path).unwrap();
        db.create_table(TableSchema::new(
            "docs",
            vec![Column::new("value", ColumnType::Int64)],
        ))
        .unwrap();
        for i in 0..3 {
            let mut record = Record::new();
            record.insert("value", Value::Int64(i));
            db.insert("docs", record).unwrap();
        }
        db.checkpoint().unwrap();
        for i in 3..6 {
            let mut record = Record::new();
            record.insert("value", Value::Int64(i));
            db.insert("docs", record).unwrap();
        }
        db.checkpoint().unwrap();
        drop(db);
        let indexes = path.join(INDEXES_DIR);
        let runs_before: Vec<_> = fs::read_dir(&indexes)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .filter(|name| name.to_string_lossy().ends_with(".pidx.run"))
            .collect();
        assert!(
            !runs_before.is_empty(),
            "a second checkpoint publishes an L0 run"
        );
        // An unreadable manifest (here: replaced by a directory, so reads fail
        // with EISDIR) must not be mistaken for "no runs referenced".
        let manifest = indexes.join(crate::run_manifest::PRIMARY_RUN_MANIFEST);
        fs::remove_file(&manifest).unwrap();
        fs::create_dir(&manifest).unwrap();
        assert!(PrimaryRunManifest::referenced_files(&indexes).is_none());
        cleanup_primary_run_orphans(&path);
        for run in &runs_before {
            assert!(
                indexes.join(run).exists(),
                "{run:?} survived an unreadable manifest"
            );
        }
        fs::remove_dir(&manifest).unwrap();
        assert_eq!(
            PrimaryRunManifest::referenced_files(&indexes),
            Some(Vec::new()),
            "a missing manifest references nothing"
        );
    }

    #[test]
    fn coordinated_safe_sync_failure_is_reported_to_every_batch_member() {
        const WRITERS: usize = 8;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("coordinated-sync-unknown.esql");
        let db = Arc::new(
            Db::create_with(
                &path,
                DbOptions {
                    durability: Durability::Safe,
                    safe_group_commit_delay_us: 100_000,
                    ..DbOptions::default()
                },
            )
            .unwrap(),
        );
        db.create_table(TableSchema::new(
            "docs",
            vec![Column::new("value", ColumnType::Int64)],
        ))
        .unwrap();
        db.shared.commit.lock().wal().fail_next_sync_for_test();

        // Keep the contention signal set until the elected leader has opened
        // the test's deliberately wide coalescing window.
        db.shared
            .active_state_writers
            .fetch_add(1, AtomicOrdering::Release);
        let ready = Arc::new(std::sync::Barrier::new(WRITERS));
        let handles = (0..WRITERS)
            .map(|writer| {
                let db = db.clone();
                let ready = ready.clone();
                std::thread::spawn(move || {
                    let mut record = Record::new();
                    record.insert("id", Value::Text(format!("writer-{writer}")));
                    record.insert("value", Value::Int64(writer as i64));
                    let mut transaction = db.begin();
                    transaction.insert("docs", record).unwrap();
                    ready.wait();
                    transaction.commit()
                })
            })
            .collect::<Vec<_>>();
        let outcomes = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>();
        db.shared
            .active_state_writers
            .fetch_sub(1, AtomicOrdering::Release);

        assert!(
            outcomes
                .iter()
                .all(|outcome| matches!(outcome, Err(Error::CommitUnknown(_)))),
            "every member must receive the shared sync failure: {outcomes:?}"
        );
        let stats = db.maintenance_stats();
        assert_eq!(stats.wal_syncs, 1);
        assert_eq!(stats.wal_sync_max_group_commits, WRITERS as u64);
        assert_eq!(db.scan("docs").unwrap().len(), WRITERS);

        // The failed barrier fences this handle: no later commit may be
        // acknowledged as durable on top of records that may be lost.
        let mut durable = Record::new();
        durable.insert("id", Value::Text("durable".into()));
        durable.insert("value", Value::Int64(99));
        assert!(matches!(
            db.insert("docs", durable.clone()),
            Err(Error::CommitUnknown(_))
        ));
        drop(db);
        let reopened = Db::open(&path).unwrap();
        assert_eq!(reopened.scan("docs").unwrap().len(), WRITERS);
        reopened.insert("docs", durable).unwrap();
    }

    #[test]
    fn ambiguous_manifest_refresh_adopts_generation_and_fences_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest-unknown.esql");
        let db = Db::create(&path).unwrap();
        db.create_table(TableSchema::new(
            "docs",
            vec![Column::new("value", ColumnType::Int64)],
        ))
        .unwrap();
        let mut record = Record::new();
        record.insert("id", Value::Text("a".into()));
        record.insert("value", Value::Int64(1));
        db.insert("docs", record).unwrap();

        db.shared
            .primary_test_fail_after_manifest_rename
            .store(true, AtomicOrdering::Release);
        assert!(matches!(db.checkpoint(), Err(Error::CommitUnknown(_))));
        assert!(
            wal_path(&path, 1).exists(),
            "an ambiguous fallback refresh must not delete the old WAL"
        );
        assert!(wal_path(&path, 2).exists());
        assert_eq!(
            db.get("docs", "a").unwrap().unwrap()["value"],
            Value::Int64(1)
        );

        let mut refused = Record::new();
        refused.insert("value", Value::Int64(2));
        assert!(matches!(
            db.insert("docs", refused),
            Err(Error::CommitUnknown(_))
        ));
        drop(db);

        let reopened = Db::open(&path).unwrap();
        assert_eq!(
            reopened.get("docs", "a").unwrap().unwrap()["value"],
            Value::Int64(1)
        );
        let mut accepted = Record::new();
        accepted.insert("value", Value::Int64(3));
        reopened.insert("docs", accepted).unwrap();
    }

    #[test]
    fn checkpoint_manifest_rename_failure_thaws_and_retries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest-rename-retry.esql");
        let db = Db::create(&path).unwrap();
        db.create_table(TableSchema::new(
            "docs",
            vec![Column::new("value", ColumnType::Int64)],
        ))
        .unwrap();
        let mut record = Record::new();
        record.insert("id", Value::Text("a".into()));
        record.insert("value", Value::Int64(1));
        db.insert("docs", record).unwrap();

        db.shared
            .primary_test_fail_before_manifest_rename
            .store(true, AtomicOrdering::Release);
        let error = db.checkpoint().unwrap_err();
        assert!(error
            .to_string()
            .contains("injected primary manifest rename failure"));
        assert!(
            db.shared.state.read().unwrap().index.frozen.is_none(),
            "a pre-publication failure must thaw the queryable generation"
        );
        assert_eq!(
            db.get("docs", "a").unwrap().unwrap()["value"],
            Value::Int64(1)
        );

        db.checkpoint().unwrap();
        drop(db);
        let reopened = Db::open(&path).unwrap();
        assert_eq!(
            reopened.get("docs", "a").unwrap().unwrap()["value"],
            Value::Int64(1)
        );
    }

    #[test]
    fn dead_vector_worker_with_backlog_is_reported_instead_of_waiting_forever() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("worker-failure.esql")).unwrap();
        db.shared.vector_backlog.store(1, AtomicOrdering::Release);
        db.shared
            .vector_worker_alive
            .store(false, AtomicOrdering::Release);
        *db.shared.vector_worker_error.lock_unpoisoned() = Some("injected worker failure".into());

        let error = db.wait_vector_indexing().unwrap_err();
        assert!(
            error.to_string().contains("injected worker failure"),
            "{error}"
        );

        // Restore the synthetic state before dropping the otherwise healthy
        // database and its real worker thread.
        db.shared.vector_backlog.store(0, AtomicOrdering::Release);
        db.shared
            .vector_worker_alive
            .store(true, AtomicOrdering::Release);
    }

    #[test]
    fn stale_async_vector_job_cannot_resurrect_a_deleted_record() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("stale-vector-job.esql")).unwrap();
        db.create_table(TableSchema::new(
            "docs",
            vec![Column::vector("embedding", 2)],
        ))
        .unwrap();
        db.create_vector_index(
            "docs",
            "embedding",
            VectorIndexOptions {
                mode: IndexingMode::Async,
                ..VectorIndexOptions::default()
            },
        )
        .unwrap();
        let mut record = Record::new();
        record.insert("id", Value::Text("victim".into()));
        record.insert("embedding", Value::Vector(vec![1.0, 0.0]));
        db.insert("docs", record).unwrap();
        db.wait_vector_indexing().unwrap();
        let stale_version = db.snapshot().version();
        db.delete("docs", "victim").unwrap();

        db.shared
            .vector_backlog
            .fetch_add(1, AtomicOrdering::SeqCst);
        db.shared
            .vector_tx
            .lock_unpoisoned()
            .as_ref()
            .unwrap()
            .send(VecJob {
                version: stale_version,
                table: "docs".into(),
                column: "embedding".into(),
                id: "victim".into(),
                vector: vec![1.0, 0.0],
            })
            .unwrap();
        db.wait_vector_indexing().unwrap();

        let state = db.shared.state.read().unwrap();
        let indexed = state
            .vector
            .get(&("docs".to_owned(), "embedding".to_owned()))
            .unwrap()
            .read()
            .contains_id("victim");
        assert!(!indexed);
    }

    #[test]
    fn commits_and_queries_continue_while_derived_overlays_publish() {
        struct ReleasePause(Arc<Shared>);
        impl Drop for ReleasePause {
            fn drop(&mut self) {
                self.0
                    .derived_test_pause_before_publish
                    .store(false, AtomicOrdering::Release);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("derived-background.esql");
        let db = Db::create(&path).unwrap();
        db.query(
            "CREATE TABLE docs (tag text NOT NULL, body text NOT NULL, embedding vector(2) NOT NULL)",
        )
        .unwrap();
        db.query("CREATE INDEX ON docs (tag)").unwrap();
        db.create_text_index("docs", "body").unwrap();
        db.create_vector_index("docs", "embedding", VectorIndexOptions::default())
            .unwrap();
        let mut transaction = db.begin();
        for n in 0..100 {
            let mut record = Record::new();
            record.insert("id", Value::Text(format!("doc-{n:03}")));
            record.insert("tag", Value::Text("old".into()));
            record.insert("body", Value::Text("frozen searchable text".into()));
            record.insert("embedding", Value::Vector(vec![1.0, 0.0]));
            transaction.insert("docs", record).unwrap();
        }
        transaction.commit().unwrap();

        db.shared
            .derived_test_pause_before_publish
            .store(true, AtomicOrdering::Release);
        let _release = ReleasePause(db.shared.clone());
        let memory = Db::acquire_maintenance_memory(&db.shared);
        let cs = db.shared.commit.lock();
        assert!(schedule_frozen_derived(&db.shared, memory).unwrap());
        drop(cs);

        let deadline = Instant::now() + Duration::from_secs(5);
        while !db
            .shared
            .derived_test_reached_publish
            .load(AtomicOrdering::Acquire)
        {
            assert!(
                Instant::now() < deadline,
                "derived worker did not reach publication"
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        // Exercise the coincident-threshold path: primary maintenance must
        // be deferred while the derived worker owns the maintenance pool.
        db.shared.commit.lock().memtable_bytes = db.shared.opts.memtable_max_bytes;

        let mut patch = Record::new();
        patch.insert("tag", Value::Text("new".into()));
        patch.insert("body", Value::Text("fresh generation token".into()));
        patch.insert("embedding", Value::Vector(vec![0.0, 1.0]));
        db.update("docs", "doc-000", patch).unwrap();
        db.delete("docs", "doc-001").unwrap();

        let new_ids = db
            .find_eq("docs", "tag", &Value::Text("new".into()))
            .unwrap();
        let old_ids = db
            .find_eq("docs", "tag", &Value::Text("old".into()))
            .unwrap();
        let fresh = db.search_text("docs", "body", "fresh", 10, None).unwrap();
        let nearest = db
            .search_vector(
                "docs",
                "embedding",
                &[0.0, 1.0],
                1,
                &VectorSearchOptions::default(),
            )
            .unwrap();
        assert_eq!(new_ids.len(), 1);
        assert_eq!(old_ids.len(), 98);
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].id, "doc-000");
        assert_eq!(nearest[0].id, "doc-000");

        // Maintenance must wait without owning the commit mutex: the derived
        // worker owns its memory permit and needs that mutex to publish.
        let maintenance_shared = db.shared.clone();
        let (maintenance_done, maintenance_wait) = std::sync::mpsc::channel();
        let maintenance_thread = std::thread::spawn(move || {
            let ready = lock_commit_for_maintenance(&maintenance_shared)
                .map(drop)
                .is_ok();
            maintenance_done.send(ready).unwrap();
        });
        std::thread::sleep(Duration::from_millis(20));
        assert!(matches!(
            maintenance_wait.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));

        drop(_release);
        assert!(maintenance_wait
            .recv_timeout(Duration::from_secs(5))
            .unwrap());
        maintenance_thread.join().unwrap();
        wait_for_background_derived(&db.shared).unwrap();
        assert_eq!(db.maintenance_stats().derived_publications, 1);
        assert_eq!(
            db.find_eq("docs", "tag", &Value::Text("new".into()))
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            db.search_text("docs", "body", "fresh", 10, None).unwrap()[0].id,
            "doc-000"
        );
        assert_eq!(
            db.search_vector(
                "docs",
                "embedding",
                &[0.0, 1.0],
                1,
                &VectorSearchOptions::default(),
            )
            .unwrap()[0]
                .id,
            "doc-000"
        );
        drop(db);

        let reopened = Db::open(&path).unwrap();
        assert_eq!(
            reopened
                .find_eq("docs", "tag", &Value::Text("new".into()))
                .unwrap()
                .len(),
            1
        );
        assert!(reopened.get("docs", "doc-001").unwrap().is_none());
    }

    #[test]
    fn commits_continue_and_recover_before_primary_manifest_publication() {
        struct ReleasePause(Arc<Shared>);
        impl Drop for ReleasePause {
            fn drop(&mut self) {
                self.0
                    .primary_test_pause_before_manifest
                    .store(false, AtomicOrdering::Release);
            }
        }

        fn copy_tree(from: &Path, to: &Path) {
            fs::create_dir_all(to).unwrap();
            for entry in fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let target = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy_tree(&entry.path(), &target);
                } else {
                    fs::copy(entry.path(), target).unwrap();
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("primary-publication.esql");
        let crash_copy = dir.path().join("primary-publication-crash.esql");
        let db = Db::create_with(
            &path,
            DbOptions {
                durability: Durability::Safe,
                ..DbOptions::default()
            },
        )
        .unwrap();
        db.create_table(TableSchema::new(
            "docs",
            vec![Column::new("value", ColumnType::Int64)],
        ))
        .unwrap();
        let mut first = Record::new();
        first.insert("id", Value::Text("before".into()));
        first.insert("value", Value::Int64(1));
        db.insert("docs", first).unwrap();

        db.shared
            .primary_test_pause_before_manifest
            .store(true, AtomicOrdering::Release);
        let release = ReleasePause(db.shared.clone());
        {
            let memory = Db::acquire_maintenance_memory(&db.shared);
            let mut cs = db.shared.commit.lock();
            assert!(schedule_frozen_checkpoint(&db.shared, &mut cs, memory).unwrap());
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !db
            .shared
            .primary_test_reached_manifest
            .load(AtomicOrdering::Acquire)
        {
            assert!(
                Instant::now() < deadline,
                "primary worker did not reach manifest publication"
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        // The worker owns only the primary publication mutex here. This Safe
        // commit must complete and sync its active successor WAL independently.
        let mut tail = Record::new();
        tail.insert("id", Value::Text("during".into()));
        tail.insert("value", Value::Int64(2));
        db.insert("docs", tail).unwrap();

        // Snapshot the durable files at the exact crash boundary: the old
        // canonical manifest is still visible, while bridge + active WALs
        // contain all acknowledged versions.
        copy_tree(&path, &crash_copy);
        let recovered = Db::open_with(
            &crash_copy,
            DbOptions {
                durability: Durability::Safe,
                ..DbOptions::default()
            },
        )
        .unwrap();
        assert_eq!(recovered.scan("docs").unwrap().len(), 2);
        assert_eq!(
            recovered.get("docs", "during").unwrap().unwrap()["value"],
            Value::Int64(2)
        );
        drop(recovered);

        drop(release);
        wait_for_background_checkpoint(&db.shared).unwrap();
        assert_eq!(db.scan("docs").unwrap().len(), 2);
        drop(db);

        let reopened = Db::open(&path).unwrap();
        assert_eq!(reopened.scan("docs").unwrap().len(), 2);
    }

    #[test]
    fn retried_derived_publication_preserves_the_frozen_generation() {
        let dir = tempfile::tempdir().unwrap();
        let spill = dir.path().join("derived-retry-spill");
        let db = Db::create_with(
            dir.path().join("derived-retry-generation.esql"),
            DbOptions {
                memory: MemoryOptions {
                    spill_directory: Some(spill.clone()),
                    ..MemoryOptions::default()
                },
                ..DbOptions::default()
            },
        )
        .unwrap();
        db.query("CREATE TABLE docs (tag text NOT NULL, body text NOT NULL, embedding vector(2) NOT NULL)")
            .unwrap();
        db.query("CREATE INDEX ON docs (tag)").unwrap();
        db.create_text_index("docs", "body").unwrap();
        db.create_vector_index("docs", "embedding", VectorIndexOptions::default())
            .unwrap();

        let mut record = Record::new();
        record.insert("id", Value::Text("doc".into()));
        record.insert("tag", Value::Text("old".into()));
        record.insert("body", Value::Text("old body".into()));
        record.insert("embedding", Value::Vector(vec![1.0, 0.0]));
        db.insert("docs", record).unwrap();

        let frozen_generation = {
            let _commit = db.shared.commit.lock();
            let mut state = db.shared.state.write().unwrap();
            let generation = state.committed_version;
            state
                .secondary
                .get_mut(&single_secondary_index_key("docs", "tag"))
                .unwrap()
                .freeze_delta(generation)
                .unwrap();
            state
                .text
                .get(&("docs".into(), "body".into()))
                .unwrap()
                .write()
                .freeze_delta_background(generation)
                .unwrap();
            state
                .vector
                .get(&("docs".into(), "embedding".into()))
                .unwrap()
                .write()
                .freeze_delta_background(generation)
                .unwrap();
            generation
        };

        let mut patch = Record::new();
        patch.insert("tag", Value::Text("new".into()));
        patch.insert("body", Value::Text("new body".into()));
        patch.insert("embedding", Value::Vector(vec![0.0, 1.0]));
        db.update("docs", "doc", patch).unwrap();

        if spill.is_dir() {
            fs::remove_dir(&spill).unwrap();
        }
        fs::write(&spill, b"block create_dir_all").unwrap();
        let memory = Db::acquire_maintenance_memory(&db.shared);
        let commit = db.shared.commit.lock();
        assert!(schedule_frozen_derived(&db.shared, memory).unwrap());
        drop(commit);
        assert!(wait_for_background_derived(&db.shared).is_err());
        let retained_after_failure = {
            let state = db.shared.state.read().unwrap();
            assert!(state.has_frozen_derived());
            state
                .index
                .delta_memory_bytes()
                .saturating_add(state.derived_delta_memory_bytes_including_frozen())
        };
        let memory_after_failure = db.global_memory_stats();
        assert_eq!(memory_after_failure.maintenance_in_use_bytes, 0);
        assert_eq!(
            memory_after_failure.index_delta_bytes,
            retained_after_failure as u64
        );

        fs::remove_file(&spill).unwrap();
        fs::create_dir(&spill).unwrap();
        let memory = Db::acquire_maintenance_memory(&db.shared);
        let commit = db.shared.commit.lock();
        assert!(schedule_frozen_derived(&db.shared, memory).unwrap());
        drop(commit);
        wait_for_background_derived(&db.shared).unwrap();

        let state = db.shared.state.read().unwrap();
        assert_eq!(
            state
                .secondary
                .get(&single_secondary_index_key("docs", "tag"))
                .unwrap()
                .runs
                .last()
                .unwrap()
                .meta
                .generation,
            frozen_generation
        );
        assert_eq!(
            state
                .text
                .get(&("docs".into(), "body".into()))
                .unwrap()
                .read()
                .runs
                .last()
                .unwrap()
                .meta
                .generation,
            frozen_generation
        );
        assert_eq!(
            state
                .vector
                .get(&("docs".into(), "embedding".into()))
                .unwrap()
                .read()
                .frozen_generation(),
            None
        );
    }

    #[test]
    fn derived_manifest_rename_and_sync_failures_preserve_queryability() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("derived-manifest-failures.esql");
        let db = Db::create(&path).unwrap();
        db.query("CREATE TABLE docs (tag text NOT NULL)").unwrap();
        db.query("CREATE INDEX ON docs (tag)").unwrap();

        let mut first = Record::new();
        first.insert("id", Value::Text("a".into()));
        first.insert("tag", Value::Text("kept".into()));
        db.insert("docs", first).unwrap();
        db.shared
            .derived_test_fail_before_manifest_rename
            .store(true, AtomicOrdering::Release);
        let error = db.checkpoint().unwrap_err();
        assert!(error
            .to_string()
            .contains("injected derived manifest rename failure"));
        assert_eq!(
            db.find_eq("docs", "tag", &Value::Text("kept".into()))
                .unwrap()
                .len(),
            1,
            "the frozen overlay remains queryable after a failed rename"
        );

        db.checkpoint().unwrap();
        let mut second = Record::new();
        second.insert("id", Value::Text("b".into()));
        second.insert("tag", Value::Text("kept".into()));
        db.insert("docs", second).unwrap();
        db.shared
            .derived_test_fail_after_manifest_rename
            .store(true, AtomicOrdering::Release);
        let error = db.checkpoint().unwrap_err();
        assert!(error
            .to_string()
            .contains("injected derived manifest directory sync failure"));
        assert_eq!(
            db.find_eq("docs", "tag", &Value::Text("kept".into()))
                .unwrap()
                .len(),
            2,
            "a logically renamed disposable manifest is adopted before reporting fsync failure"
        );
        drop(db);

        let reopened = Db::open(&path).unwrap();
        assert_eq!(
            reopened
                .find_eq("docs", "tag", &Value::Text("kept".into()))
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn open_cleans_only_abandoned_derived_publication_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending-cleanup.esql");
        drop(Db::create(&path).unwrap());

        let pending_index = path.join(INDEXES_DIR).join("orphan.derived-pending");
        let pending_vector = path.join(VECTORS_DIR).join("orphan.derived-pending.tmp");
        let unrelated = path.join(INDEXES_DIR).join("keep.pending");
        fs::write(&pending_index, b"pending").unwrap();
        fs::write(&pending_vector, b"pending").unwrap();
        fs::write(&unrelated, b"keep").unwrap();

        drop(Db::open(&path).unwrap());
        assert!(!pending_index.exists());
        assert!(!pending_vector.exists());
        assert!(unrelated.exists());
    }

    fn run_summary(file: &str, live: usize, nodes: usize) -> MappedRunSummary {
        MappedRunSummary {
            file: file.to_owned(),
            bytes: nodes as u64 * 300,
            nodes,
            live,
        }
    }

    #[test]
    fn vector_merge_group_selection_is_size_tiered_and_budgeted() {
        let big = usize::MAX;
        // Four comparable small runs merge; the large base is left alone.
        let runs = vec![
            run_summary("base", 5_000, 5_000),
            run_summary("a", 100, 120),
            run_summary("b", 130, 130),
            run_summary("c", 110, 110),
            run_summary("d", 190, 200),
        ];
        let none = HashSet::new();
        let (mut chosen, estimate) = select_vector_merge_group(&runs, big, &none).expect("group");
        chosen.sort();
        assert_eq!(chosen, vec!["a", "b", "c", "d"]);
        assert_eq!(estimate, (100 + 130 + 110 + 190) * 300 * 5 / 4);

        // Fewer than the fanout never merges, however small the runs.
        assert!(select_vector_merge_group(&runs[1..4], big, &none).is_none());

        // Rejected runs are invisible to the planner.
        let rejected: HashSet<String> = ["a".to_owned()].into_iter().collect();
        assert!(select_vector_merge_group(&runs, big, &rejected).is_none());

        // A run more than twice the group's smallest member starts a new tier.
        let tiered = vec![
            run_summary("a", 100, 100),
            run_summary("b", 100, 100),
            run_summary("c", 100, 100),
            run_summary("d", 250, 250),
            run_summary("e", 260, 260),
        ];
        assert!(select_vector_merge_group(&tiered, big, &none).is_none());

        // The estimate must fit the maintenance budget; a group that does not
        // fit is trimmed to the smallest members and dropped below the fanout.
        let budget_for_two = 2 * 100 * 300 * 5 / 4 + 1;
        assert!(select_vector_merge_group(&runs, budget_for_two, &none).is_none());

        // Runs without live vectors are garbage and merge regardless of size.
        let garbage = vec![
            run_summary("a", 0, 900),
            run_summary("b", 0, 10),
            run_summary("c", 1, 500),
            run_summary("d", 2, 5),
        ];
        assert_eq!(
            select_vector_merge_group(&garbage, big, &none).map(|(g, _)| g.len()),
            Some(4)
        );

        // Anonymous mappings (no file) can never be merged.
        let anonymous: Vec<_> = (0..5).map(|_| run_summary("", 10, 10)).collect();
        assert!(select_vector_merge_group(&anonymous, big, &none).is_none());
    }

    #[test]
    fn vector_run_merge_reflects_changes_made_while_it_ran() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("merge.esql");
        let schema = TableSchema::new(
            "docs",
            vec![
                Column::new("n", ColumnType::Int64),
                Column::vector("embedding", 8),
            ],
        );
        let vector_for = |n: usize| -> Vec<f32> {
            (0..8)
                .map(|d| ((n * 31 + d * 17) % 100) as f32 / 50.0 - 1.0)
                .collect()
        };
        let insert_batch = |db: &Db, from: usize| {
            for n in from..from + 40 {
                let mut record = Record::new();
                record.insert("id", Value::Text(format!("d{n:03}")));
                record.insert("n", Value::Int64(n as i64));
                record.insert("embedding", Value::Vector(vector_for(n)));
                db.insert("docs", record).unwrap();
            }
        };
        let search = |db: &Db, q: &[f32], k: usize| -> Vec<String> {
            db.search_vector(
                "docs",
                "embedding",
                q,
                k,
                &VectorSearchOptions {
                    ef_search: Some(400),
                    ..Default::default()
                },
            )
            .unwrap()
            .into_iter()
            .map(|hit| hit.id)
            .collect()
        };

        // Three sessions leave a base plus two runs: below the merge fanout,
        // so opening schedules nothing.
        {
            let db = Db::create(&path).unwrap();
            db.create_table(schema).unwrap();
            db.create_vector_index("docs", "embedding", VectorIndexOptions::default())
                .unwrap();
            insert_batch(&db, 0);
        }
        for from in [40, 80] {
            let db = Db::open(&path).unwrap();
            insert_batch(&db, from);
        }
        let db = Db::open(&path).unwrap();
        assert_eq!(db.maintenance_stats().vector_runs, 3);
        // Stop the maintenance worker so this test drives the merge itself.
        *db.shared.maintenance_tx.lock_unpoisoned() = None;
        for from in [120, 160] {
            insert_batch(&db, from);
            consolidate_derived_indexes(&db.shared).unwrap();
        }
        assert_eq!(db.maintenance_stats().vector_runs, 5);

        let plan = plan_vector_merge(&db.shared).expect("five comparable runs merge");
        assert_eq!(plan.selected.len(), 5);
        let live_before: usize = plan.selected.iter().map(|(_, live)| live.len()).sum();
        assert_eq!(live_before, 200);

        // Between the plan and the publication: a delete inside an old run
        // and an update that moves a vector out of one.
        assert!(db.delete("docs", "d003").unwrap());
        let far = vec![7.0; 8];
        let mut patch = Record::new();
        patch.insert("embedding", Value::Vector(far.clone()));
        db.update("docs", "d045", patch).unwrap();

        let built = build_vector_merge(&db.shared, &plan).unwrap();
        let new_path = built
            .as_ref()
            .map(|(path, _)| path.clone())
            .expect("live vectors remain");
        assert!(new_path.exists());
        assert!(publish_vector_merge(&db.shared, &plan, built).unwrap());

        let stats = db.maintenance_stats();
        assert_eq!(stats.vector_runs, 1, "five runs became one");
        let all = search(&db, &vector_for(1), 200);
        assert_eq!(all.len(), 199, "one deleted record is gone");
        assert!(!all.contains(&"d003".to_owned()));
        assert_eq!(search(&db, &far, 1), vec!["d045".to_owned()]);
        assert_ne!(search(&db, &vector_for(45), 1)[0], "d045");
        for (file, _) in &plan.selected {
            assert!(
                !path.join(VECTORS_DIR).join(file).exists(),
                "{file} removed"
            );
        }
        let manifest = DerivedRunManifest::load_at_most(
            &vidx_manifest_path(&path, "docs", "embedding"),
            DerivedRunKind::Vector,
            "docs",
            "embedding",
            u64::MAX,
        )
        .unwrap();
        assert_eq!(manifest.runs.len(), 1);
        assert_eq!(
            path.join(VECTORS_DIR).join(&manifest.runs[0].file),
            new_path
        );

        // A reopen maps the merged run plus the close flush and agrees.
        let expected = search(&db, &vector_for(7), 10);
        drop(db);
        let db = Db::open(&path).unwrap();
        assert_eq!(search(&db, &vector_for(7), 10), expected);
        assert_eq!(search(&db, &far, 1), vec!["d045".to_owned()]);
        assert!(!search(&db, &vector_for(1), 200).contains(&"d003".to_owned()));
        assert_eq!(db.maintenance_stats().vector_runs, 2);
    }

    #[test]
    fn frozen_leases_never_wait_for_merge_memory_but_explicit_maintenance_does() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("lease.esql")).unwrap();
        let shared = db.shared.clone();
        let pool = shared.opts.memory.maintenance_pool_bytes;

        // A running merge holds half the pool as plain memory.
        let merge_memory = shared
            .memory_governor
            .acquire(MemoryPool::Maintenance, pool / 2);

        // A frozen heap larger than what is left is accounted immediately.
        let started = Instant::now();
        let frozen = acquire_frozen_lease(&shared, pool);
        assert!(started.elapsed() < Duration::from_millis(200));
        assert!(
            shared.memory_governor.stats().maintenance_in_use_bytes > pool as u64,
            "frozen accounting may overdraft the pool while the merge runs"
        );
        // The exclusion is held: a second frozen lease has to wait.
        assert!(try_acquire_frozen_lease(&shared, 1).is_none());
        drop(frozen);
        assert!(try_acquire_frozen_lease(&shared, 1).is_some());

        // Explicit maintenance wants the whole pool and waits for the merge.
        let waiter_shared = shared.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let lease = Db::acquire_maintenance_memory(&waiter_shared);
            done_tx.send(()).unwrap();
            drop(lease);
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(matches!(
            done_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        drop(merge_memory);
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        waiter.join().unwrap();
        assert_eq!(shared.memory_governor.stats().maintenance_in_use_bytes, 0);
    }
}

/// A database written before format_version 3 keeps its column names inside
/// every payload. This engine reads both forms and converts as it rewrites,
/// so these tests fill a database in the old form, reopen it, and compare it
/// row by row.
#[cfg(test)]
mod payload_migration_tests {
    use super::*;
    use crate::QueryOutput;

    fn legacy<T>(body: impl FnOnce() -> T) -> T {
        WRITE_NAMED_PAYLOADS.with(|flag| flag.set(true));
        let out = body();
        WRITE_NAMED_PAYLOADS.with(|flag| flag.set(false));
        out
    }

    /// Every column type the engine stores, so nothing converts by accident.
    fn seed_schema(db: &Db) {
        db.query(
            "CREATE TABLE things (\
                 id int AUTO_INCREMENT PRIMARY KEY, \
                 label text NOT NULL, \
                 body text, \
                 count int64, \
                 ratio float64, \
                 flag bool, \
                 payload blob, \
                 happened timestamp, \
                 day date, \
                 clock time, \
                 metadata json, \
                 embedding vector(3))",
        )
        .expect("ddl");
        db.query("CREATE INDEX ON things (label)").expect("index");
        db.create_text_index("things", "body").expect("text index");
    }

    fn row_params(n: i64) -> Vec<Value> {
        vec![
            Value::Text(format!("label-{}", n % 37)),
            Value::Text(format!("the quick brown fox number {n} jumps")),
            Value::Int64(n * 3),
            Value::Float64(n as f64 / 7.0),
            Value::Bool(n % 2 == 0),
            Value::Blob(vec![(n % 251) as u8; 1 + (n % 5) as usize]),
            Value::Timestamp(1_700_000_000_000_000 + n),
            Value::Date(20_000 + (n % 500) as i32),
            Value::Time((n % 86_400) * 1_000_000),
            Value::Json(serde_json::json!({ "n": n, "tag": format!("t{n}") })),
            Value::Vector(vec![n as f32, -(n as f32), 0.5]),
        ]
    }

    const INSERT: &str = "INSERT INTO things \
         (label, body, count, ratio, flag, payload, happened, day, clock, metadata, embedding) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";

    fn snapshot(db: &Db) -> Vec<(String, Record)> {
        let mut rows = db.scan("things").expect("scan");
        rows.sort_by(|left, right| left.0.cmp(&right.0));
        rows
    }

    #[test]
    fn a_database_written_before_positional_payloads_reads_and_converts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.esql");

        let expected = legacy(|| {
            let db = Db::create(&path).expect("create");
            seed_schema(&db);
            let mut txn = db.begin();
            for n in 0..400 {
                txn.query_params(INSERT, &row_params(n)).expect("insert");
            }
            txn.commit().expect("commit");
            // Updates and deletes, so versions of both forms coexist per row.
            db.query("UPDATE things SET count = count + 1 WHERE flag = true")
                .expect("update");
            db.query("DELETE FROM things WHERE count < 30")
                .expect("delete");
            db.checkpoint().expect("checkpoint");
            let expected = snapshot(&db);
            assert!(expected.len() > 300, "seeded {} rows", expected.len());
            expected
        });

        // Reopened by an engine that writes the new form: the old payloads
        // must still read back value for value.
        let db = Db::open(&path).expect("reopen");
        assert_eq!(snapshot(&db), expected, "rows changed on reopen");
        let db = checked(db, &path);

        // New writes are positional while the seeded rows are not, so both
        // forms are live in the same table at the same time: the state an
        // interrupted conversion leaves behind.
        let mut txn = db.begin();
        for n in 1000..1100 {
            txn.query_params(INSERT, &row_params(n)).expect("insert");
        }
        txn.commit().expect("commit");
        db.query("UPDATE things SET ratio = 1.5 WHERE label = 'label-3'")
            .expect("update");
        let mixed = snapshot(&db);
        assert!(mixed.len() > expected.len());
        let db = checked(db, &path);

        // Indexes built over the old payloads still resolve.
        let found = db
            .query_params(
                "SELECT count FROM things WHERE label = ? ORDER BY count",
                &[Value::Text("label-5".into())],
            )
            .expect("indexed read");
        let QueryOutput::Rows { rows, .. } = found else {
            panic!("expected rows")
        };
        assert!(!rows.is_empty(), "the secondary index lost its rows");

        // Compaction is what converts: after it no payload carries names.
        db.compact().expect("compact");
        assert_eq!(snapshot(&db), mixed, "compaction changed the rows");
        assert_eq!(
            named_payloads_left(&db),
            0,
            "compaction left payloads in the pre-3 form"
        );
        let reopened = checked(db, &path);
        assert_eq!(snapshot(&reopened), mixed);
    }

    /// `check` wants the database closed, so close it, check, and reopen.
    fn checked(db: Db, path: &Path) -> Db {
        drop(db);
        let report = crate::check(path).expect("check");
        assert!(report.errors.is_empty(), "check: {:?}", report.errors);
        Db::open(path).expect("reopen after check")
    }

    /// How many visible payloads still store their column names.
    fn named_payloads_left(db: &Db) -> usize {
        let st = db.shared.state.read().unwrap();
        let mut left = 0usize;
        st.index
            .visit_table("things", None, |_id, versions| {
                for version in versions {
                    if let Some(payload) = payload_bytes(&st.readers, &version.kind)? {
                        let mut pos = 0usize;
                        if !read_payload_header(&payload, &mut pos)?.positional {
                            left += 1;
                        }
                    }
                }
                Ok(true)
            })
            .expect("visit");
        left
    }

    /// What the conversion buys on disk, for a row of the shape this suite
    /// seeds: exactly the bytes the names took, on every version of every row.
    #[test]
    fn dropping_the_names_shrinks_a_payload_by_their_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("size.esql")).expect("create");
        seed_schema(&db);
        db.query_params(INSERT, &row_params(1)).expect("insert");
        let schema = {
            let st = db.shared.state.read().unwrap();
            st.catalog.table("things").expect("seeded").clone()
        };
        let record = db.scan("things").expect("scan").remove(0).1;
        let record = normalize_record(&schema, record).expect("normalize");
        let mut positional = Vec::new();
        encode_record_ordered_as(&mut positional, &schema, &record, None, false).expect("encode");
        let mut named = Vec::new();
        encode_record_ordered_as(&mut named, &schema, &record, None, true).expect("encode named");
        let names: usize = schema
            .columns
            .iter()
            .map(|column| 2 + column.name.len())
            .sum();
        assert_eq!(named.len() - positional.len(), names);
        assert!(
            positional.len() * 4 < named.len() * 3,
            "expected at least a quarter off: {} vs {}",
            positional.len(),
            named.len()
        );
    }

    #[test]
    fn a_manifest_from_the_previous_format_version_still_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v2.esql");
        {
            let db = Db::create(&path).expect("create");
            db.query("CREATE TABLE t (n int64 NOT NULL)").expect("ddl");
            db.query_params("INSERT INTO t (n) VALUES (?)", &[Value::Int64(7)])
                .expect("insert");
            db.checkpoint().expect("checkpoint");
        }
        assert!(crate::schema::format_version_is_readable(2));
        assert!(!crate::schema::format_version_is_readable(1));
        assert!(!crate::schema::format_version_is_readable(
            FORMAT_VERSION + 1
        ));
        let db = Db::open(&path).expect("reopen");
        assert_eq!(db.scan("t").expect("scan").len(), 1);
    }

    #[test]
    fn dropping_a_column_of_a_positional_payload_keeps_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("drop.esql");
        let db = Db::create(&path).expect("create");
        db.query("CREATE TABLE t (a int64 NOT NULL, b text NOT NULL, c float64 NOT NULL)")
            .expect("ddl");
        for n in 0..50i64 {
            db.query_params(
                "INSERT INTO t (a, b, c) VALUES (?, ?, ?)",
                &[
                    Value::Int64(n),
                    Value::Text(format!("b{n}")),
                    Value::Float64(n as f64),
                ],
            )
            .expect("insert");
        }
        db.query("ALTER TABLE t DROP COLUMN b").expect("drop");
        let rows = db.scan("t").expect("scan");
        assert_eq!(rows.len(), 50);
        for (_, record) in &rows {
            assert!(record.get("b").is_none(), "dropped column came back");
            let Some(Value::Int64(a)) = record.get("a") else {
                panic!("lost a")
            };
            assert_eq!(record.get("c"), Some(&Value::Float64(*a as f64)));
        }
        checked(db, &path);
    }

    #[test]
    fn adding_a_column_leaves_older_positional_rows_readable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("add.esql");
        let db = Db::create(&path).expect("create");
        db.query("CREATE TABLE t (a int64 NOT NULL, b text NOT NULL)")
            .expect("ddl");
        for n in 0..20i64 {
            db.query_params(
                "INSERT INTO t (a, b) VALUES (?, ?)",
                &[Value::Int64(n), Value::Text(format!("b{n}"))],
            )
            .expect("insert");
        }
        db.query("ALTER TABLE t ADD COLUMN c int64").expect("add");
        for (_, record) in db.scan("t").expect("scan") {
            // Rows written before the column read it as absent, which the
            // SQL layer surfaces as NULL.
            assert!(record.get("c").is_none_or(Value::is_null));
            assert!(
                record.get("b").is_some(),
                "lost a column before the new one"
            );
        }
        db.query_params(
            "INSERT INTO t (a, b, c) VALUES (?, ?, ?)",
            &[
                Value::Int64(99),
                Value::Text("last".into()),
                Value::Int64(5),
            ],
        )
        .expect("insert wide");
        let QueryOutput::Rows { rows, .. } = db
            .query("SELECT b FROM t WHERE c = 5")
            .expect("select by new column")
        else {
            panic!("expected rows")
        };
        assert_eq!(rows, vec![vec![Value::Text("last".into())]]);
        checked(db, &path);
    }
}

/// A projection that leaves out a declared `id` must not have the physical row
/// key put on it.
///
/// The engine surfaces its physical key as `id` for tables that declare none.
/// Three read paths decided that by asking the decoded row whether it already
/// had an `id`, which is false whenever a projection simply left the column
/// out. Those rows then carried the ULID under `id` — invisible through SQL,
/// which projects the columns the caller asked for, but the insert copied the
/// row's shared column names out of the layout they came from, and a matched
/// row went from three or four allocations to ten or eleven.
#[cfg(test)]
mod identity_rekey_tests {
    use super::*;
    use crate::QueryOutput;
    use std::collections::BTreeMap;

    /// Rewrite the database's catalog so no table claims identity keying,
    /// which is what a catalog written before the flag existed looks like.
    /// Published through the normal manifest path, so the result is a
    /// database an older engine could have produced.
    fn make_it_look_old(path: &Path) {
        let (manifest, _) = Manifest::load(path).unwrap();
        let mut catalog = manifest.catalog.clone().expect("seeded catalog");
        assert!(
            catalog.tables.iter().any(|table| table.identity_keyed),
            "the seeded database should have been identity keyed"
        );
        for table in catalog.tables.iter_mut() {
            table.identity_keyed = false;
        }
        Manifest {
            catalog: Some(catalog.clone()),
            ..manifest
        }
        .publish(path)
        .unwrap();
        catalog.save(&path.join(CATALOG_FILE)).unwrap();
    }

    fn rows_by_id(db: &Db) -> BTreeMap<i64, (String, i64)> {
        let QueryOutput::Rows { rows, .. } = db
            .query("SELECT id, label, bucket FROM items ORDER BY id")
            .unwrap()
        else {
            panic!("expected rows")
        };
        rows.into_iter()
            .map(|row| match (&row[0], &row[1], &row[2]) {
                (Value::Int64(id), Value::Text(label), Value::Int64(bucket)) => {
                    (*id, (label.clone(), *bucket))
                }
                other => panic!("unexpected row {other:?}"),
            })
            .collect()
    }

    #[test]
    fn an_old_database_converts_itself_and_keeps_every_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.esql");
        let mut expected = BTreeMap::new();
        {
            let db = Db::create(&path).unwrap();
            db.query(
                "CREATE TABLE items (id int AUTO_INCREMENT PRIMARY KEY, \
                 label text NOT NULL, bucket int NOT NULL)",
            )
            .unwrap();
            db.query("CREATE INDEX ON items (bucket)").unwrap();
            for n in 1..=40i64 {
                db.query_params(
                    "INSERT INTO items (label, bucket) VALUES (?, ?)",
                    &[Value::Text(format!("label {n}")), Value::Int64(n % 7)],
                )
                .unwrap();
                expected.insert(n, (format!("label {n}"), n % 7));
            }
            // A delete and an update, so the conversion meets tombstones and
            // several versions of one row.
            db.query("DELETE FROM items WHERE id = 3").unwrap();
            expected.remove(&3);
            db.query("UPDATE items SET label = 'changed' WHERE id = 5")
                .unwrap();
            expected.insert(5, ("changed".to_owned(), 5));
            db.checkpoint().unwrap();
        }
        make_it_look_old(&path);

        // Opening converts. Every row survives, value for value.
        let db = Db::open(&path).unwrap();
        assert_eq!(rows_by_id(&db), expected, "a row changed during conversion");

        // The physical key is the declared identity now, so a scan is ordered
        // by it.
        let scanned: Vec<String> = db
            .scan("items")
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(scanned.len(), expected.len());
        assert_eq_il(&scanned);

        // The secondary index on another column survived its rebuild.
        let QueryOutput::Rows { rows, .. } = db
            .query_params("SELECT id FROM items WHERE bucket = ?", &[Value::Int64(2)])
            .unwrap()
        else {
            panic!("expected rows")
        };
        assert!(!rows.is_empty(), "the derived index lost its rows");

        // Writing continues where the identity left off.
        db.query_params(
            "INSERT INTO items (label, bucket) VALUES (?, ?)",
            &[Value::Text("after".into()), Value::Int64(1)],
        )
        .unwrap();
        let after = rows_by_id(&db);
        assert_eq!(after.len(), expected.len() + 1);
        assert_eq!(
            after.keys().next_back(),
            Some(&41),
            "the identity high water mark did not survive the conversion"
        );

        // Reopening does not convert again.
        drop(db);
        let db = Db::open(&path).unwrap();
        assert_eq!(rows_by_id(&db), after);
        drop(db);
        assert!(crate::check(&path).is_ok());
    }

    fn assert_eq_il(scanned: &[String]) {
        assert_eq!(scanned[0], identity_key(1));
        assert!(scanned.windows(2).all(|pair| pair[0] < pair[1]));
    }

    /// The two states a `kill -9` can leave the conversion in. Both are
    /// replayed by `open` through the same `ddl.json` record the DDL
    /// statements use, so each step has to be idempotent.
    #[test]
    fn a_conversion_interrupted_after_recording_its_intent_finishes_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("interrupted.esql");
        let mut expected = BTreeMap::new();
        {
            let db = Db::create(&path).unwrap();
            db.query(
                "CREATE TABLE items (id int AUTO_INCREMENT PRIMARY KEY, \
                 label text NOT NULL, bucket int NOT NULL)",
            )
            .unwrap();
            for n in 1..=12i64 {
                db.query_params(
                    "INSERT INTO items (label, bucket) VALUES (?, ?)",
                    &[Value::Text(format!("label {n}")), Value::Int64(n % 3)],
                )
                .unwrap();
                expected.insert(n, (format!("label {n}"), n % 3));
            }
            db.checkpoint().unwrap();
        }
        make_it_look_old(&path);
        // Killed right after the intent was recorded and before any data
        // moved: the record is on disk, the rows are still ULID keyed.
        DdlIntent::RekeyByIdentity.write(&path).unwrap();

        let db = Db::open(&path).unwrap();
        assert_eq!(rows_by_id(&db), expected, "a row was lost mid-conversion");
        assert!(
            DdlIntent::load(&path).unwrap().is_none(),
            "the record should be cleared once the conversion completed"
        );
        assert_eq_il(
            &db.scan("items")
                .unwrap()
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
        );
        drop(db);
        assert!(crate::check(&path).is_ok());
    }

    #[test]
    fn a_conversion_interrupted_before_clearing_its_intent_replays_harmlessly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replayed.esql");
        let mut expected = BTreeMap::new();
        {
            let db = Db::create(&path).unwrap();
            db.query(
                "CREATE TABLE items (id int AUTO_INCREMENT PRIMARY KEY, \
                 label text NOT NULL, bucket int NOT NULL)",
            )
            .unwrap();
            for n in 1..=12i64 {
                db.query_params(
                    "INSERT INTO items (label, bucket) VALUES (?, ?)",
                    &[Value::Text(format!("label {n}")), Value::Int64(n % 3)],
                )
                .unwrap();
                expected.insert(n, (format!("label {n}"), n % 3));
            }
            db.checkpoint().unwrap();
        }
        // Killed after the data was converted and before the record was
        // cleared: the replay re-keys rows that are already keyed, which must
        // land on the same keys and the same rows.
        DdlIntent::RekeyByIdentity.write(&path).unwrap();

        let db = Db::open(&path).unwrap();
        assert_eq!(rows_by_id(&db), expected, "the replay changed a row");
        assert!(DdlIntent::load(&path).unwrap().is_none());
        assert_eq_il(
            &db.scan("items")
                .unwrap()
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
        );
        drop(db);
        assert!(crate::check(&path).is_ok());
    }

    #[test]
    fn a_database_already_keyed_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.esql");
        let db = Db::create(&path).unwrap();
        db.query("CREATE TABLE items (id int AUTO_INCREMENT PRIMARY KEY, label text NOT NULL)")
            .unwrap();
        db.query_params(
            "INSERT INTO items (label) VALUES (?)",
            &[Value::Text("one".into())],
        )
        .unwrap();
        let before = db.scan("items").unwrap();
        drop(db);
        let db = Db::open(&path).unwrap();
        assert_eq!(db.scan("items").unwrap(), before);
    }
}

#[cfg(test)]
mod identity_keying_tests {
    use super::*;
    use crate::QueryOutput;

    #[test]
    fn a_declared_id_becomes_the_row_key() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("keyed.esql")).unwrap();
        db.query("CREATE TABLE p (id int AUTO_INCREMENT PRIMARY KEY, note text NOT NULL)")
            .unwrap();
        for note in ["one", "two", "three"] {
            db.query_params(
                "INSERT INTO p (note) VALUES (?)",
                &[Value::Text(note.into())],
            )
            .unwrap();
        }
        let rows = db.scan("p").unwrap();
        assert_eq!(rows.len(), 3);
        // The physical key is the identity, zero padded so it sorts like one.
        assert_eq!(rows[0].0, identity_key(1));
        assert_eq!(rows[1].0, identity_key(2));
        assert_eq!(rows[2].0, identity_key(3));
        assert_eq!(rows[0].1.get("note"), Some(&Value::Text("one".into())));

        // And the row is reachable by its declared id, which is now one hop.
        let QueryOutput::Rows { rows, .. } = db
            .query_params("SELECT note FROM p WHERE id = ?", &[Value::Int64(2)])
            .unwrap()
        else {
            panic!("expected rows")
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0], Value::Text("two".into()));
    }

    #[test]
    fn a_scan_of_a_keyed_table_is_ordered_by_the_declared_id() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("order.esql")).unwrap();
        db.query("CREATE TABLE p (id int AUTO_INCREMENT PRIMARY KEY, n int NOT NULL)")
            .unwrap();
        // Explicit ids out of order: the scan must still hand them back in
        // identity order, which is what the padded key buys.
        for id in [30i64, 4, 17, 200] {
            db.query_params(
                "INSERT INTO p (id, n) VALUES (?, ?)",
                &[Value::Int64(id), Value::Int64(id * 2)],
            )
            .unwrap();
        }
        let seen: Vec<i64> = db
            .scan("p")
            .unwrap()
            .into_iter()
            .map(|(_, record)| match record.get("id") {
                Some(Value::Int64(value)) => *value,
                other => panic!("unexpected id {other:?}"),
            })
            .collect();
        assert_eq!(seen, vec![4, 17, 30, 200]);
    }

    /// A catalog written before identity keying existed must keep the keying
    /// its rows are actually stored under, which is what the absent field
    /// defaulting to false means.
    #[test]
    fn a_catalog_without_the_flag_is_not_identity_keyed() {
        let json = r#"{"name":"p","columns":[
            {"name":"id","type":"int64","identity":true},
            {"name":"note","type":"text"}]}"#;
        let schema: TableSchema = serde_json::from_str(json).unwrap();
        assert!(!schema.has_implicit_id(), "the table declares its own id");
        assert!(
            !schema.identity_keyed,
            "an older catalog must not claim identity keying"
        );
        assert!(!schema.keyed_by_identity());
    }
}

#[cfg(test)]
mod projected_id_tests {
    use super::*;

    fn seeded() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("ids.esql")).unwrap();
        db.query(
            "CREATE TABLE p (id int AUTO_INCREMENT PRIMARY KEY, bucket int NOT NULL, \
             note text NOT NULL)",
        )
        .unwrap();
        db.query("CREATE INDEX ON p (bucket)").unwrap();
        for n in 0..40i64 {
            db.query_params(
                "INSERT INTO p (bucket, note) VALUES (?, ?)",
                &[Value::Int64(7), Value::Text(format!("note {n}"))],
            )
            .unwrap();
        }
        (dir, db)
    }

    #[test]
    fn an_indexed_batch_leaves_a_projection_without_its_declared_id_alone() {
        let (_dir, db) = seeded();
        let keep = ["note"];
        let batch = db
            .find_eq_batch_keep_unbudgeted(
                "p",
                "bucket",
                &Value::Int64(7),
                None,
                64,
                Some(&keep),
                true,
            )
            .unwrap();
        assert_eq!(batch.rows.len(), 40);
        for record in &batch.rows {
            assert!(
                record.get(ID_COLUMN).is_none(),
                "the physical key was put on a row that declares its own id: {:?}",
                record.get(ID_COLUMN)
            );
            assert!(record.get("note").is_some());
        }
    }

    #[test]
    fn a_table_without_a_declared_id_still_gets_the_physical_key() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("implicit.esql")).unwrap();
        db.query("CREATE TABLE q (n int64 NOT NULL)").unwrap();
        db.query("CREATE INDEX ON q (n)").unwrap();
        db.query_params("INSERT INTO q (n) VALUES (?)", &[Value::Int64(5)])
            .unwrap();
        let keep = ["n"];
        let batch = db
            .find_eq_batch_keep_unbudgeted("q", "n", &Value::Int64(5), None, 64, Some(&keep), true)
            .unwrap();
        assert_eq!(batch.rows.len(), 1);
        assert!(
            matches!(batch.rows[0].get(ID_COLUMN), Some(Value::Text(text)) if *text == batch.ids[0]),
            "an implicit id must still travel in the row"
        );
    }
}

#[cfg(test)]
mod historical_equality_tests {
    use super::*;

    fn matches_at(db: &Db, snapshot: &Snapshot, k: i64) -> Vec<(String, Record)> {
        db.scan_at(snapshot, "t")
            .unwrap()
            .into_iter()
            .filter(|(_, record)| record.get("k") == Some(&Value::Int64(k)))
            .collect()
    }

    fn paged_eq_at(db: &Db, snapshot: &Snapshot, k: i64, page: usize) -> Vec<(String, Record)> {
        let mut out = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let batch = db
                .find_eq_batch_at_keep_unbudgeted(
                    snapshot,
                    "t",
                    "k",
                    &Value::Int64(k),
                    after.as_deref(),
                    page,
                    None,
                    true,
                )
                .unwrap();
            out.extend(batch.ids.into_iter().zip(batch.rows));
            match batch.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        out
    }

    #[test]
    fn a_historical_equality_batch_sees_the_snapshot_through_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("hist.esql")).unwrap();
        db.query("CREATE TABLE t (k int64 NOT NULL, v int64 NOT NULL)")
            .unwrap();
        db.query("CREATE INDEX ON t (k)").unwrap();
        for i in 0..40 {
            db.query_params(
                "INSERT INTO t (k, v) VALUES (?, ?)",
                &[Value::Int64(i % 3), Value::Int64(i)],
            )
            .unwrap();
            if i == 20 {
                db.checkpoint().unwrap();
            }
        }
        let snapshot = db.snapshot();
        let before = matches_at(&db, &snapshot, 1);
        assert!(before.len() > 5);
        // Move rows out of and into k = 1, delete some, rewrite others in place.
        db.query("UPDATE t SET k = 2 WHERE v IN (1, 4)").unwrap();
        db.query("UPDATE t SET k = 1 WHERE v IN (0, 3)").unwrap();
        db.query("DELETE FROM t WHERE v IN (7, 10)").unwrap();
        db.query("UPDATE t SET v = v + 100 WHERE v IN (13, 16)")
            .unwrap();
        db.query_params(
            "INSERT INTO t (k, v) VALUES (?, ?)",
            &[Value::Int64(1), Value::Int64(999)],
        )
        .unwrap();
        assert_ne!(
            db.shared.state.read().unwrap().committed_version,
            snapshot.version()
        );
        for page in [1, 3, 64] {
            assert_eq!(paged_eq_at(&db, &snapshot, 1, page), before, "page {page}");
        }
        // The current state reads the new membership.
        let now = db.snapshot();
        assert_eq!(paged_eq_at(&db, &now, 1, 4), matches_at(&db, &now, 1));
        assert_ne!(matches_at(&db, &now, 1), before);
    }
}
