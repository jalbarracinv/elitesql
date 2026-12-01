# AI Production Benchmark — EliteSQL vs SQLite

Reproducible benchmark for the two operational patterns Python/AI applications
hit in production:

1. **Durable Concurrent Agent State & Trace Store** (`safe` + `full_fsync` on
   EliteSQL vs `WAL` + `synchronous=FULL` + `fullfsync=ON` with a fair FIFO
   writer queue on SQLite):
   10 / 50 / 100 concurrent `asyncio` agents atomically updating their thread
   checkpoint and inserting a tool-call trace row on every step, verifying 100%
   of committed rows survive.
2. **Filtered Hybrid RAG** (multi-tenant `workspace` filter + BM25 + 768-dim
   `float32` embeddings + RRF):
   EliteSQL (native PyO3 extension + zero-copy `float32` buffers + quantized
   HNSW + BM25 + RRF) vs SQLite (`FTS5` + indexed `workspace` pre-filter +
   exact cosine over `float32` BLOBs + RRF in Python).

## Reproduce

```bash
# Build the native PyO3 extension once
(cd crates/elitesql-py && PYO3_PYTHON=python3 cargo build --release)
cp crates/elitesql-py/target/release/lib_native.dylib bindings/python/elitesql/_native.abi3.so  # .so on Linux

# Run the AI benchmark
python3 examples/ai_benchmark/bench_ai.py
```
