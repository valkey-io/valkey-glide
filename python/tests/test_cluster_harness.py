# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

"""A failed session keeps its cluster folders, so CI uploads the server logs;
the reason is at ``keep_folders`` in ``conftest.pytest_sessionfinish``.
"""

import shutil
from pathlib import Path

import pytest

from tests.utils.cluster import ValkeyCluster


@pytest.mark.parametrize("keep_folder", [True, False])
def test_stopped_cluster_keeps_its_folder_only_when_asked(keep_folder):
    cluster = ValkeyCluster(
        tls=False, cluster_mode=False, shard_count=1, replica_count=0
    )
    folder = Path(cluster.cluster_folder)
    cluster.keep_folder = keep_folder
    del cluster
    try:
        assert folder.exists() is keep_folder
        assert bool(list(folder.glob("*/server.log"))) is keep_folder
    finally:
        shutil.rmtree(folder, ignore_errors=True)
