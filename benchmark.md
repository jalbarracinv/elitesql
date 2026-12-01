# EliteSQL vs SQLite — Benchmarks

> **TL;DR:** EliteSQL is built for **concurrent durable writes, scale, and AI-native hybrid retrieval in one embedded engine**. Where SQLite serializes durable commits and lacks native ANN indexing, EliteSQL delivers **up to 27× higher durable throughput**, **up to 22× faster multi-tenant vector/hybrid search**, and **up to 9.2× faster point reads at 10M rows** — while approaching SQLite parity on isolated Python reads via its native PyO3 extension.

## At a glance

All numbers below are medians across 3 independent fresh runs with raw data and reproduction scripts linked in each section. **Ratio = EliteSQL speedup over SQLite** (above `1×` favors EliteSQL; below `1×` favors SQLite).

| Workload | EliteSQL | SQLite | Speedup | Why it matters |
| --- | ---: | ---: | ---: | --- |
| **Durable Mini-SaaS (500 users, `safe` vs `WAL+FULL`)** | **16,956 ops/s** (p99 ≤169 ms) | 623 ops/s (p99 923 ms) | **27.21×** | Group-commit WAL coalescing without app batching |
| **Durable Mini-SaaS (100 users, `safe` vs `WAL+FULL`)** | **15,148 ops/s** (p99 ≤33.6 ms) | 634 ops/s (p99 205 ms) | **23.90×** | Strict per-commit durability with 6× lower tail latency |
| **Filtered Vector Search (10k docs, 768-dim, multi-tenant)** | **0.50 ms** p50 | 11.04 ms p50 | **21.99×** | Native quantized HNSW + zero-copy PyO3 `float32` buffers |
| **Filtered Hybrid RAG (BM25 + 768-dim HNSW + RRF)** | **1.29 ms** p50 | 12.26 ms p50 | **9.53×** | One ACID database instead of SQLite + external vector DB |
| **SQL Point Reads (10M rows)** | **2.11 µs** | 19.32 µs | **9.17×** | Flat point-read latency as tables grow past RAM |
| **Durable Async AI Agents (50–100 concurrent, `safe`)** | **2,125–2,188 tx/s** | 267–276 tx/s | **7.94×** | Zero `SQLITE_BUSY`, 7.2×–7.9× lower p99 |
| **Concurrent Writers (8 threads, `safe`)** | **19,255 rows/s** | 2,581 rows/s | **7.46×** | MVCC parallel staging + coordinated commit |
| **Filtered Text Search (10k docs, BM25 vs FTS5)** | **0.16 ms** p50 | 1.06 ms p50 | **6.48×** | Native BM25 with selective column decoding |
| **Graceful `SIGTERM` / Incremental Crash Reopen** | **38.9 ms** / **1.76 ms** | — | — | Clean 0-warning deploys and millisecond WAL catch-up |
| *Isolated Python Mini-SaaS (5k rows, compound index)* | *35.79 µs* | *28.30 µs* | *0.79×* | *SQLite still leads overall small single-thread mixes* |
| *Transactional Load (1M rows, 1k rows/tx, `Fast/OFF`)* | *0.88 s* | *0.74 s* | *0.84×* | *EliteSQL overtakes SQLite at 10M rows (1.54×)* |

### When to choose EliteSQL vs SQLite

- **Choose EliteSQL** when your Python/AI app needs **strict durable concurrent writes** (agent state, traces, queues, multi-worker web apps), **filtered hybrid vector + full-text search in the same ACID transaction**, **multi-million-row point lookups**, or **bounded memory** under heavy sorts/joins.
- **Choose SQLite** when your workload is **single-writer or low-concurrency**, accepts `synchronous=NORMAL` (potential loss of recent commits on OS crash/power loss), has a small hot dataset without vector search, and prioritizes minimum RAM/CPU footprint above all else.

### How to read the tables

Values are medians across independent fresh runs (3 repetitions per workload). Brackets show `[min–max]` across runs, not confidence intervals. **Ratio = SQLite time / EliteSQL time**, or equivalently **EliteSQL throughput / SQLite throughput**: above `1×` favors EliteSQL; below `1×` favors SQLite. Each p99 is the median of per-run p99 values.

---

## Python/AI production workloads

