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

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use arrow_array::BooleanArray;
use arrow_array::Int64Array;
use arrow_array::RecordBatch;
use arrow_array::RecordBatchReader;
use arrow_array::StringViewArray;
use clap::Parser;
use num_integer::Integer;
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::properties::WriterProperties;
use rand::RngExt;
use rand_pcg::Pcg32;
use serde_json::json;
use tpchgen::generators::*;
use tpchgen_arrow::*;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Parser)]
#[command(about = "Generate eight TPC-H tables as Zstandard Parquet files")]
struct Args {
    /// New output directory for this dataset or shard.
    #[arg(long)]
    out: PathBuf,
    /// Data scale factor.
    #[arg(long, default_value_t = 1.0)]
    sf: f64,
    /// Exponent of the finite Zipf law for orders per customer. Zero keeps the base data.
    #[arg(long, default_value_t = 0.0)]
    zipf: f64,
    /// Seed for customer popularity and order assignment in skewed data.
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Assign the most popular fifth of customers to the BUILDING market segment.
    #[arg(long)]
    correlate: bool,
    /// One-based shard number.
    #[arg(long, default_value_t = 1)]
    part: i32,
    /// Total number of shards.
    #[arg(long, default_value_t = 1)]
    parts: i32,
    /// Rows per Parquet row group (default 122880, the generator's baseline).
    #[arg(long, default_value_t = 122_880)]
    row_group_rows: usize,
    /// Split each table into files of at most this many rows (0 keeps one file per table).
    #[arg(long, default_value_t = 0)]
    rows_per_file: u64,
    /// Write the rows of each file in a deterministic shuffled order, so min/max
    /// statistics cannot skip row groups.
    #[arg(long, default_value_t = false)]
    shuffle: bool,
    /// Fraction of nulls to write into non-key columns (0 keeps the base data).
    #[arg(long, default_value_t = 0.0)]
    null_fraction: f64,
    /// Fraction of nulls to write into foreign-key columns (0 keeps the base data).
    #[arg(long, default_value_t = 0.0)]
    null_key_fraction: f64,
    /// Replace the integer join keys with salted SHA-256 strings (16 hex characters),
    /// so range statistics carry no information.
    #[arg(long, default_value_t = false)]
    string_keys: bool,
    /// Salt for the string-key mapping; recorded in the manifest.
    #[arg(long, default_value = "tpch-robustness-v1")]
    key_salt: String,
}

const SEGMENTS: [&str; 5] = [
    "BUILDING",
    "AUTOMOBILE",
    "FURNITURE",
    "HOUSEHOLD",
    "MACHINERY",
];

// Each bucket covers ranks [first, min(2*first-1, population)]. Its height bounds
// r^-s throughout the bucket. Rejection within it restores the exact rank weights.
struct Bucket {
    first: u64,
    last: u64,
    cumulative: f64,
}

struct Skew {
    seed: u64,
    population: u64,
    offset: u64,
    stride: u64,
    inverse: u64,
    exponent: f64,
    buckets: Vec<Bucket>,
    total: f64,
}

impl Skew {
    fn new(seed: u64, population: u64, exponent: f64) -> Self {
        let mut rng = Pcg32::new(seed, 0);
        let offset = rng.random_range(0..population);
        // Permute ranks across the key domain so hot customers need not be contiguous.
        let (stride, inverse) = loop {
            let stride = rng.random_range(1..population as i64);
            let egcd = stride.extended_gcd(&(population as i64));
            if egcd.gcd == 1 {
                break (stride as u64, egcd.x.rem_euclid(population as i64) as u64);
            }
        };
        let mut buckets = Vec::new();
        let mut total = 0.0;
        let mut first = 1;
        while first <= population {
            let last = (first * 2 - 1).min(population);
            total += (last - first + 1) as f64 * (first as f64).powf(-exponent);
            buckets.push(Bucket {
                first,
                last,
                cumulative: total,
            });
            first *= 2;
        }
        Self {
            seed,
            population,
            offset,
            stride,
            inverse,
            exponent,
            buckets,
            total,
        }
    }

    fn customer(&self, order_key: i64) -> i64 {
        // A separate stream per global order key makes the result independent of sharding.
        let mut rng = Pcg32::new(self.seed, order_key as u64);
        loop {
            let draw = rng.random_range(0.0..self.total);
            let bucket = &self.buckets[self.buckets.partition_point(|b| b.cumulative <= draw)];
            let rank = rng.random_range(bucket.first..=bucket.last);
            if rng.random::<f64>() < (bucket.first as f64 / rank as f64).powf(self.exponent) {
                return self.key_at_rank(rank);
            }
        }
    }

