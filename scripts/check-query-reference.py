#!/usr/bin/env python3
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

"""Check paired, independently verified cold reads against an external reference."""
import argparse
import json
import math
import statistics
from pathlib import Path


def check(report, revision, query_names, blocks, max_regression):
    if report["candidate_revision"] != revision or not report["reference_revision"]:
        raise ValueError("comparison must identify both revisions and match the candidate")
    if not report["dataset_revision"] or not report["storage_profile"] or report["phase"] != "cold":
        raise ValueError("comparison must identify the dataset and cold storage configuration")
    if blocks < 1 or len(query_names) != len(set(query_names)):
        raise ValueError("expected queries must be unique and the block count positive")
    if not math.isfinite(max_regression) or max_regression < 0:
        raise ValueError("threshold must be finite and nonnegative")
    groups = {q: {} for q in query_names}
    for sample in report["pairs"]:
        name, block = sample["query"], sample["block"]
        if name not in groups or type(block) is not int or block not in range(blocks):
            raise ValueError(f"unexpected sample for {name}, block {block}")
        if block in groups[name] or sample["answers_match"] is not True:
            raise ValueError(f"duplicate sample or mismatched results for {name}, block {block}")
        pair = sample["candidate_seconds"], sample["reference_seconds"]
        if any(type(t) not in (float, int) or not math.isfinite(t) or t <= 0 for t in pair):
            raise ValueError(f"invalid duration for {name}, block {block}")
        groups[name][block] = pair
    ratios = {}
    for name, samples in groups.items():
        if len(samples) != blocks:
            raise ValueError(f"{name} has {len(samples)} of {blocks} required pairs")
        candidate, reference = zip(*samples.values())
        ratios[name] = statistics.median(candidate) / statistics.median(reference)
    return {"ratios": ratios, "geometric_mean": statistics.geometric_mean(ratios.values()),
            "passed": all(r <= 1 + max_regression / 100 for r in ratios.values())}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("report", type=Path)
    parser.add_argument("--revision", required=True)
    parser.add_argument("--queries", nargs="+", required=True)
    parser.add_argument("--blocks", type=int, default=5)
    parser.add_argument("--max-regression-pct", type=float, default=10.0)
    args = parser.parse_args()
    try:
        verdict = check(json.loads(args.report.read_text()), args.revision, args.queries,
                        args.blocks, args.max_regression_pct)
    except (KeyError, TypeError, ValueError, OSError) as exc:
        parser.exit(2, f"invalid comparison: {exc}\n")
    print(json.dumps(verdict, indent=2))
    raise SystemExit(0 if verdict["passed"] else 1)
