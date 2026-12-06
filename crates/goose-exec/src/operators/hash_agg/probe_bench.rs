// Copyright 2026 GooseDB Developers
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Manual release-build diagnostic. See scripts/ds57-probe/README.md.
use std::io::Read;
use std::path::Path;

use goose_ir::GlobalContext;

use super::*;

const CALL: usize = 63;
const WIDTH: usize = 64;
const BATCH: usize = CALL * WIDTH;
type Key = [ScalarValue; 5];

fn key_types() -> [DataType; 5] {
    [
        DataType::Utf8,
        DataType::Utf8,
        DataType::Utf8,
        DataType::Int64,
        DataType::Int64,
    ]
}

fn read<const N: usize>(input: &mut &[u8]) -> [u8; N] {
    let mut v = [0; N];
    input.read_exact(&mut v).expect("truncated DS57 input");
    v
}

fn read_keys(dir: &Path) -> (Vec<Key>, Vec<usize>) {
    let file = std::fs::read(dir.join("groups.bin")).unwrap();
    let mut bytes = &file[..];
    assert_eq!(&read::<4>(&mut bytes), b"DS57");
    let count = u32::from_le_bytes(read(&mut bytes)) as usize;
    let types = key_types();
    let keys = (0..count)
        .map(|_| {
            std::array::from_fn(|k| {
                if k < 3 {
                    let n = u32::from_le_bytes(read(&mut bytes));
                    if n == u32::MAX {
                        return ScalarValue::Null(types[k].clone());
                    }
                    let (s, rest) = bytes.split_at(n as usize);
                    bytes = rest;
                    ScalarValue::Utf8(std::str::from_utf8(s).unwrap().to_owned())
                } else {
                    let [valid] = read(&mut bytes);
                    let n = i64::from_le_bytes(read(&mut bytes));
                    match valid {
                        0 => ScalarValue::Null(types[k].clone()),
                        1 => ScalarValue::Int64(n),
                        _ => panic!("invalid BIGINT validity"),
                    }
                }
            })
        })
        .collect();
    assert!(bytes.is_empty());
    let rows = std::fs::read(dir.join("sample.bin")).unwrap();
    assert!(!rows.is_empty() && rows.len().is_multiple_of(4));
    let sample = rows
        .chunks_exact(4)
        .map(|raw| {
            let id = u32::from_le_bytes(raw.try_into().unwrap()) as usize;
            assert!(id < count);
            id
        })
        .collect();
    (keys, sample)
}

struct Batch {
    cols: Vec<Vector>,
    hashes: Vec<u64>,
    ids: Vec<usize>,
    selections: Vec<Vec<usize>>,
}

impl Batch {
    fn prepare(keys: &[Key], ids: &[usize], partitioned: bool) -> Self {
        let cols: Vec<_> = key_types()
            .iter()
            .enumerate()
            .map(|(k, t)| {
                let values: Vec<_> = ids.iter().map(|&id| keys[id][k].clone()).collect();
                Vector::from_scalars(t, &values).unwrap()
            })
            .collect();
        let mut hashes = vec![0; ids.len()];
        for (k, col) in cols.iter().enumerate() {
            goose_vector::hash_key_column(col, &mut hashes, k, cols.len());
        }
        let mut selections = vec![Vec::new(); WIDTH];
        if partitioned {
            scatter_partition_rows(&mut selections, &hashes, &[], ids.len(), None, false, WIDTH);
        } else {
            // Keep sparse vector selections and ~63 rows/call on the single table.
            let lanes = ids.len().div_ceil(CALL);
            for row in 0..ids.len() {
                selections[row % lanes].push(row);
            }
        }
        Self {
            cols,
            hashes,
            ids: ids.to_vec(),
            selections,
        }
    }
}

fn stream(keys: &[Key], ids: &[usize], part: bool) -> Vec<Batch> {
    ids.chunks(BATCH)
        .map(|chunk| Batch::prepare(keys, chunk, part))
        .collect()
}

struct Bench {
    tables: Vec<GenericAggTable>,
    // Each key routes to exactly one table, whose gid occupies this entry.
    gids: Vec<u32>,
    out: Vec<u32>,
}

