"""Re-measure Q09 and Q21 with separate 150-second budgets on the original cold/warm connection."""
import fcntl
import gzip
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parent
DATA = ROOT / "parquet"
OUT = ROOT / "supplement-q09-q21"
FLOOR = 13 * 2**30
BUDGET = 150


def save(path, obj):
    tmp = path.with_suffix(path.suffix+".pending")
    tmp.write_text(json.dumps(obj, indent=2)+"\n")
    tmp.replace(path)


def worker(engine, name, output, scratch, smoke=False):
    sys.path.insert(0, str(ROOT/"runner/goose-b1"))
    from run import encode, evict, same
    import duckdb
    import pygoose
    files = list(DATA.glob("*.parquet"))
    if smoke:
        statement, expected, cache = "SELECT sum(i) FROM range(6) t(i)", [[15]], None
        if engine == "goose":
            statement = "SELECT 15"
    else:
        statement = (ROOT/"statements/parquet"/(name+".sql")).read_text()
        expected = json.loads(gzip.decompress((DATA/"oracle"/(name+".json.gz")).read_bytes()))
        cache = evict(files)
        assert cache["fully_evicted"], cache
    conn = (pygoose.connect(num_threads=8, memory_limit_bytes=1536<<20, scratch_dir=scratch) if engine=="goose"
            else duckdb.connect(config={"threads":8, "memory_limit":"1536MiB", "temp_directory":scratch}))
    with conn:
        for phase in ("cold","warm"):
            available = shutil.disk_usage(ROOT).free
            if available < FLOOR:
                save(output/"interrupted.json",dict(phase=phase,reason="disk",available_bytes=available))
                return 75
            profile = output/(phase+"-duck-profile.json")
            if engine=="duckdb":
                conn.execute("CALL enable_profiling(metrics := ['system.total_bytes_spilled',"
                             "'system.peak_temp_dir_size'],format := 'json',coverage := 'ALL',save_location := ?)",
                             [str(profile)])
            Path("/proc/self/clear_refs").write_text("5\n")
            save(output/"active.json",dict(engine=engine,query=name,phase=phase,pid=os.getpid(),
                                          phase_budget_s=BUDGET,available_bytes=available))
            signal.setitimer(signal.ITIMER_REAL, BUDGET)
            begin=time.monotonic_ns()
            rows=conn.sql(statement).fetchall()
            elapsed=time.monotonic_ns()-begin
            signal.setitimer(signal.ITIMER_REAL,0)
            peak_kib=int(next(line for line in Path("/proc/self/status").read_text().splitlines()
                              if line.startswith("VmHWM:")).split()[1])
            if engine=="goose":
                spilled=conn.progress()["spilled_bytes"]
            else:
                spilled=json.loads(profile.read_bytes())["system"]["total_bytes_spilled"]
                conn.execute("PRAGMA disable_profiling")
            actual=json.loads(json.dumps(rows,default=encode))
            assert same(actual,expected), (engine,name,phase)
            save(output/(phase+".json"),dict(engine=engine,query=name,phase=phase,verified=True,
                 rows=len(rows),elapsed_ns=elapsed,phase_rss_peak_kib=peak_kib,spilled_bytes=spilled,
                 cache=cache if phase=="cold" else None,available_bytes=available))
    return 0


