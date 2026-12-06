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

"""Pack DS57 aggregate keys locally. Requires DuckDB's Python package."""
import argparse
import array
from pathlib import Path
import random
import struct
import sys

import duckdb

COLUMNS = "i_category, i_brand, cc_name, d_year, d_moy"
TABLES = ("catalog_sales", "item", "date_dim", "call_center")
KEYS = f"""
    SELECT {COLUMNS} FROM catalog_sales
    JOIN item ON cs_item_sk = i_item_sk
    JOIN date_dim ON cs_sold_date_sk = d_date_sk
    JOIN call_center ON cs_call_center_sk = cc_call_center_sk
    WHERE d_year = 1999 OR (d_year = 1998 AND d_moy = 12)
                        OR (d_year = 2000 AND d_moy = 1)
"""


def pack(args):
    db = duckdb.connect()
    db.execute("SET threads = 1")
    if args.tables:
        for name in TABLES:
            db.read_parquet(str(args.tables / f"{name}.parquet")).create_view(name)
        db.sql(KEYS).create_view("source_keys")
        all_keys = "SELECT DISTINCT * FROM source_keys"
        stream = "SELECT * FROM source_keys"
    else:
        if args.sample is None:
            raise ValueError("--groups needs --sample")
        db.read_parquet(str(args.groups)).create_view("unique_keys")
        db.read_parquet(str(args.sample)).create_view("sample_keys")
        all_keys = f"SELECT {COLUMNS} FROM unique_keys"
        stream = f"SELECT {COLUMNS} FROM sample_keys"
    groups = db.sql(f"SELECT * FROM ({all_keys}) ORDER BY ALL NULLS FIRST").fetchall()
    random.Random(57).shuffle(groups)
    ids = {key: i for i, key in enumerate(groups)}
    if not groups or len(ids) != len(groups):
        raise ValueError("expected a nonempty dictionary of unique DS57 keys")

    # Create new local files. A duplicate sample tuple keeps its original multiplicity.
    args.out.mkdir(mode=0o700, parents=True, exist_ok=False)
    with (args.out / "groups.bin").open("xb") as f:
        f.write(struct.pack("<4sI", b"DS57", len(groups)))
        for key in groups:
            for value in key[:3]:
                if value is None:
                    f.write(struct.pack("<I", 0xFFFFFFFF))
                else:
                    data = value.encode("utf-8")
                    f.write(struct.pack("<I", len(data)))
                    f.write(data)
            for value in key[3:]:
                f.write(struct.pack("<Bq", int(value is not None), value or 0))
    cur = db.execute(f"{stream} LIMIT ?", [args.limit])
    rows = 0
    with (args.out / "sample.bin").open("xb") as f:
        while batch := cur.fetchmany(65536):
            try:
                encoded = array.array("I", (ids[k] for k in batch))
            except KeyError:
                raise ValueError("sample key missing from dictionary") from None
            if encoded.itemsize != 4:
                raise ValueError("expected a 32-bit unsigned int")
            if sys.byteorder != "little":
                encoded.byteswap()
            encoded.tofile(f)
            rows += len(encoded)
    if rows == 0:
        raise ValueError("empty probe sample")
    print(f"distinct_groups={len(groups)} sample_rows={rows}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--tables", type=Path, help="directory of one Parquet file per base table")
    source.add_argument("--groups", type=Path, help="Parquet containing the full five-column dictionary")
    parser.add_argument("--sample", type=Path, help="five-column Parquet with repeated probe keys")
    parser.add_argument("--out", type=Path, required=True, help="new local directory")
    parser.add_argument("--limit", type=int, default=1_000_000)
    args = parser.parse_args()
    if args.limit <= 0 or (args.tables and args.sample):
        parser.error("use a positive --limit; --sample belongs with --groups")
    pack(args)
