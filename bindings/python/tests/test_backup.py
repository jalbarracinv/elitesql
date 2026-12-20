"""Online backup from the embedded binding (native PyO3 and ctypes paths)."""

import asyncio
import os
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parent))

from _support import require  # noqa: E402
from elitesql import _NATIVE, AsyncEliteSQL, EliteSQL, EliteSQLError  # noqa: E402

SEED_ROWS = 20_000


def count(db: EliteSQL, table: str) -> int:
    return db.query(f"SELECT count(*) AS n FROM {table}")["rows"][0][0]


def seed(db: EliteSQL, rows: int = SEED_ROWS) -> None:
    db.query("CREATE TABLE docs (n int64 NOT NULL, body text)")
    db.query("CREATE TABLE events (n int64 NOT NULL)")
    batch = 1000
    for start in range(0, rows, batch):
        with db.transaction() as tx:
            for n in range(start, min(start + batch, rows)):
                tx.insert("docs", {"n": n, "body": "x" * 200})


class BackupTests(unittest.TestCase):
    def test_path_under_test(self):
        if os.environ.get("ELITESQL_USE_CTYPES") != "1":
            require(self, _NATIVE is not None, "native extension not built")
        with tempfile.TemporaryDirectory() as tmp, EliteSQL(Path(tmp) / "p.esql") as db:
            self.assertEqual(
                db._native is not None, os.environ.get("ELITESQL_USE_CTYPES") != "1"
            )

    def test_backup_is_verified_and_reopens_with_the_same_rows(self):
        with tempfile.TemporaryDirectory() as tmp:
            src, dst = Path(tmp) / "app.esql", Path(tmp) / "backup.esql"
            with EliteSQL(src) as db:
                seed(db, 2_000)
                db.query("INSERT INTO events (n) VALUES (7)")
                report = db.backup(dst)
                # The source stays open and writable after the backup.
                db.query("INSERT INTO events (n) VALUES (8)")
            self.assertEqual(report["tables"], 2)
            self.assertEqual(report["records"], 2_001)
            self.assertTrue(report["verified"])
            self.assertEqual(report["warnings"], [])
            self.assertEqual([p.name for p in Path(tmp).iterdir() if ".partial" in p.name], [])
            with EliteSQL(dst) as copy:
                self.assertEqual(count(copy, "docs"), 2_000)
                self.assertEqual(copy.query("SELECT n FROM events")["rows"], [[7]])

    def test_writers_keep_committing_while_the_backup_runs(self):
        with tempfile.TemporaryDirectory() as tmp:
            src, dst = Path(tmp) / "app.esql", Path(tmp) / "backup.esql"
            with EliteSQL(src) as db:
                seed(db)
                stop = threading.Event()
                backup_running = threading.Event()
                during: list[int] = []
                errors: list[BaseException] = []
                written = [0]

                def writer():
                    try:
                        n = 0
                        while not stop.is_set():
                            db.query("INSERT INTO events (n) VALUES (?)", [n])
                            n += 1
                            if backup_running.is_set():
                                during.append(n)
                        written[0] = n
                    except BaseException as exc:  # surfaced below
                        errors.append(exc)

                thread = threading.Thread(target=writer)
                thread.start()
                time.sleep(0.05)
                backup_running.set()
                started = time.monotonic()
                report = db.backup(dst)
                elapsed = time.monotonic() - started
                backup_running.clear()
                stop.set()
                thread.join(30)
                self.assertFalse(thread.is_alive())
                self.assertEqual(errors, [])
                final_events = count(db, "events")

            self.assertEqual(final_events, written[0])
            # Writes completed while the backup was copying: it never blocked them.
            self.assertGreater(len(during), 0, f"no commit during a {elapsed:.3f}s backup")
            with EliteSQL(dst) as copy:
                self.assertEqual(count(copy, "docs"), SEED_ROWS)
                events_in_copy = count(copy, "events")
            # One consistent point in time: a prefix of the writer's inserts.
            self.assertEqual(report["records"], SEED_ROWS + events_in_copy)
            self.assertLess(events_in_copy, final_events)

    def test_existing_destination_is_refused_untouched(self):
        with tempfile.TemporaryDirectory() as tmp:
            dst = Path(tmp) / "backup.esql"
            dst.mkdir()
            (dst / "keep.txt").write_text("mine")
            with EliteSQL(Path(tmp) / "app.esql") as db:
                db.query("CREATE TABLE t (n int64)")
                with self.assertRaises(EliteSQLError) as caught:
                    db.backup(dst)
            self.assertIn("already exists", str(caught.exception))
            self.assertEqual((dst / "keep.txt").read_text(), "mine")

    def test_verify_false_skips_the_check(self):
        with tempfile.TemporaryDirectory() as tmp:
            with EliteSQL(Path(tmp) / "app.esql") as db:
                db.query("CREATE TABLE t (n int64)")
                db.query("INSERT INTO t (n) VALUES (1)")
                report = db.backup(Path(tmp) / "b.esql", verify=False)
            self.assertEqual(report, {"tables": 1, "records": 1, "verified": False, "warnings": []})

    def test_backup_after_close_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            db = EliteSQL(Path(tmp) / "app.esql")
            db.close()
            with self.assertRaises(EliteSQLError):
                db.backup(Path(tmp) / "b.esql")
            self.assertFalse((Path(tmp) / "b.esql").exists())

    def test_async_backup_keeps_the_loop_responsive(self):
        async def run():
            with tempfile.TemporaryDirectory() as tmp:
                async with AsyncEliteSQL(Path(tmp) / "app.esql") as db:
                    await db.query("CREATE TABLE t (n int64)")
                    await db.query("INSERT INTO t (n) VALUES (1)")
                    ticks = 0

                    async def ticker():
                        nonlocal ticks
                        while True:
                            ticks += 1
                            await asyncio.sleep(0)

                    task = asyncio.ensure_future(ticker())
                    report = await db.backup(Path(tmp) / "b.esql")
                    task.cancel()
                    self.assertEqual(report["records"], 1)
                    self.assertGreater(ticks, 0)

        asyncio.run(asyncio.wait_for(run(), 30))

    def test_backup_restores_with_the_cli(self):
        cli = Path(__file__).resolve().parents[3] / "target" / "debug" / "elitesql"
        require(self, cli.exists(), "CLI not built")
        with tempfile.TemporaryDirectory() as tmp:
            with EliteSQL(Path(tmp) / "app.esql") as db:
                db.query("CREATE TABLE t (n int64)")
                db.query("INSERT INTO t (n) VALUES (42)")
                db.backup(Path(tmp) / "b.esql")
            subprocess.run(
                [str(cli), "restore", str(Path(tmp) / "b.esql"), str(Path(tmp) / "r.esql")],
                check=True, capture_output=True,
            )
            with EliteSQL(Path(tmp) / "r.esql") as restored:
                self.assertEqual(restored.query("SELECT n FROM t")["rows"], [[42]])


if __name__ == "__main__":
    unittest.main()
