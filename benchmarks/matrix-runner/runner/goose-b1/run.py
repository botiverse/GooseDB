"""Run each engine on identical files. Emit every sample, including failures and noisy groups."""
import argparse
import ctypes
import datetime
import decimal
import fcntl
import gzip
import hashlib
import json
import math
import mmap
import os
import platform
import re
import random
import resource
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

# Explicit tie breakers for comparable answers on non-unique LIMIT boundaries.
CLICK_TIES = {
    8:"AdvEngineID",9:"RegionID",10:"RegionID",11:"MobilePhoneModel",12:"MobilePhone,MobilePhoneModel",
    13:"SearchPhrase",14:"SearchPhrase",15:"SearchEngineID,SearchPhrase",16:"UserID",
    17:"UserID,SearchPhrase",18:"UserID,SearchPhrase",19:"UserID,m,SearchPhrase",
    22:"SearchPhrase",23:"SearchPhrase",24:"WatchID",25:"SearchPhrase",28:"CounterID",29:"k",
    31:"SearchEngineID,ClientIP",32:"WatchID,ClientIP",33:"WatchID,ClientIP",34:"URL",35:"URL",
    36:"ClientIP",37:"URL",38:"Title",39:"URL",40:"TraficSourceID,SearchEngineID,AdvEngineID,Src,Dst",
    41:"URLHash,EventDate",42:"WindowClientWidth,WindowClientHeight",
}


def sql_text(args, engine):
    sql = json.loads((args.data/"queries.json").read_text())[args.query].strip().rstrip(";")
    if args.suite == "clickbench":
        i = int(args.query[1:])
        if args.variant == "stable" and i in CLICK_TIES:
            order = (" ORDER BY " if "ORDER BY" not in sql else ", ") + CLICK_TIES[i]
            start = sql.find(" LIMIT ")
            sql = sql[:start] + order + sql[start:] if start >= 0 else sql + order
        if engine == "goose":
            sql = sql.replace("STRLEN(", "OCTET_LENGTH(")
    return sql


def fixture(args):
    if args.suite == "iceberg":
        tables=json.loads((args.data/"iceberg.json").read_text())
        files={Path(v["data"]) for v in tables.values()}
        for meta in tables.values():
            files.update(Path(meta["metadata"]).parent.glob("*"))
        return sorted(p for p in files if p.is_file()), {k:("iceberg_scan",v["metadata"]) for k,v in tables.items()}
    mapping=args.data/"table-files.json"
    if mapping.is_file():
        patterns=json.loads(mapping.read_text())
        files=sorted({p for pattern in patterns.values() for p in args.data.glob(pattern)})
        return files, {name:("read_parquet",str(args.data/pattern)) for name,pattern in patterns.items()}
    return sorted(args.data.glob("*.parquet")), {}


def bind_sources(sql, sources):
    if not sources:
        return sql
    bindings=[]
    for name,(fn,path) in sources.items():
        if not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*",name):
            raise ValueError(f"Invalid table name {name}")
        escaped=path.replace("'","''")
        bindings.append(f"{name} AS (SELECT * FROM {fn}('{escaped}'))")
    prefix=", ".join(bindings)
    match=re.match(r"(?i)^WITH\s+",sql)
    return "WITH "+prefix+", "+sql[match.end():] if match else "WITH "+prefix+" "+sql


def encode(v):
    if isinstance(v, decimal.Decimal):
        return {"decimal":str(v)}
    if isinstance(v, datetime.datetime):
        return {"datetime":v.isoformat()}
    if isinstance(v, datetime.date):
        return {"date":v.isoformat()}
    if isinstance(v, bytes):
        return {"bytes":v.hex()}
    raise TypeError(type(v).__name__)


