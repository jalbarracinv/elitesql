# Changelog

## 0.2.0-beta.14 (`0.2.0b14` on PyPI) — 2027-01-01

The Linux server returns the memory it is not using. No client change is
needed, results are the same, and so is the file format.

- The Linux executable uses jemalloc, and the server keeps what writes leave
  behind in an arena apart from what reads allocate and free. On 2 CPUs, with 6
  readers and 2 writers over a 566 MB database, it settles at 123 MB instead of
  491 MB (glibc with two arenas), and reads go from about 75 to 125 per second.
  With 16 clients on 7 CPUs asking for 100 rows each, reads are 3 to 9% slower
  than with uncapped glibc and it holds about 30 MB more. `MALLOC_ARENA_MAX` no longer has any effect.
- A backup can leave the text and vector indexes out of the copy:
  `"search_indexes": false` in the `backup` request, `search_indexes=False` in
  `SidecarClient.backup`, `Db::backup_with` in Rust. `restore` has always built
  them again. On the same database, under load, 16 seconds instead of 70.
- `check` no longer loads the text and vector indexes, which it never compared.

## 0.2.0-beta.13 (`0.2.0b13` on PyPI) — 2026-12-31

`IN` lists on an indexed column read only the rows they name. No client change
is needed, results are the same, and so is the file format.

- SQL: `col IN (...)` on an indexed `int`, `text`, `bool`, `timestamp`, `date`
  or `time` column uses the index when the listed values reach at most a
  quarter of the table, in SELECT, joins, UPDATE and DELETE outside an explicit
  transaction. Until now only `id IN (...)` did; any other list read the whole
  table. With several lists, a range or an equality, the one that reaches
  fewer rows is used.
- A long list that is still checked row by row is searched instead of compared
  value by value, in SELECT.
- `EXPLAIN` prints it as `INDEX LOOKUPS t.col IN (N values)  (M candidate rows)`.

## 0.2.0-beta.12 (`0.2.0b12` on PyPI) — 2026-12-28

Cheaper whole-table reads. No client change is needed, results are the same,
and so is the file format.

- A query that reads a table without an `AUTO_INCREMENT` key no longer copies
  every column name per row to add the implicit `id`, and an aggregate that
  does not name `id` does not build it.
- An aggregate filtered by equality on a column without an index streams the
  table like any other scan, instead of going through batches of ids.
- Dates and times written as text in a filter are read once per statement, not
  once per row.
- Together, a count with a few filters over a table of 30,000 rows takes about
  60% of the time it took.

## 0.2.0-beta.11 (`0.2.0b11` on PyPI) — 2026-12-28

Ranges on an indexed column read only the rows they reach. No client change is
needed, and the file format is the same.

- SQL: `>`, `>=`, `<` and `<=` on an indexed `int`, `timestamp`, `date` or
  `time` column use the index when the range covers at most a quarter of the
  table, in SELECT, joins, UPDATE and DELETE outside an explicit transaction.
  Counting 0.3% of 40,000 rows goes from 5 ms to 0.1 ms. Wider ranges read the
  whole table as before.
- `EXPLAIN` prints it as `INDEX RANGE t.col  (N candidate rows)`.
- The manual said ranges already used indexes; they did not until now.

## 0.2.0-beta.10 (`0.2.0b10` on PyPI) — 2026-12-27

Group by month, week, day or hour inside a query. No client change is needed,
and the file format is the same.

- SQL: `date_trunc('month', at, '-05:00')` in SELECT and GROUP BY, for
  `timestamp` and `date` columns. Units from `minute` to `year`; the optional
  fixed offset says where local days begin.
- SQL: GROUP BY accepts the alias of a SELECT column.
- A grouped query with ORDER BY on an alias no longer decodes every column of
  the table.

## 0.2.0-beta.9 (`0.2.0b9` on PyPI) — 2026-12-26

Faster updates of a row that changes often, and cheaper point reads. No client
change is needed, and results are the same.

- Updating the same row many times between checkpoints no longer gets slower
  with each update. Every update copied all the versions the row had since the
  last checkpoint; it now copies the newest sixteen at most.
- A read of the newest committed state no longer yields the thread 64 times
  before it is answered.
- C API (and the Python ctypes path, which uses it): query results are written
  straight to JSON text instead of through a JSON tree. The text is byte for
  byte the same.