#[derive(Default)]
struct Counts {
    rows: usize,
    calls: usize,
    ns: u64,
}

#[derive(Clone, Copy)]
enum Mode {
    Seed,
    Insert,
    Hit,
    Warm,
}

impl Bench {
    fn new(n: usize, part: bool) -> Self {
        let price = DataType::Decimal(7, 2);
        let schema = Schema::new(vec![Field::new("price", price.clone(), true)]);
        let sum = goose_ir::sum(goose_ir::col_typed(None, "price", price));
        let specs = Arc::new(vec![AggSpec::from_expr(&sum, &schema).unwrap()]);
        let tables = if part { WIDTH } else { 1 };
        let per_table = n.div_ceil(tables);
        // Pre-size slots for <= 2/3 load. Variable-width storage grows with real inserts.
        let slots = (per_table * 3).div_ceil(2);
        Self {
            tables: (0..tables)
                .map(|_| GenericAggTable::new(key_types().to_vec(), specs.clone(), slots))
                .collect(),
            gids: vec![u32::MAX; n],
            out: Vec::with_capacity(128),
        }
    }

    fn run(&mut self, batches: &[Batch], mode: Mode, clock: &GlobalContext) -> Counts {
        let mut c = Counts::default();
        let timed = matches!(mode, Mode::Insert | Mode::Hit);
        for b in batches {
            let resolved: Vec<_> = b.cols.iter().map(ResolvedKeyVec::from_vector).collect();
            let readers: Vec<_> = resolved.iter().map(ResolvedKeyVec::as_reader).collect();
            let nt = self.tables.len();
            for (lane, rows) in b
                .selections
                .iter()
                .enumerate()
                .filter(|(_, rows)| !rows.is_empty())
            {
                let table = &mut self.tables[lane % nt];
                self.out.clear();
                table.keys.prepare_batch_readers(&readers, usize::MAX);
                let before = if timed {
                    clock.thread_cpu_time_ns().unwrap()
                } else {
                    0
                };
                table.probe_batch(None, &readers, &b.hashes, rows, &mut self.out);
                if timed {
                    c.ns += clock.thread_cpu_time_ns().unwrap() - before;
                }
                c.calls += 1;
                c.rows += rows.len();
                assert_eq!(rows.len(), self.out.len());
                for (&row, &gid) in rows.iter().zip(&self.out) {
                    let expected = &mut self.gids[b.ids[row]];
                    match mode {
                        Mode::Seed | Mode::Insert => {
                            assert_eq!(*expected, u32::MAX);
                            *expected = gid;
                        }
                        Mode::Hit | Mode::Warm => assert_eq!(*expected, gid),
                    }
                }
            }
        }
        c
    }

    fn groups(&self) -> usize {
        self.tables.iter().map(|t| t.num_groups).sum()
    }

    fn report(&self, mode: &str, pass: usize, start: usize, counts: Counts) {
        let groups = self.groups();
        let slots: usize = self.tables.iter().map(|t| t.slots.len()).sum();
        let mut slabs = crate::memory_pool::SharedSlabs::default();
        // The table method ALREADY includes newly seen shared allocations.
        let bytes: usize = self
            .tables
            .iter()
            .map(|t| t.approx_memory_bytes_dedup(&mut slabs))
            .sum();
        let shared: usize = slabs.values().sum();
        let ns_row = counts.ns as f64 / counts.rows as f64;
        let load = groups as f64 / slots as f64;
        println!("DS57,{mode},{pass},{},{start},{groups},{slots},{load:.4},{bytes},{shared},{},{},{},{ns_row:.2}", self.tables.len(), counts.rows, counts.calls, counts.ns);
    }
}

fn uniform_hits(keys: &[Key], rows: usize, n: usize, part: bool) -> Vec<Batch> {
    let mut state = 57_u64;
    let uniform: Vec<_> = (0..rows)
        .map(|_| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((((state >> 32) * n as u64) >> 32) as usize).min(n - 1)
        })
        .collect();
    stream(keys, &uniform, part)
}

