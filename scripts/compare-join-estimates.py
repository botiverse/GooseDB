# Copyright 2026 GooseDB Developers
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

"""Compare verbose plans on a directory mount, its Parquet files and Iceberg snapshots.

Pass a fixture map {table: {data: local_parquet, metadata: local_metadata, snapshot: id}}
and a SQL file. The mounted directory must expose exactly those Parquet tables.
"""
import argparse
import json
import re
from pathlib import Path

import goose


def bind(sql, tables, mode):
    bindings = []
    for name, table in sorted(tables.items()):
        if not re.fullmatch(r"[A-Za-z_][A-Za-z_0-9]*", name):
            raise ValueError(f"Invalid table identifier {name!r}")
        path = table["data" if mode == "parquet" else "metadata"].replace("'", "''")
        if mode == "mounted":
            source = f'data."{name}"'
        elif mode == "parquet":
            source = f"read_parquet('{path}')"
        else:
            source = f"iceberg_scan('{path}', snapshot_id = {int(table['snapshot'])})"
        bindings.append(f"{name} AS (SELECT * FROM {source})")
    # The fixture and the user's query have separate CTE scopes. This also
    # preserves leading comments, recursive WITH, and aliases shadowing a table.
    return "WITH " + ", ".join(bindings) + " SELECT * FROM (\n" + sql + "\n) AS fixture_result"


def estimates(plan):
    component = None
    result = {}
    for line in plan.splitlines():
        if line.startswith("join component="):
            component = re.search(r"component=(\d+)", line)[1]
        elif line.startswith("subset "):
            mask, rows, origin = re.fullmatch(r"subset mask=(\d+) rows=(\S+) source=(\S+)", line).groups()
            key = (int(component), int(mask))
            if key in result:
                raise ValueError(f"Duplicate subset {key}")
            result[key] = (float(rows), origin)
    if not result:
        raise ValueError("The query produced no dynamic-programming subsets")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tables", type=Path)
    parser.add_argument("sql", type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--expect", type=Path, help="JSON with subset_count and observations {mode, component, mask, actual, max_q_error}")
    args = parser.parse_args()
    tables = json.loads(args.tables.read_text())
    roots = {Path(row["data"]).resolve().parent for row in tables.values()}
    if len(roots) != 1:
        raise ValueError("Mount comparison requires one common data directory")
    root = roots.pop()
    for name, row in tables.items():
        if Path(row["data"]).resolve() != (root / (name + ".parquet")).resolve():
            raise ValueError(f"Mount and file names disagree for {name}")
        if json.loads(Path(row["metadata"]).read_text())["current-snapshot-id"] != row["snapshot"]:
            raise ValueError(f"Snapshot reference disagrees for {name}")
    args.output.mkdir(parents=True, exist_ok=True)
    sql = args.sql.read_text().strip().rstrip(";")
    expected = json.loads(args.expect.read_text()) if args.expect else {}
    traces = {}
    for mode in ("mounted", "parquet", "iceberg"):
        with goose.connect(workspace="mount data directory " + json.dumps(str(root)) + "; use data", num_threads=1) as db:
            bound = bind(sql, tables, mode)
            plan = db.sql("EXPLAIN VERBOSE " + bound).fetchall()[0][0]
            if mode in expected.get("profile_limits", {}):
                limit = expected["profile_limits"][mode]
                analyzed = db.sql("EXPLAIN ANALYZE " + bound).fetchall()[0][0]
                (args.output / (mode + ".profile")).write_text(analyzed)
                maximum = re.search(r"^max_q_error=(\S+) matched=(\d+) operators=(\d+)$", analyzed, re.MULTILINE)
                if not maximum or maximum[1] == "unknown":
                    raise ValueError(f"{mode}: missing measured q-error")
                error, matched, operators = float(maximum[1]), int(maximum[2]), int(maximum[3])
                print(f"{mode} max_q_error={error:g} matched={matched}/{operators}")
                if error > limit["max_q_error"] or matched < operators * limit["min_match_fraction"]:
                    raise ValueError(f"{mode}: execution profile outside limits")
        (args.output / (mode + ".plan")).write_text(plan)
        traces[mode] = estimates(plan)
    if args.expect:
        for mode, trace in traces.items():
            if len(trace) != expected["subset_count"]:
                raise ValueError(f"{mode}: expected {expected['subset_count']} subsets, got {len(trace)}")
        for obs in expected["observations"]:
            estimate, source = traces[obs["mode"]][obs["component"], obs["mask"]]
            if source.startswith("unreachable:"):
                raise ValueError(f"Observation names a disconnected subset: {obs}")
            actual = obs["actual"]
            error = 1 if estimate == actual else (float("inf") if min(estimate, actual) == 0 else max(estimate, actual) / min(estimate, actual))
            print(f"{obs['mode']} mask={obs['mask']} estimate={estimate} actual={actual} q_error={error:.6g} source={source}")
            if error > obs["max_q_error"]:
                raise ValueError(f"Estimate exceeds q-error limit for {obs}")
    reference = traces["mounted"]
    for mode, rows in traces.items():
        if rows.keys() != reference.keys():
            raise ValueError(f"Different component or subset set for {mode}")
        diffs = [{"component": c, "mask": m, "mounted": reference[c, m], mode: rows[c, m]}
                 for c, m in sorted(rows) if rows[c, m][0] != reference[c, m][0]]
        print(f"{mode} subsets={len(rows)} differences={len(diffs)} first={diffs[0] if diffs else None}")
        (args.output / (mode + ".json")).write_text(json.dumps(diffs, indent=2))


if __name__ == "__main__":
    main()
