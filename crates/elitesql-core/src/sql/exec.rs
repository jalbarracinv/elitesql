//! Planner and executor for the SQL V1 subset.
//!
//! Heuristic planning, no cost model: point lookup on `id`, secondary index
//! on indexed equality, full scan otherwise. Single-table WHERE conjuncts are
//! pushed below joins. Joins run as index nested-loop whenever the join column
//! on the new side is indexed (or is `id`) and grace hash join otherwise; the
//! choice is static, see `join_uses_index_loop`. RIGHT JOIN is executed by
//! preserving the new table's side, i.e. a LEFT JOIN with roles swapped.
//!
//! Because planning is static and free of estimates, `EXPLAIN <select>`
//! reports the plan the executor will actually run rather than a guess; both
//! read their decisions from `table_driver` and `join_uses_index_loop`.
//!
//! Consistency: SELECT reads the latest committed state (read-committed);
//! snapshot-consistent reads are available through the Rust API (`scan_at`).
//! UPDATE/DELETE run their write set through a transaction whose snapshot is
//! taken BEFORE the row set is read — see the ordering comment in
//! `exec_update` — and retry on optimistic conflict with jittered backoff
//! until `WRITE_RETRY_BUDGET` runs out.

#[path = "planner.rs"]
mod planner;
use planner::*;
#[path = "sort.rs"]
mod sort;
use sort::*;
#[path = "values.rs"]
mod values;
pub(crate) use values::cmp_vals;
use values::*;

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::mem::size_of;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::collate::Collation;
use crate::db::{
    Db, OrderedSecondaryRead, RebaseStep, Record, RowHandles, ScanBatch, ScanCmp, ScanFilter,
    Snapshot, Txn,
};
use crate::error::{Error, Result};
use crate::memory::MemoryPermit;
use crate::schema::{TableSchema, ID_COLUMN};
use crate::value::{decode_value, encode_value, ColumnType, Value};
use ulid::Ulid;

use super::ast::*;
use super::parser;

/// Result of `Db::query`.
#[derive(Debug, Clone, PartialEq)]
pub enum QueryOutput {
    /// SELECT result set.
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
    /// INSERT: the primary keys of the new records (generated or provided).
    Inserted { ids: Vec<String> },
    /// INSERT into a table with an integer identity. JSON transports retain
    /// the legacy `inserted` field and add identity metadata/lastrowid.
    InsertedIdentity {
        ids: Vec<String>,
        column: String,
        values: Vec<i64>,
    },
    /// UPDATE/DELETE: number of records affected.
    Affected(u64),
    /// DDL statements.
    None,
}

/// Snapshot-consistent, bounded-memory rows for a streaming SELECT.
///
/// The initial implementation accepts the naturally streaming subset: one
/// table, WHERE, projection, OFFSET and LIMIT, without ORDER BY/GROUP BY/JOIN.
/// Blocking operators continue to use [`Db::query`] and its bounded spill
/// machinery until their cursor form is available.
pub struct QueryCursor<'db> {
    _memory: Option<MemoryPermit>,
    db: &'db Db,
    snapshot: Snapshot,
    table: String,
    driver: TableDriver,
    batch_rows: usize,
    after_id: Option<String>,
    batch: std::vec::IntoIter<Record>,
    predicates: Vec<RExpr>,
    extract: Vec<(usize, String)>,
    /// Columns the cursor decodes per row (None = whole rows).
    keep: Option<Vec<String>>,
    columns: Vec<String>,
    offset_remaining: usize,
    limit_remaining: Option<usize>,
    done: bool,
    control: crate::QueryControl,
}

impl QueryCursor<'_> {
    pub fn control(&self) -> crate::QueryControl {
        self.control.clone()
    }

    pub fn set_control(&mut self, control: crate::QueryControl) {
        self.control = control;
    }
    /// Output column names, available before consuming the first row.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// Pull at most `max_rows` rows. This convenience method preserves the
    /// same bounded behavior as calling `Iterator::next` repeatedly.
    pub fn next_batch(&mut self, max_rows: usize) -> Result<Vec<Vec<Value>>> {
        let mut rows = Vec::with_capacity(max_rows.min(self.batch_rows));
        while rows.len() < max_rows {
            match self.next() {
                Some(Ok(row)) => rows.push(row),
                Some(Err(error)) => return Err(error),
                None => break,
            }
        }
        Ok(rows)
    }
}

impl Iterator for QueryCursor<'_> {
    type Item = Result<Vec<Value>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let control = self.control.clone();
        match control.run(|| Ok(self.next_controlled())) {
            Ok(next) => next,
            Err(error) => {
                self.done = true;
                self.batch = Vec::new().into_iter();
                self._memory.take();
                Some(Err(error))
            }
        }
    }
}

impl QueryCursor<'_> {
    fn next_controlled(&mut self) -> Option<Result<Vec<Value>>> {
        if self.done || self.limit_remaining == Some(0) {
            self.done = true;
            self.batch = Vec::new().into_iter();
            self._memory.take();
            return None;
        }
        loop {
            if let Some(record) = self.batch.next() {
                let row = vec![Some(record)];
                match eval_all(&row, &self.predicates) {
                    Err(error) => {
                        self.done = true;
                        return Some(Err(error));
                    }
                    Ok(false) => continue,
                    Ok(true) => {}
                }
                if self.offset_remaining > 0 {
                    self.offset_remaining -= 1;
                    continue;
                }
                if let Some(remaining) = self.limit_remaining.as_mut() {
                    *remaining -= 1;
                }
                return Some(Ok(project_row(&row, &self.extract)));
            }

            self.batch = Vec::new().into_iter();
            self._memory.take();
            // Each batch takes an execution slot; an idle cursor holds none.
            let _slot = match self.db.statement_slot() {
                Ok(slot) => slot,
                Err(error) => {
                    self.done = true;
                    return Some(Err(error));
                }
            };
            // A key-driven batch holds a handful of rows; only a scan can fill
            // the whole working budget. Reserve accordingly and settle below
            // on twice what the fetched batch holds.
            let reservation = match &self.driver {
                TableDriver::Empty
                | TableDriver::Id(_)
                | TableDriver::IdSet(_)
                | TableDriver::Candidates { .. }
                | TableDriver::Equality(..) => admission_bytes(self.db, AdmissionTier::Small),
                TableDriver::Scan => self.db.memory_options().query_working_bytes,
            };
            let mut memory = match self.db.acquire_query_memory_bytes(reservation) {
                Ok(memory) => memory,
                Err(error) => {
                    self.done = true;
                    return Some(Err(error));
                }
            };
            // Without predicates every scanned row is emitted, so the last
            // batch only needs what OFFSET and LIMIT still allow.
            let fetch = match self.limit_remaining {
                Some(remaining) if self.predicates.is_empty() => self
                    .batch_rows
                    .min(self.offset_remaining.saturating_add(remaining))
                    .max(1),
                _ => self.batch_rows,
            };
            let empty = || ScanBatch {
                rows: Vec::new(),
                ids: Vec::new(),
                next: None,
                handles: None,
            };
            // One conversion per batch, not per row.
            let keep: Option<Vec<&str>> = self
                .keep
                .as_ref()
                .map(|names| names.iter().map(String::as_str).collect());
            let keep = keep.as_deref();
            let batch = match &self.driver {
                TableDriver::Empty => Ok(empty()),
                TableDriver::Id(id) if self.after_id.is_none() => self
                    .db
                    .get_at_keep_unbudgeted(&self.snapshot, &self.table, id, keep)
                    .map(|record| {
                        record
                            .map(|record| ScanBatch {
                                rows: vec![record],
                                ids: Vec::new(),
                                next: Some(id.clone()),
                                handles: None,
                            })
                            .unwrap_or_else(empty)
                    }),
                TableDriver::Id(_) => Ok(empty()),
                TableDriver::IdSet(ids) => id_set_batch(
                    self.db,
                    &self.snapshot,
                    &self.table,
                    ids,
                    self.after_id.as_deref(),
                    fetch,
                    keep,
                    false,
                ),
                TableDriver::Candidates { ids, .. } => self.db.rows_by_ids_at(
                    &self.snapshot,
                    &self.table,
                    ids,
                    self.after_id.as_deref(),
                    fetch,
                    keep,
                    false,
                ),
                TableDriver::Equality(column, value) => self.db.find_eq_batch_at_keep_unbudgeted(
                    &self.snapshot,
                    &self.table,
                    column,
                    value,
                    self.after_id.as_deref(),
                    fetch,
                    keep,
                    false,
                ),
                TableDriver::Scan => self.db.scan_batch_at_bytes_keep_unbudgeted(
                    &self.snapshot,
                    &self.table,
                    self.after_id.as_deref(),
                    fetch,
                    (self.db.memory_options().query_working_bytes / 2).max(1),
                    keep,
                ),
            };
            let next_batch = match batch {
                Ok(batch) => batch,
                Err(error) => {
                    self.done = true;
                    return Some(Err(error));
                }
            };
            let Some(last_id) = next_batch.next else {
                self.done = true;
                return None;
            };
            let bytes = next_batch
                .rows
                .iter()
                .map(record_heap_bytes)
                .sum::<usize>()
                .saturating_add(next_batch.rows.capacity() * size_of::<Record>());
            if bytes > self.db.memory_options().query_working_bytes {
                self.done = true;
                return Some(Err(Error::MemoryLimit("cursor batch exceeds query working memory; lower scan_batch_rows or raise query_working_bytes".into())));
            }
            // Held while the caller consumes the batch: twice what it holds,
            // as every measured statement keeps (`GrowingReservation`).
            let target = bytes
                .saturating_mul(2)
                .min(self.db.memory_options().query_working_bytes)
                .max(bytes);
            if target > memory.bytes() {
                // The batch outgrew its reservation.
                drop(memory);
                memory = match self.db.acquire_query_memory_bytes(target) {
                    Ok(memory) => memory,
                    Err(error) => {
                        self.done = true;
                        return Some(Err(error));
                    }
                };
            } else {
                memory.shrink_to(target);
            }
            self._memory = Some(memory);
            self.after_id = Some(last_id);
            self.batch = next_batch.rows.into_iter();
        }
    }
}

/// How long an autocommit UPDATE/DELETE keeps retrying its optimistic commit
/// before surfacing `Conflict`. The manual promises callers that autocommit
/// writes absorb conflicts themselves; a fixed attempt count broke that
/// promise under contention because colliding writers retried in lockstep.
const WRITE_RETRY_BUDGET: Duration = Duration::from_secs(3);

/// Sleep before the next optimistic retry: exponential from 50µs capped at
/// 6.4ms, with clock-derived jitter so writers that collided once don't
/// collide again in lockstep.
fn backoff_before_retry(attempt: u32) {
    let cap_us = 50u64 << attempt.min(7);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.subsec_nanos() as u64)
        .unwrap_or(0);
    std::thread::sleep(Duration::from_micros(1 + nanos % cap_us));
}

/// Executor-only carrier for the opaque physical ULID. It is never parsed as
/// SQL, projected, or persisted; mutation plans need it when a declared `id`
/// shadows the old public physical-id alias.
const PHYSICAL_ROW_ID: &str = "\u{0}elitesql-row-id";

fn current_timestamp_micros() -> Result<i64> {
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::Sql("system clock is before Unix epoch".into()))?
        .as_micros();
    i64::try_from(micros).map_err(|_| Error::Sql("current timestamp is out of range".into()))
}

pub(crate) fn execute(db: &Db, sql: &str) -> Result<QueryOutput> {
    execute_positional(db, sql, &[])
}

pub(crate) fn execute_positional(db: &Db, sql: &str, params: &[Value]) -> Result<QueryOutput> {
    let statement_timestamp = current_timestamp_micros()?;
    let mut statement = parser::parse_cached(sql)?;
    bind_statement(
        &mut statement,
        SuppliedParams::Positional(params),
        statement_timestamp,
    )?;
    execute_statement(db, statement, statement_timestamp)
}

pub(crate) fn execute_named(db: &Db, sql: &str, params: &Record) -> Result<QueryOutput> {
    let statement_timestamp = current_timestamp_micros()?;
    let mut statement = parser::parse_cached(sql)?;
    bind_statement(
        &mut statement,
        SuppliedParams::Named(params),
        statement_timestamp,
    )?;
    execute_statement(db, statement, statement_timestamp)
}

pub(crate) fn execute_positional_bounded(
    db: &Db,
    sql: &str,
    params: &[Value],
    max_rows: usize,
) -> Result<QueryOutput> {
    let statement_timestamp = current_timestamp_micros()?;
    let mut statement = parser::parse_cached(sql)?;
    bind_statement(
        &mut statement,
        SuppliedParams::Positional(params),
        statement_timestamp,
    )?;
    cap_select_rows(&mut statement, max_rows);
    execute_statement(db, statement, statement_timestamp)
}

pub(crate) fn execute_named_bounded(
    db: &Db,
    sql: &str,
    params: &Record,
    max_rows: usize,
) -> Result<QueryOutput> {
    let statement_timestamp = current_timestamp_micros()?;
    let mut statement = parser::parse_cached(sql)?;
    bind_statement(
        &mut statement,
        SuppliedParams::Named(params),
        statement_timestamp,
    )?;
    cap_select_rows(&mut statement, max_rows);
    execute_statement(db, statement, statement_timestamp)
}

/// How much query working memory one autocommit statement reserves.
///
/// The per-query budget (`memory.query_working_bytes`) is the spill threshold
/// of sorts, aggregates and joins, so those reserve it whole. A statement whose
/// rows are bounded by a key (physical id or unique-index probe), a small
/// INSERT, DDL and EXPLAIN cannot accumulate more than a few records and take
/// the small tier; single-table statements driven by an equality on a
/// non-unique column take the medium tier. Without this, a point lookup held
/// one of the four 16 MiB operator slots of the default pool and concurrency
/// collapsed long before the CPU was busy.
enum AdmissionTier {
    Small,
    Medium,
    Full,
}

/// What a small or medium statement reserves before it has measured
/// anything: a point lookup or a key-bounded write retains one or a few
/// records, and twice that fits here. Anything larger grows the reservation
/// from what it measures (`GrowingReservation`).
const QUERY_ADMISSION_FLOOR_BYTES: usize = 32 * 1024;

/// The first reservation of a statement of `tier`.
fn admission_bytes(db: &Db, tier: AdmissionTier) -> usize {
    let working = db.memory_options().query_working_bytes;
    match tier {
        AdmissionTier::Small | AdmissionTier::Medium => QUERY_ADMISSION_FLOOR_BYTES.min(working),
        AdmissionTier::Full => working,
    }
}

/// Tier of a SELECT whose plan is already resolved. Resolving costs a schema
/// clone and one pass over the WHERE clause, so the executor resolves once and
/// both admission and execution read that result.
fn resolved_select_tier(stmt: &SelectStmt, resolved: &ResolvedQuery) -> AdmissionTier {
    let ResolvedQuery {
        tables,
        pushdown,
        is_aggregate,
        ..
    } = resolved;
    if *is_aggregate || stmt.having.is_some() {
        // A single-table aggregate streams its rows in scan batches and keeps
        // one state per aggregate (per group with GROUP BY). It is admitted
        // with the small reservation and grows it to twice what it measures
        // it retains (`GrowingReservation`). Holding the full budget from the
        // start made dashboard counts queue for the three full-budget slots
        // of the default pool until admission timed out.
        return if aggregate_grows_its_reservation(tables.len(), stmt) {
            AdmissionTier::Small
        } else {
            AdmissionTier::Full
        };
    }
    match tables.len() {
        1 => {
            let order_keys = stmt
                .order_by
                .iter()
                .map(|key| {
                    Ok((
                        resolve_col(tables, &key.column)?,
                        SortSpec {
                            desc: key.desc,
                            collation: key.collation,
                        },
                    ))
                })
                .collect::<Result<Vec<_>>>();
            if order_keys
                .ok()
                .and_then(|keys| {
                    ordered_secondary_plan(&tables[0], 0, &pushdown[0], &keys, stmt.limit.is_some())
                })
                .is_some()
            {
                AdmissionTier::Medium
            } else {
                single_table_driver_tier(&tables[0], &pushdown[0])
            }
        }
        2 => {
            let join = &stmt.joins[0];
            let (Ok(left), Ok(right)) = (
                resolve_col(tables, &join.on.0),
                resolve_col(tables, &join.on.1),
            ) else {
                return AdmissionTier::Full;
            };
            let new_col = match (left, right) {
                ((1, column), (0, _)) | ((0, _), (1, column)) => column,
                _ => return AdmissionTier::Full,
            };
            if !join_uses_index_loop(join.kind, &tables[1], &new_col) {
                return AdmissionTier::Full;
            }
            match single_table_driver_tier(&tables[0], &pushdown[0]) {
                AdmissionTier::Full => AdmissionTier::Full,
                _ => AdmissionTier::Medium,
            }
        }
        _ => AdmissionTier::Full,
    }
}

fn aggregate_has_distinct(stmt: &SelectStmt) -> bool {
    stmt.projection
        .iter()
        .any(|item| matches!(item, SelectItem::Aggregate { distinct: true, .. }))
}

/// Whether a single-table aggregate is admitted with the small reservation
/// and grows it from what it measures (`GrowingReservation`). DISTINCT keeps
/// the full budget from the start: its value sets are sorted externally.
fn aggregate_grows_its_reservation(table_count: usize, stmt: &SelectStmt) -> bool {
    table_count == 1 && !aggregate_has_distinct(stmt)
}

/// Query memory that follows what a statement measures it retains: it
/// starts at the statement's admission (`admission_bytes`) and keeps at
/// least twice the retained bytes (the batch in hand, the output rows built
/// so far, a sort buffer), up to the per-query budget. The margin covers what
/// the measurement leaves out (allocator slack, values being projected).
struct GrowingReservation<'a> {
    db: &'a Db,
    held: usize,
    permits: Vec<MemoryPermit>,
}

impl<'a> GrowingReservation<'a> {
    /// Admission: wait for the first reservation of a statement of `tier`.
    fn admit(db: &'a Db, tier: AdmissionTier) -> Result<Self> {
        let permit = db.acquire_query_memory_bytes(admission_bytes(db, tier))?;
        Ok(Self {
            db,
            held: permit.bytes(),
            permits: vec![permit],
        })
    }

    /// A reservation of `held` bytes the caller already holds.
    fn held_by_caller(db: &'a Db, held: usize) -> Self {
        Self {
            db,
            held,
            permits: Vec::new(),
        }
    }

    /// Hold at least twice `retained` bytes, capped at the per-query budget.
    fn cover(&mut self, retained: usize) -> Result<()> {
        let working = self.db.memory_options().query_working_bytes;
        self.ensure(retained.saturating_mul(2).min(working))
    }

    /// Hold at least `bytes`. A growth reaches an eighth past `bytes`, so a
    /// steadily growing statement (a hash of groups) asks the pool again only
    /// after that much more, and holds at most 2.25 times what it retains.
    fn ensure(&mut self, bytes: usize) -> Result<()> {
        while self.held < bytes {
            let permit = self
                .db
                .acquire_query_memory_bytes(bytes - self.held + bytes / 8)?;
            self.held = self.held.saturating_add(permit.bytes());
            self.permits.push(permit);
        }
        Ok(())
    }
}

/// Tier implied by the access path a table's pushed-down predicates select.
fn single_table_driver_tier(table: &TableCtx, pushdown: &[RExpr]) -> AdmissionTier {
    match table_driver(table, 0, pushdown) {
        TableDriver::Empty | TableDriver::Id(_) => AdmissionTier::Small,
        TableDriver::IdSet(_) | TableDriver::Candidates { .. } => AdmissionTier::Medium,
        TableDriver::Equality(column, _) => {
            if table
                .schema
                .indexes
                .iter()
                .any(|index| index.unique && index.columns().len() == 1 && index.column == column)
            {
                AdmissionTier::Small
            } else {
                AdmissionTier::Medium
            }
        }
        TableDriver::Scan => AdmissionTier::Full,
    }
}

const SMALL_INSERT_ROWS: usize = 64;

/// Tier of a single-table write, whose executor resolves its own predicates
/// after the commit path has been entered. The extra schema clone here is
/// small next to the commit it precedes.
fn single_table_tier(
    db: &Db,
    table: &str,
    alias: Option<&str>,
    where_clause: Option<&Expr>,
) -> AdmissionTier {
    // Unknown tables and unresolvable predicates fail later with their own
    // error; reserving the full budget meanwhile is the conservative choice.
    let Some(schema) = db.table_schema(table) else {
        return AdmissionTier::Full;
    };
    let ctx = TableCtx {
        schema,
        label: alias.unwrap_or(table).to_owned(),
    };
    let Ok(conjuncts) = resolve_where(std::slice::from_ref(&ctx), where_clause) else {
        return AdmissionTier::Full;
    };
    single_table_driver_tier(&ctx, &conjuncts)
}

fn statement_tier(db: &Db, statement: &Statement) -> AdmissionTier {
    match statement {
        Statement::Insert { rows, .. } if rows.len() <= SMALL_INSERT_ROWS => AdmissionTier::Small,
        Statement::Insert { .. } => AdmissionTier::Full,
        Statement::Update {
            table,
            where_clause,
            ..
        }
        | Statement::Delete {
            table,
            where_clause,
        } => single_table_tier(db, table, None, where_clause.as_ref()),
        // SELECT is admitted from its resolved plan (`resolved_select_tier`).
        Statement::Select(_) => AdmissionTier::Full,
        // DDL is accounted by the maintenance pool; EXPLAIN reads no rows.
        _ => AdmissionTier::Small,
    }
}

fn cap_select_rows(statement: &mut Statement, max_rows: usize) {
    let Statement::Select(select) = statement else {
        return;
    };
    let cap = u64::try_from(max_rows).unwrap_or(u64::MAX);
    select.limit = Some(match select.limit.take() {
        Some(LimitValue::Literal(limit)) => LimitValue::Literal(limit.min(cap)),
        // Binding has already replaced every valid placeholder.
        Some(LimitValue::PositionalParam | LimitValue::NamedParam(_)) => {
            unreachable!("LIMIT parameters are bound before applying an output cap")
        }
        None => LimitValue::Literal(cap),
    });
}

pub(crate) fn execute_txn(txn: &mut Txn, sql: &str) -> Result<QueryOutput> {
    execute_txn_positional(txn, sql, &[])
}

pub(crate) fn execute_txn_positional(
    txn: &mut Txn,
    sql: &str,
    params: &[Value],
) -> Result<QueryOutput> {
    let statement_timestamp = current_timestamp_micros()?;
    let mut statement = parser::parse_cached(sql)?;
    bind_statement(
        &mut statement,
        SuppliedParams::Positional(params),
        statement_timestamp,
    )?;
    execute_txn_statement(txn, statement, statement_timestamp)
}

pub(crate) fn execute_txn_named(txn: &mut Txn, sql: &str, params: &Record) -> Result<QueryOutput> {
    let statement_timestamp = current_timestamp_micros()?;
    let mut statement = parser::parse_cached(sql)?;
    bind_statement(
        &mut statement,
        SuppliedParams::Named(params),
        statement_timestamp,
    )?;
    execute_txn_statement(txn, statement, statement_timestamp)
}

pub(crate) fn execute_txn_positional_bounded(
    txn: &mut Txn,
    sql: &str,
    params: &[Value],
    max_rows: usize,
) -> Result<QueryOutput> {
    let statement_timestamp = current_timestamp_micros()?;
    let mut statement = parser::parse_cached(sql)?;
    bind_statement(
        &mut statement,
        SuppliedParams::Positional(params),
        statement_timestamp,
    )?;
    cap_select_rows(&mut statement, max_rows);
    execute_txn_statement(txn, statement, statement_timestamp)
}

