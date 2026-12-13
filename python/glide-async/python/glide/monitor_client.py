# Copyright Valkey GLIDE Project Contributors - SPDX-Identifier: Apache-2.0

import asyncio
import json
import os
import threading
import weakref
from typing import Any, Callable, List, Optional

import anyio
import sniffio
from glide_shared._glide_ffi import GlideFFI
from glide_shared.commands.core_options import MonitorMsg
from glide_shared.config import GlideClientConfiguration
from glide_shared.connection_request import _create_async_connection_request
from glide_shared.exceptions import ConfigurationError, get_connection_error_class
from glide_shared.ffi_helpers import _close_dropped_monitor


class _MonitorNativeCreate:
    """Own the native monitor create result until the async caller adopts it.

    ``create_monitor_client`` blocks for the whole connection attempt, so it runs
    on a worker thread. If that worker finishes after its caller was cancelled,
    it closes the monitor client it produced itself instead of leaking it.
    """

    def __init__(self, ffi, lib, monitor_callback) -> None:
        self.ffi = ffi
        self.lib = lib
        # Held for as long as this state object (or a cleanup thread using it) lives,
        # so the native layer cannot call a callback Python has collected.
        self._monitor_callback = monitor_callback
        self.lock = threading.Lock()
        self.abandoned = False
        self.core_client = None
        self.error: Optional[Exception] = None

    def _run(self, conn_req_bytes) -> None:
        try:
            response = self.lib.create_monitor_client(
                conn_req_bytes, len(conn_req_bytes), self._monitor_callback
            )
        except Exception as cffi_error:  # pragma: no cover - cffi boundary failure
            self._store(None, cffi_error)
            return
        if response == self.ffi.NULL:
            self._store(
                None, RuntimeError("Failed to create monitor client: null response")
            )
            return
        if response.connection_error_message != self.ffi.NULL:
            message = self.ffi.string(response.connection_error_message).decode()
            error_class = get_connection_error_class(
                response.connection_error_type, default=RuntimeError
            )
            core_client = None
            error: Optional[Exception] = error_class(
                f"Failed to create monitor client: {message}"
            )
        else:
            core_client = response.conn_ptr
            error = None
        self.lib.free_connection_response(response)
        self._store(core_client, error)

    def _store(self, core_client, error: Optional[Exception]) -> None:
        with self.lock:
            if self.abandoned:
                close_client = core_client
            else:
                self.core_client = core_client
                self.error = error
                close_client = None
        if close_client is not None:
            self.lib.close_monitor_client(close_client)

    def _adopt(self):
        with self.lock:
            if self.error is not None:
                raise self.error
            core_client, self.core_client = self.core_client, None
        if core_client is None or core_client == self.ffi.NULL:
            raise RuntimeError("Failed to create monitor client: no client")
        return core_client

    def _abandon(self) -> None:
        """Give up ownership after cancellation.

        The native close blocks until the monitor task exits, so it runs on a
        background thread: doing it here would stall the cancelled event loop.
        """
        with self.lock:
            self.abandoned = True
            core_client, self.core_client = self.core_client, None
        if core_client is not None and core_client != self.ffi.NULL:
            try:
                threading.Thread(
                    target=self._close_native,
                    args=(core_client,),
                    name="glide-monitor-create-cleanup",
                    daemon=True,
                ).start()
            except Exception:  # pragma: no cover - thread creation failed
                # Never mask the caller's cancellation with a thread error; leaking
                # is worse than a one-off blocking close.
                self._close_native(core_client)

    def _close_native(self, core_client) -> None:
        # Bound method keeps this state (and the callback) alive until close returns.
        self.lib.close_monitor_client(core_client)