fn sweep(keys: &[Key], sample: &[usize], n: usize, part: bool, clock: &GlobalContext) {
    let size = n - n.div_ceil(8);
    let initial: Vec<_> = (0..size).collect();
    let extra: Vec<_> = (size..n).collect();
    let seed = stream(keys, &initial, part);
    let new_keys = stream(keys, &extra, part);
    // Fixed pseudorandom uniform probes control the distribution across cardinalities.
    // The additional empirical run retains the exact sample IDs and frequencies.
    let hits = uniform_hits(keys, sample.len(), n, part);
    let empirical = (n == keys.len()).then(|| stream(keys, sample, part));
    for pass in 1..=3 {
        let mut table = Bench::new(n, part);
        let mut measured = Counts::default();
        // A tiny insert delta is noisy. Repeat on identical, freshly seeded tables.
        for repeat in 0..4096usize.div_ceil(extra.len()) {
            if repeat > 0 {
                table = Bench::new(n, part);
            }
            table.run(&seed, Mode::Seed, clock);
            assert_eq!(table.groups(), size);
            let c = table.run(&new_keys, Mode::Insert, clock);
            measured.rows += c.rows;
            measured.calls += c.calls;
            measured.ns += c.ns;
            assert_eq!(table.groups(), n);
        }
        table.report("new_group", pass, size, measured);
        table.run(&hits, Mode::Warm, clock);
        let counts = table.run(&hits, Mode::Hit, clock);
        assert_eq!(table.groups(), n);
        table.report("uniform_hit", pass, n, counts);
        if let Some(empirical) = &empirical {
            table.run(empirical, Mode::Warm, clock);
            let counts = table.run(empirical, Mode::Hit, clock);
            assert_eq!(table.groups(), n);
            table.report("sample_hit", pass, n, counts);
        }
    }
}

#[test]
#[ignore = "manual DS57 probe microbenchmark, requires local key files and a release build"]
fn ds57_probe_sweep() {
    assert!(!cfg!(debug_assertions), "use a release build");
    let clock = GlobalContext::current();
    let dir = clock
        .env_var_os("GOOSE_DS57_KEYS")
        .expect("set GOOSE_DS57_KEYS");
    let (keys, sample) = read_keys(Path::new(&dir));
    assert!(keys.len() >= 2);
    let clock_ns: u64 = (0..10000)
        .map(|_| {
            let start = clock.thread_cpu_time_ns().unwrap();
            clock.thread_cpu_time_ns().unwrap() - start
        })
        .sum();
    println!("clock_pair_ns={:.2}", clock_ns as f64 / 10000.);
    println!("tag,mode,pass,tables,groups_before,groups_after,slots,load,retained_bytes,shared_bytes,rows,calls,thread_cpu_ns,ns_per_row");
    let mut sizes = vec![64, 1024, 8192, 10_000, 65_536, 100_000, keys.len()];
    sizes.sort_unstable();
    sizes.dedup();
    for n in sizes.into_iter().filter(|&n| n <= keys.len()) {
        sweep(&keys, &sample, n, false, &clock);
    }
    sweep(&keys, &sample, keys.len(), true, &clock);
}

/// Marker for filtering sampled stacks. Construction and precalculating hashes precede it.
#[inline(never)]
fn replay_small_table(table: &mut Bench, hits: &[Batch], clock: &GlobalContext) {
    for _ in 0..300 {
        table.run(hits, Mode::Warm, clock);
    }
}

#[test]
#[ignore = "instruction-level sampling of the 1024-group hits only"]
fn ds57_sample_small_table() {
    let clock = GlobalContext::current();
    let dir = clock
        .env_var_os("GOOSE_DS57_KEYS")
        .expect("set GOOSE_DS57_KEYS");
    let (keys, sample) = read_keys(Path::new(&dir));
    let n = 1024;
    assert!(keys.len() >= n);
    let mut table = Bench::new(n, false);
    let initial: Vec<_> = (0..n - n / 8).collect();
    let extra: Vec<_> = (initial.len()..n).collect();
    let seed = stream(&keys, &initial, false);
    let added = stream(&keys, &extra, false);
    table.run(&seed, Mode::Seed, &clock);
    table.run(&added, Mode::Seed, &clock);
    let hits = uniform_hits(&keys, sample.len(), n, false);
    table.run(&hits, Mode::Warm, &clock);
    replay_small_table(&mut table, &hits, &clock);
    assert_eq!(table.groups(), n);
}

