import json
import pathlib
import re
import statistics
import subprocess

binary = str(pathlib.Path("target/release/goose").resolve())
subprocess.run([binary, "sql", "-c", "CALL dbgen(0.1, format='parquet', location='./tpch-paired')"], check=True)
workspace = pathlib.Path("paired.Goosefile")
workspace.write_text('mount warehouse directory "./tpch-paired"; use warehouse')
queries = pathlib.Path('crates/goose-control/tests/it/subqueries')
source = pathlib.Path('crates/goose-io/src/sample/tpch_queries.rs').read_text()
builtin = re.findall(r'r#"(.*?)"#', source, re.S)
assert len(builtin) == 22
rewritten21 = """
WITH grouped_orders AS (
  SELECT l_orderkey, COUNT(DISTINCT l_suppkey) AS suppliers,
         COUNT(DISTINCT CASE WHEN l_receiptdate > l_commitdate THEN l_suppkey END) AS late_suppliers
  FROM lineitem GROUP BY l_orderkey
)
SELECT s_name,COUNT(*) AS numwait
FROM orders JOIN grouped_orders ON l_orderkey=o_orderkey
JOIN lineitem l ON l.l_orderkey=o_orderkey
JOIN supplier ON s_suppkey=l.l_suppkey
JOIN nation ON n_nationkey=s_nationkey
WHERE suppliers>1 AND late_suppliers=1 AND l.l_receiptdate>l.l_commitdate
AND n_name='SAUDI ARABIA' AND o_orderstatus='F'
GROUP BY s_name ORDER BY numwait DESC,s_name LIMIT 100
"""
def run(sql):
    cmd = [binary,'sql','--workspace',str(workspace),'--threads','2','--format','jsonl','--timing','-c',sql]
    proc = subprocess.run(cmd, capture_output=True, text=True)
    if proc.returncode:
        raise RuntimeError(proc.stderr)
    ms = float(re.search(r'Time: ([0-9.]+) ms',proc.stderr)[1])
    return ms, sorted(json.dumps(json.loads(r),sort_keys=True) for r in proc.stdout.splitlines() if r.strip())

for n in [2,17,18,20,21,22]:
    original = builtin[20] if n == 21 else (queries / f'q{n:02d}.sql').read_text()
    rewritten = rewritten21 if n == 21 else builtin[n-1]
    pair = [original,rewritten]
    _,gold = run(rewritten)
    times = [[],[]]
    for arm in [0,1,1,0]*4:
        ms,rows=run(pair[arm])
        assert rows==gold,(n,rows[:2],gold[:2])
        times[arm].append(ms)
    med = list(map(statistics.median,times))
    print(f'Q{n}: rows={len(gold)} original_ms={med[0]} rewrite_ms={med[1]} ratio={med[0]/med[1]:.3f} samples={times}',flush=True)