    fn key_at_rank(&self, rank: u64) -> i64 {
        (1 + ((rank - 1) * self.stride + self.offset) % self.population) as i64
    }

    fn segment(&self, customer_key: i64) -> &'static str {
        let rank = ((customer_key as u64 - 1 + self.population - self.offset) * self.inverse)
            % self.population;
        SEGMENTS[(rank * SEGMENTS.len() as u64 / self.population) as usize]
    }

    fn transform(&self, batch: RecordBatch, table: &str, correlate: bool) -> Result<RecordBatch> {
        let (key, target) = match table {
            "orders" => ("o_orderkey", "o_custkey"),
            "customer" if correlate => ("c_custkey", "c_mktsegment"),
            _ => return Ok(batch),
        };
        let schema = batch.schema();
        let keys = batch
            .column(schema.index_of(key)?)
            .as_any()
            .downcast_ref::<Int64Array>()
            .ok_or("expected integer key")?;
        let mut columns = batch.columns().to_vec();
        columns[schema.index_of(target)?] = if table == "orders" {
            Arc::new(Int64Array::from_iter_values(
                keys.values().iter().map(|k| self.customer(*k)),
            ))
        } else {
            Arc::new(StringViewArray::from_iter_values(
                keys.values().iter().map(|k| self.segment(*k)),
            ))
        };
        Ok(RecordBatch::try_new(schema, columns)?)
    }
}

/// Integer columns that TPC-H treats as primary keys and as foreign keys. A key
/// column is never nulled as a non-key column, and the string-key mapping applies
/// to both sets so joins keep matching.
fn primary_keys(table: &str) -> &'static [&'static str] {
    match table {
        "nation" => &["n_nationkey"],
        "region" => &["r_regionkey"],
        "supplier" => &["s_suppkey"],
        "customer" => &["c_custkey"],
        "part" => &["p_partkey"],
        "partsupp" => &["ps_partkey", "ps_suppkey"],
        "orders" => &["o_orderkey"],
        "lineitem" => &["l_orderkey"],
        _ => &[],
    }
}

fn foreign_keys(table: &str) -> &'static [&'static str] {
    match table {
        "nation" => &["n_regionkey"],
        "supplier" => &["s_nationkey"],
        "customer" => &["c_nationkey"],
        "partsupp" => &["ps_partkey", "ps_suppkey"],
        "orders" => &["o_custkey"],
        "lineitem" => &["l_orderkey", "l_partkey", "l_suppkey"],
        _ => &[],
    }
}

/// Deterministic null mask for one column: same seed, table and column always give
/// the same rows.
fn null_mask(seed: u64, table: &str, column: &str, rows: usize, fraction: f64) -> BooleanArray {
    use rand::RngExt;
    use rand::SeedableRng;

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(&seed, &mut hasher);
    std::hash::Hash::hash(&table, &mut hasher);
    std::hash::Hash::hash(&column, &mut hasher);
    let mut rng = rand_pcg::Pcg32::seed_from_u64(std::hash::Hasher::finish(&hasher));
    BooleanArray::from_iter((0..rows).map(|_| rng.random::<f64>() < fraction))
}

