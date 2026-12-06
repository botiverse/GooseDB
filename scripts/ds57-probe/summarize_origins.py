# Copyright 2026 GooseDB Developers
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http:#www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

"""Sum the source-address diagnostic by measured column. Prints counters only."""
import json
from pathlib import Path
import sys

names = ('unrecognized_vector', 'null', 'inline', 'insert_external', 'insert_retained',
         'hits_external', 'actually_same', 'hits_with_tracked_origin', 'same_as_first',
         'extra_if_first_retained')
for path in map(Path, sys.argv[1:]):
    totals = [[0] * len(names) for _ in range(3)]
    all_rows = sampled = inserts = 0
    for line in path.read_text().splitlines():
        if not line.startswith('DS57_ID '):
            continue
        _, rows, selected, new, counters = line.split(' ', 4)
        all_rows += int(rows)
        sampled += int(selected)
        inserts += int(new)
        for sums, values in zip(totals, json.loads(counters), strict=True):
            assert len(sums) == len(values)
            for j, value in enumerate(values):
                sums[j] += value
    assert all_rows > 0 and sampled > 0
    result = dict(rows=all_rows, sampled=sampled, inserts=inserts)
    for name, counts in zip(('i_category', 'i_brand', 'cc_name'), totals, strict=True):
        c = dict(zip(names, counts, strict=True))
        assert c['unrecognized_vector'] + c['null'] + c['inline'] + c['insert_external'] + c['hits_external'] == sampled
        assert c['same_as_first'] <= c['hits_with_tracked_origin'] <= c['hits_external']
        assert c['extra_if_first_retained'] <= c['same_as_first']
        result[name] = c
    print(json.dumps(result))
