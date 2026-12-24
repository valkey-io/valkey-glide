"""DIAG4902: sample macOS kernel mbuf-cluster use and who holds it (stdlib only).

Every 0.5 s: parse `netstat -m` (2/4/16 KB clusters in use, requests denied)
and `vm_stat` (free pages). When cluster use reaches a new maximum, or when the
denied counter grows (an allocation failed: the ENOBUFS moment), snapshot the
sockets with queued bytes from `netstat -anv` (TCP and unix) with their owner.
SIGTERM prints a summary to stdout and the full log stays in LOG.
Usage: diag4902_sampler.py LOG
"""
import re
import signal
import subprocess
import sys
import time

LOG = sys.argv[1]
MB = re.compile(r"(\d+)/(\d+) mbuf (2|4|16)KB clusters in use")
DEN = re.compile(r"(\d+) requests for memory denied")


def sh(*a):
    return subprocess.run(a, capture_output=True, text=True).stdout


def sysctl_int(name):
    try:
        return int(sh("sysctl", "-n", name).strip())
    except ValueError:
        return 0


POOL_KIB = sysctl_int("kern.ipc.nmbclusters") * 2


def mbufs():
    o = sh("netstat", "-m")
    per = {kb: int(u) * int(kb) for u, _, kb in MB.findall(o)}
    d = DEN.search(o)
    return per, int(d.group(1)) if d else -1


def free_pages():
    m = re.search(r"Pages free:\s+(\d+)", sh("vm_stat"))
    return int(m.group(1)) if m else -1


def holders():
    rows = []
    for fam in ("tcp", "unix"):
        args = ["netstat", "-anv", "-p", "tcp"] if fam == "tcp" else ["netstat", "-anv", "-f", "unix"]
        for ln in sh(*args).splitlines():
            f = ln.split()
            try:
                if fam == "tcp":
                    if not f or not f[0].startswith("tcp"):
                        continue
                    rq, sq, who = int(f[1]), int(f[2]), f"{f[3]}>{f[4]}"
                else:
                    if len(f) < 4 or f[1] not in ("stream", "dgram"):
                        continue
                    rq, sq, who = int(f[2]), int(f[3]), f[1]
            except (ValueError, IndexError):
                continue
            if rq + sq == 0:
                continue
            proc = next((x for x in f if re.fullmatch(r"[^:\s]+:\d+", x) and not x[0].isdigit()), "?")
            rows.append((rq + sq, rq, sq, fam, who, proc))
    rows.sort(reverse=True)
    tot = {"tcp": 0, "unix": 0}
    for r in rows:
        tot[r[3]] += r[0]
    return rows, tot


def fmt_holders(rows, tot, n=15):
    out = [f"    queued tcp={tot['tcp'] >> 10} KiB unix={tot['unix'] >> 10} KiB sockets={len(rows)}"]
    by_proc = {}
    for r in rows:
        k = (r[3], r[5].split(":")[0])
        by_proc[k] = by_proc.get(k, 0) + r[0]
    out.append("    by process: " + ", ".join(f"{p}/{fam}={v >> 10}K" for (fam, p), v in sorted(by_proc.items(), key=lambda x: -x[1])[:8]))
    for r in rows[:n]:
        out.append(f"    {r[0] >> 10:>7}K rq={r[1]:>8} sq={r[2]:>8} {r[3]:4} {r[4]} {r[5]}")
    return "\n".join(out)


state = {"max": 0, "max_t": "", "max_snap": "", "den0": None, "den_events": [], "above70": 0, "minfree": 1 << 62}


def summary(*_):
    print(f"DIAG4902 SUMMARY pool={POOL_KIB >> 10} MiB max_in_use={state['max'] >> 10} MiB at {state['max_t']} "
          f"seconds_above_70pct={state['above70'] / 2:.0f} min_free_pages={state['minfree']}")
    print(state["max_snap"])
    print(f"DIAG4902 denied events: {len(state['den_events'])}")
    for e in state["den_events"][:6]:
        print(e)
    sys.stdout.flush()
    sys.exit(0)


signal.signal(signal.SIGTERM, summary)
with open(LOG, "a", buffering=1) as log:
    while True:
        t = time.strftime("%H:%M:%S")
        per, den = mbufs()
        fp = free_pages()
        use = sum(per.values())
        if state["den0"] is None:
            state["den0"] = den
        state["minfree"] = min(state["minfree"], fp)
        if POOL_KIB and use * 10 >= POOL_KIB * 7:
            state["above70"] += 1
        log.write(f"{t} cl2={per.get('2', 0)}K cl4={per.get('4', 0)}K cl16={per.get('16', 0)}K "
                  f"use={use >> 10}M denied={den} free_pages={fp}\n")
        snap = None
        if use > state["max"]:
            snap = fmt_holders(*holders())
            state.update(max=use, max_t=t, max_snap=f"  at max {t} {per}\n{snap}")
        if den > state.get("den_last", den):
            snap = snap or fmt_holders(*holders())
            e = f"  denied +{den - state['den_last']} at {t} use={use >> 10}M {per} free_pages={fp}\n{snap}"
            state["den_events"].append(e)
            log.write(e + "\n")
        state["den_last"] = den
        time.sleep(0.5)