pub(crate) fn execute_txn_named_bounded(
    txn: &mut Txn,
    sql: &str,
    params: &Record,
    max_rows: usize,
) -> Result<QueryOutput> {
    let statement_timestamp = current_timestamp_micros()?;
    let mut statement = parser::parse_cached(sql)?;
    bind_statement(
        &mut statement,
        SuppliedParams::Named(params),
        statement_timestamp,
    )?;
    cap_select_rows(&mut statement, max_rows);
    execute_txn_statement(txn, statement, statement_timestamp)
}

fn execute_statement(
    db: &Db,
    statement: Statement,
    statement_timestamp: i64,
) -> Result<QueryOutput> {
    // A SELECT resolves its plan once and admits from it; everything else
    // derives its tier from the statement alone.
    if let Statement::Select(stmt) = &statement {
        let _slot = db.statement_slot()?;
        let resolved = resolve_query(db, stmt)?;
        let mut reservation = GrowingReservation::admit(db, resolved_select_tier(stmt, &resolved))?;
        return exec_select_resolved(db, stmt, resolved, &mut reservation);
    }
    let mut reservation = GrowingReservation::admit(db, statement_tier(db, &statement))?;
    match statement {
        Statement::CreateTable { name, columns } => {
            let mut cols = Vec::with_capacity(columns.len());
            let mut foreign_keys = Vec::new();
            for c in columns {
                if c.name == ID_COLUMN && c.ty == ColumnType::Text && c.primary_key {
                    // `id text PRIMARY KEY` merely exposes the physical key
                    // that every table already owns; it is not stored twice.
                    continue;
                }
                if let Some(foreign_key) = &c.foreign_key {
                    foreign_keys.push(foreign_key.clone());
                }
                cols.push(column_def_to_column(c)?);
            }
            let mut schema = TableSchema::new(name, cols);
            schema.foreign_keys = foreign_keys;
            db.create_table(schema)?;
            Ok(QueryOutput::None)
        }
        Statement::CreateIndex {
            table,
            columns,
            unique,
        } => {
            db.create_index_columns(&table, &columns, unique)?;
            Ok(QueryOutput::None)
        }
        Statement::DropTable { name, if_exists } => {
            match db.drop_table(&name) {
                Err(Error::TableNotFound(_)) if if_exists => {}
                other => other?,
            }
            Ok(QueryOutput::None)
        }
        Statement::DropIndex {
            table,
            columns,
            if_exists,
        } => {
            match db.drop_index_columns(&table, &columns) {
                Err(Error::IndexNotFound { .. }) if if_exists => {}
                other => other?,
            }
            Ok(QueryOutput::None)
        }
        Statement::AddColumn { table, column } => {
            if column.foreign_key.is_some() {
                return Err(Error::Sql(
                    "ALTER TABLE ADD COLUMN REFERENCES is not supported yet; declare the foreign key in CREATE TABLE"
                        .into(),
                ));
            }
            db.add_column(&table, column_def_to_column(column)?)?;
            Ok(QueryOutput::None)
        }
        Statement::DropColumn {
            table,
            column,
            if_exists,
        } => {
            match db.drop_column(&table, &column) {
                Err(Error::ColumnNotFound { .. }) if if_exists => {}
                other => other?,
            }
            Ok(QueryOutput::None)
        }
        Statement::RenameTable { table, to } => {
            db.rename_table(&table, &to)?;
            Ok(QueryOutput::None)
        }
        Statement::RenameColumn { table, column, to } => {
            db.rename_column(&table, &column, &to)?;
            Ok(QueryOutput::None)
        }
        Statement::Insert {
            table,
            columns,
            rows,
            returning,
            ignore_unique,
        } => exec_insert(
            db,
            &table,
            &columns,
            &rows,
            &returning,
            statement_timestamp,
            ignore_unique,
        ),
        Statement::Select(stmt) => exec_select(db, &stmt),
        Statement::Explain(stmt) => explain_select(db, &stmt),
        Statement::Update {
            table,
            sets,
            where_clause,
        } => exec_update(db, &table, &sets, where_clause.as_ref(), &mut reservation),
        Statement::Delete {
            table,
            where_clause,
        } => exec_delete(db, &table, where_clause.as_ref(), &mut reservation),
    }
}

fn execute_txn_statement(
    txn: &mut Txn,
    statement: Statement,
    statement_timestamp: i64,
) -> Result<QueryOutput> {
    if matches!(
        &statement,
        Statement::Insert { .. } | Statement::Update { .. } | Statement::Delete { .. }
    ) {
        return txn.with_statement_savepoint(|txn| {
            execute_txn_statement_inner(txn, statement, statement_timestamp)
        });
    }
    execute_txn_statement_inner(txn, statement, statement_timestamp)
}

fn execute_txn_statement_inner(
    txn: &mut Txn,
    statement: Statement,
    statement_timestamp: i64,
) -> Result<QueryOutput> {
    match statement {
        Statement::Insert {
            table,
            columns,
            rows,
            returning,
            ignore_unique,
        } => {
            if ignore_unique {
                return Err(Error::Sql(
                    "ON CONFLICT DO NOTHING is currently autocommit-only".into(),
                ));
            }
            exec_insert_txn(
                txn,
                &table,
                &columns,
                &rows,
                &returning,
                statement_timestamp,
            )
        }
        Statement::Update {
            table,
            sets,
            where_clause,
        } => exec_update_txn(txn, &table, &sets, where_clause.as_ref()),
        Statement::Delete {
            table,
            where_clause,
        } => exec_delete_txn(txn, &table, where_clause.as_ref()),
        Statement::Select(statement) => exec_select_txn(txn, &statement),
        Statement::Explain(_) => Err(Error::Sql(
            "EXPLAIN is not available inside a transaction".into(),
        )),
        _ => Err(Error::Sql(
            "DDL is not allowed inside a transaction; create the schema before BEGIN".into(),
        )),
    }
}

pub(crate) fn execute_cursor<'db>(db: &'db Db, sql: &str) -> Result<QueryCursor<'db>> {
    execute_cursor_positional(db, sql, &[])
}

pub(crate) fn execute_cursor_positional<'db>(
    db: &'db Db,
    sql: &str,
    params: &[Value],
) -> Result<QueryCursor<'db>> {
    execute_cursor_with(db, sql, SuppliedParams::Positional(params))
}

pub(crate) fn execute_cursor_named<'db>(
    db: &'db Db,
    sql: &str,
    params: &Record,
) -> Result<QueryCursor<'db>> {
    execute_cursor_with(db, sql, SuppliedParams::Named(params))
}

fn execute_cursor_with<'db>(
    db: &'db Db,
    sql: &str,
    params: SuppliedParams<'_>,
) -> Result<QueryCursor<'db>> {
    // Memory is reserved per batch by `next_batch`, sized by the access path;
    // parsing and planning hold no query permit.
    let statement_timestamp = current_timestamp_micros()?;
    let mut statement = parser::parse_cached(sql)?;
    bind_statement(&mut statement, params, statement_timestamp)?;
    let Statement::Select(stmt) = statement else {
        return Err(Error::Sql(
            "query_cursor requires a SELECT statement".into(),
        ));
    };
    if !stmt.joins.is_empty() {
        return Err(Error::Sql(
            "streaming JOIN cursors are not implemented yet; use query()".into(),
        ));
    }
    if !stmt.order_by.is_empty() {
        return Err(Error::Sql(
            "streaming ORDER BY cursors are not implemented yet; use query() with spill".into(),
        ));
    }
    if !stmt.group_by.is_empty()
        || stmt.having.is_some()
        || stmt
            .projection
            .iter()
            .any(|item| matches!(item, SelectItem::Aggregate { .. }))
    {
        return Err(Error::Sql(
            "streaming aggregate cursors are not implemented yet; use query()".into(),
        ));
    }

    let schema = db
        .table_schema(&stmt.from.name)
        .ok_or_else(|| Error::TableNotFound(stmt.from.name.clone()))?;
    let tables = vec![TableCtx {
        label: stmt
            .from
            .alias
            .clone()
            .unwrap_or_else(|| stmt.from.name.clone()),
        schema,
    }];
    let mut predicates = Vec::new();
    if let Some(expr) = &stmt.where_clause {
        collect_conjuncts(resolve_expr(&tables, expr)?, &mut predicates);
    }
    let (columns, extract) = owned_projection_plan(&tables, &stmt.projection)?;
    // The cursor outlives the statement its plan came from, so it is the one
    // caller that has to own the names; taken here, before the statement and
    // the predicates are moved into it.
    let keep: Option<Vec<String>> = needed_columns(&tables, 0, &stmt, &[&predicates], &[])
        .map(|names| names.into_iter().map(str::to_owned).collect());
    let memory = db.memory_options();
    let batch_rows = memory
        .scan_batch_rows
        .min((memory.query_working_bytes / 1024).max(1));
    let snapshot = db.snapshot();
    let driver = open_driver(db, &snapshot, &tables[0], 0, &predicates)?;
    Ok(QueryCursor {
        _memory: None,
        db,
        snapshot,
        table: stmt.from.name,
        driver,
        batch_rows,
        after_id: None,
        batch: Vec::new().into_iter(),
        predicates,
        extract,
        keep,
        columns,
        offset_remaining: limit_to_usize(stmt.offset.as_ref()).unwrap_or(0),
        limit_remaining: limit_to_usize(stmt.limit.as_ref()),
        done: false,
        control: crate::QueryControl::current().unwrap_or_default(),
    })
}

#[derive(Clone, Copy)]
enum SuppliedParams<'a> {
    Positional(&'a [Value]),
    Named(&'a Record),
}

struct Binder<'a> {
    supplied: SuppliedParams<'a>,
    positional_index: usize,
    named_used: HashSet<String>,
    statement_timestamp: i64,
}

fn bind_statement(
    statement: &mut Statement,
    supplied: SuppliedParams<'_>,
    statement_timestamp: i64,
) -> Result<()> {
    let mut binder = Binder {
        supplied,
        positional_index: 0,
        named_used: HashSet::new(),
        statement_timestamp,
    };
    match statement {
        Statement::CreateTable { columns, .. } => {
            for column in columns {
                if !matches!(column.default, Some(Literal::CurrentTimestamp)) {
                    binder.bind_optional_literal(&mut column.default)?;
                }
            }
        }
        Statement::Insert { rows, .. } => {
            for row in rows {
                for literal in row {
                    binder.bind_literal(literal)?;
                }
            }
        }
        Statement::Select(select) | Statement::Explain(select) => {
            binder.bind_optional_expr(&mut select.where_clause)?;
            binder.bind_optional_expr(&mut select.having)?;
            binder.bind_optional_limit(&mut select.limit)?;
            binder.bind_optional_limit(&mut select.offset)?;
        }
        Statement::Update {
            sets, where_clause, ..
        } => {
            for (_, value) in sets {
                match value {
                    SetValue::Literal(literal) => binder.bind_literal(literal)?,
                    SetValue::Arithmetic { right, .. } => binder.bind_literal(right)?,
                }
            }
            binder.bind_optional_expr(where_clause)?;
        }
        Statement::Delete { where_clause, .. } => binder.bind_optional_expr(where_clause)?,
        Statement::AddColumn { column, .. } => {
            if !matches!(column.default, Some(Literal::CurrentTimestamp)) {
                binder.bind_optional_literal(&mut column.default)?;
            }
        }
        Statement::CreateIndex { .. }
        | Statement::DropTable { .. }
        | Statement::DropIndex { .. }
        | Statement::DropColumn { .. }
        | Statement::RenameTable { .. }
        | Statement::RenameColumn { .. } => {}
    }
    binder.finish()
}

impl Binder<'_> {
    fn take_positional(&mut self) -> Result<Value> {
        let SuppliedParams::Positional(values) = self.supplied else {
            return Err(Error::InvalidArgument(
                "SQL uses positional placeholders but named parameters were supplied".into(),
            ));
        };
        let Some(value) = values.get(self.positional_index) else {
            return Err(Error::InvalidArgument(format!(
                "missing positional SQL parameter {}",
                self.positional_index + 1
            )));
        };
        self.positional_index += 1;
        Ok(value.clone())
    }

    fn take_named(&mut self, name: &str) -> Result<Value> {
        let SuppliedParams::Named(values) = self.supplied else {
            return Err(Error::InvalidArgument(format!(
                "SQL uses named placeholder %({name})s but positional parameters were supplied"
            )));
        };
        let Some(value) = values.get(name) else {
            return Err(Error::InvalidArgument(format!(
                "missing named SQL parameter '{name}'"
            )));
        };
        self.named_used.insert(name.to_owned());
        Ok(value.clone())
    }

    fn bind_literal(&mut self, literal: &mut Literal) -> Result<()> {
        let value = match literal {
            Literal::PositionalParam => Some(self.take_positional()?),
            Literal::NamedParam(name) => {
                let name = name.clone();
                Some(self.take_named(&name)?)
            }
            Literal::CurrentTimestamp => Some(Value::Timestamp(self.statement_timestamp)),
            _ => None,
        };
        if let Some(value) = value {
            *literal = Literal::Bound(value);
        }
        Ok(())
    }

    fn bind_optional_literal(&mut self, literal: &mut Option<Literal>) -> Result<()> {
        if let Some(literal) = literal {
            self.bind_literal(literal)?;
        }
        Ok(())
    }

    fn bind_optional_limit(&mut self, limit: &mut Option<LimitValue>) -> Result<()> {
        let Some(limit) = limit else { return Ok(()) };
        let value = match limit {
            LimitValue::PositionalParam => Some(self.take_positional()?),
            LimitValue::NamedParam(name) => {
                let name = name.clone();
                Some(self.take_named(&name)?)
            }
            LimitValue::Literal(_) => None,
        };
        if let Some(value) = value {
            let Value::Int64(value) = value else {
                return Err(Error::InvalidArgument(
                    "LIMIT/OFFSET parameter must be a non-negative int64".into(),
                ));
            };
            let value = u64::try_from(value).map_err(|_| {
                Error::InvalidArgument("LIMIT/OFFSET parameter must be non-negative".into())
            })?;
            *limit = LimitValue::Literal(value);
        }
        Ok(())
    }

    fn bind_optional_expr(&mut self, expr: &mut Option<Expr>) -> Result<()> {
        if let Some(expr) = expr {
            self.bind_expr(expr)?;
        }
        Ok(())
    }

    fn bind_expr(&mut self, expr: &mut Expr) -> Result<()> {
        match expr {
            Expr::Cmp { left, right, .. } => {
                self.bind_operand(left)?;
                self.bind_operand(right)?;
            }
            Expr::IsNull { .. } => {}
            Expr::InList { list, .. } => {
                for literal in list {
                    self.bind_literal(literal)?;
                }
            }
            Expr::And(terms) | Expr::Or(terms) => {
                for term in terms {
                    self.bind_expr(term)?;
                }
            }
            Expr::Not(inner) => self.bind_expr(inner)?,
        }
        Ok(())
    }

    fn bind_operand(&mut self, operand: &mut Operand) -> Result<()> {
        if let Operand::Lit(literal) = operand {
            self.bind_literal(literal)?;
        }
        Ok(())
    }

    fn finish(self) -> Result<()> {
        match self.supplied {
            SuppliedParams::Positional(values) if self.positional_index != values.len() => {
                Err(Error::InvalidArgument(format!(
                    "{} unused positional SQL parameter(s)",
                    values.len() - self.positional_index
                )))
            }
            SuppliedParams::Named(values) => {
                let unused: Vec<_> = values
                    .keys()
                    .filter(|name| !self.named_used.contains(*name))
                    .map(str::to_owned)
                    .collect();
                if unused.is_empty() {
                    Ok(())
                } else {
                    Err(Error::InvalidArgument(format!(
                        "unused named SQL parameter(s): {}",
                        unused.join(", ")
                    )))
                }
            }
            _ => Ok(()),
        }
    }
}

fn limit_to_usize(limit: Option<&LimitValue>) -> Option<usize> {
    match limit {
        Some(LimitValue::Literal(value)) => Some(usize::try_from(*value).unwrap_or(usize::MAX)),
        Some(LimitValue::PositionalParam | LimitValue::NamedParam(_)) => {
            unreachable!("parameters are bound before execution")
        }
        None => None,
    }
}

/// Turn a parsed column definition into a schema column, coercing a DEFAULT
/// literal to the column's type so the catalog stores a typed value.
fn column_def_to_column(c: ColumnDef) -> Result<crate::schema::Column> {
    let mut col = match (&c.enum_values, c.max_length, c.dim) {
        (Some(values), _, _) => crate::schema::Column::enumeration(c.name.clone(), values.clone()),
        (None, Some(max_length), _) => crate::schema::Column::varchar(c.name.clone(), max_length),
        (None, None, Some(dim)) => crate::schema::Column::vector(c.name.clone(), dim),
        (None, None, None) => crate::schema::Column::new(c.name.clone(), c.ty),
    };
    if c.not_null {
        col = col.not_null();
    }
    if let Some(lit) = &c.default {
        if matches!(lit, Literal::CurrentTimestamp) {
            if c.ty != ColumnType::Timestamp {
                return Err(Error::Sql(format!(
                    "CURRENT_TIMESTAMP default on '{}' requires a timestamp column",
                    c.name
                )));
            }
            col = col.with_current_timestamp_default();
        } else {
            let value = match lit {
                Literal::Null => Value::Null,
                other => literal_to_value(other, c.ty, &c.name)?,
            };
            col = col.with_default(&value);
        }
    }
    if c.identity {
        col = col.identity();
    }
    Ok(col)
}

// --- resolved expressions -----------------------------------------------------

#[derive(Debug, Clone)]
enum RVal {
    Col(usize, String),
    Val(Value),
    /// Index into the query's aggregate list; only produced for HAVING.
    Agg(usize),
}

#[derive(Debug, Clone)]
enum RExpr {
    Cmp {
        left: RVal,
        op: CmpOp,
        right: RVal,
    },
    IsNull {
        col: (usize, String),
        negated: bool,
    },
    InList {
        col: (usize, String),
        list: Vec<Value>,
        /// The values are all of one type and in order, so a row is answered
        /// by binary search (`sort_long_list`).
        sorted: bool,
        negated: bool,
    },
    /// N-ary, like [`Expr::And`]/[`Expr::Or`].
    And(Vec<RExpr>),
    Or(Vec<RExpr>),
    Not(Box<RExpr>),
}

struct TableCtx {
    /// Shared with the catalog: resolving a statement must not copy a table's
    /// whole definition before it can look at a column.
    schema: Arc<TableSchema>,
    label: String,
}

fn resolve_col(tables: &[TableCtx], cref: &ColumnRef) -> Result<(usize, String)> {
    let (index, name) = resolve_col_ref(tables, cref)?;
    Ok((index, name.to_owned()))
}

/// `resolve_col` without copying the name.
///
/// The name is already in the parsed statement, which outlives the statement's
/// execution, so a plan that only reads it can borrow. Copying it here, again
/// into the projection and again into the column list a reader needs cost
/// three allocations per projected column on every execution of a statement
/// whose parse was already cached.
fn resolve_col_ref<'a>(tables: &[TableCtx], cref: &'a ColumnRef) -> Result<(usize, &'a str)> {
    if let Some(q) = &cref.table {
        for (i, t) in tables.iter().enumerate() {
            if t.label.eq_ignore_ascii_case(q) || t.schema.name.eq_ignore_ascii_case(q) {
                check_col(&t.schema, &cref.column)?;
                return Ok((i, cref.column.as_str()));
            }
        }
        return Err(Error::Sql(format!("unknown table or alias '{q}'")));
    }
    let mut found: Option<usize> = None;
    for (i, t) in tables.iter().enumerate() {
        if has_col(&t.schema, &cref.column) {
            if found.is_some() {
                return Err(Error::Sql(format!(
                    "column '{}' is ambiguous; qualify it (t.{})",
                    cref.column, cref.column
                )));
            }
            found = Some(i);
        }
    }
    match found {
        Some(i) => Ok((i, cref.column.as_str())),
        None => Err(Error::Sql(format!("unknown column '{}'", cref.column))),
    }
}

fn has_col(schema: &TableSchema, name: &str) -> bool {
    schema.column(name).is_some() || (name == ID_COLUMN && schema.has_implicit_id())
}

fn check_col(schema: &TableSchema, name: &str) -> Result<()> {
    if has_col(schema, name) {
        Ok(())
    } else {
        Err(Error::Sql(format!(
            "unknown column '{}' in table '{}'",
            name, schema.name
        )))
    }
}

fn resolve_expr(tables: &[TableCtx], expr: &Expr) -> Result<RExpr> {
    Ok(match expr {
        Expr::Cmp { left, op, right } => RExpr::Cmp {
            left: resolve_operand(tables, left)?,
            op: *op,
            right: resolve_operand(tables, right)?,
        },
        Expr::IsNull { col, negated } => RExpr::IsNull {
            col: resolve_col(tables, col)?,
            negated: *negated,
        },
        Expr::InList { col, list, negated } => RExpr::InList {
            col: resolve_col(tables, col)?,
            list: list.iter().map(literal_to_plain_value).collect(),
            sorted: false,
            negated: *negated,
        },
        Expr::And(terms) => RExpr::And(
            terms
                .iter()
                .map(|term| resolve_expr(tables, term))
                .collect::<Result<_>>()?,
        ),
        Expr::Or(terms) => RExpr::Or(
            terms
                .iter()
                .map(|term| resolve_expr(tables, term))
                .collect::<Result<_>>()?,
        ),
        Expr::Not(e) => RExpr::Not(Box::new(resolve_expr(tables, e)?)),
    })
}

fn resolve_operand(tables: &[TableCtx], op: &Operand) -> Result<RVal> {
    Ok(match op {
        Operand::Col(c) => {
            let (i, name) = resolve_col(tables, c)?;
            RVal::Col(i, name)
        }
        Operand::Lit(l) => RVal::Val(literal_to_plain_value(l)),
        Operand::Agg { .. } => {
            return Err(Error::Sql(
                "aggregates are only allowed in the SELECT list and HAVING".into(),
            ))
        }
    })
}

type ExecRow = Vec<Option<Record>>;

/// Stand-in for an absent column or table slot. Predicate evaluation borrows
/// every operand from the row, the plan or this constant, so comparing a text
/// column against a literal no longer copies the string for each row.
static NULL_VALUE: Value = Value::Null;

fn col_value_ref<'a>(row: &'a ExecRow, ti: usize, col: &str) -> &'a Value {
    row.get(ti)
        .and_then(|r| r.as_ref())
        .and_then(|r| r.get(col))
        .unwrap_or(&NULL_VALUE)
}

fn col_value(row: &ExecRow, ti: usize, col: &str) -> Value {
    col_value_ref(row, ti, col).clone()
}

/// Evaluation context for HAVING: grouped column values + aggregate results.
type HavingCtx<'a> = (&'a HashMap<(usize, String), Value>, &'a [Value]);

fn rval_value<'a>(row: &'a ExecRow, rv: &'a RVal, having: Option<HavingCtx<'a>>) -> &'a Value {
    match rv {
        RVal::Col(ti, col) => match having {
            Some((groups, _)) => groups.get(&(*ti, col.clone())).unwrap_or(&NULL_VALUE),
            None => col_value_ref(row, *ti, col),
        },
        RVal::Val(v) => v,
        RVal::Agg(i) => having
            .and_then(|(_, aggs)| aggs.get(*i))
            .unwrap_or(&NULL_VALUE),
    }
}

fn ctx_col_value<'a>(
    row: &'a ExecRow,
    col: &(usize, String),
    having: Option<HavingCtx<'a>>,
) -> &'a Value {
    match having {
        Some((groups, _)) => groups.get(col).unwrap_or(&NULL_VALUE),
        None => col_value_ref(row, col.0, &col.1),
    }
}

/// SQL three-valued logic. A comparison against NULL is `Unknown`, not false,
/// and only `True` keeps a row: `WHERE NOT col = 'x'` therefore drops NULL rows
/// the way standard SQL requires, instead of admitting them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Truth {
    True,
    False,
    Unknown,
}

impl Truth {
    fn of(value: bool) -> Truth {
        if value {
            Truth::True
        } else {
            Truth::False
        }
    }

    fn is_true(self) -> bool {
        self == Truth::True
    }

