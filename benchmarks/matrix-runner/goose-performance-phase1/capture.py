"""Capture the warm SF10 Parquet queries and verify every returned cell."""
import argparse
import decimal
import gzip
import hashlib
import json
import math
import os
import re
import shutil
import signal
import subprocess
import tempfile
from pathlib import Path


def file_hash(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def matches(value, expected):
    if isinstance(expected, dict):
        if "decimal" in expected:
            return decimal.Decimal(str(value)) == decimal.Decimal(expected["decimal"])
        if "date" in expected:
            return value == expected["date"]
        raise ValueError(f"unknown oracle type {expected}")
    if isinstance(expected, float):
        return isinstance(value, (int, float)) and math.isclose(value, expected, rel_tol=1e-10, abs_tol=1e-9)
    return value == expected


def check_answer(answer_path, oracle_path):
    with gzip.open(oracle_path, "rt") as stream:
        expected = json.load(stream)
    actual = json.loads(answer_path.read_text())["rows"]
    if len(actual) != len(expected):
        raise ValueError(f"row count {len(actual)} vs {len(expected)}")
    for index, (row, ref) in enumerate(zip(actual, expected)):
        if len(row) != len(ref) or not all(matches(a, b) for a, b in zip(row, ref)):
            raise ValueError(f"row {index}: {row!r} vs {ref!r}")
    return len(actual)


def used_files(sql, files):
    return {name: path for name, path in files.items()
            if re.search(rf"\b{re.escape(name)}\b", sql, re.I)}


def direct_sql(sql, files):
    sources = []
    for name, path in files.items():
        escaped = str(path).replace("'", "''")
        sources.append(f"{name} AS (SELECT * FROM read_parquet('{escaped}'))")
    match = re.match(r"WITH\s+", sql, re.I)
    prefix = ",\n".join(sources)
    return "WITH " + prefix + (",\n" + sql[match.end():] if match else "\n" + sql)


def warm(files):
    # Sequential reads populate the kernel page cache without touching engine caches.
    buffer = bytearray(4 * 1024 * 1024)
    for path in files:
        with path.open("rb", buffering=0) as stream:
            while stream.readinto(buffer):
                pass



MIN_FREE_BYTES = 12 * 1024**3


def capture_query(argv, log, disk):
    # The sampler launches a separate SQL child. Stop the entire capture if
    # spill or retained samples exhaust the shared volume's working space.
    with subprocess.Popen(argv, stdout=log, stderr=subprocess.STDOUT, start_new_session=True) as process:
        while True:
            try:
                status = process.wait(timeout=0.5)
            except subprocess.TimeoutExpired:
                if shutil.disk_usage(disk).free >= MIN_FREE_BYTES:
                    continue
                try:
                    os.killpg(process.pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    os.killpg(process.pid, signal.SIGKILL)
                    process.wait()
                raise OSError("capture stopped at the shared-disk reserve")
            if status:
                raise subprocess.CalledProcessError(status, argv)
            return

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--revision", required=True)
    parser.add_argument("--data", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--queries", nargs="*")
    args = parser.parse_args()
    args.out.mkdir(parents=True, exist_ok=True)
    data = args.data.resolve()
    query_file = data / "queries.json"
    queries = json.loads(query_file.read_text())
    files = {f.stem: f for f in sorted(data.glob("*.parquet"))}
    binary = args.binary.resolve()
    manifest = {"revision": args.revision, "binary_sha256": file_hash(binary),
                "queries_sha256": file_hash(query_file), "threads": 8, "memory_mib": 1536,
                "files": {name: file_hash(f) for name, f in files.items()}}
    manifest_path = args.out / "manifest.json"
    if manifest_path.exists() and json.loads(manifest_path.read_text()) != manifest:
        raise ValueError("the output directory belongs to another build or dataset")
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n")
    for name in args.queries or sorted(queries):
        dest = args.out / name
        dest.mkdir(exist_ok=True)
        if (dest / "verified.json").exists():
            continue
        if shutil.disk_usage(args.out).free < MIN_FREE_BYTES:
            raise OSError("under 12 GiB free before capture")
        sql = queries[name].strip()
        sql_file = dest / "input.sql"
        inputs = used_files(sql, files)
        sql_file.write_text(direct_sql(sql, inputs) + "\n")
        warm(inputs.values())
        capture = dest / "capture"
        if capture.exists():
            raise ValueError(f"previous run in {capture}; preserve and inspect it before retrying")
        # Scratch contains transient spill and file cache. Each query gets an
        # empty directory and the raw captures and answers live outside it.
        with tempfile.TemporaryDirectory(dir=dest, prefix="scratch-") as scratch, (dest / "capture.log").open("w") as output:
            capture_query([str(binary), "profile", "--file", str(sql_file), "--threads", "8",
                           "--memory-limit", "1536MiB", "--scratch-dir", str(scratch),
                           "--out", str(capture)], output, args.out)
        count = check_answer(capture / "result.json", data / "oracle" / f"{name}.json.gz")
        profile = json.loads((capture / "profile.json").read_text())
        record = {"rows": count, "query_wall_ns": profile["query_wall_ns"],
                  "dropped_intervals": profile["dropped_intervals"], "sql_sha256": file_hash(sql_file)}
        (dest / "verified.json").write_text(json.dumps(record, indent=2) + "\n")
        print(name, record, flush=True)


if __name__ == "__main__":
    main()