Measured on commit `214d120` (2026-12-01), three independent fresh repetitions with alternating engine order. Harness: [examples/ai_benchmark/bench_ai.py](examples/ai_benchmark/bench_ai.py). Raw data: [ai-benchmark.json](benchmark-results/pyo3-ai-2026-12-01/ai-benchmark.json).

### Durable concurrent agent state & trace store

`AsyncEliteSQL(durability="safe", full_fsync=True)` vs `sqlite3` (`WAL`, `synchronous=FULL`, `fullfsync=ON`, `checkpoint_fullfsync=ON`) behind a fair FIFO `asyncio.Lock` writer queue so concurrent agents never fail with `SQLITE_BUSY`. Each transaction atomically updates `agent_threads.step` and inserts one `agent_traces` row; 100% of committed rows are verified after each stage (3 s measured per level).

| Concurrent agents | EliteSQL tx/s [range] | SQLite FIFO tx/s [range] | Ratio | EliteSQL p99 ms [range] | SQLite FIFO p99 ms [range] |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 10 | **1,246.2** [1,231.2–1,265.9] | 268.7 [242.5–278.9] | **4.64×** | **10.20** [9.73–10.59] | 49.14 [48.07–50.98] |
| 50 | **2,124.7** [2,116.3–2,252.2] | 267.5 [246.2–275.8] | **7.94×** | **32.44** [32.35–32.59] | 234.02 [228.93–243.96] |
| 100 | **2,188.3** [2,141.7–2,298.2] | 276.0 [264.3–279.9] | **7.93×** | **57.11** [56.19–61.01] | 449.98 [440.24–462.29] |

### Filtered hybrid RAG (10,000 docs, 20 workspaces, 768-dim `float32`)

EliteSQL uses its native PyO3 extension with zero-copy `array('f')` `float32` buffers, int8-quantized HNSW, native BM25, and RRF (`search_hybrid`). SQLite uses `FTS5`, an indexed `workspace` pre-filter, exact cosine distance over `float32` BLOBs, and RRF in Python (50 warmed queries per repetition).

| Query type (filtered by `workspace`) | EliteSQL p50 ms [range] | SQLite p50 ms [range] | Ratio |
| --- | ---: | ---: | ---: |
| Filtered Vector (ANN vs exact scan) | **0.50** [0.50–0.50] | 11.04 [11.04–11.07] | **21.99×** |
| Filtered Text (BM25 vs FTS5) | **0.16** [0.16–0.16] | 1.06 [1.05–1.06] | **6.48×** |
| Filtered Hybrid (RRF) | **1.29** [1.25–1.29] | 12.26 [12.22–12.26] | **9.53×** |

Seed time: EliteSQL median 3.26 s `[3.25–3.27]` (includes HNSW + BM25 index build); SQLite median 0.15 s `[0.13–0.17]` (FTS5 only, no ANN index).

### Graceful `SIGTERM` shutdown and incremental crash recovery

As of commit `214d120`, `elitesql serve` handles `SIGTERM`/`SIGINT` cleanly (drains active connections, unlinks the Unix socket, syncs the WAL, and consolidates derived indexes), and `Db::open` catches up secondary and BM25 text indexes incrementally from the WAL when their on-disk manifests are at or above the last compaction watermark. Across 3 repetitions on a 5,000-row indexed database with 100 post-checkpoint updates ([recovery-sigterm.json](benchmark-results/pyo3-ai-2026-12-01/recovery-sigterm.json)):

- **Graceful `SIGTERM` shutdown:** median **38.9 ms** `[38.86–38.91 ms]`, exit code `0`, immediate `elitesql check` exit code `0` with **0 errors and 0 warnings** in all 3 runs.
- **Simulated crash reopen (stale derived manifests + 100 WAL updates):** median **1.76 ms** `[1.69–1.93 ms]` (incremental catch-up without rebuilding base runs).

---

## Durable Mini-SaaS

Full ecommerce service (20,000 accounts, 5,000 products, 15 weighted operations, 10/100/500 closed-loop virtual users) with strict per-commit durability on both engines: `safe` on EliteSQL and `WAL/FULL` + `fullfsync` + `checkpoint_fullfsync` on SQLite. A second SQLite configuration uses one generator process and one FIFO pooled connection to eliminate lock starvation and share cache while committing each transaction independently. Three fresh repetitions, alternating engine order, 5 s ramp + 5 s warmup + 30 s measured per level.

