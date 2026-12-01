#!/usr/bin/env python3
"""Reproducible Python/AI production benchmark: EliteSQL vs SQLite.

Benchmarks the two operational workloads Python/AI apps actually hit in
production:

1. Durable Concurrent Agent State & Trace Store (`safe` + `full_fsync` vs
   SQLite `WAL` + `FULL` + `fullfsync` with a fair FIFO writer queue):
   10 / 50 / 100 concurrent asyncio agents persisting atomic thread state
   updates + tool-call trace rows where every acknowledged commit is durable.

2. Filtered Hybrid RAG (BM25 + 768-dim float32 embeddings + multi-tenant
   workspace filter + ACID update):
   EliteSQL (PyO3 native + quantized HNSW + BM25 + RRF) vs SQLite (FTS5 +
   indexed workspace pre-filter + exact float32 cosine + RRF in Python).
"""

from __future__ import annotations

import argparse
import array
import asyncio
import math
import random
import sqlite3
import statistics
import sys
import tempfile
import time
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "bindings" / "python"))

from elitesql import AsyncEliteSQL, EliteSQL  # noqa: E402


def percentile(values: list[float], pct: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    idx = min(len(ordered) - 1, int(math.ceil((pct / 100.0) * len(ordered))) - 1)
    return ordered[max(0, idx)]


def make_embedding(seed: int, dim: int, topic: int) -> array.array:
    rng = random.Random(seed)
    vec = array.array("f", [0.0] * dim)
    # Give each topic a distinctive directional cluster plus deterministic noise.
    base = (topic * 31) % dim
    for k in range(16):
        vec[(base + k) % dim] = 1.0
    for i in range(dim):
        vec[i] += rng.uniform(-0.15, 0.15)
    norm = math.sqrt(sum(x * x for x in vec)) or 1.0
    for i in range(dim):
        vec[i] /= norm
    return vec


TOPICS = [
    "quarterly revenue earnings guidance margin forecast",
    "kubernetes deployment readiness probe sigterm shutdown",
    "pytorch transformer attention quantization fp8 inference",
    "postgres connection pooling vacuum wal replication lag",
    "oauth2 pkce token rotation session revocation security",
    "supply chain warehouse inventory reorder threshold",
    "clinical trial biomarker cohort survival analysis",
    "compiler register allocation loop vectorization simd",
]


def make_doc_text(i: int, topic: int) -> str:
    words = TOPICS[topic % len(TOPICS)]
    return f"Document {i} about {words} batch {i % 97} revision {i % 7}"


async def bench_durable_agents_elitesql(
    db_path: Path, concurrency: int, duration_s: float
) -> dict[str, float]:
    latencies_ms: list[float] = []
    completed = 0

    async with AsyncEliteSQL(db_path, durability="safe", full_fsync=True) as db:
        await db.query(
            "CREATE TABLE agent_threads ("
            "id int AUTO_INCREMENT PRIMARY KEY, "
            "step int NOT NULL, "
            "status text NOT NULL)"
        )
        await db.query(
            "CREATE TABLE agent_traces ("
            "id int AUTO_INCREMENT PRIMARY KEY, "
            "thread_id int NOT NULL, "
            "tool text NOT NULL, "
            "payload text NOT NULL)"
        )
        await db.query("CREATE INDEX ON agent_traces (thread_id)")
        async with db.transaction() as tx:
            for tid in range(1, concurrency + 1):
                await tx.query(
                    "INSERT INTO agent_threads (id, step, status) VALUES (%s, %s, %s)",
                    [tid, 0, "running"],
                )

        stop_at = time.perf_counter() + duration_s

        async def worker(tid: int) -> None:
            nonlocal completed
            step = 0
            while time.perf_counter() < stop_at:
                step += 1
                t0 = time.perf_counter()
                async with db.transaction() as tx:
                    await tx.query(
                        "UPDATE agent_threads SET step = %s WHERE id = %s",
                        [step, tid],
                    )
                    await tx.query(
                        "INSERT INTO agent_traces (thread_id, tool, payload) VALUES (%s, %s, %s)",
                        [tid, "search_docs", f'{{"step":{step},"ok":true}}'],
                    )
                latencies_ms.append((time.perf_counter() - t0) * 1000.0)
                completed += 1

        t_start = time.perf_counter()
        await asyncio.gather(*(worker(tid) for tid in range(1, concurrency + 1)))
        elapsed = time.perf_counter() - t_start

        trace_count = (await db.query("SELECT count(*) FROM agent_traces"))["rows"][0][0]
        assert trace_count == completed, f"expected {completed} traces, got {trace_count}"

    return {
        "tx_per_s": completed / elapsed,
        "p50_ms": percentile(latencies_ms, 50),
        "p99_ms": percentile(latencies_ms, 99),
        "completed": float(completed),
    }


async def bench_durable_agents_sqlite(
    db_path: Path, concurrency: int, duration_s: float
) -> dict[str, float]:
    """Fair SQLite control: WAL + synchronous=FULL + fullfsync=ON with a
    single FIFO writer queue so concurrent agents never fail with SQLITE_BUSY."""
    conn = sqlite3.connect(db_path, check_same_thread=False)
    conn.execute("PRAGMA journal_mode=WAL")
    conn.execute("PRAGMA synchronous=FULL")
    conn.execute("PRAGMA fullfsync=ON")
    conn.execute("PRAGMA checkpoint_fullfsync=ON")
    conn.execute(
        "CREATE TABLE agent_threads (id INTEGER PRIMARY KEY, step INTEGER NOT NULL, status TEXT NOT NULL)"
    )
    conn.execute(
        "CREATE TABLE agent_traces ("
        "id INTEGER PRIMARY KEY AUTOINCREMENT, "
        "thread_id INTEGER NOT NULL, "
        "tool TEXT NOT NULL, "
        "payload TEXT NOT NULL)"
    )
    conn.execute("CREATE INDEX idx_traces_thread ON agent_traces (thread_id)")
    conn.executemany(
        "INSERT INTO agent_threads (id, step, status) VALUES (?, ?, ?)",
        [(tid, 0, "running") for tid in range(1, concurrency + 1)],
    )
    conn.commit()

    lock = asyncio.Lock()
    latencies_ms: list[float] = []
    completed = 0

    def commit_step(tid: int, step: int) -> None:
        conn.execute("BEGIN IMMEDIATE")
        conn.execute("UPDATE agent_threads SET step = ? WHERE id = ?", (step, tid))
        conn.execute(
            "INSERT INTO agent_traces (thread_id, tool, payload) VALUES (?, ?, ?)",
            (tid, "search_docs", f'{{"step":{step},"ok":true}}'),
        )
        conn.commit()

    stop_at = time.perf_counter() + duration_s

    async def worker(tid: int) -> None:
        nonlocal completed
        step = 0
        while time.perf_counter() < stop_at:
            step += 1
            t0 = time.perf_counter()
            async with lock:
                await asyncio.to_thread(commit_step, tid, step)
            latencies_ms.append((time.perf_counter() - t0) * 1000.0)
            completed += 1

    t_start = time.perf_counter()
    await asyncio.gather(*(worker(tid) for tid in range(1, concurrency + 1)))
    elapsed = time.perf_counter() - t_start

    trace_count = conn.execute("SELECT count(*) FROM agent_traces").fetchone()[0]
    conn.close()
    assert trace_count == completed, f"expected {completed} traces, got {trace_count}"

    return {
        "tx_per_s": completed / elapsed,
        "p50_ms": percentile(latencies_ms, 50),
        "p99_ms": percentile(latencies_ms, 99),
        "completed": float(completed),
    }


def cosine_distance_bytes(a: array.array, b_bytes: bytes) -> float:
    b = array.array("f")
    b.frombytes(b_bytes)
    dot = sum(x * y for x, y in zip(a, b))
    return 1.0 - dot


def bench_filtered_hybrid_rag(
    tmp: Path, n_docs: int, n_workspaces: int, dim: int, queries: int
) -> dict[str, dict[str, float]]:
    esql_path = tmp / "rag.esql"
    sq_path = tmp / "rag.sqlite"

    # Pre-generate deterministic docs & embeddings once so both engines get identical data.
    docs = []
    for i in range(n_docs):
        ws = f"ws_{i % n_workspaces}"
        topic = i % len(TOPICS)
        body = make_doc_text(i, topic)
        emb = make_embedding(seed=10_000 + i, dim=dim, topic=topic)
        docs.append((ws, body, emb))

    # --- Seed EliteSQL ---
    t0 = time.perf_counter()
    with EliteSQL(esql_path, durability="balanced") as db:
        db.query(
            f"CREATE TABLE docs ("
            f"id int AUTO_INCREMENT PRIMARY KEY, "
            f"workspace text NOT NULL, "
            f"body text NOT NULL, "
            f"emb vector({dim}))"
        )
        db.query("CREATE INDEX ON docs (workspace)")
        db.create_text_index("docs", "body")
        db.create_vector_index("docs", "emb", metric="cosine", quantized=True)
        batch = 500
        for start in range(0, n_docs, batch):
            with db.transaction() as tx:
                for ws, body, emb in docs[start : start + batch]:
                    tx.query(
                        "INSERT INTO docs (workspace, body, emb) VALUES (%s, %s, %s)",
                        [ws, body, emb],
                    )
        db.checkpoint()
    esql_seed_s = time.perf_counter() - t0

    # --- Seed SQLite (FTS5 + workspace index + float32 BLOB) ---
    t0 = time.perf_counter()
    sq = sqlite3.connect(sq_path)
    sq.execute("PRAGMA journal_mode=WAL")
    sq.execute("PRAGMA synchronous=NORMAL")
    sq.execute(
        "CREATE TABLE docs (id INTEGER PRIMARY KEY AUTOINCREMENT, workspace TEXT NOT NULL, body TEXT NOT NULL, emb BLOB NOT NULL)"
    )
    sq.execute("CREATE INDEX idx_docs_ws ON docs (workspace)")
    sq.execute(
        "CREATE VIRTUAL TABLE docs_fts USING fts5(body, content='docs', content_rowid='id')"
    )
    sq.executemany(
        "INSERT INTO docs (workspace, body, emb) VALUES (?, ?, ?)",
        [(ws, body, emb.tobytes()) for ws, body, emb in docs],
    )
    sq.execute("INSERT INTO docs_fts(docs_fts) VALUES('rebuild')")
    sq.commit()
    sq_seed_s = time.perf_counter() - t0

    q_specs = [
        (
            f"ws_{q % n_workspaces}",
            TOPICS[q % len(TOPICS)].split()[0] + " " + TOPICS[q % len(TOPICS)].split()[1],
            make_embedding(seed=999_000 + q, dim=dim, topic=q % len(TOPICS)),
        )
        for q in range(queries)
    ]

    # --- Measure EliteSQL ---
    with EliteSQL(esql_path, durability="balanced") as db:
        # Warmup
        for ws, qtext, qvec in q_specs[:5]:
            db.search_vector("docs", "emb", qvec, top_k=10, filter={"workspace": ws})
            db.search_text("docs", "body", qtext, top_k=10, filter={"workspace": ws})
            db.search_hybrid(
                "docs", text=("body", qtext), vector=("emb", qvec), top_k=10, filter={"workspace": ws}
            )

        t_vec = []
        for ws, _, qvec in q_specs:
            t0 = time.perf_counter()
            hits = db.search_vector("docs", "emb", qvec, top_k=10, filter={"workspace": ws})
            t_vec.append((time.perf_counter() - t0) * 1000.0)
            assert len(hits) > 0

        t_txt = []
        for ws, qtext, _ in q_specs:
            t0 = time.perf_counter()
            hits = db.search_text(
                "docs", "body", qtext, top_k=10, filter={"workspace": ws}, columns=["workspace", "body"]
            )
            t_txt.append((time.perf_counter() - t0) * 1000.0)
            assert len(hits) > 0

        t_hyb = []
        for ws, qtext, qvec in q_specs:
            t0 = time.perf_counter()
            hits = db.search_hybrid(
                "docs", text=("body", qtext), vector=("emb", qvec), top_k=10, filter={"workspace": ws}
            )
            t_hyb.append((time.perf_counter() - t0) * 1000.0)
            assert len(hits) > 0

    # --- Measure SQLite (filtered brute-force cosine + FTS5 + RRF) ---
    sq_vec = []
    for ws, _, qvec in q_specs:
        t0 = time.perf_counter()
        rows = sq.execute("SELECT id, body, emb FROM docs WHERE workspace = ?", (ws,)).fetchall()
        scored = sorted(
            ((cosine_distance_bytes(qvec, emb), rid, body) for rid, body, emb in rows),
            key=lambda x: x[0],
        )[:10]
        sq_vec.append((time.perf_counter() - t0) * 1000.0)
        assert len(scored) > 0

    sq_txt = []
    for ws, qtext, _ in q_specs:
        t0 = time.perf_counter()
        rows = sq.execute(
            "SELECT d.id, d.workspace, d.body, bm25(docs_fts) AS s "
            "FROM docs_fts f JOIN docs d ON d.id = f.rowid "
            "WHERE docs_fts MATCH ? AND d.workspace = ? "
            "ORDER BY s LIMIT 10",
            (qtext, ws),
        ).fetchall()
        sq_txt.append((time.perf_counter() - t0) * 1000.0)
        assert len(rows) > 0

    sq_hyb = []
    for ws, qtext, qvec in q_specs:
        t0 = time.perf_counter()
        rows = sq.execute("SELECT id, emb FROM docs WHERE workspace = ?", (ws,)).fetchall()
        v_top = sorted(
            ((cosine_distance_bytes(qvec, emb), rid) for rid, emb in rows),
            key=lambda x: x[0],
        )[:60]
        t_top = sq.execute(
            "SELECT d.id FROM docs_fts f JOIN docs d ON d.id = f.rowid "
            "WHERE docs_fts MATCH ? AND d.workspace = ? "
            "ORDER BY bm25(docs_fts) LIMIT 60",
            (qtext, ws),
        ).fetchall()
        scores: dict[int, float] = {}
        for rank, (_, rid) in enumerate(v_top, 1):
            scores[rid] = scores.get(rid, 0.0) + 1.0 / (60.0 + rank)
        for rank, (rid,) in enumerate(t_top, 1):
            scores[rid] = scores.get(rid, 0.0) + 1.0 / (60.0 + rank)
        top_ids = [rid for rid, _ in sorted(scores.items(), key=lambda x: -x[1])[:10]]
        placeholders = ",".join("?" for _ in top_ids)
        fetched = sq.execute(
            f"SELECT id, workspace, body FROM docs WHERE id IN ({placeholders})", top_ids
        ).fetchall()
        sq_hyb.append((time.perf_counter() - t0) * 1000.0)
        assert len(fetched) > 0

    sq.close()
    return {
        "elitesql": {
            "seed_s": esql_seed_s,
            "vector_p50_ms": statistics.median(t_vec),
            "vector_p99_ms": percentile(t_vec, 99),
            "text_p50_ms": statistics.median(t_txt),
            "hybrid_p50_ms": statistics.median(t_hyb),
            "hybrid_p99_ms": percentile(t_hyb, 99),
        },
        "sqlite": {
            "seed_s": sq_seed_s,
            "vector_p50_ms": statistics.median(sq_vec),
            "vector_p99_ms": percentile(sq_vec, 99),
            "text_p50_ms": statistics.median(sq_txt),
            "hybrid_p50_ms": statistics.median(sq_hyb),
            "hybrid_p99_ms": percentile(sq_hyb, 99),
        },
    }


def main() -> None:
    parser = argparse.ArgumentParser(description="EliteSQL vs SQLite AI production benchmark")
    parser.add_argument("--agent-levels", default="10,50,100")
    parser.add_argument("--agent-duration", type=float, default=4.0)
    parser.add_argument("--rag-docs", type=int, default=10_000)
    parser.add_argument("--rag-workspaces", type=int, default=20)
    parser.add_argument("--rag-dim", type=int, default=768)
    parser.add_argument("--rag-queries", type=int, default=60)
    args = parser.parse_args()

    levels = [int(x.strip()) for x in args.agent_levels.split(",") if x.strip()]

    print("=== 1. Durable Concurrent Agent State & Trace Store (safe/full_fsync vs WAL/FULL/fullfsync) ===")
    print(f"{'Agents':>6} | {'EliteSQL tx/s':>14} | {'SQLite FIFO tx/s':>16} | {'Speedup':>8} | {'Elite p99 ms':>12} | {'SQLite p99 ms':>13}")
    print("-" * 84)
    for level in levels:
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            es = asyncio.run(
                bench_durable_agents_elitesql(tmp / "agents.esql", level, args.agent_duration)
            )
            sq = asyncio.run(
                bench_durable_agents_sqlite(tmp / "agents.sqlite", level, args.agent_duration)
            )
            ratio = es["tx_per_s"] / sq["tx_per_s"] if sq["tx_per_s"] > 0 else 0.0
            print(
                f"{level:>6} | {es['tx_per_s']:>14.1f} | {sq['tx_per_s']:>16.1f} | {ratio:>7.2f}x | {es['p99_ms']:>12.2f} | {sq['p99_ms']:>13.2f}"
            )

    print()
    print(
        f"=== 2. Filtered Hybrid RAG ({args.rag_docs:,} docs, {args.rag_workspaces} workspaces, {args.rag_dim}-dim float32, {args.rag_queries} queries) ==="
    )
    with tempfile.TemporaryDirectory() as tmp_str:
        rag = bench_filtered_hybrid_rag(
            Path(tmp_str), args.rag_docs, args.rag_workspaces, args.rag_dim, args.rag_queries
        )
    e, s = rag["elitesql"], rag["sqlite"]
    print(f"{'Query Type':<22} | {'EliteSQL p50':>13} | {'SQLite p50':>13} | {'Speedup':>8}")
    print("-" * 66)
    print(
        f"{'Filtered Vector (ANN)':<22} | {e['vector_p50_ms']:>10.2f} ms | {s['vector_p50_ms']:>10.2f} ms | {s['vector_p50_ms']/e['vector_p50_ms']:>7.2f}x"
    )
    print(
        f"{'Filtered Text (BM25)':<22} | {e['text_p50_ms']:>10.2f} ms | {s['text_p50_ms']:>10.2f} ms | {s['text_p50_ms']/e['text_p50_ms']:>7.2f}x"
    )
    print(
        f"{'Filtered Hybrid (RRF)':<22} | {e['hybrid_p50_ms']:>10.2f} ms | {s['hybrid_p50_ms']:>10.2f} ms | {s['hybrid_p50_ms']/e['hybrid_p50_ms']:>7.2f}x"
    )
    print(f"Seed time: EliteSQL={e['seed_s']:.2f}s (includes HNSW+BM25 build), SQLite={s['seed_s']:.2f}s (FTS5 only, no ANN index)")


if __name__ == "__main__":
    main()