def same(x, y):
    if isinstance(x, list) and isinstance(y, list):
        return len(x)==len(y) and all(same(a,b) for a,b in zip(x,y))
    if isinstance(x, dict) and set(x)=={"decimal"}:
        x = decimal.Decimal(x["decimal"])
    if isinstance(y, dict) and set(y)=={"decimal"}:
        y = decimal.Decimal(y["decimal"])
    if x == y:
        return True
    if isinstance(x, float) or isinstance(y, float):
        if isinstance(x,(int,float,decimal.Decimal)) and isinstance(y,(int,float,decimal.Decimal)):
            return math.isclose(x,y,rel_tol=1e-10,abs_tol=1e-9) or (math.isnan(x) and math.isnan(y))
    return False


def evict_once(files):
    libc = ctypes.CDLL(None, use_errno=True)
    resident, pages = 0, 0
    for p in files:
        with p.open("rb") as f:
            size = os.fstat(f.fileno()).st_size
            if not size:
                continue
            os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
            n = (size + mmap.PAGESIZE - 1) // mmap.PAGESIZE
            vec = (ctypes.c_ubyte * n)()
            with mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_COPY) as buf:
                addr = ctypes.addressof(ctypes.c_char.from_buffer(buf))
                if libc.mincore(ctypes.c_void_p(addr), ctypes.c_size_t(size), vec):
                    raise OSError(ctypes.get_errno(), "mincore")
            resident += bytes(vec).count(b"\x01")
            pages += n
    return {"resident_pages":resident,"data_pages":pages,"fully_evicted":resident==0 and pages>0}


def evict(files):
    for attempt in range(6):
        result = evict_once(files)
        if result["fully_evicted"]:
            break
        time.sleep(.02 * (attempt + 1))
    return {**result, "attempts":attempt + 1}


# The archived 3d08aba baseline predates cardinality certificates and the SDK rename.
ARCHIVED_BASELINE = "3d08abac0e9ebe7fbdd356b0cb47f6d05e49de39"


def goose_connection(args, scratch):
    if args.sha in (ARCHIVED_BASELINE, ARCHIVED_BASELINE[:7]):
        import brisk as sdk
    else:
        try:
            import pygoose as sdk
        except ModuleNotFoundError as exc:
            if exc.name != "pygoose":
                raise
            # Historical environments contain the SDK under its pre-release name.
            import goose as sdk
    return sdk.connect(workspace="mount data directory " + json.dumps(str(args.data)) + "; use data",
                       memory_limit_bytes=args.mib << 20, num_threads=args.threads, scratch_dir=scratch)


def certificate_result(plan):
    totals = re.findall(r"^bound_violations=(\d+)$", plan, re.MULTILINE)
    if len(totals) != 1:
        raise ValueError("Expected one bound_violations counter in EXPLAIN ANALYZE VERBOSE")
    return {"bound_violations": int(totals[0]),
            "violating_operators": [line for line in plan.splitlines() if re.search(r"\bwithin_bound=false\b", line)]}


def check_bounds(args):
    _, sources = fixture(args)
    sql = bind_sources(sql_text(args, "goose"), sources)
    with goose_connection(args, str(args.scratch)) as db:
        rows = db.sql("EXPLAIN ANALYZE VERBOSE " + sql).fetchall()
    result = certificate_result("\n".join(str(cell) for row in rows for cell in row))
    print(json.dumps(result), flush=True)
    return int(bool(result["bound_violations"] or result["violating_operators"]))


