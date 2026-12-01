# Changelog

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
