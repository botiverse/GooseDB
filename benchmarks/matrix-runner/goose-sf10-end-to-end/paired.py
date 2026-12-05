"""Paired cold and immediately repeated SQL-to-fetchall timings on local SF10 files."""
import argparse
import fcntl
import gzip
import hashlib
import json
import os
import platform
import resource
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT/"goose-iceberg-path"))
from diagnose import inputs
sys.path.insert(0, str(ROOT/"goose-b1"))
from run import bind_sources, encode, evict, same

TABLES = ("region", "nation", "supplier", "customer", "part", "partsupp", "orders", "lineitem")


def parquet_paths(data, table):
    """The table's files, for a single-file cell or a split layout."""
    single = data / (table + ".parquet")
    if single.exists():
        return [single]
    return sorted(data.glob(table + "-*.parquet"))


def parquet_only_statement(data, sql):
    """Local adaption: a Parquet-only cell has no Iceberg snapshot to expand from.

    A split layout (thousands of small files) is read with a glob so the same
    statement works for every layout variant.
    """
    import re

    sources = {}
    for table in TABLES:
        if not re.search(rf"\b{table}\b", sql, re.I):
            continue
        paths = parquet_paths(data, table)
        if len(paths) == 1:
            sources[table] = ("read_parquet", str(paths[0]))
        else:
            sources[table] = ("read_parquet", str(data / (table + "-*.parquet")))
    return bind_sources(sql, sources)


def trial(args):
    query = json.loads((args.data/"queries.json").read_text())[args.query]
    has_keys = args.source == "iceberg-with-keys"
    iceberg_dir = args.rich if has_keys else args.iceberg
    if args.source == "parquet" and not (args.data / "iceberg.json").exists():
        statement = parquet_only_statement(args.data, query)
    else:
        statement, _ = inputs(args.data, iceberg_dir, args.source, query)
    if args.statements:
        statement = (args.statements / args.source / (args.query + ".sql")).read_text()
    with gzip.open(args.data/"oracle"/(args.query+".json.gz"),"rt") as f:
        oracle = json.load(f)
    files = list(args.data.glob("*.parquet"))
    if args.source != "parquet":
        files.extend(p for p in (args.iceberg/"warehouse").rglob("*") if p.is_file() and p.suffix != ".parquet")
    if has_keys:
        files.extend(args.rich.glob("*.puffin"))
        files.extend(args.rich.glob("*.metadata.json"))
    if args.engine == "goose":
        import pygoose
    else:
        import duckdb
    cache = evict(files)
    t = time.perf_counter_ns()
    if args.engine == "goose":
        db = pygoose.connect(memory_limit_bytes=1536<<20, num_threads=8, scratch_dir=str(args.scratch))
    else:
        db = duckdb.connect(config={"threads":8,"memory_limit":"1536MiB","temp_directory":str(args.scratch)})
        if args.source != "parquet":
            db.execute("LOAD iceberg")
    setup_ns = time.perf_counter_ns()-t
    with db:
        for phase in ("cold","warm"):
            t=time.perf_counter_ns()
            rows=db.sql(statement).fetchall()
            elapsed=time.perf_counter_ns()-t
            normalized=json.loads(json.dumps(rows, default=encode))
            if not same(normalized,oracle):
                raise ValueError(f"typed reference result differs in {args.query}, {phase}")
            # Local adaption: record spill bytes so a cell can show zero-spill.
            spilled=None
            if args.engine=="goose":
                try:
                    spilled=db.progress().get("spilled_bytes")
                except Exception:
                    spilled=None
            print(json.dumps(dict(block=args.block, query=args.query, engine=args.engine, source=args.source,
                                  phase=phase, elapsed_ns=elapsed, setup_ns=setup_ns, cache=cache if phase=="cold" else None,
                                  rows=len(rows), verified=True, spilled_bytes=spilled,
                                  rss_kib=resource.getrusage(resource.RUSAGE_SELF).ru_maxrss)),flush=True)


def guarded_pair_member(args, source, name, engine, block):
    with tempfile.TemporaryDirectory(dir=args.out,prefix="scratch-") as scratch:
        cmd=[sys.executable, __file__, "--data",str(args.data),"--iceberg",str(args.iceberg),"--out",str(args.out),
             "--revision",args.revision, "--rich",str(args.rich),"--scratch",scratch, "--engine",engine,"--source",source,"--query",name,"--block",str(block)]
        start_trial = time.monotonic()
        if args.statements:
            cmd.extend(["--statements", str(args.statements)])
        with subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as child:
            reason=None
            while True:
                try:
                    stdout, stderr=child.communicate(timeout=.12)
                    break
                except subprocess.TimeoutExpired:
                    if shutil.disk_usage(args.out).free < 12 * 1024**3:
                        reason="scratch floor 12 GiB"
                    elif time.monotonic() - start_trial > 150:
                        reason="trial exceeded 150 seconds"
                    if reason:
                        child.kill()
                        stdout,stderr=child.communicate()
                        break
            records=[json.loads(line) for line in stdout.splitlines() if line.strip()]
            if child.returncode or reason or len(records)!=2:
                records.append(dict(engine=engine,source=source,query=name,block=block,error=reason or stderr[-1600:] or str(child.returncode)))
            return records