- Python, ctypes path (`ELITESQL_USE_CTYPES=1`, or no native extension): less
  work per statement. The encoded SQL text is kept for repeated statements,
  and results without dates, blobs or vectors are returned as parsed.

## 0.2.0-beta.8 (`0.2.0b8` on PyPI) — 2026-12-25

Less memory held by the sidecar on Linux. No client change is needed.

- Sidecar: large results leave less memory resident on Linux. Rows are written
  straight to the response instead of through a JSON tree (the bytes on the
  wire are the same), and on a single-CPU machine `serve` caps glibc at two
  malloc arenas (an explicit `MALLOC_ARENA_MAX` wins).
- Sidecar: `stats` has a `memory` object with index, maintenance and vector
  memory, and what the allocator has in use and retains.

## 0.2.0-beta.7 (`0.2.0b7` on PyPI) — 2026-12-21

Token roles, and sidecar hardening against hostile clients. No client change
is needed, and existing tokens keep full access.

- Sidecar: `--write-token-file` and `--read-token-file` add tokens that may
  only read and write rows, or only read. Changing tables or indexes,
  maintenance and backups need the `--token-file` (or `ELITESQL_TOKEN`) one.
  A refused request gets the new code 23 (`PERMISSION_DENIED`) and runs
  nothing. TCP starts with any one of the three.
- Rust: `statement_kind(sql)` tells whether a statement reads, writes rows or
  changes the schema, without running it.

- Fixed: a JOIN could take all the memory of the machine. Its rows were
  collected with no bound and without looking at the deadline, so one `SELECT`
  over a key repeated on both sides stopped the process, embedded or served.
  A join whose intermediate rows exceed `total_memory_bytes` now fails with
  `MEMORY_LIMIT` (16), and the deadline is honoured inside it. **A very large
  join that used to succeed may need a larger `total_memory_bytes`** (sidecar:
  `--memory-mib`).
- Python and C: `EliteSQL(path, statement_timeout=seconds)` (also
  `AsyncEliteSQL`; `statement_timeout_ms` in the C options) interrupts a query
  or search that runs longer, with `QUERY_INTERRUPTED` (18). Off by default.
- `min_free_bytes` (Rust, Python and C; sidecar `--min-free-mib`): inserts and
  updates are refused with the new code 19 (`DISK_FULL`) while the disk has less
  than that free, instead of filling it until a failed WAL write fences the
  database. Reads, deletes and compaction keep working. By default 64 MiB are
  kept free, or 5% of a small disk; 0 disables it.
- `max_spill_bytes` (sidecar `--max-spill-mib`) caps the temporary files of all
  running queries, by default at half of the free disk; 0 disables it.
- Fixed the `serve` help: `--max-concurrent-statements` has no limit by default.
- Bulk changes over foreign keys are no longer quadratic, nor is
  `ON DELETE CASCADE`. They ran with the commit lock held, stopping every other
  writer. Deleting 3,000 parents with one child each, among 20,000: 15.2 s
  before, 0.03 s now.
- Sidecar: one `compact` or `backup` at a time (another gets code 22), an
  optional `--max-backups <n>`, and a bound on how many requests over 256 KiB
  are in memory at once; the others wait.
- Rust: `Error::DiskFull`, and `DbOptions` has two new fields. Code that matches
  every `Error` or builds `DbOptions` without `..Default::default()` needs them.
- Sidecar: `--max-statement-timeout <seconds>` caps what a client may ask for
  in `timeout_ms`. `query_in_txn` and the searches accept `timeout_ms` too.
- A statement waiting for one of the `--max-concurrent-statements` slots now
  gives up at its deadline.
- An interrupted cursor is closed. Asking it for more rows used to answer
  "done", as if they had all been delivered.
- Connections that have not authenticated no longer use the
  `--max-connections` places, and refusing one no longer stops the server from
  accepting others.
- A line sent before authenticating is limited to 4 KiB (more if the
  configured token needs it) instead of 8 MiB.
- A wrong token is answered after 250 ms and the third one closes the
  connection, even if it had authenticated. `stats` reports `auth_failures`, the log reports the peer, and
  the server warns at startup about a token shorter than 32 characters.
- A request line must be completed within 30 seconds of its first byte, plus
  one second per 16 KiB received. An unfinished line used to hold its
  connection, and its thread, indefinitely.

## 0.2.0-beta.6 (`0.2.0b6` on PyPI) — 2026-12-21