/// Measure steady-state hits. Production rehash places groups in group-id order, so
/// rebuilding only the slot index reproduces the final layout at a different cap.
/// The groups, accumulators, hash values and insertion order are held constant.
#[test]
#[ignore = "manual DS57 load-factor comparison with local key files"]
fn ds57_slot_load() {
    assert!(!cfg!(debug_assertions), "use a release build");
    let clock = GlobalContext::current();
    let dir = clock
        .env_var_os("GOOSE_DS57_KEYS")
        .expect("set GOOSE_DS57_KEYS");
    let (keys, sample) = read_keys(Path::new(&dir));
    let n = keys.len();
    let ids: Vec<_> = (0..n).collect();
    for part in [false, true] {
        let seed = stream(&keys, &ids, part);
        let probes = stream(&keys, &sample, part);
        let uniform = uniform_hits(&keys, sample.len(), n, part);
        for (pass, order) in [
            [0, 1, 2],
            [2, 1, 0],
            [1, 2, 0],
            [0, 2, 1],
            [2, 0, 1],
            [1, 0, 2],
        ]
        .into_iter()
        .enumerate()
        {
            for arm in order {
                let mut bench = Bench::new(n, part);
                for table in &mut bench.tables {
                    table.slots = vec![u32::MAX; 16];
                }
                bench.run(&seed, Mode::Seed, &clock);
                assert_eq!(bench.groups(), n);
                let mut changed = 0;
                for table in &mut bench.tables {
                    if arm == 2 || (arm == 1 && (table.num_groups + 1) * 2 >= table.slots.len()) {
                        table.rehash();
                        changed += 1;
                    }
                }
                for (name, hits) in [("sample", &probes), ("uniform", &uniform)] {
                    bench.run(hits, Mode::Warm, &clock);
                    let counts = bench.run(hits, Mode::Hit, &clock);
                    let ns_per_row = counts.ns as f64 / counts.rows as f64;
                    let slots: usize = bench.tables.iter().map(|table| table.slots.len()).sum();
                    let mut hist = vec![0_usize; 1];
                    for batch in hits {
                        for (lane, rows) in batch.selections.iter().enumerate() {
                            let table = &bench.tables[lane % bench.tables.len()];
                            let mask = table.slots.len() - 1;
                            for &row in rows {
                                let hash = batch.hashes[row];
                                let gid = bench.gids[batch.ids[row]];
                                let start = hash as usize & mask;
                                let mut index = start;
                                while table.slots[index] != gid {
                                    assert_ne!(table.slots[index], u32::MAX);
                                    index = (index + 1) & mask;
                                    assert_ne!(index, start);
                                }
                                let distance = (index.wrapping_sub(start) & mask) + 1;
                                if distance >= hist.len() {
                                    hist.resize(distance + 1, 0);
                                }
                                hist[distance] += 1;
                            }
                        }
                    }
                    assert_eq!(hist.iter().sum::<usize>(), counts.rows);
                    let steps: usize = hist.iter().enumerate().map(|(i, count)| i * count).sum();
                    println!("DS57_LOAD,{pass},{arm},{name},{},{n},{changed},{slots},{},{},{steps},{ns_per_row:.3},{hist:?}",bench.tables.len(),counts.rows,hist[1]);
                }
            }
        }
    }
}

/// A shared dimension byte allocation and a separate allocation of per-group
/// copies model the two outcomes observed when inserting non-inline strings.
struct DimensionColumn {
    buffers: Arc<Vec<goose_vector::StringBuffer>>,
    stored: Vec<StringView>,
    incoming: Vec<StringView>,
}

