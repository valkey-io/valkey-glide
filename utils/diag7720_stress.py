"""DIAG7720: raw-socket stress of 32 MiB SET/GET shapes against local valkey.

No glide involved. Starts CELLS independent primaries (each with REPLICAS
replicas, like one xdist worker's servers), then for TRIALS rounds runs each
shape on every cell at once, one client process per cell, and reports who
dropped the connection:

  client_enobufs   the client's own send() failed with ENOBUFS
  server_closed    the server closed the connection before the full reply
  ok               full reply received

Server-side reasons are counted from the verbose server logs afterwards.
Usage: diag7720_stress.py --cells 4 --replicas 2 --trials 8 [--chunk-kib N]
"""
import argparse
import multiprocessing as mp
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time

L = 1 << 25


def enc(*args):
    out = [b"*%d\r\n" % len(args)]
    for a in args:
        out += [b"$%d\r\n" % len(a), a, b"\r\n"]
    return b"".join(out)


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def raw(port, *args, timeout=5.0):
    s = socket.create_connection(("127.0.0.1", port), timeout=timeout)
    s.sendall(enc(*args))
    data = s.recv(1 << 16)
    s.close()
    return data


def wait_for(pred, deadline_s, what):
    end = time.monotonic() + deadline_s
    while time.monotonic() < end:
        try:
            if pred():
                return
        except OSError:
            pass
        time.sleep(0.1)
    raise RuntimeError("timed out waiting for " + what)


class Reader:
    def __init__(self, s):
        self.s, self.buf = s, bytearray()

    def need(self, n):
        while len(self.buf) < n:
            c = self.s.recv(1 << 20)
            if not c:
                raise EOFError(len(self.buf))
            self.buf += c

    def line(self):
        while True:
            i = self.buf.find(b"\r\n")
            if i >= 0:
                ln = bytes(self.buf[:i])
                del self.buf[: i + 2]
                return ln
            self.need(len(self.buf) + 1)

    def reply(self):
        ln = self.line()
        t = ln[:1]
        if t in b"+-:":
            return ln
        if t == b"$":
            n = int(ln[1:])
            self.need(n + 2)
            v = bytes(self.buf[:n])
            del self.buf[: n + 2]
            return v
        if t == b"*":
            return [self.reply() for _ in range(int(ln[1:]))]
        raise ValueError(ln[:40])


def send_all(s, payload, chunk):
    mv = memoryview(payload)
    off = 0
    while off < len(mv):
        off += s.send(mv[off : off + chunk] if chunk else mv[off:])


def client(port, shape, chunk, q):
    key = b"k" + b"0" * (L - 1)
    val = b"0" * L
    s = socket.create_connection(("127.0.0.1", port))
    r = Reader(s)
    try:
        if shape == "single":
            send_all(s, enc(b"SET", key, val), chunk)
            assert r.reply() == b"+OK"
            send_all(s, enc(b"GET", key), chunk)
            assert len(r.reply()) == L
        else:
            body = enc(b"SET", key, val) + enc(b"GET", key)
            if shape == "atomic":
                body = enc(b"MULTI") + body + enc(b"EXEC")
            send_all(s, body, chunk)
            n = 4 if shape == "atomic" else 2
            last = [r.reply() for _ in range(n)][-1]
            assert len(last[1] if shape == "atomic" else last) == L
        q.put("ok")
    except EOFError:
        q.put("server_closed")
    except OSError as e:
        q.put("client_enobufs" if e.errno == 55 else "client_oserror_%d" % e.errno)
    finally:
        s.close()


def denied():
    try:
        o = subprocess.run(["netstat", "-m"], capture_output=True, text=True).stdout
    except OSError:
        return -1
    m = re.search(r"(\d+) requests for memory denied", o)
    return int(m.group(1)) if m else -1


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--cells", type=int, default=4)
    ap.add_argument("--replicas", type=int, default=2)
    ap.add_argument("--trials", type=int, default=8)
    ap.add_argument("--chunk-kib", type=int, default=0)
    ap.add_argument("--server", default=shutil.which("valkey-server") or shutil.which("redis-server"))
    ap.add_argument("--keep", default="")
    a = ap.parse_args()
    root = a.keep or tempfile.mkdtemp(prefix="diag7720_")
    os.makedirs(root, exist_ok=True)
    pids, prims, logs = [], [], []
    for c in range(a.cells):
        ports = [free_port() for _ in range(a.replicas + 1)]
        for i, p in enumerate(ports):
            d = os.path.join(root, "c%d_%d" % (c, p))
            os.makedirs(d, exist_ok=True)
            args = [a.server, "--port", str(p), "--bind", "127.0.0.1", "--dir", d,
                    "--save", "", "--appendonly", "no", "--daemonize", "yes",
                    "--pidfile", os.path.join(d, "pid"), "--logfile", os.path.join(d, "server.log"),
                    "--loglevel", "verbose", "--repl-diskless-sync-delay", "0"]
            if i:
                args += ["--replicaof", "127.0.0.1", str(ports[0])]
            subprocess.run(args, check=True)
            logs.append((c, i, os.path.join(d, "server.log")))
            pids.append(os.path.join(d, "pid"))
        prims.append(ports[0])
    try:
        for p in prims:
            wait_for(lambda p=p: b"connected_slaves:%d" % a.replicas in raw(p, b"INFO", b"replication"),
                     60, "replicas of %d" % p)
        chunk = a.chunk_kib << 10
        shapes = ["single", "nonatomic", "atomic"]
        res = {s: {} for s in shapes}
        d0 = denied()
        for t in range(a.trials):
            for shape in shapes:
                q = mp.Queue()
                ps = [mp.Process(target=client, args=(p, shape, chunk, q)) for p in prims]
                [x.start() for x in ps]
                [x.join(120) for x in ps]
                for _ in ps:
                    k = q.get(timeout=5)
                    res[shape][k] = res[shape].get(k, 0) + 1
                # let replicas catch up so every trial starts from the same state
                for p in prims:
                    wait_for(lambda p=p: b"connected_slaves:%d" % a.replicas in raw(p, b"INFO", b"replication"),
                             60, "replicas of %d" % p)
        print("cells=%d replicas=%d trials=%d chunk_kib=%d denied_delta=%d"
              % (a.cells, a.replicas, a.trials, a.chunk_kib, denied() - d0))
        for s in shapes:
            print("  %-9s %s" % (s, dict(sorted(res[s].items()))))
        reasons = {}
        for c, i, lf in logs:
            role = "primary" if i == 0 else "replica"
            lines = open(lf, errors="replace").read().splitlines()
            for j, ln in enumerate(lines):
                if "Error writing to client" in ln or "Reading from client" in ln or "output buffer limits" in ln:
                    nxt = lines[j + 1] if j + 1 < len(lines) else ""
                    peer = "replica-link" if "Connection with replica" in nxt or "flags=S" in ln else "client"
                    msg = re.sub(r".*(Error writing to client|Reading from client|output buffer limits)[: ]*", r"\1 ", ln)[:70]
                    k = "%s->%s: %s" % (role, peer, msg)
                    reasons[k] = reasons.get(k, 0) + 1
        print("  server-side drops:", reasons or "none")
    finally:
        for pf in pids:
            try:
                os.kill(int(open(pf).read()), 15)
            except (OSError, ValueError):
                pass


if __name__ == "__main__":
    sys.exit(main())
