"""Run one robustness-matrix cell under the shared timing lock.

Records the environment the review asked for (machine, cores, memory, GooseDB
commit, reference version, CPU affinity, 1-minute load before and after), waits
until the machine is quiet, then runs Skyzh's paired.py pinned to the timing
cores with --timing-lock so a concurrent compile or benchmark cannot pollute the
numbers.

Usage:
  python3 run_cell.py --cell sf10-base --data ~/tpch/sf10-base --out ~/tpch/out/sf10-base \
      --revision <goose commit> [--sources parquet] [--statements <dir>] \
      [--cores 4-11] [--lock /tmp/skyzh-goose-perf-1000.lock] [--max-load 1.0]
"""
import argparse
import hashlib
import json
import os
import platform
import shutil
import subprocess
import sys
import time

LOADAVG = "/proc/loadavg"


def load1():
    with open(LOADAVG) as fh:
        return float(fh.read().split()[0])


def memory_gib():
    with open("/proc/meminfo") as fh:
        for line in fh:
            if line.startswith("MemTotal:"):
                return round(int(line.split()[1]) / 1024 / 1024, 1)
    return None


def disk_free_gib(path):
    usage = shutil.disk_usage(path)
    return round(usage.free / 1024**3, 1)


def library_sha256():
    """Digest of the engine library, so a cell can be tied to a build."""
    path = os.environ.get("GOOSE_LIB_PATH")
    if not path or not os.path.exists(path):
        return None
    digest = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def waits_and_loads(samples_path):
    """How many times a block waited for a quiet machine, and the loads it saw."""
    if not os.path.exists(samples_path):
        return {"waits": 0, "loads": []}
    loads = []
    with open(samples_path) as fh:
        for line in fh:
            try:
                record = json.loads(line)
            except json.JSONDecodeError:
                continue
            if record.get("event") == "waiting":
                loads.append(record.get("load1"))
    return {"waits": len(loads), "loads": loads}


def environment(args):
    return {
        "cell": args.cell,
        "paired_args": args.paired_arg,
        "host": platform.node(),
        "kernel": platform.release(),
        "cpu": platform.processor() or platform.machine(),
        "cores": os.cpu_count(),
        "affinity": args.cores,
        "memory_gib": memory_gib(),
        "goose_revision": args.revision,
        "goose_lib": os.environ.get("GOOSE_LIB_PATH"),
        "library_sha256": library_sha256(),
        "duckdb": subprocess.run([args.python, "-c", "import duckdb; print(duckdb.__version__)"],
                                 capture_output=True, text=True).stdout.strip(),
        "data": str(args.data),
        "disk_free_gib": disk_free_gib(str(args.data)),
        "timing_lock": str(args.lock),
        "statements_dir": args.statements,
        "started_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    }


def wait_for_quiet(max_load, timeout_s):
    """Waits until the 1-minute load is below the threshold, as agreed in review."""
    start = time.monotonic()
    while True:
        value = load1()
        if value < max_load:
            return value
        if time.monotonic() - start > timeout_s:
            raise SystemExit(f"machine stayed busy: 1-minute load {value:.2f} >= {max_load}")
        print(f"waiting: 1-minute load {value:.2f}", flush=True)
        time.sleep(30)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--cell", required=True)
    ap.add_argument("--data", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--revision", required=True)
    ap.add_argument("--python", default=sys.executable)
    ap.add_argument("--paired", default=os.path.expanduser("~/tpch/goose-sf10-end-to-end/paired.py"))
    ap.add_argument("--iceberg", default="")
    ap.add_argument("--rich", default="")
    ap.add_argument("--statements", default="", help="Per-cell statements directory (forwarded to paired.py)")
    ap.add_argument("--paired-arg", action="append", default=[],
                    help="Extra argument forwarded to paired.py (repeatable)")
    ap.add_argument("--cores", default="4-11")
    ap.add_argument("--lock", default="/tmp/skyzh-goose-perf-1000.lock")
    ap.add_argument("--max-load", type=float, default=1.0)
    ap.add_argument("--max-wait-hours", type=float, default=6.0)
    args = ap.parse_args()

    os.makedirs(args.out, exist_ok=True)
    env = environment(args)
    env["load1_before"] = wait_for_quiet(args.max_load, args.max_wait_hours * 3600)
    with open(os.path.join(args.out, "environment.json"), "w") as fh:
        json.dump(env, fh, indent=2)
    print("environment:", json.dumps(env), flush=True)

    if not args.statements:
        forwarded = args.paired_arg
        if "--statements" in forwarded:
            index = forwarded.index("--statements")
            if index + 1 < len(forwarded):
                args.statements = forwarded[index + 1]
    command = [
        "taskset", "-c", args.cores,
        args.python, args.paired,
        "--data", args.data,
        "--iceberg", args.iceberg or args.data,
        "--rich", args.rich or args.data,
        "--out", args.out,
        "--revision", args.revision,
        "--timing-lock", args.lock,
    ]
    if args.statements:
        command.extend(["--statements", args.statements])
    elif any(a == "--statements" for a in args.paired_arg):
        index = args.paired_arg.index("--statements")
        if index + 1 < len(args.paired_arg):
            args.statements = args.paired_arg[index + 1]
    command.extend(args.paired_arg)
    print("running:", " ".join(command), flush=True)
    code = subprocess.call(command)

    # Evidence that the timed statements are this cell's: the catalog's digest and,
    # per file, the digest paired.py executes for both engines (it forwards the same
    # --statements directory to every child).
    if args.statements:
        catalog = os.path.join(args.statements, "statements.json")
        if os.path.exists(catalog):
            raw = open(catalog, "rb").read()
            entry = json.loads(raw)
            env["statements"] = {
                "catalog": catalog,
                "catalog_sha256": hashlib.sha256(raw).hexdigest(),
                "data": entry.get("data"),
                "source": entry.get("source"),
                "files": len(entry.get("sha256", {})),
                "first_hashes": dict(sorted(entry.get("sha256", {}).items())[:3]),
            }
            if os.path.abspath(entry.get("data", "")) != os.path.abspath(args.data):
                raise SystemExit("statements were generated for a different dataset")
        else:
            env["statements"] = {"catalog": catalog, "missing": True}

    wait_info = waits_and_loads(os.path.join(args.out, "samples.jsonl"))
    env["block_waits"] = wait_info
    env["load1_after"] = load1()
    env["finished_utc"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    env["exit_code"] = code
    with open(os.path.join(args.out, "environment.json"), "w") as fh:
        json.dump(env, fh, indent=2)
    print("finished with", code, "load after:", env["load1_after"], flush=True)
    return code


if __name__ == "__main__":
    sys.exit(main())
