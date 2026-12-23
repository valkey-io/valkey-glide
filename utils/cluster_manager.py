#!/usr/bin/python3

# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

import argparse
import ipaddress
try:
    import fcntl  # POSIX only — not available on Windows
except ImportError:
    fcntl = None  # type: ignore[assignment]  # Windows — flock is skipped, see issue #7066
import json
import logging
import os
import random
import re
import signal
import socket
import string
import subprocess
import sys
import time
from datetime import datetime, timezone
from enum import Enum
from functools import cached_property
from pathlib import Path
from typing import List, Optional, Set, Tuple

LOG_LEVELS = {
    "critical": logging.CRITICAL,
    "error": logging.ERROR,
    "warn": logging.WARNING,
    "warning": logging.WARNING,
    "info": logging.INFO,
    "debug": logging.DEBUG,
}

UTILS_DIR = os.path.dirname(os.path.abspath(__file__))

# Use /tmp/clusters for Windows WSL, otherwise use the default path
def _get_clusters_folder():
    if os.getenv("CLUSTERS_FOLDER"):
        return os.getenv("CLUSTERS_FOLDER")

    # Check if running on Windows WSL
    try:
        with open("/proc/version", "r") as f:
            if "microsoft" in f.read().lower():
                return "/tmp/clusters"
    except (FileNotFoundError, PermissionError):
        pass

    return os.path.join(UTILS_DIR, "clusters")

# TLS and mTLS certificates.
CLUSTERS_FOLDER = _get_clusters_folder()
TLS_FOLDER = os.path.join(UTILS_DIR, "tls_crts")

CA_CERTIFICATE_PATH = f"{TLS_FOLDER}/ca.crt"
CA_KEY_PATH = f"{TLS_FOLDER}/ca.key"
CA_SERIAL_PATH = f"{TLS_FOLDER}/ca.txt"
OPENSSL_CONFIG_PATH = f"{TLS_FOLDER}/openssl.cnf"
SERVER_CERTIFICATE_PATH = f"{TLS_FOLDER}/server.crt"
SERVER_CSR_PATH = f"{TLS_FOLDER}/server.csr"
SERVER_KEY_PATH = f"{TLS_FOLDER}/server.key"

# Timeout for calls to `openssl`.
OPENSSL_TIMEOUT_SECONDS = 30

# Allowed hostname for TLS certificate.
HOSTNAME_TLS: str = "valkey.glide.test.tls.com"

# Default hosts (loopback addresses for IPv4 and IPv6)
DEFAULT_HOST_IPV4: str = "127.0.0.1"
DEFAULT_HOST_IPV6: str = "::1"

# The `openssl` configuration for generating certificates. Defined after the
# host constants above because it interpolates them.
OPENSSL_CONFIG_CONTENTS = f"""\
keyUsage = digitalSignature, keyEncipherment
subjectAltName = IP:{DEFAULT_HOST_IPV4}, IP:{DEFAULT_HOST_IPV6}, DNS:localhost, DNS:{HOSTNAME_TLS}
"""

# Matches a cluster node ID in a CLUSTER SLOTS response.
# A Valkey/Redis node ID is composed of 40 lowercase hex characters.
CLUSTER_SLOTS_NODE_ID_REGEX = re.compile(r"^[0-9a-f]{40}$", re.MULTILINE)


