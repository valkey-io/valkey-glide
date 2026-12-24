#!/usr/bin/python3

# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

"""A log that shows neither "Ready" nor a bind error within the timeout is
NO_VERDICT, never READY; the reason is at the ``NodeCheck.READY`` check in
``create_servers``. A node that fails the check is stopped through the process
``start_server`` started, never through a pid, before its folder is removed.
"""

import os
import subprocess
import sys
from pathlib import Path
from unittest.mock import Mock

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent.parent.parent / "utils"))

import cluster_manager  # noqa: E402
from cluster_manager import NodeCheck, Server, check_node_startup  # noqa: E402

SERVER = Server("127.0.0.1", 6379)
SLEEP = "import time; time.sleep(60)"


def started(cluster_folder: Path, port: int, code: str) -> Server:
    """A node as start_server returns it, whose server process runs `code`."""
    node_folder = cluster_folder / str(port)
    node_folder.mkdir(parents=True)
    server = Server("127.0.0.1", port)
    with open(node_folder / cluster_manager.SERVER_OUTPUT_FILE, "w") as output:
        server.process = subprocess.Popen(
            [sys.executable, "-c", code], stdout=output, stderr=subprocess.STDOUT
        )
    server.set_process_id(server.process.pid)
    return server


def fail_one_node(cluster_folder: Path, monkeypatch, servers, verdict=None):
    """Run create_servers for one standalone node, with start_server returning
    `servers` in turn and, if given, every startup check returning `verdict`.
    Return the start_server mock and the startup error."""
    start_server = Mock(
        side_effect=[(s, str(cluster_folder / str(s.port))) for s in servers]
    )
    monkeypatch.setattr(cluster_manager, "start_server", start_server)
    if verdict is not None:
        monkeypatch.setattr(cluster_manager, "check_node_startup", lambda *a: verdict)
    with pytest.raises(Exception, match="Couldn't start server") as error:
        cluster_manager.create_servers(
            host="127.0.0.1",
            shard_count=1,
            replica_count=0,
            ports=None,
            cluster_folder=str(cluster_folder),
            tls=False,
            cluster_mode=False,
        )
    return start_server, str(error.value)


class TestCheckNodeStartup:
    def test_ready_node_reports_ready(self, tmp_path):
        log = tmp_path / "server.log"
        log.write_text("* Ready to accept connections tcp\n")
        assert check_node_startup(SERVER, str(log), timeout=1) is NodeCheck.READY

    def test_redis_6_2_socket_only_node_reports_ready(self, tmp_path):
        log = tmp_path / "server.log"
        log.write_text(
            "* The server is now ready to accept connections at /tmp/glide.sock\n"
        )
        assert check_node_startup(SERVER, str(log), timeout=1) is NodeCheck.READY

    def test_bind_error_reports_port_taken(self, tmp_path):
        log = tmp_path / "server.log"
        log.write_text(
            "# Warning: Could not create server TCP listening socket *:6379: bind: Address already in use\n"
        )
        assert check_node_startup(SERVER, str(log), timeout=1) is NodeCheck.PORT_TAKEN

    def test_silent_node_reports_no_verdict_at_timeout(self, tmp_path):
        log = tmp_path / "server.log"
        log.write_text("# Server initialized\n")
        assert check_node_startup(SERVER, str(log), timeout=0.3) is NodeCheck.NO_VERDICT

    def test_missing_log_reports_no_verdict_at_timeout(self, tmp_path):
        assert (
            check_node_startup(SERVER, str(tmp_path / "server.log"), timeout=0.3)
            is NodeCheck.NO_VERDICT
        )

    @pytest.mark.parametrize(
        "log, verdict",
        [
            ("# Server initialized\n", NodeCheck.EXITED),
            (
                "# Could not create server TCP listening socket *:6379: bind: Address already in use\n",
                NodeCheck.PORT_TAKEN,
            ),
        ],
    )
    def test_exited_node_reports_why_at_once(self, tmp_path, log, verdict):
        server = started(tmp_path, 6379, "")
        server.process.wait()
        (tmp_path / "6379" / "server.log").write_text(log)
        log_file = str(tmp_path / "6379" / "server.log")
        assert check_node_startup(server, log_file, timeout=5) is verdict


class TestFailedStartupCleanup:
    def test_still_starting_node_is_reaped_before_its_folder_is_removed(
        self, tmp_path, monkeypatch
    ):
        servers = [started(tmp_path, port, SLEEP) for port in (51234, 51235)]
        removed = []
        monkeypatch.setattr(
            cluster_manager,
            "remove_folder",
            lambda folder: removed.append(
                (folder, servers[0].process.returncode is not None)
            ),
        )
        fail_one_node(tmp_path, monkeypatch, servers, NodeCheck.NO_VERDICT)
        assert removed == [(str(tmp_path / "51234"), True)]
        assert servers[1].process.returncode is not None

    def test_exited_node_is_not_signalled_through_its_pid(self, tmp_path, monkeypatch):
        server = started(tmp_path, 51234, "")
        server.process.wait()
        # The pid of a server that exited can belong to another process by now.
        server.set_process_id(os.getpid())
        signalled = []
        monkeypatch.setattr(os, "kill", lambda pid, sig: signalled.append(pid))
        fail_one_node(tmp_path, monkeypatch, [server], NodeCheck.EXITED)
        assert signalled == []

    def test_exited_node_fails_at_once_with_its_output(self, tmp_path, monkeypatch):
        code = "print('*** FATAL CONFIG FILE ERROR ***'); raise SystemExit(1)"
        start_server, error = fail_one_node(
            tmp_path, monkeypatch, [started(tmp_path, 51234, code)]
        )
        start_server.assert_called_once()
        assert "it exited with code 1: *** FATAL CONFIG FILE ERROR ***" in error