def one(args):
    files, sources = fixture(args)
    if args.engine == "duckdb":
        import duckdb
    sql = bind_sources(sql_text(args,args.engine),sources)
    with tempfile.TemporaryDirectory(dir=args.scratch or args.output) as scratch:
        cache = evict(files)
        begin = time.perf_counter_ns()
        if args.engine == "goose":
            db = goose_connection(args, scratch)
        else:
            db = duckdb.connect(config={"threads":args.threads,"memory_limit":f"{args.mib}MiB","temp_directory":scratch})
            if not sources:
                for f in files:
                    db.read_parquet(str(f)).create_view(f.stem)
            if args.suite == "iceberg":
                db.execute("LOAD iceberg")
        setup = (time.perf_counter_ns()-begin)/1e6
        with db:
            for rep in range(1+args.warm):
                phase="cold" if rep==0 else "warm"
                r=dict(engine=args.engine,query=args.query,block=args.block,phase=phase,rep=rep,
                       variant=args.variant,cache=cache if phase=="cold" else None,setup_ms=setup if phase=="cold" else 0)
                t=time.perf_counter_ns()
                try:
                    rows=db.sql(sql).fetchall()
                    r["ms"]=(time.perf_counter_ns()-t)/1e6
                    if args.engine=="goose":
                        r["progress"]=db.progress()
                    payload=json.dumps(rows,default=encode,separators=(",",":"),ensure_ascii=False).encode()
                    r["rows"]=len(rows)
                    r["sha256"]=hashlib.sha256(payload).hexdigest()
                    answer=args.output/"answers"/f"{args.query}-{args.engine}-{args.block}-{phase}-{rep}.json.gz"
                    answer.write_bytes(gzip.compress(payload,mtime=0))
                except Exception as e:
                    r["error"]=str(e)
                r["peak_rss_kib"]=resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
                print(json.dumps(r),flush=True)
                if "error" in r:
                    break


def columns(records, query, engine, phase):
    rows=[r for r in records if r["query"]==query and r["engine"]==engine and r["phase"]==phase]
    by_block={}
    for r in rows:
        if "ms" in r:
            by_block.setdefault(r["block"],[]).append(r["ms"])
    medians={b:statistics.median(v) for b,v in by_block.items()}
    times=list(medians.values())
    return dict(samples=sum(map(len,by_block.values())),block_medians_ms=medians,
                median_ms=statistics.median(times) if times else None,
                cv_pct=statistics.stdev(times)/statistics.mean(times)*100 if len(times)>1 else None,
                cold_verified=all((r.get("cache") or {}).get("fully_evicted") for r in rows) if rows and phase=="cold" else None,
                errors=[r["error"][:400] for r in rows if "error" in r])


def ratios(result, blocks):
    eligible=[q for q,r in result.items() if r["timing_eligible"]]
    out={"eligible":len(eligible),"total":len(result),"usable":bool(result) and len(eligible)/len(result)>=.8}
    if not eligible:
        return out
    rng=random.Random(20261204)
    for phase in ("warm","cold"):
        pairs=[[math.log(result[q]["goose"][phase]["block_medians_ms"][b]/result[q]["duckdb"][phase]["block_medians_ms"][b])
               for b in range(blocks)] for q in eligible]
        def ratio(indices):
            return math.exp(statistics.mean(statistics.median(row[i] for i in indices) for row in pairs))
        # Resample whole paired blocks, preserving correlated machine conditions across queries.
        draws=sorted(ratio(rng.choices(range(blocks),k=blocks)) for _ in range(2000))
        out[phase]=dict(ratio=ratio(range(blocks)),paired_bootstrap_95pct=[draws[49],draws[1949]])
    return out



def paired_evidence(result, blocks, total):
    rng=random.Random(20261204)
    draws=[rng.choices(range(blocks), k=blocks) for _ in range(3000)]
    report={"blocks":blocks,"total":total,"phases":{}}
    for phase in ("cold","warm"):
        eligible={}
        measured={}
        for q, record in result.items():
            if not record["verified"]:
                continue
            if phase=="cold" and not all(record[e][phase]["cold_verified"] for e in ("goose","duckdb")):
                continue
            a,b=(record[e][phase]["block_medians_ms"] for e in ("goose","duckdb"))
            vals=[a[i]/b[i] for i in range(blocks)]
            median=statistics.median(vals)
            ci=sorted(statistics.median(vals[i] for i in sample) for sample in draws)
            lo,hi=ci[74],ci[2924]
            half=(hi-lo)/(2*median)
            measured[q]=dict(ratio=median,ci95=[lo,hi],relative_half_width=half)
            if half<=.05:
                eligible[q]=vals
        out=dict(eligible=len(eligible),total=total,usable=len(eligible)>=.8*total,
                 queries=measured)
        if out["usable"]:
            def geometric(indices):
                return statistics.geometric_mean(statistics.median(v[i] for i in indices) for v in eligible.values())
            group=sorted(geometric(sample) for sample in draws)
            out.update(geomean=geometric(range(blocks)),ci95=[group[74],group[2924]])
        report["phases"][phase]=out
    return report