if __name__=="__main__":
    ap=argparse.ArgumentParser(description=__doc__)
    for k in ("data","iceberg","rich","out"):
        ap.add_argument("--"+k,type=Path,required=True)
    ap.add_argument("--revision",required=True)
    ap.add_argument("--source",choices=("parquet","iceberg","iceberg-with-keys"))
    ap.add_argument("--engine",choices=("goose","duckdb"))
    ap.add_argument("--query")
    ap.add_argument("--queries", nargs="+", help="Collect the named queries in their original block positions")
    ap.add_argument("--statements", type=Path, help="Directory of exact SQL files grouped by source")
    ap.add_argument("--block",type=int)
    ap.add_argument("--scratch",type=Path)
    ap.add_argument("--timing-lock",type=Path,required=False)
    ap.add_argument("--max-load",type=float,default=1.0,
                    help="Wait for this 1-minute load before each block (local adaption)")
    ap.add_argument("--sources",default="parquet,iceberg,iceberg-with-keys",
                    help="Comma-separated subset of sources to run")
    ap.add_argument("--blocks",type=int,default=4)
    ap.add_argument("--only-block",type=int,help="Collect a single original block in its original order")
    args=ap.parse_args()
    if args.only_block is not None and args.only_block not in range(args.blocks):
        ap.error("--only-block must be in [0, --blocks)")
    if args.engine:
        trial(args)
        sys.exit()
    import duckdb
    args.out.mkdir(exist_ok=True,parents=True)
    lib=Path(os.environ["GOOSE_LIB_PATH"])
    manifest=dict(revision=args.revision,library_sha256=hashlib.file_digest(lib.open("rb"),"sha256").hexdigest(),
                  duckdb=duckdb.__version__,threads=8,memory_mib=1536,blocks=args.blocks,affinity=sorted(os.sched_getaffinity(0)),
                  kernel=platform.release(),cpu=Path("/proc/cpuinfo").read_text().split("model name")[1].splitlines()[0].strip(": \t"),
                  sql_hash=hashlib.sha256((args.data/"queries.json").read_bytes()).hexdigest(),
                  parquet={p.name:p.stat().st_size for p in args.data.glob("*.parquet")})
    selected_sources=tuple(args.sources.split(","))
    # Local adaption: a Parquet-only cell has no Iceberg snapshot to record.
    if "iceberg" in selected_sources:
        manifest["iceberg"]=json.loads((args.iceberg/"iceberg.json").read_text())
    if "iceberg-with-keys" in selected_sources:
        manifest["iceberg_with_keys"]=json.loads((args.rich/"iceberg.json").read_text())
    manifest_path=args.out/"manifest.json"
    if args.statements:
        manifest["statement_sha256"] = {
            str(path.relative_to(args.statements)): hashlib.sha256(path.read_bytes()).hexdigest()
            for source in selected_sources
            for path in sorted((args.statements/source).glob("*.sql"))
        }
        expected = 22 * len(selected_sources)
        if len(manifest["statement_sha256"]) != expected:
            raise ValueError(f"Expected exact SQL for 22 queries across {len(selected_sources)} sources")
    if manifest_path.exists() and json.loads(manifest_path.read_text())!=manifest:
        sys.exit("existing manifest differs")
    manifest_path.write_text(json.dumps(manifest,indent=2)+"\n")
    samples=args.out/"samples.jsonl"
    prior=[json.loads(line) for line in samples.read_text().splitlines()] if samples.exists() else []
    finished={(r["block"],r["query"],r["engine"],r["source"]) for r in prior if r.get("phase")=="warm" or "error" in r}
    names=sorted(json.loads((args.data/"queries.json").read_text()))
    if args.queries and not set(args.queries).issubset(names):
        ap.error("Unknown query in --queries")
    with samples.open("a",buffering=1) as log, (args.timing_lock or (args.out/"timing.lock")).open("a") as timing_lock:
        for block in (range(args.blocks) if args.only_block is None else (args.only_block,)):
            # Local adaption: the lock only guarantees exclusion from other timed runs;
            # anything else that starts later still pollutes a block, so each block waits
            # for a quiet machine first.
            while True:
                load1=float(Path("/proc/loadavg").read_text().split()[0])
                if load1 < args.max_load:
                    break
                print(json.dumps(dict(event="waiting", block=block, load1=load1)),file=log)
                time.sleep(30)
            for i,name in enumerate(names):
                if args.queries and name not in args.queries:
                    continue
                sources=tuple(args.sources.split(","))
                if all((block,name,engine,source) in finished for source in sources for engine in ("goose","duckdb")):
                    continue
                fcntl.flock(timing_lock,fcntl.LOCK_EX)
                shift=(block+i)%len(sources)
                for source in sources[shift:]+sources[:shift]:
                    for engine in (("goose","duckdb") if (block+i+sources.index(source))%2==0 else ("duckdb","goose")):
                        if (block,name,engine,source) in finished:
                            continue
                        for row in guarded_pair_member(args,source,name,engine,block):
                            print(json.dumps(row),file=log)
                            if "error" in row:
                                print("Error:",row,flush=True)
                                if row["error"]=="scratch floor 12 GiB":
                                    sys.exit("scratch floor reached; preserve results and restore space")
                fcntl.flock(timing_lock,fcntl.LOCK_UN)
                # Let other profilers waiting on the same files enter between complete sets.
                time.sleep(0.10)
                print("completed",block+1,name,flush=True)