class MonitorClient:
    """
    An async client that streams all commands processed by the server via MONITOR.

    Must be used with a standalone (non-cluster) configuration.
    The configuration's ``lib_name`` and ``client_info_tag`` identify the dedicated
    monitor connection, using ``GlidePy`` as the default library name.
    Supports both asyncio and trio backends via anyio.

    Warning: MONITOR is a debugging tool with performance implications.
    Do not use in production environments.
    """

    def __init__(self) -> None:
        self._ffi = GlideFFI.ffi
        self._lib = GlideFFI.lib
        self._core_client = self._ffi.NULL
        self._callback_ref = None
        self._finalizer: Optional[weakref.finalize] = None
        self._is_closed = False
        self._stop_lock = threading.Lock()
        self._user_callback: Optional[Callable[[MonitorMsg], None]] = None
        self._is_asyncio: bool = True
        # asyncio path
        self._asyncio_queue: Optional[asyncio.Queue[MonitorMsg]] = None
        self._asyncio_loop: Optional[asyncio.AbstractEventLoop] = None
        # trio path
        self._trio_send: Any = None
        self._trio_receive: Any = None
        self._trio_token: Any = None

    def _setup_queue(self) -> None:
        """Initialize the backend-specific message queue."""
        if not self._is_asyncio:
            import math

            import trio

            self._trio_token = trio.lowlevel.current_trio_token()
            # Unbounded — matches asyncio.Queue() default behavior for this debug-only client
            self._trio_send, self._trio_receive = trio.open_memory_channel(math.inf)
        else:
            self._asyncio_loop = asyncio.get_running_loop()
            self._asyncio_queue = asyncio.Queue()

    def _enqueue_message(self, msg: MonitorMsg) -> None:
        """Thread-safe enqueue from the FFI callback thread."""
        if self._is_closed:
            return
        if not self._is_asyncio:
            import trio

            def _safe_send(msg=msg):
                try:
                    self._trio_send.send_nowait(msg)
                except (trio.ClosedResourceError, trio.BrokenResourceError):
                    pass  # channel torn down, discard

            try:
                self._trio_token.run_sync_soon(_safe_send)
            except trio.RunFinishedError:
                pass  # trio loop exited, discard
        else:
            loop = self._asyncio_loop
            if loop is not None and not loop.is_closed():
                loop.call_soon_threadsafe(
                    self._asyncio_queue.put_nowait, msg  # type: ignore[union-attr]
                )

    @classmethod
    async def create(  # noqa: C901
        cls,
        config: GlideClientConfiguration,
        callback: Optional[Callable[[MonitorMsg], None]] = None,
    ) -> "MonitorClient":
        """
        Create a new async MonitorClient.

        Args:
            config: Standalone client configuration (must be GlideClientConfiguration).
                    Its library-name override and client information tag are applied
                    to the dedicated monitor connection.
            callback: Optional sync callback invoked for each MonitorMsg. If None,
                      messages are queued for get_monitor_message().

        Returns:
            A MonitorClient instance. Keep a reference to it, or use it in an
            async with block, for as long as you want messages: a client that
            is garbage-collected without stop() is closed.
        """
        if not isinstance(config, GlideClientConfiguration):
            raise TypeError(
                "MonitorClient requires a GlideClientConfiguration (standalone only)"
            )
        iam_config = (
            config.credentials.iam_config if config.credentials is not None else None
        )
        if iam_config is not None:
            raise ConfigurationError(
                "MonitorClient does not support IAM authentication"
            )
        instance = cls()
        try:
            instance._is_asyncio = sniffio.current_async_library() == "asyncio"
        except sniffio.AsyncLibraryNotFoundError:
            instance._is_asyncio = True
        instance._user_callback = callback
        instance._setup_queue()

        conn_req = _create_async_connection_request(config)
        conn_req_bytes = conn_req.SerializeToString()
        # The callback must not keep the client alive, or a client dropped
        # without close() would be freed with its callback by the cycle
        # collector while the core still calls it.
        instance_ref = weakref.ref(instance)

        @instance._ffi.callback("MonitorCallback")
        def _monitor_callback(
            client_ptr,
            timestamp,
            db,
            client_addr_ptr,
            client_addr_len,
            command_ptr,
            command_len,
            args_json_ptr,
            args_json_len,
        ):
            monitor = instance_ref()
            if monitor is None:
                return
            try:
                client_addr = bytes(
                    monitor._ffi.buffer(client_addr_ptr, client_addr_len)
                ).decode("utf-8", errors="replace")
                command = bytes(monitor._ffi.buffer(command_ptr, command_len)).decode(
                    "utf-8", errors="replace"
                )
                args_json_str = bytes(
                    monitor._ffi.buffer(args_json_ptr, args_json_len)
                ).decode("utf-8", errors="replace")
                try:
                    args: List[str] = (
                        json.loads(args_json_str) if args_json_len > 0 else []
                    )
                except (json.JSONDecodeError, ValueError):
                    args = []
                msg = MonitorMsg(
                    timestamp=timestamp,
                    db=db,
                    client_addr=client_addr,
                    command=command,
                    args=args,
                )
                if monitor._user_callback is not None:
                    monitor._user_callback(msg)
                else:
                    monitor._enqueue_message(msg)
            except Exception:
                pass  # Suppress to avoid crashing the FFI layer

        instance._callback_ref = _monitor_callback
        # The FFI call blocks for the whole monitor handshake, so keep it off the
        # event-loop thread. The callback/queue are already installed above because
        # it can fire as soon as the core connection starts.
        state = _MonitorNativeCreate(instance._ffi, instance._lib, _monitor_callback)
        try:
            await anyio.to_thread.run_sync(
                state._run, conn_req_bytes, abandon_on_cancel=True
            )
            instance._core_client = state._adopt()
        except BaseException:
            # The instance is never returned; close its native client and stop the
            # callback from queueing into a queue nobody will read. The state object
            # keeps the callback itself alive until the native close finishes.
            instance._is_closed = True
            instance._callback_ref = None
            state._abandon()
            raise
        instance._finalizer = weakref.finalize(
            instance,
            _close_dropped_monitor,
            instance._lib,
            instance._core_client,
            _monitor_callback,
            os.getpid(),
        )
        instance._finalizer.atexit = False  # type: ignore[misc]
        return instance

    async def get_monitor_message(self) -> MonitorMsg:
        """Wait for and return the next MonitorMsg."""
        if not self._is_asyncio:
            return await self._trio_receive.receive()
        # asyncio path also covers uvloop: uvloop is a drop-in asyncio replacement
        # and sniffio reports it as "asyncio"
        return await self._asyncio_queue.get()  # type: ignore[union-attr]

    def try_get_monitor_message(self) -> Optional[MonitorMsg]:
        """Non-blocking retrieval. Returns None if queue is empty."""
        if not self._is_asyncio:
            import trio

            try:
                return self._trio_receive.receive_nowait()
            except trio.WouldBlock:
                return None
        try:
            return self._asyncio_queue.get_nowait()  # type: ignore[union-attr]
        except asyncio.QueueEmpty:
            return None

    async def stop(self) -> None:
        """Stop monitoring and release resources."""
        with self._stop_lock:
            if self._is_closed:
                return
            self._is_closed = True
            core_client, self._core_client = self._core_client, self._ffi.NULL
        if core_client != self._ffi.NULL:
            if self._finalizer is not None:
                self._finalizer.detach()
            self._lib.close_monitor_client(core_client)
        if not self._is_asyncio and self._trio_send is not None:
            await self._trio_send.aclose()
            if self._trio_receive is not None:
                await self._trio_receive.aclose()
        self._callback_ref = None  # clear after Rust is done and channels are closed

    async def aclose(self) -> None:
        """Alias for stop()."""
        await self.stop()

    async def __aenter__(self) -> "MonitorClient":
        return self

    async def __aexit__(self, exc_type, exc_val, exc_tb) -> None:
        await self.stop()