impl DimensionColumn {
    fn new(keys: &[Key], col: usize, visits: &[usize], target_bp: usize) -> Self {
        let mut common = Vec::new();
        let mut copied = Vec::new();
        let mut dictionary = std::collections::HashMap::<&str, StringView>::new();
        let mut stored = Vec::with_capacity(keys.len());
        let mut incoming = Vec::with_capacity(keys.len());
        let mut total = 0_i128;
        let mut shared = 0_i128;
        for (i, key) in keys.iter().enumerate() {
            let (source, seed) = if let ScalarValue::Utf8(text) = &key[col] {
                let bytes = text.as_bytes();
                if bytes.len() <= StringView::INLINE_MAX {
                    let v = StringView::new_inline(bytes);
                    (v, v)
                } else {
                    let source = *dictionary.entry(text).or_insert_with(|| {
                        let v =
                            StringView::new_out_of_line(bytes, 0, common.len().try_into().unwrap());
                        common.extend_from_slice(bytes);
                        v
                    });
                    let weight = visits[i] as i128;
                    total += weight;
                    let target = total * target_bp as i128;
                    let keep = ((shared + weight) * 10000 - target).abs()
                        <= (shared * 10000 - target).abs();
                    if keep {
                        shared += weight;
                        (source, source)
                    } else {
                        let v =
                            StringView::new_out_of_line(bytes, 1, copied.len().try_into().unwrap());
                        copied.extend_from_slice(bytes);
                        (source, v)
                    }
                }
            } else {
                assert!(matches!(key[col], ScalarValue::Null(_)));
                (StringView::default(), StringView::default())
            };
            stored.push(seed);
            incoming.push(source);
        }
        Self {
            buffers: Arc::new(vec![
                goose_vector::StringBuffer::Owned(Arc::new(common)),
                goose_vector::StringBuffer::Owned(Arc::new(copied)),
            ]),
            stored,
            incoming,
        }
    }

    fn install(&self, batch: &mut Batch, col: usize, seed: bool) {
        let source = if seed { &self.stored } else { &self.incoming };
        let descriptors: Vec<_> = batch.ids.iter().map(|&gid| source[gid]).collect();
        let Vector::Flat(FlatVector::Utf8 { views, buffers, .. }) = &mut batch.cols[col] else {
            panic!("expected flat strings")
        };
        *views = goose_vector::AlignedBuffer::from_slice(&descriptors);
        *buffers = Arc::clone(&self.buffers);
    }
}

fn checked_sharing(bench: &Bench, hits: &[Batch]) -> [[usize; 2]; 3] {
    let table = &bench.tables[0];
    let mut counts = [[0; 2]; 3];
    for batch in hits {
        for (k, count) in counts.iter_mut().enumerate() {
            let Vector::Flat(FlatVector::Utf8 { views, buffers, .. }) = &batch.cols[k] else {
                unreachable!()
            };
            let StoredKeyCol::Bytes {
                views: stored,
                arena,
                ..
            } = &table.keys.key_cols[k]
            else {
                unreachable!()
            };
            for (row, id) in batch.ids.iter().enumerate() {
                let v = &views[row];
                if v.is_inline() {
                    continue;
                }
                let input = v.as_bytes(buffers);
                let packed = &stored[bench.gids[*id] as usize];
                let (buf, off) = packed.out_of_line_loc();
                let bytes = if buf as usize == arena.buffers.len() {
                    &arena.tail[..]
                } else {
                    arena.buffers[buf as usize].as_slice()
                };
                let actual = &bytes[off as usize..off as usize + packed.len as usize];
                assert_eq!(input, actual);
                count[0] += 1;
                count[1] += usize::from(std::ptr::eq(input.as_ptr(), actual.as_ptr()));
            }
        }
    }
    counts
}