    fn not(self) -> Truth {
        match self {
            Truth::True => Truth::False,
            Truth::False => Truth::True,
            Truth::Unknown => Truth::Unknown,
        }
    }

    fn and(self, other: Truth) -> Truth {
        match (self, other) {
            (Truth::False, _) | (_, Truth::False) => Truth::False,
            (Truth::Unknown, _) | (_, Truth::Unknown) => Truth::Unknown,
            _ => Truth::True,
        }
    }

    fn or(self, other: Truth) -> Truth {
        match (self, other) {
            (Truth::True, _) | (_, Truth::True) => Truth::True,
            (Truth::Unknown, _) | (_, Truth::Unknown) => Truth::Unknown,
            _ => Truth::False,
        }
    }
}

fn eval(row: &ExecRow, e: &RExpr) -> Result<Truth> {
    eval_ctx(row, e, None)
}

fn eval_ctx(row: &ExecRow, e: &RExpr, having: Option<HavingCtx>) -> Result<Truth> {
    Ok(match e {
        RExpr::Cmp { left, op, right } => {
            let a = rval_value(row, left, having);
            let b = rval_value(row, right, having);
            if a.is_null() || b.is_null() {
                return Ok(Truth::Unknown);
            }
            Truth::of(match op {
                CmpOp::Eq | CmpOp::Neq => {
                    let eq = eq_vals(a, b).ok_or_else(|| not_comparable(a, b))?;
                    if *op == CmpOp::Eq {
                        eq
                    } else {
                        !eq
                    }
                }
                _ => {
                    let ord = cmp_vals(a, b).ok_or_else(|| not_comparable(a, b))?;
                    match op {
                        CmpOp::Lt => ord == Ordering::Less,
                        CmpOp::Le => ord != Ordering::Greater,
                        CmpOp::Gt => ord == Ordering::Greater,
                        CmpOp::Ge => ord != Ordering::Less,
                        _ => unreachable!(),
                    }
                }
            })
        }
        // IS NULL is the one test that always knows its answer.
        RExpr::IsNull { col, negated } => {
            let v = ctx_col_value(row, col, having);
            Truth::of(v.is_null() != *negated)
        }
        RExpr::InList {
            col,
            list,
            sorted,
            negated,
        } => {
            let v = ctx_col_value(row, col, having);
            if v.is_null() {
                return Ok(Truth::Unknown);
            }
            if *sorted && list.first().is_some_and(|first| same_variant(first, v)) {
                let hit = list
                    .binary_search_by(|item| cmp_vals(item, v).unwrap_or(Ordering::Less))
                    .is_ok();
                return Ok(Truth::of(hit != *negated));
            }
            let mut hit = false;
            let mut saw_null = false;
            for item in list {
                if item.is_null() {
                    saw_null = true;
                    continue;
                }
                if eq_vals(v, item).ok_or_else(|| not_comparable(v, item))? {
                    hit = true;
                    break;
                }
            }
            // No match plus a NULL in the list is Unknown, not false: the NULL
            // might have been the match. This is what makes `NOT IN (1, NULL)`
            // return nothing, as standard SQL requires.
            let found = if hit {
                Truth::True
            } else if saw_null {
                Truth::Unknown
            } else {
                Truth::False
            };
            if *negated {
                found.not()
            } else {
                found
            }
        }
        // Short-circuit on the decisive value, so a NULL-comparison branch
        // never has to be evaluated (and cannot raise a comparison error) once
        // the result is already settled.
        RExpr::And(terms) => {
            let mut result = Truth::True;
            for term in terms {
                let value = eval_ctx(row, term, having)?;
                if value == Truth::False {
                    return Ok(Truth::False);
                }
                result = result.and(value);
            }
            result
        }
        RExpr::Or(terms) => {
            let mut result = Truth::False;
            for term in terms {
                let value = eval_ctx(row, term, having)?;
                if value == Truth::True {
                    return Ok(Truth::True);
                }
                result = result.or(value);
            }
            result
        }
        RExpr::Not(inner) => eval_ctx(row, inner, having)?.not(),
    })
}

fn not_comparable(a: &Value, b: &Value) -> Error {
    Error::Sql(format!("cannot compare {a:?} with {b:?}"))
}

// --- conjuncts & table access -----------------------------------------------------

fn collect_conjuncts(e: RExpr, out: &mut Vec<RExpr>) {
    match e {
        RExpr::And(terms) => {
            for term in terms {
                collect_conjuncts(term, out);
            }
        }
        other => out.push(other),
    }
}

/// Columns of table `ti` that a resolved predicate reads.
fn columns_referenced<'a>(e: &'a RExpr, ti: usize, out: &mut Vec<&'a str>) {
    let mut add = |name: &'a str| {
        if !out.contains(&name) {
            out.push(name);
        }
    };
    match e {
        RExpr::Cmp { left, right, .. } => {
            for rv in [left, right] {
                if let RVal::Col(index, name) = rv {
                    if *index == ti {
                        add(name);
                    }
                }
            }
        }
        RExpr::IsNull { col, .. } | RExpr::InList { col, .. } => {
            if col.0 == ti {
                add(col.1.as_str());
            }
        }
        RExpr::And(terms) | RExpr::Or(terms) => {
            for term in terms {
                columns_referenced(term, ti, out);
            }
        }
        RExpr::Not(inner) => columns_referenced(inner, ti, out),
    }
}

/// The columns of table `ti` a SELECT reads (projection, predicates, ORDER
/// BY, GROUP BY, aggregate arguments), or `None` when it needs whole rows
/// (`SELECT *`, HAVING). Rows are then decoded with only these columns, so a
/// page of a wide table skips its text and vector payloads.
/// Which columns of table `ti` a statement actually reads, or `None` when it
/// needs them all.
///
/// The names are borrowed from the parsed statement and the shared schema,
/// both of which outlive the statement's execution. Copying them here cost an
/// allocation per referenced column on every execution.
fn needed_columns<'a>(
    tables: &'a [TableCtx],
    ti: usize,
    stmt: &'a SelectStmt,
    conjunct_sets: &[&'a [RExpr]],
    extra: &[&'a str],
) -> Option<Vec<&'a str>> {
    if stmt.having.is_some() {
        return None;
    }
    let mut out: Vec<&'a str> = Vec::new();
    let add = |name: &'a str, out: &mut Vec<&'a str>| {
        if !out.contains(&name) {
            out.push(name);
        }
    };
    for item in &stmt.projection {
        match item {
            SelectItem::Star => return None,
            SelectItem::Column { col, .. } | SelectItem::DateTrunc { col, .. } => {
                match resolve_col_ref(tables, col) {
                    Ok((index, name)) if index == ti => add(name, &mut out),
                    Ok(_) => {}
                    Err(_) => return None,
                }
            }
            SelectItem::Aggregate { arg: Some(col), .. } => match resolve_col_ref(tables, col) {
                Ok((index, name)) if index == ti => add(name, &mut out),
                Ok(_) => {}
                Err(_) => return None,
            },
            SelectItem::Aggregate { arg: None, .. } => {}
        }
    }
    // ORDER BY after a GROUP BY names output columns, already added above.
    let order_by = if stmt.group_by.is_empty() {
        stmt.order_by.as_slice()
    } else {
        &[]
    };
    let group_by = stmt.group_by.iter().filter_map(|item| match item {
        // An alias stands for a SELECT item, already added above.
        GroupItem::Column(col) => select_alias(tables, stmt, col).is_none().then_some(col),
        GroupItem::DateTrunc { col, .. } => Some(col),
    });
    for col in group_by.chain(order_by.iter().map(|key| &key.column)) {
        match resolve_col_ref(tables, col) {
            Ok((index, name)) if index == ti => add(name, &mut out),
            Ok(_) => {}
            Err(_) => return None,
        }
    }
    for conjuncts in conjunct_sets {
        for conjunct in *conjuncts {
            columns_referenced(conjunct, ti, &mut out);
        }
    }
    for name in extra {
        add(name, &mut out);
    }
    Some(out)
}

fn tables_referenced(e: &RExpr, out: &mut Vec<usize>) {
    match e {
        RExpr::Cmp { left, right, .. } => {
            for rv in [left, right] {
                if let RVal::Col(i, _) = rv {
                    out.push(*i);
                }
            }
        }
        RExpr::IsNull { col, .. } | RExpr::InList { col, .. } => out.push(col.0),
        RExpr::And(terms) | RExpr::Or(terms) => {
            for term in terms {
                tables_referenced(term, out);
            }
        }
        RExpr::Not(inner) => tables_referenced(inner, out),
    }
}

fn single_table_of(e: &RExpr) -> Option<usize> {
    let mut refs = Vec::new();
    tables_referenced(e, &mut refs);
    refs.sort_unstable();
    refs.dedup();
    match refs.as_slice() {
        [one] => Some(*one),
        [] => None, // constant-ish predicate: keep as residual
        _ => None,
    }
}

/// Coerce a plain value to a column's type for equality lookups.
/// Returns None when the coercion is lossy or impossible (fall back to scan).
fn coerce_for_lookup(v: &Value, ty: ColumnType) -> Option<Value> {
    match (v, ty) {
        (Value::Int64(n), ColumnType::Timestamp) => Some(Value::Timestamp(*n)),
        (Value::Int64(n) | Value::Timestamp(n), ColumnType::Float64) => {
            let float = *n as f64;
            (compare_integer_float(*n, float) == Ordering::Equal).then_some(Value::Float64(float))
        }
        (Value::Float64(float), ColumnType::Int64) => exact_float_integer(*float).map(Value::Int64),
        (Value::Float64(float), ColumnType::Timestamp) => {
            exact_float_integer(*float).map(Value::Timestamp)
        }
        (Value::Timestamp(n), ColumnType::Int64) => Some(Value::Int64(*n)),
        (Value::Text(s), ColumnType::Date) => Value::parse_date(s),
        (Value::Text(s), ColumnType::Time) => Value::parse_time(s),
        (Value::Text(s), ColumnType::Timestamp) => Value::parse_timestamp(s),
        _ if v.matches(ty) => Some(v.clone()),
        _ => None,
    }
}

/// Fetch a table's rows applying its pushed-down conjuncts. The access path is
/// `table_driver`'s decision, the same one the batched paths and `EXPLAIN` use;
/// this variant materializes the whole result for the callers that need it.
fn fetch_table(db: &Db, ctx: &TableCtx, ti: usize, conjuncts: &[RExpr]) -> Result<Vec<Record>> {
    let snapshot = db.snapshot();
    let rows = match open_driver(db, &snapshot, ctx, ti, conjuncts)? {
        TableDriver::Empty => Vec::new(),
        TableDriver::Id(id) => db
            .get_unbudgeted(&ctx.schema.name, &id)?
            .into_iter()
            .map(|record| (id.clone(), record))
            .collect(),
        // find_eq selects a secondary index when one exists and otherwise uses
        // the segment-streaming equality scan. Either path narrows the rows
        // before the remaining conjuncts are evaluated.
        TableDriver::IdSet(ids) => {
            let mut rows = Vec::with_capacity(ids.len());
            for id in ids {
                if let Some(record) = db.get_unbudgeted(&ctx.schema.name, &id)? {
                    rows.push((id, record));
                }
            }
            rows
        }
        TableDriver::Candidates { ids, .. } => {
            let mut rows = Vec::new();
            let mut after: Option<String> = None;
            loop {
                let batch = db.rows_by_ids_at(
                    &snapshot,
                    &ctx.schema.name,
                    &ids,
                    after.as_deref(),
                    db.memory_options().scan_batch_rows,
                    None,
                    true,
                )?;
                rows.extend(batch.ids.into_iter().zip(batch.rows));
                match batch.next {
                    Some(next) => after = Some(next),
                    None => break rows,
                }
            }
        }
        TableDriver::Equality(column, key) => db
            .find_eq_unbudgeted(&ctx.schema.name, &column, &key)?
            .into_iter()
            .collect(),
        TableDriver::Scan => db.scan_unbudgeted(&ctx.schema.name)?.into_iter().collect(),
    };
    // Apply every conjunct (re-checking the driving one is harmless).
    let mut out = Vec::with_capacity(rows.len());
    for (id, mut r) in rows {
        r.insert(PHYSICAL_ROW_ID, Value::Text(id));
        let row: ExecRow = single_row(ti, r);
        if eval_all(&row, conjuncts)? {
            out.push(take_single(row, ti));
        }
    }
    Ok(out)
}

/// Streams the rows of a single-table UPDATE or DELETE that satisfy every
/// conjunct, with their physical ids, one bounded batch at a time. The
/// statement used to materialize the whole table (or every row of a
/// low-cardinality key) before filtering, outside the memory budget: a
/// `DELETE ... WHERE ts < ?` on a large table could exhaust memory. Only the
/// transaction's staged writes, which it budgets itself, now grow with the
/// number of matching rows.
///
/// Reads at a snapshot taken now; callers begin their transaction first, so
/// this snapshot is never older than the transaction's (see `exec_update`).
fn visit_rows_to_write(
    db: &Db,
    table: &TableCtx,
    conjuncts: &[RExpr],
    mut visit: impl FnMut(String, Record) -> Result<()>,
) -> Result<()> {
    let memory = db.memory_options();
    let batch_rows = memory
        .scan_batch_rows
        .min((memory.query_working_bytes / 1024).max(1));
    let snapshot = db.snapshot();
    let driver = open_driver(db, &snapshot, table, 0, conjuncts)?;
    let filter = scan_filter_from(table, 0, conjuncts);
    let name = &table.schema.name;
    let mut emit = |id: String, record: Record| -> Result<()> {
        let row = single_row(0, record);
        if eval_all(&row, conjuncts)? {
            visit(id, take_single(row, 0))?;
        }
        Ok(())
    };
    match &driver {
        TableDriver::Empty => Ok(()),
        TableDriver::Id(id) => {
            if let Some(record) = db.get_at_keep_unbudgeted(&snapshot, name, id, None)? {
                emit(id.clone(), record)?;
            }
            Ok(())
        }
        TableDriver::IdSet(..)
        | TableDriver::Candidates { .. }
        | TableDriver::Equality(..)
        | TableDriver::Scan => {
            let mut after: Option<String> = None;
            loop {
                crate::query_control::check_current()?;
                let batch = match &driver {
                    TableDriver::IdSet(ids) => id_set_batch(
                        db,
                        &snapshot,
                        name,
                        ids,
                        after.as_deref(),
                        batch_rows,
                        None,
                        true,
                    )?,
                    TableDriver::Candidates { ids, .. } => db.rows_by_ids_at(
                        &snapshot,
                        name,
                        ids,
                        after.as_deref(),
                        batch_rows,
                        None,
                        true,
                    )?,
                    TableDriver::Equality(column, value) => db.find_eq_batch_keep_unbudgeted(
                        name,
                        column,
                        value,
                        after.as_deref(),
                        batch_rows,
                        None,
                        true,
                    )?,
                    _ => db.scan_batch_at_filtered_ids_unbudgeted(
                        &snapshot,
                        name,
                        after.as_deref(),
                        batch_rows,
                        filter.as_ref(),
                    )?,
                };
                let Some(next) = batch.next else {
                    return Ok(());
                };
                if batch.ids.len() != batch.rows.len() {
                    return Err(Error::Corrupt(
                        "scan batch returned rows without their ids".into(),
                    ));
                }
                for (id, record) in batch.ids.into_iter().zip(batch.rows) {
                    emit(id, record)?;
                }
                after = Some(next);
            }
        }
    }
}

fn single_row(ti: usize, rec: Record) -> ExecRow {
    let mut row: ExecRow = vec![None; ti + 1];
    row[ti] = Some(rec);
    row
}

fn take_single(mut row: ExecRow, ti: usize) -> Record {
    row[ti].take().expect("present")
}

/// A row survives a filter only when every conjunct is `True`; `Unknown` keeps
/// nothing, which is what makes NULLs fall out of a WHERE clause.
fn eval_all(row: &ExecRow, conjuncts: &[RExpr]) -> Result<bool> {
    for c in conjuncts {
        if !eval(row, c)?.is_true() {
            return Ok(false);
        }
    }
    Ok(true)
}

fn join_key(v: &Value) -> Option<Vec<u8>> {
    if v.is_null() {
        return None;
    }
    // Normalize numeric families so int64/timestamp/float compare consistently
    // as join keys only when exactly equal in value.
    let norm = match v {
        Value::Timestamp(t) => Value::Int64(*t),
        Value::Float64(float) => exact_float_integer(*float)
            .map(Value::Int64)
            .unwrap_or_else(|| v.clone()),
        other => other.clone(),
    };
    let mut buf = Vec::new();
    encode_value(&mut buf, &norm);
    Some(buf)
}

#[derive(Debug)]
struct SortedOutputRow {
    keys: Vec<Value>,
    values: Vec<Value>,
    sequence: u64,
}

/// How one ORDER BY key is compared: direction plus, for text, which
/// collation decides the order.
#[derive(Debug, Clone, Copy)]
struct SortSpec {
    desc: bool,
    collation: Collation,
}

impl SortSpec {
    fn ascending() -> SortSpec {
        SortSpec {
            desc: false,
            collation: Collation::default(),
        }
    }
}

fn compare_sorted_rows(a: &SortedOutputRow, b: &SortedOutputRow, specs: &[SortSpec]) -> Ordering {
    for ((av, bv), spec) in a.keys.iter().zip(&b.keys).zip(specs) {
        let ord = sort_cmp(av, bv, spec.collation);
        if ord != Ordering::Equal {
            return if spec.desc { ord.reverse() } else { ord };
        }
    }
    a.sequence.cmp(&b.sequence)
}

fn value_heap_bytes(value: &Value) -> usize {
    size_of::<Value>()
        + match value {
            Value::Text(s) => s.capacity(),
            Value::Blob(b) => b.capacity(),
            Value::Vector(v) => v.capacity() * size_of::<f32>(),
            Value::Json(v) => crate::db::json_heap_bytes(v),
            _ => 0,
        }
}

fn sorted_row_bytes(row: &SortedOutputRow) -> usize {
    size_of::<SortedOutputRow>()
        + row.keys.capacity() * size_of::<Value>()
        + row.values.capacity() * size_of::<Value>()
        + row.keys.iter().map(value_heap_bytes).sum::<usize>()
        + row.values.iter().map(value_heap_bytes).sum::<usize>()
}

/// Owns spill paths so every early-return/error path removes its temporary
/// files. Files are intentionally outside the database format and never need
/// recovery.
/// The temporary files of one operator, removed on drop, and the bytes they
/// hold of the database-wide `max_spill_bytes`.
struct SpillFiles<'a> {
    db: &'a Db,
    paths: Vec<PathBuf>,
    bytes: u64,
}

impl<'a> SpillFiles<'a> {
    fn new(db: &'a Db) -> Self {
        Self {
            db,
            paths: Vec::new(),
            bytes: 0,
        }
    }

    fn charge(&mut self, bytes: u64) -> Result<()> {
        self.bytes += bytes;
        self.db.charge_query_spill(bytes)
    }
}

impl Drop for SpillFiles<'_> {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = fs::remove_file(path);
        }
        self.db.release_query_spill(self.bytes);
    }
}

/// Bytes a fetched batch of records holds.
fn batch_heap_bytes(rows: &Vec<Record>) -> usize {
    rows.iter()
        .map(record_heap_bytes)
        .sum::<usize>()
        .saturating_add(rows.capacity() * size_of::<Record>())
}

/// Bytes one projected output row holds.
fn output_row_bytes(values: &[Value]) -> usize {
    size_of::<Vec<Value>>()
        + size_of_val(values)
        + values.iter().map(value_heap_bytes).sum::<usize>()
}

fn record_heap_bytes(record: &Record) -> usize {
    size_of::<Record>()
        + record
            .iter()
            .map(|(name, value)| name.len() + value_heap_bytes(value))
            .sum::<usize>()
}

fn exec_row_heap_bytes(row: &ExecRow) -> usize {
    size_of::<ExecRow>()
        + row.capacity() * size_of::<Option<Record>>()
        + row
            .iter()
            .filter_map(Option::as_ref)
            .map(record_heap_bytes)
            .sum::<usize>()
}

fn encode_spill_record(record: &Record, out: &mut Vec<u8>) -> Result<()> {
    let count = u32::try_from(record.len())
        .map_err(|_| Error::Sql("too many columns in temporary query row".into()))?;
    out.extend_from_slice(&count.to_le_bytes());
    for (name, value) in record {
        let len = u32::try_from(name.len())
            .map_err(|_| Error::Sql("column name too large for temporary query row".into()))?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        encode_value(out, value);
    }
    Ok(())
}

fn decode_spill_record(buf: &[u8], pos: &mut usize) -> Result<Record> {
    let count = read_spill_u32(buf, pos)? as usize;
    let mut record = Record::new();
    for _ in 0..count {
        let len = read_spill_u32(buf, pos)? as usize;
        let end = pos
            .checked_add(len)
            .filter(|end| *end <= buf.len())
            .ok_or_else(|| Error::Corrupt("truncated query spill column".into()))?;
        let name = std::str::from_utf8(&buf[*pos..end])
            .map_err(|_| Error::Corrupt("invalid utf8 in query spill column".into()))?
            .to_owned();
        *pos = end;
        record.insert(name, decode_value(buf, pos, None)?);
    }
    Ok(record)
}

fn write_spill_exec_row(writer: &mut File, row: &ExecRow) -> Result<u64> {
    let mut body = Vec::new();
    body.extend_from_slice(&(row.len() as u32).to_le_bytes());
    for record in row {
        match record {
            Some(record) => {
                body.push(1);
                encode_spill_record(record, &mut body)?;
            }
            None => body.push(0),
        }
    }
    write_spill_frame(writer, &body)
}

fn write_spill_record(writer: &mut File, record: &Record) -> Result<u64> {
    let mut body = Vec::new();
    encode_spill_record(record, &mut body)?;
    write_spill_frame(writer, &body)
}

fn write_spill_frame(writer: &mut File, body: &[u8]) -> Result<u64> {
    let len = u32::try_from(body.len())
        .map_err(|_| Error::Sql("one query row is too large to spill".into()))?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(body)?;
    Ok(body.len() as u64 + 4)
}

struct SpillFrameReader {
    reader: BufReader<File>,
}

impl SpillFrameReader {
    fn open(path: &PathBuf) -> Result<Self> {
        Ok(Self {
            reader: BufReader::with_capacity(4096, File::open(path)?),
        })
    }

    fn next_frame(&mut self) -> Result<Option<Vec<u8>>> {
        let mut len_bytes = [0u8; 4];
        let mut read = 0usize;
        while read < len_bytes.len() {
            let n = self.reader.read(&mut len_bytes[read..])?;
            if n == 0 {
                if read == 0 {
                    return Ok(None);
                }
                return Err(Error::Corrupt("truncated query spill frame".into()));
            }
            read += n;
        }
        let len = u32::from_le_bytes(len_bytes) as usize;
        let mut body = vec![0; len];
        self.reader.read_exact(&mut body)?;
        Ok(Some(body))
    }

    fn next_exec_row(&mut self) -> Result<Option<ExecRow>> {
        let Some(body) = self.next_frame()? else {
            return Ok(None);
        };
        let mut pos = 0usize;
        let count = read_spill_u32(&body, &mut pos)? as usize;
        let mut row = Vec::with_capacity(count);
        for _ in 0..count {
            let present = *body
                .get(pos)
                .ok_or_else(|| Error::Corrupt("truncated query spill row".into()))?;
            pos += 1;
            row.push(if present == 0 {
                None
            } else {
                Some(decode_spill_record(&body, &mut pos)?)
            });
        }
        if pos != body.len() {
            return Err(Error::Corrupt("query spill row has trailing bytes".into()));
        }
        Ok(Some(row))
    }

    fn next_record(&mut self) -> Result<Option<Record>> {
        let Some(body) = self.next_frame()? else {
            return Ok(None);
        };
        let mut pos = 0usize;
        let record = decode_spill_record(&body, &mut pos)?;
        if pos != body.len() {
            return Err(Error::Corrupt(
                "query spill record has trailing bytes".into(),
            ));
        }
        Ok(Some(record))
    }
}

