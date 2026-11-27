#!/usr/bin/env python3
"""Reads what the performance tests measure, from /proc only (no perf, no strace).

  perf.py snap PID FILE        context switches and CPU ticks per thread into FILE
  perf.py diff A B             wakeups per second per thread and in all between
                               two snapshots, busiest thread first; last line
                               "total <wakeups/s> <cpu %>"
  perf.py pss PID              proportional set size in MB
  perf.py median N...          median of the numbers
  perf.py vram PID             MiB of graphics memory the process holds (nvidia-smi), 0 when none
  perf.py firstframe SECS CMD...
                               starts CMD with WAYLAND_DEBUG=client and prints
                               "<ms to the first frame> <PSS MB after SECS s>";
                               the first frame is the first wl_surface.attach of
                               the surface that became the xdg toplevel. Ends CMD.

Wakeups are voluntary plus involuntary context switches, the same count as
tests/idle-measure.sh and the measurements in the analysis
performance-footprint-analyse.
"""
import json
import os
import re
import signal
import subprocess
import sys
import threading
import time


def snap(pid):
    threads = {}
    try:
        tids = os.listdir(f"/proc/{pid}/task")
    except (FileNotFoundError, ProcessLookupError):
        # the process ended: diff says so instead of a traceback ending the test
        return {"t": time.monotonic(), "threads": {}, "gone": True}
    for tid in tids:
        try:
            with open(f"/proc/{pid}/task/{tid}/comm") as f:
                comm = f.read().strip()
            ctx = 0
            with open(f"/proc/{pid}/task/{tid}/status") as f:
                for line in f:
                    if "ctxt_switches" in line:
                        ctx += int(line.split()[-1])
            with open(f"/proc/{pid}/task/{tid}/stat") as f:
                fields = f.read().rsplit(")", 1)[1].split()
            ticks = int(fields[11]) + int(fields[12])
        except (FileNotFoundError, ProcessLookupError):
            continue
        threads[tid] = {"comm": comm, "ctx": ctx, "ticks": ticks}
    return {"t": time.monotonic(), "threads": threads}


def diff(a, b):
    if a.get("gone") or b.get("gone"):
        print("  (the process ended while it was measured)")
        print("total nan nan")
        return
    secs = b["t"] - a["t"]
    rows = {}
    ticks = 0
    for tid, t in b["threads"].items():
        before = a["threads"].get(tid, {"ctx": 0, "ticks": 0})
        d = t["ctx"] - before["ctx"]
        ticks += t["ticks"] - before["ticks"]
        rows[t["comm"]] = rows.get(t["comm"], 0) + d
    total = sum(rows.values())
    for comm, d in sorted(rows.items(), key=lambda r: -r[1]):
        if d:
            print(f"  {comm:<18} {d / secs:8.2f}/s")
    hz = os.sysconf("SC_CLK_TCK")
    print(f"total {total / secs:.2f} {100 * ticks / hz / secs:.2f}")


def pss(pid):
    try:
        with open(f"/proc/{pid}/smaps_rollup") as f:
            for line in f:
                if line.startswith("Pss:"):
                    return int(line.split()[1]) / 1024
    except (FileNotFoundError, ProcessLookupError):
        return float("nan")
    return 0.0


def vram(pid):
    try:
        out = subprocess.run(
            ["nvidia-smi", "--query-compute-apps=pid,used_memory", "--format=csv,noheader,nounits"],
            capture_output=True, text=True, timeout=10,
        ).stdout
    except (FileNotFoundError, subprocess.TimeoutExpired):
        return 0
    for line in out.splitlines():
        p, _, mib = line.partition(",")
        if p.strip() == str(pid):
            return int(mib.strip() or 0)
    return 0


def firstframe(secs, cmd):
    env = dict(os.environ, WAYLAND_DEBUG="client")
    t0 = time.monotonic()
    p = subprocess.Popen(cmd, env=env, stderr=subprocess.PIPE, stdout=subprocess.DEVNULL, text=True, errors="replace")
    top = None
    ms = None
    xdg = re.compile(r"get_xdg_surface\(new id xdg_surface[@#]\d+, wl_surface[@#](\d+)\)")
    attach = re.compile(r"-> wl_surface[@#](\d+)\.attach\(")
    deadline = t0 + 20
    for line in p.stderr:
        if top is None:
            m = xdg.search(line)
            if m:
                top = m.group(1)
            continue
        m = attach.search(line)
        if m and m.group(1) == top:
            ms = (time.monotonic() - t0) * 1000
            break
        if time.monotonic() > deadline:
            break
    # keep reading so the program never blocks on a full pipe
    threading.Thread(target=lambda: [None for _ in p.stderr], daemon=True).start()
    rest = t0 + secs - time.monotonic() if ms is None else secs
    time.sleep(max(rest, 0))
    size = pss(p.pid) if p.poll() is None else float("nan")
    p.send_signal(signal.SIGTERM)
    try:
        p.wait(1)
    except subprocess.TimeoutExpired:
        p.kill()
        p.wait()
    print(f"{ms if ms is not None else float('nan'):.1f} {size:.1f}")


def main():
    cmd, args = sys.argv[1], sys.argv[2:]
    if cmd == "snap":
        with open(args[1], "w") as f:
            json.dump(snap(args[0]), f)
    elif cmd == "diff":
        with open(args[0]) as f:
            a = json.load(f)
        with open(args[1]) as f:
            b = json.load(f)
        diff(a, b)
    elif cmd == "pss":
        print(f"{pss(args[0]):.1f}")
    elif cmd == "vram":
        print(vram(args[0]))
    elif cmd == "firstframe":
        firstframe(float(args[0]), args[1:])
    elif cmd == "median":
        v = sorted(float(x) for x in args)
        n = len(v)
        print(f"{(v[n // 2] if n % 2 else (v[n // 2 - 1] + v[n // 2]) / 2):.1f}" if n else "nan")
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
