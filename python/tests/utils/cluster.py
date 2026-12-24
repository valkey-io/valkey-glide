# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

import signal
import subprocess
import sys
from pathlib import Path
from typing import List, Optional, Tuple

from glide_shared.config import NodeAddress

SCRIPT_FILE = (
    Path(__file__).parent.parent.parent.parent / "utils" / "cluster_manager.py"
)

# `cluster_manager.py start` bounds each of its steps (10s per node startup
# check, 40s for `--cluster create`, about 81s per node for the topology wait
# while the nodes answer) and, when one fails, reports which and stops its
# servers. 180s lets those bounds fire first. With the cleanup below it still
# fits in the 300s pytest-timeout (`pytest.ini`), which the session fixture's
# cluster starts share.
CLUSTER_START_TIMEOUT_SECONDS = 180
# How long cluster_manager.py gets after SIGINT to stop the servers it started.
CLUSTER_START_CLEANUP_TIMEOUT_SECONDS = 30


def _communicate_or_cleanup(p: subprocess.Popen) -> Tuple[str, str]:
    """The output of `cluster_manager.py start`. If it runs out of time, stop it
    so that it stops its servers too, and raise with what it printed."""
    try:
        return p.communicate(timeout=CLUSTER_START_TIMEOUT_SECONDS)
    except subprocess.TimeoutExpired as timeout_error:
        # On SIGINT, cluster_manager.py stops the servers it started and keeps
        # the cluster folder with its logs. SIGKILL would leave the servers running.
        p.send_signal(signal.SIGINT)
        try:
            output, err = p.communicate(timeout=CLUSTER_START_CLEANUP_TIMEOUT_SECONDS)
        except subprocess.TimeoutExpired:
            p.kill()
            output, err = p.communicate()
        # TimeoutExpired's message leaves out the output, which has LOG_FILE=<path>.
        raise Exception(
            f"Timed out after {CLUSTER_START_TIMEOUT_SECONDS}s creating a cluster. "
            f"Executed: {p}:\nstdout:\n{output}\nstderr:\n{err}"
        ) from timeout_error


class ValkeyCluster:
    def __init__(
        self,
        tls,
        cluster_mode: bool = False,
        shard_count: int = 3,
        replica_count: int = 1,
        load_module: Optional[List[str]] = None,
        addresses: Optional[List[List[str]]] = None,
        tls_auth_clients: bool = False,
        unix_socket: bool = False,
    ) -> None:
        if addresses:
            self.init_from_existing_cluster(addresses)
        else:
            self.tls = tls
            # Set before the start can fail, since `__del__` still runs then.
            self.cluster_folder = ""
            args_list = [sys.executable, str(SCRIPT_FILE)]
            if tls:
                args_list.append("--tls")
            args_list.append("start")
            if cluster_mode:
                args_list.append("--cluster-mode")
            if tls_auth_clients:
                args_list.append("--tls-auth-clients")
            if unix_socket:
                args_list.append("--unix-socket")
            if load_module:
                if len(load_module) == 0:
                    raise ValueError(
                        "Please provide the path(s) to the module(s) you want to load."
                    )
                for module in load_module:
                    args_list.extend(["--load-module", module])
            args_list.append(f"-n {shard_count}")
            args_list.append(f"-r {replica_count}")
            p = subprocess.Popen(
                args_list,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            output, err = _communicate_or_cleanup(p)
            if p.returncode != 0:
                raise Exception(
                    f"Failed to create a cluster. Executed: {p}" + ":" + f"\n{err}"
                )
            self.parse_cluster_script_start_output(output)

    def parse_cluster_script_start_output(self, output: str):
        assert "CLUSTER_FOLDER" in output and "CLUSTER_NODES" in output
        lines_output = output.splitlines()
        for line in lines_output:
            if "CLUSTER_FOLDER" in line:
                splitted_line = line.split("CLUSTER_FOLDER=")
                assert len(splitted_line) == 2
                self.cluster_folder = splitted_line[1]
            if "CLUSTER_NODES" in line:
                nodes_list = []
                splitted_line = line.split("CLUSTER_NODES=")
                assert len(splitted_line) == 2
                nodes_addresses = splitted_line[1].split(",")
                assert len(nodes_addresses) > 0
                for addr in nodes_addresses:
                    host, port = addr.split(":")
                    nodes_list.append(NodeAddress(host, int(port)))
                self.nodes_addr = nodes_list
            if "UNIX_SOCKETS" in line:
                self.unix_socket_paths = line.split("UNIX_SOCKETS=")[1].split(",")
                # The nodes don't listen on their printed ports. Keeping those ports instead of
                # the 6379 default makes a test that drops the path fail rather than reach a
                # local server.
                self.nodes_addr = [
                    NodeAddress(addr.host, addr.port, unix_socket_path=path)
                    for addr, path in zip(self.nodes_addr, self.unix_socket_paths)
                ]

    def init_from_existing_cluster(self, addresses: List[List[str]]):
        self.cluster_folder = ""
        self.nodes_addr = []
        for [host, port] in addresses:
            self.nodes_addr.append(NodeAddress(host, int(port)))

    def __del__(self):
        if self.cluster_folder:
            args_list = [sys.executable, SCRIPT_FILE]
            if self.tls:
                args_list.append("--tls")
            args_list.extend(["stop", "--cluster-folder", self.cluster_folder])
            p = subprocess.Popen(
                args_list,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            output, err = p.communicate(timeout=20)
            if p.returncode != 0:
                raise Exception(
                    f"Failed to stop a cluster {self.cluster_folder}. Executed: {p}"
                    + ":"
                    + f"\n{err}"
                )