/// Output column names, and where each projected value comes from.
///
/// The second half borrows its names: for `SELECT a, b` they live in the
/// parsed statement, for `SELECT *` in the table's shared schema, and both
/// outlive a statement's execution. Only [`QueryCursor`], which outlives the
/// statement that built it, needs the owning form.
type ProjectionPlan<'a> = (Vec<String>, Vec<(usize, &'a str)>);
type OwnedProjectionPlan = (Vec<String>, Vec<(usize, String)>);

fn implicit_id_and_declared_columns(schema: &TableSchema) -> Vec<String> {
    let mut columns =
        Vec::with_capacity(schema.columns.len() + usize::from(schema.has_implicit_id()));
    if schema.has_implicit_id() {
        columns.push(ID_COLUMN.to_owned());
    }
    columns.extend(schema.columns.iter().map(|column| column.name.clone()));
    columns
}

/// `projection_plan` for a caller that keeps the plan past the statement.
fn owned_projection_plan(
    tables: &[TableCtx],
    projection: &[SelectItem],
) -> Result<OwnedProjectionPlan> {
    let (columns, extract) = projection_plan(tables, projection)?;
    Ok((
        columns,
        extract
            .into_iter()
            .map(|(ti, name)| (ti, name.to_owned()))
            .collect(),
    ))
}

fn projection_plan<'a>(
    tables: &'a [TableCtx],
    projection: &'a [SelectItem],
) -> Result<ProjectionPlan<'a>> {
    let single = tables.len() == 1;
    let mut columns = Vec::new();
    let mut extract = Vec::new();
    for item in projection {
        match item {
            SelectItem::Star => {
                for (ti, table) in tables.iter().enumerate() {
                    let prefix = if single {
                        String::new()
                    } else {
                        format!("{}.", table.label)
                    };
                    if table.schema.has_implicit_id() {
                        columns.push(format!("{prefix}id"));
                        extract.push((ti, ID_COLUMN));
                    }
                    for column in &table.schema.columns {
                        columns.push(format!("{prefix}{}", column.name));
                        extract.push((ti, column.name.as_str()));
                    }
                }
            }
            SelectItem::Column { col, alias } => {
                let (ti, name) = resolve_col_ref(tables, col)?;
                columns.push(alias.clone().unwrap_or_else(|| name.to_owned()));
                extract.push((ti, name));
            }
            SelectItem::DateTrunc { .. } | SelectItem::Aggregate { .. } => {
                return Err(Error::Sql(
                    "aggregate projection reached non-aggregate executor".into(),
                ));
            }
        }
    }
    Ok((columns, extract))
}

fn project_row(row: &ExecRow, extract: &[(usize, impl AsRef<str>)]) -> Vec<Value> {
    extract
        .iter()
        .map(|(ti, col)| col_value(row, *ti, col.as_ref()))
        .collect()
}

/// `project_row` for a row the caller is about to drop: the values move out
/// instead of being cloned. Only valid when no column is projected twice,
/// which `extract_projects_each_column_once` decides once per statement.
fn project_row_owned(row: &mut ExecRow, extract: &[(usize, impl AsRef<str>)]) -> Vec<Value> {
    extract
        .iter()
        .map(|(ti, col)| {
            row.get_mut(*ti)
                .and_then(|record| record.as_mut())
                .and_then(|record| record.take(col.as_ref()))
                .unwrap_or(Value::Null)
        })
        .collect()
}

/// Whether every `(table, column)` in the projection appears once. A column
/// projected twice (`SELECT name, name`) would see NULL the second time if
/// the first emission had moved the value out.
fn extract_projects_each_column_once(extract: &[(usize, impl AsRef<str>)]) -> bool {
    extract.iter().enumerate().all(|(at, entry)| {
        !extract[..at]
            .iter()
            .any(|earlier| earlier.0 == entry.0 && earlier.1.as_ref() == entry.1.as_ref())
    })
}

/// The first `column <op> literal` conjunct a scan can decide on encoded rows
/// (numeric column against a numeric literal); see `ScanFilter`. Every
/// conjunct is still evaluated on the decoded row afterwards.
fn scan_filter_from(table: &TableCtx, ti: usize, predicates: &[RExpr]) -> Option<ScanFilter> {
    for predicate in predicates {
        let RExpr::Cmp { left, op, right } = predicate else {
            continue;
        };
        let (column, value, flipped) = match (left, right) {
            (RVal::Col(index, column), RVal::Val(value)) if *index == ti => (column, value, false),
            (RVal::Val(value), RVal::Col(index, column)) if *index == ti => (column, value, true),
            _ => continue,
        };
        let numeric_column = matches!(
            table.schema.column(column).map(|c| c.ty),
            Some(ColumnType::Int64 | ColumnType::Float64 | ColumnType::Timestamp)
        );
        let numeric_value = matches!(
            value,
            Value::Int64(_) | Value::Float64(_) | Value::Timestamp(_)
        );
        if !numeric_column || !numeric_value {
            continue;
        }
        let op = match (op, flipped) {
            (CmpOp::Eq, _) => ScanCmp::Eq,
            (CmpOp::Neq, _) => ScanCmp::Ne,
            (CmpOp::Lt, false) | (CmpOp::Gt, true) => ScanCmp::Lt,
            (CmpOp::Le, false) | (CmpOp::Ge, true) => ScanCmp::Le,
            (CmpOp::Gt, false) | (CmpOp::Lt, true) => ScanCmp::Gt,
            (CmpOp::Ge, false) | (CmpOp::Le, true) => ScanCmp::Ge,
        };
        return Some(ScanFilter {
            column: column.clone(),
            op,
            value: value.clone(),
        });
    }
    None
}

#[allow(clippy::too_many_arguments)]
/// An empty batch: no rows, no ids, and no cursor to resume from.
fn empty_batch() -> ScanBatch {
    ScanBatch {
        rows: Vec::new(),
        ids: Vec::new(),
        next: None,
        handles: None,
    }
}

/// One batch of an `id IN (...)` driver: the next `limit` ids after
/// `after_id`, looked up at `snapshot`. `next` advances over ids that match
/// no row too, so a run of missing ids does not end the iteration early.
#[allow(clippy::too_many_arguments)]
fn id_set_batch(
    db: &Db,
    snapshot: &Snapshot,
    table: &str,
    ids: &[String],
    after_id: Option<&str>,
    limit: usize,
    keep: Option<&[&str]>,
    want_ids: bool,
) -> Result<ScanBatch> {
    let start = after_id.map_or(0, |after| ids.partition_point(|id| id.as_str() <= after));
    let mut batch = ScanBatch {
        rows: Vec::new(),
        ids: Vec::new(),
        next: None,
        handles: None,
    };
    for id in ids[start..].iter().take(limit.max(1)) {
        batch.next = Some(id.clone());
        if let Some(record) = db.get_at_keep_unbudgeted(snapshot, table, id, keep)? {
            batch.rows.push(record);
            if want_ids {
                batch.ids.push(id.clone());
            }
        }
    }
    Ok(batch)
}

/// One batch of rows for the driven table, with the cursor to resume after.
/// The rows do not carry their ids: a SELECT resumes past the last of them
/// and reads none of the others, so allocating one `String` per row bought
/// nothing (see `reads::ScanBatch`).
#[allow(clippy::too_many_arguments)]
fn driven_batch(
    db: &Db,
    snapshot: &Snapshot,
    table: &TableCtx,
    driver: &TableDriver,
    after_id: Option<&str>,
    limit: usize,
    filter: Option<&ScanFilter>,
    keep: Option<&[&str]>,
) -> Result<ScanBatch> {
    let empty = || ScanBatch {
        rows: Vec::new(),
        ids: Vec::new(),
        next: None,
        handles: None,
    };
    match driver {
        TableDriver::Empty => Ok(empty()),
        TableDriver::Id(id) => {
            if id.is_empty() || after_id.is_some() {
                return Ok(empty());
            }
            Ok(db
                .get_at_keep_unbudgeted(snapshot, &table.schema.name, id, keep)?
                .map(|record| ScanBatch {
                    rows: vec![record],
                    ids: Vec::new(),
                    next: Some(id.clone()),
                    handles: None,
                })
                .unwrap_or_else(empty))
        }
        TableDriver::IdSet(ids) => id_set_batch(
            db,
            snapshot,
            &table.schema.name,
            ids,
            after_id,
            limit,
            keep,
            false,
        ),
        TableDriver::Candidates { ids, .. } => db.rows_by_ids_at(
            snapshot,
            &table.schema.name,
            ids,
            after_id,
            limit,
            keep,
            false,
        ),
        TableDriver::Equality(column, value) => db.find_eq_batch_keep_unbudgeted(
            &table.schema.name,
            column,
            value,
            after_id,
            limit,
            keep,
            false,
        ),
        TableDriver::Scan => db.scan_batch_at_filtered_unbudgeted(
            snapshot,
            &table.schema.name,
            after_id,
            limit,
            filter,
            keep,
        ),
    }
}

/// The common single-table SELECT path is fully batched. It retains only one
/// scan batch plus the caller-owned output; ORDER BY uses bounded sorted runs.
fn exec_single_table_select(
    db: &Db,
    tables: &[TableCtx],
    stmt: &SelectStmt,
    pushed: &[RExpr],
    residual: &[RExpr],
    reservation: &mut GrowingReservation<'_>,
) -> Result<QueryOutput> {
    exec_single_table_select_in(db, None, tables, stmt, pushed, residual, reservation)
}

#[cfg(test)]
fn exec_single_table_select_at(
    db: &Db,
    snapshot: &Snapshot,
    tables: &[TableCtx],
    stmt: &SelectStmt,
    pushed: &[RExpr],
    residual: &[RExpr],
) -> Result<QueryOutput> {
    let mut reservation =
        GrowingReservation::held_by_caller(db, db.memory_options().query_working_bytes);
    exec_single_table_select_in(
        db,
        Some(snapshot),
        tables,
        stmt,
        pushed,
        residual,
        &mut reservation,
    )
}

/// Attempts an autocommit ordered walk makes, each at the latest version,
/// before falling back to the scan and sort.
const ORDERED_SNAPSHOT_ATTEMPTS: usize = 3;

/// `pinned` is the caller's snapshot; without one the statement owns its
/// snapshot and takes it as late as the access path allows.
fn exec_single_table_select_in(
    db: &Db,
    pinned: Option<&Snapshot>,
    tables: &[TableCtx],
    stmt: &SelectStmt,
    pushed: &[RExpr],
    residual: &[RExpr],
    reservation: &mut GrowingReservation<'_>,
) -> Result<QueryOutput> {
    let (columns, extract) = projection_plan(tables, &stmt.projection)?;
    let offset = limit_to_usize(stmt.offset.as_ref()).unwrap_or(0);
    let limit = limit_to_usize(stmt.limit.as_ref());
    if limit == Some(0) {
        return Ok(QueryOutput::Rows {
            columns,
            rows: Vec::new(),
        });
    }

    let order_keys: Vec<((usize, String), SortSpec)> = stmt
        .order_by
        .iter()
        .map(|key| {
            Ok((
                resolve_col(tables, &key.column)?,
                SortSpec {
                    desc: key.desc,
                    collation: key.collation,
                },
            ))
        })
        .collect::<Result<_>>()?;
    let keep = needed_columns(tables, 0, stmt, &[pushed, residual], &[]);
    let mut ordered_fallback = false;
    let mut owned: Option<Snapshot> = None;
    if let Some(plan) = ordered_secondary_plan(&tables[0], 0, pushed, &order_keys, limit.is_some())
    {
        // A statement that owns its snapshot has yielded nothing yet, so each
        // attempt may start over at the latest version, which the walk
        // registers under the state guard it reads with. Only a commit landing
        // between two batches of one attempt sends it round again.
        let attempts = if pinned.is_some() {
            1
        } else {
            ORDERED_SNAPSHOT_ATTEMPTS
        };
        for _ in 0..attempts {
            if let Some(output) = exec_ordered_secondary_select(
                db,
                pinned,
                &mut owned,
                tables,
                &columns,
                &extract,
                pushed,
                residual,
                &plan,
                offset,
                limit,
                keep.as_deref(),
                reservation,
            )? {
                return Ok(output);
            }
        }
        ordered_fallback = true;
    }
    let taken;
    let snapshot = match pinned {
        Some(snapshot) => snapshot,
        None => {
            taken = owned.unwrap_or_else(|| db.snapshot());
            &taken
        }
    };
    let mut sorter = if order_keys.is_empty() {
        None
    } else {
        Some(SpillSorter::new(
            db,
            order_keys.iter().map(|(_, spec)| *spec).collect(),
            limit.map(|n| offset.saturating_add(n)),
        )?)
    };
    let memory = db.memory_options();
    // Keep decoded scan batches proportional to the byte budget even when the
    // configured row cap was chosen for small records.
    let batch_rows = memory
        .scan_batch_rows
        .min((memory.query_working_bytes / 1024).max(1));
    // An intervening commit invalidated the current secondary membership.
    // Restart entirely on the captured snapshot, including equality filters;
    // the ordinary read-committed equality driver would see newer rows.
    let driver = if ordered_fallback {
        TableDriver::Scan
    } else {
        open_driver(db, snapshot, &tables[0], 0, pushed)?
    };
    if pinned.is_none() && matches!(driver, TableDriver::Equality(..)) {
        if let Some(rows) = late_materialized_select(
            db,
            &tables[0],
            &order_keys,
            &extract,
            keep.as_deref(),
            pushed,
            residual,
            offset,
            limit,
            reservation,
        )? {
            return Ok(QueryOutput::Rows { columns, rows });
        }
    }
    let mut cursor: Option<String> = None;
    let mut sequence = 0u64;
    let mut skipped = 0usize;
    let mut out = Vec::new();
    let mut out_bytes = 0usize;
    // When the access path already enforces every predicate and no sort is
    // pending, a bounded query needs at most `offset + limit` rows in total.
    // The last batch is trimmed to that remainder instead of decoding a full
    // batch and discarding most of it; the predicates are still re-checked.
    let scan_filter = scan_filter_from(&tables[0], 0, pushed);
    let driver_is_exact = residual.is_empty()
        && (pushed.is_empty()
            || (pushed.len() == 1 && matches!(driver, TableDriver::Equality(..))));
    let needed_total = limit.map(|n| offset.saturating_add(n));
    let single_row = driver_yields_at_most_one_row(&tables[0], &driver);
    // Each row of this loop is projected once and dropped, so the projection
    // can move its values out rather than copy them.
    let consume = extract_projects_each_column_once(&extract);
    let mut row: ExecRow = vec![None];

    loop {
        let fetch = match needed_total {
            _ if single_row => 1,
            Some(total) if driver_is_exact && sorter.is_none() => batch_rows
                .min(total.saturating_sub(skipped + out.len()))
                .max(1),
            _ => batch_rows,
        };
        let batch = driven_batch(
            db,
            snapshot,
            &tables[0],
            &driver,
            cursor.as_deref(),
            fetch,
            scan_filter.as_ref(),
            keep.as_deref(),
        )?;
        let Some(next) = batch.next else {
            break;
        };
        cursor = Some(next);
        reservation.cover(
            batch_heap_bytes(&batch.rows)
                .saturating_add(out_bytes)
                .saturating_add(sorter.as_ref().map_or(0, SpillSorter::buffered_bytes)),
        )?;
        for record in batch.rows {
            row[0] = Some(record);
            if !eval_all(&row, pushed)? || !eval_all(&row, residual)? {
                continue;
            }
            if let Some(sorter) = sorter.as_mut() {
                // The sort keys are read before the projection moves anything.
                let keys: Vec<Value> = order_keys
                    .iter()
                    .map(|((ti, col), _)| col_value(&row, *ti, col))
                    .collect();
                // A bounded sort discards most of what a wide match produces,
                // so ask before paying to materialise the row.
                if !sorter.may_keep(&keys) {
                    sequence = sequence.saturating_add(1);
                    continue;
                }
                let values = if consume {
                    project_row_owned(&mut row, &extract)
                } else {
                    project_row(&row, &extract)
                };
                sorter.push(SortedOutputRow {
                    keys,
                    values,
                    sequence,
                })?;
                sequence = sequence.saturating_add(1);
                continue;
            }
            if skipped < offset {
                skipped += 1;
                continue;
            }
            let values = if consume {
                project_row_owned(&mut row, &extract)
            } else {
                project_row(&row, &extract)
            };
            out_bytes = out_bytes.saturating_add(output_row_bytes(&values));
            out.push(values);
            if limit.is_some_and(|n| out.len() == n) {
                return Ok(QueryOutput::Rows { columns, rows: out });
            }
        }
        // A unique key cannot have more matches, so the loop does not ask
        // again just to receive an empty batch.
        if single_row {
            break;
        }
    }

    let rows = match sorter {
        Some(sorter) => sorter.finish(offset, limit)?,
        None => out,
    };
    Ok(QueryOutput::Rows { columns, rows })
}

/// `ORDER BY … LIMIT` over an equality match, decoding late.
///
/// Every matching row is decoded for its sort keys and the columns the
/// predicates read, and only the rows the limit keeps are decoded for the
/// rest of the projection, from the same stored versions. A catalogue page
/// of twenty products out of a category of hundreds decoded every name of
/// the category to sort by price and throw all but twenty away.
///
/// `None` when the statement is not of this shape, when late decoding would
/// save nothing, or when a batch came back without the handles to decode it
/// later; the caller then runs the ordinary path from the start.
#[allow(clippy::too_many_arguments)]
fn late_materialized_select(
    db: &Db,
    table: &TableCtx,
    order_keys: &[((usize, String), SortSpec)],
    extract: &[(usize, &str)],
    keep: Option<&[&str]>,
    pushed: &[RExpr],
    residual: &[RExpr],
    offset: usize,
    limit: Option<usize>,
    reservation: &mut GrowingReservation<'_>,
) -> Result<Option<Vec<Vec<Value>>>> {
    let Some(limit) = limit else {
        return Ok(None);
    };
    if order_keys.is_empty() {
        return Ok(None);
    }
    let TableDriver::Equality(column, value) = table_driver(table, 0, pushed) else {
        return Ok(None);
    };
    let mut sort_keep: Vec<&str> = Vec::new();
    for ((_, name), _) in order_keys {
        if !sort_keep.contains(&name.as_str()) {
            sort_keep.push(name);
        }
    }
    for conjunct in pushed.iter().chain(residual) {
        columns_referenced(conjunct, 0, &mut sort_keep);
    }
    if keep.is_some_and(|keep| keep.len() <= sort_keep.len()) {
        return Ok(None);
    }
    let memory = db.memory_options();
    let batch_rows = memory
        .scan_batch_rows
        .min((memory.query_working_bytes / 1024).max(1));
    let mut sorter = SpillSorter::new(
        db,
        order_keys.iter().map(|(_, spec)| *spec).collect(),
        Some(offset.saturating_add(limit)),
    )?;
    let mut batches: Vec<Box<RowHandles>> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut sequence = 0u64;
    let mut row: ExecRow = vec![None];
    loop {
        let batch = db.find_eq_batch_keep_handles(
            &table.schema.name,
            &column,
            &value,
            cursor.as_deref(),
            batch_rows,
            Some(&sort_keep),
        )?;
        let Some(next) = batch.next else {
            break;
        };
        cursor = Some(next);
        let Some(handles) = batch.handles else {
            return Ok(None);
        };
        let batch_index = batches.len() as i64;
        reservation.cover(batch_heap_bytes(&batch.rows).saturating_add(sorter.buffered_bytes()))?;
        for (row_index, record) in batch.rows.into_iter().enumerate() {
            row[0] = Some(record);
            if !eval_all(&row, pushed)? || !eval_all(&row, residual)? {
                continue;
            }
            let keys: Vec<Value> = order_keys
                .iter()
                .map(|((ti, col), _)| col_value(&row, *ti, col))
                .collect();
            if sorter.may_keep(&keys) {
                sorter.push(SortedOutputRow {
                    keys,
                    values: vec![Value::Int64(batch_index), Value::Int64(row_index as i64)],
                    sequence,
                })?;
            }
            sequence = sequence.saturating_add(1);
        }
        batches.push(handles);
    }
    let mut rows = Vec::new();
    for kept in sorter.finish(offset, Some(limit))? {
        let (Some(Value::Int64(batch)), Some(Value::Int64(index))) = (kept.first(), kept.get(1))
        else {
            return Err(Error::Corrupt(
                "late-decoded sort row lost its handle".into(),
            ));
        };
        row[0] = Some(batches[*batch as usize].decode(*index as usize, keep)?);
        rows.push(project_row(&row, extract));
    }
    Ok(Some(rows))
}

/// Execute the proven ordered-secondary subset without materializing a sort.
/// If a commit makes the snapshot historical between index batches, return
/// `None` so the caller restarts, finally on that snapshot through the normal
/// scan-and-sort path. With no `pinned` snapshot, the first batch registers
/// one at the version it reads and leaves it in `owned` for the rest.
#[allow(clippy::too_many_arguments)]
fn exec_ordered_secondary_select(
    db: &Db,
    pinned: Option<&Snapshot>,
    owned: &mut Option<Snapshot>,
    tables: &[TableCtx],
    columns: &[String],
    extract: &[(usize, &str)],
    pushed: &[RExpr],
    residual: &[RExpr],
    plan: &OrderedSecondaryPlan,
    offset: usize,
    limit: Option<usize>,
    keep: Option<&[&str]>,
    reservation: &mut GrowingReservation<'_>,
) -> Result<Option<QueryOutput>> {
    let memory = db.memory_options();
    let batch_rows = memory
        .scan_batch_rows
        .min((memory.query_working_bytes / 1024).max(1));
    let consume = extract_projects_each_column_once(extract);
    let mut after: Option<Vec<u8>> = None;
    let mut skipped = 0usize;
    let mut out = Vec::new();
    let mut out_bytes = 0usize;
    let mut row: ExecRow = vec![None];
    let control = crate::QueryControl::current();
    let mut visited = 0usize;

    loop {
        let fetch = match limit {
            Some(limit) => batch_rows
                .min(
                    offset
                        .saturating_add(limit)
                        .saturating_sub(skipped + out.len()),
                )
                .max(1),
            None => batch_rows,
        };
        let snapshot = match pinned {
            Some(snapshot) => Some(snapshot),
            None if after.is_some() => owned.as_ref(),
            None => None,
        };
        let Some((batch, fresh)) = db.ordered_secondary_batch_latest(
            snapshot,
            OrderedSecondaryRead {
                table: &tables[0].schema.name,
                columns: &plan.columns,
                tuple_prefix: &plan.tuple_prefix,
                after: after.as_deref(),
                limit: fetch,
                skip: if plan.exact_prefix && residual.is_empty() {
                    offset.saturating_sub(skipped)
                } else {
                    0
                },
                max_bytes: (memory.query_working_bytes / 2).max(1),
                keep,
            },
        )?
        else {
            return Ok(None);
        };
        if fresh.is_some() {
            *owned = fresh;
        }
        let Some(next) = batch.next else {
            break;
        };
        after = Some(next);
        skipped += batch.skipped;
        reservation.cover(batch_heap_bytes(&batch.rows).saturating_add(out_bytes))?;
        for record in batch.rows {
            if visited.is_multiple_of(256) {
                if let Some(control) = &control {
                    control.check()?;
                }
            }
            visited = visited.wrapping_add(1);
            row[0] = Some(record);
            if !eval_all(&row, pushed)? || !eval_all(&row, residual)? {
                continue;
            }
            if skipped < offset {
                skipped += 1;
                continue;
            }
            let values = if consume {
                project_row_owned(&mut row, extract)
            } else {
                project_row(&row, extract)
            };
            out_bytes = out_bytes.saturating_add(output_row_bytes(&values));
            out.push(values);
            if limit.is_some_and(|limit| out.len() == limit) {
                return Ok(Some(QueryOutput::Rows {
                    columns: columns.to_vec(),
                    rows: out,
                }));
            }
        }
    }
    Ok(Some(QueryOutput::Rows {
        columns: columns.to_vec(),
        rows: out,
    }))
}