def pair(engine, name):
    dest=OUT/f"{name}-{engine}"
    done=dest/"complete.json"
    if done.is_file():
        return
    dest.mkdir(parents=True,exist_ok=True)
    run=Path(tempfile.mkdtemp(prefix="attempt-",dir=dest))
    with tempfile.TemporaryDirectory(dir=ROOT,prefix="supplement-scratch-") as scratch:
        with (run/"stderr.log").open("wb") as log:
            p=subprocess.Popen([sys.executable,__file__,"--worker",engine,name,str(run),scratch],stderr=log)
            last_phase=None
            peak_kib=0
            while p.poll() is None:
                free=shutil.disk_usage(ROOT).free
                if free<FLOOR:
                    p.kill()
                    p.wait()
                    save(run/"interrupted.json",dict(reason="disk",available_bytes=free))
                    break
                if (run/"active.json").exists():
                    phase=json.loads((run/"active.json").read_bytes())["phase"]
                    if phase!=last_phase:
                        peak_kib=0
                        last_phase=phase
                    try:
                        for line in Path(f"/proc/{p.pid}/status").read_text().splitlines():
                            if line.startswith("VmHWM:"):
                                peak_kib=max(peak_kib,int(line.split()[1]))
                                break
                    except (FileNotFoundError, ProcessLookupError):
                        pass
                time.sleep(.1)
        if (run/"interrupted.json").is_file():
            return False
        if p.returncode == -signal.SIGALRM:
            save(run/(last_phase+"-timeout.json"),dict(phase=last_phase,status="timeout",budget_s=BUDGET,
                 sampled_rss_peak_lower_bound_kib=peak_kib,spilled_bytes=None,
                 detail="The engine did not complete this phase and could not publish a final spill counter."))
        elif p.returncode:
            raise RuntimeError((name,engine,p.returncode, (run/"stderr.log").read_text()[-1600:]))
        save(done,dict(attempt=run.name,returncode=p.returncode))
        return True


def after_block():
    OUT.mkdir(exist_ok=True)
    names=("Q09","Q21")
    with open("/tmp/skyzh-goose-perf-1000.lock","a") as lock:
        fcntl.flock(lock,fcntl.LOCK_EX)
        try:
            with tempfile.TemporaryDirectory(dir=ROOT) as temp:
                for engine in ("goose", "duckdb"):
                    output=Path(temp)/engine
                    output.mkdir()
                    if shutil.disk_usage(ROOT).free < FLOOR:
                        break
                    subprocess.run([sys.executable,__file__,"--worker",engine,"smoke",str(output),temp,"--smoke"],check=True)
                    for phase in ("cold","warm"):
                        row=json.loads((output/(phase+".json")).read_bytes())
                        assert row["verified"] and row["phase_rss_peak_kib"]>0 and row["spilled_bytes"]==0
        finally:
            fcntl.flock(lock,fcntl.LOCK_UN)
        for name in names:
            for engine in ("goose","duckdb"):
                while True:
                    fcntl.flock(lock,fcntl.LOCK_EX)
                    ready=shutil.disk_usage(ROOT).free>=FLOOR and os.getloadavg()[0]<1
                    ok=pair(engine,name) if ready else False
                    fcntl.flock(lock,fcntl.LOCK_UN)
                    if ok is not False:
                        break
                    time.sleep(15)
    records=[]
    for name in names:
        for engine in ("goose","duckdb"):
            store=OUT/f"{name}-{engine}"
            chosen=json.loads((store/"complete.json").read_bytes())["attempt"]
            for phase in ("cold","warm"):
                full=store/chosen/(phase+".json")
                interrupted=store/chosen/(phase+"-timeout.json")
                record=json.loads((full if full.exists() else interrupted).read_bytes()) if full.exists() or interrupted.exists() else {"status":"not reached"}
                records.append(dict(record,engine=engine,query=name,phase=phase))
    save(OUT/"supplement.json",records)
    lines=[]
    for v in records:
        if v.get("verified"):
            lines.append(f"{v['query']} {v['engine']} {v['phase']} {v['elapsed_ns']/1e9:.2f} 秒，峰值 RSS {v['phase_rss_peak_kib']/1024:.1f} MiB，溢写 {v['spilled_bytes']:,} 字节")
        else:
            lines.append(f"{v['query']} {v['engine']} {v['phase']} {v['status']}")
    subprocess.run(["raft","task","reply","#scope-fde:#41"],text=True,check=True,input=
                   "@AndyLok @Hitori Q09、Q21 的补测已单列。每次 150 秒，同一连接，RSS 按冷、热阶段分别重置，DuckDB 开启原生溢写计数。\n\n"+"\n".join(lines))

if __name__=="__main__":
    if len(sys.argv)>1 and sys.argv[1]=="--worker":
        raise SystemExit(worker(sys.argv[2],sys.argv[3],Path(sys.argv[4]),sys.argv[5],"--smoke" in sys.argv))
    after_block()
