import datetime as dt
import ctypes
import platform
import sys
import tempfile
import threading
import unittest
from pathlib import Path


PYTHON_BINDING = Path(__file__).resolve().parents[1]
REPO = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(PYTHON_BINDING))
sys.path.insert(0, str(Path(__file__).resolve().parent))

from _support import require  # noqa: E402

from elitesql import EliteSQL, EliteSQLError, SidecarQueryCursor, _encode_params  # noqa: E402


LIB_NAME = {
    "Darwin": "libelitesql.dylib",
    "Linux": "libelitesql.so",
}.get(platform.system(), "elitesql.dll")
LIB_PATH = REPO / "target" / "debug" / LIB_NAME


class ParameterEncodingTests(unittest.TestCase):
    def test_python_values_are_encoded_with_explicit_types(self):
        encoded = _encode_params(
            [
                b"\x00\xff",
                dt.date(2026, 8, 8),
                dt.time(12, 34, 56, 7),
                dt.datetime(2026, 8, 8, 12, 34, 56, 7, tzinfo=dt.timezone.utc),
                {"nested": [1, True, None]},
                [0.25, -1.0, 3.5],
            ]
        )
        self.assertEqual(encoded[0], {"$t": "blob", "hex": "00ff"})
        self.assertEqual(encoded[1]["$t"], "date")
        self.assertEqual(encoded[2], {"$t": "time", "us": 45_296_000_007})
        self.assertEqual(encoded[3]["$t"], "timestamp")
        self.assertEqual(encoded[4]["$t"], "json")
        self.assertEqual(encoded[5], {"$t": "json", "v": [0.25, -1.0, 3.5]})

    def test_parameter_container_must_be_sequence_or_mapping(self):
        with self.assertRaises(TypeError):
            _encode_params("not-a-parameter-sequence")

    def test_close_waits_for_active_native_handle_leases(self):
        closed = threading.Event()

        class FakeLib:
            @staticmethod
            def elitesql_close(_handle):
                closed.set()
                return 0

        db = EliteSQL.__new__(EliteSQL)
        db._lib = FakeLib()
        db._handle = ctypes.c_void_p(1)
        db._lifecycle_lock = threading.RLock()
        db._lifecycle = threading.Condition(db._lifecycle_lock)
        db._active_calls = 0
        db._closing = False
        entered = threading.Event()
        release = threading.Event()

        def use_handle():
            with db._lease():
                entered.set()
                release.wait(2)

        user = threading.Thread(target=use_handle)
        user.start()
        self.assertTrue(entered.wait(2))
        closer = threading.Thread(target=db.close)
        closer.start()
        with db._lifecycle:
            self.assertTrue(db._lifecycle.wait_for(lambda: db._closing, timeout=2))
        self.assertFalse(closed.is_set())
        release.set()
        user.join(2)
        closer.join(2)
        self.assertTrue(closed.is_set())
        self.assertIsNone(db._handle)

    def test_sidecar_streaming_cursor_pulls_batches_and_releases_connection(self):
        class FakeSidecar:
            def __init__(self):
                self._lock = threading.Lock()
                self.requests = []
                self.batches = iter(
                    [
                        {"rows": [[1], [2]], "done": False},
                        {"rows": [[3]], "done": True},
                    ]
                )

            def _call(self, request, _locked=True):
                self.requests.append(request)
                if request["op"] == "query_open":
                    return {"columns": ["n"]}
                if request["op"] == "query_next":
                    return next(self.batches)
                if request["op"] == "query_close":
                    return True
                raise AssertionError(request)

        client = FakeSidecar()
        cursor = SidecarQueryCursor(client, "SELECT n FROM docs", None, 2)
        self.assertEqual(cursor.columns, ["n"])
        self.assertTrue(client._lock.locked())
        self.assertEqual(cursor.fetchmany(2), [[1], [2]])
        self.assertEqual(cursor.fetchall(), [[3]])
        self.assertFalse(client._lock.locked())
        self.assertEqual([request["op"] for request in client.requests], [
            "query_open", "query_next", "query_next"
        ])