def summary(args):
    records=[json.loads(l) for l in (args.output/"samples.jsonl").read_text().splitlines()]
    queries=sorted({r["query"] for r in records})
    result={}
    for q in queries:
        info={e:{p:columns(records,q,e,p) for p in ("cold","warm")} for e in ("goose","duckdb")}
        refs=list((args.output/"answers").glob(f"{q}-duckdb-*-*.json.gz"))
        paths=list((args.output/"answers").glob(f"{q}-*-*-*.json.gz"))
        if refs:
            gold=json.loads(gzip.decompress(refs[0].read_bytes()))
            info["mismatches"]=[p.name for p in paths if not same(json.loads(gzip.decompress(p.read_bytes())),gold)]
        info["verified"]=bool(refs) and not info.get("mismatches") and all(info[e][p]["samples"]==args.blocks*(args.warm if p=="warm" else 1) and not info[e][p]["errors"] for e in ("goose","duckdb") for p in ("cold","warm"))
        info["timing_eligible"]=info["verified"] and all(info[e]["cold"]["cold_verified"] and (info[e]["warm"]["cv_pct"] is not None and info[e]["warm"]["cv_pct"]<=3) for e in ("goose","duckdb"))
        result[q]=info
    names=args.keys or json.loads((args.data/"queries.json").read_text())
    aggregate=paired_evidence(result,args.blocks,len(names)) if args.blocks>=12 else ratios(result,args.blocks)
    (args.output/"ratios.json").write_text(json.dumps(aggregate,indent=2))
    (args.output/"summary.json").write_text(json.dumps(result,indent=2)+"\n")


def guarded_worker(cmd, output, native_guard=None):
    with tempfile.TemporaryDirectory(dir=output) as scratch:
        env = None
        log = Path(scratch) / "guard.csv"
        if native_guard:
            from allocator.guarded import guard_environment
            env = guard_environment(native_guard, log)
            if sys.platform == "linux":
                # The benchmark-only SDK contains both the engine and its sampler.
                env["GOOSE_LIB_PATH"] = str(Path(native_guard).resolve(strict=True))
        with subprocess.Popen(cmd+["--scratch",scratch],text=True,env=env,stdout=subprocess.PIPE,stderr=subprocess.PIPE) as run:
            reason=None
            while True:
                try:
                    stdout,stderr=run.communicate(timeout=.05)
                    break
                except subprocess.TimeoutExpired:
                    try:
                        status=Path(f"/proc/{run.pid}/status").read_text()
                    except FileNotFoundError:
                        continue
                    rss=re.search(r"^VmRSS:\s+(\d+)",status,re.M)
                    rss_ceiling_mib = 3968 if native_guard else 3200
                    if rss and int(rss[1])*1024 > rss_ceiling_mib*(1<<20):
                        reason=f"worker RSS exceeded {rss_ceiling_mib} MiB under the 4 GiB job limit"
                    if shutil.disk_usage(output).free < 12 * 1024**3:
                        reason="scratch floor reached"
                    if reason:
                        run.kill()
                        stdout,stderr=run.communicate()
                        break
            if native_guard:
                if run.returncode == 105:
                    reason = stderr.strip().splitlines()[-1] if stderr.strip() else "native memory ceiling reached"
                if not log.is_file() or not log.stat().st_size:
                    return stdout, stderr + "\nnative memory guard produced no samples", run.returncode or 1, reason
                samples = [line.split(",") for line in log.read_text().splitlines()]
                metric = "jemalloc_allocated" if sys.platform == "linux" else "process_rss"
                if any(len(row) != 3 or row[1] != metric for row in samples):
                    return stdout, stderr + "\nunexpected native guard metric", run.returncode or 1, reason
                peak = max(int(row[2]) for row in samples)
                if run.returncode:
                    return stdout, stderr, run.returncode, reason
                rows = [json.loads(line) for line in stdout.splitlines() if line.strip()]
                for row in rows:
                    row["worker_memory_guard"] = {"metric":metric, "peak_bytes":peak, "limit_bytes":3200<<20}
                stdout = "".join(json.dumps(row)+"\n" for row in rows)
            return stdout, stderr, run.returncode, reason


