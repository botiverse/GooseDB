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

"""Counts the round trips an installed wheel makes to an object store.

The store is goose-test-s3, which reports per-key request counts. A single Parquet
file must take no more than two round trips before the first result, and an Iceberg
table no more than three for its metadata plus one for a data-file footer; the
limits are the ones the project promised, and they are asserted here rather than
described, so a release cannot quietly start taking more.
"""

import argparse
import json
import os
import shutil
import sys
import tempfile
import urllib.request

import pyarrow as pa
import pyarrow.parquet as pq

PARQUET_LIMIT = 2
ICEBERG_METADATA_LIMIT = 3
ICEBERG_DATA_LIMIT = 2


def stats(store, prefix):
    with urllib.request.urlopen(f"{store}/__stats?prefix={prefix}") as response:
        return json.load(response)


def requests_by_key(store, prefix):
    """The number of requests each key under `prefix` received, by request type."""
    snapshot = stats(store, prefix)
    return {
        key: dict(kinds) for key, kinds in snapshot["by_key_request_type"].items()
    }


def difference(before, after):
    """What each key was asked for while a query ran."""
    taken = {}
    for key, kinds in after.items():
        for kind, count in kinds.items():
            delta = count - before.get(key, {}).get(kind, 0)
            if delta > 0:
                taken.setdefault(key, {})[kind] = delta
    return taken


def query_count(db, sql):
    return db.sql(sql).fetchall()[0][0]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--store", required=True, help="URL of the object store")
    parser.add_argument("--root", required=True, help="directory the store serves")
    parser.add_argument("--bucket", default="goose")
    arguments = parser.parse_args()

    store = arguments.store.rstrip("/")
    root = arguments.root
    bucket = arguments.bucket

    import pygoose

    # The store is reached through a scoped credential in the workspace, which is the
    # supported way to point a session at a non-AWS endpoint.
    workspace = f"""
secret local s3 {{
  scope = "s3://{bucket}/"
  access_key_id = "test"
  secret_access_key = "test"
  endpoint = "{store}"
  region = "us-east-1"
}}
mount lake goose "s3://{bucket}"
"""

    scratch = tempfile.mkdtemp()
    try:
        # A single Parquet file, and an Iceberg table written by the engine itself so
        # the fixture always matches what the engine expects to read.
        table = pa.table({"id": list(range(64)), "value": [id * 2 for id in range(64)]})
        pq.write_table(table, os.path.join(root, "single.parquet"))

        # The table is written through the store, so its metadata points at store paths
        # and the fixture is exactly what the engine would produce.
        with pygoose.connect(workspace=workspace) as db:
            db.sql(
                "CREATE TABLE events USING ICEBERG LOCATION "
                f"'s3://{bucket}/events' AS SELECT * FROM (VALUES (1, 2), (3, 4)) AS t(a, b)"
            )

        with pygoose.connect(workspace=workspace) as db:
            before = requests_by_key(store, "single.parquet")
            rows = query_count(
                db, f"SELECT count(*) FROM read_parquet('s3://{bucket}/single.parquet')"
            )
            taken = difference(before, requests_by_key(store, "single.parquet"))
            parquet_requests = sum(sum(kinds.values()) for kinds in taken.values())
            print(f"parquet: {rows} rows in {parquet_requests} round trips")
            for key, kinds in sorted(taken.items()):
                print(f"  {kinds} {key}")

            before = requests_by_key(store, "events/")
            rows = query_count(db, f"SELECT count(*) FROM read_iceberg('s3://{bucket}/events')")
            taken = difference(before, requests_by_key(store, "events/"))
            metadata = sum(
                sum(kinds.values())
                for key, kinds in taken.items()
                if not key.endswith(".parquet")
            )
            data = sum(
                sum(kinds.values())
                for key, kinds in taken.items()
                if key.endswith(".parquet")
            )
            print(f"iceberg: {rows} rows, {metadata} metadata round trips, {data} data reads")
            for key, kinds in sorted(taken.items()):
                print(f"  {kinds} {key}")
    finally:
        shutil.rmtree(scratch, ignore_errors=True)

    failures = []
    if rows != 2:
        failures.append(f"the Iceberg table returned {rows} rows, expected 2")
    if parquet_requests > PARQUET_LIMIT:
        failures.append(
            f"a Parquet file took {parquet_requests} round trips, allowed {PARQUET_LIMIT}"
        )
    if metadata > ICEBERG_METADATA_LIMIT:
        failures.append(
            f"Iceberg metadata took {metadata} round trips, allowed {ICEBERG_METADATA_LIMIT}"
        )
    if data > ICEBERG_DATA_LIMIT:
        failures.append(
            f"the Iceberg data file took {data} reads, allowed {ICEBERG_DATA_LIMIT}"
        )
    for failure in failures:
        print(f"FAILED: {failure}", file=sys.stderr)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
