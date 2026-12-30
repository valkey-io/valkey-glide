# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

"""Grow the macOS kernel mbuf pool once, at job start, while the VM has free memory.

macOS grows its socket-buffer (mbuf cluster) pool on demand. On a CI VM that
is short of free pages later in the job, that on-demand growth fails and
loopback sends return ENOBUFS ("No buffer space available"): valkey then drops
the client and glide reports "unexpected end of input" or "channel closed".
Pinning some loopback data now makes the kernel grow the pool while pages are
free, so the 32 MiB large-value tests can reuse those clusters. The kernel may
reclaim part of the pool later in the job, so this lowers the failure rate
rather than ruling it out. See https://github.com/valkey-io/valkey-glide/issues/4902.

Usage: prewarm_macos_mbufs.py [MiB]   (default 48; no-op off macOS)
"""

import re
import socket
import subprocess
import sys

BUF = 4 << 20  # socket buffer size; each connection pins up to about BUF


def clusters():
    out = subprocess.run(["netstat", "-m"], capture_output=True, text=True).stdout
    return re.findall(r"\d+/\d+ mbuf \d+KB clusters in use", out)


def main():
    if sys.platform != "darwin":
        return 0
    target = int(sys.argv[1] if len(sys.argv) > 1 else 48) << 20
    print("before:", clusters())
    lst = socket.socket()
    lst.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, BUF)
    lst.bind(("127.0.0.1", 0))
    lst.listen(64)
    pairs, pinned, chunk = [], 0, b"\0" * (1 << 20)
    try:
        while pinned < target:
            c = socket.socket()
            c.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, BUF)
            c.connect(lst.getsockname())
            pairs.append((c, lst.accept()[0]))  # the receiver never reads
            c.setblocking(False)
            sent = 0
            try:
                while True:
                    sent += c.send(chunk)
            except BlockingIOError:
                pass
            pinned += sent
            if sent == 0:
                break
    except OSError as e:  # ENOBUFS here only means the pool is already at its limit
        print("stopped early:", e)
    print(
        "after: ",
        clusters(),
        "pinned %d MiB in %d connections" % (pinned >> 20, len(pairs)),
    )
    for c, s in pairs:
        s.close()
        c.close()
    lst.close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
