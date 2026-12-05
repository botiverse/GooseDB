"""Compare two table functions over the same SF10 data files."""
import argparse
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "goose-performance-phase1"))
from capture import capture_query, check_answer, file_hash, used_files, warm

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "goose-b1"))
from run import bind_sources


def inputs(data, iceberg, label, sql):
    table_info = json.loads((iceberg / "iceberg.json").read_text())
    tables = used_files(sql, table_info)
    files = {table: data / (table + ".parquet") for table in tables}
    for table, path in files.items():
        if path.resolve() != Path(table_info[table]["data"]).resolve():
            raise ValueError("Snapshot references different data: " + table)
    if label == "parquet":
        mapping = {name: ("read_parquet", str(path)) for name, path in files.items()}
    else:
        mapping = {name: ("iceberg_scan", table_info[name]["metadata"]) for name in tables}
    return bind_sources(sql, mapping), files


def capture(args, q, label, sql):
    dest = args.out / q / label
    dest.mkdir(parents=True, exist_ok=True)
    if (dest / "verified.json").exists():
        return
    statement, files = inputs(args.data, args.iceberg, label, sql)
    input_file = dest / "input.sql"
    input_file.write_text(statement + "\n")
    warm(files.values())
    with tempfile.TemporaryDirectory(dir=dest) as scratch, (dest / "profile-command.log").open("w") as log:
        opts = ["--threads","8", "--memory-limit","1536MiB","--scratch-dir",scratch]
        capture_query([str(args.binary),"profile",*opts,"-f",str(input_file),"--out",str(dest/"capture")],log,dest)
    row_count = check_answer(dest/"capture"/"result.json", args.data/"oracle"/(q+".json.gz"))
    # Identical SQL twice in one session. Syscall tracing is a separate run so
    # ptrace overhead cannot change the measured profile. Keep raw open paths.
    with tempfile.TemporaryDirectory(dir=dest) as scratch, (dest/"plans.jsonl").open("w") as out, (dest/"plan.stderr").open("w") as err:
        script = dest/"twice.sql"
        plan_sql = "EXPLAIN ANALYZE VERBOSE " + statement.strip().rstrip(";") + ";\n"
        script.write_text(plan_sql + plan_sql)
        cmd = ["strace","-f","-qq","-s","600","-e","trace=openat","-o",str(dest/"opens.log"),
               str(args.binary),"sql","--no-workspace","--format","jsonl","--threads","8","--memory-limit","1536MiB","--scratch-dir",scratch,"-f",str(script)]
        subprocess.run(cmd, stdout=out, stderr=err, check=True)
    profile = json.loads((dest/"capture"/"profile.json").read_text())
    record = dict(revision=args.revision, binary_sha256=file_hash(args.binary), threads=8, memory_mib=1536,
                  query=q, source=label, rows=row_count, sql_sha256=file_hash(input_file),
                  wall_ms=profile["query_wall_ns"]/1e6, dropped=profile["dropped_intervals"])
    (dest/"verified.json").write_text(json.dumps(record,indent=2)+"\n")
    print(q,label,row_count,round(record["wall_ms"],1),flush=True)


if __name__ == "__main__":
    ap=argparse.ArgumentParser(description=__doc__)
    for option in ("data","iceberg","out","binary"):
        ap.add_argument("--"+option,type=Path,required=True)
    ap.add_argument("--revision", required=True)
    args=ap.parse_args()
    queries=json.loads((args.data/"queries.json").read_text())
    for i,q in enumerate(("Q06","Q02","Q10","Q20")):
        for label in (("parquet","iceberg") if i%2==0 else ("iceberg","parquet")):
            capture(args,q,label,queries[q])
