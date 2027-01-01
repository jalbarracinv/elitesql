# EliteSQL SQL Manual

Reference for the EliteSQL SQL dialect (V1). It is a deliberately small subset: it covers what an operational app needs and rejects everything else with an explicit error that says what to use instead.

## Running SQL

```rust
use elitesql_core::{Db, QueryOutput, Record, Value};

let db = Db::open_or_create("app.esql")?;
match db.query("SELECT name FROM users WHERE age > 30")? {
    QueryOutput::Rows { columns, rows } => { /* SELECT */ }
    QueryOutput::Inserted { ids }        => { /* INSERT: generated ids */ }
    QueryOutput::Affected(n)             => { /* UPDATE/DELETE: affected rows */ }
    QueryOutput::None                    => { /* DDL */ }
}
```

The same SQL runs from the CLI. `Db::open_or_create` creates a database from
Rust, but the CLI never creates one just by opening a path — a single argument
that is not a subcommand is read as a path, so a mistyped subcommand would
otherwise leave a database named after the typo:

```bash
elitesql --create app.esql                          # once, to create it
elitesql query app.esql "SELECT name FROM users"    # afterwards, no flag
```

General rules:

- One statement per `query()` call.
- Case-insensitive keywords (`SELECT` = `select`).
- Line comments with `--` and block comments with `/* ... */`.
- SELECT reads the latest committed state (read committed). For snapshot-consistent reads use the Rust API (`db.snapshot()` + `scan_at`/`get_at`).
- UPDATE/DELETE run inside a transaction with automatic retries on optimistic conflict. A multi-row INSERT is a single atomic commit: all rows land or none do.
- An UPDATE whose every SET adds to or subtracts from its own numeric column
  (`stock = stock - ?`, `credits = credits + 10`) is a *delta update*. If
  another transaction commits a change to the same row first, the delta is
  applied at commit on top of that newer version, and its WHERE is checked
  again there, instead of failing with a conflict. So two checkouts of one
  product both commit while `WHERE stock >= ?` still holds. The conflict
  stands, as for any other write, when the WHERE fails on the newer version,
  the row was deleted, the same transaction also read the row or wrote it in
  any other way (assignment, `*`, `/`), or the table has a blob column.
- Inside an explicit transaction, a failed INSERT/UPDATE/DELETE restores the
  writes that preceded that statement. Earlier successful statements remain
  staged and can still be committed. Rollback bookkeeping shares the transaction
  memory budget; identity reservations may leave gaps after a failed statement.

### Bound parameters

Applications should send SQL and values separately. EliteSQL supports
positional `?` and `%s`, plus Python DB-API-style named `%(name)s` placeholders:

```rust
db.query_params(
    "SELECT * FROM users WHERE email = %s LIMIT ?",
    &[Value::Text(email), Value::Int64(10)],
)?;

let mut params = Record::new();
params.insert("email".into(), Value::Text(email));
params.insert("limit".into(), Value::Int64(10));
db.query_named_params(
    "SELECT * FROM users WHERE email = %(email)s LIMIT %(limit)s",
    &params,
)?;
```

Binding happens after lexing/parsing and never rewrites the SQL string.
Placeholders are legal anywhere this dialect accepts a literal, including
`INSERT`, `UPDATE SET`, predicates, `IN`, defaults, `LIMIT` and `OFFSET`.
Positional counts and named keys must match exactly; missing, extra or
wrong-style parameters return `InvalidArgument`. `LIMIT`/`OFFSET` require a
non-negative `int64`.

Named parameters are case-sensitive and may be referenced more than once.
Calling plain `query()` with a statement that contains a placeholder is an
error because no parameter set was supplied. Parameterized cursors use
`query_cursor_params` or `query_cursor_named_params` and follow the same strict
rules.

Python exposes the same operation through `query(sql, params=None)`:

```python
db.query("INSERT INTO events (name, payload, happened) VALUES (%s, %s, %s)",
         [name, payload_bytes, datetime_value])
db.query("SELECT * FROM events WHERE name = %(name)s LIMIT %(limit)s",
         {"name": name, "limit": 20})
```

Python values retain their types: `None`, `bool`, signed 64-bit `int`, `float`,
`str`, bytes-like objects, `datetime`, `date`, `time`, dict/list JSON values and
numeric lists for vector columns. A parameter such as `"x' OR TRUE --"` is a
text value, not executable SQL.

For ports from PyMySQL/mysqlclient, `EliteSQL`, `SidecarClient` and their
transaction objects expose a small buffered DB-API-style cursor:

```python
cursor = db.cursor()
cursor.execute(
    "INSERT INTO users (name, email) VALUES (%s, %s)",
    [name, email],
)
generated_user_id = cursor.lastrowid

cursor.execute("SELECT user_id, name FROM users WHERE email = %s", [email])
one = cursor.fetchone()
rest = cursor.fetchall()
```

It provides `execute`, `executemany`, `fetchone`, `fetchmany`, `fetchall`,
`rowcount`, `description` and `lastrowid`. Results are buffered; use the native
Rust streaming cursor for an unbounded result. `lastrowid` is the first
generated integer identity, or the first physical text id when the table has
no identity.

Multi-statement SQL is opened through the API, not by sending bare
`BEGIN`/`COMMIT` strings:

```python
def create_document(tx):
    tx.query("UPDATE accounts SET credits = credits - 1 "
             "WHERE user_id = %s AND credits >= 1", [user_id])
    return tx.query(
        "INSERT INTO documents (owner_id, title) VALUES (%s, %s) "
        "RETURNING document_id",
        [user_id, title],
    )

result = db.run_transaction(create_document, retries=3)
```

`run_transaction` retries only conflict code 9 and therefore requires a fully
re-executable callback with no email, webhook, payment or other external side
effect. Use `with db.transaction() as tx:` when retry policy is managed by the
application.

The embedded C ABI uses `elitesql_query_params` with a JSON array (positional)
or object (named). The sidecar accepts the same value in the optional `params`
field, and both Python's `SidecarClient` and Node's `query(sql, params)` encode
it automatically. The tagged transport can preserve blobs, dates/times,
timestamps, JSON, vectors, non-finite floats and lossless `int64`. Python maps
its date/time classes directly; Node maps `Date` to a timestamp and `BigInt` to
an exact `int64`.

Responses encode `int64` outside JavaScript's safe integer interval
[-9007199254740991, 9007199254740991] as
`{"$t":"int64","v":"9007199254740993"}`. This includes returned identities and
`lastrowid`: Node decodes them as `bigint`, Python as `int`, while safe values
remain JSON numbers. Raw C/JSON consumers must decode this tag; upgrade the
client with the server because older clients do not understand tagged integer
responses. Numbers inside a user JSON value keep JSON's own semantics; use
decimal strings when those values must roundtrip exactly through JavaScript.

Streaming cursors use the same point/equality index selection as buffered
queries. A cursor retains its opening snapshot; if later writes change indexed
membership, subsequent batches use a snapshot scan to preserve results.
The order of equivalent `AND` predicates does not hide an available index.

`query` and `query_open` requests accept `timeout_ms` (default 30000); Node
exposes `query(sql, params, {timeoutMs})` and `stream(sql, params, {timeoutMs})`.
`query_in_txn` and the searches accept it too, with no default. Start the
server with `--max-statement-timeout <seconds>` to cap all of them, whatever
the client asks for. Embedded, `EliteSQL(path, statement_timeout=seconds)`
sets it for every query and search of that handle.
The deadline covers the whole cursor lifetime. An interruption returns error
18. Rust callers can use `QueryControl::with_timeout`, `run`, and `cancel`;
`QueryCursor::control()` can be cloned and cancelled from another thread.
Cancellation is cooperative at work boundaries, not a preemption of arbitrary
I/O. Once transaction commit publication starts, it completes without query
cancellation so the timeout cannot split a commit.

Idle remote cursors and stalled writes expire after 30 seconds. Leaving a Node
`for await` loop closes its cursor, including on `break` or exception. Node
respects socket backpressure and allows at most 128 outstanding requests and
16 MiB of their encoded payloads per connection; await pending requests before
retrying a queue-full error. Closing a client rejects its pending requests.
Response batches obey both row and serialized-byte limits. A row that does not
fit stays pending for the next batch. If one row exceeds the 8 MiB frame, use a
smaller projection and close that cursor; retrying cannot make that row fit.

## Running SQL from another process, or another host

A database directory is owned by **one process**. When other processes need it,
or when the app runs on a different machine, that owner serves them:

```bash
elitesql serve app.esql /tmp/elitesql.sock     # same host
elitesql serve app.esql --tcp 127.0.0.1:7070   # another host (needs a token)
```

```python
db = SidecarClient("/tmp/elitesql.sock")                    # Unix socket
db = SidecarClient(host="db-host", port=7070, token=tok)    # TCP
db.query("SELECT name FROM users WHERE email = %s", ["ana@x.com"])

with db.streaming_cursor("SELECT id, name FROM users", batch_rows=512) as rows:
    for row in rows:
        consume(row)
```

