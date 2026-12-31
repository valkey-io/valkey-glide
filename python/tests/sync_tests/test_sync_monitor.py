# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

import gc
import time
import warnings
import weakref
from typing import List, Optional

import pytest
from glide_shared.commands.core_options import MonitorMsg
from glide_shared.config import (
    GlideClientConfiguration,
    GlideClusterClientConfiguration,
)
from glide_sync import MonitorClient

from tests.sync_tests.conftest import create_sync_client
from tests.utils.utils import (
    caught_unraisable,
    create_sync_client_config,
    sync_wait_for,
)


def _client_list_contains_monitor(client_list: bytes, expected_lib_name: str) -> bool:
    expected_field = f"lib-name={expected_lib_name}".encode()
    return any(
        b"cmd=monitor" in line.lower() and expected_field in line
        for line in client_list.splitlines()
    )


class TestMonitorSync:
    @pytest.mark.parametrize("cluster_mode", [False])
    def test_monitor_receives_commands(self, request, cluster_mode):
        """Test that MonitorClient receives commands issued by another client."""
        config = create_sync_client_config(request, cluster_mode=False)
        received: List[MonitorMsg] = []

        monitor = MonitorClient.create(config, callback=lambda m: received.append(m))
        try:
            client = create_sync_client(request, cluster_mode=False)
            try:
                client.set("sync_monitor_key", "sync_monitor_val")
                time.sleep(0.5)
            finally:
                client.close()
        finally:
            monitor.close()

        commands = [m.command.upper() for m in received]
        assert "SET" in commands

    @pytest.mark.skip_if_version_below("7.2.0")
    @pytest.mark.parametrize(
        ("lib_name", "client_info_tag", "expected"),
        [
            (None, None, "GlidePySync"),
            ("sync-monitor", None, "sync-monitor"),
            (None, "monitor-tag:1.0", "GlidePySync(monitor-tag:1.0)"),
            (
                "sync-monitor",
                "monitor-tag:1.0",
                "sync-monitor(monitor-tag:1.0)",
            ),
        ],
    )
    def test_monitor_client_library_identification(
        self,
        request,
        lib_name: Optional[str],
        client_info_tag: Optional[str],
        expected: str,
    ) -> None:
        config = create_sync_client_config(
            request,
            cluster_mode=False,
            lib_name=lib_name,
            client_info_tag=client_info_tag,
        )
        assert isinstance(config, GlideClientConfiguration)
        monitor = MonitorClient.create(config)
        try:
            observer = create_sync_client(request, cluster_mode=False)
            try:

                def _monitor_is_visible() -> bool:
                    client_list = observer.custom_command(["CLIENT", "LIST"])
                    assert isinstance(client_list, bytes)
                    return _client_list_contains_monitor(client_list, expected)

                sync_wait_for(
                    _monitor_is_visible,
                    f"Monitor client with lib-name={expected} was not observed",
                )
            finally:
                observer.close()
        finally:
            monitor.close()

    @pytest.mark.skip_if_version_below("7.2.0")
    @pytest.mark.parametrize("resource_warning_filter", ["always", "error"])
    def test_monitor_dropped_without_close_is_closed(
        self, request, resource_warning_filter
    ) -> None:
        """A monitor dropped without close() and freed by the collector has its
        connection closed, so the core stops calling its callback, whether its
        ResourceWarning is reported or raised."""
        config = create_sync_client_config(
            request, cluster_mode=False, lib_name="dropped-sync-monitor"
        )
        assert isinstance(config, GlideClientConfiguration)
        observer = create_sync_client(request, cluster_mode=False)
        dropped: Optional["weakref.ReferenceType[MonitorClient]"] = None

        def _dropped_is_collected() -> bool:
            # One collection can miss it while a monitor line briefly holds it.
            gc.collect()
            return dropped is not None and dropped() is None

        def _monitor_is_gone() -> bool:
            client_list = observer.custom_command(["CLIENT", "LIST"])
            assert isinstance(client_list, bytes)
            return not _client_list_contains_monitor(
                client_list, "dropped-sync-monitor"
            )

        gc.disable()  # only the collections below may free the monitor
        try:
            monitor = MonitorClient.create(config)
            monitor.cycle = monitor  # type: ignore[attr-defined]  # only gc frees it
            dropped = weakref.ref(monitor)
            del monitor
            # Under "error" the warning raises inside the finalizer and goes to
            # sys.unraisablehook, so only the closed connection shows the close
            # still ran.
            with (
                caught_unraisable() as unraisable,
                warnings.catch_warnings(record=True) as caught,
            ):
                warnings.simplefilter(resource_warning_filter, ResourceWarning)
                sync_wait_for(
                    _dropped_is_collected, "The dropped monitor was never collected"
                )
            if resource_warning_filter == "always":
                assert any(
                    issubclass(w.category, ResourceWarning)
                    and "MonitorClient" in str(w.message)
                    for w in caught
                )
            else:
                assert any(
                    exc_type is ResourceWarning and "MonitorClient" in message
                    for exc_type, message in unraisable
                )
            sync_wait_for(
                _monitor_is_gone,
                "A monitor client dropped without close() kept its connection",
            )
        finally:
            gc.enable()
            observer.close()

    @pytest.mark.skip_if_version_below("7.2.0")
    def test_monitor_collected_in_monitor_callback_is_closed(self, request) -> None:
        """A dropped monitor collected inside another monitor's callback, on that
        monitor's own thread, is closed off that thread, so the other monitor
        keeps working."""
        config = create_sync_client_config(
            request, cluster_mode=False, lib_name="callback-collected-sync-monitor"
        )
        assert isinstance(config, GlideClientConfiguration)
        trigger_config = create_sync_client_config(request, cluster_mode=False)
        assert isinstance(trigger_config, GlideClientConfiguration)
        observer = create_sync_client(request, cluster_mode=False)
        trigger: Optional[MonitorClient] = None
        dropped: Optional["weakref.ReferenceType[MonitorClient]"] = None
        trigger_lines: List[MonitorMsg] = []

        def _collect_while_dropped_lives(msg: MonitorMsg) -> None:
            trigger_lines.append(msg)
            # Another callback can hold the dropped client for a moment, so
            # collect again on each line until it is gone.
            if dropped is not None and dropped() is not None:
                gc.collect()

        def _trigger_got_a_new_line(seen: int) -> bool:
            observer.ping()
            return len(trigger_lines) > seen

        def _monitor_is_gone() -> bool:
            # MONITOR does not show CLIENT LIST; the PING gives the trigger a line.
            observer.ping()
            client_list = observer.custom_command(["CLIENT", "LIST"])
            assert isinstance(client_list, bytes)
            return not _client_list_contains_monitor(
                client_list, "callback-collected-sync-monitor"
            )

        gc.disable()  # only the trigger's collections may free the monitor
        try:
            monitor = MonitorClient.create(config)
            monitor.cycle = monitor  # type: ignore[attr-defined]  # only gc frees it
            dropped = weakref.ref(monitor)
            del monitor
            trigger = MonitorClient.create(
                trigger_config, callback=_collect_while_dropped_lives
            )
            sync_wait_for(
                _monitor_is_gone,
                "A monitor client collected in a monitor callback kept its connection",
            )
            seen = len(trigger_lines)
            sync_wait_for(
                lambda: _trigger_got_a_new_line(seen),
                "The monitor whose callback ran the collection stopped working",
            )
        finally:
            gc.enable()
            if trigger is not None:
                trigger.close()
            observer.close()

    @pytest.mark.parametrize("cluster_mode", [False])
    def test_monitor_queue(self, request, cluster_mode):
        """Test that MonitorClient queues messages when no callback is provided."""
        config = create_sync_client_config(request, cluster_mode=False)

        monitor = MonitorClient.create(config)
        try:
            client = create_sync_client(request, cluster_mode=False)
            try:
                client.ping()
                time.sleep(0.5)
            finally:
                client.close()

            msg = monitor.get_monitor_message(timeout=5.0)
            assert msg is not None
            assert isinstance(msg, MonitorMsg)
        finally:
            monitor.close()

    @pytest.mark.parametrize("cluster_mode", [False])
    def test_monitor_context_manager(self, request, cluster_mode):
        """Test MonitorClient as context manager."""
        config = create_sync_client_config(request, cluster_mode=False)

        with MonitorClient.create(config) as monitor:
            assert not monitor._is_closed

        assert monitor._is_closed

    @pytest.mark.parametrize("cluster_mode", [False])
    def test_monitor_stop_idempotent(self, request, cluster_mode):
        """Test that calling stop() multiple times is safe."""
        config = create_sync_client_config(request, cluster_mode=False)
        monitor = MonitorClient.create(config)
        monitor.stop()
        monitor.stop()  # Should not raise

    def test_monitor_rejects_cluster_config(self):
        """Test that MonitorClient raises TypeError for cluster config."""
        cluster_config = GlideClusterClientConfiguration(addresses=[])
        with pytest.raises(TypeError):
            MonitorClient.create(cluster_config)

    @pytest.mark.parametrize("cluster_mode", [False])
    def test_try_get_monitor_message_empty(self, request, cluster_mode):
        """Test that try_get_monitor_message returns None when queue is empty."""
        config = create_sync_client_config(request, cluster_mode=False)
        monitor = MonitorClient.create(config)
        try:
            assert monitor.try_get_monitor_message() is None
        finally:
            monitor.close()

    @pytest.mark.parametrize("cluster_mode", [False])
    def test_monitor_aclose(self, request, cluster_mode):
        """Test that stop() closes the monitor."""
        config = create_sync_client_config(request, cluster_mode=False)
        monitor = MonitorClient.create(config)
        monitor.stop()
        assert monitor._is_closed

    @pytest.mark.parametrize("cluster_mode", [False])
    def test_monitor_msg_fields(self, request, cluster_mode):
        """Test that MonitorMsg has correct field types."""
        config = create_sync_client_config(request, cluster_mode=False)
        received: List[MonitorMsg] = []

        monitor = MonitorClient.create(config, callback=lambda m: received.append(m))
        try:
            client = create_sync_client(request, cluster_mode=False)
            try:
                client.set("sync_field_test_key", "sync_field_test_val")
                time.sleep(0.5)
            finally:
                client.close()
        finally:
            monitor.close()

        set_msgs = [m for m in received if m.command.upper() == "SET"]
        assert set_msgs, "No SET message received"
        msg = set_msgs[0]
        assert isinstance(msg.timestamp, float)
        assert isinstance(msg.db, int)
        assert isinstance(msg.client_addr, str)
        assert isinstance(msg.command, str)
        assert isinstance(msg.args, list)