Vectors in binary over the sidecar.

- Sidecar: vectors in binary. `query`, `query_open`/`query_next`,
  `query_in_txn`, `txn_get`, `txn_insert`, `search_vector`, `search_text` and
  `search_hybrid` take `"vector_encoding": "f32" | "f16"`, and vector cells
  travel as `{"$t":"vector","f32":"<base64>"}` (exact) or `"f16"` (half the
  size; a vector beyond float16's range goes as f32) instead of a list of
  numbers. Pulling 9,150 embeddings of 256 dimensions through a streaming
  cursor into one numpy matrix: 0.58 s as lists, 0.07 s as f32, 0.06 s as f16.
  Python: `vector_encoding="f16"` on `SidecarClient.query`,
  `streaming_cursor` and the searches (and their `AsyncSidecarClient`
  versions) returns float32 `numpy` arrays (lists without numpy). The tagged
  binary forms are also accepted as input. Without the field nothing changes.
- Fixed: `SidecarClient.streaming_cursor` returned timestamps, dates,
  vectors and other tagged values undecoded (`{"$t": "timestamp", ...}`)
  instead of the Python values `query()` returns.

## 0.2.0-beta.5 (`0.2.0b5` on PyPI) — 2026-12-20

Online backups through the sidecar.

- Sidecar: online backups without stopping `elitesql serve`. Start it with
  `--backup-dir <dir>` and send `{"op":"backup","name":"...","verify"?:true}`
  (Python: `SidecarClient.backup(name)` and `AsyncSidecarClient.backup`).
  The server writes the same verified, snapshot-consistent copy as
  `EliteSQL.backup` into `<dir>/<name>`; clients name a backup, never a path,
  and the op is refused when the server has no `--backup-dir` or a
  transaction or cursor is open on the connection. Returns
  `{"path", "tables", "records", "verified", "warnings"}`.

## 0.2.0-beta.4 (`0.2.0b4` on PyPI) — 2026-12-20

Online backups from Python.

- Python: `EliteSQL.backup(dst, verify=True)` and `AsyncEliteSQL.backup`
  take an online, snapshot-consistent backup from the process that holds the
  database, so the application keeps reading and writing while it runs (only
  DDL waits). The copy is checked like `elitesql backup`; a failed check
  raises `CORRUPT`. Returns `{"tables", "records", "verified", "warnings"}`.
  C ABI: `elitesql_backup`.
- Fixed: every backup and repair left a `.<dst>.<ulid>.partial.elitesql-create-lock`
  file next to the destination; with scheduled backups they piled up. The
  per-destination `<dst>.elitesql-destination-lock` still persists on purpose.

## 0.2.0-beta.3 (`0.2.0b3` on PyPI) — 2026-12-19

Full-text search for Spanish, query operators, range filters and fragments.

- Text indexes take an analyzer: `create_text_index(table, column,
  language="es")` (Rust `Db::create_text_index_with` + `TextIndexOptions`)
  folds accents with the collation's table (`ñ` kept), drops Spanish stop
  words and applies Snowball Spanish stemming adapted to folded text, so
  `eleccion peru` finds `Elecciones en el Perú`. The default analyzer is
  unchanged. The analyzer is stored in the catalog (omitted for the default)
  and in each index file's format entry (`ESQLTID3 …`; default indexes keep
  `ESQLTID2`), and a file that disagrees with the catalog is rebuilt, never
  read with the wrong analyzer.
- Term positions for phrase queries: about +2 % index size and +2–4 % build
  time on a Spanish radio-transcript benchmark, so on by default for a
  language index (`positions=False` to leave them out) and off for a default
  index (`positions=True` to add them; `TextIndexOptions::for_analyzer`).
- Query syntax: `"phrase"`, `-word`, `-"phrase"`, `OR`; `match_all=True`
  gives `websearch_to_tsquery` semantics. A query without operators takes the
  previous path with identical scores.
- Range filters (`>=`, `>`, `<=`, `<`, `between`) in `search_text`,
  `search_hybrid` and `search_vector`: `filter={"at": {"between": (a, b)}}`;
  Rust `RangeFilter`, `TextSearchOptions::ranges`, `HybridQuery::ranges`,
  `VectorSearchOptions::ranges`.
- Highlighted fragments on request: `highlight=True` or options, returned as
  `snippet` (Rust `TextHit::snippet`, `HighlightOptions`).
