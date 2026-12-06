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

"""Pack the full DS57 aggregate input and exact reference sums on the data-owning host."""
import argparse
import array
from pathlib import Path
import random
import sys
from tempfile import TemporaryDirectory

import duckdb
import prepare


def write_values(output, values, width):
    if values.itemsize != width:
        raise ValueError("unexpected integer width")
    if sys.byteorder != "little":
        values.byteswap()
    values.tofile(output)


def run(tables, out):
    db = duckdb.connect()
    db.execute("SET threads=1")
    for table in prepare.TABLES:
        db.read_parquet(str(tables / f"{table}.parquet")).create_view(table)
    columns = prepare.COLUMNS
    query = prepare.KEYS.replace(f"SELECT {columns}", f"SELECT {columns}, cs_sales_price")
    db.execute("CREATE TEMP TABLE stream AS " + query)
    count = db.execute("SELECT count(*) FROM stream").fetchone()[0]
    with TemporaryDirectory(dir=out.parent) as scratch:
        groups_file = Path(scratch) / "groups.parquet"
        stream_file = Path(scratch) / "stream.parquet"
        db.execute(f"COPY (SELECT DISTINCT {columns} FROM stream) TO ?", [str(groups_file)])
        db.execute("COPY stream TO ?", [str(stream_file)])
        prepare.pack(argparse.Namespace(
            tables=None, groups=groups_file, sample=stream_file, out=out, limit=count,
        ))

    groups = db.sql(f"SELECT DISTINCT {columns} FROM stream ORDER BY ALL NULLS FIRST").fetchall()
    random.Random(57).shuffle(groups)
    ids = {key: gid for gid, key in enumerate(groups)}
    sums = array.array("q", [-(1 << 63)]) * len(groups)
    for row in db.sql(f"SELECT {columns}, sum(cs_sales_price) FROM stream GROUP BY ALL").fetchall():
        if row[-1] is not None:
            sums[ids[row[:5]]] = int(row[-1] * 100)
    with (out / "sums.bin").open("xb") as output:
        write_values(output, sums, 8)

    cursor = db.execute("SELECT * FROM stream")
    with (out / "sample.bin").open("rb") as sample, (out / "prices.bin").open("xb") as prices:
        while batch := cursor.fetchmany(65536):
            actual = array.array("I")
            actual.fromfile(sample, len(batch))
            if sys.byteorder != "little":
                actual.byteswap()
            values = array.array("i")
            for row, gid in zip(batch, actual, strict=True):
                if ids[row[:5]] != gid:
                    raise ValueError("row order differs between price and key streams")
                values.append(-(1 << 31) if row[-1] is None else int(row[-1] * 100))
            write_values(prices, values, 4)
        if sample.read(1):
            raise ValueError("price stream ended before key stream")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tables", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    run(args.tables, args.out)