def validate_certificates(args, queries):
    results = {}
    for query in queries:
        cmd = [sys.executable, __file__, args.suite, str(args.data), str(args.output),
               "--engine", "goose", "--query", query, "--bounds-only", "--sha", args.sha,
               "--threads", str(args.threads), "--mib", str(args.mib)]
        stdout, stderr, code, stop = guarded_worker(cmd, args.output, args.goose_guard)
        try:
            record = json.loads(stdout)
        except (ValueError, TypeError):
            record = {}
        if code or stop or record.get("bound_violations") != 0 or record.get("violating_operators"):
            record["error"] = stop or stderr.strip()[-1200:] or "Cardinality bound validation failed"
        results[query] = record
        (args.output / "bounds.json").write_text(json.dumps(results, indent=2) + "\n")
        if "error" in record:
            raise RuntimeError(f"{query}: {record}")


def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("suite",choices=("clickbench","tpch","tpcds","iceberg"))
    p.add_argument("data",type=Path)
    p.add_argument("output",type=Path)
    p.add_argument("--engine",choices=("goose","duckdb"))
    p.add_argument("--query")
    p.add_argument("--goose-guard", type=Path, default=os.environ.get("B1_GOOSE_GUARD"), help="sample the measured Goose worker using the Linux diagnostic SDK or macOS guard dylib")
    p.add_argument("--bounds-only", action="store_true", help="only run the untimed Goose cardinality certificate checks")
    p.add_argument("--resume",action="store_true")
    p.add_argument("--scratch",type=Path,help=argparse.SUPPRESS)
    p.add_argument("--keys",nargs="+")
    p.add_argument("--warm",type=int,default=1)
    p.add_argument("--blocks",type=int,default=3)
    p.add_argument("--block",type=int,default=0)
    p.add_argument("--threads",type=int,default=8)
    p.add_argument("--mib",type=int,default=1024)
    p.add_argument("--variant",choices=("stable","original"),default="stable")
    p.add_argument("--sha",required=True)
    args=p.parse_args()
    args.data=args.data.resolve()
    args.output=args.output.resolve()
    certificates_available = args.suite != "clickbench" and args.sha not in (ARCHIVED_BASELINE, ARCHIVED_BASELINE[:7])
    if args.bounds_only and (not certificates_available or args.engine == "duckdb"):
        p.error("bounds-only requires a Goose TPC-H, TPC-DS or Iceberg build with cardinality certificates")
    if min(args.blocks,args.warm,args.threads,args.mib)<1:
        p.error("positive blocks, warm samples, threads and memory required")
    if args.engine:
        # Hold this host only for a single trial; an independent bandwidth experiment
        # can take exclusive ownership between trials without interrupting an in-flight query.
        lock = Path(tempfile.gettempdir()) / f"skyzh-goose-perf-{os.getuid()}.lock"
        with lock.open("a") as host:
            fcntl.flock(host,fcntl.LOCK_SH)
            return check_bounds(args) if args.bounds_only else one(args)
    args.output.mkdir(parents=True,exist_ok=True)
    output=args.output/"samples.jsonl"
    if (output.exists() or (args.output/"machine.json").exists()) and not args.resume:
        p.error("use a fresh output directory")
    (args.output/"answers").mkdir(exist_ok=True)
    import duckdb
    files,_=fixture(args)
    machine=dict(kernel=platform.release(),arch=platform.machine(),cpus=len(os.sched_getaffinity(0)),
                 cpu_model=re.search(r"model name\s*:\s*([^\n]+)",Path("/proc/cpuinfo").read_text()).group(1),
                 mem_total=Path("/proc/meminfo").read_text().splitlines()[0],threads=args.threads,
                 mib=args.mib,goose_sha=args.sha,duckdb_version=duckdb.__version__,suite=args.suite,
                 affinity=sorted(os.sched_getaffinity(0)), files={str(f):f.stat().st_size for f in files},variant=args.variant,blocks=args.blocks,warm=args.warm)
    if args.goose_guard:
        guard_path = args.goose_guard.resolve(strict=True)
        with guard_path.open("rb") as guard_file:
            guard_digest = hashlib.file_digest(guard_file, "sha256").hexdigest()
        machine["goose_guard"] = {"sha256":guard_digest, "limit_bytes":3200<<20}
    manifest=args.output/"machine.json"
    if manifest.exists() and json.loads(manifest.read_text())!=machine:
        p.error("resume requires the identical input manifest, affinity and execution settings")
    manifest.write_text(json.dumps(machine,indent=2))
    queries=args.keys or sorted(json.loads((args.data/"queries.json").read_text()))
    if certificates_available:
        validate_certificates(args, queries)
    if args.bounds_only:
        return
    done={}
    unsafe={}
    if output.exists():
        for line in output.read_text().splitlines():
            r=json.loads(line)
            key=(r["engine"],r["query"],r["block"])
            if "resource_stop" in r:
                unsafe[key[:2]]=r["resource_stop"]
            done.setdefault(key,set()).add(r.get("rep"))
    with output.open("a",buffering=1) as log:
        for b in range(args.blocks):
            for idx,q in enumerate(queries):
                engines=("duckdb","goose") if (idx+b)%2==0 else ("goose","duckdb")
                for e in engines:
                    k=(e,q,b)
                    if done.get(k)==set(range(1+args.warm)) or None in done.get(k,set()):
                        continue
                    if done.get(k):
                        raise RuntimeError(f"incomplete saved worker {k}")
                    if (e,q) in unsafe:
                        print(json.dumps(dict(engine=e,query=q,block=b,phase="cold",error="prior resource stop",resource_stop=unsafe[e,q])),file=log)
                        continue
                    cmd=[sys.executable,__file__,args.suite,str(args.data),str(args.output),"--engine",e,"--query",q,
                         "--block",str(b),"--warm",str(args.warm),"--threads",str(args.threads),"--mib",str(args.mib),"--sha",args.sha,"--variant",args.variant]
                    if shutil.disk_usage(args.output).free < 12 * 1024**3:
                        raise RuntimeError("less than 12 GiB free before query")
                    # Parent owns the scratch directory even if the database subprocess exits early.
                    stdout, stderr, returncode, reason = guarded_worker(cmd, args.output, args.goose_guard if e == "goose" else None)
                    log.write(stdout)
                    if returncode:
                        err=dict(engine=e,query=q,block=b,phase="cold",error=reason or stderr[-1200:] or str(returncode))
                        if reason:
                            err["resource_stop"]=reason
                            unsafe[e,q]=reason
                        print(json.dumps(err),file=log)
            summary(args)
    if not all(r["verified"] for r in json.loads((args.output/"summary.json").read_text()).values()):
        return 1


if __name__=="__main__":
    sys.exit(main())
