"""One pinned Iceberg SF10 fixture per runner. The reference reads its Parquet files."""
import json
import os
import re
import select
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

root = Path(sys.argv[1]).resolve()
query = Path(__file__).with_name("q18.sql").read_text().strip().rstrip(";")
names = ("customer", "orders", "lineitem")


def prepare():
    import duckdb
    import pyarrow.parquet as pq
    from pyiceberg.catalog.sql import SqlCatalog

    catalog = SqlCatalog("bench", uri="sqlite:///" + str(root / "catalog.sqlite"),
                         warehouse=(root / "warehouse").as_uri())
    catalog.create_namespace("bench")
    bindings = []
    db = duckdb.connect(config={"memory_limit": "1536MiB", "threads": 4})
    for name in names:
        parquet = root / (name + ".parquet")
        table = catalog.create_table("bench." + name, schema=pq.read_schema(parquet))
        table.add_files([parquet.as_uri()])
        metadata = table.metadata_location.removeprefix("file://")
        bindings.append(f"{name} AS (SELECT * FROM iceberg_scan('{metadata}'))")
        db.execute(f"CREATE VIEW {name} AS SELECT * FROM read_parquet('{parquet}')")
    records = db.execute(query).fetchall()
    (root / "expected.json").write_text(json.dumps(records, default=str))
    (root / "query.sql").write_text("WITH " + ", ".join(bindings) + " " + query)
    (root / "Goosefile").write_text("mount data directory " + json.dumps(str(root)) + "; use data;")


def execute(child, statement, explain=False):
    start = time.monotonic()
    child.stdin.write((statement + ";\n").encode())
    child.stdin.flush()
    response = bytearray()
    while select.select([child.stdout], [], [], 300)[0]:
        chunk = os.read(child.stdout.fileno(), 65536)
        if not chunk:
            raise RuntimeError(f"query child exited: {child.poll()}")
        response.extend(chunk)
        if explain and re.search(rb"(?m)^Output rows: [0-9]+\s*\Z", response):
            assert re.search(rb"(?m)^bound_violations=0$", response)
            return round(time.monotonic()-start, 3)
        if not explain and response.rstrip().endswith(b"}"):
            try:
                return json.loads(response)["rows"]
            except json.JSONDecodeError:
                pass
    raise TimeoutError("no query output")


def timed_profile(child, sql, darwin):
    """Linux resets process VmHWM. On macOS also retain wait4 as a hard upper bound."""
    if not darwin:
        status = Path(f"/proc/{child.pid}/status")
        Path(f"/proc/{child.pid}/clear_refs").write_text("5")
        elapsed = execute(child, sql, True)
        high = re.search(r"^VmHWM:\s+(\d+) kB$", status.read_text(), re.M)
        return elapsed, int(high.group(1)) * 1024
    import ctypes
    libproc = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True)
    # struct proc_taskinfo begins with virtual size and resident size (both u64).
    fields = (ctypes.c_uint64 * 32)()
    pid_task_info = 4
    def resident():
        n = libproc.proc_pidinfo(child.pid, pid_task_info, 0, ctypes.byref(fields), ctypes.sizeof(fields))
        if n < 16:
            raise OSError(ctypes.get_errno(), "proc_pidinfo")
        return fields[1]
    high = resident()
    finished = threading.Event()
    failures = []
    def sample():
        nonlocal high
        try:
            while not finished.wait(0.005):
                high = max(high, resident())
        except Exception as exc:
            failures.append(exc)
    thread = threading.Thread(target=sample)
    thread.start()
    try:
        elapsed = execute(child, sql, True)
    finally:
        finished.set()
        thread.join()
    if failures:
        raise failures[0]
    return elapsed, max(high, resident())


def measure(binary):
    darwin = sys.platform == "darwin"
    query_text = (root / "query.sql").read_text()
    expected = json.loads((root / "expected.json").read_text())
    if darwin:
        subprocess.run(["sudo", "-n", "purge"], check=True)
    else:
        for path in [*root.glob("*.parquet"), *root.rglob("*.avro"), *root.rglob("*.metadata.json")]:
            with path.open("rb") as f:
                os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
    with tempfile.TemporaryDirectory(dir=root) as scratch, subprocess.Popen(
        [binary, "sql", "--threads", "8", "--memory-limit", "1536MiB",
         "--scratch-dir", scratch, "--format", "json", "-w", root / "Goosefile"],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE
    ) as child:
        assert execute(child, "select 1") == [[1]]
        sql = "EXPLAIN ANALYZE VERBOSE " + query_text
        cold, cold_peak = timed_profile(child, sql, darwin)
        hot, hot_peak = timed_profile(child, sql, darwin)
        time.sleep(30)
        idle = int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(child.pid)])) * 1024
        assert execute(child, query_text) == expected
        child.stdin.close()
        _, status, usage = os.wait4(child.pid, 0)
        child.returncode = os.waitstatus_to_exitcode(status)
        assert child.returncode == 0
        print(json.dumps(dict(binary=Path(binary).name, cold_s=cold, hot_s=hot,
                              block=int(sys.argv[3]), warm_peak_bytes=hot_peak, cold_peak_bytes=cold_peak,
                              peak_method="proc_pidinfo_5ms" if darwin else "VmHWM",
                              idle30_rss_bytes=idle, rows=len(expected),
                              peak_rss_bytes=max(cold_peak, hot_peak, usage.ru_maxrss*(1 if darwin else 1024)))), flush=True)


if sys.argv[2] == "prepare":
    prepare()
else:
    measure(sys.argv[2])