#[cfg(test)]
mod ordered_select_tests {
    use super::*;

    #[test]
    fn ordered_fallback_uses_snapshot_even_with_a_current_equality_index() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create(dir.path().join("fallback.esql")).unwrap();
        db.query("CREATE TABLE items(category text, price int)")
            .unwrap();
        db.query("CREATE INDEX ON items(category)").unwrap();
        db.query("CREATE INDEX ON items(category,price)").unwrap();
        db.query("INSERT INTO items(id,category,price) VALUES ('a','books',1),('b','books',2)")
            .unwrap();
        db.checkpoint().unwrap();
        let Statement::Select(stmt) = parser::parse_cached(
            "SELECT id,price FROM items WHERE category='books' ORDER BY price LIMIT 2",
        )
        .unwrap() else {
            panic!("select");
        };
        let resolved = resolve_query(&db, &stmt).unwrap();
        let snapshot = db.snapshot();
        let columns = vec!["category".to_owned(), "price".to_owned()];
        let mut prefix = Vec::new();
        crate::value::encode_index_value(&mut prefix, &Value::Text("books".into()));
        let request = OrderedSecondaryRead {
            table: "items",
            columns: &columns,
            tuple_prefix: &prefix,
            after: None,
            limit: 1,
            skip: 0,
            max_bytes: 4096,
            keep: None,
        };
        let first = db
            .ordered_secondary_batch_current(&snapshot, request)
            .unwrap()
            .unwrap();
        assert_eq!(first.rows.len(), 1);
        let mut txn = db.begin();
        txn.query("DELETE FROM items WHERE id='a'").unwrap();
        txn.query("UPDATE items SET price=99 WHERE id='b'").unwrap();
        txn.query("INSERT INTO items(id,category,price) VALUES ('c','books',-1)")
            .unwrap();
        txn.commit().unwrap();
        // Continuing the previous batch must refuse the new membership.
        let next = db
            .ordered_secondary_batch_current(
                &snapshot,
                OrderedSecondaryRead {
                    table: "items",
                    columns: &columns,
                    tuple_prefix: &prefix,
                    after: first.next.as_deref(),
                    limit: 1,
                    skip: 0,
                    max_bytes: 4096,
                    keep: None,
                },
            )
            .unwrap();
        assert!(next.is_none());
        // Retrying through the generic executor must also use the OLD rows;
        // the scalar category index contains c/b now and cannot drive it.
        let result = exec_single_table_select_at(
            &db,
            &snapshot,
            &resolved.tables,
            &stmt,
            &resolved.pushdown[0],
            &resolved.residual,
        )
        .unwrap();
        assert_eq!(
            result,
            QueryOutput::Rows {
                columns: vec!["id".into(), "price".into()],
                rows: vec![
                    vec![Value::Text("a".into()), Value::Int64(1)],
                    vec![Value::Text("b".into()), Value::Int64(2)]
                ],
            }
        );
    }
}

fn visit_single_table_rows(
    db: &Db,
    table: &TableCtx,
    pushed: &[RExpr],
    residual: &[RExpr],
    keep: Option<&[&str]>,
    mut visit: impl FnMut(&ExecRow) -> Result<()>,
) -> Result<()> {
    let snapshot = db.snapshot();
    visit_single_table_rows_at(db, &snapshot, table, pushed, residual, keep, |row| {
        visit(row).map(|()| true)
    })
}

/// Stream the filtered rows of one table as of `snapshot`. The visitor
/// returns `false` to stop early; sharing the snapshot lets a caller retry a
/// different strategy over exactly the same data.
fn visit_single_table_rows_at(
    db: &Db,
    snapshot: &Snapshot,
    table: &TableCtx,
    pushed: &[RExpr],
    residual: &[RExpr],
    keep: Option<&[&str]>,
    visit: impl FnMut(&ExecRow) -> Result<bool>,
) -> Result<()> {
    visit_single_table_rows_measured(db, snapshot, table, pushed, residual, keep, None, visit)
}

/// `visit_single_table_rows_at` that also reports the bytes each fetched
/// batch holds to `on_batch`, before its rows are visited.
#[allow(clippy::too_many_arguments)]
fn visit_single_table_rows_measured(
    db: &Db,
    snapshot: &Snapshot,
    table: &TableCtx,
    pushed: &[RExpr],
    residual: &[RExpr],
    keep: Option<&[&str]>,
    mut on_batch: Option<&mut dyn FnMut(usize) -> Result<()>>,
    mut visit: impl FnMut(&ExecRow) -> Result<bool>,
) -> Result<()> {
    let memory = db.memory_options();
    let batch_rows = memory
        .scan_batch_rows
        .min((memory.query_working_bytes / 1024).max(1));
    let driver = open_driver(db, snapshot, table, 0, pushed)?;
    let filter = scan_filter_from(table, 0, pushed);
    let single_row = driver_yields_at_most_one_row(table, &driver);
    let mut row: ExecRow = vec![None];
    // An equality on a column without an index reads the whole table too.
    let whole_table = match &driver {
        TableDriver::Scan => true,
        TableDriver::Equality(column, _) => !has_secondary_index(table, column),
        _ => false,
    };
    if whole_table {
        // A full scan streams: the visitor keeps no row, so what the
        // statement holds is the one row in hand. The largest seen so far
        // is what gets measured.
        let mut largest = 0usize;
        return db.scan_visit_at_unbudgeted(
            snapshot,
            &table.schema.name,
            filter.as_ref(),
            keep,
            |record| {
                if let Some(on_batch) = on_batch.as_mut() {
                    let bytes = record_heap_bytes(&record) + size_of::<Record>();
                    if bytes > largest {
                        largest = bytes;
                        on_batch(bytes)?;
                    }
                }
                row[0] = Some(record);

                Ok(!(eval_all(&row, pushed)? && eval_all(&row, residual)? && !visit(&row)?))
            },
        );
    }
    let mut cursor: Option<String> = None;
    loop {
        let batch = driven_batch(
            db,
            snapshot,
            table,
            &driver,
            cursor.as_deref(),
            if single_row { 1 } else { batch_rows },
            filter.as_ref(),
            keep,
        )?;
        let Some(next) = batch.next else {
            return Ok(());
        };
        if let Some(on_batch) = on_batch.as_mut() {
            on_batch(batch_heap_bytes(&batch.rows))?;
        }
        cursor = Some(next);
        let last_batch = single_row;
        for record in batch.rows {
            row[0] = Some(record);
            if eval_all(&row, pushed)? && eval_all(&row, residual)? && !visit(&row)? {
                return Ok(());
            }
        }
        if last_batch {
            return Ok(());
        }
    }
}

fn visit_table_records(
    db: &Db,
    table: &TableCtx,
    ti: usize,
    predicates: &[RExpr],
    keep: Option<&[&str]>,
    mut visit: impl FnMut(Record) -> Result<()>,
) -> Result<()> {
    let memory = db.memory_options();
    let batch_rows = memory
        .scan_batch_rows
        .min((memory.query_working_bytes / 1024).max(1));
    let snapshot = db.snapshot();
    let driver = open_driver(db, &snapshot, table, ti, predicates)?;
    let filter = scan_filter_from(table, ti, predicates);
    let at_most_one = driver_yields_at_most_one_row(table, &driver);
    let mut cursor: Option<String> = None;
    loop {
        let batch = driven_batch(
            db,
            &snapshot,
            table,
            &driver,
            cursor.as_deref(),
            if at_most_one { 1 } else { batch_rows },
            filter.as_ref(),
            keep,
        )?;
        let Some(next) = batch.next else {
            return Ok(());
        };
        cursor = Some(next);
        for record in batch.rows {
            let row = single_row(ti, record);
            if eval_all(&row, predicates)? {
                visit(take_single(row, ti))?;
            }
        }
        if at_most_one {
            return Ok(());
        }
    }
}

/// Bounded common JOIN path: stream the left side and probe an id/secondary
/// index on the right. No joined `ExecRow` collection is retained.
fn exec_single_indexed_join_select(
    db: &Db,
    tables: &[TableCtx],
    stmt: &SelectStmt,
    pushdown: &[Vec<RExpr>],
    residual: &[RExpr],
    reservation: &mut GrowingReservation<'_>,
) -> Result<Option<QueryOutput>> {
    let join = &stmt.joins[0];
    let left = resolve_col(tables, &join.on.0)?;
    let right = resolve_col(tables, &join.on.1)?;
    let (existing, fresh) = if left.0 == 1 && right.0 == 0 {
        (right, left)
    } else if right.0 == 1 && left.0 == 0 {
        (left, right)
    } else {
        return Err(Error::Sql(
            "ON must join the new table with a previously listed table".into(),
        ));
    };
    if !join_uses_index_loop(join.kind, &tables[1], &fresh.1) {
        return Ok(None);
    }

    let (columns, extract) = projection_plan(tables, &stmt.projection)?;
    let order_keys: Vec<((usize, String), SortSpec)> = stmt
        .order_by
        .iter()
        .map(|key| {
            Ok((
                resolve_col(tables, &key.column)?,
                SortSpec {
                    desc: key.desc,
                    collation: key.collation,
                },
            ))
        })
        .collect::<Result<_>>()?;
    let offset = limit_to_usize(stmt.offset.as_ref()).unwrap_or(0);
    let limit = limit_to_usize(stmt.limit.as_ref());
    if limit == Some(0) {
        return Ok(Some(QueryOutput::Rows {
            columns,
            rows: Vec::new(),
        }));
    }
    let mut sorter = if order_keys.is_empty() {
        None
    } else {
        Some(SpillSorter::new(
            db,
            order_keys.iter().map(|(_, spec)| *spec).collect(),
            limit.map(|value| offset.saturating_add(value)),
        )?)
    };
    let memory = db.memory_options();
    let batch_rows = memory
        .scan_batch_rows
        .min((memory.query_working_bytes / 1024).max(1));
    let snapshot = db.snapshot();
    let left_driver = open_driver(db, &snapshot, &tables[0], 0, &pushdown[0])?;
    let left_filter = scan_filter_from(&tables[0], 0, &pushdown[0]);
    let left_single_row = driver_yields_at_most_one_row(&tables[0], &left_driver);
    // A probe through a unique index (or the physical id) matches at most one
    // row, so the loop below fetches one and stops instead of asking for a
    // batch and then issuing a second lookup to find the page empty.
    let probe_single_row = (fresh.1 == ID_COLUMN && tables[1].schema.has_implicit_id())
        || tables[1]
            .schema
            .indexes
            .iter()
            .any(|index| index.unique && index.column == fresh.1);
    let left_keep = needed_columns(tables, 0, stmt, &[&pushdown[0], residual], &[&existing.1]);
    let right_keep = needed_columns(tables, 1, stmt, &[&pushdown[1], residual], &[&fresh.1]);
    let mut left_cursor: Option<String> = None;
    let mut output = Vec::new();
    // Bytes of `output`, counted as its rows are pushed.
    let mut output_bytes = 0usize;
    let mut skipped = 0usize;
    let mut sequence = 0u64;
    let mut complete = false;

    while !complete {
        let batch = driven_batch(
            db,
            &snapshot,
            &tables[0],
            &left_driver,
            left_cursor.as_deref(),
            if left_single_row { 1 } else { batch_rows },
            left_filter.as_ref(),
            left_keep.as_deref(),
        )?;
        let Some(next) = batch.next else {
            break;
        };
        left_cursor = Some(next);
        let left_bytes = batch_heap_bytes(&batch.rows);
        reservation.cover(
            left_bytes
                .saturating_add(output_bytes)
                .saturating_add(sorter.as_ref().map_or(0, SpillSorter::buffered_bytes)),
        )?;
        for left_record in batch.rows {
            let mut left_row = vec![Some(left_record)];
            if !eval_all(&left_row, &pushdown[0])? {
                continue;
            }
            let key = col_value(&left_row, existing.0, &existing.1);
            let mut matched = false;
            let mut right_cursor: Option<String> = None;
            loop {
                let matches = if key.is_null() {
                    empty_batch()
                } else if fresh.1 == ID_COLUMN && tables[1].schema.has_implicit_id() {
                    if right_cursor.is_some() {
                        empty_batch()
                    } else if let Value::Text(id) = &key {
                        db.get_at_keep_unbudgeted(
                            &snapshot,
                            &tables[1].schema.name,
                            id,
                            right_keep.as_deref(),
                        )?
                        .map(|record| ScanBatch {
                            rows: vec![record],
                            ids: Vec::new(),
                            next: Some(id.clone()),
                            handles: None,
                        })
                        .unwrap_or_else(empty_batch)
                    } else {
                        empty_batch()
                    }
                } else {
                    let ty = tables[1]
                        .schema
                        .column(&fresh.1)
                        .expect("resolved column")
                        .ty;
                    match coerce_for_lookup(&key, ty) {
                        Some(value) => db.find_eq_batch_keep_unbudgeted(
                            &tables[1].schema.name,
                            &fresh.1,
                            &value,
                            right_cursor.as_deref(),
                            if probe_single_row { 1 } else { batch_rows },
                            right_keep.as_deref(),
                            false,
                        )?,
                        None => empty_batch(),
                    }
                };
                let Some(next_right) = matches.next else {
                    break;
                };
                right_cursor = Some(next_right);
                reservation.cover(
                    left_bytes
                        .saturating_add(batch_heap_bytes(&matches.rows))
                        .saturating_add(output_bytes)
                        .saturating_add(sorter.as_ref().map_or(0, SpillSorter::buffered_bytes)),
                )?;
                for right_record in matches.rows {
                    let mut row = vec![None, Some(right_record)];
                    if !eval_all(&row, &pushdown[1])? {
                        continue;
                    }
                    matched = true;
                    // The left record is lent to the joined row while this
                    // match is evaluated and projected, then moved back, so
                    // emitting a row copies only the projected values instead
                    // of deep-cloning both records.
                    row[0] = left_row[0].take();
                    if !eval_all(&row, residual)? {
                        left_row[0] = row[0].take();
                        continue;
                    }
                    if let Some(sorter) = sorter.as_mut() {
                        sorter.push(SortedOutputRow {
                            keys: order_keys
                                .iter()
                                .map(|((ti, column), _)| col_value(&row, *ti, column))
                                .collect(),
                            values: project_row(&row, &extract),
                            sequence,
                        })?;
                        sequence = sequence.saturating_add(1);
                    } else if skipped < offset {
                        skipped += 1;
                    } else {
                        let values = project_row(&row, &extract);
                        output_bytes = output_bytes.saturating_add(output_row_bytes(&values));
                        output.push(values);
                        if limit.is_some_and(|value| output.len() == value) {
                            complete = true;
                        }
                    }
                    left_row[0] = row[0].take();
                    if complete {
                        break;
                    }
                }
                if complete || probe_single_row {
                    break;
                }
            }
            if complete {
                break;
            }
            if !matched && join.kind == JoinKind::Left {
                let row = vec![left_row[0].take(), None];
                if !eval_all(&row, residual)? {
                    continue;
                }
                if let Some(sorter) = sorter.as_mut() {
                    sorter.push(SortedOutputRow {
                        keys: order_keys
                            .iter()
                            .map(|((ti, column), _)| col_value(&row, *ti, column))
                            .collect(),
                        values: project_row(&row, &extract),
                        sequence,
                    })?;
                    sequence = sequence.saturating_add(1);
                } else if skipped < offset {
                    skipped += 1;
                } else {
                    let values = project_row(&row, &extract);
                    output_bytes = output_bytes.saturating_add(output_row_bytes(&values));
                    output.push(values);
                    if limit.is_some_and(|value| output.len() == value) {
                        complete = true;
                        break;
                    }
                }
            }
        }
        // `complete` also means "stop emitting rows" inside the join above, so
        // exhausting a unique-key left side is a separate condition.
        if left_single_row {
            break;
        }
    }

    if let Some(sorter) = sorter {
        output = sorter.finish(offset, limit)?;
    }
    Ok(Some(QueryOutput::Rows {
        columns,
        rows: output,
    }))
}

// --- SELECT -----------------------------------------------------------------------

/// FROM/JOIN resolution plus the WHERE split into per-table pushdown and
/// cross-table residual conjuncts. Shared by execution and `EXPLAIN`.
struct ResolvedQuery {
    tables: Vec<TableCtx>,
    pushdown: Vec<Vec<RExpr>>,
    residual: Vec<RExpr>,
    is_aggregate: bool,
}

fn resolve_query(db: &Db, stmt: &SelectStmt) -> Result<ResolvedQuery> {
    // Resolve FROM + JOIN tables.
    let mut tables: Vec<TableCtx> = Vec::new();
    let mut load = |tref: &TableRef| -> Result<()> {
        let schema = db
            .table_schema(&tref.name)
            .ok_or_else(|| Error::TableNotFound(tref.name.clone()))?;
        let label = tref.alias.clone().unwrap_or_else(|| tref.name.clone());
        if tables
            .iter()
            .any(|t: &TableCtx| t.label.eq_ignore_ascii_case(&label))
        {
            return Err(Error::Sql(format!("duplicate table alias '{label}'")));
        }
        tables.push(TableCtx { schema, label });
        Ok(())
    };
    load(&stmt.from)?;
    for j in &stmt.joins {
        load(&j.table)?;
    }

    // Resolve WHERE into pushdown + residual conjuncts.
    let mut pushdown: Vec<Vec<RExpr>> = (0..tables.len()).map(|_| Vec::new()).collect();
    let mut residual: Vec<RExpr> = Vec::new();
    if let Some(w) = &stmt.where_clause {
        let resolved = resolve_expr(&tables, w)?;
        let mut conjuncts = Vec::new();
        collect_conjuncts(resolved, &mut conjuncts);
        for c in conjuncts {
            match single_table_of(&c) {
                Some(ti) => pushdown[ti].push(c),
                None => residual.push(c),
            }
        }
    }

    let is_aggregate = stmt
        .projection
        .iter()
        .any(|i| matches!(i, SelectItem::Aggregate { .. }))
        || !stmt.group_by.is_empty()
        || stmt.having.is_some();

    Ok(ResolvedQuery {
        tables,
        pushdown,
        residual,
        is_aggregate,
    })
}

fn exec_select(db: &Db, stmt: &SelectStmt) -> Result<QueryOutput> {
    let resolved = resolve_query(db, stmt)?;
    // Reached from `execute_statement` holding the full budget.
    let mut reservation =
        GrowingReservation::held_by_caller(db, db.memory_options().query_working_bytes);
    exec_select_resolved(db, stmt, resolved, &mut reservation)
}

/// From how many values a list is searched instead of walked.
const LONG_LIST: usize = 8;

fn same_variant(a: &Value, b: &Value) -> bool {
    std::mem::discriminant(a) == std::mem::discriminant(b)
}

/// Put a long `IN` list in order, if a row can then be answered by searching
/// it exactly as by walking it: values of one type that always compares with
/// itself, and no NULL, which decides what a miss means.
fn sort_long_list(list: &mut [Value]) -> bool {
    let ordered = list.len() >= LONG_LIST
        && matches!(
            list[0],
            Value::Int64(_)
                | Value::Text(_)
                | Value::Timestamp(_)
                | Value::Date(_)
                | Value::Time(_)
        )
        && list.iter().all(|value| same_variant(value, &list[0]));
    if ordered {
        list.sort_unstable_by(|a, b| cmp_vals(a, b).unwrap_or(Ordering::Equal));
    }
    ordered
}

/// Give the text literals compared with a date, time or timestamp column that
/// column's type. The comparison reads such a text the same way, but once per
/// row. A text that is not valid stays, and fails where it always did.
fn type_literals(tables: &[TableCtx], predicate: &mut RExpr) {
    let typed = |(ti, column): &(usize, String), value: &mut Value| {
        let ty = tables[*ti].schema.column(column).map(|column| column.ty);
        if let (
            Value::Text(_),
            Some(ty @ (ColumnType::Date | ColumnType::Time | ColumnType::Timestamp)),
        ) = (&*value, ty)
        {
            if let Some(parsed) = coerce_for_lookup(value, ty) {
                *value = parsed;
            }
        }
    };
    match predicate {
        RExpr::Cmp { left, right, .. } => match (left, right) {
            (RVal::Col(ti, column), RVal::Val(value))
            | (RVal::Val(value), RVal::Col(ti, column)) => {
                typed(&(*ti, column.clone()), value);
            }
            _ => {}
        },
        RExpr::InList {
            col, list, sorted, ..
        } => {
            for value in &mut *list {
                typed(col, value);
            }
            *sorted = sort_long_list(list);
        }
        RExpr::IsNull { .. } => {}
        RExpr::And(parts) | RExpr::Or(parts) => {
            for part in parts {
                type_literals(tables, part);
            }
        }
        RExpr::Not(inner) => type_literals(tables, inner),
    }
}

fn exec_select_resolved(
    db: &Db,
    stmt: &SelectStmt,
    resolved: ResolvedQuery,
    reservation: &mut GrowingReservation<'_>,
) -> Result<QueryOutput> {
    let ResolvedQuery {
        tables,
        mut pushdown,
        mut residual,
        is_aggregate,
    } = resolved;
    for predicate in pushdown.iter_mut().flatten().chain(&mut residual) {
        type_literals(&tables, predicate);
    }

    if tables.len() == 1 {
        if is_aggregate {
            return exec_single_table_aggregate(
                db,
                &tables,
                stmt,
                &pushdown[0],
                &residual,
                reservation,
            );
        }
        return exec_single_table_select(db, &tables, stmt, &pushdown[0], &residual, reservation);
    }
    if tables.len() == 2 && !is_aggregate {
        if let Some(output) =
            exec_single_indexed_join_select(db, &tables, stmt, &pushdown, &residual, reservation)?
        {
            return Ok(output);
        }
    }

    // Base table.
    let base = fetch_table(db, &tables[0], 0, &pushdown[0])?;
    let mut rows: Vec<ExecRow> = base.into_iter().map(|r| vec![Some(r)]).collect();

    // Joins, left to right.
    for (jn, join) in stmt.joins.iter().enumerate() {
        let new_ti = jn + 1;
        let l = resolve_col(&tables, &join.on.0)?;
        let r = resolve_col(&tables, &join.on.1)?;
        let (existing, fresh) = if l.0 == new_ti && r.0 < new_ti {
            (r, l)
        } else if r.0 == new_ti && l.0 < new_ti {
            (l, r)
        } else {
            return Err(Error::Sql(
                "ON must join the new table with a previously listed table".into(),
            ));
        };
        rows = exec_join(
            db,
            rows,
            &tables[new_ti],
            new_ti,
            existing,
            &fresh.1,
            join.kind,
            &pushdown[new_ti],
        )?;
    }

    // Residual predicate.
    if !residual.is_empty() {
        let mut kept = Vec::with_capacity(rows.len());
        for (index, row) in rows.into_iter().enumerate() {
            if index.is_multiple_of(CONTROL_CHECK_ROWS) {
                crate::query_control::check_current()?;
            }
            if eval_all(&row, &residual)? {
                kept.push(row);
            }
        }
        rows = kept;
    }

    // Aggregate queries take their own path from here (grouping, HAVING,
    // ORDER BY over output names, LIMIT, projection).
    if is_aggregate {
        return exec_aggregate(&tables, rows, stmt);
    }

    let offset = limit_to_usize(stmt.offset.as_ref()).unwrap_or(0);
    let limit = limit_to_usize(stmt.limit.as_ref());
    let (columns, extract) = projection_plan(&tables, &stmt.projection)?;
    let order_keys: Vec<((usize, String), SortSpec)> = stmt
        .order_by
        .iter()
        .map(|key| {
            Ok((
                resolve_col(&tables, &key.column)?,
                SortSpec {
                    desc: key.desc,
                    collation: key.collation,
                },
            ))
        })
        .collect::<Result<_>>()?;
    let out_rows = if order_keys.is_empty() {
        rows.into_iter()
            .skip(offset)
            .take(limit.unwrap_or(usize::MAX))
            .map(|row| project_row(&row, &extract))
            .collect()
    } else {
        let mut sorter = SpillSorter::new(
            db,
            order_keys.iter().map(|(_, spec)| *spec).collect(),
            limit.map(|value| offset.saturating_add(value)),
        )?;
        for (sequence, row) in rows.into_iter().enumerate() {
            sorter.push(SortedOutputRow {
                keys: order_keys
                    .iter()
                    .map(|((ti, column), _)| col_value(&row, *ti, column))
                    .collect(),
                values: project_row(&row, &extract),
                sequence: sequence as u64,
            })?;
        }
        sorter.finish(offset, limit)?
    };
    Ok(QueryOutput::Rows {
        columns,
        rows: out_rows,
    })
}

