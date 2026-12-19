"""Spanish analyzer, query operators, range filters and snippets from Python.

The same scenario runs against the embedded database (PyO3 extension, or the
ctypes C ABI when ``ELITESQL_USE_CTYPES=1``), ``AsyncEliteSQL`` and both
sidecar clients, so every path that turns Python arguments into a search is
exercised.
"""

import asyncio
import datetime as dt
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
    SidecarClient,
)

T0 = dt.datetime(2026, 12, 1, 8, 0, tzinfo=dt.timezone.utc)

ROWS = [
    ("rpp", "Elecciones en el Perú: el jurado electoral publicó resultados", 0),
    ("exitosa", "La elección del nuevo alcalde de Lima se define hoy", 1),
    ("rpp", "Fútbol peruano: Universitario y Alianza empatan", 2),
    ("pbo", "Encuesta: los peruanos opinan sobre las elecciones regionales", 3),
    ("rpp", "El Perú y Bolivia firman acuerdo comercial; elecciones en Bolivia", 4),
]

CREATE = (
    "CREATE TABLE segments (id int AUTO_INCREMENT PRIMARY KEY, station text NOT NULL, "
    "started_at timestamp NOT NULL, text text NOT NULL)"
)
INSERT = "INSERT INTO segments (station, started_at, text) VALUES (%s, %s, %s)"


def _texts(hits):
    return [h["record"]["text"] for h in hits]


def _check(test, search_text, search_hybrid):
    hits = search_text("segments", "text", "eleccion peru", top_k=10)
    test.assertEqual(_texts(hits)[0], ROWS[0][1])

    hits = search_text("segments", "text", '"elecciones en el peru"', top_k=10)
    test.assertEqual(_texts(hits), [ROWS[0][1]])

    hits = search_text("segments", "text", "eleccion peru", top_k=10, match_all=True)
    test.assertEqual(sorted(_texts(hits)), sorted([ROWS[0][1], ROWS[4][1]]))

    hits = search_text("segments", "text", "elecciones -bolivia", top_k=10)
    test.assertNotIn(ROWS[4][1], _texts(hits))
    test.assertEqual(len(hits), 3)

    hits = search_text("segments", "text", "lima OR futbol", top_k=10, match_all=True)
    test.assertEqual(sorted(_texts(hits)), sorted([ROWS[1][1], ROWS[2][1]]))

    # Ranges: a timestamp BETWEEN, and >= / < with a station equality.
    hits = search_text(
        "segments", "text", "elecciones", top_k=10,
        filter={"started_at": {"between": (T0 + dt.timedelta(hours=1), T0 + dt.timedelta(hours=3))}},
    )
    test.assertEqual(sorted(_texts(hits)), sorted([ROWS[1][1], ROWS[3][1]]))
    hits = search_text(
        "segments", "text", "elecciones", top_k=10,
        filter={"station": "rpp", "started_at": {">=": T0 + dt.timedelta(hours=1),
                                                 "<": T0 + dt.timedelta(hours=10)}},
    )
    test.assertEqual(_texts(hits), [ROWS[4][1]])

    # Snippets only when asked; columns=[] still gets one.
    hits = search_text("segments", "text", "eleccion peru", top_k=1)
    test.assertNotIn("snippet", hits[0])
    hits = search_text(
        "segments", "text", "eleccion peru", top_k=1, columns=[],
        highlight={"start": "[", "stop": "]", "max_words": 6, "ellipsis": "..."},
    )
    test.assertEqual(hits[0]["snippet"], "[Elecciones] en el [Perú]: el jurado...")
    test.assertNotIn("text", hits[0]["record"])
    hits = search_text("segments", "text", "bolivia", top_k=1, highlight=True)
    test.assertIn("<b>Bolivia</b>", hits[0]["snippet"])

    hybrid = search_hybrid(
        "segments", text=("text", "elecciones"), top_k=10,
        filter={"started_at": {"<": T0 + dt.timedelta(hours=2)}},
    )
    test.assertEqual(sorted(_texts(hybrid)), sorted([ROWS[0][1], ROWS[1][1]]))


def _seed(query, create_text_index, positions):
    query(CREATE)
    create_text_index("segments", "text", language="es", positions=positions)
    for station, text, hours in ROWS:
        query(INSERT, [station, T0 + dt.timedelta(hours=hours), text])