- Python, Node and the sidecar/C ABI JSON protocol expose all of it.
- Fixed: `AsyncEliteSQL.search_hybrid` passed `filter` and `ef_search` in
  each other's place; `AsyncSidecarClient.search_text/search_vector/
  search_hybrid` returned the response wrapper instead of the hits, and its
  `search_hybrid` sent a request shape the sidecar does not accept. The
  ctypes and sidecar clients now encode datetimes and other typed values in
  `filter` (they were sent as raw JSON).
- Rust API: `HybridQuery`, `VectorSearchOptions` and `TextHit` gained fields;
  struct literals need the new fields or `..Default::default()`.

## 0.2.0-beta.2 (`0.2.0b2` on PyPI) — 2026-12-14

Stability and scalability work from the review of 2026-12-13
([plan](docs/plan-estabilidad-escalabilidad-2026-12-13.md)). Every change has
a regression test that fails without it.

Engine:
- Fixed a deadlock between a commit under index-memory pressure and the
  background checkpoint. Maintenance now always takes its exclusion before the
  commit mutex, and debug builds assert that order.
- A failed WAL sync now also stops commits that were already queued, and a
  failed sync of the previous WAL during a checkpoint fences writes.
- Blob GC no longer deletes a chunk when its reference lookup fails.
- A panic inside a commit, the commit coordinator or a maintenance worker no
  longer hangs other threads or poisons the state lock into cascading panics:
  writes are fenced (`Db::write_fence()`), callers get `CommitUnknown`, and
  workers keep running. The same holds for a panic while any engine lock is
  held (a DDL, an explicit checkpoint, the Fast/Balanced commit mutex, which
  never poisons on its own): writes are fenced naming the lock, and later
  calls get a clean error instead of panicking in turn. `Db::checkpoint()` never reports a checkpoint that did
  not happen. `MaintenanceStats` gains `checkpoint_failures`,
  `maintenance_panics` and `blob_gc_aborted`; `Db::last_maintenance_error()`
  returns the real cause.
- Long `AND`/`OR` chains no longer overflow the stack (15,000 terms aborted
  the process); statements are limited to 100,000 predicate terms.
- Recovery resumes in the reserved WAL successors after a torn tail (later
  checkpoints used to fail until a second reopen), and a writable open whose
  replay exceeds the index-delta pool consolidates instead of refusing.
  A torn WAL followed by one that holds commits now refuses to open
  (`Corrupt`) instead of silently dropping those commits; `elitesql repair`
  recovers both (see the manual's recovery section).
- Compaction checks free space first, removes its partial output on failure,
  is cancelled on close, keeps vector/BM25/equality indexes in place (searches
  keep working), and no longer rewrites large insert-only databases on segment
  count alone (`AutoCompactionOptions::max_segments_rewrite_bytes`). Stale
  temporary files are swept on open.
- Vector graphs are built as bounded runs: `CREATE VECTOR INDEX` and rebuilds
  no longer fail on tables larger than the maintenance pool.
- `UPDATE`/`DELETE` stream their rows instead of materializing the table;
  `id IN (...)` uses point lookups; joins, BM25 and filtered vector searches
  honour statement deadlines.

Sidecar:
- New `health` op and `writable`/`fenced` in `stats`; `--exit-on-fence`,
  `--idle-timeout`, `--txn-timeout`. A handler panic closes only its
  connection and counts in `handler_panics`; if it left the engine fenced,
  `--exit-on-fence` exits non-zero so a supervisor restarts the server
  (also when the fence comes from background work with no traffic).
  "Too many connections" has its own retry-safe code 22.
- An idle transaction is rolled back but the connection is kept; its next
  request gets code 21. No more spinning on `EMFILE`; the connection cap
  follows the descriptor limit; TCP uses `TCP_NODELAY` and keepalive.

Python:
- `AsyncSidecarClient` no longer deadlocks when it connects lazily or
  reconnects over TCP, and cancellation no longer desynchronizes the stream.
  Both sidecar clients reconnect after a lost connection outside a
  transaction or cursor (re-authenticating over TCP), and open their own
  connection after `fork()`. A connection the server closed while idle
  (`--idle-timeout`, a restart) is replaced before the next request is sent,
  so that request no longer fails as "maybe published".
- `AsyncEliteSQL(executor=...)`; a cancelled `transaction()` is rolled back.
- `EliteSQL.close()` closes for real with open snapshots or transactions;
  an embedded handle inherited through `fork()` refuses use in the child,
  and the child exits normally (it never closes the parent's engine).
- `health()` on `EliteSQL`, `AsyncEliteSQL`, `SidecarClient` and
  `AsyncSidecarClient` (C ABI: `elitesql_health`): whether the database still
  accepts writes and why not, for an application health endpoint.
- The ctypes loader refuses a `libelitesql` of another version
  (`ELITESQL_ALLOW_VERSION_MISMATCH=1` to override) and skips an older build
  of the same version that lacks newer entry points.
- A sidecar refusal ("too many connections", code 22) is reported as such
  even when the client's write fails because the server already closed.

Testing: fault injection (`fault-injection` feature, `ELITESQL_FAULT`), the
PyO3 extension in the acceptance gate (`ELITESQL_REQUIRE_NATIVE=1`), and a
nightly workflow with scale, crash, real-ENOSPC and heap gates.

## 0.2.0-beta.1 (`0.2.0b1` on PyPI) — 2026-12-01

First **Beta** release, focused on Python/AI applications in production.

- **Native PyO3 CPython extension (`crates/elitesql-py`, `abi3-py311`)**: eliminates
  `ctypes` + double-JSON serialization for embedded Python calls, releases the GIL
  on every engine operation, and accepts contiguous `float32` buffers (`numpy.ndarray`,
  `array('f')`, `memoryview`) directly via the CPython buffer protocol. Cuts embedded
  point reads from 5.29 µs to 1.50 µs, Mini-SaaS baseline weighted latency from
  72.84 µs to 57.14 µs (35.79 µs with compound index), and 768-dim vector search
  from 1.50 ms to 0.15 ms (9.7× faster). Automatic `ctypes` fallback preserved for
  Python 3.9/3.10.
- **Native `asyncio` clients (`AsyncEliteSQL`, `AsyncSidecarClient`)**: non-blocking
  embedded and Unix/TCP sidecar clients with transactions and async streaming cursors
  for FastAPI, Uvicorn, LangGraph, PydanticAI, and MCP servers.
- **All-in-one Python wheel**: bundles `_native.abi3.so`, `libelitesql`, and the
  `elitesql` CLI/sidecar binary (`elitesql serve` / `python -m elitesql serve`) so
  Python deployments require zero Rust toolchain.
- **Graceful `SIGTERM`/`SIGINT` shutdown in `elitesql serve`**: drains connections,
  unlinks the Unix socket, syncs the WAL, and consolidates derived indexes cleanly
  (~38.9 ms median shutdown; immediate `elitesql check` exits 0 with 0 warnings).
- **Incremental crash recovery for secondary and BM25 text indexes**: reuses valid
  immutable runs at or above `Manifest::last_compaction_version` and catches up only
  keys touched after the manifest generation (~1.76 ms reopen vs full rebuild).
- **Python/AI production benchmark suite (`examples/ai_benchmark/`)**: demonstrates
  4.6×–7.9× durable concurrent `asyncio` agent throughput and 6.5×–22.0× faster
  multi-tenant filtered vector/BM25/hybrid RAG over SQLite. See [benchmark.md](benchmark.md).

## 0.1.0 — 2026-09-26

EliteSQL remains an alpha release. APIs and the on-disk format may still change.

- Faster primary-key page lookup and eligible SQL reads that defer decoding
  projected records until filtering, ordering and pagination select the result.
- Improved commit batching and arithmetic delta updates under contention, with
  predicate and constraint revalidation and protection for previously read rows.
- Fixed duplicate reachability and improved sidecar connection handling and CI
  test stability.
- Updated GitHub Actions to Node.js 24 runtimes and the Node client CI to Node.js 24.
- Replaced the benchmark report with a fresh EliteSQL-versus-SQLite comparison,
  including the mini-SaaS simulator, and preserved the previous report as
  `old_benchmark.md`. Measurements identify their source revision and configuration.
- Revised the README and repaired Python, Rust and CLI examples.
- Aligned Rust crates, the Python package and the Node client at version 0.1.0.

Python wheels include the native engine for Linux x86_64/aarch64
(manylinux_2_28) and macOS arm64. Python 3.9+ and glibc 2.28+ are required on
the applicable platforms. Source builds require Rust 1.89+.

See [benchmark.md](benchmark.md) for measured performance and limitations.
