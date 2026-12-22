"""E12 (plan 2026-12-13): the embedded engine as production uses it
(the native PyO3 extension inside an asyncio server)."""

import asyncio
import concurrent.futures
import json
import os
import subprocess
import sys
import tempfile
import textwrap
import threading
import unittest
import warnings
from pathlib import Path

PYTHON_BINDING = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PYTHON_BINDING))
sys.path.insert(0, str(Path(__file__).resolve().parent))

from _support import require  # noqa: E402
from elitesql import _NATIVE, AsyncEliteSQL, EliteSQL, EliteSQLError  # noqa: E402

DEADLINE = 30.0


def native_forced_off() -> bool:
    return os.environ.get("ELITESQL_USE_CTYPES") == "1"


class StatementTimeoutTests(unittest.TestCase):
    def test_a_slow_query_is_interrupted_and_the_database_stays_usable(self):
        slow = "SELECT count(*) FROM t x JOIN t y ON x.k = y.k"
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "timeout.esql"
            with EliteSQL(path, statement_timeout=0.05) as db:
                db.query("CREATE TABLE t (k int, n int)")
                with db.transaction() as txn:
                    for n in range(3000):
                        txn.insert("t", {"k": 1, "n": n})
                with self.assertRaises(EliteSQLError) as caught:
                    db.query(slow)
                self.assertEqual(caught.exception.code, EliteSQLError.QUERY_INTERRUPTED)
                self.assertEqual(db.query("SELECT n FROM t WHERE n = 5")["rows"], [[5]])

    def test_a_disk_reserve_refuses_growth_but_not_deletes(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "reserve.esql"
            with EliteSQL(path) as db:
                db.query("CREATE TABLE t (n int)")
                db.query("INSERT INTO t (n) VALUES (1), (2)")
            with EliteSQL(path, min_free_bytes=2**63) as db:
                with self.assertRaises(EliteSQLError) as caught:
                    db.query("INSERT INTO t (n) VALUES (3)")
                self.assertEqual(caught.exception.code, EliteSQLError.DISK_FULL)
                self.assertEqual(db.query("DELETE FROM t WHERE n = 1"), {"affected": 1})

    def test_a_meaningless_timeout_is_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            for value in (0, -1, float("inf"), float("nan")):
                with self.assertRaises(ValueError):
                    EliteSQL(Path(directory) / "never.esql", statement_timeout=value)


class AsyncEmbeddedTests(unittest.TestCase):
    def test_calls_run_on_the_given_executor(self):
        names = set()

        class Recording(concurrent.futures.ThreadPoolExecutor):
            def submit(self, fn, *args, **kwargs):
                def wrapped():
                    names.add(threading.current_thread().name)
                    return fn(*args, **kwargs)

                return super().submit(wrapped)

        async def run():
            with tempfile.TemporaryDirectory() as tmp, Recording(
                max_workers=2, thread_name_prefix="elitesql-db"
            ) as pool:
                async with AsyncEliteSQL(Path(tmp) / "exec.esql", executor=pool) as db:
                    await db.query("CREATE TABLE t (n int64)")
                    async with db.transaction() as tx:
                        await tx.query("INSERT INTO t (n) VALUES (1)")
                    rows = (await db.query("SELECT n FROM t"))["rows"]
                    self.assertEqual(rows, [[1]])

        asyncio.run(asyncio.wait_for(run(), DEADLINE))
        self.assertTrue(names)
        self.assertTrue(all(name.startswith("elitesql-db") for name in names), names)

    def test_cancelled_begin_leaves_no_open_transaction(self):
        async def run():
            with tempfile.TemporaryDirectory() as tmp:
                gate = threading.Event()
                async with AsyncEliteSQL(Path(tmp) / "cancel.esql") as db:
                    await db.query("CREATE TABLE t (n int64)")
                    real_transaction = db._db.transaction
                    opened = []

                    def slow_transaction():
                        gate.wait(5)
                        tx = real_transaction()
                        opened.append(tx)
                        return tx

                    db._db.transaction = slow_transaction

                    async def use():
                        async with db.transaction() as tx:
                            await tx.query("INSERT INTO t (n) VALUES (1)")

                    task = asyncio.ensure_future(use())
                    await asyncio.sleep(0.05)
                    task.cancel()
                    with self.assertRaises(asyncio.CancelledError):
                        await task
                    gate.set()

                    def finished(tx) -> bool:
                        try:
                            tx.query("SELECT n FROM t")
                        except EliteSQLError:
                            return True
                        return False

                    for _ in range(500):
                        if opened and finished(opened[0]):
                            break
                        await asyncio.sleep(0.01)
                    self.assertEqual(len(opened), 1)
                    self.assertTrue(finished(opened[0]), "the orphan stayed open")
                    # The orphan was rolled back: the table stays empty and a
                    # new transaction works.
                    db._db.transaction = real_transaction
                    async with db.transaction() as tx:
                        await tx.query("INSERT INTO t (n) VALUES (2)")
                    rows = (await db.query("SELECT n FROM t"))["rows"]
                    self.assertEqual(rows, [[2]])

        asyncio.run(asyncio.wait_for(run(), DEADLINE))

    def test_cancelling_queries_leaves_the_database_usable(self):
        async def run():
            with tempfile.TemporaryDirectory() as tmp:
                async with AsyncEliteSQL(Path(tmp) / "cancel-q.esql") as db:
                    await db.query("CREATE TABLE t (n int64)")
                    for i in range(200):
                        await db.query("INSERT INTO t (n) VALUES (%s)", [i])
                    tasks = [
                        asyncio.ensure_future(db.query("SELECT count(*) FROM t"))
                        for _ in range(50)
                    ]
                    await asyncio.sleep(0)
                    for task in tasks[::2]:
                        task.cancel()
                    await asyncio.gather(*tasks, return_exceptions=True)
                    rows = (await db.query("SELECT count(*) FROM t"))["rows"]
                    self.assertEqual(rows, [[200]])

        asyncio.run(asyncio.wait_for(run(), DEADLINE))


HEALTH_KEYS = {"writable", "fenced", "last_maintenance_error", "version"}


class HealthTests(unittest.TestCase):
    """``health()`` is what a production health endpoint polls: a fenced
    database answers reads but refuses every write until it is reopened.
    The fenced report itself is exercised by the engine and sidecar suites
    (they can inject a failed WAL sync); here, the shape on both paths."""

    def test_a_writable_database_reports_healthy(self):
        require(self, _NATIVE is not None or native_forced_off(), "_native not built")
        with tempfile.TemporaryDirectory() as tmp:
            with EliteSQL(Path(tmp) / "health.esql") as db:
                db.query("CREATE TABLE t (n int64)")
                db.query("INSERT INTO t (n) VALUES (1)")
                report = db.health()
                self.assertEqual(set(report), HEALTH_KEYS)
                self.assertIs(report["writable"], True)
                self.assertIsNone(report["fenced"])
                self.assertIsNone(report["last_maintenance_error"])
                self.assertEqual(report["version"], db.version)

    def test_async_health_matches_the_sync_report(self):
        require(self, _NATIVE is not None or native_forced_off(), "_native not built")

        async def run(path):
            async with AsyncEliteSQL(path) as db:
                report = await db.health()
                self.assertEqual(set(report), HEALTH_KEYS)
                self.assertIs(report["writable"], True)

        with tempfile.TemporaryDirectory() as tmp:
            asyncio.run(asyncio.wait_for(run(Path(tmp) / "health.esql"), DEADLINE))

    def test_health_of_a_closed_database_raises(self):
        require(self, _NATIVE is not None or native_forced_off(), "_native not built")
        with tempfile.TemporaryDirectory() as tmp:
            db = EliteSQL(Path(tmp) / "closed.esql")
            db.close()
            with self.assertRaises(EliteSQLError):
                db.health()


class CloseTests(unittest.TestCase):
    def test_close_with_live_children_really_closes(self):
        require(self, _NATIVE is not None or native_forced_off(), "_native not built")
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "close.esql"
            db = EliteSQL(path)
            db.query("CREATE TABLE t (n int64)")
            db.query("INSERT INTO t (n) VALUES (1)")
            snapshot = db.snapshot()
            tx = db.transaction()
            tx.query("INSERT INTO t (n) VALUES (2)")
            db.close()
            # The process lock was released: the database reopens at once,
            # and the open transaction was rolled back, not committed.
            with EliteSQL(path) as again:
                self.assertEqual(again.query("SELECT n FROM t")["rows"], [[1]])
            with self.assertRaises(EliteSQLError):
                tx.query("INSERT INTO t (n) VALUES (3)")
            del snapshot


@unittest.skipUnless(hasattr(os, "fork"), "no fork on this platform")
class ForkTests(unittest.TestCase):
    def test_a_handle_inherited_across_fork_is_refused_in_the_child(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "fork.esql"
            db = EliteSQL(path)
            db.query("CREATE TABLE t (n int64)")
            db.query("INSERT INTO t (n) VALUES (1)")
            read_fd, write_fd = os.pipe()
            # Forking with the engine's threads running is exactly the misuse
            # under test; Python's own warning about it is expected here.
            with warnings.catch_warnings():
                warnings.simplefilter("ignore", DeprecationWarning)
                pid = os.fork()
            if pid == 0:  # child
                os.close(read_fd)
                outcome = "no error"
                try:
                    db.query("SELECT n FROM t")
                except EliteSQLError as error:
                    outcome = str(error)
                except BaseException as error:  # pragma: no cover
                    outcome = f"unexpected {type(error).__name__}: {error}"
                os.write(write_fd, json.dumps(outcome).encode())
                # Interpreter shutdown in the child must not hang on the
                # parent's engine threads either.
                os._exit(0)
            os.close(write_fd)
            _, status = os.waitpid(pid, 0)
            with os.fdopen(read_fd) as pipe:
                outcome = json.loads(pipe.read())
            self.assertIn("fork", outcome)
            self.assertEqual(os.waitstatus_to_exitcode(status), 0)
            # The parent is unaffected.
            self.assertEqual(db.query("SELECT n FROM t")["rows"], [[1]])
            db.close()

    def test_a_forked_child_exits_normally(self):
        # Like a gunicorn worker: the child ends through normal interpreter
        # shutdown, which frees the handle it inherited.
        script = textwrap.dedent(
            """
            import os, sys
            from elitesql import EliteSQL
            db = EliteSQL(sys.argv[1])
            db.query("CREATE TABLE t (n int64)")
            pid = os.fork()
            if pid == 0:
                sys.exit(0)
            _, status = os.waitpid(pid, 0)
            db.query("INSERT INTO t (n) VALUES (1)")
            db.close()
            sys.exit(os.waitstatus_to_exitcode(status))
            """
        )
        with tempfile.TemporaryDirectory() as tmp:
            env = dict(os.environ, PYTHONWARNINGS="ignore::DeprecationWarning")
            env["PYTHONPATH"] = os.pathsep.join(
                [str(Path(__file__).resolve().parents[1]), env.get("PYTHONPATH", "")]
            )
            result = subprocess.run(
                [sys.executable, "-c", script, str(Path(tmp) / "child.esql")],
                env=env,
                capture_output=True,
                timeout=60,
            )
            self.assertEqual(result.returncode, 0, result.stderr.decode(errors="replace"))


if __name__ == "__main__":
    unittest.main()