class EmbeddedTextSearchTests(unittest.TestCase):
    def test_spanish_search_operators_ranges_and_snippets(self):
        for positions in (False, True):
            with self.subTest(positions=positions), tempfile.TemporaryDirectory() as tmp:
                with EliteSQL(Path(tmp) / "es.esql") as db:
                    _seed(db.query, db.create_text_index, positions)
                    _check(self, db.search_text, db.search_hybrid)
                    db.checkpoint()
                # Reopened: the analyzer comes back from the catalog.
                with EliteSQL(Path(tmp) / "es.esql") as db:
                    _check(self, db.search_text, db.search_hybrid)

    def test_default_index_is_unchanged_and_bad_language_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            with EliteSQL(Path(tmp) / "plain.esql") as db:
                db.query(CREATE)
                db.create_text_index("segments", "text")
                for station, text, hours in ROWS:
                    db.query(INSERT, [station, T0 + dt.timedelta(hours=hours), text])
                self.assertEqual(db.search_text("segments", "text", "eleccion"), [])
                self.assertEqual(len(db.search_text("segments", "text", "elecciones")), 3)
                with self.assertRaises(EliteSQLError):
                    db.create_text_index("segments", "station", language="klingon")

    def test_async_wrapper(self):
        async def run():
            with tempfile.TemporaryDirectory() as tmp:
                async with AsyncEliteSQL(Path(tmp) / "async.esql") as db:
                    await db.query(CREATE)
                    await db.create_text_index("segments", "text", language="es")
                    for station, text, hours in ROWS:
                        await db.query(INSERT, [station, T0 + dt.timedelta(hours=hours), text])
                    hits = await db.search_text(
                        "segments", "text", '"elecciones en el peru"', match_all=True,
                        highlight=True,
                    )
                    self.assertEqual(len(hits), 1)
                    self.assertIn("<b>Perú</b>", hits[0]["snippet"])
                    hybrid = await db.search_hybrid(
                        "segments", text=("text", "elecciones"), top_k=10,
                        filter={"started_at": {"<": T0 + dt.timedelta(hours=2)}},
                    )
                    self.assertEqual(len(hybrid), 2)

        asyncio.run(run())


def _sidecar_binary():
    for profile in ("debug", "release"):
        path = REPO / "target" / profile / "elitesql"
        if path.exists():
            return path
    return None


class SidecarTextSearchTests(unittest.TestCase):
    def _serve(self, tmp):
        bin_path = _sidecar_binary()
        require(self, bin_path is not None, "elitesql CLI binary not built")
        sock = Path(tmp) / "s.sock"
        proc = subprocess.Popen(
            [str(bin_path), "--create", "serve", str(Path(tmp) / "s.esql"), str(sock)],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        deadline = time.monotonic() + 10
        while not sock.exists():
            if time.monotonic() > deadline:
                proc.kill()
                raise TimeoutError("sidecar socket did not appear")
            time.sleep(0.05)
        return proc, sock

    def test_sync_client(self):
        with tempfile.TemporaryDirectory() as tmp:
            proc, sock = self._serve(tmp)
            try:
                client = SidecarClient(sock, timeout=10)
                _seed(client.query, client.create_text_index, positions=True)
                _check(self, client.search_text, client.search_hybrid)
                client.close()
            finally:
                proc.terminate()
                proc.wait(10)

    def test_async_client(self):
        async def run(sock):
            async with AsyncSidecarClient(sock) as client:
                await client.query(CREATE)
                await client.create_text_index("segments", "text", language="es")
                for station, text, hours in ROWS:
                    await client.query(INSERT, [station, T0 + dt.timedelta(hours=hours), text])
                hits = await client.search_text(
                    "segments", "text", "eleccion peru", match_all=True, highlight=True,
                    filter={"started_at": {"<=": T0}},
                )
                self.assertEqual(len(hits), 1)
                self.assertIn("<b>Elecciones</b>", hits[0]["snippet"])
                hybrid = await client.search_hybrid(
                    "segments", text=("text", "elecciones"), top_k=10,
                    filter={"started_at": {"<": T0 + dt.timedelta(hours=2)}},
                )
                self.assertEqual(len(hybrid), 2)

        with tempfile.TemporaryDirectory() as tmp:
            proc, sock = self._serve(tmp)
            try:
                asyncio.run(run(sock))
            finally:
                proc.terminate()
                proc.wait(10)


if __name__ == "__main__":
    unittest.main()
