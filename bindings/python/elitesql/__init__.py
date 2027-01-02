"""EliteSQL Python binding.

Two ways to use it:

- ``EliteSQL``: embedded, in-process, over the C ABI (libelitesql) via ctypes.
  ctypes releases the GIL during every foreign call, so DB operations from
  multiple Python threads genuinely run in parallel inside the Rust engine.
  One process owns the database (lock file); use threads or async within it.

- ``SidecarClient``: connects to an ``elitesql serve`` process, over a Unix
  socket (the deployment mode for gunicorn/uwsgi with multiple workers: every
  worker talks to the single engine process) or over TCP with a token, when the
  app runs on a different host than the database.

Values: scalars map to Python natively; dates/times/timestamps arrive as
``datetime.date`` / ``datetime.time`` / ``datetime.datetime`` (UTC), blobs as
``bytes``, vectors as ``list[float]``.
"""

from __future__ import annotations

import array as _array
import ctypes
import datetime as _dt
import json
import math
import os
import select
import socket
import threading
import weakref
from contextlib import contextmanager
from pathlib import Path
from typing import Any, Iterable, Optional

# Kept equal to the Rust workspace version by scripts/check-versions.sh.
__version__ = "0.2.0b14"

__all__ = [
    "EliteSQL", "SidecarClient", "Snapshot", "Transaction", "SidecarTransaction", "Cursor",
    "AsyncEliteSQL", "AsyncTransaction", "AsyncSidecarClient",
    "AsyncSidecarTransaction", "AsyncSidecarQueryCursor",
    "EliteSQLError",
    "check", "repair",
]

try:
    from . import _native as _NATIVE  # type: ignore[attr-defined]
except ImportError:
    _NATIVE = None


def _rethrow_native(exc: RuntimeError) -> None:
    if len(exc.args) == 2 and isinstance(exc.args[0], int) and isinstance(exc.args[1], str):
        raise EliteSQLError(exc.args[0], exc.args[1]) from None
    raise exc


class EliteSQLError(Exception):
    """Engine error; ``code`` carries the stable elitesql status code."""

    def __init__(self, code: int, message: str):
        super().__init__(f"[elitesql:{code}] {message}")
        self.code = code

    # Stable status codes (see README "Error codes and retries").
    IO = 1                 # I/O failure. Over the sidecar, also a lost connection:
                           # a commit that was already sent MAY be published.
    CORRUPT = 2
    CONFLICT_RETRY = 9     # optimistic conflict: safe to retry the whole transaction
    DATABASE_LOCKED = 10
    UNIQUE_VIOLATION = 11
    READ_ONLY = 13
    MEMORY_LIMIT = 16
    COMMIT_UNKNOWN = 17    # the write IS published; only its crash durability is
                           # unknown. Never retry blindly: verify, then decide.
    QUERY_INTERRUPTED = 18
    DISK_FULL = 19         # below min_free_bytes; the write was not applied
    AUTH = 20              # sidecar: missing or wrong token
    TRANSACTION_EXPIRED = 21  # sidecar: rolled back at the deadline; retry as a whole
    SERVER_BUSY = 22       # sidecar: connection limit reached; nothing was executed
    PERMISSION_DENIED = 23  # sidecar: the token's role does not allow it; nothing was executed

    @property
    def retry_safe(self) -> bool:
        """True when nothing of the failed unit of work can have been published."""
        return self.code in (self.CONFLICT_RETRY, self.TRANSACTION_EXPIRED, self.SERVER_BUSY)

    @property
    def maybe_published(self) -> bool:
        """True when the write may already be visible despite the error."""
        return self.code in (self.COMMIT_UNKNOWN, self.IO)


# --- library loading -------------------------------------------------------

_LIB = None
_LIB_LOCK = threading.Lock()


def _candidate_paths() -> Iterable[Path]:
    env = os.environ.get("ELITESQL_LIB")
    if env:
        yield Path(env)
    here = Path(__file__).resolve()
    names = {
        "darwin": "libelitesql.dylib",
        "linux": "libelitesql.so",
    }.get(os.uname().sysname.lower() if hasattr(os, "uname") else "linux", "libelitesql.so")
    for base in [here.parent, *here.parents]:
        for sub in ("", "target/release", "target/debug"):
            yield base / sub / names
        if (base / "Cargo.toml").exists():
            break


def _pep440(version: str) -> str:
    """0.2.0-beta.1 -> 0.2.0b1, the spelling the Python package uses."""
    for rust, pep in (("-alpha.", "a"), ("-beta.", "b"), ("-rc.", "rc")):
        version = version.replace(rust, pep)
    return version


def _load_lib(explicit: Optional[str] = None) -> ctypes.CDLL:
    global _LIB
    with _LIB_LOCK:
        if _LIB is not None and explicit is None:
            return _LIB
        paths = [Path(explicit)] if explicit else list(_candidate_paths())
        last_err = None
        mismatched = []
        for p in paths:
            if not p.is_file():
                continue
            try:
                lib = ctypes.CDLL(str(p))
            except OSError as e:  # pragma: no cover
                last_err = e
                continue
            try:
                _configure(lib)
            except AttributeError as missing:
                # An older build of the same version (a forgotten
                # target/release next to a fresh target/debug) lacks newer
                # entry points: try the next candidate.
                mismatched.append(f"{p} is an older build ({missing})")
                continue
            # A stale library (an old ELITESQL_LIB, a forgotten target/debug
            # build) would run an older engine against this package's
            # expectations, silently.
            found = _pep440(lib.elitesql_version().decode())
            if found != __version__ and os.environ.get("ELITESQL_ALLOW_VERSION_MISMATCH") != "1":
                mismatched.append(f"{p} is {found}")
                continue
            _LIB = lib
            return lib
        if mismatched:
            raise EliteSQLError(
                8,
                f"no matching libelitesql for this package ({__version__}; version mismatch "
                "or an older build): "
                + "; ".join(mismatched)
                + ". Point ELITESQL_LIB at the matching library (or set "
                "ELITESQL_ALLOW_VERSION_MISMATCH=1 to accept it).",
            )
        raise EliteSQLError(
            8,
            "libelitesql not found; build it with `cargo build --release -p elitesql-ffi` "
            "or set ELITESQL_LIB=/path/to/libelitesql.dylib"
            + (f" (last error: {last_err})" if last_err else ""),
        )


def _configure(lib: ctypes.CDLL) -> None:
    lib.elitesql_open.restype = ctypes.c_uint32
    lib.elitesql_open.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.POINTER(ctypes.c_void_p)]
    lib.elitesql_close.restype = ctypes.c_uint32
    lib.elitesql_close.argtypes = [ctypes.c_void_p]
    lib.elitesql_query.restype = ctypes.c_uint32
    lib.elitesql_query.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.POINTER(ctypes.c_void_p)]
    lib.elitesql_query_params.restype = ctypes.c_uint32
    lib.elitesql_query_params.argtypes = [
        ctypes.c_void_p, ctypes.c_char_p, ctypes.c_char_p,
        ctypes.POINTER(ctypes.c_void_p),
    ]
    lib.elitesql_txn_begin.restype = ctypes.c_uint32
    lib.elitesql_txn_begin.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_void_p)]
    lib.elitesql_txn_query_params.restype = ctypes.c_uint32
    lib.elitesql_txn_query_params.argtypes = [
        ctypes.c_void_p, ctypes.c_char_p, ctypes.c_char_p, ctypes.POINTER(ctypes.c_void_p),
    ]
    lib.elitesql_txn_insert.restype = ctypes.c_uint32
    lib.elitesql_txn_insert.argtypes = [
        ctypes.c_void_p, ctypes.c_char_p, ctypes.c_char_p, ctypes.POINTER(ctypes.c_void_p),
    ]
    lib.elitesql_txn_get.restype = ctypes.c_uint32
    lib.elitesql_txn_get.argtypes = [
        ctypes.c_void_p, ctypes.c_char_p, ctypes.c_char_p, ctypes.POINTER(ctypes.c_void_p),
    ]
    lib.elitesql_txn_update.restype = ctypes.c_uint32
    lib.elitesql_txn_update.argtypes = [
        ctypes.c_void_p, ctypes.c_char_p, ctypes.c_char_p, ctypes.c_char_p,
    ]
    lib.elitesql_txn_delete.restype = ctypes.c_uint32
    lib.elitesql_txn_delete.argtypes = [
        ctypes.c_void_p, ctypes.c_char_p, ctypes.c_char_p, ctypes.POINTER(ctypes.c_bool),
    ]
    lib.elitesql_txn_commit.restype = ctypes.c_uint32
    lib.elitesql_txn_commit.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_uint64)]
    lib.elitesql_txn_rollback.restype = ctypes.c_uint32
    lib.elitesql_txn_rollback.argtypes = [ctypes.c_void_p]
    lib.elitesql_txn_close.restype = ctypes.c_uint32
    lib.elitesql_txn_close.argtypes = [ctypes.c_void_p]
    lib.elitesql_search_vector.restype = ctypes.c_uint32
    lib.elitesql_search_vector.argtypes = [
        ctypes.c_void_p,
        ctypes.c_char_p,
        ctypes.POINTER(ctypes.c_void_p),
    ]
    lib.elitesql_create_vector_index.restype = ctypes.c_uint32
    lib.elitesql_create_vector_index.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
    lib.elitesql_create_text_index.restype = ctypes.c_uint32
    lib.elitesql_create_text_index.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
    lib.elitesql_search_text.restype = ctypes.c_uint32
    lib.elitesql_search_text.argtypes = [
        ctypes.c_void_p, ctypes.c_char_p, ctypes.POINTER(ctypes.c_void_p),
    ]
    lib.elitesql_search_hybrid.restype = ctypes.c_uint32
    lib.elitesql_search_hybrid.argtypes = [
        ctypes.c_void_p, ctypes.c_char_p, ctypes.POINTER(ctypes.c_void_p),
    ]
    lib.elitesql_snapshot_open.restype = ctypes.c_uint32
    lib.elitesql_snapshot_open.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_void_p)]
    lib.elitesql_snapshot_close.restype = ctypes.c_uint32
    lib.elitesql_snapshot_close.argtypes = [ctypes.c_void_p]
    lib.elitesql_snapshot_get.restype = ctypes.c_uint32
    lib.elitesql_snapshot_get.argtypes = [
        ctypes.c_void_p, ctypes.c_void_p, ctypes.c_char_p, ctypes.c_char_p,
        ctypes.POINTER(ctypes.c_void_p),
    ]
    lib.elitesql_snapshot_scan.restype = ctypes.c_uint32
    lib.elitesql_snapshot_scan.argtypes = [
        ctypes.c_void_p, ctypes.c_void_p, ctypes.c_char_p,
        ctypes.POINTER(ctypes.c_void_p),
    ]
    lib.elitesql_checkpoint.restype = ctypes.c_uint32
    lib.elitesql_checkpoint.argtypes = [ctypes.c_void_p]
    lib.elitesql_compact.restype = ctypes.c_uint32
    lib.elitesql_compact.argtypes = [ctypes.c_void_p]
    lib.elitesql_backup.restype = ctypes.c_uint32
    lib.elitesql_backup.argtypes = [
        ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int32, ctypes.POINTER(ctypes.c_void_p),
    ]
    lib.elitesql_health.restype = ctypes.c_uint32
    lib.elitesql_health.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_void_p)]
    lib.elitesql_check.restype = ctypes.c_uint32
    lib.elitesql_check.argtypes = [ctypes.c_char_p, ctypes.POINTER(ctypes.c_void_p)]
    lib.elitesql_repair.restype = ctypes.c_uint32
    lib.elitesql_repair.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.POINTER(ctypes.c_void_p)]
    lib.elitesql_last_error.restype = ctypes.c_char_p
    lib.elitesql_free_string.restype = None
    lib.elitesql_free_string.argtypes = [ctypes.c_void_p]
    lib.elitesql_version.restype = ctypes.c_char_p


