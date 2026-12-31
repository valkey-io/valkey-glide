#!/usr/bin/python3

# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

"""A ``--cluster create`` that outlives its limit is killed and reaped, and
its output is in the error; the reason is at the ``TimeoutExpired`` handler in
``create_cluster``.
"""

import os
import sys
import time
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent.parent.parent / "utils"))

import cluster_manager  # noqa: E402


@pytest.mark.skipif(sys.platform == "win32", reason="the fake CLI is a shell script")
def test_timed_out_create_is_killed_and_reports_its_output(tmp_path, monkeypatch):
    pid_file = tmp_path / "cli.pid"
    cli = tmp_path / "fake-cli"
    cli.write_text(
        f"#!/bin/sh\necho $$ > {pid_file}\n"
        "echo 'Waiting for the cluster to join'\nexec sleep 600\n"
    )
    cli.chmod(0o755)
    monkeypatch.setattr(cluster_manager, "get_cli_command", lambda: str(cli))
    monkeypatch.setattr(cluster_manager, "CLUSTER_CREATE_TIMEOUT_SECONDS", 1)

    start = time.monotonic()
    with pytest.raises(Exception, match="Waiting for the cluster to join"):
        cluster_manager.create_cluster(
            [cluster_manager.Server("127.0.0.1", 6379)], 1, 0, str(tmp_path), False
        )

    assert time.monotonic() - start < 30
    with pytest.raises(ProcessLookupError):
        os.kill(int(pid_file.read_text()), 0)