#[test]
#[ignore = "compare shared dimension storage with rebuilt strings on fixed hits"]
fn ds57_dimension_sharing() {
    assert!(!cfg!(debug_assertions));
    let clock = GlobalContext::current();
    let env = |key| clock.env_var_os(key).map(|v| v.into_string().unwrap());
    let (keys, sample) = read_keys(Path::new(&env("GOOSE_DS57_KEYS").unwrap()));
    let params =
        env("GOOSE_DS57_ADDRESS_BP").expect("three same-address fractions in basis points");
    let rates: Vec<usize> = params.split(',').map(|x| x.parse().unwrap()).collect();
    assert_eq!(rates.len(), 3);
    assert!(rates.iter().all(|r| *r <= 10000));
    let count = env("GOOSE_DS57_GROUP_COUNT").unwrap_or_else(|| "full".to_string());
    let n = if count == "full" {
        keys.len()
    } else {
        count.parse().unwrap()
    };
    assert!((2..=keys.len()).contains(&n));
    let shared = match env("GOOSE_DS57_LAYOUT").unwrap().as_str() {
        "shared" => true,
        "rebuilt" => false,
        _ => panic!("choose rebuilt or shared"),
    };
    let mut bench = Bench::new(n, false);
    let ids: Vec<_> = (0..n).collect();
    let mut seed = stream(&keys, &ids, false);
    let mut hits = uniform_hits(&keys, sample.len(), n, false);
    if shared {
        let mut frequency = vec![0_usize; n];
        for b in &hits {
            for id in &b.ids {
                frequency[*id] += 1;
            }
        }
        for (k, rate) in rates.iter().copied().enumerate() {
            let column = DimensionColumn::new(&keys[..n], k, &frequency, rate);
            // Model a shared allocation already encountered by this table; the
            // measured fraction is controlled by the physical insertion view.
            let StoredKeyCol::Bytes { arena, .. } = &mut bench.tables[0].keys.key_cols[k] else {
                unreachable!()
            };
            arena.prepare_shared_input(&column.buffers, usize::MAX);
            assert!(arena
                .prepare_shared_input(&column.buffers, usize::MAX)
                .is_some());
            for b in &mut seed {
                column.install(b, k, true);
            }
            for b in &mut hits {
                column.install(b, k, false);
            }
        }
    }
    for b in seed.iter().chain(&hits) {
        let mut check = vec![0; b.ids.len()];
        for (col, v) in b.cols.iter().enumerate() {
            goose_vector::hash_key_column(v, &mut check, col, b.cols.len());
        }
        assert_eq!(check, b.hashes);
    }
    bench.run(&seed, Mode::Seed, &clock);
    assert_eq!(bench.groups(), n);
    let observed = checked_sharing(&bench, &hits);
    for (k, [external, same]) in observed.iter().copied().enumerate() {
        if external > 0 {
            let expected = if shared {
                rates[k] as f64 / 10000.0
            } else {
                0.0
            };
            assert!((same as f64 / external as f64 - expected).abs() < 0.01);
        }
    }
    println!("DS57_SHARING groups={n} shared={shared} [external,same_address]={observed:?}");
    bench.run(&hits, Mode::Warm, &clock);
    if env("GOOSE_DS57_PROFILE").is_some() {
        replay_small_table(&mut bench, &hits, &clock);
    } else {
        for pass in 1..=3 {
            let c = bench.run(&hits, Mode::Hit, &clock);
            bench.report("dimension_hit", pass, n, c);
        }
    }
}