def get_command(commands: List[str]) -> str:
    for command in commands:
        try:
            result = subprocess.run(
                ["which", command],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            if result.returncode == 0:
                return command
        except Exception as e:
            logging.error(f"Error checking {command}: {e}")
    raise Exception(f"Neither {' nor '.join(commands)} found in the system.")


# Global variables for caching server commands (set lazily)
_SERVER_COMMAND = None
_CLI_COMMAND = None


def get_server_command() -> str:
    """Get server command, checking valkey-server first, then redis-server"""
    global _SERVER_COMMAND
    if _SERVER_COMMAND is None:
        _SERVER_COMMAND = get_command(["valkey-server", "redis-server"])
    return _SERVER_COMMAND


def get_cli_command() -> str:
    """Get CLI command, checking valkey-cli first, then redis-cli"""
    global _CLI_COMMAND
    if _CLI_COMMAND is None:
        _CLI_COMMAND = get_command(["valkey-cli", "redis-cli"])
    return _CLI_COMMAND


def init_logger(logfile: str):
    print(f"LOG_FILE={logfile}")
    root_logger = logging.getLogger()
    handler = logging.FileHandler(logfile, "w", "utf-8")
    root_logger.addHandler(handler)


def _verify_tls_certs() -> bool:
    """Whether a complete, valid TLS certificate set exists."""
    for cert in [CA_CERTIFICATE_PATH, SERVER_CERTIFICATE_PATH, SERVER_KEY_PATH]:
        if not os.path.exists(cert):
            return False

    # Verify the server certificate parses, was signed by
    # the CA certificate, and is within its validity dates.
    verify_certs = _run_openssl(
        ["verify", "-CAfile", CA_CERTIFICATE_PATH, SERVER_CERTIFICATE_PATH],
        raise_on_error=False,
    )
    if verify_certs.returncode != 0:
        return False

    # Verify the server key parses.
    key_public_key = _run_openssl(
        ["pkey", "-in", SERVER_KEY_PATH, "-pubout"], raise_on_error=False
    )
    if key_public_key.returncode != 0:
        return False

    # Verify that the server key matches the server certificate.
    cert_public_key = _run_openssl(
        ["x509", "-in", SERVER_CERTIFICATE_PATH, "-noout", "-pubkey"],
        raise_on_error=False,
    )
    if (
        cert_public_key.returncode != 0
        or cert_public_key.stdout != key_public_key.stdout
    ):
        return False

    return True


def _run_openssl(
    args: List[str], raise_on_error: bool = True
) -> subprocess.CompletedProcess[str]:
    """
    Runs `openssl <args>` and returns the completed process.
    If `raise_on_error` is true, raises an exception on nonzero exit.
    """
    result = subprocess.run(
        ["openssl", *args],
        capture_output=True,
        text=True,
        timeout=OPENSSL_TIMEOUT_SECONDS,
    )

    if raise_on_error and result.returncode != 0:
        raise Exception(f"openssl {' '.join(args)} failed:\n{result.stderr}")

    return result


def generate_tls_certs():
    """Generate the shared TLS certificates if needed."""
    Path(TLS_FOLDER).mkdir(exist_ok=True)

    # Blocks until any concurrent process releases the lock.
    with open(f"{TLS_FOLDER}/.certs-lock", "w") as lock:
        if fcntl is not None:
            fcntl.flock(lock, fcntl.LOCK_EX)
        # TODO(#7066): add Windows-compatible file locking for concurrent TLS cert generation
        #              (e.g. msvcrt.locking or a cross-platform library like `filelock`)
        #              https://github.com/valkey-io/valkey-glide/issues/7066

        if _verify_tls_certs():
            return

        # Based on shell script in valkey's server tests
        # https://github.com/valkey-io/valkey/blob/0d2ba9b94d28d4022ea475a2b83157830982c941/utils/gen-test-certs.sh
        logging.debug("## Generating TLS certificates")
        tic = time.perf_counter()

        with open(OPENSSL_CONFIG_PATH, "w") as f:
            f.write(OPENSSL_CONFIG_CONTENTS)

        # Build CA and server keys.
        _run_openssl(["genrsa", "-out", CA_KEY_PATH, "2048"])
        _run_openssl(["genrsa", "-out", SERVER_KEY_PATH, "2048"])

        # Build CA certificate.
        _run_openssl(
            [
                "req",
                "-x509",
                "-new",
                "-nodes",
                "-sha256",
                "-key",
                CA_KEY_PATH,
                "-days",
                "3650",
                "-subj",
                "/O=Valkey GLIDE Test/CN=Certificate Authority",
                "-out",
                CA_CERTIFICATE_PATH,
            ]
        )

        # Build server certificate signing request (CSR).
        _run_openssl(
            [
                "req",
                "-new",
                "-sha256",
                "-subj",
                "/O=Valkey GLIDE Test/CN=Generic-cert",
                "-key",
                SERVER_KEY_PATH,
                "-out",
                SERVER_CSR_PATH,
            ]
        )

        # Sign the CSR with the CA to produce the server certificate.
        _run_openssl(
            [
                "x509",
                "-req",
                "-sha256",
                "-in",
                SERVER_CSR_PATH,
                "-CA",
                CA_CERTIFICATE_PATH,
                "-CAkey",
                CA_KEY_PATH,
                "-CAserial",
                CA_SERIAL_PATH,
                "-CAcreateserial",
                "-days",
                "3650",
                "-extfile",
                OPENSSL_CONFIG_PATH,
                "-out",
                SERVER_CERTIFICATE_PATH,
            ]
        )

        toc = time.perf_counter()
        logging.debug(f"generate_tls_certs() Elapsed time: {toc - tic:0.4f}")
        logging.debug(f"TLS files= {SERVER_CERTIFICATE_PATH}, {SERVER_KEY_PATH}, {CA_CERTIFICATE_PATH}")


def get_cli_option_args(
    cluster_folder: str, use_tls: bool, auth: Optional[str] = None,
    tls_cert_file: Optional[str] = None,
    tls_key_file: Optional[str] = None,
    tls_ca_cert_file: Optional[str] = None,
) -> List[str]:
    args = (
        [
            "--tls",
            "--cert",
            tls_cert_file or SERVER_CERTIFICATE_PATH,
            "--key",
            tls_key_file or SERVER_KEY_PATH,
            "--cacert",
            tls_ca_cert_file or CA_CERTIFICATE_PATH,
        ]
        if use_tls
        else []
    )
    if auth:
        args.extend(["-a", auth])
    return args


def get_random_string(length):
    letters = string.ascii_letters + string.digits
    result_str = "".join(random.choice(letters) for i in range(length))
    return result_str


class NodeCheck(Enum):
    READY = "ready"
    PORT_TAKEN = "port taken"
    NO_VERDICT = "no verdict"


class Server:
    def __init__(self, host: str, port: int) -> None:
        self.host = host
        self.port = port
        self.pid = -1
        self.is_primary = True

    def __str__(self) -> str:
        return f"{self.host}:{self.port}"

    def process_id(self) -> int:
        return self.pid

    def set_process_id(self, pid: int):
        self.pid = pid

    def to_dictionary(self) -> dict:
        return {
            "host": self.host,
            "port": self.port,
            "pid": self.pid,
            "is_primary": self.is_primary,
        }

    def set_primary(self, is_primary: bool):
        self.is_primary = is_primary

    @cached_property
    def is_dns_name(self) -> bool:
        """Whether the server's host is a DNS name rather than an IP address."""
        try:
            ipaddress.ip_address(self.host)
            return False
        except ValueError:
            return True

    @cached_property
    def bind_addresses(self) -> List[str]:
        """The IP addresses to pass for the server to `--bind`."""
        # Loopback hosts bind to both the IPv4 and IPv6 loopback addresses.
        if self.host in (DEFAULT_HOST_IPV4, DEFAULT_HOST_IPV6, "localhost"):
            return [DEFAULT_HOST_IPV4, DEFAULT_HOST_IPV6]

        # Any other host binds to its IP addresses plus the IPv4 loopback, so that
        # local and remote clients can connect. Remove duplicates because binding
        # the same address twice makes the server fail with "Address already in use".
        return list(dict.fromkeys(self._ip_addresses + [DEFAULT_HOST_IPV4]))

    @cached_property
    def cluster_create_address(self) -> str:
        """The IP address to pass for the server to `--cluster create`."""
        # Send the resolved IP address instead of the host name:
        # `CLUSTER MEET` only accepts IP addresses, and `redis-cli`
        # before Redis 7.0 did not resolve host names.
        return self._ip_addresses[0]

    @cached_property
    def _ip_addresses(self) -> List[str]:
        """The server's IP addresses."""
        if not self.is_dns_name:
            return [self.host]

        try:
            addr_infos = socket.getaddrinfo(self.host, None, proto=socket.IPPROTO_TCP)
        except socket.gaierror as e:
            raise ValueError(f"Could not resolve host {self.host}: {e}") from e

        return list(dict.fromkeys(str(addr_info[4][0]) for addr_info in addr_infos))


def print_servers_json(servers: List[Server]):
    """
    Print the list of servers to the stdout as JSON array
    """
    arr = []
    for server in servers:
        arr.append(server.to_dictionary())

    print("SERVERS_JSON={}".format(json.dumps(arr)))


# valkey's default cluster-port is the client port plus this offset.
CLUSTER_BUS_PORT_OFFSET = 10000


def listening_ports(port: int, cluster_mode: bool) -> List[int]:
    """Every port a node started with `--port port` binds."""
    if cluster_mode:
        return [port, port + CLUSTER_BUS_PORT_OFFSET]
    return [port]


def is_port_free(port: int) -> bool:
    """Whether a plain bind of `port` succeeds on both loopback addresses."""
    for family, host in (
        (socket.AF_INET, DEFAULT_HOST_IPV4),
        (socket.AF_INET6, DEFAULT_HOST_IPV6),
    ):
        sock = None
        try:
            sock = socket.socket(family, socket.SOCK_STREAM)
            if family == socket.AF_INET6:
                sock.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
            sock.bind((host, port))
        except OSError as e:
            logging.warning(f"next_free_port error for port {port}: {e}")
            return False
        finally:
            if sock is not None:
                sock.close()
    return True


# The ports `next_free_port` has handed out in this process. They are never
# given back, which is fine for a process that starts one cluster.
_handed_out_ports: Set[int] = set()


def next_free_port(
    min_port: int = 6379,
    max_port: int = 55535,
    timeout: float = 60,
    *,
    cluster_mode: bool,
) -> int:
    """A random client port in [min_port, max_port] whose `listening_ports`
    are all free and not handed out before by this process, or raise once
    `timeout` seconds pass without one."""
    tic = time.perf_counter()

    timeout_start = time.time()
    while time.time() < timeout_start + timeout:
        port = random.randint(min_port, max_port)
        candidates = listening_ports(port, cluster_mode)
        # A node that has not bound its ports yet still looks free to the
        # probe. Two nodes of one cluster on one port share a node folder and
        # log: the second exits on the first's locked nodes.conf, both pass the
        # startup check on the first's "Ready" line, and `--cluster create`
        # gets the same node twice, leaving the cluster one node short.
        #
        # A collision on a port the probe skipped surfaces only as the node
        # exiting with "Address already in use". Without SO_REUSEADDR the probe
        # also rejects server-side TIME_WAIT the server could bind over; that
        # costs one retry.
        if _handed_out_ports.isdisjoint(candidates) and all(
            is_port_free(p) for p in candidates
        ):
            _handed_out_ports.update(candidates)
            toc = time.perf_counter()
            logging.debug(f"next_free_port() is {port} Elapsed time: {toc - tic:0.4f}")
            return port
        # Sleep so we won't spam the system with sockets
        time.sleep(random.randint(0, 9) / 10000 + 0.01)

    logging.error("Timeout Expired: No free port found")
    raise Exception("Timeout Expired: No free port found")


def create_cluster_folder(path: str, prefix: str) -> str:
    """Create the cluster's main folder

    Args:
        path (str): the path to create the folder in
        prefix (str): a prefix for the cluster folder name

    Returns:
        str: The full path of the cluster folder
    """
    time = datetime.now(timezone.utc)
    time_str = time.strftime("%Y-%m-%dT%H-%M-%SZ")
    cluster_folder = f"{path}/{prefix}-{time_str}-{get_random_string(6)}"
    logging.debug(f"## Creating cluster folder in {cluster_folder}")
    Path(cluster_folder).mkdir(exist_ok=True)
    return cluster_folder


def unix_socket_path(cluster_folder: str, port: int) -> str:
    # Socket paths are limited to 104-108 bytes and CI cluster folders are deep, so use /tmp.
    # The folder's random suffix and the port keep the path unique.
    cluster_id = os.path.basename(os.path.abspath(cluster_folder))[-6:]
    return f"/tmp/glide-{cluster_id}-{port}.sock"


def node_unix_socket(cluster_folder: str, port: int) -> Optional[str]:
    """The Unix socket a node was started with, recorded in its folder so `stop` can find it."""
    record = Path(cluster_folder, str(port), "unix_socket")
    return record.read_text().strip() if record.exists() else None


def cli_target_args(server: Server, cluster_folder: str) -> List[str]:
    # Use the socket whenever the node has one: it doesn't listen on its port, and another
    # server may have taken that port.
    socket_path = node_unix_socket(cluster_folder, server.port)
    if socket_path:
        return ["-s", socket_path]
    return ["-h", server.host, "-p", str(server.port)]


def start_server(
    host: str,
    port: Optional[int],
    cluster_folder: str,
    tls: bool,
    tls_args: List[str],
    cluster_mode: bool,
    load_module: Optional[List[str]] = None,
    cluster_node_timeout: Optional[int] = None,
    unix_socket: bool = False,
) -> Tuple[Server, str]:
    port = port if port else next_free_port(cluster_mode=cluster_mode)
    logging.debug(f"Creating server {host}:{port}")

    # Create sub-folder for each node
    node_folder = f"{cluster_folder}/{port}"
    Path(node_folder).mkdir(exist_ok=True)

    def get_server_version(server_name):
        result = subprocess.run(
            [server_name, "--version"], capture_output=True, text=True
        )
        version_output = result.stdout
        version_match = re.search(
            r"server v=(\d+\.\d+\.\d+)", version_output, re.IGNORECASE
        )
        if version_match:
            return tuple(map(int, version_match.group(1).split(".")))
        raise Exception("Unable to determine server version.")

    server_name = get_server_command()
    server_version = get_server_version(server_name)
    logfile = f"{node_folder}/redis.log"

    # Define command arguments
    logfile = f"{node_folder}/server.log"
    cmd_args = [
        get_server_command(),
        f"{'--tls-port' if tls else '--port'}",
        str(0 if unix_socket else port),
        "--cluster-enabled",
        f"{'yes' if cluster_mode else 'no'}",
        "--dir",
        node_folder,
        "--daemonize",
        "yes",
        "--logfile",
        logfile,
        "--protected-mode",
        "no",
        "--appendonly",
        "no",
        "--save",
        "",
        # Start a replica's full sync as soon as it asks. The default 5s delay
        # batches replicas to save forks on large datasets; test clusters have
        # one replica per shard and an empty dataset, so the delay is pure wait.
        "--repl-diskless-sync-delay",
        "0",
    ]

    server = Server(host, port)
    cmd_args.extend(["--bind", *server.bind_addresses])

    if cluster_mode:
        if cluster_node_timeout is not None:
            cmd_args.extend(["--cluster-node-timeout", str(cluster_node_timeout)])

        # Enable cluster-announce-hostname if host is a DNS hostname so that
        # cluster topology reports hostnames instead of IP addresses (Redis 7.0+).
        if server_version >= (7, 0, 0) and server.is_dns_name:
            cmd_args.extend(["--cluster-announce-hostname", host])

        # Enable multi-database support (Valkey 9.0+).
        if server_version >= (9, 0, 0):
            cmd_args.extend(["--cluster-databases", "16"])

    if server_version >= (7, 0, 0):
        cmd_args.extend(["--enable-debug-command", "yes"])

    if load_module:
        if len(load_module) == 0:
            raise ValueError(
                "Please provide the path(s) to the module(s) you want to load."
            )
        for module_path in load_module:
            cmd_args.extend(["--loadmodule", module_path])
    if unix_socket:
        socket_path = unix_socket_path(cluster_folder, port)
        Path(node_folder, "unix_socket").write_text(socket_path)
        cmd_args.extend(["--unixsocket", socket_path, "--unixsocketperm", "700"])
    cmd_args += tls_args
    p = subprocess.Popen(
        cmd_args,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    output, err = p.communicate(timeout=2)
    if p.returncode != 0:
        raise Exception(
            f"Failed to execute command: {str(p.args)}\n Return code: {p.returncode}\n Error: {err}"
        )

    # Read the process ID from the log file
    # Note that `p.pid` is not good here since we daemonize the process
    process_id = wait_for_regex_in_log(
        logfile, r"version=(.*?)pid=([\d]+), just started", 2
    )
    if process_id:
        server.set_process_id(int(process_id))

    return server, node_folder


def create_servers(
    host: str,
    shard_count: int,
    replica_count: int,
    ports: Optional[List[int]],
    cluster_folder: str,
    tls: bool,
    cluster_mode: bool,
    load_module: Optional[List[str]] = None,
    json_output: bool = False,
    tls_cert_file: Optional[str] = None,
    tls_key_file: Optional[str] = None,
    tls_ca_cert_file: Optional[str] = None,
    tls_auth_clients: bool = False,
    cluster_node_timeout: Optional[int] = None,
    unix_socket: bool = False,
) -> List[Server]:
    tic = time.perf_counter()
    logging.debug("## Creating servers")
    ready_servers: List[Server] = []
    nodes_count = shard_count * (1 + replica_count)
    tls_args = []

    if tls is True:
        custom_tls_files = (tls_cert_file, tls_key_file, tls_ca_cert_file)

        # Generate default TLS files if not provided.
        if not any(custom_tls_files):
            generate_tls_certs()

        # Otherwise, verify that all of the TLS files are provided.
        # We do not support mixing custom and default TLS files.
        elif not all(custom_tls_files):
            raise ValueError("TLS certificate, key, and CA certificate must be provided together")

        cert_file = tls_cert_file or SERVER_CERTIFICATE_PATH
        key_file = tls_key_file or SERVER_KEY_PATH
        ca_file = tls_ca_cert_file or CA_CERTIFICATE_PATH

        tls_args = [
            "--tls-cluster",
            "yes",
            "--tls-cert-file",
            cert_file,
            "--tls-key-file",
            key_file,
            "--tls-ca-cert-file",
            ca_file,
            # When true, the server requires a client certificate on every TLS connection.
            "--tls-auth-clients",
            "yes" if tls_auth_clients else "no",
            "--port",
            "0",
        ]
        if replica_count > 0:
            tls_args.append("--tls-replication")
            tls_args.append("yes")
    servers_to_check = set()
    # Start all servers
    for i in range(nodes_count):
        port = ports[i] if ports else None
        servers_to_check.add(
            start_server(
                host,
                port,
                cluster_folder,
                tls,
                tls_args,
                cluster_mode,
                load_module,
                cluster_node_timeout,
                unix_socket,
            )
        )
    # Check all servers
    replacements_left = nodes_count
    while len(servers_to_check) > 0:
        server, node_folder = servers_to_check.pop()
        logging.debug(f"Checking server {server.host}:{server.port}")
        verdict = check_node_startup(server, f"{node_folder}/server.log")
        # Only a node that reported Ready goes to --cluster create: a PING answer
        # from the port does not prove it is this node's.
        if verdict is not NodeCheck.READY:
            if verdict is NodeCheck.NO_VERDICT:
                # Still running, and would keep going with its data directory
                # deleted underneath it.
                if server.process_id() > 0:
                    try:
                        os.kill(server.process_id(), signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                else:
                    logging.warning(
                        f"Server {server} never logged its pid; keeping {node_folder} for cleanup"
                    )
                failure = "it never reported Ready"
            else:
                failure = "address already in use"
                # The node folder is removed below; this is the only record of
                # which address (client or cluster bus port, v4 or v6) collided.
                for line in bind_failures(f"{node_folder}/server.log"):
                    logging.warning(f"Server {server}: {line}")
            # A failure a new port cannot fix (a bad --load-module path, a config
            # the engine rejects) would otherwise be replaced forever, with the
            # log that explains it deleted on every round.
            if (
                ports is not None
                or replacements_left == 0
                or (verdict is NodeCheck.NO_VERDICT and server.process_id() <= 0)
            ):
                if verdict is NodeCheck.PORT_TAKEN:
                    # The port belongs to another server now, and the failure
                    # cleanup sends SHUTDOWN to every port it finds a node folder for.
                    remove_folder(node_folder)
                    detail = ""
                else:
                    detail = f".\nSee {node_folder}/server.log for more information"
                raise Exception(
                    f"Couldn't start server on {server.host}:{server.port}, {failure}{detail}"
                )
            replacements_left -= 1
            socket_path = node_unix_socket(cluster_folder, server.port)
            if socket_path:
                Path(socket_path).unlink(missing_ok=True)
            remove_folder(node_folder)
            servers_to_check.add(
                start_server(
                    server.host,
                    None,
                    cluster_folder,
                    tls,
                    tls_args,
                    cluster_mode,
                    load_module,
                    cluster_node_timeout,
                    unix_socket,
                )
            )
            continue
        if not wait_for_server(server, cluster_folder, tls, 10, tls_cert_file, tls_key_file, tls_ca_cert_file):
            raise Exception(
                f"Waiting for server {server.host}:{server.port} to start exceeded timeout.\n"
                f"See {node_folder}/server.log for more information"
            )
        ready_servers.append(server)
    logging.debug("All servers are up!")
    toc = time.perf_counter()
    logging.debug(f"create_servers() Elapsed time: {toc - tic:0.4f}")
    return ready_servers


def create_cluster(
    servers: List[Server],
    shard_count: int,
    replica_count: int,
    cluster_folder: str,
    use_tls: bool,
    tls_cert_file: Optional[str] = None,
    tls_key_file: Optional[str] = None,
    tls_ca_cert_file: Optional[str] = None,
):
    endpoints = [f"{server.cluster_create_address}:{server.port}" for server in servers]

    tic = time.perf_counter()
    logging.debug("## Starting cluster creation...")

    p = subprocess.Popen(
        [
            get_cli_command(),
            *get_cli_option_args(cluster_folder, use_tls, None, tls_cert_file, tls_key_file, tls_ca_cert_file),
            "--cluster",
            "create",
            *endpoints,
            "--cluster-replicas",
            str(replica_count),
            "--cluster-yes",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    output, err = p.communicate(timeout=40)
    if err or "[OK] All 16384 slots covered." not in output:
        raise Exception(f"Failed to create cluster: {err if err else output}")

    wait_for_a_message_in_logs(cluster_folder, "Cluster state changed: ok")
    wait_for_all_topology_views(servers, cluster_folder, use_tls, tls_cert_file, tls_key_file, tls_ca_cert_file)
    print_servers_json(servers)

    logging.debug("The cluster was successfully created!")
    toc = time.perf_counter()
    logging.debug(f"create_cluster {cluster_folder} Elapsed time: {toc - tic:0.4f}")


def create_standalone_replication(
    servers: List[Server],
    cluster_folder: str,
    use_tls: bool,
):
    # Sets up replication among servers, making them replicas of the primary server.
    tic = time.perf_counter()
    primary_server = servers[0]

    logging.debug("## Starting replication setup...")

    for i, server in enumerate(servers):
        if i == 0:
            continue  # Skip the primary server
        replica_of_command = [
            get_cli_command(),
            *get_cli_option_args(cluster_folder, use_tls),
            "-h",
            str(server.host),
            "-p",
            str(server.port),
            "REPLICAOF",
            str(primary_server.host),
            str(primary_server.port),
        ]
        p = subprocess.Popen(
            replica_of_command,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        output, err = p.communicate(timeout=20)
        if err or "OK" not in output:
            raise Exception(
                f"Failed to set up replication for server {server}: {err if err else output}"
            )
    servers_ports = [str(server.port) for server in servers]
    wait_for_a_message_in_logs(
        cluster_folder,
        "sync: Finished with success",
        servers_ports[1:],
    )
    logging.debug(
        f"{len(servers) - 1} nodes successfully became replicas of the primary {primary_server}!"
    )

    toc = time.perf_counter()
    logging.debug(f"create_replication Elapsed time: {toc - tic:0.4f}")


def wait_for_a_message_in_logs(
    cluster_folder: str,
    message: str,
    server_ports: Optional[List[str]] = None,
):
    for dir in Path(cluster_folder).rglob("*"):
        if not dir.is_dir():
            continue
        log_file = f"{dir}/server.log"

        if server_ports and os.path.basename(os.path.normpath(dir)) not in server_ports:
            continue
        if not wait_for_message(log_file, message, 10):
            raise Exception(
                f"During the timeout duration, the server logs associated with port {dir} did not contain the message:{message}."
                f"See {dir}/server.log for more information"
            )


def redis_cli_run_command(cmd_args: List[str]) -> Optional[str]:
    try:
        p = subprocess.Popen(
            cmd_args,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        output, err = p.communicate(timeout=5)
        if err:
            raise Exception(
                f"Failed to execute command: {str(p.args)}\n Return code: {p.returncode}\n Error: {err}"
            )
        return output
    except subprocess.TimeoutExpired:
        return None


def wait_for_all_topology_views(
    servers: List[Server],
    cluster_folder: str,
    use_tls: bool,
    tls_cert_file: Optional[str] = None,
    tls_key_file: Optional[str] = None,
    tls_ca_cert_file: Optional[str] = None,
):
    """
    Wait for each of the nodes to have a topology view that contains all nodes.
    Only when a replica finished syncing and loading, it will be included in the CLUSTER SLOTS output.
    """
    for server in servers:

        # [1] Wait for server to be ready
        # -------------------------------

        # Server is ready when CLUSTER SLOTS returns
        # node IDs for the expected number of nodes.
        cli_args = [
            get_cli_command(),
            "-h",
            server.host,
            "-p",
            str(server.port),
            *get_cli_option_args(cluster_folder, use_tls, None, tls_cert_file, tls_key_file, tls_ca_cert_file),
        ]
        cluster_slots_cmd_args = [*cli_args, "cluster", "slots"]
        cluster_nodes_cmd_args = [*cli_args, "cluster", "nodes"]

        logging.debug(f"Executing: {cluster_slots_cmd_args}")

        for _ in range(81):
            cluster_slots_output = redis_cli_run_command(cluster_slots_cmd_args)
            if cluster_slots_output is not None and (
                len(set(CLUSTER_SLOTS_NODE_ID_REGEX.findall(cluster_slots_output))) == len(servers)
            ):
                break
            time.sleep(1)
        else:
            try:
                cluster_nodes_output = redis_cli_run_command(cluster_nodes_cmd_args)
            except Exception as e:
                cluster_nodes_output = str(e)
            raise Exception(
                f"Timeout exceeded trying to wait for server {server} to know all hosts.\n"
                f"Expected {len(servers)} nodes: {', '.join(str(s) for s in servers)}\n"
                f"Current CLUSTER SLOTS output:\n{cluster_slots_output}\n"
                f"Current CLUSTER NODES output:\n{cluster_nodes_output}"
            )

        # [2] Determine if server is primary
        # ----------------------------------

        # Server is a primary when CLUSTER NODES returns
        # a line with both "myself" and "master" flags.
        cluster_nodes_output = redis_cli_run_command(cluster_nodes_cmd_args)
        if cluster_nodes_output is None:
            raise Exception(f"Timed out getting CLUSTER NODES from server {server}")

        # Each line is `<id> <ip:port@cport> <flags> ...`.
        # Flags is a comma-separated list (e.g. `myself,master` or `slave`).
        is_primary = False
        for line in cluster_nodes_output.splitlines():
            fields = line.split(" ")
            if len(fields) < 3:
                continue
            flags = set(fields[2].split(","))
            if {"myself", "master"} <= flags:
                is_primary = True
                break
        server.set_primary(is_primary)

        logging.debug(f"Server {server} is ready!")


def wait_for_server(
    server: Server,
    cluster_folder: str,
    use_tls: bool,
    timeout: int = 10,
    tls_cert_file: Optional[str] = None,
    tls_key_file: Optional[str] = None,
    tls_ca_cert_file: Optional[str] = None,
):
    logging.debug(f"Waiting for server: {server}")
    timeout_start = time.time()
    while time.time() < timeout_start + timeout:
        p = subprocess.Popen(
            [
                get_cli_command(),
                *cli_target_args(server, cluster_folder),
                *get_cli_option_args(cluster_folder, use_tls, None, tls_cert_file, tls_key_file, tls_ca_cert_file),
                "PING",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            output, err = p.communicate(timeout=1)
            if output.strip() == "PONG":
                logging.debug(f"Server {server} is up!")
                return True
            if p.returncode != 0:
                logging.debug(
                    f"Got error while waiting for server. Executed command: {str(p.args)}\n "
                    f"Return code: {p.returncode}\n Error: {err}"
                )
        except subprocess.TimeoutExpired:
            pass
        time.sleep(0.1)
    return False


def wait_for_message(
    log_file: str,
    message: str,
    timeout: int = 5,
):
    logging.debug(f"checking state changed in {log_file}")
    timeout_start = time.time()
    while time.time() < timeout_start + timeout:
        with open(log_file, "r") as f:
            server_log = f.read()
            if message in server_log:
                return True
            else:
                time.sleep(0.1)
                continue
    logging.warn(f"Timeout exceeded trying to check if {log_file} contains {message}")
    return False


def wait_for_regex_in_log(
    logfile: str,
    pattern: str,
    group: int,
    timeout: int = 5,
) -> Optional[str]:
    """Read the log file and search for a regular expression 'pattern'. If match is found
    return the regex group identified by 'group'"""

    logging.debug(f"searching regex pattern: '{pattern}' in file: '{logfile}'")
    timeout_start = time.time()

    while time.time() < timeout_start + timeout:
        with open(logfile, "r") as f:
            content = f.read()
            lines = content.splitlines(keepends=False)
            for line in lines:
                result = re.search(pattern, line)
                if result:
                    return result.group(group)

            else:
                time.sleep(0.1)
                continue
    return None


def check_node_startup(
    server: Server,
    log_file: str,
    timeout: float = 10,
) -> NodeCheck:
    logging.debug(f"reading startup log of {server}")
    timeout_start = time.time()
    address_in_use_errors = [
        "Address already in use",
        "Address in use",
        "address in use",
    ]
    while time.time() < timeout_start + timeout:
        if not os.path.exists(log_file):
            time.sleep(0.1)
            continue

        with open(log_file, "r") as f:
            server_log = f.read()
            # Check for known error message variants because different C libraries
            if any(error_msg in server_log for error_msg in address_in_use_errors):
                logging.debug(f"Address is already bind for server {server}")
                return NodeCheck.PORT_TAKEN
            # Redis 6.2 and 7.0 with only a Unix socket log "ready to accept connections at <path>".
            elif "Ready" in server_log or "ready to accept connections" in server_log:
                logging.debug(f"Address is free for server {server}!")
                return NodeCheck.READY
            else:
                time.sleep(0.1)
                continue
    logging.warning(
        f"Server {server} reported neither Ready nor a bind error within {timeout}s"
    )
    return NodeCheck.NO_VERDICT


def bind_failures(log_file: str) -> List[str]:
    """The server's own report of each address it could not bind."""
    with open(log_file, "r") as f:
        return [line.rstrip("\n") for line in f if "listening socket" in line]


def dir_path(path: str):
    try:
        # Try to create the path folder if it isn't exist
        Path(path).mkdir(exist_ok=True)
    except Exception:
        pass
    if os.path.isdir(path):
        return path
    else:
        raise NotADirectoryError(path)


def stop_server(server: Server, cluster_folder: str, use_tls: bool, auth: str):
    logging.debug(f"Stopping server {server}")
    try:
        ping = subprocess.run(
            [get_cli_command(), *cli_target_args(server, cluster_folder),
             *get_cli_option_args(cluster_folder, use_tls, auth), "PING"],
            capture_output=True, text=True, timeout=2,
        )
        if ping.returncode != 0:
            # A node is down only if it refuses connections or its socket is gone. On any other
            # failure it may still run, so stop_cluster treats it as a node it could not stop.
            down_errors = ("Connection refused", "No such file or directory")
            if not any(e in ping.stderr for e in down_errors):
                err_msg = f"Could not tell if {server} is down: {ping.stderr.strip()}"
                logging.error(err_msg)
                raise Exception(err_msg)
            logging.info(f"Server {server} is already down, skipping shutdown")
            return
    except subprocess.TimeoutExpired:
        logging.debug(f"Ping to {server} timed out, attempting shutdown anyway")
    cmd_args = [
        get_cli_command(),
        *cli_target_args(server, cluster_folder),
        *get_cli_option_args(cluster_folder, use_tls, auth),
        "shutdown",
        "nosave",
    ]
    logging.debug(f"Executing: {cmd_args}")
    retries = 3
    raise_err = None
    while retries >= 0:
        try:
            p = subprocess.Popen(
                cmd_args,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            output, err = p.communicate(timeout=5)
            if err and "Connection refused" in err:
                logging.info(f"Server {server} is already down")
                return
            if err and "Warning: Using a password with '-a'" not in err:
                err_msg = (
                    f"Failed to shutdown host {server.host}:{server.port}:\n {err}"
                )
                logging.error(err_msg)
                raise Exception(
                    f"Failed to execute command: {str(p.args)}\n Return code: {p.returncode}\n Error: {err}"
                )
            if output.strip():
                # SHUTDOWN prints nothing when it works; a reply such as NOAUTH is a refusal.
                err_msg = f"Server {server} refused to shut down: {output.strip()}"
                logging.error(err_msg)
                raise Exception(err_msg)
            if not wait_for_server_shutdown(server, cluster_folder, use_tls, auth):
                err_msg = "Timeout elapsed while waiting for the node to shutdown"
                logging.error(err_msg)
                raise Exception(err_msg)
            return
        except subprocess.TimeoutExpired as e:
            raise_err = e
            retries -= 1
    err_msg = f"Failed to shutdown host {server.host}:{server.port}: {raise_err}"
    logging.error(err_msg)
    raise Exception(err_msg)


def wait_for_server_shutdown(
    server: Server,
    cluster_folder: str,
    use_tls: bool,
    auth: str,
    timeout: int = 20,
):
    logging.debug(f"Waiting for server {server} to shutdown")
    timeout_start = time.time()
    verify_times = 2
    while time.time() < timeout_start + timeout:
        p = subprocess.Popen(
            [
                get_cli_command(),
                *cli_target_args(server, cluster_folder),
                *get_cli_option_args(cluster_folder, use_tls, auth),
                "PING",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            output, err = p.communicate(timeout=1)
            if output.strip() == "PONG":
                logging.debug(f"Server {server} is still up")
            if p.returncode != 0:
                verify_times -= 1
                if verify_times == 0:
                    logging.debug(f"Success: server is down: {err}")
                    return True
        except subprocess.TimeoutExpired:
            logging.error("Sending ping to server during shutdown timed out")
            pass
        time.sleep(0.1)
    return False


def remove_folder(folder_path: str):
    logging.debug(f"Removing folder {folder_path}")
    p = subprocess.Popen(
        [
            "rm",
            "-rf",
            folder_path,
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    output, err = p.communicate(timeout=3)
    if p.returncode != 0:
        raise Exception(
            f"Failed to execute command: {str(p.args)}\n Return code: {p.returncode}\n Error: {err}"
        )
    logging.debug(f"Folder {folder_path} removed")


def stop_clusters(
    host: str,
    folder_path: Optional[str],
    prefix: Optional[str],
    cluster_folder: Optional[str],
    use_tls: bool,
    auth: str,
    logfile: Optional[str],
    keep_folder: bool,
    pids: Optional[str],
):
    if cluster_folder:
        cluster_folders = [cluster_folder]
    else:
        cluster_folders = [
            os.path.abspath(f"{folder_path}/{dirname}")
            for dirname in os.listdir(folder_path)
            if os.path.isdir(f"{folder_path}/{dirname}")
            and prefix is not None
            and dirname.startswith(prefix)
        ]

    # request for graceful shutdown
    for folder in cluster_folders:
        stop_cluster(host, folder, use_tls, auth, logfile, keep_folder)

    if pids:
        pid_arr = pids.split(",")
        for pid in pid_arr:
            try:
                # Kill the process
                os.kill(int(pid), signal.SIGKILL)
            except ProcessLookupError as e:
                logging.debug(f"Could not kill server with PID: {pid}. {e}")
                pass


def process_command_line(pid: int) -> str:
    try:
        return (
            Path(f"/proc/{pid}/cmdline")
            .read_bytes()
            .replace(b"\0", b" ")
            .decode(errors="replace")
        )
    except OSError:
        pass
    try:
        return subprocess.run(
            ["ps", "-p", str(pid), "-o", "command="],
            capture_output=True,
            text=True,
            timeout=5,
        ).stdout
    except (OSError, subprocess.SubprocessError):
        return ""


def kill_logged_server(node_folder: str):
    """SIGKILL a node that refused a graceful shutdown (for example, a test left
    `requirepass` set), using the pid it logged at startup. The pid is only
    killed while its process title is still this node's server title, so a
    reused pid is left alone."""
    try:
        with open(f"{node_folder}/server.log") as f:
            pids = re.findall(r"pid=(\d+), just started", f.read())
    except OSError:
        pids = []
    if not pids:
        logging.warning(
            f"No logged pid in {node_folder}; the server may still be running"
        )
        return
    pid = int(pids[-1])
    port = os.path.basename(node_folder)
    # The server titles itself "<valkey|redis>-server <host>:<port>", then " [cluster]" in
    # cluster mode.
    title = process_command_line(pid).strip()
    if not re.match(rf"(valkey|redis)-server \S*:{port}( |$)", title):
        logging.warning(
            f"Pid {pid} from {node_folder} is not the server on port {port}; not killing it"
        )
        return
    try:
        os.kill(pid, signal.SIGKILL)
        logging.info(f"Killed server with pid {pid} from {node_folder}")
    except ProcessLookupError:
        pass


def stop_cluster(
    host: str,
    cluster_folder: str,
    use_tls: bool,
    auth: str,
    logfile: Optional[str],
    keep_folder: bool,
):
    logfile = f"{cluster_folder}/cluster_manager.log" if not logfile else logfile
    init_logger(logfile)
    logging.debug(f"## Stopping cluster in path {cluster_folder}")
    all_stopped = True
    preserve_socket_record = False
    for it in os.scandir(cluster_folder):
        if it.is_dir() and it.name.isdigit():
            port = it.name
            socket_path = node_unix_socket(cluster_folder, int(port))
            try:
                stop_server(Server(host, int(port)), cluster_folder, use_tls, auth)
            except Exception:
                # The socket is the only way to reach a socket node that is still running.
                all_stopped = False
                if socket_path:
                    logging.warning(
                        f"Could not stop the socket node on port {port}; leaving {socket_path} for a later stop"
                    )
                else:
                    kill_logged_server(it.path)
                preserve_socket_record |= socket_path is not None
                continue
            # The server removes its socket on shutdown, but not when it was killed.
            if socket_path:
                try:
                    Path(socket_path).unlink(missing_ok=True)
                except OSError as e:
                    logging.debug(f"Could not remove the Unix socket for port {port}: {e}")
    if all_stopped:
        logging.debug("All hosts were stopped gracefully")

    if not keep_folder and not preserve_socket_record:
        remove_folder(cluster_folder)


# ---------------------------------------------------------------------------
# EC2 remote execution helpers
# ---------------------------------------------------------------------------


def provision_ec2(
    ami_id: str,
    instance_type: str,
    subnet_id: str,
    security_group_id: str,
    instance_profile: str,
    region: str,
    name_tag: str = "glide-ci-valkey",
) -> Tuple[str, str]:
    """
    Launch an EC2 instance and wait for SSM to become ready.
    Returns (instance_id, private_ip).
    """
    import boto3  # type: ignore[import-not-found]

    ec2 = boto3.client("ec2", region_name=region)
    ssm = boto3.client("ssm", region_name=region)

    logging.info(f"[ec2] Launching EC2 instance (ami={ami_id}, type={instance_type})")
    resp = ec2.run_instances(
        ImageId=ami_id,
        InstanceType=instance_type,
        MinCount=1,
        MaxCount=1,
        SubnetId=subnet_id,
        SecurityGroupIds=[security_group_id],
        IamInstanceProfile={"Name": instance_profile},
        MetadataOptions={
            "HttpTokens": "required",
            "HttpPutResponseHopLimit": 1,
            "HttpEndpoint": "enabled",
        },
        TagSpecifications=[
            {
                "ResourceType": "instance",
                "Tags": [
                    {"Key": "Name", "Value": name_tag},
                    {"Key": "Project", "Value": "glide-ci"},
                ],
            }
        ],
    )
    instance_id = resp["Instances"][0]["InstanceId"]
    logging.info(
        f"[ec2] Launched {instance_id}, waiting for running state..."
    )

    # Wait until running before reading PrivateIpAddress — it may not be
    # available in the run_instances response for pending instances.
    waiter = ec2.get_waiter("instance_running")
    waiter.wait(InstanceIds=[instance_id])
    resp2 = ec2.describe_instances(InstanceIds=[instance_id])
    private_ip = resp2["Reservations"][0]["Instances"][0]["PrivateIpAddress"]
    logging.info(f"[ec2] {instance_id} is running ({private_ip}), waiting for SSM agent...")

    # Wait for SSM agent to register (up to 5 minutes)
    deadline = time.time() + 300
    while time.time() < deadline:
        info = ssm.describe_instance_information(
            Filters=[{"Key": "InstanceIds", "Values": [instance_id]}]
        )
        if info.get("InstanceInformationList"):
            logging.info(f"[ec2] SSM agent ready on {instance_id}")
            break
        time.sleep(10)
    else:
        raise TimeoutError(
            f"[ec2] SSM agent did not become ready on {instance_id} within 5 minutes"
        )

    print(f"EC2_INSTANCE_ID={instance_id}")
    print(f"EC2_PRIVATE_IP={private_ip}")
    return instance_id, private_ip


def teardown_ec2(instance_id: str, region: str) -> None:
    """Terminate an EC2 instance."""
    import boto3  # type: ignore[import-not-found]

    ec2 = boto3.client("ec2", region_name=region)
    logging.info(f"[ec2] Terminating instance {instance_id}")
    try:
        ec2.terminate_instances(InstanceIds=[instance_id])
        logging.info(f"[ec2] Termination request sent for {instance_id}")
    except Exception as e:
        logging.error(f"[ec2] Failed to terminate {instance_id}: {e}")
        raise


def run_remote_command(
    instance_id: str,
    command: str,
    region: str,
    timeout_seconds: int = 600,
) -> str:
    """
    Run a shell command on an EC2 instance via SSM Run Command.
    Returns the combined stdout+stderr output.
    Raises on non-zero exit code.
    """
    import boto3  # type: ignore[import-not-found]

    ssm = boto3.client("ssm", region_name=region)
    logging.info(
        f"[ec2] Running remote command on {instance_id}: {command[:120]}"
    )

    resp = ssm.send_command(
        InstanceIds=[instance_id],
        DocumentName="AWS-RunShellScript",
        Parameters={"commands": [command]},
        TimeoutSeconds=timeout_seconds,
    )
    command_id = resp["Command"]["CommandId"]

    # Poll until done
    deadline = time.time() + timeout_seconds
    while time.time() < deadline:
        try:
            result = ssm.get_command_invocation(
                CommandId=command_id,
                InstanceId=instance_id,
            )
        except ssm.exceptions.InvocationDoesNotExist:
            # Invocation record not yet visible (AWS SSM eventual consistency).
            # Poll at 1s until it appears.
            time.sleep(1)
            continue
        status = result["Status"]
        if status in ("Success", "Failed", "Cancelled", "TimedOut"):
            stdout = result.get("StandardOutputContent", "")
            stderr = result.get("StandardErrorContent", "")
            output = stdout + stderr
            if status != "Success":
                raise RuntimeError(
                    f"[ec2] Remote command failed with status={status}\n"
                    f"stdout: {stdout}\nstderr: {stderr}"
                )
            logging.debug(f"[ec2] Remote command output: {output[:500]}")
            return output
        time.sleep(1)

    raise TimeoutError(
        f"[ec2] Remote command timed out after {timeout_seconds}s"
    )



def main():
    parser = argparse.ArgumentParser(description="Cluster manager tool")
    parser.add_argument(
        "-H",
        "--host",
        type=str,
        help="Host address (default: %(default)s)",
        required=False,
        default=DEFAULT_HOST_IPV4,
    )

    parser.add_argument(
        "--tls",
        default=False,
        action="store_true",
        help="TLS enabled (default: %(default)s)",
    )

    parser.add_argument(
        "--auth",
        default=None,
        type=str,
        help="Pass authentication password (default: %(default)s)",
    )

    parser.add_argument(
        "-log",
        "--loglevel",
        dest="log",
        default="info",
        help="Provide logging level. Example --loglevel debug (default: %(default)s)",
    )

    parser.add_argument(
        "--logfile",
        help="Provide path to log file. (defaults to the cluster folder)",
    )

    subparsers = parser.add_subparsers(
        help="Tool actions",
        dest="action",
    )

    # Start parser
    parser_start = subparsers.add_parser("start", help="Start a new cluster")
    parser_start.add_argument(
        "--cluster-mode",
        action="store_true",
        help="Create a Redis Cluster with cluster mode enabled. If not specified, a Standalone Redis cluster will be created.",
        required=False,
    )

    parser_start.add_argument(
        "--folder-path",
        type=dir_path,
        help="Path to create the cluster main folder (defaults to: %(default)s)",
        required=False,
        default=CLUSTERS_FOLDER,
    )

    parser_start.add_argument(
        "-p",
        "--ports",
        nargs="+",
        type=int,
        help="List of ports to use for the new cluster."
        "The number of ports must be equal to the total number of nodes in the cluster",
        required=False,
    )

    parser_start.add_argument(
        "-n",
        "--shard-count",
        type=int,
        help="This option is only supported when used together with the --cluster-mode option."
        "It sets the number of cluster shards (default: %(default)s).",
        default=3,
        required=False,
    )

    parser_start.add_argument(
        "-r",
        "--replica-count",
        type=int,
        help="Number of replicas in each shard (default: %(default)s)",
        default=1,
        required=False,
    )

    parser_start.add_argument(
        "--prefix",
        type=str,
        help="Prefix to be used for the cluster folder name "
        "(default without TLS: %(default)s, default with TLS: tls-%(default)s)",
        default="cluster",
        required=False,
    )

    parser_start.add_argument(
        "--load-module",
        action="append",
        help="The paths of the server modules to load.",
        required=False,
    )

    parser_start.add_argument(
        "--cluster-node-timeout",
        type=int,
        help="cluster-node-timeout (ms) for cluster-mode nodes. Defaults to the "
        "server default (15000). Must exceed the longest Lua script a test suite "
        "runs: a node busy in a script cannot answer cluster-bus pings, and its "
        "replica is promoted once the timeout elapses.",
        required=False,
    )

    parser_start.add_argument(
        "--tls-cert-file",
        type=str,
        help="Path to TLS certificate file (default: uses generated certificates)",
        required=False,
    )

    parser_start.add_argument(
        "--tls-key-file",
        type=str,
        help="Path to TLS key file (default: uses generated certificates)",
        required=False,
    )

    parser_start.add_argument(
        "--tls-ca-cert-file",
        type=str,
        help="Path to TLS CA certificate file (default: uses generated certificates)",
        required=False,
    )

    parser_start.add_argument(
        "--tls-auth-clients",
        action="store_true",
        default=False,
        help="Require a client certificate on every TLS connection, i.e. "
        "--tls-auth-clients yes (default: %(default)s)",
        required=False,
    )

    parser_start.add_argument(
        "--unix-socket",
        action="store_true",
        help="Standalone only, with --replica-count 0 and without --tls or --remote. The server starts with "
        "--port 0 and listens only on a Unix domain socket at /tmp/glide-<id>-<port>.sock. "
        "CLUSTER_NODES contains a host and port identifier; UNIX_SOCKETS lists the socket paths.",
        required=False,
    )

    parser_start.add_argument(
        "--remote",
        type=str,
        default=None,
        metavar="INSTANCE_ID",
        help="Run cluster_manager.py on a remote EC2 instance via SSM. "
        "Pass the EC2 instance ID. Also requires --remote-ip.",
    )
    parser_start.add_argument(
        "--remote-ip",
        type=str,
        default=None,
        help="Private IP of the remote EC2 instance (used as host for Valkey servers).",
    )
    parser_start.add_argument(
        "--remote-region",
        type=str,
        default=os.environ.get("AWS_REGION", "us-east-1"),
        help="AWS region for SSM (default: us-east-1)",
    )

    # Stop parser
    parser_stop = subparsers.add_parser("stop", help="Shutdown a running cluster")
    parser_stop.add_argument(
        "--folder-path",
        type=dir_path,
        help="The folder path to stop all clusters with a prefix (defaults to: %(default)s) "
        "Only acceptable with '--prefix'",
        required=False,
        default=CLUSTERS_FOLDER,
    )
    parser_stop.add_argument(
        "--prefix",
        type=str,
        help="Stop all clusters that starts with this prefix in the given --folder-path. "
        "If --folder-path is passed, will search in the current directory",
        required=False,
    )
    parser_stop.add_argument(
        "--cluster-folder",
        type=str,
        help="Stop the cluster in the specified folder path. Expects a relative or a full path",
        required=False,
    )

    parser_stop.add_argument(
        "--keep-folder",
        action="store_true",
        default=False,
        help="Keep the cluster folder (default: %(default)s)",
        required=False,
    )

    parser_stop.add_argument(
        "--pids",
        type=str,
        help="Optionally, provide comma separated list of process IDs to terminate",
        default="",
    )

    parser_stop.add_argument(
        "--remote",
        type=str,
        default=None,
        metavar="INSTANCE_ID",
        help="Run stop on a remote EC2 instance via SSM.",
    )
    parser_stop.add_argument(
        "--remote-region",
        type=str,
        default=os.environ.get("AWS_REGION", "us-east-1"),
        help="AWS region for SSM (default: us-east-1)",
    )
    parser_stop.add_argument(
        "--remote-ip",
        type=str,
        default=None,
        help="Private IP of the remote EC2 instance (not used by stop, accepted for CLI compatibility).",
    )

    # provision-ec2 parser
    parser_provision = subparsers.add_parser(
        "provision-ec2", help="Launch an EC2 instance for remote Valkey hosting"
    )
    parser_provision.add_argument(
        "--ami-id",
        default=os.environ.get("EC2_AMI_ID"),
        help="AMI ID for the Linux EC2 instance (default: EC2_AMI_ID env var)",
    )
    parser_provision.add_argument(
        "--instance-type",
        default=os.environ.get("EC2_INSTANCE_TYPE", "t3.small"),
        help="EC2 instance type (default: t3.small)",
    )
    parser_provision.add_argument(
        "--subnet-id",
        default=os.environ.get("EC2_SUBNET_ID"),
        help="Subnet ID (default: EC2_SUBNET_ID env var)",
    )
    parser_provision.add_argument(
        "--security-group-id",
        default=os.environ.get("EC2_SECURITY_GROUP"),
        help="Security group ID (default: EC2_SECURITY_GROUP env var)",
    )
    parser_provision.add_argument(
        "--instance-profile",
        default=os.environ.get("EC2_INSTANCE_PROFILE"),
        help="IAM instance profile name (default: EC2_INSTANCE_PROFILE env var)",
    )
    parser_provision.add_argument(
        "--region",
        default=os.environ.get("AWS_REGION", "us-east-1"),
        help="AWS region (default: us-east-1)",
    )

    # teardown-ec2 parser
    parser_teardown = subparsers.add_parser(
        "teardown-ec2", help="Terminate an EC2 instance"
    )
    parser_teardown.add_argument(
        "--instance-id",
        required=True,
        help="EC2 instance ID to terminate",
    )
    parser_teardown.add_argument(
        "--region",
        default=os.environ.get("AWS_REGION", "us-east-1"),
        help="AWS region (default: us-east-1)",
    )

    args = parser.parse_args()
    # Check logging level

    level = LOG_LEVELS.get(args.log.lower())
    if level is None:
        raise parser.error(
            f"log level given: {args.log}"
            f" -- must be one of: {' | '.join(LOG_LEVELS.keys())}"
        )
    logging.root.setLevel(level=level)
    logging.info(f"## Executing cluster_manager.py with the following args:\n  {args}")

    if args.action == "start":
        if args.unix_socket and (args.tls or args.cluster_mode or args.remote or args.replica_count):
            parser.error("--unix-socket is not supported with --tls, --cluster-mode, --remote or replicas")
        if getattr(args, "remote", None):
            # Build the equivalent local command to run on the remote EC2
            remote_ip = args.remote_ip
            if not remote_ip:
                parser.error("--remote-ip is required when using --remote")
            import re as _re
            if not _re.fullmatch(r'\d{1,3}(\.\d{1,3}){3}', remote_ip):
                parser.error(f"--remote-ip must be a valid IPv4 address, got: {remote_ip!r}")

            # Build cluster_manager.py args for the remote side.
            # Do NOT pass -p — let cluster_manager.py on the remote side pick
            # free ports using next_free_port() which does actual socket binding,
            # same as local Mac/Linux runs. This avoids TIME_WAIT port conflicts.
            cm_args = [
                "python3",
                "/home/ssm-user/glide/cluster_manager.py",
                "--loglevel", args.log,
                "-H", remote_ip,
            ]
            if args.tls:
                cm_args.append("--tls")
            cm_args += [
                "start",
                "-n", str(args.shard_count if args.cluster_mode else 1),
                "-r", str(args.replica_count),
            ]
            if args.cluster_mode:
                cm_args.append("--cluster-mode")
            if args.cluster_node_timeout is not None:
                cm_args += ["--cluster-node-timeout", str(args.cluster_node_timeout)]
            if args.ports:
                # Explicit ports requested - pass them through
                cm_args += ["-p"] + [str(p) for p in args.ports]
            cm_args_str = " ".join(cm_args)

            # Run the start command.
            # cluster_manager.py is copied to the Linux EC2 once by the orchestrator
            # before tests start (see ec2_orchestrator.py setup_linux_ec2).
            run_cmd = ";".join([
                "sudo sysctl vm.overcommit_memory=1 2>/dev/null || true",
                f"GLIDE_HOME_DIR=/home/ssm-user/glide CLUSTERS_FOLDER=/home/ssm-user/glide/clusters {cm_args_str}",
            ])
            logging.info(f"[remote] Starting Valkey on {args.remote} ({remote_ip})")
            output = run_remote_command(
                args.remote, run_cmd, args.remote_region, timeout_seconds=300
            )
            print(output)
            sys.exit(0)
        if not args.cluster_mode:
            args.shard_count = 1
        if args.ports and len(args.ports) != args.shard_count * (
            1 + args.replica_count
        ):
            raise parser.error(
                f"The number of ports must be equal to the total number of nodes. "
                f"Number of passed ports == {len(args.ports)}, "
                f"number of nodes == {args.shard_count * (1 + args.replica_count)}"
            )
        tic = time.perf_counter()
        cluster_prefix = f"tls-{args.prefix}" if args.tls else args.prefix
        cluster_folder = create_cluster_folder(args.folder_path, cluster_prefix)
        logging.info(
            f"{datetime.now(timezone.utc)} Starting script for cluster {cluster_folder}"
        )
        logfile = (
            f"{cluster_folder}/cluster_manager.log"
            if not args.logfile
            else args.logfile
        )
        init_logger(logfile)
        try:
            servers = create_servers(
                args.host,
                args.shard_count,
                args.replica_count,
                args.ports,
                cluster_folder,
                args.tls,
                args.cluster_mode,
                args.load_module,
                False,
                getattr(args, 'tls_cert_file', None),
                getattr(args, 'tls_key_file', None),
                getattr(args, 'tls_ca_cert_file', None),
                getattr(args, 'tls_auth_clients', False),
                args.cluster_node_timeout,
                args.unix_socket,
            )
            if args.cluster_mode:
                # Create a cluster
                create_cluster(
                    servers,
                    args.shard_count,
                    args.replica_count,
                    cluster_folder,
                    args.tls,
                    getattr(args, 'tls_cert_file', None),
                    getattr(args, 'tls_key_file', None),
                    getattr(args, 'tls_ca_cert_file', None),
                )
            elif args.replica_count > 0:
                # Create a standalone replication group
                create_standalone_replication(
                    servers,
                    cluster_folder,
                    args.tls,
                )
        except BaseException:
            # Cleanup on failure.
            stop_cluster(
                args.host,
                cluster_folder,
                args.tls,
                args.auth,
                args.logfile,
                keep_folder=True,
            )
            logging.exception("Cluster creation failed.")
            raise

        servers_str = ",".join(str(server) for server in servers)
        toc = time.perf_counter()
        logging.info(
            f"Created {'Cluster Redis' if args.cluster_mode else 'Standalone Redis'} in {toc - tic:0.4f} seconds"
        )
        print(f"CLUSTER_FOLDER={cluster_folder}")
        print(f"CLUSTER_NODES={servers_str}")
        if args.unix_socket:
            sockets = (node_unix_socket(cluster_folder, server.port) for server in servers)
            print(f"UNIX_SOCKETS={','.join(sockets)}")

    elif args.action == "stop":
        if getattr(args, "remote", None):
            import re as _re
            remote_ip = getattr(args, "remote_ip", None)
            if remote_ip:
                if not _re.fullmatch(r'\d{1,3}(\.\d{1,3}){3}', remote_ip):
                    parser.error(f"--remote-ip must be a valid IPv4 address, got: {remote_ip!r}")
            # Validate cluster_folder and prefix to prevent shell injection
            # in the SSM command string (runs as root on the Linux EC2).
            _path_safe = _re.compile(r'^[a-zA-Z0-9/_.-]+$')
            if args.cluster_folder and not _path_safe.fullmatch(args.cluster_folder):
                parser.error(f"--cluster-folder contains invalid characters: {args.cluster_folder!r}")
            if getattr(args, 'prefix', None) and not _path_safe.fullmatch(args.prefix):
                parser.error(f"--prefix contains invalid characters: {args.prefix!r}")
            cmd_parts = [
                "python3",
                "/home/ssm-user/glide/cluster_manager.py",
                "--loglevel",
                args.log,
                "stop",
            ]
            if args.cluster_folder:
                cmd_parts += ["--cluster-folder", args.cluster_folder]
            if getattr(args, "prefix", None):
                cmd_parts += ["--prefix", args.prefix]
            if getattr(args, "keep_folder", False):
                cmd_parts.append("--keep-folder")
            if getattr(args, "tls", False):
                cmd_parts.append("--tls")
            if getattr(args, "auth", None):
                import shlex as _shlex
                cmd_parts += ["--auth", _shlex.quote(str(args.auth))]
            remote_cmd = "GLIDE_HOME_DIR=/home/ssm-user/glide CLUSTERS_FOLDER=/home/ssm-user/glide/clusters " + " ".join(cmd_parts)
            output = run_remote_command(
                args.remote, remote_cmd, args.remote_region, timeout_seconds=120
            )
            print(output)
            sys.exit(0)
        if args.cluster_folder and args.prefix:
            raise parser.error(
                "--cluster-folder cannot be passed together with --prefix"
            )
        if not args.cluster_folder and not args.prefix:
            raise parser.error(
                "One of following arguments is required: --cluster-folder or --prefix"
            )
        tic = time.perf_counter()
        stop_prefix = f"tls-{args.prefix}" if args.tls and args.prefix else args.prefix
        logging.info(
            f"{datetime.now(timezone.utc)} Stopping script for cluster/s {args.cluster_folder or f'{stop_prefix}*'} in {args.folder_path}"
        )

        stop_clusters(
            args.host,
            args.folder_path,
            stop_prefix,
            args.cluster_folder,
            args.tls,
            args.auth,
            args.logfile,
            args.keep_folder,
            args.pids,
        )
        toc = time.perf_counter()
        logging.info(f"Cluster stopped in {toc - tic:0.4f} seconds")

    elif args.action == "provision-ec2":
        if not args.ami_id:
            parser.error("--ami-id or EC2_AMI_ID env var is required")
        if not args.subnet_id:
            parser.error("--subnet-id or EC2_SUBNET_ID env var is required")
        if not args.security_group_id:
            parser.error("--security-group-id or EC2_SECURITY_GROUP env var is required")
        if not args.instance_profile:
            parser.error(
                "--instance-profile or EC2_INSTANCE_PROFILE env var is required"
            )
        provision_ec2(
            ami_id=args.ami_id,
            instance_type=args.instance_type,
            subnet_id=args.subnet_id,
            security_group_id=args.security_group_id,
            instance_profile=args.instance_profile,
            region=args.region,
        )

    elif args.action == "teardown-ec2":
        teardown_ec2(
            instance_id=args.instance_id,
            region=args.region,
        )


if __name__ == "__main__":
    main()
