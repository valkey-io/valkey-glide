# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

"""``stop --pids`` signals only real process ids; the reason is at the pid check
in ``stop_clusters``."""

import os
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent.parent.parent / "utils"))

import cluster_manager  # noqa: E402


@pytest.mark.parametrize("pid", ["-1", "0"])
def test_stop_does_not_signal_a_pid_that_names_a_group(tmp_path, monkeypatch, pid):
    signalled = []
    monkeypatch.setattr(os, "kill", lambda pid, sig: signalled.append(pid))
    cluster_manager.stop_clusters(
        "127.0.0.1", str(tmp_path), "none", None, False, "", None, False, pid
    )
    assert signalled == []