/// Diagnostic only. This replay may skip comparisons only after verifying that
/// every *distinct full tuple* has its own 64-bit hash on this exact input.
#[test]
#[ignore = "local DS57 brand-key attribution on real SF1 SUM inputs"]
fn ds57_brand_phases() {
    use std::collections::BTreeMap;
    use std::collections::HashMap;
    use std::collections::HashSet;

    assert!(!cfg!(debug_assertions));
    let clock = GlobalContext::current();
    let path = clock.env_var_os("GOOSE_DS57_KEYS").unwrap();
    let dir = Path::new(&path);
    let (keys, sample) = read_keys(dir);
    let prices: Vec<i32> = std::fs::read(dir.join("prices.bin"))
        .unwrap()
        .chunks_exact(4)
        .map(|x| i32::from_le_bytes(x.try_into().unwrap()))
        .collect();
    let expected: Vec<i64> = std::fs::read(dir.join("sums.bin"))
        .unwrap()
        .chunks_exact(8)
        .map(|x| i64::from_le_bytes(x.try_into().unwrap()))
        .collect();
    assert_eq!(expected.len(), keys.len());
    assert_eq!(prices.len(), sample.len());
    let labels: std::collections::BTreeSet<_> = keys
        .iter()
        .filter_map(|k| match &k[1] {
            ScalarValue::Utf8(s) => Some(s.clone()),
            ScalarValue::Null(_) => None,
            _ => unreachable!(),
        })
        .collect();
    let ids: BTreeMap<_, _> = labels
        .into_iter()
        .enumerate()
        .map(|(i, s)| (s, i as i32))
        .collect();
    let tags: Vec<_> = keys
        .iter()
        .map(|k| match &k[1] {
            ScalarValue::Utf8(s) => ScalarValue::Int32(ids[s]),
            ScalarValue::Null(_) => ScalarValue::Null(DataType::Int32),
            _ => unreachable!(),
        })
        .collect();
    let brand_ids = clock.env_var_os("GOOSE_DS57_TOKENS").is_some();
    let mut types = key_types();
    if brand_ids {
        types[1] = DataType::Int32;
    }
    let names = ["category", "brand", "center", "year", "month"];
    let mut fields: Vec<_> = names
        .iter()
        .zip(&types)
        .map(|(&n, t)| Field::new(n, t.clone(), true))
        .collect();
    let price = DataType::Decimal(7, 2);
    fields.push(Field::new("price", price.clone(), true));
    let schema = Arc::new(Schema::new(fields));
    let sum = goose_ir::sum(goose_ir::col_typed(None, "price", price.clone()));
    let out_type = sum.data_type(&schema).unwrap();
    let mut out_fields = schema.fields[..5].to_vec();
    out_fields.push(Field::new("total", out_type, true));
    let agg = HashAggExec::new(
        names.iter().map(|&n| goose_ir::col(n)).collect(),
        &[sum],
        &schema,
        HashAggMode::Single,
        Arc::new(Schema::new(out_fields)),
        64,
        OperatorMetrics::new_arc(),
    )
    .unwrap();
    let mut visits = vec![0; keys.len()];
    for &id in &sample {
        visits[id] += 1;
    }
    let dims: Vec<_> = [0, 7947, 9759]
        .into_iter()
        .enumerate()
        .map(|(i, bp)| DimensionColumn::new(&keys, i, &visits, bp))
        .collect();
    let mut seen = HashSet::new();
    let mut batches = Vec::new();
    let mut hashes_by_key = vec![None; keys.len()];
    for (ki, value) in sample.chunks(BATCH).zip(prices.chunks(BATCH)) {
        let mut b = Batch::prepare(&keys, ki, false);
        let fresh: Vec<_> = ki.iter().map(|&k| seen.insert(k)).collect();
        for (k, d) in dims.iter().enumerate() {
            d.install(&mut b, k, false);
            let Vector::Flat(FlatVector::Utf8 { views, .. }) = &mut b.cols[k] else {
                unreachable!()
            };
            let descriptors: Vec<_> = ki
                .iter()
                .enumerate()
                .map(|(i, &gid)| {
                    if fresh[i] {
                        d.stored[gid]
                    } else {
                        d.incoming[gid]
                    }
                })
                .collect();
            *views = goose_vector::AlignedBuffer::from_slice(&descriptors);
        }
        if brand_ids {
            let vals: Vec<_> = ki.iter().map(|&k| tags[k].clone()).collect();
            b.cols[1] = Vector::from_scalars(&DataType::Int32, &vals).unwrap();
        }
        let mut hashes = vec![0; ki.len()];
        for (i, c) in b.cols.iter().enumerate() {
            goose_vector::hash_key_column(c, &mut hashes, i, 5);
        }
        for (&k, h) in ki.iter().zip(hashes) {
            if let Some(old) = hashes_by_key[k].replace(h) {
                assert_eq!(old, h);
            }
        }
        let vals: Vec<_> = value
            .iter()
            .map(|&v| {
                if v == i32::MIN {
                    ScalarValue::Null(price.clone())
                } else {
                    ScalarValue::Decimal128(v as i128, 7, 2)
                }
            })
            .collect();
        b.cols.push(Vector::from_scalars(&price, &vals).unwrap());
        batches.push(
            RowVector::new(schema.clone(), b.cols.into_iter().map(Arc::new).collect()).unwrap(),
        );
    }
    assert_eq!(seen.len(), keys.len());
    let distinct_hashes: HashSet<_> = hashes_by_key.iter().map(|h| h.unwrap()).collect();
    assert_eq!(distinct_hashes.len(), keys.len());
    let ref_sums: HashMap<_, _> = keys
        .iter()
        .cloned()
        .enumerate()
        .map(|(id, mut k)| {
            if brand_ids {
                k[1] = tags[id].clone();
            }
            (k, expected[id])
        })
        .collect();
    let arms = ["a", "b", "c", "d", "omit_brand", "omit_all"];
    let stamp = || clock.thread_cpu_time_ns().unwrap();
    for pass in 0..7 {
        for ai in 0..arms.len() {
            let arm = arms[(if pass % 2 == 0 {
                ai
            } else {
                arms.len() - 1 - ai
            } + pass / 2)
                % arms.len()];
            let specs = Arc::new(vec![AggSpec::from_expr(
                &goose_ir::sum(goose_ir::col_typed(None, "price", price.clone())),
                &schema,
            )
            .unwrap()]);
            let tables: Vec<_> = (0..64)
                .map(|_| {
                    let mut t = GenericAggTable::new(types.to_vec(), specs.clone(), 64);
                    match arm {
                        "omit_brand" => t.keys.compare_order.retain(|&k| k != 1),
                        "omit_all" => t.keys.compare_order.clear(),
                        _ => {}
                    }
                    t
                })
                .collect();
            let mut state = DriverAggState::Row(AdaptiveState::Partitioned {
                partitions: tables,
                hash_buf: Vec::new(),
                part_rows: vec![Vec::new(); 64],
                part_gids: vec![Vec::new(); 64],
            });
            let mut ns = 0;
            let mut hash = Vec::new();
            for b in &batches {
                let ts = stamp();
                match arm {
                    "a" => {
                        hash.resize(b.num_rows, 0_u64);
                        for (i, c) in b.columns[..5].iter().enumerate() {
                            goose_vector::hash_key_column(c, &mut hash, i, 5);
                        }
                        std::hint::black_box(&hash);
                    }
                    "c" => agg.ds57_ingest_prepared(&mut state, b, true),
                    "d" => agg
                        .ingest_batch_impl(&mut state, b, false, true, false)
                        .unwrap(),
                    _ => agg.ds57_ingest_prepared(&mut state, b, false),
                }
                ns += stamp() - ts;
            }
            let mut finish = 0;
            if arm != "a" {
                let DriverAggState::Row(AdaptiveState::Partitioned { partitions, .. }) = &state
                else {
                    unreachable!()
                };
                assert_eq!(
                    partitions.iter().map(|p| p.num_groups).sum::<usize>(),
                    keys.len()
                );
                // Validate the full vector of inserted hashes in group-id order
                // for all tables, hence the same insertion and growth trajectory.
                let actual: Vec<_> = partitions
                    .iter()
                    .map(|t| (&t.hashes, t.slots.len()))
                    .collect();
                use std::hash::Hash;
                use std::hash::Hasher;
                let mut hasher = std::hash::DefaultHasher::new();
                actual.hash(&mut hasher);
                println!("DS57_GIDS {arm} {}", hasher.finish());
                if arm == "d" || arm == "c" {
                    let ts = stamp();
                    let output = agg.finalize_parallel(vec![state], 1, 4096).unwrap();
                    finish = stamp() - ts;
                    let mut seen = HashSet::new();
                    for b in &output {
                        for r in 0..b.num_rows {
                            let k: Key = std::array::from_fn(|i| b.columns[i].get_scalar(r));
                            let expected = ref_sums[&k];
                            match b.columns[5].get_scalar(r) {
                                ScalarValue::Decimal128(v, _, 2) => assert_eq!(v, expected as i128),
                                ScalarValue::Null(_) => assert_eq!(expected, i64::MIN),
                                other => panic!("unexpected SUM {other:?}"),
                            }
                            assert!(seen.insert(k));
                        }
                    }
                    assert_eq!(seen.len(), keys.len());
                }
            }
            println!(
                "DS57_PHASE {brand_ids} {pass} {arm} {ns} {finish} {}",
                sample.len()
            );
        }
    }
}