// --- aggregation --------------------------------------------------------------

#[derive(PartialEq)]
struct AggSpec {
    func: AggFunc,
    arg: Option<(usize, String)>,
    distinct: bool,
}

enum AggState {
    Count(u64),
    CountDistinct(HashSet<Vec<u8>>),
    Sum {
        ints: i128,
        floats: f64,
        saw_float: bool,
        saw_any: bool,
    },
    Avg {
        sum: f64,
        n: u64,
    },
    MinMax {
        best: Option<Value>,
        is_min: bool,
    },
}

impl AggState {
    fn new(spec: &AggSpec) -> AggState {
        match spec.func {
            AggFunc::Count if spec.distinct => AggState::CountDistinct(HashSet::new()),
            AggFunc::Count => AggState::Count(0),
            AggFunc::Sum => AggState::Sum {
                ints: 0,
                floats: 0.0,
                saw_float: false,
                saw_any: false,
            },
            AggFunc::Avg => AggState::Avg { sum: 0.0, n: 0 },
            AggFunc::Min => AggState::MinMax {
                best: None,
                is_min: true,
            },
            AggFunc::Max => AggState::MinMax {
                best: None,
                is_min: false,
            },
        }
    }

    /// SQL NULL semantics: COUNT(col)/SUM/AVG/MIN/MAX ignore NULLs;
    /// COUNT(*) counts rows. Returns the heap bytes the state grew by, so a
    /// budgeted hash aggregation can account for DISTINCT sets and retained
    /// MIN/MAX values.
    fn update(&mut self, spec: &AggSpec, row: &ExecRow) -> Result<usize> {
        let value = spec
            .arg
            .as_ref()
            .map(|(ti, col)| col_value_ref(row, *ti, col))
            .unwrap_or(&NULL_VALUE);
        self.update_value(spec, value)
    }

    fn update_value(&mut self, spec: &AggSpec, value: &Value) -> Result<usize> {
        let mut retained = 0usize;
        match self {
            AggState::Count(n) => match &spec.arg {
                None => *n += 1,
                Some((ti, col)) => {
                    let _ = (ti, col);
                    if !value.is_null() {
                        *n += 1;
                    }
                }
            },
            AggState::CountDistinct(values) => {
                if !value.is_null() {
                    let mut encoded = Vec::new();
                    encode_value(&mut encoded, value);
                    let len = encoded.len();
                    if values.insert(encoded) {
                        retained = len + size_of::<Vec<u8>>() + 16;
                    }
                }
            }
            AggState::Sum {
                ints,
                floats,
                saw_float,
                saw_any,
            } => match value {
                Value::Null => {}
                Value::Int64(x) => {
                    *ints += *x as i128;
                    *saw_any = true;
                }
                Value::Float64(f) => {
                    *floats += *f;
                    *saw_float = true;
                    *saw_any = true;
                }
                other => return Err(Error::Sql(format!("SUM over non-numeric value {other:?}"))),
            },
            AggState::Avg { sum, n } => match value {
                Value::Null => {}
                Value::Int64(x) => {
                    *sum += *x as f64;
                    *n += 1;
                }
                Value::Float64(f) => {
                    *sum += *f;
                    *n += 1;
                }
                other => return Err(Error::Sql(format!("AVG over non-numeric value {other:?}"))),
            },
            AggState::MinMax { best, is_min } => {
                if value.is_null() {
                    return Ok(0);
                }
                match best {
                    None => {
                        retained = value_heap_bytes(value);
                        *best = Some(value.clone());
                    }
                    Some(b) => {
                        let ord = cmp_vals(b, value).ok_or_else(|| not_comparable(b, value))?;
                        let replace = if *is_min {
                            ord == Ordering::Greater
                        } else {
                            ord == Ordering::Less
                        };
                        if replace {
                            retained = value_heap_bytes(value);
                            *best = Some(value.clone());
                        }
                    }
                }
            }
        }
        Ok(retained)
    }

    fn finish(self) -> Result<Value> {
        Ok(match self {
            AggState::Count(n) => Value::Int64(n as i64),
            AggState::CountDistinct(values) => Value::Int64(values.len() as i64),
            AggState::Sum {
                ints,
                floats,
                saw_float,
                saw_any,
            } => {
                if !saw_any {
                    Value::Null
                } else if saw_float {
                    Value::Float64(floats + ints as f64)
                } else {
                    Value::Int64(
                        i64::try_from(ints)
                            .map_err(|_| Error::Sql("SUM overflows int64".into()))?,
                    )
                }
            }
            AggState::Avg { sum, n } => {
                if n == 0 {
                    Value::Null
                } else {
                    Value::Float64(sum / n as f64)
                }
            }
            AggState::MinMax { best, .. } => best.unwrap_or(Value::Null),
        })
    }
}

fn agg_index(aggs: &mut Vec<AggSpec>, spec: AggSpec) -> usize {
    match aggs.iter().position(|s| *s == spec) {
        Some(i) => i,
        None => {
            aggs.push(spec);
            aggs.len() - 1
        }
    }
}

fn col_type(tables: &[TableCtx], ti: usize, col: &str) -> ColumnType {
    if col == ID_COLUMN && tables[ti].schema.has_implicit_id() {
        ColumnType::Text
    } else {
        tables[ti].schema.column(col).expect("resolved").ty
    }
}

fn validate_agg(tables: &[TableCtx], func: AggFunc, arg: &Option<(usize, String)>) -> Result<()> {
    if matches!(func, AggFunc::Sum | AggFunc::Avg) {
        let (ti, col) = arg.as_ref().expect("parser guarantees an argument");
        let ty = col_type(tables, *ti, col);
        if !matches!(ty, ColumnType::Int64 | ColumnType::Float64) {
            return Err(Error::Sql(format!(
                "{}({col}) requires an int64 or float64 column, got {ty}",
                func.name()
            )));
        }
    }
    Ok(())
}

fn resolve_having_expr(
    tables: &[TableCtx],
    expr: &Expr,
    group_set: &HashSet<(usize, String)>,
    aggs: &mut Vec<AggSpec>,
) -> Result<RExpr> {
    let grouped_col = |tables: &[TableCtx], c: &ColumnRef| -> Result<(usize, String)> {
        let rc = resolve_col(tables, c)?;
        if !group_set.contains(&rc) {
            return Err(Error::Sql(format!(
                "HAVING can only reference grouped columns and aggregates; '{}' is not grouped",
                c.column
            )));
        }
        Ok(rc)
    };
    Ok(match expr {
        Expr::Cmp { left, op, right } => RExpr::Cmp {
            left: resolve_having_operand(tables, left, group_set, aggs)?,
            op: *op,
            right: resolve_having_operand(tables, right, group_set, aggs)?,
        },
        Expr::IsNull { col, negated } => RExpr::IsNull {
            col: grouped_col(tables, col)?,
            negated: *negated,
        },
        Expr::InList { col, list, negated } => RExpr::InList {
            col: grouped_col(tables, col)?,
            list: list.iter().map(literal_to_plain_value).collect(),
            sorted: false,
            negated: *negated,
        },
        Expr::And(terms) => RExpr::And(
            terms
                .iter()
                .map(|term| resolve_having_expr(tables, term, group_set, aggs))
                .collect::<Result<_>>()?,
        ),
        Expr::Or(terms) => RExpr::Or(
            terms
                .iter()
                .map(|term| resolve_having_expr(tables, term, group_set, aggs))
                .collect::<Result<_>>()?,
        ),
        Expr::Not(e) => RExpr::Not(Box::new(resolve_having_expr(tables, e, group_set, aggs)?)),
    })
}

fn resolve_having_operand(
    tables: &[TableCtx],
    op: &Operand,
    group_set: &HashSet<(usize, String)>,
    aggs: &mut Vec<AggSpec>,
) -> Result<RVal> {
    Ok(match op {
        Operand::Col(c) => {
            let rc = resolve_col(tables, c)?;
            if !group_set.contains(&rc) {
                return Err(Error::Sql(format!(
                    "HAVING can only reference grouped columns and aggregates; '{}' is not grouped",
                    c.column
                )));
            }
            RVal::Col(rc.0, rc.1)
        }
        Operand::Lit(l) => RVal::Val(literal_to_plain_value(l)),
        Operand::Agg {
            func,
            arg,
            distinct,
        } => {
            let arg_r = match arg {
                Some(c) => Some(resolve_col(tables, c)?),
                None => None,
            };
            validate_agg(tables, *func, &arg_r)?;
            RVal::Agg(agg_index(
                aggs,
                AggSpec {
                    func: *func,
                    arg: arg_r,
                    distinct: *distinct,
                },
            ))
        }
    })
}

/// One GROUP BY key: a column, or `date_trunc` of one.
#[derive(Debug, Clone, PartialEq)]
struct GroupKey {
    col: (usize, String),
    trunc: Option<DateTrunc>,
}

impl GroupKey {
    fn value(&self, row: &ExecRow) -> Result<Value> {
        let value = col_value_ref(row, self.col.0, &self.col.1);
        match &self.trunc {
            Some(trunc) => trunc.apply(value),
            None => Ok(value.clone()),
        }
    }

    fn encode(&self, row: &ExecRow, key: &mut Vec<u8>) -> Result<()> {
        let value = col_value_ref(row, self.col.0, &self.col.1);
        match &self.trunc {
            Some(trunc) => encode_value(key, &trunc.apply(value)?),
            None => encode_value(key, value),
        }
        Ok(())
    }
}

fn trunc_key(tables: &[TableCtx], trunc: &DateTrunc, col: &ColumnRef) -> Result<GroupKey> {
    let col = resolve_col(tables, col)?;
    trunc.validate(&col.1, col_type(tables, col.0, &col.1))?;
    Ok(GroupKey {
        col,
        trunc: Some(*trunc),
    })
}

/// The SELECT item a bare GROUP BY name stands for. As in PostgreSQL, a
/// column of the tables wins over an alias with the same name.
fn select_alias<'a>(
    tables: &[TableCtx],
    stmt: &'a SelectStmt,
    name: &ColumnRef,
) -> Option<&'a SelectItem> {
    if name.table.is_some()
        || tables
            .iter()
            .any(|table| has_col(&table.schema, &name.column))
    {
        return None;
    }
    stmt.projection.iter().find(|item| match item {
        SelectItem::Column { alias, .. } => alias
            .as_ref()
            .is_some_and(|alias| alias.eq_ignore_ascii_case(&name.column)),
        SelectItem::DateTrunc { alias, .. } => alias
            .as_deref()
            .unwrap_or("date_trunc")
            .eq_ignore_ascii_case(&name.column),
        SelectItem::Star | SelectItem::Aggregate { .. } => false,
    })
}

fn group_key(tables: &[TableCtx], stmt: &SelectStmt, item: &GroupItem) -> Result<GroupKey> {
    let plain = |col: &ColumnRef| {
        Ok(GroupKey {
            col: resolve_col(tables, col)?,
            trunc: None,
        })
    };
    match item {
        GroupItem::DateTrunc { trunc, col } => trunc_key(tables, trunc, col),
        GroupItem::Column(name) => match select_alias(tables, stmt, name) {
            Some(SelectItem::DateTrunc { trunc, col, .. }) => trunc_key(tables, trunc, col),
            Some(SelectItem::Column { col, .. }) => plain(col),
            _ => plain(name),
        },
    }
}

/// The grouped columns HAVING can name, with this group's values.
fn having_group_map(keys: &[GroupKey], values: &[Value]) -> HashMap<(usize, String), Value> {
    keys.iter()
        .zip(values)
        .filter(|(key, _)| key.trunc.is_none())
        .map(|(key, value)| (key.col.clone(), value.clone()))
        .collect()
}

enum OutCol {
    Group(usize),
    Agg(usize),
}

/// Everything an aggregate query needs decided before any row is read: the
/// GROUP BY keys, the validated projection, the deduplicated aggregate specs
/// and the resolved HAVING. Both aggregate executors and `EXPLAIN` build it,
/// so all three agree on which aggregate queries are legal.
struct AggregatePlan {
    group_cols: Vec<GroupKey>,
    specs: Vec<AggSpec>,
    headers: Vec<String>,
    out_cols: Vec<OutCol>,
    having: Option<RExpr>,
}

fn aggregate_plan(tables: &[TableCtx], stmt: &SelectStmt) -> Result<AggregatePlan> {
    let group_cols: Vec<GroupKey> = stmt
        .group_by
        .iter()
        .map(|item| group_key(tables, stmt, item))
        .collect::<Result<_>>()?;
    let group_set: HashSet<(usize, String)> = group_cols
        .iter()
        .filter(|key| key.trunc.is_none())
        .map(|key| key.col.clone())
        .collect();
    let mut specs = Vec::new();
    let mut headers = Vec::new();
    let mut out_cols = Vec::new();
    for item in &stmt.projection {
        match item {
            SelectItem::Star => {
                return Err(Error::Sql(
                    "SELECT * cannot be combined with aggregates/GROUP BY; list columns explicitly"
                        .into(),
                ));
            }
            SelectItem::Column { col, alias } => {
                let resolved = resolve_col(tables, col)?;
                let Some(group_index) = group_cols
                    .iter()
                    .position(|group| group.trunc.is_none() && group.col == resolved)
                else {
                    return Err(Error::Sql(format!(
                        "column '{}' must appear in GROUP BY",
                        col.column
                    )));
                };
                headers.push(alias.clone().unwrap_or_else(|| resolved.1.clone()));
                out_cols.push(OutCol::Group(group_index));
            }
            SelectItem::DateTrunc { trunc, col, alias } => {
                let key = trunc_key(tables, trunc, col)?;
                let Some(group_index) = group_cols.iter().position(|group| *group == key) else {
                    return Err(Error::Sql(format!(
                        "{} must appear in GROUP BY",
                        trunc.describe(&col.column)
                    )));
                };
                headers.push(alias.clone().unwrap_or_else(|| "date_trunc".into()));
                out_cols.push(OutCol::Group(group_index));
            }
            SelectItem::Aggregate {
                func,
                arg,
                distinct,
                alias,
            } => {
                let argument = match arg {
                    Some(column) => Some(resolve_col(tables, column)?),
                    None => None,
                };
                validate_agg(tables, *func, &argument)?;
                let default = match &argument {
                    Some((_, name)) if *distinct => {
                        format!("{}(distinct {name})", func.name())
                    }
                    Some((_, name)) => format!("{}({name})", func.name()),
                    None => format!("{}(*)", func.name()),
                };
                let index = agg_index(
                    &mut specs,
                    AggSpec {
                        func: *func,
                        arg: argument,
                        distinct: *distinct,
                    },
                );
                headers.push(alias.clone().unwrap_or(default));
                out_cols.push(OutCol::Agg(index));
            }
        }
    }
    let having = match &stmt.having {
        Some(expr) => Some(resolve_having_expr(tables, expr, &group_set, &mut specs)?),
        None => None,
    };
    Ok(AggregatePlan {
        group_cols,
        specs,
        headers,
        out_cols,
        having,
    })
}

