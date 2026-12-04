"""One pinned Iceberg SF10 fixture per runner. The reference reads its Parquet files."""
import json
import os
import re
import select
import subprocess
import sys
import tempfile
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
        cold, hot = [execute(child, "EXPLAIN ANALYZE VERBOSE " + query_text, True) for _ in range(2)]
        time.sleep(30)
        idle = int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(child.pid)])) * 1024
        assert execute(child, query_text) == expected
        child.stdin.close()
        _, status, usage = os.wait4(child.pid, 0)
        child.returncode = os.waitstatus_to_exitcode(status)
        assert child.returncode == 0
        print(json.dumps(dict(binary=Path(binary).name, cold_s=cold, hot_s=hot,
                              idle30_rss_bytes=idle, rows=len(expected),
                              peak_rss_bytes=usage.ru_maxrss*(1 if darwin else 1024))), flush=True)


if sys.argv[2] == "prepare":
    prepare()
else:
    measure(sys.argv[2])