class SidecarRequestIdTests(unittest.TestCase):
    def _client_over(self, responses):
        import io
        import socket as _socket
        from elitesql import SidecarClient

        client = SidecarClient.__new__(SidecarClient)
        client._lock = threading.Lock()
        client._next_id = 0
        client._broken = None
        client._timeout = None
        sent = []

        class Pipe(io.BytesIO):
            def write(self, payload):
                sent.append(payload)
                return len(payload)

            def flush(self):
                pass

            def readline(self):
                answer = responses.pop(0)
                if isinstance(answer, BaseException):
                    raise answer
                return answer

        client._file = Pipe()
        # A connected, idle pair: an unconnected socket reads as closed on
        # Linux (select reports it readable and recv fails with ENOTCONN), so
        # the client would take it for a server that hung up.
        client._sock, peer = _socket.socketpair()
        self.addCleanup(client._sock.close)
        self.addCleanup(peer.close)
        return client, sent

    def test_every_request_carries_an_id_the_response_must_echo(self):
        import json

        client, sent = self._client_over([b'{"ok":true,"id":1,"result":"pong"}\n'])
        self.assertEqual(client.ping(), True)
        self.assertEqual(json.loads(sent[0])["id"], 1)

    def _reconnects_to(self, client, responses):
        """Make the client's next reconnect open a fresh fake stream."""
        opened = []

        def fake_connect():
            fresh, _ = self._client_over(responses)
            client._file, client._sock = fresh._file, fresh._sock
            opened.append(True)

        client._connect = fake_connect
        return opened

    def test_a_late_or_foreign_response_closes_the_connection(self):
        client, _ = self._client_over([
            b'{"ok":true,"id":7,"result":{"inserted":["x"]}}\n',
            b'{"ok":true,"id":2,"result":"pong"}\n',
        ])
        with self.assertRaises(EliteSQLError) as raised:
            client.ping()
        self.assertEqual(raised.exception.code, EliteSQLError.IO)
        self.assertTrue(raised.exception.maybe_published)
        # The stream position is unknown: the old connection is never read
        # again. The next call opens a new one instead.
        opened = self._reconnects_to(client, [b'{"ok":true,"id":2,"result":"pong"}\n'])
        self.assertTrue(client.ping())
        self.assertEqual(opened, [True])

    def test_a_failing_flush_on_close_still_closes_the_socket(self):
        client, _ = self._client_over([])

        class DeadFile:
            def close(self):
                raise BrokenPipeError("unsent request on a dead connection")

        client._file = DeadFile()
        client._break("server closed the connection")
        self.assertEqual(client._sock.fileno(), -1, "socket left open")

    def test_timeout_drops_the_connection_and_the_next_call_reconnects(self):
        import socket as _socket

        client, _ = self._client_over([_socket.timeout(), b'{"ok":true,"id":2,"result":"pong"}\n'])
        with self.assertRaises(EliteSQLError) as raised:
            client.ping()
        self.assertEqual(raised.exception.code, EliteSQLError.IO)
        self.assertIn("verify before retrying", str(raised.exception))
        opened = self._reconnects_to(client, [b'{"ok":true,"id":2,"result":"pong"}\n'])
        self.assertTrue(client.ping())
        self.assertEqual(opened, [True])

    def test_a_connection_lost_inside_a_transaction_is_not_replaced(self):
        import socket as _socket

        client, _ = self._client_over([
            b'{"ok":true,"id":1,"result":true}\n',
            _socket.timeout(),
        ])
        tx = client.transaction()
        with self.assertRaises(EliteSQLError):
            tx.query("INSERT INTO t (n) VALUES (1)")
        opened = self._reconnects_to(client, [b'{"ok":true,"id":3,"result":"pong"}\n'])
        # Still inside the transaction: its outcome is unknown, no silent
        # replacement connection.
        with self.assertRaises(EliteSQLError) as raised:
            tx.query("INSERT INTO t (n) VALUES (2)")
        self.assertEqual(raised.exception.code, EliteSQLError.IO)
        self.assertEqual(opened, [])
        tx.rollback()
        self.assertFalse(client._lock.locked())
        self.assertTrue(client.ping())
        self.assertEqual(opened, [True])

    def test_rollback_after_an_expired_transaction_keeps_the_21(self):
        client, sent = self._client_over([
            b'{"ok":true,"id":1,"result":true}\n',
            b'{"ok":false,"id":2,"code":21,"error":"expired"}\n',
        ])
        with self.assertRaises(EliteSQLError) as raised:
            with client.transaction() as tx:
                tx.query("INSERT INTO t (n) VALUES (1)")
        self.assertEqual(raised.exception.code, EliteSQLError.TRANSACTION_EXPIRED)
        self.assertTrue(raised.exception.retry_safe)
        self.assertEqual(len(sent), 2, "no rollback request after code 21")
        self.assertFalse(client._lock.locked())

    def test_run_transaction_retries_an_expired_transaction(self):
        client, _ = self._client_over([
            b'{"ok":true,"id":1,"result":true}\n',
            b'{"ok":false,"id":2,"code":21,"error":"expired"}\n',
            b'{"ok":true,"id":3,"result":true}\n',
            b'{"ok":true,"id":4,"result":{"affected":1}}\n',
            b'{"ok":true,"id":5,"result":7}\n',
        ])
        result = client.run_transaction(lambda tx: tx.query("UPDATE t SET n = 1"))
        self.assertEqual(result, {"affected": 1})
        self.assertEqual(client._session, None)

    def test_retry_classification(self):
        self.assertTrue(EliteSQLError(9, "x").retry_safe)
        self.assertTrue(EliteSQLError(21, "x").retry_safe)
        self.assertFalse(EliteSQLError(17, "x").retry_safe)
        self.assertTrue(EliteSQLError(17, "x").maybe_published)
        self.assertFalse(EliteSQLError(11, "x").maybe_published)