**The SQL behaves identically over either transport, and identically to the
embedded API.** It is the same engine in the same process: the same dialect, the
same MVCC and read-committed reads, the same automatic retry on UPDATE/DELETE,
the same atomic multi-row INSERT, the same error codes. Nothing in this manual
changes because a query arrived over a socket. Only three things differ, and
none of them is a semantic difference:

| | Unix socket | TCP |
|---|---|---|
| Authentication | filesystem permissions on the socket | a shared token, required |
| Encryption | not applicable (never leaves the host) | none — use an SSH tunnel or a VPN |
| Round trip | tens of microseconds | ~0.5 ms local, 10–50 ms across regions |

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

The token handshake is sent by the clients themselves when a connection is
created. The clients do not automatically reconnect: after a disconnect,
create a new `SidecarClient` and decide at the application level whether an
operation is safe to retry.

The latency line is the one to design around. A point lookup is ~4 µs, so over
TCP the network costs about a hundred times more than the query. That does not
change what a query *returns*, but it changes which shapes are sensible:
prefer one query returning many rows over many queries returning one row each,
and be wary of ORM N+1 patterns that were free when the engine was in-process.

Current limits of the server mode, so you can tell what it is not:

- **One database per server process.** There is no `USE db`; `serve` opens the
  directory you name and serves that one. Several databases mean several
  processes on different sockets or ports, each with its own memory budget.
- **No TLS**, as above.
- **Transactions are explicit and connection-bound.** Use `begin`,
  `query_in_txn`, `commit` and `rollback`, or the Python
  `SidecarClient.transaction()` wrapper. Disconnect and the 30-second remote
  deadline roll the transaction back.
- **Counters for operators**: `{"op":"stats"}` returns cumulative commit-phase
  timings (lock wait and hold, validation, WAL append, apply, the wait for the
  state write lock) and query-memory admission counters since the server
  opened the database; load tests diff two snapshots.
  Its `memory` object tells where the memory is: index deltas, maintenance,
  vector navigation caches and, on Linux, `allocator_in_use_bytes` and
  `allocator_retained_bytes`: resident memory that is free, which the allocator
  keeps to hand out again.
- **Allocator.** On Linux the executable carries jemalloc, and the server
  allocates what writes leave behind apart from what reads use and free, so
  that memory goes back to the system a fraction of a second after a query
  ends. `MALLOC_ARENA_MAX` and the other glibc settings have no effect on it;
  `_RJEM_MALLOC_CONF` does. `dirty_decay_ms:0` there gives the lowest peaks and
  costs throughput under load. Only the executable: the embedded library uses
  the allocator of its host process.
- **Supervision.** `{"op":"health"}` reports whether the database accepts
  writes (`writable`, and `fenced` with the reason when it does not) and
  `handler_panics`. An internal panic while serving a request closes only that
  connection; if it interrupted the engine mid-operation, the engine fences
  writes until it is reopened and keeps serving reads. In production run the
  server under a supervisor (systemd, Docker `restart:`) with
  `--exit-on-fence`, so a fenced server exits non-zero and the restart's
  reopen re-validates the WAL.
- **Connections are capped** (`--max-connections`, default 128) because each one
  costs a thread. Past the cap the server answers with a refusal rather than
  queueing. Over TCP, connections that have not authenticated yet are counted
  apart, up to as many again.
- **Disk.** `--min-free-mib <n>` refuses inserts and updates with code 19
  while less than that is free, and lets reads, deletes and `compact` through so
  space can be recovered. `--max-spill-mib <n>` caps the temporary files of all
  running queries. Embedded: `min_free_bytes` and `max_spill_bytes` when
  opening. Both protect by default: 64 MiB stay free (5% of a small disk), and
  temporary files may take half of the free disk. 0 disables either.
- **Maintenance.** One `compact` or `backup` at a time; another gets code 22
  meanwhile. `--max-backups <n>` refuses new backups once the directory holds
  that many entries. None is ever deleted for you.
- **Lighter backups.** `"search_indexes": false` in the `backup` request
  (`search_indexes=False` in Python) leaves the text and vector indexes out of
  the copy, which only declares them. Building them is most of the work of a
  backup, and `restore` builds them again in any case. Opening such a copy
  directly builds them then; read-only, it does so in memory.
- **Large requests** (over 256 KiB) are taken a few at a time, one per core and
  at least eight; the rest wait their turn.
- **Pool your connections.** A thread per connection is cheap until there are
  hundreds of them on a handful of cores. With five hundred concurrent users
  the shop simulation ran 62 % faster, with nine times better user-visible tail
  latency, forty per cent less CPU and no failed operations, purely by having
  the client keep thirty-two connections open instead of five hundred. Every
  connection pool already works this way; the server cannot do it for you,
  because its only alternative to executing a request is refusing the client.
- **`--memory-mib <n>`** scales the whole memory envelope from one number. The
  default envelope already grows with the machine (see *Memory* below), and
  raising it further mostly buys concurrency: it is the query pool that admits
  statements.
- **Frames are bounded.** Requests and responses are limited to 8 MiB and the
  compatibility `query` operation buffers at most 10,000 rows. Use
  `query_open/query_next/query_close`, Python `streaming_cursor()`, or Node
  `stream()` for larger unordered results.
- **Hostile clients are bounded.** Before authenticating, a line is limited to
  4 KiB (more if the configured token needs it). A wrong token is answered
  after 250 ms and the third one closes the connection; `stats` counts them as
  `auth_failures`. A request line must be completed within 30 seconds of its
  first byte, plus one second per 16 KiB received. Use a long random token:
  `openssl rand -hex 32`.

Never share a database directory over NFS or SMB instead of using the sidecar.
Durability relies on `fsync` plus atomic `rename`, and immutable index bases are
read through `mmap`; network filesystems provide neither reliably, and two
machines writing the same directory is not the ownership model.

## Types and literals

| Type | SQL literal | Example |
|---|---|---|
| `bool` | `TRUE` / `FALSE` | `TRUE` |
| `int` | 64-bit integer | `42`, `-7` |
| `float64` | decimal or integer | `3.14`, `3` |
| `text` | single-quoted string | `'hello'`, `'it''s ok'` (escape `''`) |
| `varchar(N)` | single-quoted string | stored as text; Unicode length is enforced |
| `longtext` | single-quoted string | alias of `text` |
| `enum('a','b')` | one declared string | stored as text; allowed values are enforced |
| `blob` | hex literal | `X'DEADBEEF'` |
| `timestamp` | string `'YYYY-MM-DD HH:MM:SS[.ffffff]'` (UTC) or integer (Unix microseconds) | `'2026-08-07 09:30:00'` |
| `date` | string `'YYYY-MM-DD'` (days since epoch internally) | `'2026-08-07'` |
| `time` | string `'HH:MM:SS[.ffffff]'` (microseconds since midnight) | `'09:30:00'` |
| `json` | string containing valid JSON (literal **and** bound text parameter are parsed the same way; a string that is not JSON is an error) | `'{"tags": ["a"], "n": 3}'` |
| `vector(N)` | string containing a JSON array of N numbers | `'[0.12, -0.5, 0.33]'` |
| null | `NULL` | `NULL` |