/// Maps an integer key to 16 hex characters of a salted SHA-256.
///
/// The mapping is one-to-one over the TPC-H key ranges (asserted by the caller), and
/// the result has no order relation to the integer, so min/max statistics stop
/// carrying information about the key distribution.
fn string_key(salt: &str, key: i64) -> String {
    use sha2::Digest;

    let mut hasher = sha2::Sha256::new();
    hasher.update(salt.as_bytes());
    hasher.update(b":");
    hasher.update(key.to_le_bytes());
    let digest = hasher.finalize();
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn generate(args: &Args) -> Result<()> {
    if !(0.001..=1000.0).contains(&args.sf) {
        return Err("sf must be between 0.001 and 1000".into());
    }
    // At tiny fractional scales the base supplier bridge can pick one supplier twice.
    let suppliers = SupplierGenerator::calculate_row_count(args.sf, 1, 1);
    let part_keys = PartGenerator::calculate_row_count(args.sf, 1, 1);
    if (0..=(part_keys - 1) / suppliers).any(|group| {
        let step = suppliers / 4 + group;
        (1..4).any(|distance| distance * step % suppliers == 0)
    }) {
        return Err(
            "scale produces duplicate part/supplier keys; try 0.01, 0.1, or a larger scale".into(),
        );
    }
    if !(1..=args.parts).contains(&args.part) {
        return Err("part must be between 1 and parts".into());
    }
    if !args.zipf.is_finite() || args.zipf < 0.0 || (args.correlate && args.zipf == 0.0) {
        return Err("zipf must be finite and nonnegative; correlate requires positive zipf".into());
    }
    if args.out.try_exists()? {
        return Err(format!("output already exists: {}", args.out.display()).into());
    }
    let parent = args
        .out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let staging = tempfile::Builder::new()
        .prefix(".tpchgen-")
        .tempdir_in(parent)?;
    let (sf, part, parts) = (args.sf, args.part, args.parts);
    let skew = (args.zipf > 0.0).then(|| {
        Skew::new(
            args.seed,
            CustomerGenerator::calculate_row_count(sf, 1, 1) as u64,
            args.zipf,
        )
    });
    let props = WriterProperties::builder()
        .set_compression(Compression::ZSTD(Default::default()))
        .set_max_row_group_row_count(Some(args.row_group_rows))
        .build();
    let mut counts = BTreeMap::new();
    let mut files: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut write = |name: &str, reader: &mut dyn RecordBatchReader| -> Result<()> {
        let mut rows = 0_u64;
        let mut written: Vec<String> = Vec::new();
        let mut batch = reader.schema();
        let mut pending: Vec<RecordBatch> = Vec::new();
        let mut pending_rows = 0_u64;
        let mut part_index = 0_u32;

        // Writes the buffered batches as one file and resets the buffer.
        let flush = |pending: &mut Vec<RecordBatch>,
                     pending_rows: &mut u64,
                     part_index: &mut u32,
                     written: &mut Vec<String>|
         -> Result<()> {
            let Some(first) = pending.first() else {
                return Ok(());
            };
            let file_name = if args.rows_per_file == 0 {
                format!("{name}.parquet")
            } else {
                format!("{name}-{part_index:05}.parquet")
            };
            *part_index += 1;
            let file = File::create(staging.path().join(&file_name))?;
            let mut writer = ArrowWriter::try_new(file, first.schema(), Some(props.clone()))?;
            for batch in pending.drain(..) {
                writer.write(&batch)?;
            }
            writer.close()?;
            written.push(file_name);
            *pending_rows = 0;
            Ok(())
        };

        if part == 1 || !matches!(name, "nation" | "region") {
            for batch in reader {
                let batch = batch?;
                let batch = match &skew {
                    Some(skew) => skew.transform(batch, name, args.correlate)?,
                    None => batch,
                };
                let batch = if args.string_keys {
                    string_key_columns(&batch, name, &args.key_salt)?
                } else {
                    batch
                };
                let batch = if args.null_fraction > 0.0 || args.null_key_fraction > 0.0 {
                    null_columns(
                        &batch,
                        name,
                        args.seed,
                        args.null_fraction,
                        args.null_key_fraction,
                    )?
                } else {
                    batch
                };
                let batch = if args.shuffle {
                    shuffle_batch(&batch)?
                } else {
                    batch
                };
                rows += batch.num_rows() as u64;
                if args.rows_per_file == 0 {
                    pending.push(batch);
                    continue;
                }
                // Split by rows, not by input batch, so the file size is exact.
                let mut offset = 0_usize;
                while offset < batch.num_rows() {
                    let room = (args.rows_per_file - pending_rows) as usize;
                    let take = room.min(batch.num_rows() - offset);
                    pending.push(batch.slice(offset, take));
                    pending_rows += take as u64;
                    offset += take;
                    if pending_rows == args.rows_per_file {
                        flush(
                            &mut pending,
                            &mut pending_rows,
                            &mut part_index,
                            &mut written,
                        )?;
                    }
                }
            }
        }
        flush(
            &mut pending,
            &mut pending_rows,
            &mut part_index,
            &mut written,
        )?;
        let _ = &mut batch;
        counts.insert(name.to_owned(), rows);
        files.insert(name.to_owned(), written);
        Ok(())
    };
    write(
        "region",
        &mut RegionArrow::new(RegionGenerator::new(sf, part, parts)),
    )?;
    write(
        "nation",
        &mut NationArrow::new(NationGenerator::new(sf, part, parts)),
    )?;
    write(
        "supplier",
        &mut SupplierArrow::new(SupplierGenerator::new(sf, part, parts)),
    )?;
    write(
        "customer",
        &mut CustomerArrow::new(CustomerGenerator::new(sf, part, parts)),
    )?;
    write(
        "part",
        &mut PartArrow::new(PartGenerator::new(sf, part, parts)),
    )?;
    write(
        "partsupp",
        &mut PartSuppArrow::new(PartSuppGenerator::new(sf, part, parts)),
    )?;
    write(
        "orders",
        &mut OrderArrow::new(OrderGenerator::new(sf, part, parts)),
    )?;
    write(
        "lineitem",
        &mut LineItemArrow::new(LineItemGenerator::new(sf, part, parts)),
    )?;
    let mut digests: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(staging.path())? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "parquet") {
            digests.push(sha256_line(&path)?);
        }
    }
    digests.sort();
    fs::write(staging.path().join("SHA256SUMS"), digests.concat())?;
    let manifest = json!({
        "version": 1,
        "sf": sf,
        "part": part,
        "parts": parts,
        "seed": args.seed,
        "zipf": args.zipf,
        "correlate": args.correlate,
        "row_group_rows": args.row_group_rows,
        "rows_per_file": args.rows_per_file,
        "shuffle": args.shuffle,
        "null_fraction": args.null_fraction,
        "null_key_fraction": args.null_key_fraction,
        "string_keys": args.string_keys,
        "key_salt": args.key_salt,
        "key_rule": "16 lowercase hex characters of SHA-256(salt || ':' || key.to_le_bytes())",
        "rows": counts,
        "files": files,
    });
    fs::write(
        staging.path().join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    fs::rename(staging.path(), &args.out)?;
    Ok(())
}