| Users | EliteSQL ops/s | SQLite direct ops/s | SQLite FIFO ops/s | EliteSQL / best SQLite | EliteSQL user p99 upper bound ms | SQLite FIFO user p99 ms |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 10 | **3,158** | 604 | 625 | **5.06×** | **15.0** | 31.1 |
| 100 | **15,148** | 505 | 634 | **23.90×** | **33.6** | 205.1 |
| 500 | **16,956** | 500 | 623 | **27.21×** | **169.0** | 923.2 |

Both engines had zero failed operations, zero read-your-writes violations, and passing business/reopened integrity checks at every level. EliteSQL averaged ~25/39 commits per WAL synchronization at 100/500 users. At 500 users, median mean CPU/RSS (server + generators) was 7.47 cores / 805 MiB for EliteSQL (at 27× the throughput) vs 0.26 cores / 57 MiB for pooled SQLite. Note: this 2026-09-26 suite ran prior to commit `214d120`'s graceful `SIGTERM` and incremental recovery improvements (so its abrupt-stop check/reopen outside the throughput window took ~16 s).

[Reviewed report and limits](docs/central-advantage.md), [raw runs and reproduction](benchmark-results/durable-advantage-2026-09-26/README.md), [independent audit](benchmark-results/durable-advantage-2026-09-26/audit.json).

---

## Scale & concurrent writers (Rust)

### SQL point reads (1M–10M rows)

Both engines execute the same parameterized `SELECT` returning `title`, `body`, and `score` (100,000 warmed primary-key lookups after transactional load). SQLite uses a prepared statement; EliteSQL uses `query_params`.

| Rows | Rows/transaction during load | EliteSQL µs/read [range] | SQLite µs/read [range] | Ratio |
| ---: | ---: | ---: | ---: | ---: |
| 1,000,000 | 1,000 | **1.732** [1.705–1.737] | 2.398 [2.382–2.415] | **1.38×** |
| 1,000,000 | 10,000 | **1.742** [1.724–1.840] | 2.399 [2.396–2.415] | **1.38×** |
| 10,000,000 | 1,000 | **2.106** [2.059–2.301] | 19.317 [15.915–19.684] | **9.17×** |
| 10,000,000 | 10,000 | **2.098** [2.070–2.198] | 14.396 [12.931–16.649] | **6.86×** |

### Concurrent writers (1–8 threads)

Disjoint IDs, 10 rows per transaction, 200,000 rows per run in `Fast`/`Balanced` and 10,000 in `Safe`. `Fast` maps to SQLite `OFF`; `Balanced` maps to `NORMAL`; `Safe` uses `FULL` + `fullfsync`/`checkpoint_fullfsync` and verifies `F_FULLFSYNC` on both engines. EliteSQL uses a 200 µs group-commit coalescing window.

| Profile | Writers | EliteSQL rows/s [range] | SQLite rows/s [range] | Ratio | EliteSQL p99 ms | SQLite p99 ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Fast | 1 | **700,543** [641,337–715,841] | 440,401 [437,856–444,306] | **1.59×** | **0.021** | 0.048 |
| Fast | 4 | **521,873** [519,782–523,147] | 323,875 [280,056–327,902] | **1.61×** | 0.136 | 0.056 |
| Fast | 8 | **712,649** [711,592–719,546] | 266,974 [234,385–273,340] | **2.67×** | 0.216 | 0.100 |
| Balanced | 1 | **590,763** [588,006–598,600] | 426,290 [423,315–427,690] | **1.39×** | **0.024** | 0.052 |
| Balanced | 4 | **467,139** [467,085–471,700] | 326,032 [325,431–327,500] | **1.43×** | 0.146 | 0.055 |
| Balanced | 8 | **640,377** [640,079–654,157] | 266,926 [266,088–267,389] | **2.40×** | 0.269 | 0.058 |
| Safe | 1 | 2,704 [2,687–2,856] | 2,833 [2,765–2,914] | 0.95× | **4.884** | 5.023 |
| Safe | 4 | **9,892** [9,633–10,113] | 2,584 [2,533–2,711] | **3.83×** | 5.149 | 5.048 |
| Safe | 8 | **19,255** [19,077–19,520] | 2,581 [2,417–2,704] | **7.46×** | 5.177 | 5.158 |

