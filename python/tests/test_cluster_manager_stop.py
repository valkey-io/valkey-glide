#!/usr/bin/python3

# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

"""``stop_cluster`` kills a node it could not shut down (for example, a test
left ``requirepass`` set and no ``--auth`` is given) using the pid in its
``server.log``, but never a pid that is no longer that node's server, and it
leaves a Unix socket node for a later stop.
"""

import os
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent.parent.parent / "utils"))

import cluster_manager  # noqa: E402
from cluster_manager import (  # noqa: E402
    NodeCheck,
    check_node_startup,
    get_cli_command,
    kill_logged_server,
    start_server,
    stop_cluster,
    stop_server,
)

pytestmark = pytest.mark.skipif(
    not (shutil.which("valkey-server") or shutil.which("redis-server")),
    reason="needs valkey-server or redis-server on PATH",
)


def _running(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    try:
        return Path(f"/proc/{pid}/stat").read_text().rsplit(") ", 1)[1][0] != "Z"
    except OSError:
        return True


def _wait_until_gone(pid: int, timeout: float = 5) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not _running(pid):
            return True
        time.sleep(0.05)
    return False


@pytest.fixture
def running_server(tmp_path):
    server, node_folder = start_server(
        "127.0.0.1", None, str(tmp_path), False, [], False
    )
    assert server.pid > 0
    try:
        # start_server returns once the pid is logged, before the node listens.
        assert (
            check_node_startup(server, f"{node_folder}/server.log") is NodeCheck.READY
        )
        yield server, node_folder
    finally:
        if _running(server.pid):
            os.kill(server.pid, signal.SIGKILL)


@pytest.fixture
def locked_server(running_server):
    server, _ = running_server
    subprocess.run(
        [get_cli_command(), "-p", str(server.port)]
        + ["CONFIG", "SET", "requirepass", "secret"],
        check=True,
        capture_output=True,
    )
    return running_server


def test_node_that_refuses_shutdown_is_killed(tmp_path, locked_server):
    server, _ = locked_server
    stop_cluster("127.0.0.1", str(tmp_path), False, None, None, keep_folder=True)
    assert _wait_until_gone(server.pid)


def test_refused_shutdown_fails_without_waiting_for_the_node(tmp_path, locked_server):
    server, _ = locked_server
    with pytest.raises(Exception, match="refused to shut down: NOAUTH"):
        stop_server(server, str(tmp_path), False, None)


def test_running_node_that_ping_cannot_reach_is_killed(
    tmp_path, running_server, monkeypatch
):
    server, _ = running_server
    # A TLS PING with no CA file fails at once while the plain node keeps running.
    monkeypatch.setattr(
        cluster_manager, "CA_CERTIFICATE_PATH", str(tmp_path / "no.crt")
    )
    stop_cluster("127.0.0.1", str(tmp_path), True, None, None, keep_folder=True)
    assert _wait_until_gone(server.pid)


def test_logged_pid_of_another_process_is_not_killed(tmp_path, locked_server):
    server, node_folder = locked_server
    # A client of the node names its port too, so only the server's title proves
    # that the pid is still the node.
    other = subprocess.Popen(
        [
            sys.executable,
            "-c",
            "import time; time.sleep(60)",
            f"redis://127.0.0.1:{server.port}",
        ]
    )
    try:
        Path(node_folder, "server.log").write_text(
            "1:C * oO0OoO0OoO0Oo Valkey is starting oO0OoO0OoO0Oo\n"
            f"1:C * Valkey version=8.0.0, bits=64, commit=0, modified=0, pid={other.pid}, just started\n"
        )
        stop_cluster("127.0.0.1", str(tmp_path), False, None, None, keep_folder=True)
        with pytest.raises(subprocess.TimeoutExpired):
            other.wait(timeout=1)
        assert _running(server.pid)
    finally:
        other.kill()
        other.wait()


def test_socket_node_it_could_not_stop_is_left_for_a_later_stop(
    tmp_path, monkeypatch, caplog
):
    node_folder = tmp_path / "51234"
    node_folder.mkdir()
    (node_folder / "unix_socket").write_text(str(tmp_path / "node.sock"))

    def refuse(*args):
        raise Exception("shutdown refused")

    monkeypatch.setattr(cluster_manager, "stop_server", refuse)
    monkeypatch.setattr(cluster_manager, "init_logger", lambda logfile: None)
    stop_cluster("127.0.0.1", str(tmp_path), False, None, None, keep_folder=True)
    assert f"leaving {tmp_path / 'node.sock'} for a later stop" in caplog.text
    # The folder has no server.log, so a call to kill_logged_server would log this.
    assert "No logged pid" not in caplog.text


def test_folder_without_logged_pid_warns(tmp_path, caplog):
    node_folder = tmp_path / "6379"
    node_folder.mkdir()
    (node_folder / "server.log").write_text("# Server initialized\n")
    kill_logged_server(str(node_folder))
    assert "No logged pid" in caplog.text


def test_unknown_command_line_without_ps_warns(tmp_path, caplog, monkeypatch):
    dead = subprocess.Popen(["sleep", "60"])
    dead.kill()
    dead.wait()
    node_folder = tmp_path / "6379"
    node_folder.mkdir()
    (node_folder / "server.log").write_text(f"pid={dead.pid}, just started\n")
    monkeypatch.setenv("PATH", str(tmp_path))
    kill_logged_server(str(node_folder))
    assert "not the server on port 6379" in caplog.text


if __name__ == "__main__":
    sys.exit(pytest.main([__file__, "-v"]))