/// `sha256  name` for a file, in the format `sha256sum` prints.
fn sha256_line(path: &Path) -> Result<String> {
    use sha2::Digest;
    let bytes = fs::read(path)?;
    let digest = sha2::Sha256::digest(&bytes);
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("{hex}  {name}\n"))
}

/// Replaces the integer key and foreign-key columns with salted hash strings.
fn string_key_columns(batch: &RecordBatch, table: &str, salt: &str) -> Result<RecordBatch> {
    let schema = batch.schema();
    let mut columns = batch.columns().to_vec();
    let mut seen: std::collections::HashSet<i64> = std::collections::HashSet::new();
    let mut mapped_names: std::collections::HashSet<&str> = std::collections::HashSet::new();
    // partsupp.ps_partkey is both a primary key and a foreign key; map each column once.
    for name in primary_keys(table).iter().chain(foreign_keys(table).iter()) {
        if !mapped_names.insert(name) {
            continue;
        }
        let Ok(index) = schema.index_of(name) else {
            continue;
        };
        let column = columns[index].as_any();
        let keys: Vec<Option<i64>> = if let Some(values) = column.downcast_ref::<Int64Array>() {
            values.iter().collect()
        } else if let Some(values) = column.downcast_ref::<arrow_array::Int32Array>() {
            values.iter().map(|value| value.map(i64::from)).collect()
        } else {
            return Err(format!("{table}.{name} is not an integer key").into());
        };
        for value in keys.iter().flatten() {
            seen.insert(*value);
        }
        let mapped: StringViewArray = keys
            .into_iter()
            .map(|value| value.map(|key| string_key(salt, key)))
            .collect();
        columns[index] = Arc::new(mapped);
    }
    // The schema keeps the original field metadata; only the type of the mapped
    // columns changes.
    let mut fields: Vec<arrow_schema::Field> = Vec::with_capacity(schema.fields().len());
    for (index, field) in schema.fields().iter().enumerate() {
        let is_key = primary_keys(table)
            .iter()
            .chain(foreign_keys(table).iter())
            .any(|name| schema.index_of(name).is_ok_and(|i| i == index));
        if is_key {
            fields.push(
                arrow_schema::Field::new(field.name(), arrow_schema::DataType::Utf8View, true)
                    .with_metadata(field.metadata().clone()),
            );
        } else {
            fields.push(field.as_ref().clone());
        }
    }
    Ok(RecordBatch::try_new(
        Arc::new(arrow_schema::Schema::new_with_metadata(
            fields,
            schema.metadata().clone(),
        )),
        columns,
    )?)
}