/// ORDER BY in an aggregate query addresses output columns, not input ones.
fn aggregate_order_positions(
    stmt: &SelectStmt,
    headers: &[String],
) -> Result<Vec<(usize, SortSpec)>> {
    stmt.order_by
        .iter()
        .map(|key| {
            headers
                .iter()
                .position(|header| header.eq_ignore_ascii_case(&key.column.column))
                .map(|position| {
                    (
                        position,
                        SortSpec {
                            desc: key.desc,
                            collation: key.collation,
                        },
                    )
                })
                .ok_or_else(|| {
                    Error::Sql(format!(
                        "in aggregate queries ORDER BY must reference an output column or alias; '{}' is neither",
                        key.column.column
                    ))
                })
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn queue_aggregate_group(
    sorter: &mut SpillSorter<'_>,
    group_cols: &[GroupKey],
    out_cols: &[OutCol],
    having: Option<&RExpr>,
    order_positions: &[(usize, SortSpec)],
    group_values: Vec<Value>,
    states: Vec<AggState>,
    first_sequence: u64,
) -> Result<()> {
    let aggregate_values: Vec<Value> = states
        .into_iter()
        .map(AggState::finish)
        .collect::<Result<_>>()?;
    if let Some(expr) = having {
        let group_map = having_group_map(group_cols, &group_values);
        if !eval_ctx(&Vec::new(), expr, Some((&group_map, &aggregate_values)))?.is_true() {
            return Ok(());
        }
    }
    let values: Vec<Value> = out_cols
        .iter()
        .map(|column| match column {
            OutCol::Group(index) => group_values[*index].clone(),
            OutCol::Agg(index) => aggregate_values[*index].clone(),
        })
        .collect();
    let keys = if order_positions.is_empty() {
        vec![Value::Int64(
            i64::try_from(first_sequence).unwrap_or(i64::MAX),
        )]
    } else {
        order_positions
            .iter()
            .map(|(position, _)| values[*position].clone())
            .collect()
    };
    sorter.push(SortedOutputRow {
        keys,
        values,
        sequence: first_sequence,
    })
}

/// One group of a budgeted hash aggregation.
struct HashedGroup {
    values: Vec<Value>,
    states: Vec<AggState>,
    first_sequence: u64,
}

/// Hash aggregation over one table while the group table fits `budget`.
/// Groups keep first-seen order and the sequence of their first row, which
/// is exactly what the sort-merge path produces, so the two strategies are
/// interchangeable. Returns `None` as soon as the estimated group table
/// exceeds the budget; the caller then re-scans the same snapshot with the
/// bounded external sort.
#[allow(clippy::too_many_arguments)]
fn hash_aggregate_single_table(
    db: &Db,
    snapshot: &Snapshot,
    table: &TableCtx,
    pushed: &[RExpr],
    residual: &[RExpr],
    group_cols: &[GroupKey],
    specs: &[AggSpec],
    budget: usize,
    keep: Option<&[&str]>,
    mut reservation: Option<&mut GrowingReservation<'_>>,
) -> Result<Option<Vec<HashedGroup>>> {
    let mut slots: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut groups: Vec<HashedGroup> = Vec::new();
    let mut key = Vec::new();
    let mut bytes = 0usize;
    let mut sequence = 0u64;
    let mut within_budget = true;
    let batch_bytes = std::cell::Cell::new(0usize);
    let mut record_batch = |bytes: usize| {
        batch_bytes.set(bytes);
        Ok(())
    };
    let on_batch: Option<&mut dyn FnMut(usize) -> Result<()>> = match reservation {
        Some(_) => Some(&mut record_batch),
        None => None,
    };
    visit_single_table_rows_measured(
        db,
        snapshot,
        table,
        pushed,
        residual,
        keep,
        on_batch,
        |row| {
            key.clear();
            for group in group_cols {
                group.encode(row, &mut key)?;
            }
            let slot = match slots.get(key.as_slice()) {
                Some(&slot) => slot,
                None => {
                    let values: Vec<Value> = group_cols
                        .iter()
                        .map(|group| group.value(row))
                        .collect::<Result<_>>()?;
                    let states: Vec<AggState> = specs.iter().map(AggState::new).collect();
                    bytes += key.len()
                        + size_of::<Vec<u8>>()
                        + size_of::<usize>()
                        + 16
                        + size_of::<HashedGroup>()
                        + values.iter().map(value_heap_bytes).sum::<usize>()
                        + states.len() * size_of::<AggState>();
                    slots.insert(key.clone(), groups.len());
                    groups.push(HashedGroup {
                        values,
                        states,
                        first_sequence: sequence,
                    });
                    groups.len() - 1
                }
            };
            let group = &mut groups[slot];
            for (index, spec) in specs.iter().enumerate() {
                let value = spec
                    .arg
                    .as_ref()
                    .map(|(ti, column)| col_value_ref(row, *ti, column))
                    .unwrap_or(&NULL_VALUE);
                bytes += group.states[index].update_value(spec, value)?;
            }
            sequence = sequence.saturating_add(1);
            if bytes > budget {
                within_budget = false;
                return Ok(false);
            }
            if let Some(reservation) = reservation.as_deref_mut() {
                reservation.cover(bytes.saturating_add(batch_bytes.get()))?;
            }
            Ok(true)
        },
    )?;
    db.record_query_buffer(bytes);
    Ok(within_budget.then_some(groups))
}

/// Aggregation for the single-table path. Input rows are streamed. Groups
/// are hashed while the group table fits the query budget (the common case:
/// one probe per row); a cardinality that outgrows it falls back to an
/// external sort of every input row over the same snapshot, so memory stays
/// bounded whatever the data looks like.
fn exec_single_table_aggregate(
    db: &Db,
    tables: &[TableCtx],
    stmt: &SelectStmt,
    pushed: &[RExpr],
    residual: &[RExpr],
    reservation: &mut GrowingReservation<'_>,
) -> Result<QueryOutput> {
    let AggregatePlan {
        group_cols,
        specs,
        headers,
        out_cols,
        having,
    } = aggregate_plan(tables, stmt)?;
    let order_positions = aggregate_order_positions(stmt, &headers)?;
    let agg_keep = needed_columns(tables, 0, stmt, &[pushed, residual], &[]);
    let offset = limit_to_usize(stmt.offset.as_ref()).unwrap_or(0);
    let limit = limit_to_usize(stmt.limit.as_ref());
    let output_specs = if order_positions.is_empty() {
        vec![SortSpec::ascending()]
    } else {
        order_positions.iter().map(|(_, spec)| *spec).collect()
    };
    let mut output_sorter = SpillSorter::new(
        db,
        output_specs,
        limit.map(|value| offset.saturating_add(value)),
    )?;
    let new_states = || specs.iter().map(AggState::new).collect::<Vec<_>>();

    if group_cols.is_empty() {
        let mut states = new_states();
        if specs.iter().any(|spec| spec.distinct) {
            // Global COUNT(DISTINCT) is externally sorted, so cardinality is
            // bounded by the query spill budget instead of a RAM hash set.
            let mut distinct_sorter = SpillSorter::new(db, vec![SortSpec::ascending()], None)?;
            let mut sequence = 0u64;
            visit_single_table_rows(
                db,
                &tables[0],
                pushed,
                residual,
                agg_keep.as_deref(),
                |row| {
                    for (index, spec) in specs.iter().enumerate() {
                        if spec.distinct {
                            let (table_index, column) =
                                spec.arg.as_ref().expect("DISTINCT has an argument");
                            let value = col_value(row, *table_index, column);
                            if value.is_null() {
                                continue;
                            }
                            let mut key = (index as u64).to_be_bytes().to_vec();
                            encode_value(&mut key, &value);
                            distinct_sorter.push(SortedOutputRow {
                                keys: vec![Value::Blob(key.clone())],
                                values: vec![Value::Int64(index as i64)],
                                sequence,
                            })?;
                            sequence = sequence.saturating_add(1);
                        } else {
                            states[index].update(spec, row)?;
                        }
                    }
                    Ok(())
                },
            )?;
            let mut previous: Option<Vec<u8>> = None;
            let mut counts = vec![0u64; specs.len()];
            distinct_sorter.for_each_sorted(0, None, |row| {
                let Value::Blob(key) = &row.keys[0] else {
                    return Err(Error::Corrupt("invalid DISTINCT spill key".into()));
                };
                if previous.as_ref() != Some(key) {
                    let Value::Int64(index) = row.values[0] else {
                        return Err(Error::Corrupt("invalid DISTINCT aggregate index".into()));
                    };
                    counts[index as usize] = counts[index as usize].saturating_add(1);
                    previous = Some(key.clone());
                }
                Ok(())
            })?;
            for (index, spec) in specs.iter().enumerate() {
                if spec.distinct {
                    states[index] = AggState::Count(counts[index]);
                }
            }
        } else {
            // One state per aggregate: what the statement retains is the
            // scan batch in hand.
            let mut cover = |bytes: usize| reservation.cover(bytes);
            visit_single_table_rows_measured(
                db,
                &db.snapshot(),
                &tables[0],
                pushed,
                residual,
                agg_keep.as_deref(),
                Some(&mut cover),
                |row| {
                    for (index, spec) in specs.iter().enumerate() {
                        states[index].update(spec, row)?;
                    }
                    Ok(true)
                },
            )?;
        }
        queue_aggregate_group(
            &mut output_sorter,
            &group_cols,
            &out_cols,
            having.as_ref(),
            &order_positions,
            Vec::new(),
            states,
            0,
        )?;
    } else {
        let snapshot = db.snapshot();
        let working = db.memory_options().query_working_bytes;
        let hashed = hash_aggregate_single_table(
            db,
            &snapshot,
            &tables[0],
            pushed,
            residual,
            &group_cols,
            &specs,
            working,
            agg_keep.as_deref(),
            Some(&mut *reservation),
        )?;
        if hashed.is_none() {
            // The groups outgrew the per-query budget: the external sort
            // below holds that budget, as the statement would have from the
            // start without a growing reservation.
            reservation.ensure(working)?;
        }
        if let Some(groups) = hashed {
            for group in groups {
                queue_aggregate_group(
                    &mut output_sorter,
                    &group_cols,
                    &out_cols,
                    having.as_ref(),
                    &order_positions,
                    group.values,
                    group.states,
                    group.first_sequence,
                )?;
            }
            return Ok(QueryOutput::Rows {
                columns: headers,
                rows: output_sorter.finish(offset, limit)?,
            });
        }

        let mut input_sorter = SpillSorter::new(db, vec![SortSpec::ascending()], None)?;
        let mut sequence = 0u64;
        visit_single_table_rows_at(
            db,
            &snapshot,
            &tables[0],
            pushed,
            residual,
            agg_keep.as_deref(),
            |row| {
                let group_values: Vec<Value> = group_cols
                    .iter()
                    .map(|group| group.value(row))
                    .collect::<Result<_>>()?;
                let mut encoded_key = Vec::new();
                for value in &group_values {
                    encode_value(&mut encoded_key, value);
                }
                let mut values = Vec::with_capacity(1 + group_values.len() + specs.len());
                values.push(Value::Blob(encoded_key.clone()));
                values.extend(group_values);
                values.extend(specs.iter().map(|spec| {
                    spec.arg
                        .as_ref()
                        .map(|(ti, column)| col_value(row, *ti, column))
                        .unwrap_or(Value::Null)
                }));
                input_sorter.push(SortedOutputRow {
                    keys: vec![Value::Blob(encoded_key)],
                    values,
                    sequence,
                })?;
                sequence = sequence.saturating_add(1);
                Ok(true)
            },
        )?;

        let mut current_key: Option<Vec<u8>> = None;
        let mut current_groups = Vec::new();
        let mut current_states: Option<Vec<AggState>> = None;
        let mut first_sequence = 0u64;
        input_sorter.for_each_sorted(0, None, |row| {
            let mut values = row.values.into_iter();
            let Value::Blob(key) = values.next().expect("group key present") else {
                return Err(Error::Corrupt("invalid aggregate spill key".into()));
            };
            let group_values: Vec<Value> = values.by_ref().take(group_cols.len()).collect();
            let inputs: Vec<Value> = values.collect();
            if current_key.as_ref().is_some_and(|current| current != &key) {
                queue_aggregate_group(
                    &mut output_sorter,
                    &group_cols,
                    &out_cols,
                    having.as_ref(),
                    &order_positions,
                    std::mem::take(&mut current_groups),
                    current_states.take().expect("current aggregate states"),
                    first_sequence,
                )?;
            }
            if current_key.as_ref() != Some(&key) {
                current_key = Some(key);
                current_groups = group_values;
                current_states = Some(new_states());
                first_sequence = row.sequence;
            }
            let states = current_states
                .as_mut()
                .expect("aggregate states initialized");
            for (index, spec) in specs.iter().enumerate() {
                states[index].update_value(spec, &inputs[index])?;
            }
            Ok(())
        })?;
        if current_key.is_some() {
            queue_aggregate_group(
                &mut output_sorter,
                &group_cols,
                &out_cols,
                having.as_ref(),
                &order_positions,
                current_groups,
                current_states.expect("current aggregate states"),
                first_sequence,
            )?;
        }
    }

    Ok(QueryOutput::Rows {
        columns: headers,
        rows: output_sorter.finish(offset, limit)?,
    })
}

/// Hash aggregation with first-seen group order, HAVING over group columns
/// and aggregates, ORDER BY over the output headers, then OFFSET/LIMIT.
fn exec_aggregate(
    tables: &[TableCtx],
    rows: Vec<ExecRow>,
    stmt: &SelectStmt,
) -> Result<QueryOutput> {
    let AggregatePlan {
        group_cols,
        specs,
        headers,
        out_cols,
        having: having_r,
    } = aggregate_plan(tables, stmt)?;

    // Group in first-seen order.
    let new_states =
        |specs: &[AggSpec]| -> Vec<AggState> { specs.iter().map(AggState::new).collect() };
    let mut order: Vec<Vec<u8>> = Vec::new();
    let mut groups: HashMap<Vec<u8>, (Vec<Value>, Vec<AggState>)> = HashMap::new();
    if group_cols.is_empty() {
        // A global aggregate always yields exactly one row, even with no input.
        order.push(Vec::new());
        groups.insert(Vec::new(), (Vec::new(), new_states(&specs)));
    }
    for (index, row) in rows.iter().enumerate() {
        if index.is_multiple_of(CONTROL_CHECK_ROWS) {
            crate::query_control::check_current()?;
        }
        let key_vals: Vec<Value> = group_cols
            .iter()
            .map(|group| group.value(row))
            .collect::<Result<_>>()?;
        let mut key = Vec::new();
        for v in &key_vals {
            encode_value(&mut key, v);
        }
        let entry = groups.entry(key.clone()).or_insert_with(|| {
            order.push(key.clone());
            (key_vals, new_states(&specs))
        });
        for (ai, spec) in specs.iter().enumerate() {
            entry.1[ai].update(spec, row)?;
        }
    }

    // Finalize, filter with HAVING, project.
    let mut out_rows: Vec<Vec<Value>> = Vec::new();
    for key in &order {
        let (key_vals, states) = groups.remove(key).expect("group present");
        let agg_vals: Vec<Value> = states
            .into_iter()
            .map(|s| s.finish())
            .collect::<Result<_>>()?;
        if let Some(h) = &having_r {
            let group_map = having_group_map(&group_cols, &key_vals);
            let empty_row: ExecRow = Vec::new();
            if !eval_ctx(&empty_row, h, Some((&group_map, &agg_vals)))?.is_true() {
                continue;
            }
        }
        out_rows.push(
            out_cols
                .iter()
                .map(|oc| match oc {
                    OutCol::Group(gi) => key_vals[*gi].clone(),
                    OutCol::Agg(ai) => agg_vals[*ai].clone(),
                })
                .collect(),
        );
    }

    // ORDER BY references output headers (column names or aliases).
    if !stmt.order_by.is_empty() {
        let keys: Vec<(usize, SortSpec)> = stmt
            .order_by
            .iter()
            .map(|key| {
                headers
                    .iter()
                    .position(|h| h.eq_ignore_ascii_case(&key.column.column))
                    .map(|pos| {
                        (
                            pos,
                            SortSpec {
                                desc: key.desc,
                                collation: key.collation,
                            },
                        )
                    })
                    .ok_or_else(|| {
                        Error::Sql(format!(
                            "in aggregate queries ORDER BY must reference an output column or alias; '{}' is neither",
                            key.column.column
                        ))
                    })
            })
            .collect::<Result<_>>()?;
        out_rows.sort_by(|a, b| {
            for (i, spec) in &keys {
                let ord = sort_cmp(&a[*i], &b[*i], spec.collation);
                if ord != Ordering::Equal {
                    return if spec.desc { ord.reverse() } else { ord };
                }
            }
            Ordering::Equal
        });
    }

    let offset = limit_to_usize(stmt.offset.as_ref()).unwrap_or(0);
    if offset > 0 {
        out_rows = out_rows.into_iter().skip(offset).collect();
    }
    if let Some(limit) = limit_to_usize(stmt.limit.as_ref()) {
        out_rows.truncate(limit);
    }
    Ok(QueryOutput::Rows {
        columns: headers,
        rows: out_rows,
    })
}

/// The rows a join has produced so far. A join materializes its output before
/// filtering, grouping or sorting it, and a key repeated on both sides makes
/// that output quadratic: a small table could take all the memory of the
/// machine. One join may hold as much as the whole engine envelope.
struct JoinOutput {
    rows: Vec<ExecRow>,
    bytes: usize,
    limit: usize,
}

impl JoinOutput {
    fn new(db: &Db) -> Self {
        Self {
            rows: Vec::new(),
            bytes: 0,
            limit: db.shared_total_memory_bytes(),
        }
    }

    fn push(&mut self, row: ExecRow) -> Result<()> {
        // One probe row can match a whole table, so the deadline is honoured
        // here as well and not only between probe rows.
        if self.rows.len().is_multiple_of(CONTROL_CHECK_ROWS) {
            crate::query_control::check_current()?;
        }
        self.bytes = self.bytes.saturating_add(exec_row_heap_bytes(&row));
        if self.bytes > self.limit {
            return Err(Error::MemoryLimit(format!(
                "the JOIN produces more than {} bytes of intermediate rows; make the ON condition \
                 or the WHERE clause more selective, or raise total_memory_bytes",
                self.limit
            )));
        }
        self.rows.push(row);
        Ok(())
    }
}

/// How often loops over rows already in memory look at the deadline.
const CONTROL_CHECK_ROWS: usize = 256;

const GRACE_JOIN_PARTITIONS: usize = 16;
const GRACE_JOIN_MAX_DEPTH: usize = 4;

struct JoinPartitionSet {
    left_paths: Vec<PathBuf>,
    right_paths: Vec<PathBuf>,
    left_files: Vec<File>,
    right_files: Vec<File>,
}

struct GraceHashJoin<'a> {
    db: &'a Db,
    budget: usize,
    spill_dir: PathBuf,
    files: SpillFiles<'a>,
    new_ti: usize,
    existing: (usize, String),
    new_col: &'a str,
    kind: JoinKind,
    out: JoinOutput,
}

impl<'a> GraceHashJoin<'a> {
    fn new(
        db: &'a Db,
        new_ti: usize,
        existing: (usize, String),
        new_col: &'a str,
        kind: JoinKind,
    ) -> Self {
        let memory = db.memory_options();
        Self {
            db,
            budget: memory.query_working_bytes,
            spill_dir: memory
                .spill_directory
                .unwrap_or_else(|| std::env::temp_dir().join("elitesql-query-spill")),
            files: SpillFiles::new(db),
            new_ti,
            existing,
            new_col,
            kind,
            out: JoinOutput::new(db),
        }
    }

    fn execute(
        mut self,
        left_rows: Vec<ExecRow>,
        new_table: &TableCtx,
        pushdown: &[RExpr],
    ) -> Result<Vec<ExecRow>> {
        fs::create_dir_all(&self.spill_dir)?;
        let mut partitions = self.new_partition_set("root")?;
        let mut left_bytes = vec![0u64; GRACE_JOIN_PARTITIONS];
        for row in left_rows {
            crate::query_control::check_current()?;
            self.db.record_query_buffer(exec_row_heap_bytes(&row));
            let key = join_key(&col_value(&row, self.existing.0, &self.existing.1));
            let partition = grace_partition(key.as_deref(), 0);
            let written = write_spill_exec_row(&mut partitions.left_files[partition], &row)?;
            left_bytes[partition] += written;
            self.files.charge(written)?;
        }
        let mut right_bytes = vec![0u64; GRACE_JOIN_PARTITIONS];
        visit_table_records(self.db, new_table, self.new_ti, pushdown, None, |record| {
            self.db.record_query_buffer(record_heap_bytes(&record));
            let key = record.get(self.new_col).and_then(join_key);
            let partition = grace_partition(key.as_deref(), 0);
            let written = write_spill_record(&mut partitions.right_files[partition], &record)?;
            right_bytes[partition] += written;
            self.files.charge(written)?;
            Ok(())
        })?;
        drop(partitions.left_files);
        drop(partitions.right_files);
        self.record_partition_stats(&left_bytes);
        self.record_partition_stats(&right_bytes);

        for (partition, &bytes) in right_bytes.iter().enumerate() {
            self.process_partition(
                &partitions.left_paths[partition],
                &partitions.right_paths[partition],
                0,
                bytes,
            )?;
        }
        Ok(self.out.rows)
    }

    fn new_partition_set(&mut self, tag: &str) -> Result<JoinPartitionSet> {
        let mut left_paths = Vec::with_capacity(GRACE_JOIN_PARTITIONS);
        let mut right_paths = Vec::with_capacity(GRACE_JOIN_PARTITIONS);
        let mut left_files = Vec::with_capacity(GRACE_JOIN_PARTITIONS);
        let mut right_files = Vec::with_capacity(GRACE_JOIN_PARTITIONS);
        let id = Ulid::new();
        for partition in 0..GRACE_JOIN_PARTITIONS {
            let left = self
                .spill_dir
                .join(format!("hash-{id}-{tag}-l-{partition:02}.run"));
            let right = self
                .spill_dir
                .join(format!("hash-{id}-{tag}-r-{partition:02}.run"));
            left_files.push(File::create(&left)?);
            right_files.push(File::create(&right)?);
            self.files.paths.push(left.clone());
            self.files.paths.push(right.clone());
            left_paths.push(left);
            right_paths.push(right);
        }
        Ok(JoinPartitionSet {
            left_paths,
            right_paths,
            left_files,
            right_files,
        })
    }

    fn record_partition_stats(&self, sizes: &[u64]) {
        for &bytes in sizes {
            if bytes > 0 {
                self.db.record_query_spill(bytes);
            }
        }
    }

    fn process_partition(
        &mut self,
        left_path: &PathBuf,
        right_path: &PathBuf,
        depth: usize,
        right_bytes: u64,
    ) -> Result<()> {
        let build_budget = (self.budget / 2).max(1);
        if right_bytes as usize > build_budget {
            if depth < GRACE_JOIN_MAX_DEPTH {
                let (left, right, right_sizes) =
                    self.repartition(left_path, right_path, depth + 1)?;
                let largest = right_sizes.iter().copied().max().unwrap_or(0);
                if largest < right_bytes {
                    for partition in 0..GRACE_JOIN_PARTITIONS {
                        self.process_partition(
                            &left[partition],
                            &right[partition],
                            depth + 1,
                            right_sizes[partition],
                        )?;
                    }
                    return Ok(());
                }
            }
            return self.process_skewed_partition(left_path, right_path);
        }

        let mut right_reader = SpillFrameReader::open(right_path)?;
        let mut right_rows = Vec::new();
        let mut estimated = 0usize;
        while let Some(record) = right_reader.next_record()? {
            estimated = estimated.saturating_add(record_heap_bytes(&record));
            right_rows.push(record);
        }
        self.db.record_query_buffer(estimated);
        if estimated > build_budget && right_rows.len() > 1 {
            drop(right_rows);
            return self.process_skewed_partition(left_path, right_path);
        }
        self.probe_loaded_partition(left_path, right_rows)
    }

    fn repartition(
        &mut self,
        left_path: &PathBuf,
        right_path: &PathBuf,
        depth: usize,
    ) -> Result<(Vec<PathBuf>, Vec<PathBuf>, Vec<u64>)> {
        let mut partitions = self.new_partition_set(&format!("d{depth}"))?;
        let mut left_sizes = vec![0u64; GRACE_JOIN_PARTITIONS];
        let mut reader = SpillFrameReader::open(left_path)?;
        while let Some(row) = reader.next_exec_row()? {
            let key = join_key(&col_value(&row, self.existing.0, &self.existing.1));
            let partition = grace_partition(key.as_deref(), depth as u64);
            let written = write_spill_exec_row(&mut partitions.left_files[partition], &row)?;
            left_sizes[partition] += written;
            self.files.charge(written)?;
        }
        let mut right_sizes = vec![0u64; GRACE_JOIN_PARTITIONS];
        let mut reader = SpillFrameReader::open(right_path)?;
        while let Some(record) = reader.next_record()? {
            let key = record.get(self.new_col).and_then(join_key);
            let partition = grace_partition(key.as_deref(), depth as u64);
            let written = write_spill_record(&mut partitions.right_files[partition], &record)?;
            right_sizes[partition] += written;
            self.files.charge(written)?;
        }
        drop(partitions.left_files);
        drop(partitions.right_files);
        self.record_partition_stats(&left_sizes);
        self.record_partition_stats(&right_sizes);
        Ok((partitions.left_paths, partitions.right_paths, right_sizes))
    }

    fn probe_loaded_partition(
        &mut self,
        left_path: &PathBuf,
        right_rows: Vec<Record>,
    ) -> Result<()> {
        let mut table_map: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
        for (index, record) in right_rows.iter().enumerate() {
            if let Some(key) = record.get(self.new_col).and_then(join_key) {
                table_map.entry(key).or_default().push(index);
            }
        }
        let mut matched_right = vec![false; right_rows.len()];
        let mut left_reader = SpillFrameReader::open(left_path)?;
        while let Some(row) = left_reader.next_exec_row()? {
            // A skewed key can make a join's output quadratic: honour the
            // statement deadline and cancellation while probing.
            crate::query_control::check_current()?;
            let key = join_key(&col_value(&row, self.existing.0, &self.existing.1));
            match key.as_ref().and_then(|key| table_map.get(key)) {
                Some(indices) if !indices.is_empty() => {
                    for &index in indices {
                        matched_right[index] = true;
                        self.out.push(widen_join_row(
                            &row,
                            self.new_ti,
                            Some(right_rows[index].clone()),
                        ))?;
                    }
                }
                _ if self.kind == JoinKind::Left => {
                    self.out.push(widen_join_row(&row, self.new_ti, None))?;
                }
                _ => {}
            }
        }
        if self.kind == JoinKind::Right {
            for (index, record) in right_rows.into_iter().enumerate() {
                if !matched_right[index] {
                    self.out.push(unmatched_right_row(self.new_ti, record))?;
                }
            }
        }
        Ok(())
    }

    /// Degenerate-key fallback for a partition that cannot be made smaller by
    /// hashing. The build side is read in bounded chunks and the probe side is
    /// rescanned; outer-match flags live in a temporary file, not RAM.
    fn process_skewed_partition(
        &mut self,
        left_path: &PathBuf,
        right_path: &PathBuf,
    ) -> Result<()> {
        let matched_path = self
            .spill_dir
            .join(format!("hash-{}-matched.run", Ulid::new()));
        self.files.paths.push(matched_path.clone());
        let matched_left = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&matched_path)?;
        let left_count = count_spill_rows(left_path)?;
        if self.kind == JoinKind::Left {
            matched_left.set_len(left_count as u64)?;
        }

        let chunk_budget = (self.budget / 2).max(1);
        let mut right_reader = SpillFrameReader::open(right_path)?;
        let mut saw_right = false;
        loop {
            let mut chunk = Vec::new();
            let mut bytes = 0usize;
            while let Some(record) = right_reader.next_record()? {
                saw_right = true;
                bytes = bytes.saturating_add(record_heap_bytes(&record));
                chunk.push(record);
                if bytes >= chunk_budget {
                    break;
                }
            }
            if chunk.is_empty() {
                break;
            }
            self.db.record_query_buffer(bytes);
            let mut table_map: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
            for (index, record) in chunk.iter().enumerate() {
                if let Some(key) = record.get(self.new_col).and_then(join_key) {
                    table_map.entry(key).or_default().push(index);
                }
            }
            let mut matched_right = vec![false; chunk.len()];
            let mut left_reader = SpillFrameReader::open(left_path)?;
            let mut ordinal = 0u64;
            while let Some(row) = left_reader.next_exec_row()? {
                // A skewed key can make a join's output quadratic: honour the
                // statement deadline and cancellation while probing.
                crate::query_control::check_current()?;
                let key = join_key(&col_value(&row, self.existing.0, &self.existing.1));
                if let Some(indices) = key.as_ref().and_then(|key| table_map.get(key)) {
                    if self.kind == JoinKind::Left {
                        matched_left.write_all_at(&[1], ordinal)?;
                    }
                    for &index in indices {
                        matched_right[index] = true;
                        self.out.push(widen_join_row(
                            &row,
                            self.new_ti,
                            Some(chunk[index].clone()),
                        ))?;
                    }
                }
                ordinal += 1;
            }
            if self.kind == JoinKind::Right {
                for (index, record) in chunk.into_iter().enumerate() {
                    if !matched_right[index] {
                        self.out.push(unmatched_right_row(self.new_ti, record))?;
                    }
                }
            }
        }

        if self.kind == JoinKind::Left {
            let mut left_reader = SpillFrameReader::open(left_path)?;
            let mut ordinal = 0u64;
            let mut matched = [0u8; 1];
            while let Some(row) = left_reader.next_exec_row()? {
                // A skewed key can make a join's output quadratic: honour the
                // statement deadline and cancellation while probing.
                crate::query_control::check_current()?;
                matched_left.read_exact_at(&mut matched, ordinal)?;
                if matched[0] == 0 {
                    self.out.push(widen_join_row(&row, self.new_ti, None))?;
                }
                ordinal += 1;
            }
        } else if self.kind == JoinKind::Right && !saw_right {
            // No right rows means there is nothing for a RIGHT JOIN to retain.
        }
        Ok(())
    }
}

fn grace_partition(key: Option<&[u8]>, seed: u64) -> usize {
    let mut hash = 0xcbf2_9ce4_8422_2325u64 ^ seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for &byte in key.unwrap_or(&[0xff]) {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    (hash as usize) & (GRACE_JOIN_PARTITIONS - 1)
}

fn count_spill_rows(path: &PathBuf) -> Result<usize> {
    let mut reader = SpillFrameReader::open(path)?;
    let mut count = 0usize;
    while reader.next_frame()?.is_some() {
        count += 1;
    }
    Ok(count)
}

fn widen_join_row(row: &ExecRow, new_ti: usize, added: Option<Record>) -> ExecRow {
    let mut widened = row.clone();
    widened.resize(new_ti, None);
    widened.push(added);
    widened
}

fn unmatched_right_row(new_ti: usize, record: Record) -> ExecRow {
    let mut row = vec![None; new_ti];
    row.push(Some(record));
    row
}

#[allow(clippy::too_many_arguments)]
fn exec_join(
    db: &Db,
    left_rows: Vec<ExecRow>,
    new_table: &TableCtx,
    new_ti: usize,
    existing: (usize, String),
    new_col: &str,
    kind: JoinKind,
    pushdown: &[RExpr],
) -> Result<Vec<ExecRow>> {
    let mut out = JoinOutput::new(db);

    let use_index_loop = join_uses_index_loop(kind, new_table, new_col);

    if use_index_loop {
        for row in &left_rows {
            crate::query_control::check_current()?;
            let key = col_value(row, existing.0, &existing.1);
            let matches: Vec<Record> = if key.is_null() {
                Vec::new()
            } else if new_col == ID_COLUMN && new_table.schema.has_implicit_id() {
                match &key {
                    Value::Text(id) => db
                        .get_unbudgeted(&new_table.schema.name, id)?
                        .into_iter()
                        .collect(),
                    _ => Vec::new(),
                }
            } else {
                let ty = new_table.schema.column(new_col).expect("resolved").ty;
                match coerce_for_lookup(&key, ty) {
                    Some(k) => db
                        .find_eq_unbudgeted(&new_table.schema.name, new_col, &k)?
                        .into_iter()
                        .map(|(_, r)| r)
                        .collect(),
                    None => Vec::new(),
                }
            };
            let mut emitted = false;
            for m in matches {
                let candidate = single_row(new_ti, m);
                if eval_all(&candidate, pushdown)? {
                    out.push(widen_join_row(
                        row,
                        new_ti,
                        candidate.into_iter().nth(new_ti).flatten(),
                    ))?;
                    emitted = true;
                }
            }
            if !emitted && kind == JoinKind::Left {
                out.push(widen_join_row(row, new_ti, None))?;
            }
        }
        return Ok(out.rows);
    }

    GraceHashJoin::new(db, new_ti, existing, new_col, kind).execute(left_rows, new_table, pushdown)
}

// --- INSERT / UPDATE / DELETE ---------------------------------------------------------

fn exec_insert(
    db: &Db,
    table: &str,
    columns: &[String],
    rows: &[Vec<Literal>],
    returning: &[String],
    statement_timestamp: i64,
    ignore_unique: bool,
) -> Result<QueryOutput> {
    if ignore_unique {
        return exec_insert_ignore_unique(db, table, columns, rows, returning, statement_timestamp);
    }
    let mut txn = db.begin();
    let output = exec_insert_txn(
        &mut txn,
        table,
        columns,
        rows,
        returning,
        statement_timestamp,
    )?;
    txn.commit()?;
    Ok(output)
}

fn exec_insert_ignore_unique(
    db: &Db,
    table: &str,
    columns: &[String],
    rows: &[Vec<Literal>],
    returning: &[String],
    statement_timestamp: i64,
) -> Result<QueryOutput> {
    let deadline = Instant::now() + WRITE_RETRY_BUDGET;
    let mut attempt = 0;
    loop {
        let mut txn = db.begin();
        let result = exec_insert_txn_with_conflicts(
            &mut txn,
            table,
            columns,
            rows,
            returning,
            statement_timestamp,
            true,
        )
        .and_then(|output| txn.commit().map(|_| output));
        match result {
            Err(Error::Conflict(_) | Error::UniqueViolation { .. } | Error::DuplicateId { .. })
                if Instant::now() < deadline =>
            {
                backoff_before_retry(attempt);
                attempt += 1;
            }
            result => return result,
        }
    }
}

fn exec_insert_txn(
    txn: &mut Txn,
    table: &str,
    columns: &[String],
    rows: &[Vec<Literal>],
    returning: &[String],
    statement_timestamp: i64,
) -> Result<QueryOutput> {
    exec_insert_txn_with_conflicts(
        txn,
        table,
        columns,
        rows,
        returning,
        statement_timestamp,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn exec_insert_txn_with_conflicts(
    txn: &mut Txn,
    table: &str,
    columns: &[String],
    rows: &[Vec<Literal>],
    returning: &[String],
    statement_timestamp: i64,
    ignore_unique: bool,
) -> Result<QueryOutput> {
    let mut accepted_keys = HashSet::new();
    let schema = txn.table_schema(table)?;
    let inferred_columns;
    let columns = if columns.is_empty() {
        inferred_columns = schema
            .columns
            .iter()
            .filter(|column| !column.identity)
            .map(|column| column.name.clone())
            .collect::<Vec<_>>();
        inferred_columns.as_slice()
    } else {
        columns
    };
    for (i, c) in columns.iter().enumerate() {
        if !has_col(&schema, c) {
            return Err(Error::Sql(format!(
                "unknown column '{c}' in table '{table}'"
            )));
        }
        if columns[..i].iter().any(|prev| prev == c) {
            return Err(Error::Sql(format!("column '{c}' listed twice")));
        }
    }
    let returning_columns = if returning.len() == 1 && returning[0] == "*" {
        implicit_id_and_declared_columns(&schema)
    } else {
        returning.to_vec()
    };
    for column in &returning_columns {
        if !has_col(&schema, column) {
            return Err(Error::Sql(format!(
                "unknown RETURNING column '{column}' in table '{table}'"
            )));
        }
    }
    let mut ids = Vec::with_capacity(rows.len());
    let mut returned_rows = Vec::with_capacity(rows.len());
    let identity_column = schema
        .columns
        .iter()
        .find(|column| column.identity)
        .map(|column| column.name.clone());
    let mut identity_values = Vec::with_capacity(rows.len());
    for lits in rows {
        if lits.len() != columns.len() {
            return Err(Error::Sql(format!(
                "row has {} values but table '{table}' has {} declared columns",
                lits.len(),
                columns.len()
            )));
        }
        let mut rec = Record::new();
        for (c, lit) in columns.iter().zip(lits) {
            let v = if c == ID_COLUMN && schema.has_implicit_id() {
                match lit {
                    Literal::Str(s) => Value::Text(s.clone()),
                    Literal::Bound(Value::Text(s)) => Value::Text(s.clone()),
                    _ => return Err(Error::Sql("id must be a text value".into())),
                }
            } else {
                let ty = schema.column(c).expect("checked").ty;
                literal_to_value(lit, ty, c)?
            };
            rec.insert(c.clone(), v);
        }
        for column in &schema.columns {
            if column.default_current_timestamp && !rec.contains_key(&column.name) {
                rec.insert(column.name.clone(), Value::Timestamp(statement_timestamp));
            }
        }
        let id = if ignore_unique {
            let Some(id) = txn.insert_if_unique(table, rec, &mut accepted_keys)? else {
                continue;
            };
            id
        } else {
            txn.insert(table, rec)?
        };
        if !returning_columns.is_empty() || identity_column.is_some() {
            let inserted = txn
                .get(table, &id)?
                .expect("a staged insert is visible to its transaction");
            if let Some(identity_column) = &identity_column {
                let Value::Int64(value) = inserted[identity_column] else {
                    unreachable!("identity normalization always writes an int")
                };
                identity_values.push(value);
            }
            if !returning_columns.is_empty() {
                returned_rows.push(
                    returning_columns
                        .iter()
                        .map(|column| inserted[column].clone())
                        .collect(),
                );
            }
        }
        ids.push(id);
    }
    if returning_columns.is_empty() {
        match identity_column {
            Some(column) => Ok(QueryOutput::InsertedIdentity {
                ids,
                column,
                values: identity_values,
            }),
            None => Ok(QueryOutput::Inserted { ids }),
        }
    } else {
        Ok(QueryOutput::Rows {
            columns: returning_columns,
            rows: returned_rows,
        })
    }
}

fn exec_update(
    db: &Db,
    table: &str,
    sets: &[(String, SetValue)],
    where_clause: Option<&Expr>,
    // Matching rows are no longer retained: the transaction budgets the
    // writes it stages.
    _reservation: &mut GrowingReservation<'_>,
) -> Result<QueryOutput> {
    let schema = db
        .table_schema(table)
        .ok_or_else(|| Error::TableNotFound(table.into()))?;
    for (col, value) in sets {
        if col == ID_COLUMN && schema.has_implicit_id() {
            return Err(Error::Sql("the primary key cannot be updated".into()));
        }
        let target = schema
            .column(col)
            .ok_or_else(|| Error::Sql(format!("unknown column '{col}' in table '{table}'")))?;
        if target.identity {
            return Err(Error::InvalidArgument(format!(
                "identity column '{}' cannot be updated",
                target.name
            )));
        }
        match value {
            SetValue::Literal(literal) => {
                literal_to_value(literal, target.ty, col)?;
            }
            SetValue::Arithmetic {
                column,
                op: _,
                right,
            } => {
                if column != col {
                    return Err(Error::Sql(format!(
                        "SET arithmetic must update a column from itself: use {col} = {col} <op> value"
                    )));
                }
                if !matches!(target.ty, ColumnType::Int64 | ColumnType::Float64) {
                    return Err(Error::Sql(format!(
                        "arithmetic requires a numeric column; '{col}' is {}",
                        target.ty
                    )));
                }
                literal_to_value(right, target.ty, col)?;
            }
        }
    }
    let tables = [TableCtx {
        schema,
        label: table.to_owned(),
    }];
    let conjuncts = resolve_where(&tables, where_clause)?;
    let delta = DeltaUpdate::plan(&tables[0].schema, sets, &conjuncts)?;

    let deadline = Instant::now() + WRITE_RETRY_BUDGET;
    let mut attempt = 0u32;
    loop {
        // The snapshot must predate the read: a commit landing between a read
        // and `begin()` sits inside the snapshot, so the write-write check at
        // commit cannot see it and the patch built from the stale row would
        // silently overwrite it. Reading after `begin()` can only surface rows
        // NEWER than the snapshot, which the version check turns into a
        // Conflict and a retry — never into a lost update.
        let mut txn = db.begin();
        let mut count = 0u64;
        visit_rows_to_write(db, &tables[0], &conjuncts, |id, rec| {
            let id = id.as_str();
            let mut patch = Record::new();
            for (column, set) in sets {
                let target = tables[0].schema.column(column).expect("validated above");
                let value = match set {
                    SetValue::Literal(literal) => literal_to_value(literal, target.ty, column)?,
                    SetValue::Arithmetic { op, right, .. } => {
                        let left = rec.get(column).ok_or_else(|| {
                            Error::Corrupt(format!("record is missing declared column '{column}'"))
                        })?;
                        let right = literal_to_value(right, target.ty, column)?;
                        arithmetic_value(left, &right, *op, column)?
                    }
                };
                patch.insert(column.clone(), value);
            }
            let updated = match &delta {
                Some(delta) => txn.update_with_rebase(table, id, patch, delta.step()),
                None => txn.update(table, id, patch),
            };
            match updated {
                Ok(()) => count += 1,
                Err(Error::RecordNotFound { .. }) => {} // deleted concurrently
                Err(e) => return Err(e),
            }
            Ok(())
        })?;
        match txn.commit() {
            Ok(_) => return Ok(QueryOutput::Affected(count)),
            Err(Error::Conflict(m)) => {
                if Instant::now() >= deadline {
                    return Err(Error::Conflict(m));
                }
                backoff_before_retry(attempt);
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

fn arithmetic_value(left: &Value, right: &Value, op: ArithmeticOp, column: &str) -> Result<Value> {
    if left.is_null() || right.is_null() {
        return Ok(Value::Null);
    }
    match (left, right) {
        (Value::Int64(left), Value::Int64(right)) => {
            let value = match op {
                ArithmeticOp::Add => left.checked_add(*right),
                ArithmeticOp::Subtract => left.checked_sub(*right),
                ArithmeticOp::Multiply => left.checked_mul(*right),
                ArithmeticOp::Divide if *right == 0 => {
                    return Err(Error::Sql(format!(
                        "division by zero while updating '{column}'"
                    )))
                }
                ArithmeticOp::Divide => left.checked_div(*right),
            }
            .ok_or_else(|| Error::Sql(format!("int64 overflow while updating '{column}'")))?;
            Ok(Value::Int64(value))
        }
        (Value::Float64(left), Value::Float64(right)) => {
            if matches!(op, ArithmeticOp::Divide) && *right == 0.0 {
                return Err(Error::Sql(format!(
                    "division by zero while updating '{column}'"
                )));
            }
            let value = match op {
                ArithmeticOp::Add => left + right,
                ArithmeticOp::Subtract => left - right,
                ArithmeticOp::Multiply => left * right,
                ArithmeticOp::Divide => left / right,
            };
            if !value.is_finite() {
                return Err(Error::Sql(format!(
                    "float64 overflow while updating '{column}'"
                )));
            }
            Ok(Value::Float64(value))
        }
        _ => Err(Error::Sql(format!(
            "arithmetic requires matching numeric values for '{column}'"
        ))),
    }
}

fn validate_txn_sets(schema: &TableSchema, table: &str, sets: &[(String, SetValue)]) -> Result<()> {
    for (column, set) in sets {
        if column == ID_COLUMN && schema.has_implicit_id() {
            return Err(Error::Sql("the primary key cannot be updated".into()));
        }
        let target = schema
            .column(column)
            .ok_or_else(|| Error::Sql(format!("unknown column '{column}' in table '{table}'")))?;
        if target.identity {
            return Err(Error::InvalidArgument(format!(
                "identity column '{}' cannot be updated",
                target.name
            )));
        }
        match set {
            SetValue::Literal(literal) => {
                literal_to_value(literal, target.ty, column)?;
            }
            SetValue::Arithmetic {
                column: source,
                right,
                ..
            } => {
                if source != column {
                    return Err(Error::Sql(format!(
                        "SET arithmetic must update a column from itself: use {column} = {column} <op> value"
                    )));
                }
                if !matches!(target.ty, ColumnType::Int64 | ColumnType::Float64) {
                    return Err(Error::Sql(format!(
                        "arithmetic requires a numeric column; '{column}' is {}",
                        target.ty
                    )));
                }
                literal_to_value(right, target.ty, column)?;
            }
        }
    }
    Ok(())
}

/// Rows of one table as the transaction sees them, narrowed by the same
/// access path the autocommit executor would choose (physical id, indexed
/// equality, or scan); every conjunct is re-checked afterwards.
/// The rows of one table matching `conjuncts`, through the transaction.
/// `observe` says whether they are handed back to the caller, which stops a
/// later delta update of them from being replayed at commit (`ObservedRows`).
fn fetch_table_txn(
    txn: &Txn,
    ctx: &TableCtx,
    conjuncts: &[RExpr],
    observe: bool,
) -> Result<Vec<(String, Record)>> {
    let table = ctx.schema.name.as_str();
    let rows: Vec<(String, Record)> = match table_driver(ctx, 0, conjuncts) {
        TableDriver::Empty => Vec::new(),
        TableDriver::Id(id) => txn
            .get_unobserved(table, &id)?
            .into_iter()
            .map(|record| (id.clone(), record))
            .collect(),
        TableDriver::IdSet(ids) => {
            let mut rows = Vec::with_capacity(ids.len());
            for id in ids {
                if let Some(record) = txn.get_unobserved(table, &id)? {
                    rows.push((id, record));
                }
            }
            rows
        }
        TableDriver::Equality(column, key) => match txn.find_eq_unobserved(table, &column, &key)? {
            Some(rows) => rows,
            None => txn.scan_unobserved(table)?,
        },
        // Only `open_driver` makes candidates, and it reads committed state.
        TableDriver::Candidates { .. } | TableDriver::Scan => txn.scan_unobserved(table)?,
    };
    let mut out = Vec::with_capacity(rows.len());
    for (id, record) in rows {
        let row: ExecRow = vec![Some(record)];
        if eval_all(&row, conjuncts)? {
            out.push((id, take_single(row, 0)));
        }
    }
    if observe {
        txn.observe_rows(table, out.iter().map(|(id, _)| id.as_str()));
    }
    Ok(out)
}

/// An UPDATE whose every SET adds to or subtracts from its own numeric
/// column (`stock = stock - ?`), kept to be re-run at commit over a newer
/// committed version of a row it changed (`RebaseStep`). Such a change is
/// commutative, which is what lets it land after a concurrent one.
struct DeltaUpdate {
    sets: Vec<(String, ArithmeticOp, Value)>,
    conjuncts: Vec<RExpr>,
    implicit_id: bool,
}

impl DeltaUpdate {
    /// `Some` when every SET is `col = col + v` or `col = col - v`.
    fn plan(
        schema: &TableSchema,
        sets: &[(String, SetValue)],
        conjuncts: &[RExpr],
    ) -> Result<Option<Arc<Self>>> {
        let mut delta = Vec::with_capacity(sets.len());
        for (column, set) in sets {
            let SetValue::Arithmetic {
                op: op @ (ArithmeticOp::Add | ArithmeticOp::Subtract),
                right,
                ..
            } = set
            else {
                return Ok(None);
            };
            let target = schema.column(column).expect("validated by the caller");
            delta.push((
                column.clone(),
                *op,
                literal_to_value(right, target.ty, column)?,
            ));
        }
        Ok(Some(Arc::new(Self {
            sets: delta,
            conjuncts: conjuncts.to_vec(),
            implicit_id: schema.has_implicit_id(),
        })))
    }

    /// The statement re-run on `record`, the latest committed version of row
    /// `id`: `None` when its WHERE no longer holds there.
    fn apply(&self, id: &str, record: &Record) -> Result<Option<Record>> {
        let mut candidate = record.clone();
        if self.implicit_id {
            candidate.insert(ID_COLUMN, Value::Text(id.to_owned()));
        }
        if !eval_all(&vec![Some(candidate)], &self.conjuncts)? {
            return Ok(None);
        }
        let mut next = record.clone();
        for (column, op, right) in &self.sets {
            let left = record.get(column).ok_or_else(|| {
                Error::Corrupt(format!("record is missing declared column '{column}'"))
            })?;
            let value = arithmetic_value(left, right, *op, column)?;
            next.insert(column.clone(), value);
        }
        Ok(Some(next))
    }

    fn step(self: &Arc<Self>) -> RebaseStep {
        let plan = self.clone();
        Arc::new(move |id: &str, record: &Record| plan.apply(id, record))
    }
}

fn exec_update_txn(
    txn: &mut Txn,
    table: &str,
    sets: &[(String, SetValue)],
    where_clause: Option<&Expr>,
) -> Result<QueryOutput> {
    let schema = txn.table_schema(table)?;
    validate_txn_sets(&schema, table, sets)?;
    let tables = [TableCtx {
        schema,
        label: table.to_owned(),
    }];
    let predicates = resolve_where(&tables, where_clause)?;
    let delta = DeltaUpdate::plan(&tables[0].schema, sets, &predicates)?;
    // The physical row key travels with the tuple: with a declared `id`
    // column (`id int AUTO_INCREMENT PRIMARY KEY`) `record["id"]` is the SQL
    // value, not the ULID.
    let matching = fetch_table_txn(txn, &tables[0], &predicates, false)?;
    let mut affected = 0u64;
    for (id, record) in matching {
        let id = &id;
        let mut patch = Record::new();
        for (column, set) in sets {
            let target = tables[0].schema.column(column).expect("validated above");
            let value = match set {
                SetValue::Literal(literal) => literal_to_value(literal, target.ty, column)?,
                SetValue::Arithmetic { op, right, .. } => arithmetic_value(
                    record.get(column).ok_or_else(|| {
                        Error::Corrupt(format!("record is missing declared column '{column}'"))
                    })?,
                    &literal_to_value(right, target.ty, column)?,
                    *op,
                    column,
                )?,
            };
            patch.insert(column.clone(), value);
        }
        match &delta {
            Some(delta) => txn.update_with_rebase(table, id, patch, delta.step())?,
            None => txn.update(table, id, patch)?,
        }
        affected += 1;
    }
    Ok(QueryOutput::Affected(affected))
}

fn exec_delete_txn(txn: &mut Txn, table: &str, where_clause: Option<&Expr>) -> Result<QueryOutput> {
    let schema = txn.table_schema(table)?;
    let tables = [TableCtx {
        schema,
        label: table.to_owned(),
    }];
    let predicates = resolve_where(&tables, where_clause)?;
    let ids: Vec<String> = fetch_table_txn(txn, &tables[0], &predicates, true)?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let mut affected = 0u64;
    for id in ids {
        if txn.delete(table, &id)? {
            affected += 1;
        }
    }
    Ok(QueryOutput::Affected(affected))
}

fn exec_select_txn(txn: &mut Txn, statement: &SelectStmt) -> Result<QueryOutput> {
    if !statement.joins.is_empty()
        || !statement.group_by.is_empty()
        || statement.having.is_some()
        || statement
            .projection
            .iter()
            .any(|item| matches!(item, SelectItem::Aggregate { .. }))
    {
        return Err(Error::Sql(
            "transactional SELECT currently supports one table without aggregates".into(),
        ));
    }
    let schema = txn.table_schema(&statement.from.name)?;
    let tables = [TableCtx {
        schema: schema.clone(),
        label: statement
            .from
            .alias
            .clone()
            .unwrap_or_else(|| statement.from.name.clone()),
    }];
    let predicates = resolve_where(&tables, statement.where_clause.as_ref())?;
    let mut records: Vec<Record> = fetch_table_txn(txn, &tables[0], &predicates, true)?
        .into_iter()
        .map(|(_, record)| record)
        .collect();
    let order: Vec<_> = statement
        .order_by
        .iter()
        .map(|key| {
            let (table_index, column) = resolve_col(&tables, &key.column)?;
            debug_assert_eq!(table_index, 0);
            Ok((column, key.desc, key.collation))
        })
        .collect::<Result<_>>()?;
    records.sort_by(|left, right| {
        for (column, desc, collation) in &order {
            let ordering = sort_cmp(
                left.get(column).unwrap_or(&Value::Null),
                right.get(column).unwrap_or(&Value::Null),
                *collation,
            );
            if ordering != Ordering::Equal {
                return if *desc { ordering.reverse() } else { ordering };
            }
        }
        Ordering::Equal
    });

    let mut columns = Vec::new();
    let mut projection = Vec::new();
    for item in &statement.projection {
        match item {
            SelectItem::Star => {
                if schema.has_implicit_id() {
                    columns.push(ID_COLUMN.into());
                    projection.push(ID_COLUMN.to_owned());
                }
                for column in &schema.columns {
                    columns.push(column.name.clone());
                    projection.push(column.name.clone());
                }
            }
            SelectItem::Column { col, alias } => {
                resolve_col(&tables, col)?;
                columns.push(alias.clone().unwrap_or_else(|| col.column.clone()));
                projection.push(col.column.clone());
            }
            SelectItem::DateTrunc { .. } | SelectItem::Aggregate { .. } => {
                unreachable!("rejected above")
            }
        }
    }
    let offset = limit_to_usize(statement.offset.as_ref()).unwrap_or(0);
    let limit = limit_to_usize(statement.limit.as_ref()).unwrap_or(usize::MAX);
    let rows = records
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|record| {
            projection
                .iter()
                .map(|column| record.get(column).cloned().unwrap_or(Value::Null))
                .collect()
        })
        .collect();
    Ok(QueryOutput::Rows { columns, rows })
}

fn exec_delete(
    db: &Db,
    table: &str,
    where_clause: Option<&Expr>,
    // Matching rows are no longer retained: the transaction budgets the
    // writes it stages.
    _reservation: &mut GrowingReservation<'_>,
) -> Result<QueryOutput> {
    let schema = db
        .table_schema(table)
        .ok_or_else(|| Error::TableNotFound(table.into()))?;
    let tables = [TableCtx {
        schema,
        label: table.to_owned(),
    }];
    let conjuncts = resolve_where(&tables, where_clause)?;

    let deadline = Instant::now() + WRITE_RETRY_BUDGET;
    let mut attempt = 0u32;
    loop {
        // Same ordering invariant as exec_update: the snapshot must predate
        // the read, or a row edited out of the WHERE clause between the read
        // and `begin()` is deleted anyway with no conflict raised.
        let mut txn = db.begin();
        let mut count = 0u64;
        visit_rows_to_write(db, &tables[0], &conjuncts, |id, _record| {
            if txn.delete(table, &id)? {
                count += 1;
            }
            Ok(())
        })?;
        match txn.commit() {
            Ok(_) => return Ok(QueryOutput::Affected(count)),
            Err(Error::Conflict(m)) => {
                if Instant::now() >= deadline {
                    return Err(Error::Conflict(m));
                }
                backoff_before_retry(attempt);
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

fn resolve_where(tables: &[TableCtx], where_clause: Option<&Expr>) -> Result<Vec<RExpr>> {
    let mut conjuncts = Vec::new();
    if let Some(w) = where_clause {
        let resolved = resolve_expr(tables, w)?;
        collect_conjuncts(resolved, &mut conjuncts);
    }
    Ok(conjuncts)
}
