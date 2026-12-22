"""Asyncio clients for EliteSQL (embedded and sidecar).

Designed for FastAPI, Uvicorn, LangGraph, PydanticAI, and MCP servers:

- ``AsyncEliteSQL`` wraps the embedded engine and offloads each call via
  ``asyncio.to_thread``. Both the native PyO3 extension and the ctypes backend
  release the GIL on every call, so concurrent coroutines execute in parallel
  inside Rust without blocking the event loop.

- ``AsyncSidecarClient`` speaks directly to ``elitesql serve`` over
  ``asyncio.open_unix_connection`` or ``asyncio.open_connection`` with zero
  thread-pool overhead.
"""

from __future__ import annotations

import asyncio
import concurrent.futures
import functools
import json
import os
import random
from typing import Any, AsyncIterator, Awaitable, Callable, Optional, TypeVar

from . import (
    EliteSQL,
    EliteSQLError,
    _decode_record,
    _decode_result,
    _encode_filter,
    _encode_param,
    _highlight_param,
    _encode_params,
    _vector_encoding,
)

T = TypeVar("T")

__all__ = [
    "AsyncEliteSQL",
    "AsyncTransaction",
    "AsyncSidecarClient",
    "AsyncSidecarTransaction",
    "AsyncSidecarQueryCursor",
]


def _encode_vector_for_json(vector: Any) -> list[float]:
    if isinstance(vector, list):
        return vector
    if hasattr(vector, "tolist"):
        return vector.tolist()
    return [float(x) for x in vector]


async def _run_in(
    executor: Optional[concurrent.futures.Executor], fn: Callable[..., T], *args: Any
) -> T:
    if executor is None:
        return await asyncio.to_thread(fn, *args)
    loop = asyncio.get_running_loop()
    return await loop.run_in_executor(executor, functools.partial(fn, *args))


class AsyncEliteSQL:
    """Asyncio interface to an embedded EliteSQL database.

    Engine calls run on worker threads. By default that is the event loop's
    default executor, which the application, DNS lookups and other libraries
    share; pass ``executor=ThreadPoolExecutor(...)`` to give the database
    its own threads, so slow durable commits cannot starve them.
    """

    def __init__(
        self,
        path: str | os.PathLike,
        durability: Optional[str] = None,
        read_only: bool = False,
        lib_path: Optional[str] = None,
        memory: Optional[dict[str, Any]] = None,
        full_fsync: bool = False,
        executor: Optional[concurrent.futures.Executor] = None,
        statement_timeout: Optional[float] = None,
        min_free_bytes: Optional[int] = None,
        max_spill_bytes: Optional[int] = None,
    ):
        self._executor = executor
        self._db = EliteSQL(
            path,
            durability=durability,
            read_only=read_only,
            lib_path=lib_path,
            memory=memory,
            full_fsync=full_fsync,
            statement_timeout=statement_timeout,
            min_free_bytes=min_free_bytes,
            max_spill_bytes=max_spill_bytes,
        )

    async def _run(self, fn: Callable[..., T], *args: Any) -> T:
        return await _run_in(self._executor, fn, *args)

    async def __aenter__(self) -> "AsyncEliteSQL":
        return self

    async def __aexit__(self, *_exc: Any) -> None:
        await self.close()

    async def close(self) -> None:
        await self._run(self._db.close)

    async def query(self, sql: str, params: Any = None) -> Any:
        return await self._run(self._db.query, sql, params)

    async def create_vector_index(
        self,
        table: str,
        column: str,
        metric: str = "cosine",
        mode: str = "sync",
        m: Optional[int] = None,
        ef_construction: Optional[int] = None,
        quantized: bool = False,
    ) -> None:
        await self._run(
            self._db.create_vector_index,
            table,
            column,
            metric,
            mode,
            m,
            ef_construction,
            quantized,
        )

    async def create_text_index(
        self,
        table: str,
        column: str,
        language: Optional[str] = None,
        positions: Optional[bool] = None,
    ) -> None:
        await self._run(self._db.create_text_index, table, column, language, positions)

    async def search_vector(
        self,
        table: str,
        column: str,
        vector: Any,
        top_k: int = 10,
        filter: Optional[dict[str, Any]] = None,
        ef_search: Optional[int] = None,
    ) -> list[dict[str, Any]]:
        return await self._run(
            self._db.search_vector, table, column, vector, top_k, filter, ef_search
        )

    async def search_text(
        self,
        table: str,
        column: str,
        query: str,
        top_k: int = 10,
        filter: Optional[dict[str, Any]] = None,
        columns: Optional[list[str]] = None,
        match_all: bool = False,
        highlight: Any = None,
    ) -> list[dict[str, Any]]:
        return await self._run(
            self._db.search_text, table, column, query, top_k, filter, columns,
            match_all, highlight,
        )

    async def search_hybrid(
        self,
        table: str,
        text: Optional[tuple[str, str]] = None,
        vector: Optional[tuple[str, Any]] = None,
        top_k: int = 10,
        filter: Optional[dict[str, Any]] = None,
        ef_search: Optional[int] = None,
        match_all: bool = False,
    ) -> list[dict[str, Any]]:
        return await self._run(
            self._db.search_hybrid, table, text, vector, top_k, ef_search, filter, match_all
        )

    async def checkpoint(self) -> None:
        await self._run(self._db.checkpoint)

    async def health(self) -> dict[str, Any]:
        """See ``EliteSQL.health()``."""
        return await self._run(self._db.health)

    async def compact(self) -> None:
        await self._run(self._db.compact)

    async def backup(self, dst: str | os.PathLike, verify: bool = True) -> dict[str, Any]:
        """See ``EliteSQL.backup()``; runs on the executor, the loop stays free."""
        return await self._run(self._db.backup, dst, verify)

    def transaction(self) -> "AsyncTransaction":
        return AsyncTransaction(self._db, self._executor)

    async def run_transaction(
        self,
        operation: Callable[["AsyncTransaction"], Awaitable[T]],
        retries: int = 3,
    ) -> T:
        if retries < 0:
            raise ValueError("retries must be >= 0")
        for attempt in range(retries + 1):
            try:
                async with self.transaction() as tx:
                    return await operation(tx)
            except EliteSQLError as error:
                if error.code != EliteSQLError.CONFLICT_RETRY or attempt >= retries:
                    raise
                await asyncio.sleep(random.uniform(0.0005, 0.002 * (attempt + 1)))
        raise AssertionError("unreachable")