/// Blanks a deterministic subset of every column: a larger share of the non-key
/// columns, a smaller share of the foreign keys, so outer and anti joins see nulls.
fn null_columns(
    batch: &RecordBatch,
    table: &str,
    seed: u64,
    null_fraction: f64,
    null_key_fraction: f64,
) -> Result<RecordBatch> {
    let schema = batch.schema();
    let mut columns = batch.columns().to_vec();
    let mut fields: Vec<arrow_schema::Field> = Vec::with_capacity(schema.fields().len());
    for (index, field) in schema.fields().iter().enumerate() {
        let name = field.name();
        let is_key = primary_keys(table).contains(&name.as_str());
        let fraction = if foreign_keys(table).contains(&name.as_str()) {
            null_key_fraction
        } else {
            null_fraction
        };
        // A primary key identifies the row; blanking it would change the row set.
        if is_key || fraction <= 0.0 {
            fields.push(field.as_ref().clone());
            continue;
        }
        let mask = null_mask(seed, table, name, batch.num_rows(), fraction);
        columns[index] = Arc::new(arrow_select::nullif::nullif(
            columns[index].as_ref(),
            &mask,
        )?);
        // The writer rejects a null in a column the schema calls non-nullable.
        fields.push(field.as_ref().clone().with_nullable(true));
    }
    Ok(RecordBatch::try_new(
        Arc::new(arrow_schema::Schema::new_with_metadata(
            fields,
            schema.metadata().clone(),
        )),
        columns,
    )?)
}

/// Deterministically permutes a batch's rows, so min/max statistics stop ordering
/// the data along the key.
fn shuffle_batch(batch: &RecordBatch) -> Result<RecordBatch> {
    use rand::seq::SliceRandom;
    use rand::SeedableRng;

    let rows = batch.num_rows();
    let mut indices: Vec<u32> = (0..rows as u32).collect();
    let mut rng = rand_pcg::Pcg32::seed_from_u64(0x5450_4348_5348_5546);
    indices.shuffle(&mut rng);
    let index = arrow_array::UInt32Array::from(indices);
    Ok(arrow_select::take::take_record_batch(batch, &index)?)
}

fn main() -> Result<()> {
    generate(&Args::parse())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finite_zipf_frequencies_and_correlated_segments() {
        let skew = Skew::new(17, 100, 1.2);
        let mut observed = [0_u64; 100];
        for order in 1..=100_000 {
            let key = skew.customer(order);
            observed[key as usize - 1] += 1;
        }
        let normalizer: f64 = (1..=100u32).map(|r| f64::from(r).powf(-1.2)).sum();
        for rank in [1, 2, 5, 10, 50, 100] {
            let key = skew.key_at_rank(rank) - 1;
            let expected = 100_000.0 * (rank as f64).powf(-1.2) / normalizer;
            assert!((observed[key as usize] as f64 - expected).abs() < 6.0 * expected.sqrt());
        }
        assert_eq!(skew.segment(1 + skew.offset as i64), "BUILDING");
        for segment in SEGMENTS {
            assert_eq!(
                (1..=100).filter(|k| skew.segment(*k) == segment).count(),
                20
            );
        }
    }

    #[test]
    fn shards_reproduce_whole_order_keys_and_small_dimensions() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut args = Args {
            out: root.path().join("all"),
            sf: 0.01,
            zipf: 1.2,
            seed: 7,
            correlate: true,
            part: 1,
            parts: 1,
            row_group_rows: 122_880,
            rows_per_file: 0,
            shuffle: false,
            null_fraction: 0.0,
            null_key_fraction: 0.0,
            string_keys: false,
            key_salt: "tpch-robustness-v1".into(),
        };
        generate(&args)?;
        assert!(generate(&args).is_err());
        fn orders(path: &Path) -> Result<Vec<(i64, i64)>> {
            let file = File::open(path.join("orders.parquet"))?;
            let reader =
                parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(file)?
                    .build()?;
            let mut rows = vec![];
            for batch in reader {
                let batch = batch?;
                let col = |name| -> Result<&Int64Array> {
                    Ok(batch
                        .column_by_name(name)
                        .ok_or("missing key")?
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .ok_or("wrong key type")?)
                };
                rows.extend(
                    col("o_orderkey")?
                        .values()
                        .iter()
                        .copied()
                        .zip(col("o_custkey")?.values().iter().copied()),
                );
            }
            Ok(rows)
        }
        let whole = orders(&args.out)?;
        let mut shards = vec![];
        args.parts = 2;
        for part in 1..=2 {
            args.part = part;
            args.out = root.path().join(part.to_string());
            generate(&args)?;
            shards.extend(orders(&args.out)?);
            let manifest: serde_json::Value =
                serde_json::from_slice(&fs::read(args.out.join("manifest.json"))?)?;
            assert_eq!(manifest["rows"]["nation"], if part == 1 { 25 } else { 0 });
            assert_eq!(manifest["rows"]["region"], if part == 1 { 5 } else { 0 });
        }
        assert_eq!(shards, whole);
        assert!(whole.iter().all(|(_, c)| (1..=1500).contains(c)));
        Ok(())
    }
}
