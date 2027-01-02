<p align="center">
  <img src="elitesql.webp" alt="EliteSQL logo" width="240">
</p>

# EliteSQL

> **Beta release `0.2.0-beta.14` (`0.2.0b14` on PyPI)** — Core engine, native PyO3 Python extension, `asyncio` clients, and bundled `elitesql` CLI/sidecar are ready for production evaluation. New in this beta: the Linux server returns the memory it is not using. Minor API refinements may still occur before 1.0.

> **A tiny operational database for AI-native apps.**
> Records, SQL, concurrent durable transactions, BM25, and native HNSW in one `pip install`.

EliteSQL is an **embedded** database engine (no enforced server, no daemon, no ceremonial tuning) written in Rust and built for **Python/AI** applications first: one `pip install elitesql` ships the native PyO3 extension (`abi3-py311`), a `ctypes` fallback, and the `elitesql` CLI/sidecar binary — no Rust toolchain required. A closed database is a self-contained directory you can copy and move. When several processes need it, or the app runs on another machine, the bundled `elitesql serve` binary [serves it](#multi-worker-and-remote-the-sidecar-mode) over a Unix socket or TCP with clean `SIGTERM` shutdown.

It does not compete with big db projects like PostgreSQL or MySQL: it competes against the complexity of operating this tower in a modern app:

```text
SQLite + vector DB + cache + sync layer + files + embeddings metadata
```

The [current benchmark](benchmark.md) compares EliteSQL with SQLite across Python/AI workloads (durable async agents + multi-tenant filtered hybrid RAG), durable concurrent transactions (up to **27×**), 10M-row point reads (up to **9.2×**), and isolated Python operations, including where SQLite is still faster.

The promise is opening one database directory and having records, JSON, blobs, indexes, BM25, HNSW vector search, snapshots, and `asyncio` concurrency inside:

```python
from elitesql import EliteSQL
db = EliteSQL("app.esql")
```

## Why EliteSQL

- **Durable concurrent writes without application batching.** In `safe` mode,
  independent transactions share WAL synchronization before acknowledgement.
  The [durable Mini-SaaS comparison](benchmark.md#durable-mini-saas) measured
  **24×/27×** SQLite's best tested throughput at 100/500 users (including a SQLite
  FIFO control), and the [async AI agent benchmark](benchmark.md#durable-concurrent-agent-state--trace-store)
  measured **4.6×–7.9×** higher durable throughput with 5×–8× lower p99 latency.
- **Native vectors & filtered hybrid RAG in one ACID transaction.** `vector(N)`,
  int8-quantized HNSW, BM25, and RRF (`search_hybrid`) live next to SQL tables —
  zero sync drift between metadata and embeddings. With zero-copy PyO3 `float32`
  buffers (`numpy.ndarray` / `array('f')`), [filtered hybrid RAG](benchmark.md#filtered-hybrid-rag-10000-docs-20-workspaces-768-dim-float32)
  runs **22× faster** (vector) and **9.5× faster** (hybrid RRF) than SQLite.
- **Full-text search that understands Spanish.** `create_text_index(...,
  language="es")` folds accents (keeping `ñ`), drops stop words and stems with
  Snowball, so `eleccion peru` finds *Elecciones en el Perú*. Queries take
  `"phrases"`, `-exclusions`, `OR` and `match_all` (`websearch_to_tsquery`
  semantics); filters take ranges (`{"started_at": {"between": (a, b)}}`); hits
  can carry a highlighted `snippet`. See the [manual](manual.md#full-text-search-bm25).
- **Fast native Python & `asyncio`.** The PyO3 extension releases the GIL on every
  call and eliminates JSON serialization overhead; `AsyncEliteSQL` and
  `AsyncSidecarClient` plug cleanly into FastAPI, Uvicorn, LangGraph, and MCP servers.
- **Concurrent transaction preparation.** SQLite permits one writer at a time. EliteSQL uses MVCC and optimistic validation: writers stage transactions in parallel, then coordinate publication at commit. Snapshots preserve stable reads while other transactions commit.
- **A bounded resource footprint.** SQL operators, scalar/text/vector indexes,
  recovery and maintenance share an explicit database-wide memory budget.
  Immutable index bases are paged through read-only `mmap`; large sorts,
  aggregates and unindexed joins spill instead of assuming that RAM scales with
  the database.
- **Fail-safe with fast deploys & crash recovery.** Checksummed WAL, atomic
  manifest with fallback (`manifest.prev`), clean `SIGTERM` shutdown in ~39 ms
  (0 warnings), and millisecond incremental crash catch-up for secondary and BM25 indexes.

## Current status

| Phase | Contents | Status |
|---|---|---|
| Phase 0 | Append-only prototype + benchmarks vs SQLite | Complete |
| Phase 1 | WAL, manifest, MVCC, transactions, indexes, crash recovery | Complete |
| Phase 2 | Minimal SQL dialect (see [manual.md](manual.md)) | Complete |
| Phase 2.5 | Aggregates (COUNT/SUM/AVG/MIN/MAX, GROUP BY, HAVING) and date/time types | Complete |
| Phase 3 | Vector type + ANN search (our own HNSW, persisted graph) | Complete |
| Phase 4 | C ABI (with snapshots), Python/Node bindings, CLI, repair, read-only, sidecar, docs | Complete |
| Phase 5 | BM25 full-text, hybrid search (RRF), int8 vectors, blob chunking | Complete |
| Cross-cutting | Database-wide memory governor, bounded SQL/index maintenance, typed SQL parameters | Complete |
| Beta 0.2.0 | Native PyO3 extension, `asyncio` clients, all-in-one wheel (extension + `libelitesql` + CLI), graceful `SIGTERM` shutdown, incremental index recovery | Complete |
| Beta 0.2.0-beta.3 | Spanish analyzer, phrase/exclusion/`OR` queries and positions, range filters, highlighted fragments | Complete |
| Beta 0.2.0-beta.4 | Online backup from Python and the C ABI (`db.backup`), no leftover lock files after backup/repair | Complete |
| Beta 0.2.0-beta.5 | Online backup through the sidecar (`--backup-dir`, `backup` op, `SidecarClient.backup`) | Complete |
| Beta 0.2.0-beta.6 | Binary vectors over the sidecar (`vector_encoding`), decoded rows from `SidecarClient.streaming_cursor` | Complete |
| Beta 0.2.0-beta.7 | Token roles, bounded joins, disk reserve, statement timeouts, sidecar hardening, linear cascades | Complete |
| Beta 0.2.0-beta.8 | Less resident memory in the sidecar after large results, memory breakdown in `stats` | Complete |
| Beta 0.2.0-beta.9 | Repeated updates of one row stay fast, cheaper point reads, less overhead on the Python ctypes path | Complete |
| Beta 0.2.0-beta.10 | `date_trunc` in SELECT and GROUP BY, GROUP BY by alias | Complete |
| Beta 0.2.0-beta.11 | Ranges on an indexed `int`, `timestamp`, `date` or `time` column use the index | Complete |
| Beta 0.2.0-beta.12 | Cheaper whole-table reads | Complete |
| Beta 0.2.0-beta.13 | `IN` lists use the index | Complete |
| Beta 0.2.0-beta.14 | The Linux server returns unused memory; lighter backups | Complete |

Verification covers Rust and doc tests (MVCC, recovery, sorted bulk loading, bounded-memory execution,
compaction, salvage, backup/restore, randomized model, SQL and parameter suites,
query plans, three-valued NULL logic, text collation, sidecar auth and transport
parity, vector recall, BM25/hybrid, blobs and read-only), crash injection with real
`kill -9` of live processes, corruption and SQL-parser fuzzing, plus Python
parameter, native-extension and `asyncio` tests and real Node sidecar roundtrips. Run `bash scripts/acceptance.sh`
for formatting, Clippy, the workspace suite, FFI, both clients and external sort
under a 128-descriptor limit. CI runs it on Linux with Rust 1.89 and 1.93.1; `scripts/release.sh` runs it on macOS before a release,
with Python 3.12 and Node.js 24 for the bindings.
The [implementation report](docs/implementacion-plan.md) records local evidence
and the [audit](docs/auditoria-y-plan-2026-09-10.md) explains the changes.
Onboarding docs in [docs/](docs/).
Details in [specs.md](specs.md) and [plan.md](plan.md).

For a sustained mixed SQL workload, run the concurrent stress test. It checks
every operation against an independent in-memory model, then checkpoints,
compacts, closes, performs an offline integrity check, reopens and compares
every surviving row:

```bash
# Quick harness check
cargo run --release -p elitesql-core --example stress -- --smoke

# Three-minute reference run (safe durability)
cargo run --release -p elitesql-core --example stress -- --duration 3m
```

The generated database is retained under `target/stress-runs/` for inspection.
See [stress-test.md](stress-test.md) for the workload and all options.

For an application-shaped load test, `examples/saas_simulation/` runs a mini
e-commerce SaaS (logins, catalogue, BM25 and vector search, persistent carts,
checkout with stock, reviews, dashboard) against the engine with 10 to 5 000
concurrent virtual users, verifying business invariants and integrity at every
level, and records the capacity and latency curves:

```bash
cargo build --locked --release -p elitesql-cli -p elitesql-ffi
python3 examples/saas_simulation/sweep.py --transport sidecar --levels 10,100,500,1000,2000,5000
```

The [2026-09-26 comparison](benchmark.md#mini-saas-application) uses 20,000
accounts, 5,000 products and fifteen operations shared by both engines;
recommendations are excluded because their vector/category implementations
answer different questions. Three repetitions at 10/100/500 users, with no
think time and 30 measured seconds per level, give EliteSQL 0.85×/1.24×/1.06×
SQLite's throughput. The 500-user ranges overlap. All runs completed with no
failed operations or read-your-writes violations, and passed business
invariants and offline integrity checks after reopening.

EliteSQL runs over a Unix-socket sidecar in this concurrent test; SQLite is
embedded in the generator processes. The isolated embedded-operation mix
still favors SQLite: remeasured on 2026-12-01 with the native PyO3 extension,
the weighted median cost is 42.19 µs for SQLite versus 57.14 µs for EliteSQL
(28.30 µs versus 35.79 µs with a compound index), down from 72.84 µs through
`ctypes`. These are local workload measurements, not a maximum-user capacity
claim.

With strict durability on both engines, the same service shows a much larger
advantage: 15,148/16,956 ops/s at 100/500 users versus SQLite's best tested
634/623 ops/s. SQLite uses WAL/FULL with macOS fullfsync; its FIFO control
includes connection-pool wait in user latency. See the
[central-advantage report](docs/central-advantage.md) for repeated measurements,
resource costs, crash checks and the limits of that claim.

See [examples/saas_simulation/README.md](examples/saas_simulation/README.md)
for simulator options and
[the current raw results](benchmark-results/sqlite-comparison-2026-09-26/README.md)
for commands, repetitions, resource logs and recovery checks. The command
above exercises the full simulator; the paired comparison is reproduced by
the runner in [Performance](#performance).

## Install for Python

Python 3.9 or newer; Linux (x86_64, aarch64, glibc 2.28+) and macOS (Apple
Silicon). The wheel contains the whole engine: no Rust, no compiler, no
separate library to install. It carries three artifacts:

- `_native.abi3.so`, the PyO3 extension, used on Python 3.11 and newer;
- `libelitesql`, the C ABI loaded through `ctypes` on Python 3.9/3.10, or on
  any version with `ELITESQL_USE_CTYPES=1`;
- `bin/elitesql`, the CLI and sidecar server, also reachable as
  `python -m elitesql`.

Both paths expose the same API. The extension skips the JSON round trip and
accepts `float32` buffers directly, so it is the faster of the two.

```bash
pip install elitesql
```

Published releases are available on [PyPI](https://pypi.org/project/elitesql/).
Wheels are also attached to
[GitHub Releases](https://github.com/jalbarracinv/elitesql/releases).
To use changes made after the published release, build from source below.

**From source** (Linux or macOS with the Rust toolchain, 1.89 or newer):

```bash
git clone https://github.com/jalbarracinv/elitesql.git
cd elitesql
pip install build wheel
bash bindings/python/build_wheel.sh          # builds the extension, libelitesql, the CLI and the wheel
pip install bindings/python/dist/elitesql-*.whl
```

For development inside the checkout, `pip install -e ./bindings/python` after
`cargo build --release -p elitesql-ffi` also works: the package finds the
library in `target/release` and, while no extension has been copied into the
package, runs through `ctypes`. A library elsewhere is reached with
`ELITESQL_LIB=/path/to/libelitesql.so` or `EliteSQL(path, lib_path=...)`.
`ELITESQL_LIB` only applies on the `ctypes` path; an explicit `lib_path`
selects that path even when the extension is present.

The PyO3 extension is a separate crate outside the workspace. To use it from
the checkout, build it and copy it into the package:

```bash
(cd crates/elitesql-py && PYO3_PYTHON=python3 cargo build --release)
# macOS; on Linux the source file is lib_native.so
cp crates/elitesql-py/target/release/lib_native.dylib bindings/python/elitesql/_native.abi3.so
```

## Quick start (Python)

```python
from elitesql import EliteSQL

with EliteSQL("app.esql") as db:                 # creates the directory if missing
    db.query("""
        CREATE TABLE users (
          id int AUTO_INCREMENT PRIMARY KEY,
          email varchar(255) NOT NULL,
          plan enum('free', 'pro') NOT NULL DEFAULT 'free',
          created_at timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP
        )
    """)
    db.query("CREATE UNIQUE INDEX ON users (email)")

    # Parameters are bound as typed values, never interpolated.
    result = db.query("INSERT INTO users (email) VALUES (%s)", ["ana@example.com"])
    ana_id = result["lastrowid"]                 # 1

    rows = db.query(
        "SELECT id, email, plan FROM users WHERE plan = %(plan)s ORDER BY id LIMIT %(n)s",
        {"plan": "free", "n": 10},
    )
    print(rows["columns"], rows["rows"])         # ['id', 'email', 'plan'] [[1, 'ana@example.com', 'free']]

    updated = db.query("UPDATE users SET plan = 'pro' WHERE id = %s", [ana_id])
    print(updated["affected"])                   # 1
```

`query()` returns `{"columns", "rows"}` for `SELECT`, `{"inserted": [...],
"lastrowid": ...}` for `INSERT`, `{"affected": n}` for `UPDATE`/`DELETE` and
`{"ok": True}` for DDL. Values come back as Python types: `int`, `float`, `str`,
`bytes`, `bool`, `None`, `datetime.date`/`time`/`datetime` (UTC), `dict`/`list`
for `json`, and `list[float]` for vectors.

The following Python examples continue with that database. Reopen it with
`db = EliteSQL("app.esql")` after the context manager exits, and call
`db.close()` when finished. The quick start creates its schema once; use a
fresh directory when repeating it.

### DB-API style cursors

```python
cur = db.cursor()
cur.execute("SELECT id, email FROM users WHERE id = ?", [ana_id])
print(cur.description[0][0])   # 'id'
print(cur.fetchone())          # [1, 'ana@example.com']

cur.execute("INSERT INTO users (email) VALUES (%s)", ["bo@example.com"])
print(cur.lastrowid)           # 2
cur.executemany("INSERT INTO users (email) VALUES (%s)", [["c@x.com"], ["d@x.com"]])
print(cur.rowcount)            # 2
```

### Transactions

Several operations become one atomic commit. Transactions stage writes in
parallel, then validate and publish at commit; a conflict raises `EliteSQLError` with code 9
(`CONFLICT_RETRY`) and the whole unit can be rerun.

```python
from elitesql import EliteSQLError

with db.transaction() as tx:                      # commits on success, rolls back on exception
    new = tx.insert("users", {"email": "eve@example.com"})
    tx.query("UPDATE users SET plan = 'pro' WHERE id = %s", [new["record"]["id"]])
    row = tx.get("users", new["id"])              # opaque physical key; record["id"] is the SQL integer
    tx.update("users", new["id"], {"plan": "free"})

db.query("CREATE TABLE accounts (id int AUTO_INCREMENT PRIMARY KEY, credits int NOT NULL)")
db.query("INSERT INTO accounts (id, credits) VALUES (7, 5)")

def promote(tx):
    tx.query("UPDATE accounts SET credits = credits - 1 WHERE id = 7 AND credits >= 1")
    return tx.query("SELECT credits FROM accounts WHERE id = 7")["rows"][0][0]

credits = db.run_transaction(promote)             # retries only on code 9

try:
    db.query("INSERT INTO users (email) VALUES (%s)", ["ana@example.com"])
except EliteSQLError as error:
    print(error.code, error.retry_safe, error.maybe_published)   # 11 False False
```

Every error carries a stable `code`; `error.retry_safe` tells you when nothing
was published (safe to rerun) and `error.maybe_published` when the write may
already be visible (verify before retrying). The table of codes is in the
[Python README](bindings/python/README.md#error-codes-and-retries).

### Vectors, full text and hybrid search

Embeddings are an ordinary column type with a native HNSW index; BM25 full-text
and reciprocal-rank-fusion hybrid search sit next to it.

```python
# Supply 768-dimensional embeddings from your embedding model.
db.query("CREATE TABLE notes (body text NOT NULL, workspace text, emb vector(768))")
db.create_vector_index("notes", "emb", metric="cosine")   # sync by default; mode="async", quantized=True available
db.create_text_index("notes", "body")                     # BM25

db.query("INSERT INTO notes (body, workspace, emb) VALUES (%s, %s, %s)",
         ["quarterly numbers look good", "acme", embedding])

hits = db.search_vector("notes", "emb", query_embedding, top_k=10, filter={"workspace": "acme"})
for hit in hits:
    print(hit["id"], hit["distance"], hit["record"]["body"])

hits = db.search_text("notes", "body", "quarterly numbers", top_k=10)
# A hit carries the whole row by default, indexed text included. `columns`
# narrows it, and `columns=[]` returns ids and scores alone: for a search that
# only ranks, that is most of what each result costs.
hits = db.search_text("notes", "body", "quarterly numbers", top_k=10, columns=["workspace"])
hits = db.search_hybrid("notes", text=("body", "quarterly numbers"),
                        vector=("emb", query_embedding), top_k=10)

# Spanish: accents folded (ñ kept), stop words dropped, Snowball stems, so
# "eleccion peru" finds "Elecciones en el Perú". Phrases, -exclusion, OR,
# match_all (websearch_to_tsquery semantics), ranges and highlighted fragments:
db.create_text_index("segments", "text", language="es")   # positions on by default
hits = db.search_text(
    "segments", "text", '"estado de emergencia" lima OR callao -simulacro',
    match_all=True,
    filter={"station": "rpp", "started_at": {"between": (t0, t1)}},
    highlight=True,                     # hit["snippet"]: '… <b>estado</b> de <b>emergencia</b> en <b>Lima</b> …'
)
```

Replacing an embedding is a plain `UPDATE`; the index follows the committed
row. Vector, filter and text search also work over the sidecar with the same
method names. Analyzers, query syntax, range filters and fragments are described
in the manual's [full-text search](manual.md#full-text-search-bm25) section.

Over the sidecar, `vector_encoding="f16"` (or `"f32"`, exact) sends vector
cells as base64 binary instead of lists of numbers and returns them as float32
`numpy` arrays, several times faster when pulling many embeddings:

```python
rows = client.streaming_cursor("SELECT id, emb FROM notes", vector_encoding="f16")
X = np.stack([emb for _, emb in rows])          # 9,150 x 256 in 0.06 s instead of 0.58 s
```

An embedding can be a list of floats or `array('f')`. With the native
extension, embedded searches also take any contiguous `float32` buffer
(`numpy.ndarray`, `array('f')`, `memoryview`) through the buffer protocol,
without copying it into a Python list first.

### Snapshots, threads, and `asyncio`

`EliteSQL` is thread-safe and releases the GIL on every engine call, so Python threads read and write in parallel. A snapshot is a stable read position while others keep committing:

```python
with db.snapshot() as snap:
    before = snap.scan("users")          # every row as of this instant
    one = snap.get("users", new["id"])   # physical key returned by tx.insert(), not the SQL integer
```

For FastAPI, Uvicorn, LangGraph, PydanticAI, and MCP servers, use `AsyncEliteSQL` (embedded, non-blocking via GIL-releasing worker threads) or `AsyncSidecarClient` (native `asyncio` Unix/TCP sockets):

```python
from elitesql import AsyncEliteSQL, AsyncSidecarClient

async with AsyncEliteSQL("app.esql", durability="safe") as db:
    async with db.transaction() as tx:
        await tx.query("INSERT INTO notes (body, workspace) VALUES (%s, %s)", ["hello", "acme"])
    hits = await db.search_hybrid("notes", text=("body", "hello"), vector=("emb", query_vec), top_k=5)

async with AsyncSidecarClient("/tmp/elitesql.sock") as client:
    async with client.streaming_cursor("SELECT id, body FROM notes", batch_rows=512) as rows:
        async for row in rows:
            consume(row)
```

`AsyncEliteSQL` runs engine calls on the event loop's default executor, which
the application and DNS lookups share. Pass
`executor=concurrent.futures.ThreadPoolExecutor(...)` to give the database its
own threads. Cancelling a coroutine (a client that disconnected from FastAPI,
a timeout around the call) is safe on both clients: an interrupted
`transaction()` is rolled back, and an interrupted sidecar request drops its
connection instead of reading a late answer as the next one's.

`close()` closes for real: open snapshots are released and open transactions
rolled back, so the database can be reopened as soon as it returns.

### Multiple processes: gunicorn, uwsgi, cron jobs

A database directory is owned by one process. When several processes need it,
run `elitesql serve` and connect each worker with `SidecarClient`; the API is
the same, the engine is the same, only the transport changes. An embedded
handle inherited through `fork()` (gunicorn `--preload`) refuses every call in
the child with a clear error instead of sharing the parent's engine; a
`SidecarClient` inherited the same way opens its own connection in the child. See
[the sidecar section](#multi-worker-and-remote-the-sidecar-mode) and the
runnable demo in `examples/gunicorn_demo/run_demo.sh`.

### SQL

The dialect is deliberately small and documented in [manual.md](manual.md),
with a [MySQL migration guide](mysql2elite.md). It covers `CREATE TABLE` with
`AUTO_INCREMENT`/identity primary keys, `enum`, `varchar(N)`, defaults and
`CURRENT_TIMESTAMP`, one-column foreign keys with `RESTRICT`/`CASCADE`,
unique indexes, `INSERT ... RETURNING`, `INSERT IGNORE`/`ON CONFLICT DO
NOTHING`, `UPDATE`/`DELETE` with arithmetic and automatic conflict retry,
`SELECT` with joins, `GROUP BY`/`HAVING`, aggregates including
`COUNT(DISTINCT col)`, `ORDER BY`/`LIMIT`/`OFFSET`, date ranges, `EXPLAIN`,
and `ALTER TABLE` (add, drop and rename columns, rename tables) that is
crash-safe through an intent journal. Placeholders are `?`, `%s` or
`%(name)s`; `LIMIT`/`OFFSET` may be parameters.

```python
db.query("CREATE TABLE orders (user_id int NOT NULL REFERENCES users(id), amount float64)")
db.query("INSERT INTO orders (user_id, amount) VALUES (%s, %s)", [ana_id, 19.99])
db.query("""
    SELECT u.email, o.amount FROM users u
    JOIN orders o ON o.user_id = u.id
    WHERE u.email = %s ORDER BY o.amount DESC LIMIT 10
""", ["ana@example.com"])

db.query("""
    SELECT plan, count(*) AS n FROM users
    WHERE created_at >= '2026-01-01' GROUP BY plan HAVING count(*) > 1 ORDER BY n DESC
""")
```

## CLI

The `elitesql` command creates, inspects, checks, backs up, repairs and serves
databases. **It is bundled inside the Python wheel** (`pip install elitesql`
provides both `elitesql` and `python -m elitesql` with no Rust toolchain needed).
To install it directly from a Rust checkout instead:

```bash
cargo install --locked --path crates/elitesql-cli   # copies it to ~/.cargo/bin
elitesql --help
# update later with: git pull --ff-only && cargo install --locked --path crates/elitesql-cli --force
```

```bash

elitesql --create app.esql               # create a new database (once)
elitesql query app.esql "CREATE TABLE docs (title text NOT NULL)"
elitesql query app.esql "INSERT INTO docs (title) VALUES ('hello')"
elitesql query app.esql "SELECT count(*) AS n FROM docs"
elitesql app.esql                       # interactive shell (SQLite-style shorthand)
elitesql repl app.esql                  # interactive shell (.exit to quit)
elitesql tables app.esql                # schemas as JSON
elitesql check app.esql                 # offline integrity check
elitesql compact app.esql
elitesql backup app.esql backup.esql    # snapshot-consistent copy, verified
elitesql restore backup.esql restored.esql   # destination must not exist
elitesql export app.esql docs > docs.jsonl
elitesql query restored.esql "CREATE TABLE imported_docs (title text NOT NULL)"
elitesql import restored.esql imported_docs < docs.jsonl
elitesql repair damaged.esql rescued.esql    # salvage, never silent
elitesql serve app.esql /tmp/elitesql.sock   # sidecar mode
elitesql version
```

The interactive shell buffers SQL across lines until it finds a terminating
`;` outside string literals, `--` comments, and `/* ... */` comments.

`elitesql backup` opens the database itself, so it fails with
`DATABASE_LOCKED` while your application holds it. To back up without
stopping the application, call the backup from the process that owns the
database. Readers and writers keep going during the copy; only DDL waits:

```python
report = db.backup(f"/backups/app-{date.today()}.esql")  # also: await adb.backup(...)
# {"tables": 3, "records": 120431, "verified": True, "warnings": []}
```

The destination must not exist. The copy holds exactly what was committed
when the call began, is checked like `elitesql backup` (a failed check raises
`CORRUPT`; `verify=False` skips it) and is restored with `elitesql restore`.
Rust: `Db::backup`; C ABI: `elitesql_backup`.

When `elitesql serve` owns the database, ask the server for the backup. Start
it with `--backup-dir <dir>` (an existing directory; without it the op is
refused) and name the backup; clients never choose a path:

```python
report = SidecarClient("/run/app/db.sock").backup(f"app-{date.today()}")  # also AsyncSidecarClient
# {"path": "/backups/app-2026-12-20", "tables": 3, "records": 120431, "verified": True, "warnings": []}
```

Protocol: `{"op":"backup","name":"...","verify"?:true}`. The call waits for the
whole copy, so the client's `timeout` must cover it.

Opening never creates a database on its own — `--create` does, once. A single
argument that is not a subcommand is read as a database path, so without this a
mistyped subcommand (`elitesql versio`) would silently leave a database
directory named after the typo in the working directory.

## Multi-worker and remote: the sidecar mode

A database directory is owned by **one process**. When several processes need it — or when the app runs on a different host — that process serves them: it owns the engine and answers a line-delimited JSON protocol, one thread per connection over a shared `Db`. Transactions stage writes in parallel; the engine coordinates validation and publication at commit.

### Same host: Unix socket

For multi-process deployments (gunicorn, PHP-FPM), the transport is a Unix socket, authenticated by filesystem permissions:

```bash
elitesql query app.esql "CREATE TABLE visits (who text NOT NULL)"  # initialize once
elitesql serve app.esql /tmp/elitesql.sock
```

```python
# each gunicorn worker:
from elitesql import SidecarClient
db = SidecarClient("/tmp/elitesql.sock")
db.query("INSERT INTO visits (who) VALUES ('ana')")
db.query("SELECT count(*) AS n FROM visits")

# Large unordered results stay bounded on both server and client.
with db.streaming_cursor("SELECT id, who FROM visits", batch_rows=512) as rows:
    for row in rows:
        consume(row)
```

Reproducible demo with real gunicorn (4 workers, concurrent visitors reading and writing): `examples/gunicorn_demo/run_demo.sh`.

### Another host: TCP

```bash
export ELITESQL_TOKEN=$(openssl rand -hex 32)     # or --token-file <path>
elitesql serve app.esql --tcp 127.0.0.1:7070
```

```python
import os
from elitesql import SidecarClient
db = SidecarClient(host="127.0.0.1", port=7070, token=os.environ["ELITESQL_TOKEN"])
db.query("SELECT count(*) AS n FROM visits")
```

```js
const db = await SidecarClient.connect({ host: '127.0.0.1', port: 7070, token });
```

A Unix socket is authenticated by the filesystem; a TCP port is not, so it **requires a token**. The server refuses to start without one, and refuses every request — including `ping` — until a connection sends `{"op":"auth","token":"..."}`. Authentication is per connection, comparison is constant-time, and the token is read from `--token-file` or `ELITESQL_TOKEN`, never a flag, because `ps` would expose it to every user on the host.

Give each client only the access it needs. Besides the full-access token, the
server takes one for reading and writing rows and one for reading:

```bash
elitesql serve app.esql --tcp 127.0.0.1:7070 --token-file admin.token \
  --write-token-file app.token --read-token-file reports.token
```

| Role | Allows |
|---|---|
| `read` | `SELECT`, `EXPLAIN`, searches, `health`, `stats` |
| `write` | also `INSERT`, `UPDATE` and `DELETE` |
| `admin` | also `CREATE`, `ALTER`, `DROP`, indexes, `checkpoint`, `compact` and `backup` |

Clients pass the token as usual. A request beyond its role gets code 23 and
runs nothing. Any one of the three tokens is enough to start. Roles cover the
whole database, not single tables, and a Unix socket always has full access.

Two limits to plan around, neither of which the Unix socket had:

- **No encryption.** Traffic and the token itself travel in cleartext. Bind loopback and cross machines through an SSH tunnel (`ssh -N -L 7070:127.0.0.1:7070 user@db-host`), a VPN, or a private network. The server warns on startup when the bind address is not loopback.
- **Latency changes the performance profile.** TCP adds network round trips to every request; embedded benchmark timings do not predict remote latency. Measure on the intended network. If you only need several workers, keep them on one host with the Unix socket.

`--max-connections` (default 128) caps concurrent connections on **both** transports, since each one costs a thread; past the cap the server answers with a refusal (code 22, retry-safe) instead of queueing. The cap is lowered at startup, with a warning, when the descriptor limit (`ulimit -n`) cannot hold two descriptors per connection.

For supervision:

- `{"op":"health"}` reports `writable` and, when the database refuses writes, why (`fenced`). `ping` only proves the process answers: after a failed WAL sync or an internal error the engine keeps serving reads but fences writes until it is reopened.
- `--exit-on-fence` makes the server exit non-zero as soon as that happens, so a supervisor restarts it and the reopen re-validates the WAL. Use it in production.
- A panic while serving a request closes only that connection and counts in `handler_panics` (`health`, `stats`). If it interrupted the engine mid-operation the engine fences writes, and `--exit-on-fence` then restarts the server as above.
- `--idle-timeout <seconds>` closes connections that sit idle with no transaction or cursor; TCP connections also use keepalive.
- `--max-statement-timeout <seconds>` caps how long a statement, cursor or search may run, whatever `timeout_ms` the client sends.
- `--min-free-mib <n>` refuses inserts and updates (code 19) while the disk has less than that free, so a full disk never fences the database; reads, deletes and `compact` keep working. `--max-spill-mib <n>` caps the temporary files of all running queries, and `--max-backups <n>` the entries of `--backup-dir`. Without any option the server keeps 64 MiB free (5% of a small disk) and lets temporary files take up to half of the free disk; 0 disables either.
- One `compact` or `backup` runs at a time; another gets code 22 meanwhile.
- `--txn-timeout <seconds>` (default 30) rolls back a transaction or cursor that waits that long for its next request. The connection stays open and the next request of that transaction is answered with code 21 (retry-safe).

Clients reconnect on the next call after a lost connection (a timeout, a server restart), except in the middle of a transaction or streaming cursor, whose outcome on the server is unknown: those calls fail with code 1 (`IO`).

`SIGTERM` and `SIGINT` stop the server cleanly on both transports: it drains active connections, unlinks the Unix socket, syncs the WAL and consolidates derived indexes before exiting with status 0. A deploy or `systemctl restart` therefore leaves a database that passes `elitesql check` with no warnings; the [measured shutdown](benchmark.md#graceful-sigterm-shutdown-and-incremental-crash-recovery) took about 39 ms. `kill -9` remains safe, and is recovered on the next open.

Requests and responses are each capped at 8 MiB. Compatibility `query` calls
also cap buffered SELECT results at 10,000 rows. For larger unordered SELECTs,
the protocol exposes `query_open`, `query_next` and `query_close`; Python wraps
them with `streaming_cursor()` and Node with `stream()`/`nextBatch()`.

**Do not** put a database directory on NFS or SMB and open it from two machines. Durability relies on `fsync` plus atomic `rename`, and immutable index bases are read through `mmap`; network filesystems do not provide either reliably. The sidecar is the supported way to reach a database from elsewhere.

### Same behavior, different transport

The SQL is identical over a Unix socket, over TCP, and embedded: it is the same engine in the same process. Same dialect, same MVCC and read-committed reads, same automatic retry on UPDATE/DELETE, same atomic multi-row INSERT, same error codes. A query does not behave differently because it arrived over a socket — see [manual.md](manual.md#running-sql-from-another-process-or-another-host).

What the server mode is **not**, so the boundaries are clear:

- **One database per server process.** There is no `USE db` and no database listing: `serve` opens the directory you name and serves that one. Several databases mean several processes on different ports, each with its own memory budget — the memory governor is per-`Db`, so a single process serving many databases would break the bounded-footprint guarantee.
- **No TLS.** The token and the data travel in cleartext; a tunnel or a private network is doing the encrypting.
- **Explicit transactions are connection-bound.** The sidecar protocol exposes
  `begin`, `query_in_txn`, `commit` and `rollback`; the Python
  `SidecarClient.transaction()` wrapper pins the connection until completion.
  A remote transaction is rolled back on disconnect, or after `--txn-timeout`
  (30 seconds by default) without a request.
- **No replication, no failover, no connection multiplexing.** One process owns the directory; if it is down, the database is unreachable.

Use TCP when the app genuinely has to live on another machine — to give it separate resources, for instance. To scale workers, keep them on one host with the Unix socket and skip the network entirely.

## Other bindings

**Python** is covered above and in [bindings/python/README.md](bindings/python/README.md)
(error codes, retries, timeouts, durability notes).

Positional `?`/`%s` and named `%(name)s` placeholders are supported by the
Python binding, the sidecar protocol, the Node client, the C ABI and the Rust
API. Parameter count and names are validated strictly; strings containing
quotes or SQL syntax stay data and cannot alter the parsed statement. Binding
preserves nulls, booleans, signed 64-bit integers, floats, text, blobs,
date/time/timestamp, JSON and vectors. `LIMIT` and `OFFSET` may be parameters
but must receive a non-negative `int64`.

**Node** ([bindings/node/elitesql.js](bindings/node/elitesql.js)) — dependency-free sidecar client:

The client declares Node.js 18 or newer; CI uses Node.js 24.

```js
const { SidecarClient } = require('./elitesql');
const db = await SidecarClient.connect('/tmp/elitesql.sock');
const { rows } = await db.query('SELECT * FROM notes WHERE body = %s LIMIT %s', ['hello', 10]);
const hits = await db.searchVector('notes', 'emb', embedding, { topK: 10 });
await db.close();   // waits for requests already sent
```

Int64 values beyond 2^53 arrive as `BigInt`, timestamps keep their microseconds
(`timestampMicros(date)`), and JSON columns keep large integers exact.

**C** — header at [crates/elitesql-ffi/include/elitesql.h](crates/elitesql-ffi/include/elitesql.h); `cargo build --release -p elitesql-ffi` produces `libelitesql`, the same library the Python binding loads on its `ctypes` path.

## Durability

| Mode | fsync | On process crash | On OS crash / power loss |
|---|---|---|---|
| `Safe` (default) | Every commit group, before acknowledging | Loses nothing | Loses nothing (see the macOS note) |
| `Balanced` | Within `balanced_sync_interval_ms` (25 ms) of a commit, by a timer thread; commits never wait for it | Loses nothing | May lose commits acknowledged in the last interval |
| `Fast` | Checkpoints and clean close only | Loses nothing | May lose every commit since the last checkpoint or close |

In every mode a clean `close()`/drop syncs the WAL, so nothing acknowledged
is left in the page cache; only a crash before close can lose the tail. A
torn or zero-filled WAL tail left by a power loss is truncated to the last
complete commit; damage *followed by* a complete commit is refused as
corruption. Atomicity holds in all modes: never half a commit.

Concurrent `Safe` commits share a physical WAL sync when they overlap; every
caller still waits for that group's sync result before returning. The default
`safe_group_commit_delay_us` is 200; setting it to zero removes the intentional
coalescing window without changing durability. `Balanced`
commits are acknowledged as soon as they are applied: the timer thread runs the
barrier on a duplicated file handle with the commit mutex released, so an
fsync never stalls the commit pipeline. If a sync fails, a `Safe` commit
returns `CommitUnknown` (the write is visible, its durability is not) and in
every mode further writes are fenced until the database is reopened and its
WAL chain re-validated. The fence also covers commits that were already
waiting when the sync failed, a failed sync of the previous WAL during a
checkpoint, and an internal panic during a commit or while any engine lock
was held (the engine state, a DDL, the commit mutex): a panicking commit
returns `CommitUnknown` instead of unwinding, every other caller is released
with an error rather than left waiting, and later calls get a clean error
instead of panicking in turn. `Db::write_fence()` reports whether, and why, writes are fenced.

From Python, `db.health()` (also `await adb.health()`, and
`SidecarClient.health()` for the sidecar) returns
`{"writable", "fenced", "last_maintenance_error", "version"}` (the sidecar
adds `handler_panics`). Poll it from
your application's health endpoint and restart the process (or `close()` and
open the database again) when `writable` is false; a process that keeps
running fenced answers reads but fails every write:

```python
@app.get("/health")
async def health():
    report = await adb.health()
    return JSONResponse(report, status_code=200 if report["writable"] else 503)
```

**macOS:** `fsync` does not flush the drive's write cache, so `Safe` survives
a process or kernel crash but not a power loss unless you set
`DbOptions { full_fsync: true, .. }` (`F_FULLFSYNC`, opt-in like SQLite's
`fullfsync`; roughly an order of magnitude slower per barrier). Linux needs
nothing extra. The current Safe writer benchmark enables strict drive-cache
flushes on both engines; Fast and Balanced measurements do not make the same
per-commit power-loss guarantee. Python exposes `EliteSQL(path,
full_fsync=True)` and the CLI accepts `--full-fsync`.

```rust
use elitesql_core::{Db, DbOptions, Durability};
let opts = DbOptions { durability: Durability::Balanced, ..Default::default() };
let db = Db::open_or_create_with("app.esql", opts)?;
```

## Database-wide memory budget

Every open database owns one shared governor. The envelope is partitioned into
a concurrent-query pool, a 128 MiB mutable-index pool, a 128 MiB maintenance
pool and an 8 MiB emergency reserve, with 64 MiB left as allocator/runtime
headroom. Clean file-backed `mmap` pages and result values already handed to
the caller are not charged.

The query pool bounds how many statements run at once, so it follows the cores
that can run them: 24 MiB per core, between 64 and 512 MiB. On a ten-core
machine that is a 240 MiB pool inside a 568 MiB envelope. The pool is a ceiling
the governor accounts against, not an allocation.
`elitesql serve --memory-mib <n>` scales the whole
profile from one number.
Traditional SQL queries are subject to a working-memory budget too. Scans run
in batches; `ORDER BY` and high-cardinality `GROUP BY` spill temporary sorted
runs, while unindexed equality joins use a partitioned Grace Hash Join with a
bounded skew fallback instead of retaining a complete build relation.
Use `Db::query_cursor` for a large unordered result so the caller does not have
to materialize every returned row.

The complete index is therefore not required to be heap-resident. Canonical
vectors remain exact at their declared dimension (256, 768, 1024 or higher),
while the persisted HNSW base is searched through `mmap` and only bounded recent
deltas are mutable. Dimensionality reduction is not part of the mandatory
storage path; int8 quantization remains an explicit optional index tradeoff.

```rust
use elitesql_core::{DbOptions, MemoryOptions};

let opts = DbOptions {
    memory: MemoryOptions {
        total_memory_bytes: 568 * 1024 * 1024,
        query_pool_bytes: 240 * 1024 * 1024,
        query_working_bytes: 16 * 1024 * 1024,
        index_delta_pool_bytes: 128 * 1024 * 1024,
        maintenance_pool_bytes: 128 * 1024 * 1024,
        reserved_memory_bytes: 8 * 1024 * 1024,
        scan_batch_rows: 512,
        query_admission_timeout_ms: 5000,
        spill_directory: None,
    },
    ..DbOptions::default()
};
```

`Db::query_memory_stats()` exposes spill-file count, bytes spilled and the
largest estimated operator buffer. `Db::global_memory_stats()` reports current
and peak pool use, waits and index consolidations. Concurrent queries wait when
the query pool is full; intrinsically oversized transactions/search requests
return `Error::MemoryLimit` before publishing a commit.

More memory can improve sustained ingest, but the useful knobs are workload
specific. Raise `memtable_max_bytes` and `index_delta_pool_bytes` to publish
fewer, larger deltas, and raise `maintenance_pool_bytes` when index construction
or compaction needs a larger bounded workspace. Increasing the query pool does
not accelerate inserts. The default index and maintenance pools were measured
to retain a complete 100K x 64-dimensional HNSW graph and avoid restart
catch-up on an AWS `t3.large`; smaller deployments can explicitly select a
tighter envelope with `--memory-mib`.

For the fixed 512 MiB ingest profile, use:

```rust
let opts = DbOptions::ingest_performance();
```

It keeps query admission at 64 MiB, assigns 192 MiB each to index deltas and
maintenance, and uses a 128 MiB memtable target. It is a convenience preset,
not an adaptive reservation.

For an initial or append-only import whose explicit text IDs are already in
strictly increasing order, `Db::bulk_insert_sorted(table, records)` is the
preferred path. It streams one canonical segment and one primary run under the
maintenance budget instead of building a WAL/memtable generation per batch.
The target table must not yet have equality, text or vector indexes; create
those after loading. Invalid or duplicate ordering is rejected without partial
publication, and the whole imported batch becomes visible at one commit
version.

The MVCC primary directory is a set of immutable, checksummed paged runs opened
read-only with `mmap`, plus a bounded mutable delta. For automatic checkpoints,
an automatic checkpoint moves that delta to one immutable frozen generation in
O(1), lets commits continue in a fresh active delta, and flushes the frozen
generation on a dedicated worker. Reads merge active + frozen + mmap runs until
publication. The frozen heap and writer own the maintenance-pool reservation,
so there is never an unbudgeted second memtable. Before releasing the commit
mutex, EliteSQL installs durable empty bridge + active WAL successors. It then
copies the record-aligned old-WAL tail and atomically publishes the manifest
without blocking later commits; recovery follows either manifest generation
through the consecutive WAL chain. Explicit checkpoints, DDL, compaction and
close wait for the worker. Equality, BM25 and vector overlays have a matching freeze pipeline:
the current overlay becomes an immutable queryable generation in O(number of
indexes), commits continue into a fresh active overlay, and a dedicated worker
serializes runs/graphs outside the commit mutex. Manifest preparation and I/O
are ordered by dedicated publication mutexes; the global commit mutex is used
only for short validation, WAL-writer swap and in-memory adoption. A background worker promotes groups of sixteen same-level primary
runs, while equality/BM25 retain fanout eight. Disjoint V3 primary ranges copy
their already checksummed pages directly instead of decoding and rebuilding
every entry. The atomic `primary.runs` manifest selects one exact generation.
Paged format V3 checksums navigation metadata. Mapped runs retain compact
page-navigation metadata and lazily build table/page fences for primary-key
lookups; complete keys remain file-backed. Checkpoint snapshots intern table names and pack IDs contiguously,
and generate the primary run directly from captured segment offsets instead of
updating and rescanning the mutable tree. Missing, stale or damaged run state is
disposable and rebuilt from canonical segments with bounded external runs.
Secondary equality and BM25 indexes use the same leveled scheme. Their runs
store versioned additions and tombstones, so background promotion can discard
superseded operations without reviving an old value or posting; equality uses
a bounded k-way cursor and BM25 also persists exact document-count/token-length
statistics. HNSW uses immutable mmap graph runs. Checkpoint and data
compaction share the maintenance pool, and compaction streams its output rather
than duplicating the database in heap memory. A read-only open reuses valid
mapped indexes; if recovery would require a resident delta larger than its pool
it returns `Error::MemoryLimit` instead of risking an unbounded startup spike.
A writable open in the same situation (a crash during a slow checkpoint, or a
smaller pool than the process that crashed) opens and checkpoints at once.
Vector graphs are built from canonical data as bounded mmap runs, half the
maintenance pool at a time, so `CREATE VECTOR INDEX` and index rebuilds no
longer fail on tables larger than the pool.

## Automatic compaction

Compaction is enabled by default and runs on one background maintenance
worker. Updates, deletes, and replaced record versions accumulate compaction
debt; a checkpoint evaluates how much immutable segment space can actually be
reclaimed. EliteSQL compacts when both the obsolete-operation threshold
(10,000 rows) and reclaimable ratio (25%) are reached, or when reclaimable
space reaches 256 MiB, or the database reaches 64 segments. A compaction
rewrites the whole database, so the segment count alone triggers it only
while the segments total at most `max_segments_rewrite_bytes` (256 MiB), or
when at least 5% is reclaimable; past that size an insert-only database is
compacted by count only at 16 × `max_segments`, to bound open files.
Automatic attempts are rate-limited to one per minute.

Live snapshots are always preserved. Reads continue during most of the rewrite;
writes wait behind the final serialized maintenance operation. Vector, BM25
and equality indexes stay in place across a compaction (only a DDL rewrite
rebuilds them), so searches keep working during it. A compaction checks for
free space before it starts, removes its partial output if it fails, and is
cancelled when the database closes. `Db::compact()`
and `elitesql compact app.esql` remain available for an immediate manual run.
The policy can be tuned—or disabled for controlled benchmarks—through
`DbOptions::auto_compaction`:

```rust
use elitesql_core::{AutoCompactionOptions, DbOptions};

let opts = DbOptions {
    auto_compaction: AutoCompactionOptions {
        min_obsolete_operations: 50_000,
        ..AutoCompactionOptions::default()
    },
    ..DbOptions::default()
};
```

`Db::maintenance_stats()` reports the current debt, estimated reclaimable
bytes, segment count, completed/failed automatic compactions, elapsed time, and
bytes reclaimed, plus current run counts and checkpoint/promotion bytes for
primary, equality and BM25. It also exposes physical WAL syncs, commits served
by shared sync groups, and completed/background derived-publication time. The
`wait_for_*_compaction()` barriers provide
explicit graceful-shutdown/testing synchronization.

## On-disk format

```text
app.esql/
  ELITESQL        # marker + format_version
  LOCK            # process exclusion (flock)
  catalog.json    # compatibility/tooling catalog mirror
  manifest        # atomic data + schema generation
  manifest.prev   # redundant recovery fallback
  wal/            # durable commits (per-record CRC)
  segments/       # immutable data (per-entry CRC)
  indexes/        # paged primary/equality/BM25 files
    primary.runs  # atomic generation + active primary run set
    primary.pidx  # stable primary base
    primary-L*    # immutable primary deltas and promoted runs
    *.sidx.runs   # equality run manifests; *.sidx.run are immutable levels
    *.tidx.runs   # BM25 run manifests; *.tidx.run are immutable levels
  vectors/        # persisted ANN graphs (CRC; disposable and rebuildable)
    *.vidx        # base graph written when an index is created over rows
    *-<ulid>.vidx.run   # immutable HNSW runs published or merged while running
    *.vidx.runs   # vector run manifests (which runs cover which generation)
  blobs/          # out-of-line blob chunks (CRC)
```

The engine's golden rule: `Data files are canonical. Indexes are disposable.` If an index breaks, it is rebuilt from data; if the manifest breaks, the previous one is used; if the WAL has an incomplete entry, the whole entry is discarded (never half a commit).

Rebuilding is the fallback, not the usual path. After a crash, equality and BM25 indexes whose immutable runs are at or above the last compaction watermark are kept, and only the keys touched since that manifest generation are caught up from the WAL. See [recovery](docs/recovery.md).

## Integrity checking

```rust
let report = elitesql_core::check("app.esql")?;
assert!(report.is_ok());
```

`check` is offline: close the writer first. It verifies canonical segments and
the complete WAL chain, independently reconstructs live rows using temporary
sorted files, and validates types, uniqueness, foreign keys and identity
watermarks. It compares that image with primary/secondary reads. Canonical
violations are errors; damaged or inconsistent disposable indexes are warnings
and can be rebuilt. Temporary files require disk space proportional to the
database. Legacy manifests cannot prove that a previously missing final WAL
successor existed; see [disk format](docs/disk-format.md).

To run the crash-injection suite and fuzzing with more iterations:

```bash
ELITESQL_CRASH_ITERS=500 cargo test --release --test crash_kill
ELITESQL_FUZZ_ITERS=5000 cargo test --release --test corruption
```

## Performance

[benchmark.md](benchmark.md) contains the current EliteSQL-versus-SQLite
comparison, measured on an Apple M5 with three repetitions per engine and
workload. The Rust scale, concurrent-writer and mini-SaaS suites date from
2026-09-26; the Python/AI workloads, the isolated Python operation costs and
the shutdown/recovery timings were measured on 2026-12-01 with the PyO3
extension. Ratios above 1 favor EliteSQL; ranges and exact timing boundaries
are in the report.

- **Durable async agents:** with strict durability on both engines,
  `AsyncEliteSQL` commits 4.64×/7.94×/7.93× SQLite's transactions per second
  at 10/50/100 concurrent agents, with lower p99 at every level.
- **Filtered retrieval, 10,000 documents at 768 dimensions:** 21.99× faster
  filtered vector search (quantized HNSW versus SQLite's exact scan), 6.48×
  faster filtered text search (BM25 versus FTS5) and 9.53× faster hybrid RRF.
  Seeding is slower, 3.26 s versus 0.15 s, because EliteSQL builds the HNSW
  and BM25 indexes and SQLite builds no ANN index.
- **Transactional load, Fast/OFF:** SQLite wins at 1M rows. At 10M rows,
  EliteSQL is 1.54× faster with 1K-row transactions; 10K-row transactions are
  effectively tied (0.99×, overlapping ranges).
- **Warmed SQL point reads:** EliteSQL is 1.38× faster at 1M rows and
  6.86–9.17× faster at 10M rows in this narrow-row fixture.
- **Concurrent writes:** EliteSQL delivers 1.39–2.67× SQLite's throughput
  in Fast/Balanced at one/four/eight writers. Safe with strict macOS flushes
  is near parity at one writer and reaches 3.83×/7.46× at four/eight writers;
  throughput gains do not imply lower commit p99 in every case.
- **Mini-SaaS:** SQLite has lower isolated operation cost (0.74× weighted,
  0.79× with a compound index), although EliteSQL is faster on four of the
  fifteen operations. Concurrent throughput in `Balanced` favors SQLite at 10
  users and EliteSQL at 100; the 500-user ranges overlap. With strict
  durability EliteSQL reaches 5.06×/23.90×/27.21× at 10/100/500 users. See
  [the simulator results](#current-status) and the benchmark for transport
  and operation-mix differences.

Reproduce the suites from the checkout:

```bash
# Release binaries and the native PyO3 extension.
cargo build --locked --release -p elitesql-ffi -p elitesql-cli
(cd crates/elitesql-py && PYO3_PYTHON=python3 cargo build --release)
# macOS; on Linux the source file is lib_native.so
cp crates/elitesql-py/target/release/lib_native.dylib bindings/python/elitesql/_native.abi3.so

# Python/AI workloads: durable async agents and filtered hybrid RAG.
python3 examples/ai_benchmark/bench_ai.py

# Isolated mini-SaaS operation cost through the Python binding.
PYTHONPATH=bindings/python python3 examples/saas_simulation/ops_cost.py \
  --products 5000 --users 20000 --iterations 200 --heavy-iterations 40 --repetitions 3

# Rust scale and writer benches plus the concurrent mini-SaaS comparison.
# Choose an unused output directory.
out=benchmark-results/sqlite-comparison-local
mkdir -p "$out"
cargo bench --locked -p elitesql-core --bench scale_vs_sqlite \
  --bench concurrent_writers --no-run --message-format=json > "$out/build.jsonl"
python3 scripts/compare-sqlite.py --output "$out" \
  --build-json "$out/build.jsonl" --repetitions 3 --saas-duration 30
```

The `compare-sqlite.py` runner records commands, source/binary hashes, exit
statuses, resource logs and raw results, then regenerates the base
`benchmark.md` report. See
[examples/ai_benchmark/README.md](examples/ai_benchmark/README.md) for the
Python/AI harness.
Build comparisons, internal diagnostics and older measurements remain in
[old_benchmark.md](old_benchmark.md). The
[September 11 integrity/performance review](benchmark-results/review-2026-09-11/README.md)
is historical evidence, not a measurement of the current source tree.

## Using from Rust

The engine is a Rust crate, `elitesql-core`; everything the Python binding does
goes through this API. Requirements: [Rust](https://rustup.rs) 1.89 or newer,
with `rustup` as one installation option:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
  | sh -s -- -y --default-toolchain 1.89.0 --profile minimal
source "$HOME/.cargo/env"
```

```toml
[dependencies]
elitesql-core = { path = "../elitesql/crates/elitesql-core" }
# or straight from git:
# elitesql-core = { git = "https://github.com/jalbarracinv/elitesql.git" }
```

For development, run the test suite and benchmarks from the repository:

```bash
cargo test --locked
cargo bench --locked
bash scripts/acceptance.sh     # fmt, clippy, workspace tests, FFI, Python, Node
```

### Quick start (Rust)

```rust
use elitesql_core::{Column, ColumnType, Db, Record, TableSchema, Value};

fn main() -> elitesql_core::Result<()> {
    let db = Db::open_or_create("app.esql")?;

    db.create_table(TableSchema::new(
        "docs",
        vec![
            Column::new("title", ColumnType::Text).not_null(),
            Column::new("score", ColumnType::Int64),
            Column::new("meta", ColumnType::Json),
        ],
    ))?;
    db.create_index("docs", "title", false)?;

    // Simple write (auto-commit). The id is a ULID generated by the engine.
    let mut rec = Record::new();
    rec.insert("title", Value::Text("hello".into()));
    rec.insert("score", Value::Int64(10));
    let id = db.insert("docs", rec)?;

    // Multi-operation transaction: atomic, isolated, optimistically
    // validated at commit (Error::Conflict => retry).
    let mut txn = db.begin();
    let mut patch = Record::new();
    patch.insert("score", Value::Int64(99));
    txn.update("docs", &id, patch)?;
    txn.commit()?;

    // Snapshots: stable reads while others write.
    let snap = db.snapshot();
    let current = db.get("docs", &id)?.unwrap();
    let at_snapshot = db.get_at(&snap, "docs", &id)?.unwrap();
    assert_eq!(current["score"], at_snapshot["score"]);

    // Equality lookup (uses the secondary index when one exists).
    let hits = db.find_eq("docs", "title", &Value::Text("hello".into()))?;
    assert_eq!(hits.len(), 1);
    Ok(())
}
```

### Relational and MySQL compatibility (SQL)

Tables without a declared `id` expose an implicit text key, normally a
generated ULID. A declared integer identity `id` is instead the primary lookup
key, stored internally as an order-preserving text encoding. SQL returns the
integer; low-level CRUD uses the opaque physical key returned by insert.
This permits direct MySQL-style primary keys:

```sql
CREATE TABLE users (
  id int AUTO_INCREMENT PRIMARY KEY,
  email varchar(255) NOT NULL,
  plan enum('free', 'pro') NOT NULL DEFAULT 'free',
  created_at timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP
);
CREATE UNIQUE INDEX ON users (email);

CREATE TABLE products (
  id int AUTO_INCREMENT PRIMARY KEY,
  name text NOT NULL,
  category text NOT NULL,
  price_cents int NOT NULL
);
CREATE INDEX ON products (category, price_cents);
SELECT id, name, price_cents
FROM products
WHERE category = 'books'
ORDER BY price_cents ASC
LIMIT 20 OFFSET 40;

CREATE TABLE documents (
  id int GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
  owner_id int NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  body longtext
);

INSERT INTO users (email) VALUES ('ana@example.com') RETURNING id;
CREATE TABLE accounts (id int AUTO_INCREMENT PRIMARY KEY, credits int NOT NULL);
INSERT INTO accounts (id, credits) VALUES (7, 5);
UPDATE accounts SET credits = credits - 1
WHERE id = 7 AND credits >= 1;
```

The identity high-water mark is durable and advances past explicitly imported
values. One-column foreign keys support `RESTRICT` and `CASCADE` and are
validated at optimistic commit. `INSERT IGNORE` and `ON CONFLICT DO NOTHING`
suppress uniqueness conflicts; global `COUNT(DISTINCT col)`, `NOW()` and
`CURRENT_TIMESTAMP` are also supported. Python exposes DB-API-style
`fetchone`, `fetchall` and `lastrowid`, while Rust, embedded Python and the
sidecar can run multi-statement SQL through an explicit transaction. See the
[SQL manual](manual.md) and [MySQL migration guide](mysql2elite.md) for limits
and retry rules.

Eligible arithmetic updates such as `credits = credits - 1` can reapply their
delta to a newer row at commit instead of failing immediately on contention.
The engine rechecks the `WHERE` guard and constraints; this optimization is
disabled when the transaction has returned that row to the caller or mixed
delta updates with ordinary writes. Applications must still handle conflicts.

An index can contain one or more ordered columns. `UNIQUE (a, b)` applies to
the complete tuple; tuples containing `NULL` remain indexable but do not
conflict with one another. The ordered-read path covers a non-NULL
equality prefix plus ascending `ORDER BY` over the remaining indexed columns
with `LIMIT`; text ordering requires `COLLATE binary`. Unicode collation,
descending order, historical snapshots and staged transaction reads retain the
normal sort path. `EXPLAIN` prints `INDEX ORDERED` only when that path is used.
Eligible indexed reads defer decoding projected records until filtering and
`LIMIT`/`OFFSET` select the rows that will be returned.

### Vector search (ANN) in Rust

Embeddings as a first-class type, with our own HNSW and metadata filters:

```rust
use elitesql_core::{Column, ColumnType, TableSchema, VectorIndexOptions, VectorSearchOptions};

db.create_table(TableSchema::new(
    "notes",
    vec![
        Column::new("body", ColumnType::Text).not_null(),
        Column::new("workspace", ColumnType::Text),
        Column::vector("embedding", 768),
    ],
))?;
db.create_vector_index("notes", "embedding", VectorIndexOptions::default())?; // cosine, sync

// ... insert records with Value::Vector(...) ...

let mut filter = elitesql_core::Record::new();
filter.insert("workspace", Value::Text("acme".into()));
let hits = db.search_vector(
    "notes", "embedding", &query_embedding, 20,
    &VectorSearchOptions { filter: Some(filter), ..Default::default() },
)?;
for hit in hits {
    println!("{} (dist {:.3})", hit.id, hit.distance);
}
```

Vectors are ordinary typed columns, so replacing an embedding is a parameterized
SQL update; the vector index follows the committed record automatically:

```rust
db.query_params(
    "UPDATE notes SET embedding = %s WHERE workspace = %s",
    &[Value::Vector(query_embedding.clone()), Value::Text("acme".into())],
)?;
```

The replacement vector must have the column's declared dimension (768 above).

An `Async` mode lets commits proceed without waiting for indexing; search may
lag behind recent writes. The optional `quantized` (int8) representation uses
roughly 4× less space for index vector payloads; canonical row vectors remain
exact. Historical ANN latency, memory and recall measurements are in
[old_benchmark.md](old_benchmark.md). The current SQLite comparison measures
filtered vector search against an exact scan over `float32` blobs, since
SQLite has no native ANN index.

### Full-text and hybrid in Rust

```rust
use elitesql_core::HybridQuery;

db.create_text_index("notes", "body")?;                    // BM25
let hits = db.search_text("notes", "body", "query", 10, None)?;

// Spanish analyzer with positions; phrase + range + fragment.
use elitesql_core::{HighlightOptions, RangeFilter, TextAnalyzer, TextIndexOptions, TextSearchOptions, Value};
db.create_text_index_with("segments", "text", TextIndexOptions::for_analyzer(TextAnalyzer::Spanish))?;
let hits = db.search_text_with("segments", "text", "\"elecciones en el peru\" -bolivia", 10,
    &TextSearchOptions {
        match_all: true,
        ranges: vec![RangeFilter::between("at", Value::Int64(a), Value::Int64(b))],
        highlight: Some(HighlightOptions::default()),
        ..Default::default()
    })?;
let hits = db.search_hybrid("notes", &HybridQuery {        // RRF: text + vector
    text: Some(("body", "query")),
    vector: Some(("embedding", &query_embedding)),
    top_k: 10,
    ..Default::default()
})?;
```

### SQL from Rust

The same engine exposes a deliberately small SQL dialect — full reference with examples in [manual.md](manual.md), and a migration guide for people arriving from MySQL in [mysql2elite.md](mysql2elite.md):

```rust
use elitesql_core::{QueryOutput, Record, Value};

db.query("CREATE TABLE users (id int AUTO_INCREMENT PRIMARY KEY, name text NOT NULL, email text, age int, since date)")?;
db.query("CREATE UNIQUE INDEX ON users (email)")?;
db.query("INSERT INTO users (name, email, age, since) VALUES ('ana', 'ana@x.com', 30, '2026-08-07')")?;
db.query("CREATE TABLE orders (user_id int NOT NULL REFERENCES users(id), amount float64)")?;
db.query("INSERT INTO orders (user_id, amount) VALUES (1, 19.99)")?;

if let QueryOutput::Rows { columns, rows } = db.query(
    "SELECT u.name, o.amount FROM users u \
     JOIN orders o ON o.user_id = u.id \
     WHERE u.email = 'ana@x.com' ORDER BY o.amount DESC LIMIT 10",
)? {
    // ...
}

// Aggregates with GROUP BY/HAVING and date-range filters:
db.query(
    "SELECT age, count(*) AS n FROM users \
     WHERE since >= '2026-01-01' GROUP BY age HAVING count(*) > 1 ORDER BY n DESC",
)?;

// Parameters are parsed and bound as typed values, never interpolated.
db.query_params(
    "SELECT name FROM users WHERE email = %s LIMIT ?",
    &[Value::Text("ana@x.com".into()), Value::Int64(10)],
)?;

let mut params = Record::new();
params.insert("email", Value::Text("ana@x.com".into()));
params.insert("limit", Value::Int64(10));
db.query_named_params(
    "SELECT name FROM users WHERE email = %(email)s LIMIT %(limit)s",
    &params,
)?;
```


## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.