class AsyncTransaction:
    """Async context manager for an embedded EliteSQL transaction."""

    def __init__(self, db: EliteSQL, executor: Optional[concurrent.futures.Executor] = None):
        self._db = db
        self._executor = executor
        self._tx = None

    async def __aenter__(self) -> "AsyncTransaction":
        begun = asyncio.ensure_future(_run_in(self._executor, self._db.transaction))
        try:
            self._tx = await asyncio.shield(begun)
        except asyncio.CancelledError:
            # The worker thread still opens the transaction; roll it back as
            # soon as it exists instead of leaving its snapshot pinned.
            def rollback_orphan(future: "asyncio.Future[Any]") -> None:
                if not future.cancelled() and future.exception() is None:
                    future.result().rollback()

            begun.add_done_callback(rollback_orphan)
            raise
        return self

    async def __aexit__(self, exc_type: Any, _exc: Any, _tb: Any) -> None:
        if self._tx is None:
            return
        tx = self._tx
        self._tx = None
        if exc_type is None:
            await _run_in(self._executor, tx.commit)
        else:
            await _run_in(self._executor, tx.rollback)

    def _require(self):
        if self._tx is None:
            raise EliteSQLError(8, "transaction is not active")
        return self._tx

    async def query(self, sql: str, params: Any = None) -> Any:
        tx = self._require()
        return await _run_in(self._executor, tx.query, sql, params)

    async def insert(self, table: str, record: dict[str, Any]) -> dict[str, Any]:
        tx = self._require()
        return await _run_in(self._executor, tx.insert, table, record)

    async def get(self, table: str, id: str) -> Optional[dict[str, Any]]:
        tx = self._require()
        return await _run_in(self._executor, tx.get, table, id)

    async def update(self, table: str, id: str, patch: dict[str, Any]) -> None:
        tx = self._require()
        await _run_in(self._executor, tx.update, table, id, patch)

    async def delete(self, table: str, id: str) -> bool:
        tx = self._require()
        return await _run_in(self._executor, tx.delete, table, id)

    async def commit(self) -> int:
        tx = self._require()
        self._tx = None
        return await _run_in(self._executor, tx.commit)

    async def rollback(self) -> None:
        if self._tx is not None:
            tx = self._tx
            self._tx = None
            await _run_in(self._executor, tx.rollback)