`date`, `time` and `timestamp` literals are truly validated: `'2026-02-30'` or `'25:00:00'` fail with a clear error. In WHERE, a string coerces automatically against date/time/timestamp columns: `WHERE day >= '2026-01-01'` or `WHERE at < '2026-08-07 18:00:00'` work without any cast syntax (and through [indexes](#how-the-planner-decides) too).

About `timestamp` (EliteSQL's "datetime"): it represents an instant in UTC microseconds. The literal accepts a space or `T` separator, an optional `Z` suffix, and a date-only form (`'2026-08-08'` = midnight UTC). There are no timezone offsets (`+05:00`): the engine stores instants; timezone presentation belongs to the application.

**Date differences**: computed in the application, and the representation makes them trivial — `date` is days since epoch, so subtracting two `Value::Date` values gives the difference in days directly (the engine already resolved leap years when parsing); `time` and `timestamp` subtract in microseconds. Inside a query, express "last N days" or "between dates" as ranges, which also use indexes when they cover a small part of the table:

```sql
SELECT * FROM orders WHERE order_date >= '2026-07-08'                      -- bound computed by the app
SELECT * FROM events WHERE day >= '2026-08-01' AND day < '2026-09-01'      -- indexable range
```

Arithmetic inside SQL (`date2 - date1` in projections or HAVING) is left for a future minimal-expressions phase.

Automatic coercions: an integer is valid for `float64` and `timestamp` columns. A string is valid for `json` only if it parses as JSON.

## The implicit primary key

Every table has an immutable physical [ULID](https://github.com/ulid/spec)
(26 characters, time-sortable). When a table does not declare `id`, SQL exposes
that ULID as its implicit `id text`. A table may instead declare its own `id`,
including `id int AUTO_INCREMENT PRIMARY KEY`; in that case `id` is the normal
declared SQL column and the physical ULID remains internal.

## CREATE TABLE

```sql
CREATE TABLE users (
  id        int AUTO_INCREMENT PRIMARY KEY,
  name      text NOT NULL,
  email     varchar(255),
  age       int,
  plan      enum('free', 'pro') NOT NULL DEFAULT 'free',
  created_at timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP,
  prefs     json,
  embedding vector(768)
)
```

- Columns are nullable by default; `NOT NULL` to require a value.
- `DEFAULT <literal>` supplies the value when a write omits the column. A `NOT NULL` column with a `DEFAULT` may therefore be omitted on INSERT; without one it is required.
- An `int` `AUTO_INCREMENT`/`GENERATED BY DEFAULT AS IDENTITY` column may be
  named `id`; `PRIMARY KEY` on that identity is accepted as MySQL-compatible
  spelling and creates a unique index. Its physical ULID remains internal.
- Generated identities start at 1, are positive and monotonic, but may contain
  gaps after rollback or conflict. Explicit imported values advance the
  durable high-water mark; deletes never cause reuse.
- Inline one-column `REFERENCES parent(unique_column)` supports `ON DELETE
  RESTRICT` (default) and `CASCADE`; the local index is created automatically.
  The target must be the implicit `id` or have a unique index, matching the
  child type. Nullable references accept `NULL`; self-references and cascading
  chains are supported. FK-required indexes and referenced schema objects
  cannot be dropped or renamed accidentally. Inline `UNIQUE` remains
  `CREATE UNIQUE INDEX`.
- `int` is the recommended integer spelling. `integer`, `bigint`, and `int64` are aliases for the same signed 64-bit type; they have identical storage and behavior. `smallint` and `int32` are not separate types.
- `varchar(N)`, `varchar`, `longtext` and `enum(...)` are compatibility text
  types; other unknown type names fail explicitly.

## CREATE INDEX

```sql
CREATE INDEX ON orders (user_id)          -- equality index
CREATE UNIQUE INDEX ON users (email)      -- uniqueness validated at every commit
CREATE UNIQUE INDEX idx_email ON users (email)  -- the name is optional
```

- One index per column; multi-column is not supported in V1.
- `NULL`s do not participate in uniqueness (several rows may have `email NULL`).
- Creating a unique index over data with existing duplicates fails.
- The planner uses indexes automatically on WHERE equalities and in JOINs.

## ALTER TABLE

```sql
ALTER TABLE users ADD COLUMN nickname text                      -- instant; older records read NULL
ALTER TABLE users ADD COLUMN plan text NOT NULL DEFAULT 'free'   -- backfills the records already stored
ALTER TABLE users DROP COLUMN age
ALTER TABLE users DROP COLUMN IF EXISTS age
ALTER TABLE users RENAME COLUMN age TO years
ALTER TABLE users RENAME TO people
```

The keyword `COLUMN` is optional after `ADD`, `DROP` and `RENAME`.

What each one costs, because the difference is large and worth knowing before you run it on a big table:

| Statement | Cost | What happens |
|---|---|---|
| `ADD COLUMN c T` (no `DEFAULT`) | catalog only — instant whatever the size of the table | no record is rewritten; those written earlier read `c` as `NULL` |
| `ADD COLUMN c T DEFAULT v` | one pass of writes over the table | records written earlier are backfilled with `v`, in batches, so memory stays flat |
| `ADD COLUMN c T NOT NULL DEFAULT v` | the same pass, plus enforcement at the end | `NOT NULL` is published only once every record has a value |
| `DROP COLUMN c` | a compaction | the values leave the stored records; any index on `c` is dropped with it |
| `RENAME COLUMN a TO b` | a compaction | column names live inside every record payload; any index on `a` follows the rename |
| `RENAME TO t2` | a compaction | records are keyed by table name on disk |

- `ADD COLUMN ... NOT NULL` without a `DEFAULT` is refused on a table that already holds records — there would be no value to give them. Give it a `DEFAULT`, or add it nullable and fill it with `UPDATE`.
- A `DEFAULT` added this way also applies to later writes that omit the column.
- Renaming onto a name that already exists (a table or a column) is refused, and so is dropping the only column of a table — drop the table instead.
- Changing a column's **type or nullability** is not supported. Do it explicitly, so the conversion is yours: add the new column, copy the values with `UPDATE`, drop the old one.

## DROP TABLE and DROP INDEX

```sql
DROP TABLE users
DROP TABLE IF EXISTS users

DROP INDEX ON users (email)             -- an index is identified by its column
DROP INDEX idx_email ON users (email)   -- the name is accepted and ignored, as in CREATE INDEX
DROP INDEX IF EXISTS ON users (email)
```

- `DROP TABLE` costs the same on one record or a billion. It unlinks the table from the catalog, which is what makes the drop durable: the records become unreachable immediately — a `SELECT`, a reopen, or a re-`CREATE TABLE` of the same name will never see them again. The **disk space** they occupied in existing segments is returned by the next compaction (`elitesql compact` or `Db::compact`).
- `DROP INDEX` only removes the index. The column and its values stay; queries fall back to a scan, and a dropped `UNIQUE` index stops rejecting duplicates.
- Index names are not stored (`CREATE INDEX` accepts one and derives its own), so an index is dropped the same way it is created: by table and column.
- Vector (ANN) and full-text indexes are created through the Rust API and dropped there too: `Db::drop_vector_index` and `Db::drop_text_index`. Dropping a vector index also deletes its persisted graph. A text index's analyzer (`language`) and `positions` are fixed when it is created; changing them is a drop and a new `create_text_index`.

### Schema changes and crashes

- Statements that only touch the catalog — `DROP TABLE`, `DROP INDEX`, `ADD COLUMN` without a default — are a single durable catalog write (temp file, fsync, rename, fsync of the directory). After a crash the change is either entirely there or entirely absent.
- Statements that must also rewrite data record what they are about to do in `ddl.json` before the first step. If the process dies halfway, the next read-write open replays the operation to completion before serving anything, and `elitesql check` reports it in the meantime as a warning. Every step is idempotent, so replaying one that already finished changes nothing. This is covered by a crash-injection test that SIGKILLs a process running schema changes in a loop and verifies the database always comes back with a consistent schema and every record intact.
- DDL is **not transactional and not versioned by MVCC**: a schema change applies to every reader at once, including open snapshots and transactions already in flight (whose commits then fail with `table not found`). As with any database, run schema changes when nothing depends on the old shape.
- A read-only handle rejects every DDL statement with `ReadOnly`, and does not replay a pending change.

The Rust API mirrors all of it: `drop_table`, `drop_index`, `drop_vector_index`, `drop_text_index`, `add_column`, `drop_column`, `rename_table`, `rename_column`.

## Maintenance and automatic compaction

Normal applications do not need to issue a compaction command. Automatic
compaction is enabled by default and is evaluated after checkpoints and when a
database is reopened. It runs on a single background worker and preserves every
version required by a live snapshot.

The default policy compacts when:

- at least 10,000 updates/deletes/replacements have accumulated **and** at
  least 25% of immutable segment bytes are estimated to be reclaimable;
- reclaimable segment space reaches 256 MiB, regardless of operation count; or
- 64 immutable segments have accumulated, including insert-only workloads.

Attempts are limited to one per minute to avoid maintenance thrashing. A
manual `elitesql compact app.esql` or `Db::compact()` ignores the automatic
thresholds and runs immediately. Advanced callers can tune
`DbOptions::auto_compaction`, disable it with
`AutoCompactionOptions::disabled()`, and observe it through
`Db::maintenance_stats()`.

## INSERT

```sql
INSERT INTO users (name, email, age) VALUES ('ana', 'ana@x.com', 30)

-- MySQL-compatible duplicate suppression and generated-value retrieval:
INSERT IGNORE INTO users (name, email) VALUES ('ana', 'ana@x.com')
  RETURNING user_id, id

-- Multi-row: one atomic commit. Returns the ids in order.
INSERT INTO users (name, age) VALUES ('bob', 25), ('eva', 41)

-- With an explicit id:
INSERT INTO users (id, name) VALUES ('u-admin', 'root')

-- The column list may be omitted; values then follow declaration order.
INSERT INTO users VALUES ('ana', 'ana@x.com', 30, NULL, NULL)
```

- The column list is recommended in application code because it remains stable when a schema evolves. If omitted, values map to every declared column in declaration order; the implicit `id` is not included and is still generated automatically.
- Unlisted columns take their `DEFAULT`, or `NULL` when they have none (an error if they are `NOT NULL` without a default).
- Returns `QueryOutput::Inserted { ids }` with the generated ULIDs or provided
  ids. With `RETURNING`, it instead returns the requested columns as rows.
- `INSERT IGNORE` and `ON CONFLICT DO NOTHING` suppress only duplicate physical
  ids and unique-index conflicts. Other schema, foreign-key and type errors are
  abort the whole statement. All rows that do not conflict are published in one
  atomic commit. Concurrent conflicts retry the entire statement; no prefix is
  committed before validation of the remaining rows.
- `INSERT ... SELECT` is not supported. `RETURNING` is supported only for
  `INSERT`, not for `UPDATE` or `DELETE`.

## SELECT

```sql
SELECT * FROM users
SELECT name, age FROM users
SELECT name AS who, age AS years FROM users
```

### WHERE

Operators: `=`, `!=` (or `<>`), `<`, `<=`, `>`, `>=`, `AND`, `OR`, `NOT`, parentheses, `IS NULL`, `IS NOT NULL`, `IN (...)`, `NOT IN (...)`.

```sql
SELECT name FROM users WHERE age >= 25 AND email IS NOT NULL
SELECT name FROM users WHERE age IN (25, 30, 41)
SELECT name FROM users WHERE (age < 18 OR age > 65) AND NOT name = 'admin'
SELECT name FROM users WHERE id = 'u-admin'        -- direct point lookup
```

NULL semantics: standard SQL three-valued logic, matching PostgreSQL and MySQL. A comparison involving `NULL` is `UNKNOWN` (neither true nor false), and a row is kept only when the predicate is `TRUE`.

```sql
WHERE email = NULL       -- never matches; use IS NULL
WHERE NOT age = 30       -- drops rows where age IS NULL: NOT UNKNOWN is UNKNOWN
WHERE age NOT IN (1, NULL)  -- always empty: the NULL might have been the match
WHERE age = 30 OR age IS NULL   -- how to include NULLs deliberately
```

A statement may hold up to 100,000 `AND`/`OR` terms in total; past that it
is rejected with an error. For long lists of values, prefer `IN (...)`.

`IS NULL` / `IS NOT NULL` are the only tests that always return a definite answer. `AND`/`OR` follow the usual tables: `FALSE AND UNKNOWN` is `FALSE`, `TRUE OR UNKNOWN` is `TRUE`, and everything else touching `UNKNOWN` stays `UNKNOWN`. `HAVING` applies the same rule, so a group whose aggregate is `NULL` does not pass.

### ORDER BY, LIMIT, OFFSET

```sql
SELECT name, age FROM users ORDER BY age DESC, name ASC LIMIT 10 OFFSET 20
```

`ORDER BY` is memory bounded. Once its working set reaches
`DbOptions::memory.query_working_bytes`, EliteSQL writes sorted temporary runs
and merges them. With `LIMIT`/`OFFSET`, each run keeps only the potentially
useful top-k rows. Temporary runs are deleted on both success and error.

For large unordered result sets, use `Db::query_cursor` so rows are decoded and
returned in batches instead of building one `Vec` containing the whole result:

```rust
use elitesql_core::{Db, DbOptions, MemoryOptions};

let db = Db::open_with("app.esql", DbOptions {
    memory: MemoryOptions {
        total_memory_bytes: 568 * 1024 * 1024,
        query_pool_bytes: 240 * 1024 * 1024,
        query_working_bytes: 16 * 1024 * 1024,
        index_delta_pool_bytes: 128 * 1024 * 1024,
        maintenance_pool_bytes: 128 * 1024 * 1024,
        reserved_memory_bytes: 8 * 1024 * 1024,
        scan_batch_rows: 512,
        spill_directory: None,
    },
    ..DbOptions::default()
})?;

let mut rows = db.query_cursor(
    "SELECT id, name FROM users WHERE active = true LIMIT 10000"
)?;
while let Some(row) = rows.next() {
    consume(row?);
}
```

The cursor currently covers single-table `SELECT` with `WHERE`, projection,
`OFFSET` and `LIMIT`. `Db::query` remains compatible and uses bounded spill for
single-table sorting and high-cardinality aggregation. `query_memory_stats()`
reports cumulative spill files, spill bytes and the largest estimated operator
buffer for the open handle.

`NULL`s sort first. `LIMIT`/`OFFSET` apply after sorting and may be bound using
`?`, `%s` or `%(name)s`; their value must be a non-negative `int64`.

### Collation: how text is ordered

`ORDER BY` on a `text` column is alphabetical, not byte order. UTF-8 byte order
would be the wrong answer for anything a person reads: `ñ` and every accented
vowel encode above `z`, and every uppercase ASCII letter encodes below every
lowercase one.

```sql
SELECT n FROM c ORDER BY n
-- acción, arbol, Ávila, nube, Ñandú, ñu, Zebra
```

The comparison has three levels, each consulted only when the previous one ties:

1. **base letter** — accents removed and case folded, so `Ávila` sorts among the
   a's instead of after `z`;
2. **diacritic** — so `animo` and `ánimo` land next to each other;
3. **case** — lowercase, then capitalized, then all caps.

`ñ` is not treated as an accented `n`: it is a letter of its own between `n` and
`o`, so `nube` sorts before `ñu`, as Spanish, Galician and Basque require. This
is a deliberate departure from the language-neutral Unicode default, where `ñu`
would come first.

Two collations exist. Name one per key, on either side of `ASC`/`DESC`:

| Collation | Order |
|---|---|
| `unicode` (default) | base letter, then diacritic, then case |
| `binary` | raw UTF-8 bytes |

```sql
SELECT n FROM c ORDER BY n COLLATE binary          -- Zebra, arbol, Ávila, ñu
SELECT a, b FROM t ORDER BY a, b COLLATE binary    -- one collation per key
```

What collation does **not** touch is equality. `=`, `IN`, `find_eq`, unique
indexes and the secondary index all compare exact bytes, so `'Ávila' = 'avila'`
is false and a unique index still rejects only exact duplicates. Ordering is a
presentation question; identity is not, and making them disagree would let the
SQL layer and the index reach different conclusions about the same row.

Known limits, since a collation that quietly gets a language wrong is worse than
one that says so: languages that give some *other* letter its own place in the
alphabet are not tailored — Swedish, Danish and Norwegian sort `å ä ö` after
`z`, Czech treats `ch` as one letter, Polish separates `ł`, Turkish separates
dotless `ı`. Ligatures and `ß` compare as one letter rather than expanding
(`ß` as `s`, not `ss`). Text outside the Latin scripts compares by code point:
deterministic, but not linguistic.

## Memory and resource limits

The three allocatable database-wide pools and the emergency reserve are shared
across all clones of `Db` and all sidecar clients. A statement reserves query
memory according to what it can materialize: a key-bounded statement (a lookup
by physical id or through a unique index, a small `INSERT`, DDL, `EXPLAIN`)
reserves 256 KiB; a single-table statement driven by an equality on a
non-unique column, a two-table join probed through an index, and text/vector
searches reserve one eighth of `query_working_bytes`; scans, sorts over
unbounded input, aggregates and hash joins reserve the whole
`query_working_bytes`, which is also their spill threshold. Full-budget
statements may only occupy three quarters of the pool, so a few long scans
cannot starve point lookups. If no permit is available the statement waits
with backpressure. Mutable primary, secondary, text and vector state is charged
to the index-delta pool and is published/remapped when the pool fills.
Checkpoints, index construction and compaction serialize through the
maintenance pool. The reserve is never lent to normal work. Inspect
current/peak usage, waits and consolidations with `Db::global_memory_stats()`.

One operation that cannot ever fit—such as an oversized transaction, vector
`top_k`, or vector-index build—returns `Error::MemoryLimit`. Split it into
batches or raise the corresponding pool. `Db::query()` results already handed
to the caller and clean reclaimable mmap pages are outside this accounting;
use `query_cursor()` to avoid owning an unbounded result vector.

For sustained ingestion, more memory helps only when assigned to the relevant
work: `memtable_max_bytes` delays automatic checkpoints,
`index_delta_pool_bytes` permits larger mutable index deltas, and
`maintenance_pool_bytes` gives construction/merge work a larger bounded
workspace. Increasing `query_pool_bytes` alone does not make inserts faster.
The default envelope assigns 128 MiB each to mutable indexes and maintenance.
This retains the complete measured 100K x 64-dimensional HNSW graph across
restart; smaller envelopes remain an explicit deployment choice.

**The query pool scales with the machine.** What it bounds is how many
statements run at once, so it defaults to 24 MiB per core, between 64 and
512 MiB, and the envelope grows to hold it: 240 MiB and 568 MiB on a ten-core
machine. It is a ceiling the governor accounts against, not an allocation —
raising it fourfold on the shop simulation moved peak resident memory from
149–190 MiB to 184–259 and throughput at 500 in-flight requests by 35 %,
because statements had been queueing for a reservation before anything else.
Below about fifty in-flight statements the larger pool is worth a few per cent
less throughput, which is the trade the default takes.

`query_admission_timeout_ms` bounds waiting for query memory (default 5000 ms).
Unconsumed cursors hold no query reservation; buffered cursor rows retain an
estimate of their actual bytes, released on exhaustion, close or cancellation.
Backup, restore counting and CLI export process byte-bounded batches.
`scan_batch_at_bytes` rejects a single row exceeding its batch budget without
advancing a caller's continuation key.

These budgets are admission and estimated working-memory limits, not a hard
RSS ceiling. Nested JSON allocations and ownership transfers are accounted;
frozen maintenance ownership may temporarily exceed its pool and is reported
without clamping. Returned values, transport buffers, allocator overhead,
thread stacks and resident mapped pages contribute additional process memory.
External sort merges at most 32 runs per pass using a heap, and uses a top-k
heap when `LIMIT + OFFSET` fits. Its telemetry includes merge buffers and heads;
very small budgets still need at least two merge heads and one encoded row,
which can exceed the nominal operator budget for wide rows.

Crossing the memtable threshold freezes the current primary delta and flushes it on a
dedicated worker while later commits use a fresh active delta. Both generations
remain queryable. The frozen generation consumes the maintenance pool rather
than duplicating memory outside the configured envelope; if the new active
delta fills before publication, writers wait with backpressure. `checkpoint()`,
DDL, compaction and database close are barriers. The WAL is cut at a complete
commit boundary and its later tail is copied into the newly published WAL, so
the overlap does not weaken crash recovery. Equality, BM25 and vector overlays
use their own background freeze: the immutable frozen generation remains
queryable, later commits update a new active overlay, and run/HNSW serialization
happens without the commit mutex. Publication briefly serializes only the
validated file and manifest swap. Frozen memory is owned by the maintenance
permit, so writers receive bounded backpressure if they outpace publication.

For sustained transactional ingest on machines where a 512 MiB envelope is
acceptable, use the larger preset:

```rust
let options = DbOptions::ingest_performance();
let db = Db::open_with("app.esql", options)?;
```

The preset retains the 64 MiB query pool, assigns 192 MiB each to mutable index
deltas and maintenance, and raises the memtable target to 128 MiB. It is
intentionally opt-in. The published 10M-row comparison used the former 256 MiB
preset versus the former 128 MiB default and therefore does not measure these
current profiles.

The historical isolated 10M-row reference run reached 16/64 MiB in the query
pool, 22.81/24 MiB in the index-delta pool and 32/32 MiB in maintenance. macOS
reported a 65.56 MiB peak physical footprint. Max RSS was higher because clean
mapped pages are counted when touched even though the OS can reclaim them.

An index does not have to fit entirely in heap memory. The primary directory is
a generation-bound set of immutable checksummed paged runs mapped read-only,
plus a bounded recent delta. Primary runs use fanout 16 and copy checksummed V3
pages directly when the promoted key ranges do not overlap. V3 also protects
navigation metadata before any lookup can report that a key is absent. Older
V1/V2 runs have their boundaries verified against checksummed entries on open.
Equality and BM25
use fanout 8 with versioned additions and tombstones, preventing an older value
or posting from reappearing after update/delete. A checkpoint publishes only
each current delta and the background worker performs promotions. Persisted HNSW
vector bases are also searched directly through `mmap`; new vectors remain in a bounded
mutable delta that is frozen into an immutable mapped run under pressure. This
applies equally to 256-, 768- and 1000+-dimensional vectors. EliteSQL does not
require PCA or another dimensional reduction; canonical vectors remain exact,
and int8 quantization is an explicit optional index setting.

Writable recovery recreates missing/stale primary and sorted derived indexes
with bounded external runs. Read-only recovery never modifies the database: it
uses a current mmap index when available and returns `Error::MemoryLimit` if a
required resident fallback cannot fit `index_delta_pool_bytes`.

## Sorted bulk import

For an initial or append-only import with explicit text IDs already in strict
ascending order, use the Rust API directly:

```rust
let inserted = db.bulk_insert_sorted("events", records)?;
```

Every `Record` must contain a non-empty text `id`; IDs must be strictly greater
than both the preceding input ID and any existing ID in the table. The table
must not have equality, BM25 or vector indexes yet—create those after loading.
The loader validates and streams records under the maintenance budget, writes
one canonical segment and one primary run, and publishes the entire batch at
one commit version. Bad ordering or schema data returns an error without
partially publishing the batch. This API is intentionally specialized; normal
transactions remain the correct path for unsorted or indexed writes.

## JOINs

Supported: `INNER JOIN` (or `JOIN`), `LEFT JOIN`, `RIGHT JOIN`. The `ON` condition is exactly one column equality; extra filters go in `WHERE`.

For a single `INNER`/`LEFT JOIN` whose new side has an index on the join key,
EliteSQL streams the left side and performs bounded index probes. A following
`ORDER BY` uses the same spill budget described above. Other equality joins use
a partitioned Grace Hash Join: both sides spill into bounded partitions,
oversized partitions are repartitioned recursively, and a highly skewed key
falls back to bounded block probing. `LEFT`/`RIGHT` match flags live in temporary
files instead of growing with the relation. As with every convenience API, the
final rows returned by `Db::query` remain caller-owned; use a cursor where the
query shape supports it when the result itself is unbounded.

```sql
-- A user's orders, using the orders.user_id index:
SELECT u.name, o.amount
FROM users u
INNER JOIN orders o ON o.user_id = u.id
WHERE u.email = 'ana@x.com'
ORDER BY o.amount DESC

-- LEFT JOIN: users without orders appear with NULL:
SELECT u.name, o.amount FROM users u LEFT JOIN orders o ON o.user_id = u.id

-- Chained joins:
SELECT u.name, o.amount, t.tag
FROM users u
JOIN orders o ON o.user_id = u.id
JOIN tags t   ON t.order_id = o.id
```

- Table aliases with or without `AS` (`users u` or `users AS u`).
- With more than one table, repeated columns (like `id`) must be qualified: `u.id`. `SELECT *` returns qualified headers (`u.id`, `o.amount`).
- `RIGHT JOIN` preserves the right table (internally a LEFT with roles swapped).
- `FULL OUTER JOIN` and `CROSS JOIN` are not supported.
- A join's intermediate rows may not exceed `total_memory_bytes`: past it the
  query fails with `MEMORY_LIMIT` (16). The usual cause is a key repeated many
  times on both sides.

## Aggregates, GROUP BY and HAVING

Functions: `COUNT(*)`, `COUNT(col)`, `SUM(col)`, `AVG(col)`, `MIN(col)`, `MAX(col)`.

```sql
-- Global aggregate: always returns exactly one row.
SELECT count(*), sum(amount), avg(amount) FROM sales

-- Per group, with group filtering and ordering by alias:
SELECT region, count(*) AS n, sum(amount) AS total
FROM sales
WHERE amount > 0
GROUP BY region
HAVING sum(amount) >= 300
ORDER BY total DESC
LIMIT 10

-- Composes with joins:
SELECT g.country, sum(s.amount) AS total
FROM sales s JOIN regions g ON g.name = s.region
GROUP BY g.country
```

### Grouping by month, week, day or hour

`date_trunc('unit', column [, 'offset'])` gives the start of the period a
`timestamp` or `date` falls in. Repeat the call in GROUP BY, or group by its
alias:

```sql
SELECT date_trunc('month', at, '-05:00') AS month, count(*) AS n
FROM mentions
WHERE at >= '2026-01-01 05:00:00' AND at < '2027-01-01 05:00:00'
GROUP BY month
ORDER BY month
```

- Units: `minute`, `hour`, `day`, `week` (starts on Monday), `month`, `quarter`, `year`.
- The optional offset says where days begin: `'-05:00'` means five hours behind
  UTC. Without it, UTC. It is a fixed difference, so for a place with daylight
  saving time group the two halves of the year apart; zone names
  (`'America/Lima'`) are an error.
- A `timestamp` gives the instant the period starts (`2026-02-01 05:00:00` UTC
  for February with `'-05:00'`); a `date` gives a `date` and takes no offset.
  NULL gives NULL.
- The unit and the offset are written in the statement, not as parameters.
- It works only in SELECT and GROUP BY of a grouped query. In WHERE use a range
  on the column. Periods without rows do not appear.
- GROUP BY also accepts the alias of a SELECT column. A table column with the
  same name wins, as in PostgreSQL.

NULL semantics (standard SQL):

- `COUNT(*)` counts rows; `COUNT(col)` ignores NULLs.
- `COUNT(DISTINCT col)` ignores NULLs and uses the bounded external sorter for
  a global aggregate.
- `SUM`/`AVG`/`MIN`/`MAX` ignore NULLs; over an empty set they return NULL.
- NULLs group together in GROUP BY.
- An integer `SUM` overflows with an explicit error (no wrapping); mixing `int` and `float64` promotes to `float64`. `AVG` always returns `float64`.

Rules:

- Every non-aggregated column in the SELECT must appear in GROUP BY.
- `SUM`/`AVG` require `int` or `float64` columns.
- HAVING may only reference grouped columns and aggregates (the aggregate does not need to appear in the SELECT).
- In aggregate queries, ORDER BY references output names or aliases (`ORDER BY total DESC`), not function calls: give the aggregate an alias.
- Aggregates live only in SELECT and HAVING (in WHERE, use... HAVING).
- Not supported: nested aggregates and general expressions inside aggregates.

## UPDATE

```sql
UPDATE users SET age = 31 WHERE id = 'u-admin'
UPDATE users SET email = NULL, age = 0 WHERE age > 100
UPDATE users SET credits = credits - 1 WHERE user_id = 7 AND credits >= 1
```

- `SET` accepts literals and self-column numeric `+`, `-`, `*`, `/` with
  checked overflow and division by zero.
- Without `WHERE` it affects every row.
- Returns `QueryOutput::Affected(n)`.

## DELETE

```sql
DELETE FROM orders WHERE amount < 100
DELETE FROM orders          -- every row
```

Returns `QueryOutput::Affected(n)`. Live snapshots keep seeing the deleted rows until they are released.

## Vectors: storing and searching embeddings

A `vector(N)` column holds an embedding of exactly N `float32` components. Storing them is SQL; **searching** them is the Rust API or a binding — there is no SQL function for it yet (see [Outside the V1 subset](#outside-the-v1-subset)).

### 1. Declare the column and index it

```sql
CREATE TABLE docs (
  title     text NOT NULL,
  lang      text,
  embedding vector(4)          -- in production: 768, 1024, 1536...
)
```

The column stores vectors on its own. To *search* them you need an ANN (HNSW) index, created through the API:

```rust
use elitesql_core::{Db, VectorIndexOptions};

let db = Db::open_or_create("app.esql")?;
db.create_vector_index("docs", "embedding", VectorIndexOptions::default())?;
```

It is built from the records already stored, so you may create it before or after loading data.

### 2. Insert a vector

In SQL the literal is a **string containing a JSON array** (the same shape as the type table above):

```sql
INSERT INTO docs (title, lang, embedding)
VALUES ('hello', 'en', '[0.1, 0.2, 0.3, 0.4]')

-- Multi-row, one atomic commit:
INSERT INTO docs (title, lang, embedding) VALUES
  ('hola',    'es', '[0.11, 0.19, 0.31, 0.39]'),
  ('bonjour', 'fr', '[-0.9, 0.05, 0.2, 0.1]')
```

The dimension is part of the type and is validated on every write:

```
INSERT INTO docs (title, embedding) VALUES ('bad', '[1.0, 2.0]')
  → schema violation: column 'embedding' expects vector<float32, 4>, got dimension 2

INSERT INTO docs (title, embedding) VALUES ('bad', 'nope')
  → sql error: invalid vector literal for 'embedding' (expected a JSON array of numbers)
```

In real code the embedding comes from a model as a `Vec<f32>`, so you insert it through the API and skip the string round-trip:

```rust
use elitesql_core::{Record, Value};

let embedding: Vec<f32> = model.embed("guten tag");   // your embedding model
let mut record = Record::new();
record.insert("title".into(), Value::Text("guten tag".into()));
record.insert("lang".into(), Value::Text("de".into()));
record.insert("embedding".into(), Value::Vector(embedding));
let id = db.insert("docs", record)?;
```

### 3. Search

```rust
use elitesql_core::VectorSearchOptions;

let query: Vec<f32> = model.embed("hi");
let hits = db.search_vector("docs", "embedding", &query, 3, &VectorSearchOptions::default())?;
for hit in &hits {
    println!("{:.4}  {:?}", hit.distance, hit.record["title"]);
}
```

Each hit carries `id`, `distance` and the full `record`, closest first:

```
0.0000  Text("hello")
0.0006  Text("guten tag")
0.0007  Text("hola")
```

**Lower distance = closer.** With `Cosine` (the default) the distance is `1 - cosine_similarity`: `0` is identical, `1` orthogonal, `2` opposite. `Dot` is `1 - dot_product` (use it with normalized vectors), and `L2` is the plain Euclidean distance.

Deleted records never appear in the results, and the search only sees committed data.

### 4. Filter by metadata

`filter` applies equality constraints on the record's other columns — the ANN search over-fetches until enough hits pass it, so you still get up to `top_k` results:

```rust
let mut filter = Record::new();
filter.insert("lang".into(), Value::Text("es".into()));

let hits = db.search_vector(
    "docs",
    "embedding",
    &query,
    5,
    &VectorSearchOptions {
        ef_search: Some(128),   // wider beam: better recall, slower
        filter: Some(filter),
    },
)?;
```

`ef_search` defaults to `max(64, 2 * top_k)`. Raise it when recall matters more than latency.

### 5. Index options

```rust
use elitesql_core::{IndexingMode, VectorIndexOptions, VectorMetric};

db.create_vector_index(
    "chunks",
    "embedding",
    VectorIndexOptions {
        metric: VectorMetric::Cosine,   // Cosine | Dot | L2
        mode: IndexingMode::Async,      // Sync (default) | Async
        m: 24,                          // HNSW connections per node (12–48)
        ef_construction: 200,           // build beam width (100–400)
        quantized: true,                // int8 in-index vectors: ~4x less memory
    },
)?;
```

- `Sync` makes a vector searchable as soon as the commit returns. `Async` lets the commit return before the vector enters the graph — faster bulk loading, at the cost of a short window where it is not yet searchable. Call `db.wait_vector_indexing()` to close that window (after a bulk load, before searching).
- `metric` is fixed when the index is created: to change it, drop the index and create it again.
- The graph is a **derived** structure: it is persisted for fast opens (the base graph plus every immutable run published while the database ran, listed in a small run manifest), but always rebuildable from the records — it is rebuilt on compaction, and after a crash if its files are unusable. Losing it never loses data. The maintenance worker merges comparably sized runs in the background so a long-lived index searches a few runs, not one per publication; `db.wait_for_vector_run_merge()` blocks until the currently eligible merges have published, and `maintenance_stats()` reports `vector_runs`, `vector_run_merges` and `vector_run_metadata_bytes`.
- `db.drop_vector_index("docs", "embedding")` removes the index and its persisted graph; the column and its vectors stay.

### From the bindings

Same operations, same names. Python:

```python
import elitesql

db = elitesql.EliteSQL("app.esql")
db.query("CREATE TABLE docs (title text NOT NULL, lang text, embedding vector(4))")
db.create_vector_index("docs", "embedding", metric="cosine")
db.query("INSERT INTO docs (title, lang, embedding) VALUES ('hello', 'en', '[0.1, 0.2, 0.3, 0.4]')")

for hit in db.search_vector("docs", "embedding", [0.1, 0.2, 0.3, 0.4], top_k=5):
    print(round(hit["distance"], 4), hit["record"]["title"])
# 0.0 hello
```

`search_vector(table, column, vector, top_k=10, ef_search=None, filter=None)` returns a list of `{"id", "distance", "record"}`; vectors come back as lists of floats. `search_text(table, column, query, top_k=10, filter=None, columns=None, match_all=False, highlight=None)` (see [Full-text search](#full-text-search-bm25) for the query syntax, range filters and fragments) takes a `columns` list that says what each hit should carry: a hit otherwise carries the whole row, indexed text column included, which for a caller that ranks and then reads one field is most of what a result costs. `columns=[]` returns ids and scores alone. The Node binding and the `elitesql serve` sidecar expose the same `search_vector` / `create_vector_index` / `search_text` / `search_hybrid` operations.

### What SQL can and cannot do with a vector

```sql
SELECT title, embedding FROM docs WHERE title = 'hello'   -- ✅ returns the vector
UPDATE docs SET embedding = '[0.5, 0.5, 0.5, 0.5]' WHERE title = 'hello'  -- ✅
SELECT * FROM docs WHERE embedding = '[0.1, 0.2, 0.3, 0.4]'  -- ❌ vectors are not comparable
SELECT * FROM docs ORDER BY distance(embedding, '[...]')     -- ❌ no such function yet
```

Comparing or ordering by a vector fails with an explicit error. Nearest-neighbour ranking is `search_vector`; combining it with BM25 text ranking is `search_hybrid` (Reciprocal Rank Fusion). Both live in the API for now, and a SQL surface for them is a later phase.

## Full-text search (BM25)

A text index is an inverted index ranked with BM25 (`k1 = 1.2`, `b = 0.75`). It
follows committed rows like any other index, survives crashes the same way, and
is searched through the API (`search_text`, `search_hybrid`), not SQL.

### 1. Create the index and pick an analyzer

```python
db.create_text_index("segments", "text")                                   # default analyzer
db.create_text_index("segments", "text", language="es")                    # Spanish, with positions
db.create_text_index("segments", "text", language="es", positions=False)   # Spanish, no positions
```

```rust
use elitesql_core::{TextAnalyzer, TextIndexOptions};
// Spanish with positions (what the bindings do for language="es"):
db.create_text_index_with("segments", "text", TextIndexOptions::for_analyzer(TextAnalyzer::Spanish))?;
// or spell both out:
db.create_text_index_with("segments", "text", TextIndexOptions {
    analyzer: TextAnalyzer::Spanish,
    positions: false,
})?;
```

Node: `client.createTextIndex('segments', 'text', { language: 'es' })` (and
`positions: false` to leave them out). Sidecar / C ABI JSON:
`{"op": "create_text_index", "table": "segments", "column": "text", "language": "es"}`,
with an optional `"positions"`. `positions` defaults to on with a language and
off without one (see [Phrases and positions](#3-phrases-and-positions)).

The analyzer decides how text becomes terms, for the rows when they are indexed
and for the query when it is searched:

| | default (`language=None`) | Spanish (`language="es"`) |
| --- | --- | --- |
| Split | on anything that is not a letter or digit | same |
| Kept pieces | 2 to 64 bytes | same, measured after folding |
| Case | lowercased | lowercased |
| Accents | kept (`elección` ≠ `eleccion`) | folded with the [collation](#collation-how-text-is-ordered)'s table; `ñ` stays its own letter (`año` ≠ `ano`) |
| Stop words | none | Snowball's Spanish list (the one PostgreSQL's `spanish` configuration uses), except `estado`/`estados`/`estada`/`estadas`, which are content in news text |
| Stemming | none | Snowball Spanish |
| `Elecciones en el Perú` | `elecciones`, `en`, `el`, `perú` | `eleccion`, `peru` |

So on a Spanish index the query `eleccion peru` finds `Elecciones en el Perú`,
and `organizacion`, `organización` and `organizaciones` are one term.

The Snowball stemmer runs on folded text, so a stem never depends on whether the
writer or the searcher typed accents. Its suffix tables are therefore the
published ones with accents removed, minus the accented verb endings whose bare
spelling is a common noun ending (`-ía`, `-ías`, `-ió`, `-era`, `-ería`,
`-aría`, `-ís`…): folded, those would have split `precio`/`precios`,
`primera`/`primero` or `propia`/`propio`. Some verb forms therefore stem apart
from their infinitive (`decidió` → `decidi`, `decidir` → `decid`); nouns and
adjectives, which is what people search news for, stay together. Diminutives and
derived adjectives keep their own stem (`peruano` is not `peru`).

The choice is fixed for the life of the index: changing it means
`drop_text_index` and creating it again. It is recorded twice on disk: in the
catalog (`"analyzer": "spanish"`, `"positions": true`, both omitted for the
defaults, so a catalog with only default indexes is unchanged) and in the format
entry of every index file (`ESQLTID2` for a default index, as before;
`ESQLTID3 analyzer=es positions=1` otherwise). A file that disagrees with the
catalog is never read as the other analyzer: the index is rebuilt from the rows.
Releases before this one do not know the Spanish analyzer: one of them opening
such a database rebuilds that index from the rows with the default analyzer
(searches then behave as a default index), and this release rebuilds it as
Spanish again on its next open. A catalog DDL made by the older release drops
the setting for good.

### 2. Query syntax

| Query | Meaning |
| --- | --- |
| `eleccion peru` | words |
| `"elecciones en el Perú"` | a phrase: its words consecutive and in order. Stop words keep their place, so it matches `Elecciones en el Perú` but not `elecciones del Perú` |
| `-lima`, `-"paro de transportistas"` | exclude rows containing the word or phrase |
| `congreso OR parlamento` | either; `OR` must be in capitals (lowercase `or` is a word) |

How the clauses combine depends on `match_all`:

- `match_all=False` (default): a row matching **any** clause is a result, and
  BM25 ranks rows that contain more of the query higher. A query without quotes,
  `-` or `OR` takes exactly the path it always took, with the same scores.
- `match_all=True`: **every** clause, or every `OR` group, must match: the
  semantics of PostgreSQL's `websearch_to_tsquery` and of SQLite FTS5.

```python
db.search_text("segments", "text", "eleccion peru", match_all=True)
db.search_text("segments", "text", '"estado de emergencia" lima OR callao -simulacro', match_all=True)
```

The score is the BM25 sum over the non-excluded words a row contains (phrase
words included). A query made only of stop words, or only of exclusions, returns
nothing: there is no word to rank by. There are no parentheses (`(a OR b) c` is
read as `a OR b`, `c`), and a query may use at most 64 distinct terms.

### 3. Phrases and positions

A phrase needs to know where words are. An index with positions stores each
term's positions in the document next to its posting (as varint gaps), and
answers phrases from the index. Without positions a phrase still works: candidates that
contain every word of the phrase are checked against their stored text, and only
those that would enter the top-k are read.

Measured cost on 100,000 synthetic Spanish radio-transcript rows of 40–80 words
(`cargo bench -p elitesql-core --bench text_search`, Apple Silicon):

| | default analyzer | `es`, `positions=False` | `es` (positions on) |
| --- | ---: | ---: | ---: |
| Index size | 256.7 MB | 146.5 MB | 149.9 MB (+2.3 %) |
| Insert 100,000 rows into an indexed table | 23.2–24.0 s | 16.7 s | 17.3 s (+3.6 %) |
| `create_text_index` over 100,000 rows | 21.1–22.0 s | 14.0 s | 14.2 s (+1.7 %) |
| Phrase `"elecciones congreso"`, p50 | 17.9 ms | 26.5 ms | 24.8 ms |
| Words `elecciones congreso`, p50 | 22.4 ms | 27.1 ms | 27.8 ms |

Positions cost about 2 % of index size and 2–4 % of build time, and make
phrases cheaper, so **a language index stores them unless you pass
`positions=False`**. A default-analyzer index does not (pass `positions=True`
to get them): its files stay in the historical format. The Spanish index is
smaller and faster to build than the default one (stop words are half of the
words), while a query over the same words is somewhat slower: a stem gathers
every form (`eleccion` is `elección` and `elecciones`, `congres` is `congreso`
and `congresista`), so its posting list is longer.

### 4. Filters: equality and ranges

`filter` maps a column to a value (equality, as before) or to a range:

```python
import datetime as dt
t0 = dt.datetime(2026, 12, 1, tzinfo=dt.timezone.utc)
db.search_text("segments", "text", "huaico", filter={
    "station": "rpp",                                                  # =
    "started_at": {">=": t0, "<": t0 + dt.timedelta(days=1)},          # >=, <
})
db.search_text("segments", "text", "huaico",
               filter={"started_at": {"between": (t0, t0 + dt.timedelta(days=7))}})   # BETWEEN, inclusive
```

Operators: `>=`, `>`, `<=`, `<`, `between` (a `(low, high)` pair, both
inclusive). Several operators on one column are combined with AND. Values
compare as in a SQL `WHERE`: integers and floats against each other, timestamps,
dates and times also against their text form (`"2026-12-01T00:00:00Z"`); a row
whose value is NULL, missing or not comparable does not pass. A dict whose keys
are not all operators is still an equality value (a JSON column).

In Rust: `TextSearchOptions { ranges: vec![RangeFilter::between("started_at", a, b)], .. }`
with `RangeFilter::{at_least, greater_than, at_most, less_than, new}`. Node and
the sidecar take the same JSON shape: `{"started_at": {">=": a, "<": b}}`,
`{"started_at": {"between": [a, b]}}`.

Filters are checked on the candidates in ranking order, as equality filters
always were: a very selective filter over a common word reads more candidates
before it finds `top_k` that pass. The same `filter` works in `search_vector`
and `search_hybrid`, where it applies to both rankings.

### 5. Highlighted fragments

Only when asked, each hit gets a `snippet`: a fragment of the indexed column,
at most `max_words` words, chosen to contain the most distinct query words and
centred on them, with every matching word marked:

```python
hits = db.search_text("segments", "text", "eleccion peru", columns=[], highlight=True)
hits[0]["snippet"]   # '<b>Elecciones</b> en el <b>Perú</b>: el jurado electoral publicó resultados'
db.search_text("segments", "text", "huaico", highlight={"start": "[", "stop": "]", "max_words": 20, "ellipsis": "..."})
```

Defaults: `<b>`, `</b>`, 35 words (as `ts_headline`), `…` where text was cut.
The fragment is **not** HTML-escaped: escape it before inserting it into a page,
or choose markers your renderer understands. The indexed column is read for the
fragment even with `columns=[]`, and not returned. Rust:
`TextSearchOptions { highlight: Some(HighlightOptions::default()), .. }` and
`TextHit::snippet`; Node: `highlight: true` or `{ start, stop, maxWords, ellipsis }`.

### 6. Hybrid search

`search_hybrid(table, text=(column, query), vector=(column, embedding), filter=..., match_all=...)`
fuses the BM25 and the vector rankings with Reciprocal Rank Fusion (`k = 60`).
The text side understands the same query syntax, `match_all` applies to it, and
`filter` (equality and ranges) applies to both sides.

## How the planner decides

Heuristic, no cost model:

1. `WHERE id = '...'` → direct point lookup; `WHERE id IN (...)` → one point
   lookup per listed id (`POINT LOOKUPS` in `EXPLAIN`).
2. Equality on an indexed column → index lookup.
3. Range (`>`, `>=`, `<`, `<=`) on an indexed `int`, `timestamp`, `date` or
   `time` column → only the rows in the range, when they are at most a quarter
   of the table (`INDEX RANGE` in `EXPLAIN`). A wider range reads the whole
   table, which is faster by then. With an equality on another indexed column,
   the one that matches fewer rows is used. Tables under some 500 rows, `text`
   and `float` columns, composite indexes and statements inside an explicit
   transaction do not use ranges.
4. `IN (...)` on an indexed `int`, `text`, `bool`, `timestamp`, `date` or
   `time` column → one index lookup per listed value (`INDEX LOOKUPS` in
   `EXPLAIN`), under the same limits as a range: at most a quarter of the
   table, and as many listed values. The narrowest of the lists and the range
   is used. A list with a value that does not fit the column (`5.5` in an
   `int`) scans. `NOT IN` never uses an index.
5. Any other filter → full scan + filter. `UPDATE` and `DELETE` stream the
   scan in bounded batches; only the rows they change are held, by their
   transaction.
6. Single-table filters are pushed **below** the join.
7. Joins: when the new side has a useful equality index (including `id`), bounded index probes; otherwise a partitioned Grace Hash Join using the query spill budget.

Practical rule: **index your join columns** (`orders.user_id`) and your frequent lookup columns.

## EXPLAIN

`EXPLAIN <select>` prints the plan and does not run the query:

```sql
EXPLAIN SELECT u.name, o.total FROM users u
JOIN orders o ON o.user_id = u.id
WHERE u.age > 30 AND o.total > 100;
```

```
JOIN INNER (index nested-loop)
  on: u.id = o.user_id
  streamed: no joined rows are materialized
  SCAN u
    filter: u.age > 30
  INDEX PROBE o.user_id = u.id
    filter: o.total > 100
```

The plan is not a prediction: the executor reads its access path and join strategy from the same functions EXPLAIN does. Only `INDEX RANGE` and `INDEX LOOKUPS` depend on the data, so the same query may use the index for one week and scan for a year; the number of candidate rows is counted in the index when the statement opens, not estimated.

The line that matters most is the access path, because the gap between them is five orders of magnitude (see [Reference performance](#reference-performance)):

| Line | Meaning |
|---|---|
| `POINT LOOKUP t.id = '...'` | direct fetch by primary key |
| `INDEX LOOKUP t.col = v` | secondary index on `col` |
| `INDEX RANGE t.col (N candidate rows)` | the `N` rows whose `col` is in the range, found in its secondary index; the filters are checked on each |
| `INDEX LOOKUPS t.col IN (N values)  (M candidate rows)` | the `M` rows that hold one of the `N` listed values, found in its secondary index; the filters are checked on each |
| `INDEX PROBE t.col = u.other` | per-row index probe, the inner side of an index nested-loop join |
| `SCAN t` | full scan |
| `SCAN t (equality col = v, no index)` | equality with **no index**: still a full scan — the one to go index |
| `NO ACCESS t` | the predicate cannot match (`col = NULL`), so nothing is read |

Operators above the access path — `LIMIT`, `SORT`, `GROUP BY`, `JOIN`, `filter:` — are listed outermost first, with their inputs indented underneath. `filter:` at the top level is a predicate spanning two tables, so it can only be evaluated after the join; `filter:` under an access path is pushed down to that table.

`EXPLAIN` accepts only `SELECT`, and it validates the query exactly as execution does: an unknown column or a missing `GROUP BY` fails instead of printing a plan.

Reading a plan you did not expect, the usual fixes are `CREATE INDEX` on the column in a `SCAN ... no index` line, and on the join column behind a `grace hash join`.

## Outside the V1 subset

All of this fails with a clear error, never with surprise behavior:

| Not supported | Alternative |
|---|---|
| Nested aggregates | compute in the application |
| Subqueries, CTEs (`WITH`), `UNION` | rewrite as separate queries |
| `FULL OUTER JOIN`, `CROSS JOIN` | two queries + merge in the app |
| Arithmetic outside `UPDATE SET`; functions other than aggregates and `date_trunc` | compute in the application |
| `LIKE`, `BETWEEN` | `BETWEEN` → `>= AND <=`; text search: `db.create_text_index` + `db.search_text` (BM25, Rust API/bindings; see [Full-text search](#full-text-search-bm25)) |
| `DISTINCT` | deduplicate in the app |
| `ALTER COLUMN` / `MODIFY` (type or nullability changes) | add the new column, copy with `UPDATE`, drop the old one |
| `ALTER TABLE ... ADD/DROP FOREIGN KEY` | declare one-column references when creating empty tables |
| Bare `BEGIN/COMMIT` in stateless SQL | `Txn::query`, Python `transaction()`, or sidecar `query_in_txn`. Statements inside a transaction use the same access paths as autocommit (physical id, indexed equality) and read the transaction's snapshot with its staged writes overlaid. |
| `UPDATE/DELETE ... RETURNING` | only `INSERT ... RETURNING` is implemented |
| `ON DUPLICATE KEY UPDATE`, `REPLACE INTO` | `ON CONFLICT DO NOTHING`/`INSERT IGNORE` only suppress uniqueness conflicts; otherwise use a transaction |
| `TRUNCATE TABLE` | `DELETE FROM table`, or `DROP TABLE` and recreate it |
| `LIMIT offset, count` (MySQL order) | `LIMIT count OFFSET offset` — the operands swap |
| `FOR UPDATE` / `LOCK IN SHARE MODE` | commits are optimistic; retry on `Error::Conflict` instead of locking rows |
| Vector/text/hybrid search in SQL (`distance(...)`, `ORDER BY` a vector) | Rust API and bindings: `search_vector` (see [Vectors](#vectors-storing-and-searching-embeddings)), `search_text` (BM25) and `search_hybrid` (RRF); a SQL surface is left for a future phase |

## Backup and recovery integrity

Logical backup and salvage preserve physical row keys separately from a SQL
column named `id`. They also preserve durable identity high-water marks, so a
deleted maximum is not reused, including in an empty table. A backup captures
sequence reservations with its snapshot; reservations may include gaps from
uncommitted or failed writes.

Copies load bounded batches into a private destination, then validate foreign
keys over the complete copy before publishing it. This supports self references
that cross batch boundaries. If salvage cannot rebuild a valid relational
state, it returns an error and does not publish the destination.

Normal recovery checks all required WAL successors before changing canonical
files. A checksum error or a missing required successor rejects the open;
explicit salvage remains available to recover a reported valid prefix. Only an
incomplete final record is eligible for automatic truncation. See
[the disk format](docs/disk-format.md) for legacy-manifest limitations.

Run `elitesql check` after closing the writer. In addition to checksums, it
builds an independent, externally sorted canonical image and checks row types,
unique keys, foreign keys and identity watermarks. Derived primary and
secondary discrepancies are rebuildable warnings; invalid canonical state is
an error. The checker needs temporary disk proportional to the data, and its
structural parsers can hold segment/WAL files and their entries in memory; it
is not a constant-RSS online scan.

### When the database refuses to open: a torn WAL with a successor

An incomplete record is truncated automatically only at the end of the last
WAL. If one ends in an incomplete record and the next WAL already holds
commits, opening the database (and `elitesql check`) fails with:

```text
corrupt database: wal N: incomplete record before a successor WAL with commits
```

Opening at the valid prefix would silently drop the commits in the
successor, so the engine refuses instead. This can follow a power loss during
a checkpoint under `balanced` or `fast` durability, when commits had already
gone to the new WAL but the end of the old one never reached storage, or a
storage fault. To recover:

1. Stop every process that uses the database (the app, `elitesql serve`).
2. Salvage into a new directory. The damaged database is only read:

   ```sh
   elitesql repair app.esql app-repaired.esql
   ```

   It replays the valid prefix of the torn WAL and the commits of its
   successors. Exit status 4 (`PARTIAL`) with the note `torn tail at offset
   …` is expected here: the incomplete record was a commit that never
   completed. Any skipped entry is listed and needs review.
3. Validate the copy: `elitesql check app-repaired.esql` must print
   `ok: database validates`.
4. Swap the directories, keeping the original until the app is verified:

   ```sh
   mv app.esql app.esql.damaged && mv app-repaired.esql app.esql
   ```

Do not delete or truncate WAL files by hand: `repair` keeps the successor's
commits, which removing them would lose.

## Reference performance

Over 1M orders + 10K users (Apple Silicon, `cargo bench --bench sql`):

| Query | Latency |
|---|---|
| Point lookup via unique index (full SQL path: parse + plan + exec) | ~4 µs |
| Indexed JOIN: a user → their ~100 orders out of 1M, ORDER BY + LIMIT | ~231 µs |
| Unindexed full scan with a filter over 1M rows | ~264 ms |

An index remains the fastest plan for a frequent join. Without one, execution
is memory-bounded but pays partitioning and temporary-I/O cost. These are
query-only Criterion intervals. In the 2026-08-09 10M-row repeat after
relational compatibility, transactional EliteSQL took 24.049 s with the former
128 MiB profile versus SQLite's 15.670 s (1.535x SQLite time). Concurrent
throughput changed by at most 2% from the preceding EliteSQL baseline and
remained 1.86x–2.40x SQLite across one, two, four and eight writers. The
fixtures use explicit text ids and no foreign keys, so these are regression
measurements of the shared write path, not isolated identity/FK costs.
Historical bulk, memory, raw repetitions and latency tails are documented in
[benchmark.md](benchmark.md).
