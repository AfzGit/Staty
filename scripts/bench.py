#!/usr/bin/env python3
"""Measure Staty runnable performance: cold health latency, first real sample,
steady-state CPU/RSS, snapshot collection_ms, and payload size.

Usage: bench.py <binary> [--host-root /] [--bind 127.0.0.1:PORT] [--trials 3] [--sample-secs 8]
Prints one JSON object.
"""
import argparse
import glob
import json
import os
import statistics
import subprocess
import sys
import time
import urllib.request


def read_ticks(pid):
    with open(f"/proc/{pid}/stat", "rb") as f:
        data = f.read().decode("utf-8", "replace")
    rest = data.rsplit(")", 1)[1].split()
    # utime=14, stime=15 (1-based fields), i.e. indices 11/12 after comm
    return int(rest[11]) + int(rest[12])


def read_rss_kb(pid):
    with open(f"/proc/{pid}/status") as f:
        for line in f:
            if line.startswith("VmRSS:"):
                return int(line.split()[1])
    return 0


def trial(binary, host_root, bind, sample_secs):
    url = f"http://{bind}"
    args = [binary, "--bind", bind, "--host-root", host_root, "--interval-ms", "1000"]
    t0 = time.monotonic()
    proc = subprocess.Popen(args, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    pid = proc.pid
    health_t = None
    first_t = None
    snap = None
    try:
        while time.monotonic() - t0 < 10:
            if health_t is None:
                try:
                    with urllib.request.urlopen(url + "/api/healthz", timeout=0.5) as r:
                        if r.status == 200:
                            health_t = time.monotonic() - t0
                except Exception:
                    pass
            if health_t is not None and first_t is None:
                try:
                    with urllib.request.urlopen(url + "/api/snapshot", timeout=0.5) as r:
                        data = r.read()
                        j = json.loads(data)
                        if j.get("timestamp", 0) > 0:
                            first_t = time.monotonic() - t0
                            snap = (j, len(data))
                except Exception:
                    pass
            if health_t is not None and first_t is not None:
                break
            time.sleep(0.001)
        if first_t is None:
            raise RuntimeError("no first snapshot within 10s")
        # let it settle one sample
        time.sleep(0.3)
        t_cpu0 = time.monotonic()
        c0 = read_ticks(pid)
        rss = []
        coll = []
        offset = time.monotonic() - t0
        deadline = time.monotonic() + sample_secs
        next_poll = time.monotonic()
        while time.monotonic() < deadline:
            now = time.monotonic()
            if now >= next_poll:
                try:
                    with urllib.request.urlopen(url + "/api/snapshot", timeout=1) as r:
                        j = json.loads(r.read())
                        coll.append(j.get("collection_ms", 0.0))
                except Exception:
                    pass
                next_poll += 1.0
            rss.append(read_rss_kb(pid))
            time.sleep(0.05)
        t_cpu1 = time.monotonic()
        c1 = read_ticks(pid)
        hz = os.sysconf("SC_CLK_TCK")
        cpu_secs = (c1 - c0) / hz
        cpu_pct_one_core = cpu_secs / (t_cpu1 - t_cpu0) * 100.0
        return {
            "health_ms": round(health_t * 1000, 2),
            "first_snapshot_ms": round(first_t * 1000, 2),
            "cpu_pct_one_core": round(cpu_pct_one_core, 3),
            "rss_kb_median": int(statistics.median(rss)),
            "rss_kb_max": max(rss),
            "collection_ms_median": round(statistics.median(coll), 2) if coll else None,
            "collection_ms_max": round(max(coll), 2) if coll else None,
            "snapshot_bytes": snap[1],
            "processes": snap[0]["processes"]["total"],
            "threads": snap[0]["processes"]["threads"],
            "sample_secs": round(t_cpu1 - t_cpu0, 2),
        }
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("binary")
    ap.add_argument("--host-root", default="/")
    ap.add_argument("--bind", default="127.0.0.1:18180")
    ap.add_argument("--trials", type=int, default=3)
    ap.add_argument("--sample-secs", type=float, default=6.0)
    args = ap.parse_args()
    results = []
    for i in range(args.trials):
        results.append(trial(args.binary, args.host_root, args.bind, args.sample_secs))
        time.sleep(0.2)
    keys = results[0].keys()
    if all(isinstance(r[k], (int, float)) for r in results for k in keys if k not in ("collection_ms_median", "collection_ms_max")):
        summary = {}
        for k in keys:
            vals = [r[k] for r in results if r[k] is not None]
            if vals:
                summary[k] = statistics.median(vals)
    else:
        summary = results[0]
    print(json.dumps({"binary": args.binary, "trials": len(results), "median": summary, "runs": results}, indent=2))


if __name__ == "__main__":
    main()
