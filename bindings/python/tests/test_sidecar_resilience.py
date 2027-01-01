"""E11-E13 (plan 2026-12-13): sidecar clients under lost connections,
cancellation, server restarts, refusals and fork.

The fake-server tests are deterministic: a tiny asyncio server answers with
chosen delays, so a cancellation always lands between request and response.
The real-server tests run the `elitesql` binary built by cargo.
"""

import asyncio
import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path

PYTHON_BINDING = Path(__file__).resolve().parents[1]
REPO = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(PYTHON_BINDING))
sys.path.insert(0, str(Path(__file__).resolve().parent))

from _support import require  # noqa: E402
from elitesql import AsyncSidecarClient, EliteSQL, EliteSQLError, SidecarClient  # noqa: E402

DEADLINE = 15.0


def cli_binary() -> Path:
    for profile in ("debug", "release"):
        path = REPO / "target" / profile / "elitesql"
        if path.exists():
            return path
    return REPO / "target" / "debug" / "elitesql"


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


class FakeSidecar:
    """Answers each request with ``{"id", "ok": true, "result": op}`` after
    ``delays[op]`` seconds. Requests are answered in arrival order."""

    def __init__(self, delays=None, first_line=None):
        self.delays = delays or {}
        self.first_line = first_line
        self.server = None
        self.path = None
        self.seen = []

    async def __aenter__(self):
        self._dir = tempfile.TemporaryDirectory()
        self.path = os.path.join(self._dir.name, "fake.sock")
        self.server = await asyncio.start_unix_server(self._serve, self.path)
        return self

    async def __aexit__(self, *_exc):
        self.server.close()
        await self.server.wait_closed()
        self._dir.cleanup()

    async def _serve(self, reader, writer):
        try:
            if self.first_line is not None:
                writer.write((json.dumps(self.first_line) + "\n").encode())
                await writer.drain()
                writer.close()
                return
            while True:
                line = await reader.readline()
                if not line:
                    break
                request = json.loads(line)
                self.seen.append(request["op"])
                await asyncio.sleep(self.delays.get(request["op"], 0))
                response = {"id": request["id"], "ok": True, "result": request["op"]}
                writer.write((json.dumps(response) + "\n").encode())
                await writer.drain()
        except (ConnectionError, asyncio.CancelledError):
            pass
        finally:
            writer.close()


class AsyncClientCancellationTests(unittest.TestCase):
    def test_cancel_mid_request_never_crosses_responses(self):
        async def run():
            async with FakeSidecar(delays={"slow": 0.3}) as fake:
                client = AsyncSidecarClient(fake.path, timeout=5)
                slow = asyncio.ensure_future(client._call({"op": "slow"}))
                await asyncio.sleep(0.05)
                slow.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await slow
                # The late "slow" answer must not be read as this one's.
                self.assertEqual(await client._call({"op": "fast"}), "fast")
                await client.close()

        asyncio.run(asyncio.wait_for(run(), DEADLINE))

    def test_cancel_during_begin_releases_the_lock(self):
        async def run():
            async with FakeSidecar(delays={"begin": 0.3}) as fake:
                client = AsyncSidecarClient(fake.path, timeout=5)

                async def open_transaction():
                    async with client.transaction():
                        pass

                task = asyncio.ensure_future(open_transaction())
                await asyncio.sleep(0.05)
                task.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await task
                self.assertFalse(client._lock.locked())
                self.assertEqual(await client._call({"op": "ping"}), "ping")
                await client.close()

        asyncio.run(asyncio.wait_for(run(), DEADLINE))

    def test_id_less_error_line_is_the_servers_own_error(self):
        refusal = {"ok": False, "code": 22, "error": "too many connections (limit 1)"}

        async def run():
            async with FakeSidecar(first_line=refusal) as fake:
                client = AsyncSidecarClient(fake.path, timeout=5)
                with self.assertRaises(EliteSQLError) as raised:
                    await client._call({"op": "ping"})
                self.assertEqual(raised.exception.code, 22)
                self.assertTrue(raised.exception.retry_safe)
                self.assertIn("too many connections", str(raised.exception))

        asyncio.run(asyncio.wait_for(run(), DEADLINE))

    def test_lost_connection_inside_a_transaction_is_not_replaced(self):
        async def run():
            async with FakeSidecar(delays={"query_in_txn": 0.3}) as fake:
                client = AsyncSidecarClient(fake.path, timeout=0.1)
                with self.assertRaises(EliteSQLError) as raised:
                    async with client.transaction() as tx:
                        await tx.query("SELECT 1")  # times out
                self.assertEqual(raised.exception.code, EliteSQLError.IO)
                self.assertFalse(client._lock.locked())
                # The transaction is over; an ordinary call reconnects.
                client._timeout = 5
                self.assertEqual(await client._call({"op": "ping"}), "ping")
                await client.close()

        asyncio.run(asyncio.wait_for(run(), DEADLINE))


