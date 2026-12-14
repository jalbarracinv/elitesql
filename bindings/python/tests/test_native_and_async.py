import array
import asyncio
import datetime as dt
import os
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

PYTHON_BINDING = Path(__file__).resolve().parents[1]
REPO = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(PYTHON_BINDING))
sys.path.insert(0, str(Path(__file__).resolve().parent))

from _support import require  # noqa: E402

from elitesql import (  # noqa: E402
    AsyncEliteSQL,
    AsyncSidecarClient,
    EliteSQL,
    EliteSQLError,
    _NATIVE,
)


class NativePyO3Tests(unittest.TestCase):
    def test_native_extension_roundtrip_and_zero_copy_float32_vectors(self):
        if os.environ.get("ELITESQL_USE_CTYPES") == "1":
            self.skipTest("the ctypes path is forced for this run")
        require(self, _NATIVE is not None, "_native PyO3 extension not built")
        with tempfile.TemporaryDirectory() as tmp:
            db_path = Path(tmp) / "native.esql"
            with EliteSQL(db_path) as db:
                self.assertIsNotNone(db._native)
                db.query(
                    "CREATE TABLE notes ("
                    "id int AUTO_INCREMENT PRIMARY KEY, "
                    "workspace text NOT NULL, "
                    "body text NOT NULL, "
                    "meta json, "
                    "created date, "
                    "raw blob, "
                    "emb vector(4))"
                )
                db.create_vector_index("notes", "emb", metric="cosine")
                db.create_text_index("notes", "body")

                v1 = array.array("f", [1.0, 0.0, 0.0, 0.0])
                v2 = array.array("f", [0.0, 1.0, 0.0, 0.0])
                res = db.query(
                    "INSERT INTO notes (workspace, body, meta, created, raw, emb) "
                    "VALUES (%s, %s, %s, %s, %s, %s)",
                    ["acme", "quarterly revenue report", {"v": 1}, dt.date(2026, 12, 1), b"\x01\x02", v1],
                )
                self.assertEqual(res["lastrowid"], 1)
                db.query(
                    "INSERT INTO notes (workspace, body, meta, created, raw, emb) "
                    "VALUES (%s, %s, %s, %s, %s, %s)",
                    ["acme", "lunch menu pasta", {"v": 2}, dt.date(2026, 12, 1), b"\x03", memoryview(v2)],
                )

                rows = db.query(
                    "SELECT id, workspace, meta, created, raw FROM notes WHERE id = %s", [1]
                )["rows"]
                self.assertEqual(len(rows), 1)
                self.assertEqual(rows[0][0], 1)
                self.assertEqual(rows[0][1], "acme")
                self.assertEqual(rows[0][2], {"v": 1})
                self.assertEqual(rows[0][3], dt.date(2026, 12, 1))
                self.assertEqual(rows[0][4], b"\x01\x02")

                # Vector search with contiguous float32 array('f') and memoryview
                hits = db.search_vector("notes", "emb", v1, top_k=1, filter={"workspace": "acme"})
                self.assertEqual(len(hits), 1)
                self.assertEqual(hits[0]["record"]["body"], "quarterly revenue report")

                hybrid = db.search_hybrid(
                    "notes",
                    text=("body", "quarterly"),
                    vector=("emb", memoryview(v1)),
                    top_k=2,
                    filter={"workspace": "acme"},
                )
                self.assertGreaterEqual(len(hybrid), 1)
                self.assertEqual(hybrid[0]["record"]["body"], "quarterly revenue report")

                # Transaction & Snapshot
                with db.transaction() as tx:
                    tx.query("UPDATE notes SET workspace = %s WHERE id = %s", ["beta", 2])
                with db.snapshot() as snap:
                    all_rows = snap.scan("notes")
                    self.assertEqual(len(all_rows), 2)

                # Engine error mapping preserves stable error code
                db.query("CREATE UNIQUE INDEX ON notes (workspace)")
                with self.assertRaises(EliteSQLError) as ctx:
                    db.query(
                        "INSERT INTO notes (workspace, body) VALUES (%s, %s)",
                        ["acme", "dup"],
                    )
                self.assertEqual(ctx.exception.code, EliteSQLError.UNIQUE_VIOLATION)


class AsyncClientTests(unittest.TestCase):
    def test_async_embedded_concurrent_queries_and_transactions(self):
        async def run():
            with tempfile.TemporaryDirectory() as tmp:
                async with AsyncEliteSQL(Path(tmp) / "async.esql") as db:
                    await db.query(
                        "CREATE TABLE docs (id int AUTO_INCREMENT PRIMARY KEY, "
                        "body text NOT NULL, emb vector(4))"
                    )
                    await db.create_vector_index("docs", "emb", metric="cosine")
                    await db.create_text_index("docs", "body")

                    async def insert_one(i: int):
                        vec = array.array("f", [float(i + 1), 1.0, 0.0, 0.0])
                        async with db.transaction() as tx:
                            await tx.query(
                                "INSERT INTO docs (body, emb) VALUES (%s, %s)",
                                [f"agent trace step {i}", vec],
                            )

                    await asyncio.gather(*(insert_one(i) for i in range(10)))
                    count = (await db.query("SELECT count(*) FROM docs"))["rows"][0][0]
                    self.assertEqual(count, 10)

                    hits = await db.search_hybrid(
                        "docs",
                        text=("body", "trace"),
                        vector=("emb", array.array("f", [5.0, 1.0, 0.0, 0.0])),
                        top_k=3,
                    )
                    self.assertEqual(len(hits), 3)

        asyncio.run(run())

    def test_async_sidecar_client_and_graceful_sigterm(self):
        bin_path = REPO / "target" / "debug" / "elitesql"
        if not bin_path.exists():
            bin_path = REPO / "target" / "release" / "elitesql"
        require(self, bin_path.exists(), "elitesql CLI binary not built")

        async def run():
            with tempfile.TemporaryDirectory() as tmp:
                db_path = Path(tmp) / "sidecar.esql"
                sock_path = Path(tmp) / "sidecar.sock"
                proc = subprocess.Popen(
                    [str(bin_path), "--create", "serve", str(db_path), str(sock_path)],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                try:
                    deadline = time.monotonic() + 10.0
                    while not sock_path.exists():
                        if time.monotonic() > deadline:
                            raise TimeoutError("sidecar socket did not appear")
                        await asyncio.sleep(0.05)

                    async with AsyncSidecarClient(sock_path) as client:
                        self.assertTrue(await client.ping())
                        await client.query(
                            "CREATE TABLE items (id int AUTO_INCREMENT PRIMARY KEY, name text NOT NULL)"
                        )
                        async with client.transaction() as tx:
                            for i in range(5):
                                await tx.query(
                                    "INSERT INTO items (name) VALUES (%s)", [f"item-{i}"]
                                )
                        collected = []
                        async with client.streaming_cursor(
                            "SELECT name FROM items", batch_rows=2
                        ) as cur:
                            async for row in cur:
                                collected.append(row[0])
                        self.assertEqual(len(collected), 5)

                    proc.send_signal(signal.SIGTERM)
                    rc = await asyncio.to_thread(proc.wait, 10)
                    self.assertEqual(rc, 0)
                    self.assertFalse(sock_path.exists())
                finally:
                    if proc.poll() is None:
                        proc.kill()
                        proc.wait()

        asyncio.run(run())


if __name__ == "__main__":
    unittest.main()