class AsyncSidecarClient:
    """Native asyncio client for ``elitesql serve`` (Unix socket or TCP)."""

    def __init__(
        self,
        socket_path: str | os.PathLike | None = None,
        *,
        host: Optional[str] = None,
        port: Optional[int] = None,
        token: Optional[str] = None,
        timeout: Optional[float] = None,
    ):
        if socket_path is not None and (host is not None or port is not None):
            raise ValueError("choose either socket_path or host+port, not both")
        if socket_path is None and (host is None or port is None):
            raise ValueError("pass socket_path or host and port")
        self._socket_path = os.fspath(socket_path) if socket_path is not None else None
        self._host = host
        self._port = port
        self._token = token
        self._timeout = timeout
        self._reader: Optional[asyncio.StreamReader] = None
        self._writer: Optional[asyncio.StreamWriter] = None
        self._lock = asyncio.Lock()
        self._next_id = 0
        # "transaction" or "cursor" while one holds the connection. Server
        # state of that kind lives on the connection, so a lost connection
        # must not be silently replaced in the middle of one.
        self._session: Optional[str] = None

    async def connect(self) -> "AsyncSidecarClient":
        """Open the connection (and authenticate over TCP). Calls do this
        lazily, and again after a lost connection when no transaction or
        cursor was in progress on it."""
        async with self._lock:
            await self._ensure_connected()
        return self

    async def _ensure_connected(self) -> None:
        # Called with ``self._lock`` held.
        if (
            self._writer is not None
            and self._session is None
            and self._reader is not None
            and self._reader.at_eof()
        ):
            # Closed while idle (--idle-timeout, a server restart) and nothing
            # sent yet: reconnect instead of failing with "maybe published".
            self._drop_transport()
        if self._writer is not None:
            return
        if self._session is not None:
            raise EliteSQLError(
                EliteSQLError.IO,
                f"connection to the sidecar was lost during a {self._session}; "
                "its outcome on the server is unknown",
            )
        if self._socket_path is not None:
            coro = asyncio.open_unix_connection(self._socket_path, limit=16 * 1024 * 1024)
        else:
            coro = asyncio.open_connection(self._host, self._port, limit=16 * 1024 * 1024)
        try:
            self._reader, self._writer = await asyncio.wait_for(coro, timeout=self._timeout)
        except (OSError, asyncio.TimeoutError) as exc:
            raise EliteSQLError(EliteSQLError.IO, f"cannot connect to sidecar: {exc}") from exc
        if self._socket_path is None and self._token is not None:
            # Straight to the wire: the caller already holds the lock.
            await self._roundtrip({"op": "auth", "token": self._token})

    async def __aenter__(self) -> "AsyncSidecarClient":
        return await self.connect()

    async def __aexit__(self, *_exc: Any) -> None:
        await self.close()

    async def close(self) -> None:
        writer = self._writer
        self._drop_transport()
        if writer is not None:
            try:
                await writer.wait_closed()
            except OSError:
                pass

    def _drop_transport(self) -> None:
        """Close at once, without awaiting: safe inside a cancelled task."""
        writer = self._writer
        self._writer = None
        self._reader = None
        if writer is not None:
            writer.close()

    async def _call(self, request: dict[str, Any], _locked: bool = True) -> Any:
        if _locked:
            async with self._lock:
                return await self._exchange(request)
        return await self._exchange(request)

    async def _exchange(self, request: dict[str, Any]) -> Any:
        # Called with ``self._lock`` held.
        await self._ensure_connected()
        return await self._roundtrip(request)

    async def _pending_refusal(self) -> Optional[EliteSQLError]:
        """After a failed write: the server's id-less error line, if one is
        already buffered."""
        if self._reader is None:
            return None
        try:
            line = await asyncio.wait_for(self._reader.readline(), timeout=0.5)
            response = json.loads(line) if line else None
        except (OSError, ValueError, asyncio.TimeoutError):
            return None
        if isinstance(response, dict) and "id" not in response and not response.get("ok"):
            return EliteSQLError(
                int(response.get("code", EliteSQLError.IO)),
                str(response.get("error", "sidecar refused the connection")),
            )
        return None

    async def _roundtrip(self, request: dict[str, Any]) -> Any:
        assert self._writer is not None and self._reader is not None
        self._next_id += 1
        req_id = self._next_id
        payload = (json.dumps({"id": req_id, **request}, separators=(",", ":")) + "\n").encode()
        try:
            try:
                self._writer.write(payload)
                await asyncio.wait_for(self._writer.drain(), timeout=self._timeout)
            except OSError as exc:
                # A server that refused this connection ("too many
                # connections") wrote why and closed; report that reason,
                # already buffered, rather than a bare I/O error.
                refusal = (
                    None
                    if isinstance(exc, asyncio.TimeoutError)
                    else await self._pending_refusal()
                )
                self._drop_transport()
                if refusal is not None:
                    raise refusal from exc
                raise EliteSQLError(EliteSQLError.IO, f"sidecar I/O error: {exc}") from exc
            line = await asyncio.wait_for(self._reader.readline(), timeout=self._timeout)
        except EliteSQLError:
            raise
        except (OSError, asyncio.TimeoutError) as exc:
            self._drop_transport()
            raise EliteSQLError(EliteSQLError.IO, f"sidecar I/O error: {exc}") from exc
        except BaseException:
            # Cancelled (a FastAPI client disconnected, a timeout around the
            # call) between sending and reading: the response is still in
            # flight and would be read as the answer to the next request.
            # Drop the connection; the next call opens a fresh one.
            self._drop_transport()
            raise
        if not line:
            self._drop_transport()
            raise EliteSQLError(EliteSQLError.IO, "sidecar closed connection")
        response = json.loads(line)
        if "id" not in response and not response.get("ok"):
            # A message from the server about the connection itself (for
            # example "too many connections"), not an answer to a request.
            self._drop_transport()
            raise EliteSQLError(
                int(response.get("code", EliteSQLError.IO)),
                str(response.get("error", "sidecar refused the connection")),
            )
        if response.get("id") != req_id:
            self._drop_transport()
            raise EliteSQLError(
                EliteSQLError.IO,
                f"sidecar protocol desynchronized (expected id {req_id}, got {response.get('id')})",
            )
        if not response.get("ok"):
            raise EliteSQLError(
                int(response.get("code", 8)),
                str(response.get("error", "sidecar error")),
            )
        return response.get("result")

    async def ping(self) -> bool:
        return bool(await self._call({"op": "ping"}))

    async def health(self) -> dict[str, Any]:
        """See ``SidecarClient.health()``."""
        return dict(await self._call({"op": "health"}))

    async def query(self, sql: str, params: Any = None, *, vector_encoding: Optional[str] = None) -> Any:
        """See ``SidecarClient.query()``."""
        req: dict[str, Any] = {"op": "query", "sql": sql}
        if params is not None:
            req["params"] = _encode_params(params)
        return _decode_result(await self._call(_vector_encoding(req, vector_encoding)))

    def streaming_cursor(
        self, sql: str, params: Any = None, batch_rows: int = 512, *, vector_encoding: Optional[str] = None
    ) -> "AsyncSidecarQueryCursor":
        return AsyncSidecarQueryCursor(self, sql, params, batch_rows, vector_encoding)

    def transaction(self) -> "AsyncSidecarTransaction":
        return AsyncSidecarTransaction(self)

    async def run_transaction(
        self,
        operation: Callable[["AsyncSidecarTransaction"], Awaitable[T]],
        retries: int = 3,
    ) -> T:
        if retries < 0:
            raise ValueError("retries must be >= 0")
        for attempt in range(retries + 1):
            try:
                async with self.transaction() as tx:
                    return await operation(tx)
            except EliteSQLError as error:
                if not error.retry_safe or attempt >= retries:
                    raise
                await asyncio.sleep(random.uniform(0.0005, 0.002 * (attempt + 1)))
        raise AssertionError("unreachable")

    async def create_vector_index(
        self,
        table: str,
        column: str,
        metric: str = "cosine",
        mode: str = "sync",
        quantized: bool = False,
        ef_construction: Optional[int] = None,
        ef_search: Optional[int] = None,
    ) -> None:
        req: dict[str, Any] = {
            "op": "create_vector_index",
            "table": table,
            "column": column,
            "metric": metric,
            "mode": mode,
            "quantized": quantized,
        }
        if ef_construction is not None:
            req["ef_construction"] = ef_construction
        if ef_search is not None:
            req["ef_search"] = ef_search
        await self._call(req)

    async def create_text_index(
        self,
        table: str,
        column: str,
        language: Optional[str] = None,
        positions: Optional[bool] = None,
    ) -> None:
        req: dict[str, Any] = {"op": "create_text_index", "table": table, "column": column}
        if language is not None:
            req["language"] = language
        if positions is not None:
            req["positions"] = bool(positions)
        await self._call(req)

    async def search_vector(
        self,
        table: str,
        column: str,
        vector: Any,
        top_k: int = 10,
        filter: Optional[dict[str, Any]] = None,
        ef_search: Optional[int] = None,
        *,
        vector_encoding: Optional[str] = None,
    ) -> list[dict[str, Any]]:
        req: dict[str, Any] = {
            "op": "search_vector",
            "table": table,
            "column": column,
            "vector": _encode_vector_for_json(vector),
            "top_k": top_k,
        }
        if filter is not None:
            req["filter"] = _encode_filter(filter)
        if ef_search is not None:
            req["ef_search"] = ef_search
        hits = (await self._call(_vector_encoding(req, vector_encoding)))["hits"]
        return [{**h, "record": _decode_record(h["record"])} for h in hits]

    async def search_text(
        self,
        table: str,
        column: str,
        query: str,
        top_k: int = 10,
        filter: Optional[dict[str, Any]] = None,
        columns: Optional[list[str]] = None,
        match_all: bool = False,
        highlight: Any = None,
        *,
        vector_encoding: Optional[str] = None,
    ) -> list[dict[str, Any]]:
        req: dict[str, Any] = {
            "op": "search_text",
            "table": table,
            "column": column,
            "query": query,
            "top_k": top_k,
        }
        if match_all:
            req["match_all"] = True
        highlight = _highlight_param(highlight)
        if highlight is not None:
            req["highlight"] = highlight
        if filter is not None:
            req["filter"] = _encode_filter(filter)
        if columns is not None:
            req["columns"] = list(columns)
        hits = (await self._call(_vector_encoding(req, vector_encoding)))["hits"]
        return [{**h, "record": _decode_record(h["record"])} for h in hits]

    async def search_hybrid(
        self,
        table: str,
        text: Optional[tuple[str, str]] = None,
        vector: Optional[tuple[str, Any]] = None,
        top_k: int = 10,
        filter: Optional[dict[str, Any]] = None,
        ef_search: Optional[int] = None,
        match_all: bool = False,
        *,
        vector_encoding: Optional[str] = None,
    ) -> list[dict[str, Any]]:
        req: dict[str, Any] = {"op": "search_hybrid", "table": table, "top_k": top_k}
        # The sidecar expects {"text": {"column","query"}} and
        # {"vector": {"column","vector"}}, as the sync client sends.
        if text is not None:
            req["text"] = {"column": text[0], "query": text[1]}
        if vector is not None:
            req["vector"] = {"column": vector[0], "vector": _encode_vector_for_json(vector[1])}
        if match_all:
            req["match_all"] = True
        if filter is not None:
            req["filter"] = _encode_filter(filter)
        if ef_search is not None:
            req["ef_search"] = ef_search
        hits = (await self._call(_vector_encoding(req, vector_encoding)))["hits"]
        return [{**h, "record": _decode_record(h["record"])} for h in hits]

    async def checkpoint(self) -> None:
        await self._call({"op": "checkpoint"})

    async def backup(self, name: str, verify: bool = True) -> dict[str, Any]:
        """See ``SidecarClient.backup()``."""
        return dict(await self._call({"op": "backup", "name": name, "verify": bool(verify)}))

    async def compact(self) -> None:
        await self._call({"op": "compact"})


