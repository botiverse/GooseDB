# Measure DS57 group lookup and insertion

Run on the host that owns the data. The experiment uses the DS57 aggregate from commit
`651ed420`. Only the ignored release test and offline input packer are added. The five
key columns, in order, are `i_category`, `i_brand`, `cc_name`, `d_year`, and `d_moy`.
The first three are nullable UTF-8 and the last two are nullable BIGINT. For new groups
the table allocates the production accumulator for `SUM(cs_sales_price)` on DECIMAL(7,2).

## Run

Set these shell variables to paths on the local benchmark host. The output directory
must be new. Pin the run to an available physical core and record its cache sizes,
CPU model, compiler, release flags, and input counts with the results.

```sh
python3 scripts/ds57-probe/prepare.py --groups "$groups_parquet" --sample "$sample_parquet" --out "$key_dir"
cargo test --locked --release -p goose-exec --lib --no-run
GOOSE_DS57_KEYS="$key_dir" taskset -c "$cpu" cargo test --locked --release -p goose-exec --lib \
  operators::hash_agg::probe_bench::ds57_probe_sweep -- --ignored --exact --nocapture
```

The packer needs the DuckDB Python package. It reads a full distinct-key dictionary
and up to one million probe rows from the supplied sample, in file order. The
dictionary is shuffled with a fixed seed. NULL and empty strings remain distinct.
Alternatively `--tables "$dir"` accepts the four base files as
`table_name.parquet`, derives the DS57 groups using its original joins and date
predicate, and takes the first million qualifying rows in a single-threaded scan.
Report which input was used. Only share the printed aggregates.

## Interpret the CSV

Each trial starts with a fresh table. With one table, the controlled sweep includes
64, 1,024, 8,192, 10,000, 65,536, 100,000 and the actual distinct count, up to the
input cardinality. The powers of two have equal final slot occupancy. For the
controlled run, each input vector is up to 4,032 rows and probes use strided
selections of about 63 rows per call. Three trials use the same seeded key
dictionary and row orders.

* **uniform_hit** samples real group keys uniformly with replacement after preloading
  the requested number of distinct keys. The whole stream is warmed once per trial.
* **sample_hit** replays the original sample, including duplicates, after preloading
  the full distinct set. Compare it with **uniform_hit** at that same cardinality.
* **new_group** times unique inserts from seven eighths of the target size to full.
  The slots are pre-sized, while key and accumulator storage grow on insertion.
  For small tables the test rebuilds the starting state until at least 4,096
  inserts were timed. Group counts and allocation columns describe one such table.
* At full cardinality the test also repeats all three modes with 64 partition tables,
  using the production hash scatter on each input vector. The printed slots, load
  and bytes there cover all 64 tables together. This is a one-thread replay of the
  full key domain. The original operator has a separate set of partitions per driver.

Thread CPU timestamps bracket only the actual `GenericAggTable::probe_batch` on
the five readers. The production hash is computed before the clock starts.
Materialization, partition scatter, reader setup, SUM updates and group-id checks are
outside the timed region. Each id returned on a hit must equal the id assigned at
insertion. The timer-pair overhead is printed separately and included in the
reported times. Compare medians of the three raw passes; use `rows/calls` to check
call size. The call sizes for inserts into the smallest tables can be below 63.

`retained_bytes` is the table's capacity accounting at the end of the phase,
including shared string allocations counted once across tables. `shared_bytes` is
the shared subset. The retained total includes accumulator capacity. Only part of
that memory is touched on a hit. A trend with table size measures size sensitivity;
attributing it to a particular CPU cache or memory stall needs further evidence.

## Sample the 1,024-group lookup

A separate ignored test replays the same 1,024-group, uniformly sampled, fully
populated table 300 times. It omits the per-call clocks during sampling. Bind the
binary to the same core. On Linux one way to retain instruction source locations
while keeping the optimized probe is:

```sh
cargo test --locked --release -p goose-exec --lib --no-run \
  --config 'profile.release.package.goose-exec.debug="line-tables-only"' \
  --config 'profile.release.package.goose-exec.strip="none"'
# Set test_binary to the executable printed by the build above.
GOOSE_DS57_KEYS="$key_dir" perf record -e cpu-clock:u -F 999 --call-graph dwarf,4096 \
  -o "$profile_dir/small.perf" -- taskset -c "$cpu" "$test_binary" \
  --exact operators::hash_agg::probe_bench::ds57_sample_small_table --ignored
perf script --no-inline -i "$profile_dir/small.perf" -F ip,sym,symoff,dso,dsoff
```

Select stacks under `replay_small_table` with an active `probe_batch`. Use the
sampled instruction and its inlined callers to separate the first-slot gather,
block equality, collision fallback (including its scalar equality), and output
bookkeeping. Count a sample only once, including external string comparison
samples on the corresponding caller path. The remaining replay samples include
reader preparation and result validation. This measures user CPU time at sampled
instructions; cache events require separate counters.

## Slot occupancy and dimension string sources

The ignored test `ds57_slot_load` compares steady-state lookups with the full key
set on one table and on 64 tables. It inserts in a fixed order, starting from
16 slots per table. The three arms use the resulting 70% growth policy, the
capacity required to stay below 50%, and twice the original capacity. Only the
slot index is rebuilt. An extra index doubling can distinguish an unchanged
power-of-two capacity from an insensitive lookup. Counts report logical probe
length, first-slot hits, number of tables grown and actual slots. They exclude
the implementation's repeated first-slot inspection on a fallback. Six arm
orders balance the timing. This experiment measures existing-group lookups after
seeding. It does not time growth.

The ignored test `ds57_dimension_sharing` compares two source layouts for the
same uniformly sampled hits, group IDs and hashes. Set the following variables
in addition to `GOOSE_DS57_KEYS`.

| Variable | Value |
| --- | --- |
| `GOOSE_DS57_GROUP_COUNT` | `1024` or `full` |
| `GOOSE_DS57_LAYOUT` | `rebuilt` or `shared` |
| `GOOSE_DS57_ADDRESS_BP` | Observed same-address existing-group hits per 10,000 non-inline hits, in category, brand, call-center order. Use zero when the column has no non-inline hits. |
| `GOOSE_DS57_PROFILE` | Set for the repeated sampling phase. Omit for three timed passes. |

For instance, a local 16-thread SF1 census gave `0,7947,9759`. Measure the
three rates on the input of interest. In the shared arm, each distinct dimension
string has one source address. Selected groups use private insertion copies to
reproduce the requested per-column hit rates, weighted by replay frequency.
The fixture adopts the slabs before seeding, keeps inline and NULL values
intact, and verifies both equality and actual address identity before timing.
It checks every group ID and recomputes production hashes against the original
input vectors. The fixture reproduces the measured sharing proportions. Its
insertion order, subgroup frequencies, buffer layout and single-driver schedule
are controlled choices. An original-query profile provides the comparison for
attributing time to a particular server workload.

### Brand equality and cumulative aggregate phases (SF1)

On the host holding the four Parquet files, pack the entire filtered DS57
aggregate input with its original decimal prices. The reference sums come
from DuckDB. The packer checks the alignment of each price and composite key.

```sh
python3 scripts/ds57-probe/prepare_brand.py --tables /path/to/sf1 --out /tmp/ds57-brand-input
GOOSE_DS57_KEYS=/tmp/ds57-brand-input cargo test --release -p goose-exec --lib ds57_brand_phases -- --ignored --nocapture
```

Pin to one core for comparisons. The test covers the full five-key hash (a),
then the hash and generic probe with online inserts and resizing (b), then
the real price SUM (c), then complete aggregate ingest and output (d).
Every arm starts with 64 empty partitions. The omit-brand and omit-all
comparisons use the full original hash and only run after verifying that
each distinct key has a unique 64-bit hash on this input. Cross-check the
reported group-id/slot signatures within each representation. C and D also
check every group's SUM. For the integer representation, repeat with
`GOOSE_DS57_TOKENS=1`. Integer IDs are prepared before timed ingest. This
diagnostic measures the aggregate on already-encoded input. The SQL
prototype in `brand-coded.sql` builds the mapping from item, carries the
ID through the fact join, and decodes after aggregation.
