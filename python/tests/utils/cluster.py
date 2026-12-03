# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

import signal
import subprocess
import sys
from pathlib import Path
from typing import List, Optional

from glide_shared.config import NodeAddress

SCRIPT_FILE = (
    Path(__file__).parent.parent.parent.parent / "utils" / "cluster_manager.py"
)

# `cluster_manager.py start` runs several steps that each have their own bound
# (node startup checks, `--cluster create`, topology waits). On a loaded CI runner
# they can add up to more than the former 80s limit, so allow 240s.
CLUSTER_START_TIMEOUT_SECONDS = 240
# Time given to cluster_manager.py to stop the nodes it started after SIGINT.
CLUSTER_START_CLEANUP_TIMEOUT_SECONDS = 60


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
            try:
                output, err = p.communicate(timeout=CLUSTER_START_TIMEOUT_SECONDS)
            except subprocess.TimeoutExpired as timeout_error:
                # SIGINT makes cluster_manager.py run its failure cleanup
                # (stop_cluster), which stops the daemonized servers and removes
                # the cluster folder. SIGKILL would skip it and leave them behind.
                p.send_signal(signal.SIGINT)
                try:
                    output, err = p.communicate(
                        timeout=CLUSTER_START_CLEANUP_TIMEOUT_SECONDS
                    )
                except subprocess.TimeoutExpired:
                    p.kill()
                    output, err = p.communicate()
                # TimeoutExpired's message omits the output, so include it here
                # (the script prints LOG_FILE=<path>).
                raise Exception(
                    f"Timed out after {CLUSTER_START_TIMEOUT_SECONDS}s creating a "
                    f"cluster. Executed: {p}:\nstdout:\n{output}\nstderr:\n{err}"
                ) from timeout_error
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