class EmbeddedParameterTests(unittest.TestCase):
    def setUp(self):
        require(self, LIB_PATH.is_file(), f"build {LIB_PATH} first")

    def test_full_int64_range_and_identity_metadata_roundtrip(self):
        with tempfile.TemporaryDirectory() as directory:
            with EliteSQL(Path(directory) / "integers.esql", lib_path=str(LIB_PATH)) as db:
                db.query("CREATE TABLE numbers(n int)")
                values = [-(2 ** 63), -9007199254740993, 9007199254740991, 9007199254740993, 2 ** 63 - 1]
                for value in values:
                    db.query("INSERT INTO numbers(n) VALUES(?)", [value])
                self.assertEqual(db.query("SELECT n FROM numbers")["rows"], [[value] for value in values])
                db.query("CREATE TABLE ids(id int AUTO_INCREMENT PRIMARY KEY)")
                result = db.query("INSERT INTO ids(id) VALUES(?)", [9007199254740993])
                self.assertEqual(result["lastrowid"], 9007199254740993)
                self.assertEqual(result["identity"]["values"], [9007199254740993])

    def test_roundtrip_named_limit_and_injection_payload(self):
        with tempfile.TemporaryDirectory() as directory:
            with EliteSQL(Path(directory) / "params.esql", lib_path=str(LIB_PATH)) as db:
                db.query(
                    "CREATE TABLE docs (name text NOT NULL, payload blob NOT NULL, day date NOT NULL, metadata json NOT NULL, embedding vector(3) NOT NULL)"
                )
                hostile = "x' OR TRUE --"
                db.query(
                    "INSERT INTO docs (name, payload, day, metadata, embedding) VALUES (%s, %s, %s, %s, %s)",
                    [
                        hostile,
                        b"\x00\xff",
                        dt.date(2026, 8, 8),
                        {"safe": True},
                        [0.25, -1.0, 3.5],
                    ],
                )
                result = db.query(
                    "SELECT name, payload, day, metadata, embedding FROM docs WHERE name = %(name)s LIMIT %(limit)s",
                    {"name": hostile, "limit": 1},
                )
                self.assertEqual(result["rows"][0][0], hostile)
                self.assertEqual(result["rows"][0][1], b"\x00\xff")
                self.assertEqual(result["rows"][0][2], dt.date(2026, 8, 8))
                self.assertEqual(result["rows"][0][3], {"safe": True})
                self.assertEqual(result["rows"][0][4], [0.25, -1.0, 3.5])

                with self.assertRaises(EliteSQLError):
                    db.query("SELECT * FROM docs", ["unused"])

    def test_structured_transaction_is_atomic_and_returns_identity(self):
        with tempfile.TemporaryDirectory() as directory:
            with EliteSQL(Path(directory) / "txn.esql", lib_path=str(LIB_PATH)) as db:
                db.query(
                    "CREATE TABLE docs (doc_id int AUTO_INCREMENT, title text NOT NULL, done bool NOT NULL)"
                )
                with db.transaction() as tx:
                    inserted = tx.execute(
                        "INSERT INTO docs (title, done) VALUES (%s, %s) RETURNING id, doc_id",
                        ["contract", False],
                    ).fetchone()
                    self.assertEqual(inserted[1], 1)
                    changed = tx.execute(
                        "UPDATE docs SET done = %s WHERE id = %s", [True, inserted[0]]
                    )
                    self.assertEqual(changed.rowcount, 1)
                    self.assertTrue(tx.get("docs", inserted[0])["done"])
                self.assertEqual(
                    db.query("SELECT doc_id, done FROM docs")["rows"], [[1, True]]
                )

                with self.assertRaises(RuntimeError):
                    with db.transaction() as tx:
                        tx.insert("docs", {"title": "rolled back", "done": False})
                        raise RuntimeError("abort")
                self.assertEqual(db.query("SELECT count(*) AS n FROM docs")["rows"], [[1]])

    def test_dbapi_cursor_exposes_integer_lastrowid_and_fetch_methods(self):
        with tempfile.TemporaryDirectory() as directory:
            with EliteSQL(Path(directory) / "cursor.esql", lib_path=str(LIB_PATH)) as db:
                db.query("CREATE TABLE docs (doc_id int AUTO_INCREMENT, title varchar(20) NOT NULL)")
                cursor = db.cursor()
                returned = cursor.execute(
                    "INSERT INTO docs (title) VALUES (%s)", ["contract"]
                )
                self.assertIs(returned, cursor)
                self.assertEqual(cursor.lastrowid, 1)
                self.assertEqual(cursor.rowcount, 1)

                cursor.executemany(
                    "INSERT INTO docs (title) VALUES (%s)",
                    [["second"], ["third"]],
                )
                self.assertEqual(cursor.rowcount, 2)
                self.assertEqual(cursor.lastrowid, 3)
                cursor.execute("SELECT doc_id, title FROM docs ORDER BY doc_id")
                self.assertEqual(cursor.fetchone(), [1, "contract"])
                self.assertEqual(cursor.fetchmany(1), [[2, "second"]])
                self.assertEqual(cursor.fetchall(), [[3, "third"]])
                self.assertIsNone(cursor.fetchone())


if __name__ == "__main__":
    unittest.main()


class LibraryVersionTests(unittest.TestCase):
    def test_a_library_of_another_version_is_refused(self):
        import elitesql

        require(self, LIB_PATH.is_file(), f"build {LIB_PATH} first")
        original = elitesql.__version__
        elitesql.__version__ = "0.0.1"
        try:
            with self.assertRaises(EliteSQLError) as raised:
                elitesql._load_lib(str(LIB_PATH))
            self.assertIn("version mismatch", str(raised.exception))
        finally:
            elitesql.__version__ = original
        self.assertIsNotNone(elitesql._load_lib(str(LIB_PATH)))

    def test_versions_agree(self):
        import elitesql

        require(self, LIB_PATH.is_file(), f"build {LIB_PATH} first")
        lib = elitesql._load_lib(str(LIB_PATH))
        self.assertEqual(elitesql._pep440(lib.elitesql_version().decode()), elitesql.__version__)