Raw data: [writers-fast.csv](benchmark-results/sqlite-comparison-2026-09-26/writers-fast.csv), [writers-balanced.csv](benchmark-results/sqlite-comparison-2026-09-26/writers-balanced.csv), [writers-safe.csv](benchmark-results/sqlite-comparison-2026-09-26/writers-safe.csv).

### Transactional load (1M–10M rows)

Normal transactions, deterministic narrow rows, `Fast` on EliteSQL and `WAL/synchronous=OFF` on SQLite. Total load includes ingestion, final checkpoint, and maintenance drain.

| Rows | Rows/transaction | EliteSQL total s [range] | SQLite total s [range] | Ratio |
| ---: | ---: | ---: | ---: | ---: |
| 1,000,000 | 1,000 | 0.879 [0.836–1.083] | 0.739 [0.734–0.750] | 0.84× |
| 1,000,000 | 10,000 | 0.797 [0.774–0.837] | 0.710 [0.707–0.732] | 0.89× |
| 10,000,000 | 1,000 | **7.245** [7.185–7.698] | 11.137 [10.076–12.112] | **1.54×** |
| 10,000,000 | 10,000 | 7.808 [6.463–8.954] | 7.748 [7.673–8.612] | 0.99× |

Harness: [scale_vs_sqlite.rs](crates/elitesql-core/benches/scale_vs_sqlite.rs). Exact commands and raw CSVs: [jobs.json](benchmark-results/sqlite-comparison-2026-09-26/jobs.json).

---

## Mini-SaaS operational benchmarks (`Balanced` / `NORMAL`)

Same ecommerce service (20,000 accounts, 5,000 products, 15 shared operations excluding `recommend`). See [the simulator](examples/saas_simulation/README.md).

### Isolated Python operation cost (PyO3 native extension)

Measured on commit `214d120` (2026-12-01) with EliteSQL's native PyO3 extension (`abi3-py311`) against Python `sqlite3` (200 samples/op, 40 for `checkout`/`admin_dashboard`, 3 paired repetitions, 15-op normalized weights summing to 91.3).

| Operation (baseline schema) | EliteSQL PyO3 µs [range] | SQLite µs [range] | Ratio |
| --- | ---: | ---: | ---: |
| **Weighted operation (baseline)** | **57.14** | **42.19** | **0.74×** |
| **Weighted operation (`compound-index`)** | **35.79** | **28.30** | **0.79×** |
| signup | **24.48** [23.79–42.68] | 36.80 [35.51–37.10] | **1.50×** |
| product_detail | **4.40** [4.30–4.54] | 5.15 [5.06–5.26] | **1.17×** |
| relogin | **43.02** [42.60–43.12] | 49.23 [48.60–51.37] | **1.14×** |
| write_review | **20.44** [20.29–36.59] | 22.17 [22.04–22.42] | **1.08×** |
| session_check | 13.73 [13.67–14.25] | 12.03 [11.96–12.09] | 0.88× |
| add_to_cart | 20.94 [20.54–21.64] | 18.14 [18.08–22.41] | 0.87× |
| restock | 21.64 [21.30–21.74] | 16.95 [16.81–18.87] | 0.78× |
| admin_dashboard | 820.85 [813.85–822.87] | 635.23 [634.48–643.79] | 0.77× |
| browse (baseline / `compound-index`) | 100.64 / 15.06 | 75.08 / 11.93 | 0.75× / 0.79× |
| search_text | 115.07 [114.46–118.31] | 83.67 [82.98–83.79] | 0.73× |
| update_cart_item | 17.45 [17.36–17.56] | 11.78 [11.76–12.19] | 0.67× |
| order_history | 12.50 [12.14–12.78] | 7.62 [7.60–7.70] | 0.61× |
| checkout | 170.74 [106.04–190.30] | 93.73 [91.18–95.47] | 0.55× |
| view_cart | 12.35 [12.28–12.97] | 6.45 [6.44–6.61] | 0.52× |
| update_profile | 17.74 [17.73–17.83] | 5.77 [5.67–5.83] | 0.33× |

Raw timings: [saas-ops-baseline.json](benchmark-results/pyo3-ai-2026-12-01/saas-ops-baseline.json), [saas-ops-compound.json](benchmark-results/pyo3-ai-2026-12-01/saas-ops-compound.json) (previous 2026-09-26 `ctypes`+JSON run: [saas-operations.json](benchmark-results/sqlite-comparison-2026-09-26/saas-operations.json)).

### Concurrent requests (`Balanced` vs `NORMAL`, baseline schema)