class AsyncSidecarQueryCursor:
    """Async streaming cursor over ``query_open`` / ``query_next`` / ``query_close``."""

    def __init__(
        self,
        client: AsyncSidecarClient,
        sql: str,
        params: Any,
        batch_rows: int,
        vector_encoding: Optional[str] = None,
    ):
        self._client = client
        self._sql = sql
        self._params = params
        self._vector_encoding = vector_encoding
        self._batch_rows = batch_rows
        self._buffer: list[list[Any]] = []
        self._index = 0
        self._done = False
        self._open = False
        self.columns: list[str] = []

    async def __aenter__(self) -> "AsyncSidecarQueryCursor":
        await self._client._lock.acquire()
        try:
            req: dict[str, Any] = {"op": "query_open", "sql": self._sql}
            if self._params is not None:
                req["params"] = _encode_params(self._params)
            _vector_encoding(req, self._vector_encoding)
            res = await self._client._call(req, _locked=False)
            self.columns = list(res.get("columns", []))
            self._open = True
            self._client._session = "cursor"
            return self
        except BaseException:
            # Includes cancellation: the lock must never stay held.
            self._client._lock.release()
            raise

    async def __aexit__(self, *_exc: Any) -> None:
        await self.close()

    async def close(self) -> None:
        if not self._open:
            return
        self._open = False
        try:
            if not self._done and self._client._writer is not None:
                await self._client._call({"op": "query_close"}, _locked=False)
        finally:
            self._done = True
            self._client._session = None
            self._client._lock.release()

    def __aiter__(self) -> AsyncIterator[list[Any]]:
        return self

    async def __anext__(self) -> list[Any]:
        if self._index >= len(self._buffer):
            if self._done:
                raise StopAsyncIteration
            res = await self._client._call(
                {"op": "query_next", "max_rows": self._batch_rows}, _locked=False
            )
            decoded = _decode_result({"columns": self.columns, "rows": res.get("rows", [])})
            self._buffer = decoded["rows"]
            self._index = 0
            if res.get("done"):
                self._done = True
            if not self._buffer:
                raise StopAsyncIteration
        row = self._buffer[self._index]
        self._index += 1
        return row