class SyncClientIdLessErrorTests(unittest.TestCase):
    def test_refusal_reports_the_server_error(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "refuse.sock")
            listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            listener.bind(path)
            listener.listen(1)

            def refuse():
                conn, _ = listener.accept()
                conn.sendall(b'{"ok":false,"code":22,"error":"too many connections (limit 1)"}\n')
                conn.close()

            thread = threading.Thread(target=refuse)
            thread.start()
            client = SidecarClient(path, timeout=5)
            with self.assertRaises(EliteSQLError) as raised:
                client.ping()
            thread.join()
            listener.close()
            self.assertEqual(raised.exception.code, 22)
            self.assertTrue(raised.exception.retry_safe)

    def test_refusal_is_reported_even_when_the_write_fails(self):
        # The server wrote its refusal and closed before the client sent
        # anything: the write fails (EPIPE), and the buffered reason must
        # still be what the caller sees.
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "refuse.sock")
            listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            listener.bind(path)
            listener.listen(1)

            def refuse():
                conn, _ = listener.accept()
                conn.sendall(b'{"ok":false,"code":22,"error":"too many connections (limit 1)"}\n')
                conn.close()

            thread = threading.Thread(target=refuse)
            thread.start()
            client = SidecarClient(path, timeout=5)
            thread.join()
            listener.close()
            with self.assertRaises(EliteSQLError) as raised:
                client.ping()
            self.assertEqual(raised.exception.code, 22, raised.exception)
            self.assertTrue(raised.exception.retry_safe)


class RealSidecar:
    def __init__(self, test, *, tcp=False, extra=()):
        require(test, cli_binary().exists(), "elitesql CLI binary not built")
        self._dir = tempfile.TemporaryDirectory()
        self.db = Path(self._dir.name) / "sidecar.esql"
        self.sock = Path(self._dir.name) / "sidecar.sock"
        self.token = "resilience-token"
        self.port = free_port() if tcp else None
        self.tcp = tcp
        self.extra = list(extra)
        self.proc = None

    def start(self, create=True):
        args = [str(cli_binary())]
        if create and not self.db.exists():
            args.append("--create")
        args += ["serve", str(self.db)]
        args += ["--tcp", f"127.0.0.1:{self.port}"] if self.tcp else [str(self.sock)]
        args += self.extra
        env = dict(os.environ, ELITESQL_TOKEN=self.token)
        self.proc = subprocess.Popen(
            args, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
        )
        deadline = time.monotonic() + DEADLINE
        while True:
            if self.tcp:
                try:
                    socket.create_connection(("127.0.0.1", self.port), timeout=0.2).close()
                    return self
                except OSError:
                    pass
            elif self.sock.exists():
                return self
            if time.monotonic() > deadline or self.proc.poll() is not None:
                raise RuntimeError("sidecar did not start")
            time.sleep(0.05)

    def stop(self):
        if self.proc is not None and self.proc.poll() is None:
            self.proc.terminate()
            self.proc.wait(timeout=DEADLINE)

    def cleanup(self):
        self.stop()
        self._dir.cleanup()