Closed loop, no think time, 10/100/500 virtual users, ten generator processes, 30 measured seconds per level. EliteSQL runs as a Unix-socket sidecar; SQLite is embedded in the generator processes.

| Users | EliteSQL ops/s [range] | SQLite ops/s [range] | Ratio | EliteSQL p99 ms | SQLite p99 ms | Success % |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 10 | 13,018 [12,742–14,829] | 15,385 [14,635–16,390] | 0.85× | **6.824** | 9.289 | 100.0 / 100.0 |
| 100 | **15,248** [14,858–17,633] | 12,320 [11,853–12,550] | **1.24×** | **46.234** | 148.058 | 100.0 / 100.0 |
| 500 | **12,081** [11,095–13,968] | 11,390 [11,059–11,706] | **1.06×** | **208.810** | 1,299.358 | 100.0 / 100.0 |

Validation: 0 failed operations, 0 read-your-writes violations, business invariants and offline integrity checks passed at every level. Simulator runs: [saas-r1-sidecar/report.md](benchmark-results/sqlite-comparison-2026-09-26/saas-r1-sidecar/report.md), [saas-r1-sqlite/report.md](benchmark-results/sqlite-comparison-2026-09-26/saas-r1-sqlite/report.md), [saas-r2-sqlite/report.md](benchmark-results/sqlite-comparison-2026-09-26/saas-r2-sqlite/report.md), [saas-r2-sidecar/report.md](benchmark-results/sqlite-comparison-2026-09-26/saas-r2-sidecar/report.md), [saas-r3-sidecar/report.md](benchmark-results/sqlite-comparison-2026-09-26/saas-r3-sidecar/report.md), [saas-r3-sqlite/report.md](benchmark-results/sqlite-comparison-2026-09-26/saas-r3-sqlite/report.md).

---

## Environment and reproduction

- Apple M5, 10 logical CPUs, 16 GiB RAM; macOS-26.6.2-arm64.
- `rustc 1.93.1` (Homebrew); `Python 3.14.7`. SQLite `3.45.0` bundled in Rust benches; `3.53.4` in Python `sqlite3`.
- Scale/writers/NORMAL-SaaS source: `5ff119005c8fe6581b1721cce990cb756540c30f` ([metadata.json](benchmark-results/sqlite-comparison-2026-09-26/metadata.json)).
- Durable Mini-SaaS source: `3de0ce4f6cc4d1ec7442564ce08aca1fc4fc63f6` ([metadata.json](benchmark-results/durable-advantage-2026-09-26/metadata.json)).
- PyO3 `ops_cost`, Python/AI production suite, and `SIGTERM`/incremental recovery source: `214d120ae17b32b94d201ea1bfe7a2c57ead9ede` ([benchmark-results/pyo3-ai-2026-12-01/](benchmark-results/pyo3-ai-2026-12-01/)).

```bash
# 1. Build release binaries & native PyO3 extension
cargo build --locked --release -p elitesql-ffi -p elitesql-cli
(cd crates/elitesql-py && PYO3_PYTHON=python3 cargo build --release)
cp crates/elitesql-py/target/release/lib_native.dylib bindings/python/elitesql/_native.abi3.so

# 2. Run the Python/AI production benchmark
python3 examples/ai_benchmark/bench_ai.py

# 3. Run the isolated Mini-SaaS Python comparison
PYTHONPATH=bindings/python python3 examples/saas_simulation/ops_cost.py \
  --products 5000 --users 20000 --iterations 200 --heavy-iterations 40 --repetitions 3

# 4. Run the full Rust + SQLite comparison suite
out=benchmark-results/sqlite-comparison-local
mkdir -p "$out"
cargo bench --locked -p elitesql-core --bench scale_vs_sqlite \
  --bench concurrent_writers --no-run --message-format=json > "$out/build.jsonl"
python3 scripts/compare-sqlite.py --output "$out" \
  --build-json "$out/build.jsonl" --repetitions 3 --saas-duration 30
```

## Limits

One laptop, deterministic narrow-row load fixtures, a 10k-doc RAG corpus, and a 5k-product SaaS catalogue. Caches were warmed or left to the OS; no disk-cold or power-cut claim is made. Different suites use different transaction sizes, timing boundaries, and durability settings; compare engines within a row. Previous historical reports are preserved in [old_benchmark.md](old_benchmark.md).