class AsyncSidecarTransaction:
    """Async transaction over a dedicated connection lock on AsyncSidecarClient."""

    def __init__(self, client: AsyncSidecarClient):
        self._client = client
        self._active = False
        # The server already rolled this transaction back (code 21).
        self._expired = False

    async def __aenter__(self) -> "AsyncSidecarTransaction":
        await self._client._lock.acquire()
        try:
            await self._client._call({"op": "begin"}, _locked=False)
            self._active = True
            self._client._session = "transaction"
            return self
        except BaseException:
            # Includes cancellation: the lock must never stay held.
            self._client._lock.release()
            raise

    async def _txn_call(self, request: dict[str, Any]) -> Any:
        try:
            return await self._client._call(request, _locked=False)
        except EliteSQLError as error:
            if error.code == EliteSQLError.TRANSACTION_EXPIRED:
                self._expired = True
            raise

    def _finish(self) -> None:
        self._client._session = None
        self._client._lock.release()

    async def __aexit__(self, exc_type: Any, _exc: Any, _tb: Any) -> None:
        if not self._active:
            return
        if exc_type is None:
            await self.commit()
        else:
            await self.rollback()

    async def query(self, sql: str, params: Any = None) -> Any:
        req: dict[str, Any] = {"op": "query_in_txn", "sql": sql}
        if params is not None:
            req["params"] = _encode_params(params)
        return _decode_result(await self._txn_call(req))

    async def insert(self, table: str, record: dict[str, Any]) -> dict[str, Any]:
        res = await self._txn_call(
            {
                "op": "txn_insert",
                "table": table,
                "record": {k: _encode_param(v) for k, v in record.items()},
            },
        )
        if "record" in res:
            res["record"] = _decode_record(res["record"])
        return res

    async def get(self, table: str, id: str) -> Optional[dict[str, Any]]:
        res = await self._txn_call({"op": "txn_get", "table": table, "id": id})
        rec = res.get("record") if isinstance(res, dict) else res
        return _decode_record(rec) if rec is not None else None

    async def update(self, table: str, id: str, patch: dict[str, Any]) -> None:
        await self._txn_call(
            {
                "op": "txn_update",
                "table": table,
                "id": id,
                "patch": {k: _encode_param(v) for k, v in patch.items()},
            },
        )

    async def delete(self, table: str, id: str) -> bool:
        return bool(await self._txn_call({"op": "txn_delete", "table": table, "id": id}))

    async def commit(self) -> int:
        if not self._active:
            raise EliteSQLError(8, "transaction is not active")
        self._active = False
        try:
            res = await self._txn_call({"op": "commit"})
            return int(res.get("version", 0)) if isinstance(res, dict) else int(res)
        finally:
            self._finish()

    async def rollback(self) -> None:
        if not self._active:
            return
        self._active = False
        try:
            # After code 21 the server has already rolled back; asking again
            # would answer "no active transaction" and hide the retryable 21.
            # Without a connection there is nothing left to roll back.
            if not self._expired and self._client._writer is not None:
                await self._client._call({"op": "rollback"}, _locked=False)
        finally:
            self._finish()
