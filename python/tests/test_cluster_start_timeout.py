# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

"""A ``cluster_manager.py start`` that runs out of time gets SIGINT, so it can
stop its servers, and SIGKILL only if it is still running after that. A start
that fails finishes stopping its servers even when SIGINT arrives meanwhile, and
leaves a ``ValkeyCluster`` that can still be deleted."""

import subprocess
import sys
import time

import pytest

from tests.utils import cluster
from tests.utils.cluster import ValkeyCluster

# Stands in for `cluster_manager.py start`: runs `setup`, then hangs.
HANGING_START = """
import signal, sys, time
{setup}
time.sleep(60)
"""

# Runs `cluster_manager.py start` with a failing start and gets SIGINT while it
# stops its servers.
SIGINT_DURING_CLEANUP = """
import os, signal, sys
sys.path.insert(0, {utils!r})
import cluster_manager

def fail(*_):
    raise RuntimeError("start failed")

def stop(*_, **__):
    os.kill(os.getpid(), signal.SIGINT)
    print("servers stopped")

cluster_manager.create_servers = fail
cluster_manager.stop_cluster = stop
sys.argv = ["cluster_manager.py", "start", "--folder-path", {folder!r}]
cluster_manager.main()
"""


@pytest.fixture
def hanging_start(tmp_path, monkeypatch):
    monkeypatch.setattr(cluster, "CLUSTER_START_TIMEOUT_SECONDS", 1)
    monkeypatch.setattr(cluster, "CLUSTER_START_CLEANUP_TIMEOUT_SECONDS", 1)

    def use(setup: str) -> None:
        script = tmp_path / "cluster_manager.py"
        script.write_text(HANGING_START.format(setup=setup))
        monkeypatch.setattr(cluster, "SCRIPT_FILE", script)

    return use


def test_timed_out_start_cleans_up_on_sigint_and_reports_its_output(hanging_start):
    hanging_start(
        "signal.signal(signal.SIGINT, lambda *_: (print('servers stopped'), sys.exit(1)))"
    )
    with pytest.raises(Exception, match="Timed out after 1s") as error:
        ValkeyCluster(tls=False, cluster_mode=True)
    assert "servers stopped" in str(error.value)


def test_timed_out_start_that_ignores_sigint_is_killed(hanging_start):
    hanging_start("signal.signal(signal.SIGINT, signal.SIG_IGN)")
    started = time.monotonic()
    with pytest.raises(Exception, match="Timed out after 1s"):
        ValkeyCluster(tls=False, cluster_mode=True)
    # Without the kill, the fixture would wait out the script's 60s sleep.
    assert time.monotonic() - started < 30


def test_failed_start_can_still_be_deleted(hanging_start):
    hanging_start("sys.exit(1)")
    failed = ValkeyCluster.__new__(ValkeyCluster)
    with pytest.raises(Exception, match="Failed to create a cluster"):
        failed.__init__(tls=False, cluster_mode=True)
    failed.__del__()


def test_failed_start_finishes_stopping_its_servers_after_sigint(tmp_path):
    script = SIGINT_DURING_CLEANUP.format(
        utils=str(cluster.SCRIPT_FILE.parent), folder=str(tmp_path)
    )
    result = subprocess.run(
        [sys.executable, "-c", script], capture_output=True, text=True, timeout=30
    )
    assert "servers stopped" in result.stdout