class RealSidecarTests(unittest.TestCase):
    def test_vectors_in_binary_and_cursor_rows_are_decoded(self):
        import datetime as dt
        server = RealSidecar(self).start()
        self.addCleanup(server.cleanup)
        client = SidecarClient(server.sock, timeout=30)
        self.addCleanup(client.close)
        client.query("CREATE TABLE docs (n int64 NOT NULL, at timestamp, emb vector(4))")
        at = dt.datetime(2026, 12, 20, 15, 30, tzinfo=dt.timezone.utc)
        for n in range(3):
            client.query("INSERT INTO docs (n, at, emb) VALUES (?, ?, ?)", [n, at, [n, 0.5, -0.25, 1.0]])

        # The streaming cursor decodes rows like query() (it returned raw tagged dicts).
        rows = list(client.streaming_cursor("SELECT n, at, emb FROM docs", batch_rows=2))
        self.assertEqual(rows[1], [1, at, [1.0, 0.5, -0.25, 1.0]])

        try:
            import numpy as np
        except ImportError:
            np = None
        for encoding in ("f16", "f32"):
            got = client.query("SELECT emb FROM docs WHERE n = 2", vector_encoding=encoding)["rows"][0][0]
            self.assertEqual(list(map(float, got)), [2.0, 0.5, -0.25, 1.0])
            if np is not None:
                self.assertIsInstance(got, np.ndarray)
                self.assertEqual(got.dtype, np.float32)
            streamed = [r[0] for r in client.streaming_cursor("SELECT emb FROM docs", vector_encoding=encoding)]
            self.assertEqual(sorted(float(v[0]) for v in streamed), [0.0, 1.0, 2.0])
        with self.assertRaises(ValueError):
            client.query("SELECT emb FROM docs", vector_encoding="f8")

        async def run():
            ac = AsyncSidecarClient(str(server.sock))
            got = (await ac.query("SELECT emb FROM docs WHERE n = 1", vector_encoding="f16"))["rows"][0][0]
            self.assertEqual(list(map(float, got)), [1.0, 0.5, -0.25, 1.0])
            async with ac.streaming_cursor("SELECT at, emb FROM docs", vector_encoding="f32") as cur:
                rows = [r async for r in cur]
            self.assertEqual(rows[0][0], at)
            await ac.close()

        asyncio.run(asyncio.wait_for(run(), DEADLINE))

    def test_backup_runs_while_other_clients_keep_writing(self):
        backups = tempfile.TemporaryDirectory()
        self.addCleanup(backups.cleanup)
        server = RealSidecar(self, extra=["--backup-dir", backups.name]).start()
        self.addCleanup(server.cleanup)
        client = SidecarClient(server.sock, timeout=60)
        self.addCleanup(client.close)
        client.query("CREATE TABLE docs (n int64 NOT NULL, body text)")
        with client.transaction() as tx:
            for n in range(3_000):
                tx.insert("docs", {"n": n, "body": "x" * 200})

        stop = threading.Event()
        written = []

        def writer():
            other = SidecarClient(server.sock, timeout=60)
            n = 10_000
            try:
                while not stop.is_set():
                    other.query("INSERT INTO docs (n, body) VALUES (?, 'w')", [n])
                    written.append(n)
                    n += 1
            finally:
                other.close()

        thread = threading.Thread(target=writer)
        thread.start()
        try:
            report = client.backup("nightly")
        finally:
            stop.set()
            thread.join(DEADLINE)
        self.assertTrue(written, "the writer made no progress")
        self.assertTrue(report["verified"])
        self.assertGreaterEqual(report["records"], 3_000)
        self.assertEqual(Path(report["path"]).name, "nightly")
        # The copy holds one committed point: every seeded row, and writer
        # rows only from before the backup began.
        with EliteSQL(report["path"]) as copy:
            rows = copy.query("SELECT count(*) AS n FROM docs")["rows"][0][0]
        self.assertEqual(rows, report["records"])
        self.assertTrue(client.health()["writable"])

        client.create_text_index("docs", "body")
        light = client.backup("light", search_indexes=False)
        self.assertTrue(light["verified"])
        self.assertEqual(light["warnings"], [])
        self.assertEqual(light["records"], client.query("SELECT count(*) FROM docs")["rows"][0][0])
        built = [f.name for f in (Path(light["path"]) / "indexes").glob("*tidx*")]
        self.assertEqual(built, [])

        with self.assertRaises(EliteSQLError) as again:
            client.backup("nightly")
        self.assertIn("already exists", str(again.exception))
        with self.assertRaises(EliteSQLError):
            client.backup("../outside")

    def test_backup_is_refused_without_a_backup_dir(self):
        server = RealSidecar(self).start()
        self.addCleanup(server.cleanup)
        client = SidecarClient(server.sock, timeout=10)
        self.addCleanup(client.close)
        with self.assertRaises(EliteSQLError) as raised:
            client.backup("b")
        self.assertIn("--backup-dir", str(raised.exception))

    def test_async_tcp_lazy_connect_with_token(self):
        server = RealSidecar(self, tcp=True).start()
        self.addCleanup(server.cleanup)

        async def run():
            client = AsyncSidecarClient(host="127.0.0.1", port=server.port, token=server.token)
            # No explicit connect(): the first call connects and authenticates.
            self.assertTrue(await client.ping())
            await client.close()

        asyncio.run(asyncio.wait_for(run(), DEADLINE))

    def test_async_tcp_survives_a_server_restart(self):
        server = RealSidecar(self, tcp=True).start()
        self.addCleanup(server.cleanup)

        async def run():
            client = AsyncSidecarClient(
                host="127.0.0.1", port=server.port, token=server.token, timeout=5
            )
            self.assertTrue(await client.ping())
            server.stop()
            server.start(create=False)
            # The call that meets the dead connection may fail fast with IO;
            # it must never hang, and the client must recover.
            try:
                await client.ping()
            except EliteSQLError as error:
                self.assertEqual(error.code, EliteSQLError.IO)
            self.assertTrue(await client.ping())
            await client.close()

        asyncio.run(asyncio.wait_for(run(), DEADLINE * 2))

    def test_sync_client_recovers_after_a_server_restart(self):
        self._sync_recovers_after_a_restart(tcp=False)

    def test_sync_tcp_client_recovers_after_a_server_restart(self):
        # Over TCP the reconnect also re-authenticates.
        self._sync_recovers_after_a_restart(tcp=True)

    def _sync_recovers_after_a_restart(self, tcp):
        server = RealSidecar(self, tcp=tcp).start()
        self.addCleanup(server.cleanup)
        if tcp:
            client = SidecarClient(
                host="127.0.0.1", port=server.port, token=server.token, timeout=5
            )
        else:
            client = SidecarClient(server.sock, timeout=5)
        self.assertTrue(client.ping())
        server.stop()
        server.start(create=False)
        try:
            client.ping()
        except EliteSQLError as error:
            self.assertEqual(error.code, EliteSQLError.IO)
        self.assertTrue(client.ping())
        client.close()

    def test_a_write_after_an_idle_close_is_sent_on_a_new_connection(self):
        server = RealSidecar(self, extra=("--idle-timeout", "0.3")).start()
        self.addCleanup(server.cleanup)
        client = SidecarClient(server.sock, timeout=5)
        client.query("CREATE TABLE t (n int64)")
        time.sleep(1.0)  # the server closes the idle connection
        # Nothing was sent on the dead connection: no "maybe published" IO
        # error, the write simply goes through.
        client.query("INSERT INTO t (n) VALUES (1)")
        self.assertEqual(client.query("SELECT n FROM t")["rows"], [[1]])
        client.close()

        async def run():
            aclient = AsyncSidecarClient(server.sock, timeout=5)
            await aclient.query("INSERT INTO t (n) VALUES (2)")
            await asyncio.sleep(1.0)
            await aclient.query("INSERT INTO t (n) VALUES (3)")
            result = await aclient.query("SELECT n FROM t ORDER BY n")
            await aclient.close()
            return result["rows"]

        self.assertEqual(asyncio.run(asyncio.wait_for(run(), DEADLINE)), [[1], [2], [3]])

    def test_health_reports_the_sidecar_database(self):
        server = RealSidecar(self).start()
        self.addCleanup(server.cleanup)
        client = SidecarClient(server.sock, timeout=5)
        report = client.health()
        self.assertEqual(
            set(report),
            {"writable", "fenced", "last_maintenance_error", "version", "handler_panics"},
        )
        self.assertIs(report["writable"], True)
        self.assertEqual(report["handler_panics"], 0)
        self.assertIsNone(report["fenced"])
        client.close()

        async def run():
            async_client = AsyncSidecarClient(server.sock)
            self.assertIs((await async_client.health())["writable"], True)
            await async_client.close()

        asyncio.run(asyncio.wait_for(run(), DEADLINE))

    def test_forked_child_uses_its_own_connection(self):
        if not hasattr(os, "fork"):
            self.skipTest("no fork on this platform")
        server = RealSidecar(self).start()
        self.addCleanup(server.cleanup)
        client = SidecarClient(server.sock, timeout=5)
        client.query("CREATE TABLE t (n int64)")
        client.query("INSERT INTO t (n) VALUES (1)")
        read_fd, write_fd = os.pipe()
        pid = os.fork()
        if pid == 0:  # child
            os.close(read_fd)
            try:
                rows = client.query("SELECT n FROM t")["rows"]
                os.write(write_fd, json.dumps(rows).encode())
            except BaseException as error:  # pragma: no cover - reported below
                os.write(write_fd, json.dumps(str(error)).encode())
            finally:
                os._exit(0)
        os.close(write_fd)
        # The parent keeps using the inherited socket meanwhile.
        for _ in range(20):
            self.assertEqual(client.query("SELECT n FROM t")["rows"], [[1]])
        os.waitpid(pid, 0)
        with os.fdopen(read_fd) as pipe:
            self.assertEqual(json.loads(pipe.read()), [[1]])
        client.close()


if __name__ == "__main__":
    unittest.main()