def _raise_if(lib: ctypes.CDLL, status: int) -> None:
    if status != 0:
        msg = lib.elitesql_last_error()
        raise EliteSQLError(status, msg.decode("utf-8", "replace") if msg else "unknown error")


def _take_string(lib: ctypes.CDLL, ptr: ctypes.c_void_p) -> str:
    try:
        return ctypes.string_at(ptr.value).decode("utf-8")
    finally:
        lib.elitesql_free_string(ptr)


# `json.dumps(obj, separators=...)` constructs a fresh `JSONEncoder` on every
# call because any keyword argument bypasses the module's cached encoder. The
# hot path builds one encoder here instead; the output is byte-identical.
_encode_json = json.JSONEncoder(separators=(",", ":")).encode


# --- value decoding ---------------------------------------------------------

_EPOCH_DATE = _dt.date(1970, 1, 1)


def _decode_value(v: Any) -> Any:
    if isinstance(v, dict) and "$t" in v:
        t = v["$t"]
        if t == "int64":
            return int(v["v"])
        if t == "date":
            return _EPOCH_DATE + _dt.timedelta(days=v["days"])
        if t == "time":
            us = v["us"]
            return _dt.time(
                us // 3_600_000_000,
                (us // 60_000_000) % 60,
                (us // 1_000_000) % 60,
                us % 1_000_000,
            )
        if t == "timestamp":
            return _dt.datetime.fromtimestamp(v["us"] / 1_000_000, tz=_dt.timezone.utc)
        if t == "blob":
            return bytes.fromhex(v["hex"])
        if t == "vector":
            if "v" in v:
                return list(v["v"])
            return _decode_binary_vector(v)
        if t == "json":
            # Large integers travel as exact text; Python ints are unbounded.
            return json.loads(v["text"]) if "text" in v else v["v"]
        if t == "float64":
            return float(v["repr"])
    return v


def _decode_binary_vector(v: dict) -> Any:
    """A vector sent as base64 (``vector_encoding="f32"``/``"f16"``): a float32
    ``numpy.ndarray`` when numpy is installed, else ``list[float]``."""
    import base64
    raw, dtype = (v["f32"], "<f4") if "f32" in v else (v["f16"], "<f2")
    data = base64.b64decode(raw)
    try:
        import numpy as np
    except ImportError:
        import struct
        fmt = "f" if dtype == "<f4" else "e"
        return list(struct.unpack(f"<{len(data) // struct.calcsize(fmt)}{fmt}", data))
    return np.frombuffer(data, dtype=dtype).astype(np.float32)


_VECTOR_ENCODINGS = (None, "list", "f32", "f16")


def _vector_encoding(request: dict, encoding: Optional[str]) -> dict:
    """Adds ``vector_encoding`` to a sidecar request (None leaves the default list)."""
    if encoding not in _VECTOR_ENCODINGS:
        raise ValueError('vector_encoding must be None, "list", "f32" or "f16"')
    if encoding is not None:
        request["vector_encoding"] = encoding
    return request


def _decode_result(result: Any) -> Any:
    if isinstance(result, dict) and "identity" in result:
        result["identity"]["values"] = [_decode_value(v) for v in result["identity"]["values"]]
        result["lastrowid"] = _decode_value(result["lastrowid"])
    if isinstance(result, dict) and "rows" in result and "columns" in result:
        rows = result["rows"]
        # Only tagged values (dates, blobs, vectors, JSON, big integers)
        # arrive as objects. A result of plain scalars is already what the
        # caller gets, so it is returned without rebuilding every row.
        if any(cell.__class__ is dict for row in rows for cell in row):
            result = dict(result)
            result["rows"] = [[_decode_value(c) for c in row] for row in rows]
    return result


def _decode_text(text: str) -> Any:
    """Parse a result and decode its tagged values.

    Every tagged value carries the literal key ``"$t"`` (the engine never
    escapes ``$``), so a result whose text lacks it holds plain values only
    and is returned as parsed. That one substring search replaces a Python
    walk over every cell of every row.
    """
    result = json.loads(text)
    if '"$t"' not in text:
        return result
    return _decode_result(result)


# Encoded SQL text by statement. Applications repeat a small set of
# statements, and encoding each one again on every call is measurable next
# to a microsecond-scale point read. Bounded so ad-hoc SQL cannot grow it.
_SQL_BYTES: dict[str, bytes] = {}
_SQL_BYTES_LIMIT = 1024


def _sql_bytes(sql: str) -> bytes:
    encoded = _SQL_BYTES.get(sql)
    if encoded is None:
        encoded = sql.encode()
        if len(_SQL_BYTES) < _SQL_BYTES_LIMIT:
            _SQL_BYTES[sql] = encoded
    return encoded


def _decode_record(record: dict) -> dict:
    return {k: _decode_value(v) for k, v in record.items()}


def _json_native(value: Any) -> Any:
    """Validate/normalize a value intended for an EliteSQL JSON parameter."""
    if value is None or isinstance(value, (bool, str)):
        return value
    if isinstance(value, int):
        if not -(2 ** 63) <= value < 2 ** 63:
            raise OverflowError("JSON integer parameter is out of int64 range")
        return value
    if isinstance(value, float):
        if not math.isfinite(value):
            raise ValueError("JSON parameters require finite numbers")
        return value
    if isinstance(value, (list, tuple)):
        return [_json_native(item) for item in value]
    if isinstance(value, dict):
        if not all(isinstance(key, str) for key in value):
            raise TypeError("JSON parameter object keys must be strings")
        return {key: _json_native(item) for key, item in value.items()}
    raise TypeError(f"unsupported nested JSON parameter type: {type(value).__name__}")


def _encode_param(value: Any) -> Any:
    if value is None or isinstance(value, (bool, str)):
        return value
    if isinstance(value, int):
        if not -(2 ** 63) <= value < 2 ** 63:
            raise OverflowError("EliteSQL int64 parameter is out of range")
        return value
    if isinstance(value, float):
        if math.isfinite(value):
            return value
        representation = "NaN" if math.isnan(value) else ("inf" if value > 0 else "-inf")
        return {"$t": "float64", "repr": representation}
    if isinstance(value, _array.array) and value.typecode == "f":
        return {"$t": "vector", "v": value.tolist()}
    if isinstance(value, memoryview) and value.format == "f":
        return {"$t": "vector", "v": value.tolist()}
    if isinstance(value, (bytes, bytearray, memoryview)):
        return {"$t": "blob", "hex": bytes(value).hex()}
    if isinstance(value, _dt.datetime):
        if value.tzinfo is None:
            value = value.replace(tzinfo=_dt.timezone.utc)
        else:
            value = value.astimezone(_dt.timezone.utc)
        delta = value - _dt.datetime(1970, 1, 1, tzinfo=_dt.timezone.utc)
        micros = delta.days * 86_400_000_000 + delta.seconds * 1_000_000 + delta.microseconds
        return {"$t": "timestamp", "us": micros}
    if isinstance(value, _dt.date):
        return {"$t": "date", "days": (value - _EPOCH_DATE).days}
    if isinstance(value, _dt.time):
        if value.tzinfo is not None and value.utcoffset() is not None:
            raise TypeError("EliteSQL time parameters cannot carry a timezone")
        micros = (
            value.hour * 3_600_000_000
            + value.minute * 60_000_000
            + value.second * 1_000_000
            + value.microsecond
        )
        return {"$t": "time", "us": micros}
    if isinstance(value, (dict, list, tuple)):
        return {"$t": "json", "v": _json_native(value)}
    raise TypeError(f"unsupported EliteSQL parameter type: {type(value).__name__}")


_RANGE_OPERATORS = frozenset({">=", ">", "<=", "<", "between"})


def _is_range(value: Any) -> bool:
    """A filter value that is a range (``{">=": a, "<": b}``,
    ``{"between": (a, b)}``) rather than a value to match exactly."""
    return (
        isinstance(value, dict)
        and bool(value)
        and all(isinstance(k, str) and k.lower() in _RANGE_OPERATORS for k in value)
    )


def _encode_filter(filter: dict) -> dict:
    """JSON form of a search ``filter``: equality values and ranges."""
    out: dict[str, Any] = {}
    for column, value in filter.items():
        if _is_range(value):
            out[column] = {
                op: ([_encode_param(v) for v in operand] if op.lower() == "between"
                     else _encode_param(operand))
                for op, operand in value.items()
            }
        else:
            out[column] = _encode_param(value)
    return out


def _highlight_param(highlight: Any) -> Any:
    if highlight is None or highlight is False:
        return None
    if highlight is True or isinstance(highlight, dict):
        return highlight
    raise TypeError("highlight must be a bool or a dict")


def _is_json_native(value: Any) -> bool:
    """True when `_encode_param` would return `value` unchanged."""
    if value is None or value.__class__ is bool or value.__class__ is str:
        return True
    if value.__class__ is int:
        return -(2 ** 63) <= value < 2 ** 63
    if value.__class__ is float:
        return math.isfinite(value)
    return False


_INT64_MIN = -(2 ** 63)
_INT64_END = 2 ** 63
_isfinite = math.isfinite


def _all_json_native(values: Iterable[Any]) -> bool:
    """`all(_is_json_native(v) for v in values)` without a generator and a
    call per value: this runs for every parameter of every statement."""
    for value in values:
        cls = value.__class__
        if cls is str or value is None or cls is bool:
            continue
        if cls is int:
            if _INT64_MIN <= value < _INT64_END:
                continue
            return False
        if cls is float and _isfinite(value):
            continue
        return False
    return True


def _encode_params(params: Any) -> list[Any] | dict[str, Any]:
    if isinstance(params, dict):
        if not all(isinstance(key, str) for key in params):
            raise TypeError("named SQL parameter keys must be strings")
        if _all_json_native(params.values()):
            return params
        return {key: _encode_param(value) for key, value in params.items()}
    if isinstance(params, (list, tuple)):
        # Plain numbers, strings, booleans and NULLs are already the wire
        # form: encode them straight from the caller's sequence.
        if _all_json_native(params):
            return params
        return [_encode_param(value) for value in params]
    raise TypeError("SQL params must be a sequence or mapping")


# --- embedded (C ABI) --------------------------------------------------------

# Open embedded handles, so a forked child can disown the ones it inherited.
_OPEN_DATABASES: "weakref.WeakSet[EliteSQL]" = weakref.WeakSet()
# Handles inherited across fork(). Never released in the child: destroying
# one would wait for engine threads that only exist in the parent.
_FORK_ORPHANS: list[Any] = []


def _disown_inherited_databases() -> None:
    for db in list(_OPEN_DATABASES):
        db._disown_after_fork()


if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_disown_inherited_databases)


class EliteSQL:
    """Embedded EliteSQL (native PyO3 extension when available, else C ABI via ctypes).
    Thread-safe; use as a context manager."""

    def __init__(self, path: str | os.PathLike, durability: Optional[str] = None,
                 read_only: bool = False, lib_path: Optional[str] = None,
                 memory: Optional[dict[str, Any]] = None, full_fsync: bool = False,
                 statement_timeout: Optional[float] = None,
                 min_free_bytes: Optional[int] = None,
                 max_spill_bytes: Optional[int] = None):
        """``statement_timeout`` is the longest, in seconds, that one query or
        search may run; past it the call raises ``QUERY_INTERRUPTED`` (18).
        ``None`` sets no limit. A commit in progress is never cut short.

        While the disk has less than ``min_free_bytes`` free, inserts and
        updates raise ``DISK_FULL`` (19); reads and deletes keep working. The
        default is 64 MiB, or 5 % of a small disk. ``max_spill_bytes`` caps
        the temporary files of all running queries, by default at half of the
        free disk. 0 disables either."""
        timeout_ms = None
        if statement_timeout is not None:
            if not 0 < statement_timeout < float("inf"):
                raise ValueError("statement_timeout must be a positive number of seconds")
            timeout_ms = max(1, round(statement_timeout * 1000))
        self._native = None
        self._lib = None
        self._handle: Optional[ctypes.c_void_p] = None
        # `_acquire`/`_release` take the lock itself: entering the Condition
        # runs a Python-level `__enter__` twice per call.
        self._lifecycle_lock = threading.RLock()
        self._lifecycle = threading.Condition(self._lifecycle_lock)
        self._active_calls = 0
        self._closing = False
        # ctypes path: open snapshots and transactions, ended by close() so
        # that it releases the database (the native path does this itself).
        self._children: "weakref.WeakSet[Any]" = weakref.WeakSet()
        if (
            _NATIVE is not None
            and lib_path is None
            and os.environ.get("ELITESQL_USE_CTYPES") != "1"
        ):
            try:
                self._native = _NATIVE.NativeDb(
                    os.fspath(path),
                    durability=durability,
                    read_only=read_only,
                    full_fsync=full_fsync,
                    memory=memory,
                    statement_timeout_ms=timeout_ms,
                    min_free_bytes=min_free_bytes,
                    max_spill_bytes=max_spill_bytes,
                )
            except RuntimeError as exc:
                _rethrow_native(exc)
            _OPEN_DATABASES.add(self)
            return
        self._lib = _load_lib(lib_path)
        handle = ctypes.c_void_p()
        opts: dict[str, Any] = {}
        if durability:
            opts["durability"] = durability
        if read_only:
            opts["read_only"] = True
        if full_fsync:
            # macOS: flush the drive cache at every barrier (F_FULLFSYNC).
            opts["full_fsync"] = True
        if memory is not None:
            opts["memory"] = memory
        if timeout_ms is not None:
            opts["statement_timeout_ms"] = timeout_ms
        if min_free_bytes is not None:
            opts["min_free_bytes"] = min_free_bytes
        if max_spill_bytes is not None:
            opts["max_spill_bytes"] = max_spill_bytes
        options = json.dumps(opts) if opts else None
        status = self._lib.elitesql_open(
            str(path).encode(), options.encode() if options else None, ctypes.byref(handle)
        )
        _raise_if(self._lib, status)
        self._handle = handle
        _OPEN_DATABASES.add(self)

    def _disown_after_fork(self) -> None:
        """In a child process: make this inherited handle unusable without
        destroying it (see `_FORK_ORPHANS`)."""
        _FORK_ORPHANS.append((self._native, self._handle))
        self._native = None
        self._handle = None
        self._forked = True
        # The parent's lock may have been held by another thread at fork.
        self._lifecycle_lock = threading.RLock()
        self._lifecycle = threading.Condition(self._lifecycle_lock)
        self._active_calls = 0

    # -- lifecycle
    def close(self) -> None:
        native = getattr(self, "_native", None)
        if native is not None:
            self._native = None
            native.close()
            return
        with self._lifecycle:
            if self._handle is None:
                return
        # Each pins the engine (and its process lock) through the C handle.
        for child in list(getattr(self, "_children", ())):
            try:
                child.close()
            except Exception:
                pass
        with self._lifecycle:
            if self._handle is None:
                return
            self._closing = True
            while self._active_calls:
                self._lifecycle.wait()
            handle, self._handle = self._handle, None
        _raise_if(self._lib, self._lib.elitesql_close(handle))

    def __enter__(self) -> "EliteSQL":
        return self

    def __exit__(self, *_exc) -> None:
        self.close()

    def __del__(self):  # best effort
        try:
            self.close()
        except Exception:
            pass

    def _acquire(self) -> ctypes.c_void_p:
        """Reserve the native handle for one concurrent FFI call.

        Every reservation must be matched by `_release`. `query` calls this
        pair directly: the equivalent `with self._lease()` costs a generator
        plus the context-manager protocol on a path where the FFI call itself
        takes a few microseconds.
        """
        with self._lifecycle_lock:
            if self._handle is None or self._closing:
                if getattr(self, "_forked", False):
                    raise EliteSQLError(
                        8,
                        "this database handle was inherited across fork(); it stays open "
                        "in the parent. Open the database after forking (one process at a "
                        "time), or share it between processes through `elitesql serve`.",
                    )
                raise EliteSQLError(8, "database is closed")
            self._active_calls += 1
            return self._handle

    def _release(self) -> None:
        with self._lifecycle_lock:
            self._active_calls -= 1
            if self._active_calls == 0:
                self._lifecycle.notify_all()

    @contextmanager
    def _lease(self):
        """Keep the native handle alive for one concurrent FFI call."""
        handle = self._acquire()
        try:
            yield handle
        finally:
            self._release()

    # -- operations
    def query(self, sql: str, params: Any = None) -> Any:
        """Execute one SQL statement.

        Returns {"columns", "rows"} for SELECT (values decoded to Python
        types), {"inserted": [ids]}, {"affected": n} or {"ok": True}.
        ``params`` is a sequence for ``?``/``%s`` placeholders or a mapping
        for ``%(name)s`` placeholders. Values are bound, never interpolated.
        """
        native = self._native
        if native is not None:
            try:
                return native.query(sql, params)
            except RuntimeError as exc:
                _rethrow_native(exc)
        out = ctypes.c_void_p()
        lib = self._lib
        handle = self._acquire()
        try:
            if params is None:
                status = lib.elitesql_query(handle, _sql_bytes(sql), ctypes.byref(out))
            else:
                encoded = _encode_json(_encode_params(params)).encode()
                status = lib.elitesql_query_params(
                    handle, _sql_bytes(sql), encoded, ctypes.byref(out)
                )
        finally:
            self._release()
        _raise_if(lib, status)
        return _decode_text(_take_string(lib, out))

    def cursor(self) -> "Cursor":
        return Cursor(self)

    def search_vector(self, table: str, column: str, vector: Any, top_k: int = 10,
                      ef_search: Optional[int] = None, filter: Optional[dict] = None) -> list[dict]:
        native = self._native
        if native is not None:
            try:
                return native.search_vector(
                    table, column, vector, top_k=top_k, filter=filter, ef_search=ef_search
                )
            except RuntimeError as exc:
                _rethrow_native(exc)
        vec_list = vector.tolist() if hasattr(vector, "tolist") else list(vector)
        params: dict[str, Any] = {
            "table": table, "column": column, "vector": vec_list, "top_k": top_k,
        }
        if ef_search is not None:
            params["ef_search"] = ef_search
        if filter is not None:
            params["filter"] = _encode_filter(filter)
        out = ctypes.c_void_p()
        with self._lease() as handle:
            status = self._lib.elitesql_search_vector(
                handle, json.dumps(params).encode(), ctypes.byref(out)
            )
        _raise_if(self._lib, status)
        hits = json.loads(_take_string(self._lib, out))["hits"]
        for h in hits:
            h["record"] = _decode_record(h["record"])
        return hits

    def create_vector_index(self, table: str, column: str, metric: str = "cosine",
                            mode: str = "sync", m: Optional[int] = None,
                            ef_construction: Optional[int] = None,
                            quantized: bool = False) -> None:
        native = self._native
        if native is not None:
            try:
                native.create_vector_index(
                    table, column, metric=metric, mode=mode, m=m,
                    ef_construction=ef_construction, quantized=quantized
                )
                return
            except RuntimeError as exc:
                _rethrow_native(exc)
        params: dict[str, Any] = {"table": table, "column": column, "metric": metric, "mode": mode}
        if m is not None:
            params["m"] = m
        if ef_construction is not None:
            params["ef_construction"] = ef_construction
        if quantized:
            params["quantized"] = True
        with self._lease() as handle:
            status = self._lib.elitesql_create_vector_index(handle, json.dumps(params).encode())
        _raise_if(self._lib, status)

    def create_text_index(self, table: str, column: str, language: Optional[str] = None,
                          positions: Optional[bool] = None) -> None:
        """Create a BM25 index over ``column``.

        ``language="es"`` selects the Spanish analyzer: accents folded (``ñ``
        kept), Spanish stop words dropped, Snowball stems, so ``"eleccion
        peru"`` finds ``"Elecciones en el Perú"``. The default (``None``)
        only splits and lowercases. ``positions`` stores term positions so
        phrase queries are answered from the index (without them a phrase is
        checked on the text of each candidate); it defaults to on with a
        language and off without one. Both are fixed for the life of the
        index.
        """
        native = self._native
        if native is not None:
            try:
                native.create_text_index(table, column, language=language, positions=positions)
                return
            except RuntimeError as exc:
                _rethrow_native(exc)
        request: dict[str, Any] = {"table": table, "column": column}
        if language is not None:
            request["language"] = language
        if positions is not None:
            request["positions"] = bool(positions)
        params = json.dumps(request).encode()
        with self._lease() as handle:
            status = self._lib.elitesql_create_text_index(handle, params)
        _raise_if(self._lib, status)

    def search_text(self, table: str, column: str, query: str, top_k: int = 10,
                    filter: Optional[dict] = None,
                    columns: Optional[list[str]] = None,
                    match_all: bool = False,
                    highlight: Any = None) -> list[dict]:
        """Rank rows of ``table`` by BM25 over ``column``.

        The query accepts ``"a phrase"``, ``-excluded`` words or phrases and
        ``a OR b``. ``match_all=True`` requires every clause (or ``OR``
        group), like PostgreSQL's ``websearch_to_tsquery``; otherwise rows
        matching any clause are ranked.

        ``filter`` maps columns to a value (equality) or to a range:
        ``{"started_at": {">=": t0, "<": t1}}`` or
        ``{"started_at": {"between": (t0, t1)}}``.

        ``columns`` narrows what each hit carries; ``[]`` returns ids and
        scores alone. A hit otherwise carries the whole row, indexed text
        included, which is most of what a search costs per result.

        ``highlight=True`` (or a dict with ``start``, ``stop``, ``max_words``,
        ``ellipsis``) adds a ``"snippet"`` to each hit: a fragment of the
        indexed text with the matching words marked (``<b>…</b>``), not
        HTML-escaped.
        """
        highlight = _highlight_param(highlight)
        native = self._native
        if native is not None:
            try:
                return native.search_text(
                    table, column, query, top_k=top_k, filter=filter, columns=columns,
                    match_all=match_all, highlight=highlight,
                )
            except RuntimeError as exc:
                _rethrow_native(exc)
        params: dict[str, Any] = {
            "table": table, "column": column, "query": query, "top_k": top_k,
        }
        if match_all:
            params["match_all"] = True
        if highlight is not None:
            params["highlight"] = highlight
        if filter is not None:
            params["filter"] = _encode_filter(filter)
        if columns is not None:
            params["columns"] = list(columns)
        out = ctypes.c_void_p()
        with self._lease() as handle:
            status = self._lib.elitesql_search_text(
                handle, json.dumps(params).encode(), ctypes.byref(out)
            )
        _raise_if(self._lib, status)
        hits = json.loads(_take_string(self._lib, out))["hits"]
        for h in hits:
            h["record"] = _decode_record(h["record"])
        return hits

    def search_hybrid(self, table: str, text: Optional[tuple[str, str]] = None,
                      vector: Optional[tuple[str, Any]] = None, top_k: int = 10,
                      ef_search: Optional[int] = None,
                      filter: Optional[dict] = None,
                      match_all: bool = False) -> list[dict]:
        """RRF fusion of BM25 text and ANN vector rankings.

        text=(column, query); vector=(column, embedding). One or both.
        ``filter`` (equality and ranges, as in ``search_text``) applies to
        both rankings; ``match_all`` to the text query.
        """
        native = self._native
        if native is not None:
            try:
                return native.search_hybrid(
                    table, text=text, vector=vector, top_k=top_k,
                    filter=filter, ef_search=ef_search, match_all=match_all,
                )
            except RuntimeError as exc:
                _rethrow_native(exc)
        params: dict[str, Any] = {"table": table, "top_k": top_k}
        if match_all:
            params["match_all"] = True
        if text is not None:
            params["text"] = {"column": text[0], "query": text[1]}
        if vector is not None:
            vec_list = vector[1].tolist() if hasattr(vector[1], "tolist") else list(vector[1])
            params["vector"] = {"column": vector[0], "vector": vec_list}
        if ef_search is not None:
            params["ef_search"] = ef_search
        if filter is not None:
            params["filter"] = _encode_filter(filter)
        out = ctypes.c_void_p()
        with self._lease() as handle:
            status = self._lib.elitesql_search_hybrid(
                handle, json.dumps(params).encode(), ctypes.byref(out)
            )
        _raise_if(self._lib, status)
        hits = json.loads(_take_string(self._lib, out))["hits"]
        for h in hits:
            h["record"] = _decode_record(h["record"])
        return hits

    def snapshot(self) -> "Snapshot":
        """A stable read position; use as a context manager."""
        native = self._native
        if native is not None:
            try:
                return Snapshot(self, None, _native=native.snapshot())
            except RuntimeError as exc:
                _rethrow_native(exc)
        handle = ctypes.c_void_p()
        with self._lease() as db_handle:
            status = self._lib.elitesql_snapshot_open(db_handle, ctypes.byref(handle))
        _raise_if(self._lib, status)
        snapshot = Snapshot(self, handle)
        self._children.add(snapshot)
        return snapshot

    def transaction(self) -> "Transaction":
        """Begin an atomic multi-operation transaction.

        A commit can raise ``EliteSQLError`` with code ``CONFLICT_RETRY``;
        callers may then rerun the complete unit of work if its external side
        effects are safe to repeat.
        """
        native = self._native
        if native is not None:
            try:
                return Transaction(self, None, _native=native.transaction())
            except RuntimeError as exc:
                _rethrow_native(exc)
        handle = ctypes.c_void_p()
        with self._lease() as db_handle:
            status = self._lib.elitesql_txn_begin(db_handle, ctypes.byref(handle))
        _raise_if(self._lib, status)
        transaction = Transaction(self, handle)
        self._children.add(transaction)
        return transaction

    def run_transaction(self, operation, retries: int = 3):
        """Run a caller-declared re-executable unit and retry conflicts.

        Do not use this helper when ``operation`` performs external side
        effects such as sending mail or calling a signing service.
        """
        if retries < 1:
            raise ValueError("retries must be at least 1")
        for attempt in range(retries):
            tx = self.transaction()
            try:
                result = operation(tx)
                tx.commit()
                return result
            except EliteSQLError as error:
                tx.rollback()
                if not error.retry_safe or attempt + 1 == retries:
                    raise
            except Exception:
                tx.rollback()
                raise

    def checkpoint(self) -> None:
        native = self._native
        if native is not None:
            try:
                native.checkpoint()
                return
            except RuntimeError as exc:
                _rethrow_native(exc)
        with self._lease() as handle:
            status = self._lib.elitesql_checkpoint(handle)
        _raise_if(self._lib, status)

    def compact(self) -> None:
        native = self._native
        if native is not None:
            try:
                native.compact()
                return
            except RuntimeError as exc:
                _rethrow_native(exc)
        with self._lease() as handle:
            status = self._lib.elitesql_compact(handle)
        _raise_if(self._lib, status)

    def backup(self, dst: str | os.PathLike, verify: bool = True) -> dict[str, Any]:
        """Online backup into the new directory ``dst`` (it must not exist).

        The copy is logical and snapshot-consistent: it holds exactly what was
        committed when the call began, while other threads keep reading and
        writing. Only schema changes (DDL) wait until the copy ends. The copy
        is written under a temporary name and renamed into place at the end,
        so an interrupted backup never leaves a partial directory at ``dst``.
        The GIL is released for the whole call; from ``asyncio`` use
        ``AsyncEliteSQL.backup``.

        With ``verify`` (default) the finished copy gets the same offline
        integrity check as ``elitesql backup``; a failed check raises
        ``EliteSQLError`` with code ``CORRUPT`` and leaves the copy on disk for
        inspection. Restore with ``elitesql restore <backup> <new-path>``.

        Returns ``{"tables": int, "records": int, "verified": bool,
        "warnings": [str, ...]}``.
        """
        target = os.fspath(dst)
        native = self._native
        if native is not None:
            try:
                return dict(native.backup(target, verify=verify))
            except RuntimeError as exc:
                _rethrow_native(exc)
        out = ctypes.c_void_p()
        with self._lease() as handle:
            status = self._lib.elitesql_backup(
                handle, target.encode(), 1 if verify else 0, ctypes.byref(out)
            )
        _raise_if(self._lib, status)
        return json.loads(_take_string(self._lib, out))

    def health(self) -> dict[str, Any]:
        """Whether the database still accepts writes, for a health endpoint.

        Returns ``{"writable": bool, "fenced": str | None,
        "last_maintenance_error": str | None, "version": str}`` (the same
        shape as ``SidecarClient.health()``). After a failed disk sync, an
        uncertain publication or an internal error the engine refuses every
        write until the database is reopened, and ``fenced`` says why; reads
        keep working. Restart the process (or ``close()`` and open again)
        when ``writable`` is false. ``last_maintenance_error`` is the latest
        background failure (for example a full disk) and does not by itself
        stop writes.
        """
        native = self._native
        if native is not None:
            try:
                return dict(native.health())
            except RuntimeError as exc:
                _rethrow_native(exc)
        out = ctypes.c_void_p()
        with self._lease() as handle:
            status = self._lib.elitesql_health(handle, ctypes.byref(out))
        _raise_if(self._lib, status)
        return json.loads(_take_string(self._lib, out))

    @property
    def version(self) -> str:
        native = self._native
        if native is not None:
            return native.version()
        return self._lib.elitesql_version().decode()


class Snapshot:
    """Stable reads: `get`/`scan` see the database as of snapshot time,
    while other writers keep committing. Close (or use `with`) to let
    compaction reclaim old versions."""

    def __init__(self, db: "EliteSQL", handle: Optional[ctypes.c_void_p], _native: Any = None):
        self._db = db
        self._handle: Optional[ctypes.c_void_p] = handle
        self._native = _native
        self._lock = threading.RLock()

    def _h(self) -> ctypes.c_void_p:
        if self._handle is None:
            raise EliteSQLError(8, "snapshot is closed")
        return self._handle

    def get(self, table: str, id: str) -> Optional[dict]:
        if self._native is not None:
            try:
                return self._native.get(table, id)
            except RuntimeError as exc:
                _rethrow_native(exc)
        with self._lock, self._db._lease() as db_handle:
            out = ctypes.c_void_p()
            status = self._db._lib.elitesql_snapshot_get(
                db_handle, self._h(), table.encode(), id.encode(), ctypes.byref(out)
            )
        _raise_if(self._db._lib, status)
        record = json.loads(_take_string(self._db._lib, out))["record"]
        return _decode_record(record) if record is not None else None

    def scan(self, table: str) -> list[dict]:
        if self._native is not None:
            try:
                return self._native.scan(table)
            except RuntimeError as exc:
                _rethrow_native(exc)
        with self._lock, self._db._lease() as db_handle:
            out = ctypes.c_void_p()
            status = self._db._lib.elitesql_snapshot_scan(
                db_handle, self._h(), table.encode(), ctypes.byref(out)
            )
        _raise_if(self._db._lib, status)
        rows = json.loads(_take_string(self._db._lib, out))["rows"]
        return [_decode_record(r) for r in rows]

    def close(self) -> None:
        if self._native is not None:
            self._native.close()
            self._native = None
            return
        with self._lock:
            if self._handle is not None:
                handle, self._handle = self._handle, None
                _raise_if(self._db._lib, self._db._lib.elitesql_snapshot_close(handle))

    def __enter__(self) -> "Snapshot":
        return self

    def __exit__(self, *_exc) -> None:
        self.close()

    def __del__(self):  # best effort
        try:
            self.close()
        except Exception:
            pass


class Transaction:
    """Structured transaction over the native ``Txn`` engine API."""

    def __init__(self, db: "EliteSQL", handle: Optional[ctypes.c_void_p], _native: Any = None):
        self._db = db
        self._handle: Optional[ctypes.c_void_p] = handle
        self._native = _native
        self._lock = threading.RLock()
        self.committed_version: Optional[int] = None

    def _h(self) -> ctypes.c_void_p:
        if self._handle is None:
            raise EliteSQLError(8, "transaction is closed")
        return self._handle

    @staticmethod
    def _record(value: dict[str, Any]) -> bytes:
        if not isinstance(value, dict) or not all(isinstance(key, str) for key in value):
            raise TypeError("transaction record must be a mapping with string keys")
        encoded = {key: _encode_param(item) for key, item in value.items()}
        return _encode_json(encoded).encode()

    def insert(self, table: str, record: dict[str, Any]) -> dict[str, Any]:
        if self._native is not None:
            try:
                return self._native.insert(table, record)
            except RuntimeError as exc:
                _rethrow_native(exc)
        with self._lock:
            out = ctypes.c_void_p()
            status = self._db._lib.elitesql_txn_insert(
                self._h(), table.encode(), self._record(record), ctypes.byref(out)
            )
        _raise_if(self._db._lib, status)
        result = json.loads(_take_string(self._db._lib, out))
        result["record"] = _decode_record(result["record"])
        return result

    def query(self, sql: str, params: Any = None) -> Any:
        if self._native is not None:
            try:
                return self._native.query(sql, params)
            except RuntimeError as exc:
                _rethrow_native(exc)
        lib = self._db._lib
        with self._lock:
            encoded = None if params is None else _encode_params(params)
            out = ctypes.c_void_p()
            status = lib.elitesql_txn_query_params(
                self._h(), _sql_bytes(sql), _encode_json(encoded).encode(), ctypes.byref(out)
            )
        _raise_if(lib, status)
        return _decode_text(_take_string(lib, out))

    def cursor(self) -> "Cursor":
        return Cursor(self)

    def execute(self, sql: str, params: Any = None) -> "Cursor":
        return self.cursor().execute(sql, params)

    def get(self, table: str, id: str) -> Optional[dict[str, Any]]:
        if self._native is not None:
            try:
                return self._native.get(table, id)
            except RuntimeError as exc:
                _rethrow_native(exc)
        with self._lock:
            out = ctypes.c_void_p()
            status = self._db._lib.elitesql_txn_get(
                self._h(), table.encode(), id.encode(), ctypes.byref(out)
            )
        _raise_if(self._db._lib, status)
        record = json.loads(_take_string(self._db._lib, out))["record"]
        return _decode_record(record) if record is not None else None

    def update(self, table: str, id: str, patch: dict[str, Any]) -> None:
        if self._native is not None:
            try:
                self._native.update(table, id, patch)
                return
            except RuntimeError as exc:
                _rethrow_native(exc)
        with self._lock:
            status = self._db._lib.elitesql_txn_update(
                self._h(), table.encode(), id.encode(), self._record(patch)
            )
        _raise_if(self._db._lib, status)

    def delete(self, table: str, id: str) -> bool:
        if self._native is not None:
            try:
                return bool(self._native.delete(table, id))
            except RuntimeError as exc:
                _rethrow_native(exc)
        with self._lock:
            deleted = ctypes.c_bool()
            status = self._db._lib.elitesql_txn_delete(
                self._h(), table.encode(), id.encode(), ctypes.byref(deleted)
            )
        _raise_if(self._db._lib, status)
        return bool(deleted.value)

    def commit(self) -> int:
        if self._native is not None:
            try:
                self.committed_version = int(self._native.commit())
                return self.committed_version
            except RuntimeError as exc:
                _rethrow_native(exc)
        with self._lock:
            version = ctypes.c_uint64()
            status = self._db._lib.elitesql_txn_commit(self._h(), ctypes.byref(version))
            try:
                _raise_if(self._db._lib, status)
            finally:
                self.close()
            self.committed_version = int(version.value)
            return self.committed_version

    def rollback(self) -> None:
        if self._native is not None:
            self._native.rollback()
            return
        with self._lock:
            if self._handle is not None:
                _raise_if(self._db._lib, self._db._lib.elitesql_txn_rollback(self._handle))
                self.close()

    def close(self) -> None:
        if self._native is not None:
            self._native.close()
            self._native = None
            return
        with self._lock:
            if self._handle is not None:
                handle, self._handle = self._handle, None
                _raise_if(self._db._lib, self._db._lib.elitesql_txn_close(handle))

    def __enter__(self) -> "Transaction":
        return self

    def __exit__(self, exc_type, _exc, _tb) -> None:
        if exc_type is None:
            self.commit()
        else:
            self.rollback()

    def __del__(self):
        try:
            self.close()
        except Exception:
            pass


def check(path: str | os.PathLike, lib_path: Optional[str] = None) -> dict:
    """Offline integrity check (do not run while the db is open elsewhere)."""
    lib = _load_lib(lib_path)
    out = ctypes.c_void_p()
    _raise_if(lib, lib.elitesql_check(str(path).encode(), ctypes.byref(out)))
    return json.loads(_take_string(lib, out))


def repair(src: str | os.PathLike, dst: str | os.PathLike,
           lib_path: Optional[str] = None) -> dict:
    """Salvage every recoverable record from src into a fresh db at dst."""
    lib = _load_lib(lib_path)
    out = ctypes.c_void_p()
    _raise_if(lib, lib.elitesql_repair(str(src).encode(), str(dst).encode(), ctypes.byref(out)))
    return json.loads(_take_string(lib, out))


# --- sidecar client -----------------------------------------------------------


class SidecarClient:
    """Client for ``elitesql serve`` — the multi-worker and remote-host mode.

    Two transports, matching the two ways the server can listen::

        SidecarClient("/tmp/elitesql.sock")             # Unix socket, same host
        SidecarClient(host="db", port=7070, token=tok)  # TCP, needs the token

    A Unix socket is authenticated by filesystem permissions. TCP is not, so a
    token is required and is sent as the first request on every new connection.
    The protocol is not encrypted: reach another host through an SSH tunnel, a
    VPN or a private network.

    Each client owns one connection; it is thread-safe (a lock serializes
    request/response pairs). Create one per worker process.

    After a lost connection (a timeout, a sidecar restart) the call that saw
    it raises ``IO``; the next call opens a new connection, unless a
    transaction or streaming cursor was in progress on the lost one. A
    client inherited through ``fork()`` (gunicorn ``--preload``) opens its
    own connection in the child instead of sharing the parent's socket.
    """

    # Class-level defaults keep the attributes defined for instances built
    # without __init__ (test doubles).
    _session: Optional[str] = None
    _pid: Optional[int] = None

    def __init__(self, socket_path: str | os.PathLike | None = None, *,
                 host: Optional[str] = None, port: Optional[int] = None,
                 token: Optional[str] = None, timeout: Optional[float] = None):
        if (socket_path is None) == (host is None):
            raise ValueError("pass either socket_path or host= and port=, not both")
        if host is not None and port is None:
            raise ValueError("host= also needs port=")
        if host is not None and not token:
            raise ValueError("a TCP sidecar requires token=")
        self._path = str(socket_path) if socket_path is not None else None
        self._host = host
        self._port = port
        self._token = token
        self._timeout = timeout
        self._lock = threading.Lock()
        self._next_id = 0
        self._broken: Optional[str] = None
        # "transaction" or "cursor" while one holds the connection.
        self._session: Optional[str] = None
        self._pid = os.getpid()
        self._connect()

    def _reconnect(self) -> None:
        if self._session is not None:
            raise EliteSQLError(
                EliteSQLError.IO,
                f"sidecar connection is unusable ({self._broken}); it was lost during a "
                f"{self._session}, whose outcome on the server is unknown",
            )
        broken = self._broken
        # Cleared first: over TCP the new connection authenticates through
        # `_exchange`, which would otherwise try to reconnect again.
        self._broken = None
        try:
            self._connect()
        except BaseException as error:
            self._broken = broken
            self._close_streams()
            if isinstance(error, OSError):
                raise EliteSQLError(
                    EliteSQLError.IO, f"cannot reconnect to sidecar: {error}"
                ) from error
            raise

    def _connect(self) -> None:
        self._pid = os.getpid()
        previous = getattr(self, "_sock", None)
        if previous is not None:
            try:
                previous.close()
            except OSError:
                pass
        if self._path is not None:
            sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                if self._timeout is not None:
                    sock.settimeout(self._timeout)
                sock.connect(self._path)
            except BaseException:
                sock.close()
                raise
            self._sock = sock
            self._file = self._sock.makefile("rwb")
            return
        self._sock = socket.create_connection((self._host, self._port), timeout=self._timeout)
        # Nagle would add latency to the small request/response pairs this
        # protocol is made of.
        self._sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self._file = self._sock.makefile("rwb")
        self._authenticate()

    def _peer_closed(self) -> bool:
        """Without blocking: did the server close this connection? Pending
        data (a refusal line) is not a close; it is read with the response."""
        try:
            readable, _, _ = select.select([self._sock], [], [], 0)
            if not readable:
                return False
            return self._sock.recv(1, socket.MSG_PEEK) == b""
        except (OSError, ValueError):
            return True

    def _pending_refusal(self) -> Optional[EliteSQLError]:
        """After a failed write: the server's id-less error line, if one is
        already buffered."""
        try:
            line = self._file.readline()
            response = json.loads(line) if line else None
        except (OSError, ValueError):
            return None
        if isinstance(response, dict) and "id" not in response and not response.get("ok"):
            return EliteSQLError(
                int(response.get("code", EliteSQLError.IO)),
                str(response.get("error", "sidecar refused the connection")),
            )
        return None

    def _authenticate(self) -> None:
        """Sent before anything else; the server refuses every other op first."""
        self._call({"op": "auth", "token": self._token}, _locked=False)

    def close(self) -> None:
        self._close_streams()

    def __enter__(self) -> "SidecarClient":
        return self

    def __exit__(self, *_exc) -> None:
        self.close()

    def _call(self, request: dict, _locked: bool = True) -> Any:
        if self._pid is not None and self._pid != os.getpid() and _locked:
            # Inherited across fork() while another parent thread may have
            # held the lock: it is never released in this process.
            self._lock = threading.Lock()
        if _locked:
            with self._lock:
                return self._exchange(request)
        # The initial auth handshake runs before this client is shared, and
        # transactions/cursors hold the lock for their whole lifetime.
        return self._exchange(request)

    def _exchange(self, request: dict) -> Any:
        """One request/response pair on the pinned connection.

        Every request carries an id the server echoes. A response with another
        id, a timeout, or a closed socket leaves the stream in an unknown
        position, so the connection is closed and the client refuses further
        use: consuming a late response as the answer to a *later* request
        would silently return the wrong data.
        """
        if self._pid is not None and self._pid != os.getpid():
            # Inherited across fork(): the parent (or a sibling) uses this
            # socket too, and request ids would collide, so one process could
            # read another's rows. Drop the inherited copy and use our own
            # (closing it here does not shut the parent's connection down).
            self._close_streams()
            self._broken = "inherited from the parent process"
            self._session = None
            self._next_id = 0
        if self._broken is None and self._session is None and self._peer_closed():
            # Closed while idle (--idle-timeout, a server restart): nothing
            # was sent yet, so reconnecting is safe and the call proceeds.
            self._break("the server closed the idle connection")
        if self._broken is not None:
            self._reconnect()
        self._next_id += 1
        request_id = self._next_id
        request = dict(request, id=request_id)
        payload = (json.dumps(request) + "\n").encode()
        try:
            self._file.write(payload)
            self._file.flush()
        except OSError as error:
            # A server that refused this connection ("too many connections")
            # wrote why and closed; the write then fails, but the reason is
            # still waiting to be read. Report it rather than a bare I/O error.
            # (Not after a timeout: reading would wait that long again.)
            refusal = (
                None
                if isinstance(error, (socket.timeout, TimeoutError))
                else self._pending_refusal()
            )
            self._break(str(error))
            if refusal is not None:
                raise refusal from error
            raise EliteSQLError(EliteSQLError.IO, f"sidecar I/O error: {error}") from error
        try:
            line = self._file.readline()
        except (socket.timeout, TimeoutError) as error:
            self._break(f"timed out waiting for the response to request {request_id}")
            raise EliteSQLError(
                EliteSQLError.IO,
                "sidecar request timed out; the connection was closed. A write that "
                "was already sent may have been published: verify before retrying",
            ) from error
        except OSError as error:
            self._break(str(error))
            raise EliteSQLError(EliteSQLError.IO, f"sidecar I/O error: {error}") from error
        if not line:
            self._break("server closed the connection")
            raise EliteSQLError(
                EliteSQLError.IO,
                "sidecar closed the connection; a write that was already sent may "
                "have been published: verify before retrying",
            )
        response = json.loads(line)
        if "id" not in response and not response.get("ok"):
            # A message about the connection itself (for example "too many
            # connections"), not an answer: report the server's own error.
            self._break(str(response.get("error", "refused by the sidecar")))
            raise EliteSQLError(
                int(response.get("code", EliteSQLError.IO)),
                str(response.get("error", "sidecar refused the connection")),
            )
        if response.get("id") != request_id:
            self._break(f"response id {response.get('id')!r} does not match request {request_id}")
            raise EliteSQLError(EliteSQLError.IO, "sidecar response/request mismatch; connection closed")
        if not response.get("ok"):
            raise EliteSQLError(int(response.get("code", 1)), str(response.get("error", "unknown")))
        return response.get("result")

    def _break(self, reason: str) -> None:
        self._broken = reason
        self._close_streams()

    def _close_streams(self) -> None:
        # Separately: closing the file flushes any unsent request, which
        # fails on a dead connection and must not skip closing the socket.
        for stream in (getattr(self, "_file", None), getattr(self, "_sock", None)):
            if stream is None:
                continue
            try:
                stream.close()
            except OSError:
                pass

    def ping(self) -> bool:
        """Proves the sidecar answers; see ``health()`` for whether it can write."""
        return self._call({"op": "ping"}) == "pong"

    def health(self) -> dict[str, Any]:
        """Same as ``EliteSQL.health()``, for the sidecar's database, plus
        ``handler_panics``: requests whose handler panicked since the server
        started (each closed only its own connection)."""
        return dict(self._call({"op": "health"}))

    def query(self, sql: str, params: Any = None, *, vector_encoding: Optional[str] = None) -> Any:
        """Run one statement. ``vector_encoding="f16"`` (or ``"f32"``, exact)
        sends vector cells as base64 binary instead of lists of numbers and
        returns them as float32 ``numpy`` arrays: several times smaller and
        faster when pulling many embeddings (``list`` without numpy)."""
        request: dict[str, Any] = {"op": "query", "sql": sql}
        if params is not None:
            request["params"] = _encode_params(params)
        return _decode_result(self._call(_vector_encoding(request, vector_encoding)))

    def cursor(self) -> "Cursor":
        return Cursor(self)

    def streaming_cursor(self, sql: str, params: Any = None,
                         batch_rows: int = 512, *,
                         vector_encoding: Optional[str] = None) -> "SidecarQueryCursor":
        """Open a bounded-memory SELECT cursor on this sidecar connection.
        Rows are decoded like ``query()``'s; see it for ``vector_encoding``."""
        return SidecarQueryCursor(self, sql, params, batch_rows, vector_encoding)

    def transaction(self) -> "SidecarTransaction":
        """Begin a transaction pinned to this sidecar connection.

        The client lock is held until commit/rollback so no other thread can
        accidentally interleave an autocommit request on the same connection.
        """
        self._lock.acquire()
        try:
            self._call({"op": "begin"}, _locked=False)
            self._session = "transaction"
            return SidecarTransaction(self)
        except BaseException:
            self._lock.release()
            raise

    def run_transaction(self, operation, retries: int = 3):
        """Retry a callback only when it explicitly opts into replay."""
        if retries < 1:
            raise ValueError("retries must be at least 1")
        for attempt in range(retries):
            tx = self.transaction()
            try:
                result = operation(tx)
                tx.commit()
                return result
            except EliteSQLError as error:
                tx.rollback()
                if not error.retry_safe or attempt + 1 == retries:
                    raise
            except Exception:
                tx.rollback()
                raise

    def search_vector(self, table: str, column: str, vector: list[float], top_k: int = 10,
                      ef_search: Optional[int] = None, filter: Optional[dict] = None, *,
                      vector_encoding: Optional[str] = None) -> list[dict]:
        request: dict[str, Any] = {
            "op": "search_vector", "table": table, "column": column,
            "vector": vector, "top_k": top_k,
        }
        if ef_search is not None:
            request["ef_search"] = ef_search
        if filter is not None:
            request["filter"] = _encode_filter(filter)
        hits = self._call(_vector_encoding(request, vector_encoding))["hits"]
        for h in hits:
            h["record"] = _decode_record(h["record"])
        return hits

    def create_vector_index(self, table: str, column: str, metric: str = "cosine",
                            mode: str = "sync", m: Optional[int] = None,
                            ef_construction: Optional[int] = None,
                            quantized: bool = False) -> None:
        request: dict[str, Any] = {
            "op": "create_vector_index", "table": table, "column": column,
            "metric": metric, "mode": mode,
        }
        if m is not None:
            request["m"] = m
        if ef_construction is not None:
            request["ef_construction"] = ef_construction
        if quantized:
            request["quantized"] = True
        self._call(request)

    def create_text_index(self, table: str, column: str, language: Optional[str] = None,
                          positions: Optional[bool] = None) -> None:
        """See ``EliteSQL.create_text_index``."""
        request: dict[str, Any] = {"op": "create_text_index", "table": table, "column": column}
        if language is not None:
            request["language"] = language
        if positions is not None:
            request["positions"] = bool(positions)
        self._call(request)

    def search_text(self, table: str, column: str, query: str, top_k: int = 10,
                    filter: Optional[dict] = None,
                    columns: Optional[list[str]] = None,
                    match_all: bool = False,
                    highlight: Any = None, *,
                    vector_encoding: Optional[str] = None) -> list[dict]:
        """See ``EliteSQL.search_text``; ``vector_encoding`` as in ``query()``."""
        request: dict[str, Any] = {
            "op": "search_text", "table": table, "column": column,
            "query": query, "top_k": top_k,
        }
        if match_all:
            request["match_all"] = True
        highlight = _highlight_param(highlight)
        if highlight is not None:
            request["highlight"] = highlight
        if filter is not None:
            request["filter"] = _encode_filter(filter)
        if columns is not None:
            request["columns"] = list(columns)
        hits = self._call(_vector_encoding(request, vector_encoding))["hits"]
        for h in hits:
            h["record"] = _decode_record(h["record"])
        return hits

    def search_hybrid(self, table: str, text: Optional[tuple[str, str]] = None,
                      vector: Optional[tuple[str, list[float]]] = None, top_k: int = 10,
                      ef_search: Optional[int] = None,
                      filter: Optional[dict] = None,
                      match_all: bool = False, *,
                      vector_encoding: Optional[str] = None) -> list[dict]:
        request: dict[str, Any] = {"op": "search_hybrid", "table": table, "top_k": top_k}
        if match_all:
            request["match_all"] = True
        if text is not None:
            request["text"] = {"column": text[0], "query": text[1]}
        if vector is not None:
            request["vector"] = {"column": vector[0], "vector": vector[1]}
        if ef_search is not None:
            request["ef_search"] = ef_search
        if filter is not None:
            request["filter"] = _encode_filter(filter)
        hits = self._call(_vector_encoding(request, vector_encoding))["hits"]
        for h in hits:
            h["record"] = _decode_record(h["record"])
        return hits

    def checkpoint(self) -> None:
        self._call({"op": "checkpoint"})

    def compact(self) -> None:
        self._call({"op": "compact"})

    def backup(
        self, name: str, verify: bool = True, search_indexes: bool = True
    ) -> dict[str, Any]:
        """Online backup of the sidecar's database, taken by the server.

        Same copy as ``EliteSQL.backup``, made by the process that owns the
        database, so nothing has to stop: other clients keep reading and
        writing, only schema changes (DDL) wait until it ends. The server
        writes it to ``<--backup-dir>/<name>``: start ``elitesql serve`` with
        ``--backup-dir <dir>`` (the op is refused without it). ``name`` is a
        plain name (letters, digits, ``-``, ``_``, ``.``), never a path, and
        must not exist yet.

        ``search_indexes=False`` leaves the text and vector indexes out of the
        copy, which takes a fraction of the time and memory. ``elitesql
        restore`` builds them again either way.

        The call waits for the whole copy: give this client a ``timeout``
        that covers it, or none. A timeout does not cancel the backup on the
        server; it only loses the answer.

        Returns ``{"path": str, "tables": int, "records": int,
        "verified": bool, "warnings": [str, ...]}``.
        """
        request = {"op": "backup", "name": name, "verify": bool(verify)}
        if not search_indexes:
            request["search_indexes"] = False
        return dict(self._call(request))


class SidecarQueryCursor:
    """Bounded-memory rows pulled from ``query_open/query_next``.

    One sidecar connection owns one server cursor, so its request lock stays
    acquired until ``close`` or exhaustion.
    """

    def __init__(self, client: SidecarClient, sql: str, params: Any, batch_rows: int,
                 vector_encoding: Optional[str] = None):
        if batch_rows < 1 or batch_rows > 4096:
            raise ValueError("batch_rows must be between 1 and 4096")
        self._client = client
        self._batch_rows = batch_rows
        self._rows: list[list[Any]] = []
        self._position = 0
        self._done = False
        self._active = False
        request: dict[str, Any] = {"op": "query_open", "sql": sql}
        if params is not None:
            request["params"] = _encode_params(params)
        _vector_encoding(request, vector_encoding)
        client._lock.acquire()
        try:
            opened = client._call(request, _locked=False)
            self.columns = list(opened.get("columns", []))
            self._active = True
            client._session = "cursor"
        except BaseException:
            client._lock.release()
            raise

    def _fill(self, wanted: int) -> None:
        while not self._done and len(self._rows) - self._position < wanted:
            result = self._client._call(
                {"op": "query_next", "max_rows": self._batch_rows},
                _locked=False,
            )
            # With the columns, as a query result: _decode_result leaves anything else as it came.
            self._rows.extend(_decode_result({"columns": self.columns, "rows": result.get("rows", [])})["rows"])
            self._done = bool(result.get("done"))
            if self._done:
                self._finish()

    def fetchone(self) -> Optional[list[Any]]:
        if self._position >= len(self._rows):
            self._fill(1)
        if self._position >= len(self._rows):
            return None
        row = self._rows[self._position]
        self._position += 1
        if self._position == len(self._rows):
            self._rows.clear()
            self._position = 0
        return row

    def fetchmany(self, size: int = 1) -> list[list[Any]]:
        size = max(0, size)
        self._fill(size)
        end = min(len(self._rows), self._position + size)
        rows = self._rows[self._position:end]
        self._position = end
        if self._position == len(self._rows):
            self._rows.clear()
            self._position = 0
        return rows

    def fetchall(self) -> list[list[Any]]:
        while not self._done:
            self._fill(max(self._batch_rows, len(self._rows) - self._position + 1))
        rows = self._rows[self._position:]
        self._rows = []
        self._position = 0
        return rows

    def __iter__(self):
        return self

    def __next__(self) -> list[Any]:
        row = self.fetchone()
        if row is None:
            raise StopIteration
        return row

    def _finish(self) -> None:
        if self._active:
            self._active = False
            self._client._session = None
            self._client._lock.release()

    def close(self) -> None:
        if self._active:
            try:
                if self._client._broken is None:
                    self._client._call({"op": "query_close"}, _locked=False)
            finally:
                self._finish()
        self._done = True
        self._rows = []
        self._position = 0

    def __enter__(self) -> "SidecarQueryCursor":
        return self

    def __exit__(self, *_exc) -> None:
        self.close()

    def __del__(self):
        if getattr(self, "_active", False):
            try:
                self.close()
            except Exception:
                self._finish()


class SidecarTransaction:
    """Structured transaction bound to one sidecar connection."""

    def __init__(self, client: SidecarClient):
        self._client = client
        self._active = True
        # The server already rolled this transaction back (code 21).
        self._expired = False
        self.committed_version: Optional[int] = None

    def _call(self, request: dict[str, Any]) -> Any:
        if not self._active:
            raise EliteSQLError(8, "transaction is closed")
        try:
            return self._client._call(request, _locked=False)
        except EliteSQLError as error:
            if error.code == EliteSQLError.TRANSACTION_EXPIRED:
                self._expired = True
            raise

    @staticmethod
    def _record(value: dict[str, Any]) -> dict[str, Any]:
        if not isinstance(value, dict) or not all(isinstance(key, str) for key in value):
            raise TypeError("transaction record must be a mapping with string keys")
        return {key: _encode_param(item) for key, item in value.items()}

    def insert(self, table: str, record: dict[str, Any]) -> dict[str, Any]:
        result = self._call({
            "op": "txn_insert", "table": table, "record": self._record(record),
        })
        result["record"] = _decode_record(result["record"])
        return result

    def query(self, sql: str, params: Any = None) -> Any:
        request: dict[str, Any] = {"op": "query_in_txn", "sql": sql}
        if params is not None:
            request["params"] = _encode_params(params)
        return _decode_result(self._call(request))

    def cursor(self) -> "Cursor":
        return Cursor(self)

    def execute(self, sql: str, params: Any = None) -> "Cursor":
        return self.cursor().execute(sql, params)

    def get(self, table: str, id: str) -> Optional[dict[str, Any]]:
        record = self._call({"op": "txn_get", "table": table, "id": id})["record"]
        return _decode_record(record) if record is not None else None

    def update(self, table: str, id: str, patch: dict[str, Any]) -> None:
        self._call({
            "op": "txn_update", "table": table, "id": id,
            "patch": self._record(patch),
        })

    def delete(self, table: str, id: str) -> bool:
        return bool(self._call({"op": "txn_delete", "table": table, "id": id}))

    def _finish(self) -> None:
        if self._active:
            self._active = False
            self._client._session = None
            self._client._lock.release()

    def commit(self) -> int:
        try:
            self.committed_version = int(self._call({"op": "commit"}))
            return self.committed_version
        finally:
            self._finish()

    def rollback(self) -> None:
        try:
            # After code 21 the server already rolled back: asking again would
            # answer "no active transaction" and hide the retryable 21. A lost
            # connection has nothing left to roll back either.
            if self._active and not self._expired and self._client._broken is None:
                self._call({"op": "rollback"})
        finally:
            self._finish()

    def __enter__(self) -> "SidecarTransaction":
        return self

    def __exit__(self, exc_type, _exc, _tb) -> None:
        if exc_type is None:
            self.commit()
        else:
            self.rollback()

    def __del__(self):
        if getattr(self, "_active", False):
            try:
                self.rollback()
            except Exception:
                # The connection may already be gone; always release the lock.
                self._finish()


class Cursor:
    """Small Python DB-API-style cursor over ``EliteSQL.query``.

    Results are buffered because the underlying convenience query API returns
    a complete result. Use ``SidecarClient.streaming_cursor`` or the native
    Rust streaming cursor APIs for unbounded result sets.
    """

    def __init__(self, connection: EliteSQL | SidecarClient | Transaction | SidecarTransaction):
        self.connection = connection
        self.description: Optional[list[tuple[Any, ...]]] = None
        self.rowcount = -1
        self.lastrowid: Any = None
        self._rows: list[list[Any]] = []
        self._position = 0
        self._closed = False

    def execute(self, sql: str, params: Any = None) -> "Cursor":
        if self._closed:
            raise EliteSQLError(8, "cursor is closed")
        result = self.connection.query(sql, params)
        self._rows = list(result.get("rows", [])) if isinstance(result, dict) else []
        self._position = 0
        self.lastrowid = result.get("lastrowid") if isinstance(result, dict) else None
        if isinstance(result, dict) and "columns" in result:
            self.description = [
                (name, None, None, None, None, None, None) for name in result["columns"]
            ]
            self.rowcount = len(self._rows)
        else:
            self.description = None
            if isinstance(result, dict) and "affected" in result:
                self.rowcount = int(result["affected"])
            elif isinstance(result, dict) and "inserted" in result:
                self.rowcount = len(result["inserted"])
            else:
                self.rowcount = -1
        return self

    def executemany(self, sql: str, sequence: Iterable[Any]) -> "Cursor":
        total = 0
        lastrowid = None
        for params in sequence:
            self.execute(sql, params)
            if self.rowcount > 0:
                total += self.rowcount
            lastrowid = self.lastrowid
        self.rowcount = total
        self.lastrowid = lastrowid
        return self

    def fetchone(self) -> Optional[list[Any]]:
        if self._position >= len(self._rows):
            return None
        row = self._rows[self._position]
        self._position += 1
        return row

    def fetchmany(self, size: int = 1) -> list[list[Any]]:
        start = self._position
        self._position = min(len(self._rows), self._position + max(0, size))
        return self._rows[start:self._position]

    def fetchall(self) -> list[list[Any]]:
        return self.fetchmany(len(self._rows) - self._position)

    def close(self) -> None:
        self._closed = True
        self._rows = []

    def __enter__(self) -> "Cursor":
        return self

    def __exit__(self, *_exc) -> None:
        self.close()


from .aio import (  # noqa: E402
    AsyncEliteSQL,
    AsyncSidecarClient,
    AsyncSidecarQueryCursor,
    AsyncSidecarTransaction,
    AsyncTransaction,
)
