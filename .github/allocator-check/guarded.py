"""Run one benchmark CLI with its platform-native B1 memory guard attached."""
import argparse
from pathlib import Path
import os
import subprocess
import sys

def guard_environment(library, log, limit=3200 << 20):
    library, log = Path(library).resolve(strict=True), Path(log).resolve()
    if limit <= 0 or log.exists():
        raise ValueError("positive limit and fresh log required")
    key = {"darwin":"DYLD_INSERT_LIBRARIES","linux":"LD_PRELOAD"}[sys.platform]
    existing = os.environ.get(key)
    return {**os.environ, key:str(library) + ((":" + existing) if existing else ""),
            "B1_GUARD_LOG":str(log), "B1_GUARD_BYTES":str(limit)}

if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("--library", required=True)
    p.add_argument("--log", required=True, type=Path)
    p.add_argument("--limit", type=int, default=3200 << 20)
    p.add_argument("command", nargs=argparse.REMAINDER)
    args = p.parse_args()
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not command: p.error("a benchmark command is required")
    rc = subprocess.run(command, env=guard_environment(args.library, args.log, args.limit)).returncode
    if rc == 0 and (not args.log.is_file() or args.log.stat().st_size == 0):
        raise RuntimeError("child completed without a memory sample")
    sys.exit(rc if rc >= 0 else 128 - rc)
