// Copyright 2026 Brisk Developers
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

use brisk_ir::DataType;
use brisk_ir::Field;
use brisk_ir::ScalarValue;
use brisk_vector::Vector;

use super::stripe::write_stripe;
use super::*;
use crate::object_store::SimulatedObjectStore;
use crate::object_store::SimulatedObjectStoreConfig;
use crate::sink::commit_sink;
use crate::sink::staging_dir_for;
use crate::sink::DriverSinkWriter;
use crate::sink::SinkConfig;
use crate::sink::SinkFormat;

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("brisk-db-test-{}", new_run_id()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn batch(schema: &Schema, columns: &[Vec<ScalarValue>]) -> RowVector {
    let vectors = schema
        .fields
        .iter()
        .zip(columns)
        .map(|(f, col)| Arc::new(Vector::from_scalars(&f.data_type, col).unwrap()))
        .collect();
    RowVector::new(Arc::new(schema.clone()), vectors).unwrap()
}

fn ints(values: &[i64]) -> RowVector {
    let schema = Schema::new(vec![Field::new("id", DataType::Int64, false)]);
    batch(
        &schema,
        &[values.iter().copied().map(ScalarValue::Int64).collect()],
    )
}

fn inspect(path: &Path) -> BriskDb {
    BriskDb::inspect_location(&path.to_string_lossy(), StorageCredentials::default()).unwrap()
}

fn scan(source: &BriskTableSource) -> Vec<RowVector> {
    let (morsels, _) = source.plan_morsels(None, &[], READ_BATCH_ROWS).unwrap();
    morsels
        .iter()
        .flat_map(|m| source.read_morsel(m, READ_BATCH_ROWS).unwrap())
        .collect()
}

#[test]
fn opening_an_existing_database_needs_no_sibling_write_lock() {
    let dir = TestDir::new();
    let path = dir.0.join("existing.brisk");
    BriskDb::open_or_create_local(&path).unwrap();
    std::fs::create_dir(dir.0.join(".brisk-lock-existing.brisk")).unwrap();
    let db = BriskDb::open_or_create_local(&path).unwrap();
    assert!(db.tables().unwrap().is_empty());
}

#[test]
fn all_types_nulls_and_empty_tables() {
    let values = [
        ScalarValue::Boolean(true),
        ScalarValue::Int32(-3),
        ScalarValue::Int64(500_000_000_000),
        ScalarValue::Float32(-1.5),
        ScalarValue::Float64(3.25),
        ScalarValue::Utf8("long aligned UTF-8 🦀".into()),
        ScalarValue::Date32(5_124),
        ScalarValue::TimestampMicros(1_000_000_000_000),
        ScalarValue::Decimal128(-12_345, 8, 2),
        ScalarValue::Variant(brisk_ir::variant::parse_json(r#"{"a":[2,null]}"#).unwrap()),
        ScalarValue::Null(DataType::Null),
    ];
    let schema = Schema::new(
        values
            .iter()
            .enumerate()
            .map(|(i, value)| Field::new(format!("v{i}"), value.data_type(), true))
            .collect(),
    );
    let columns: Vec<_> = values
        .iter()
        .map(|v| vec![v.clone(), ScalarValue::Null(v.data_type())])
        .collect();
    let data = batch(&schema, &columns);
    let dir = TestDir::new();
    let path = dir.0.join("types.brisk");
    BriskDb::open_or_create_local(&path).unwrap();
    BriskDb::append_batches(&path, "rows", &schema, std::slice::from_ref(&data)).unwrap();
    BriskDb::create_table(&path, "empty", &schema).unwrap();
    let db = inspect(&path);
    assert_eq!(
        db.tables().unwrap(),
        [("empty".into(), schema.clone()), ("rows".into(), schema)]
    );
    assert_eq!(
        scan(&db.open_table("rows", Some("rows")).unwrap()),
        vec![data]
    );
    assert!(scan(&db.open_table("empty", Some("empty")).unwrap()).is_empty());
    let error = db.open_table("auto", None).err().unwrap();
    assert!(error.message.contains("empty, rows"));
}

#[test]
fn projected_remote_ranges_and_stage_pruning() {
    let dir = TestDir::new();
    let path = dir.0.join("remote.brisk");
    let key = path.to_string_lossy();
    let schema = Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("label", DataType::Utf8, false),
    ]);
    for id in [1, 8] {
        let data = batch(
            &schema,
            &[
                vec![ScalarValue::Int64(id)],
                vec![ScalarValue::Utf8("payload".repeat(10))],
            ],
        );
        BriskDb::append_batches(&path, "data", &schema, &[data]).unwrap();
    }
    let store = Arc::new(SimulatedObjectStore::new(SimulatedObjectStoreConfig {
        ttfb_ms: 0.0,
        ttfb_jitter_ms: 0.0,
        per_stream_mb_s: 0.0,
        total_bandwidth_mb_s: 0.0,
        ..Default::default()
    }));
    let db = BriskDb::inspect_reader(
        key.to_string(),
        LocationReader::Remote(store.clone()),
        None,
        Default::default(),
    )
    .unwrap();
    let metrics = store.metrics().unwrap();
    assert_eq!(metrics.snapshot().get_requests, 1);
    let source = db.open_table("data", None).unwrap();
    let filter = brisk_ir::col("id").gt(Expr::Literal(ScalarValue::Int64(5)));
    let (morsels, plan) = source
        .plan_morsels(Some(&[0]), std::slice::from_ref(&filter), READ_BATCH_ROWS)
        .unwrap();
    assert_eq!((plan.total_files, plan.pruned_files), (2, 1));
    let before = metrics.snapshot();
    let output = source.read_morsel(&morsels[0], 1).unwrap();
    assert_eq!(output[0].get_row(0), vec![ScalarValue::Int64(8)]);
    let after = metrics.snapshot();
    assert_eq!(after.get_requests - before.get_requests, 1);
    assert_eq!(
        after.bytes_transferred - before.bytes_transferred,
        plan.bytes_scanned
    );

    let encoded = source.encode_stage_source(&[filter]).unwrap().unwrap();
    let reopened =
        crate::stage_scan::decode_stage_source("data", &schema, &encoded, vec![]).unwrap();
    let (_, stats) = reopened.plan_morsels(None, &[], READ_BATCH_ROWS).unwrap();
    assert_eq!((stats.total_files, stats.pruned_files), (2, 1));
}

#[test]
fn torn_tail_slot_fallback_and_append_recovery() {
    let context = brisk_ir::GlobalContext::builder_from_host().build();
    let _guard = context.enter();
    let dir = TestDir::new();
    let path = dir.0.join("recovery.brisk");
    let first = ints(&[1, 2]);
    BriskDb::append_batches(&path, "data", &first.schema, std::slice::from_ref(&first)).unwrap();
    let before = inspect(&path).root;
    let second = ints(&[3, 4]);
    BriskDb::append_batches(&path, "data", &second.schema, std::slice::from_ref(&second)).unwrap();
    let latest = inspect(&path).root;
    assert_eq!(latest.generation, before.generation + 1);
    let mut file = OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::End(0)).unwrap();
    file.write_all(b"partial write").unwrap();
    assert_eq!(inspect(&path).root, latest);
    file.seek(SeekFrom::Start(latest.slot())).unwrap();
    file.write_all(&[0; ROOT_BYTES]).unwrap();
    // Model a filesystem where both writes landed in the same timestamp tick.
    let cache = context.extension_or_init(|_| CatalogCache::default());
    cache.0.lock().unwrap().as_mut().unwrap().version =
        crate::caching::metadata_version(&file.metadata().unwrap()).unwrap();
    assert_eq!(inspect(&path).root, before);
    let replacement = ints(&[9]);
    BriskDb::append_batches(
        &path,
        "data",
        &replacement.schema,
        std::slice::from_ref(&replacement),
    )
    .unwrap();
    let db = inspect(&path);
    assert_eq!(db.root.generation, latest.generation);
    assert_eq!(file.metadata().unwrap().len(), db.root.committed_len);
    assert_eq!(
        scan(&db.open_table("data", None).unwrap()),
        vec![first, replacement]
    );
}

#[test]
fn fragments_commit_and_compaction_preserve_named_tables() {
    let dir = TestDir::new();
    let path = dir.0.join("database.brisk");
    let first = ints(&[1, 2]);
    let mut config = SinkConfig::new(&path);
    config.table_name = Some("target".into());
    config.format = SinkFormat::Brisk;
    config.write_mode = SinkWriteMode::Append;
    let staging = staging_dir_for(&path, &new_run_id());
    let mut one =
        DriverSinkWriter::new(config.clone(), (*first.schema).clone(), &staging, 0, 0).unwrap();
    let mut two =
        DriverSinkWriter::new(config.clone(), (*first.schema).clone(), &staging, 1, 0).unwrap();
    one.write_batch(&first).unwrap();
    let second = ints(&[3, 4]);
    two.write_batch(&second).unwrap();
    let summary = commit_sink(
        &config,
        &first.schema,
        vec![two.finish().unwrap(), one.finish().unwrap()],
    )
    .unwrap();
    assert_eq!(summary.rows_written, 4);
    BriskDb::create_table(&path, "empty", &first.schema).unwrap();
    let prior = inspect(&path);
    let dry = compact_brisk_db(&path, true).unwrap();
    assert_eq!(dry.stripes_after, 1);
    assert_eq!(inspect(&path).root, prior.root);
    let report = compact_brisk_db(&path, false).unwrap();
    assert_eq!(
        (report.tables, report.stripes_before, report.stripes_after),
        (2, 2, 1)
    );
    assert!(report.bytes_reclaimed > 0);
    assert_eq!(
        scan(&prior.open_table("target", Some("target")).unwrap()),
        vec![first, second]
    );
    let compacted = inspect(&path);
    assert_eq!(
        scan(&compacted.open_table("target", Some("target")).unwrap()),
        vec![ints(&[1, 2, 3, 4])]
    );
    assert!(scan(&compacted.open_table("empty", Some("empty")).unwrap()).is_empty());
}

#[test]
fn nan_is_not_a_zone_map_bound() {
    let schema = Schema::new(vec![Field::new("f", DataType::Float64, true)]);
    let values = batch(
        &schema,
        &[vec![
            ScalarValue::Float64(2.0),
            ScalarValue::Float64(f64::NAN),
        ]],
    );
    let mut out = Cursor::new(Vec::new());
    out.set_position(DATA_START);
    let stripe = write_stripe(&mut out, &schema, &values, &StripeOptions::default()).unwrap();
    assert!(stripe.columns[0].stats().unwrap().min.is_none());
    assert!(stripe.columns[0].stats().unwrap().max.is_none());
}

#[test]
fn reads_original_catalog_without_codec_field() {
    let dir = TestDir::new();
    let path = dir.0.join("legacy.brisk");
    std::fs::write(&path, include_bytes!("fixtures/legacy_v1.bin")).unwrap();
    let db = inspect(&path);
    assert!(db.catalog.tables["legacy"]
        .stripes
        .iter()
        .flat_map(|s| &s.columns)
        .all(|col| col.codec == ColumnCodec::Lz4));
    let source = db.open_table("legacy", None).unwrap();
    let mut rows: Vec<_> = scan(&source)
        .iter()
        .flat_map(|b| (0..b.num_rows).map(|i| b.get_row(i)))
        .collect();
    rows.sort_by(|a, b| a[0].partial_cmp(&b[0]).unwrap());
    assert_eq!(
        rows,
        [
            vec![ScalarValue::Int64(0), ScalarValue::Utf8("storage".into())],
            vec![ScalarValue::Int64(1), ScalarValue::Null(DataType::Utf8)],
            vec![ScalarValue::Int64(2), ScalarValue::Utf8("storage".into())],
        ]
    );
}

#[test]
fn explicit_codecs_roundtrip_and_check_block_crc() {
    use crate::adaptive_encoder::EncoderProfile;
    for (name, codec) in [
        ("uncompressed", ColumnCodec::Uncompressed),
        ("lz4", ColumnCodec::Lz4),
        ("snappy", ColumnCodec::Snappy),
        ("zstd(1)", ColumnCodec::Zstd { level: 1 }),
        ("zstd(2)", ColumnCodec::Zstd { level: 2 }),
        ("zstd", ColumnCodec::Zstd { level: 3 }),
        ("zstd(22)", ColumnCodec::Zstd { level: 22 }),
    ] {
        let dir = TestDir::new();
        let path = dir.0.join("blocks.brisk");
        let data = ints(&(0..16384).map(|n| n / 8).collect::<Vec<_>>());
        let mut fragment = BriskFragment::new(
            Cursor::new(Vec::new()),
            &data.schema,
            &BriskWriteOptions {
                compression: Some(name.into()),
                ..BriskWriteOptions::default()
            },
        )
        .unwrap();
        fragment.write_batch(&data).unwrap();
        let (encoded, _, _) = fragment.finish().unwrap();
        let mut encoded = encoded.into_inner();
        std::fs::write(&path, &encoded).unwrap();
        let db = inspect(&path);
        let col = &db.catalog.tables["data"].stripes[0].columns[0];
        assert_eq!(col.codec, codec);
        let direct = crate::pread::PreadFile::open(&path).unwrap();
        let payload = col
            .read_payload(Some(&direct), &mut std::iter::empty())
            .unwrap();
        assert_eq!(payload.as_slice().len() as u64, col.uncompressed_len);
        assert_eq!(scan(&db.open_table("data", None).unwrap()), [data]);
        encoded[col.blocks[0].offset as usize] ^= 0x80;
        std::fs::write(&path, encoded).unwrap();
        let direct_error = col
            .read_payload(Some(&direct), &mut std::iter::empty())
            .err()
            .unwrap();
        assert_eq!(direct_error.code, brisk_ir::ErrorCode::DataCorruption);
        let corrupted = inspect(&path).open_table("data", None).unwrap();
        let (morsels, _) = corrupted.plan_morsels(None, &[], READ_BATCH_ROWS).unwrap();
        let err = corrupted
            .read_morsel(&morsels[0], READ_BATCH_ROWS)
            .unwrap_err();
        assert_eq!(err.code, brisk_ir::ErrorCode::DataCorruption);
        assert!(err.message.contains("block checksum"));
    }
    for name in ["gzip", "zstd(0)", "zstd(23)", "zstd(-1)", "zstd(2.5)"] {
        let err = CodecChoice::parse(EncoderProfile::Balanced, Some(name))
            .err()
            .unwrap();
        assert_eq!(err.code, brisk_ir::ErrorCode::InvalidSql);
    }
}

#[test]
fn automatic_codec_uses_bounded_column_probe() {
    use crate::adaptive_encoder::EncoderProfile;
    let mut state = 0xdea1_822c_3845_e743u64;
    let entropy: Vec<_> = (0..70_000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect();
    let repeated = vec![0; 8192];
    for profile in [
        EncoderProfile::FastQuery,
        EncoderProfile::Balanced,
        EncoderProfile::CompactArchive,
    ] {
        assert_eq!(
            CodecChoice::Auto(profile)
                .choose(&entropy, &DataType::Int64)
                .unwrap(),
            ColumnCodec::Uncompressed
        );
    }
    assert_eq!(
        CodecChoice::Auto(EncoderProfile::FastQuery)
            .choose(&repeated, &DataType::Utf8)
            .unwrap(),
        ColumnCodec::Lz4
    );
    assert_eq!(
        CodecChoice::default()
            .choose(&repeated, &DataType::Utf8)
            .unwrap(),
        ColumnCodec::Zstd { level: 3 }
    );
    assert_eq!(
        CodecChoice::Auto(EncoderProfile::CompactArchive)
            .choose(&repeated, &DataType::Int64)
            .unwrap(),
        ColumnCodec::Zstd { level: 3 }
    );
}

fn one_column(ty: DataType, data: Vec<ScalarValue>) -> RowVector {
    let schema = Schema::new(vec![Field::new("v", ty, true)]);
    batch(&schema, &[data])
}

fn encode_column(data: &RowVector, encoding: Option<&str>) -> (ColumnEncoding, Vec<u8>) {
    EncodingChoice::parse(encoding)
        .unwrap()
        .encode(
            data.schema.field(0),
            data.column(0),
            crate::adaptive_encoder::EncoderProfile::Balanced,
            CodecChoice::default(),
            data.decoded_bytes(),
        )
        .unwrap()
}

#[test]
fn auto_byte_stream_split_uses_compressed_float_probes() {
    let mut state = 0xd8c5_34ff_3a48_1ce8u64;
    let mut random = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mixed = one_column(
        DataType::Float64,
        (0..16_384)
            .map(|i| {
                let bits =
                    0x3ff0_0000_0000_0000 | (((i * 31) as u64) << 32) | (random() & 0xffff_ffff);
                ScalarValue::Float64(f64::from_bits(bits))
            })
            .collect(),
    );
    let noise = one_column(
        DataType::Float64,
        (0..16_384)
            .map(|_| ScalarValue::Float64(f64::from_bits(random())))
            .collect(),
    );
    for profile in [EncoderProfile::Balanced, EncoderProfile::CompactArchive] {
        for (data, expected) in [
            (&mixed, ColumnEncoding::ByteStreamSplit),
            (&noise, ColumnEncoding::Frame),
        ] {
            let (encoding, _) = EncodingChoice::Auto
                .encode(
                    data.schema.field(0),
                    data.column(0),
                    profile,
                    CodecChoice::Auto(profile),
                    data.decoded_bytes(),
                )
                .unwrap();
            assert_eq!(encoding, expected, "{profile:?}");
        }
    }
}

fn mount_frame(payload: &[u8]) -> RowVector {
    BriskFrame::mount_slab(brisk_vector::AlignedSlab::from_slice(payload)).unwrap()
}

#[test]
fn frame_normalization_preserves_nulls_and_float_identity() {
    let ty = DataType::Float64;
    let one = ScalarValue::Float64(-0.0);
    let null = ScalarValue::Null(ty.clone());
    for scalar in [one, null.clone()] {
        let data = one_column(ty.clone(), vec![scalar.clone(); 128]);
        let (encoding, bytes) = encode_column(&data, None);
        assert_eq!(encoding, ColumnEncoding::Frame);
        let decoded = mount_frame(&bytes);
        let Vector::Constant(value) = decoded.column(0).as_ref() else {
            panic!("expected constant frame")
        };
        assert_eq!(value.value, scalar);
        if let ScalarValue::Float64(v) = &value.value {
            assert_eq!(v.to_bits(), (-0.0f64).to_bits());
        }
    }

    let a = f64::from_bits(0x7ff8_0000_0000_0001);
    let b = f64::from_bits(0x7ff8_0000_0000_0002);
    let pattern = [
        ScalarValue::Float64(-0.0),
        ScalarValue::Float64(0.0),
        ScalarValue::Float64(a),
        ScalarValue::Float64(b),
        null,
    ];
    let values = pattern
        .iter()
        .cloned()
        .cycle()
        .take(512)
        .collect::<Vec<_>>();
    let input = one_column(ty.clone(), values.clone());
    let (encoding, bytes) = encode_column(&input, Some("dictionary"));
    assert_eq!(encoding, ColumnEncoding::Frame);
    let decoded = mount_frame(&bytes);
    let Vector::Dictionary(dict) = decoded.column(0).as_ref() else {
        panic!("expected dictionary frame")
    };
    assert_eq!(dict.values.len(), 4);
    for (row, scalar) in values.iter().enumerate() {
        match (dict.nulls.as_ref().unwrap().is_set(row), scalar) {
            (false, ScalarValue::Null(_)) => (),
            (true, ScalarValue::Float64(expected)) => {
                let ScalarValue::Float64(actual) = decoded.column(0).get_scalar(row) else {
                    panic!()
                };
                assert_eq!(actual.to_bits(), expected.to_bits());
            }
            _ => panic!("unexpected dictionary lane"),
        }
    }

    let distinct = one_column(
        ty,
        (0..1024)
            .map(|n| ScalarValue::Float64(f64::from_bits(n)))
            .collect(),
    );
    let (encoding, payload) = EncodingChoice::Auto
        .encode(
            distinct.schema.field(0),
            distinct.column(0),
            EncoderProfile::FastQuery,
            CodecChoice::Auto(EncoderProfile::FastQuery),
            distinct.decoded_bytes(),
        )
        .unwrap();
    assert_eq!(encoding, ColumnEncoding::Frame);
    assert!(matches!(
        mount_frame(&payload).column(0).as_ref(),
        Vector::Flat(_)
    ));
}

fn roundtrip_physical(data: &RowVector, mode: &str, expected: ColumnEncoding) -> Vec<u8> {
    let (encoding, raw) = encode_column(data, Some(mode));
    assert_eq!(encoding, expected);
    let decoded = encoding
        .decode_physical(
            &raw,
            &data.schema.field(0).data_type,
            data.num_rows,
            data.decoded_bytes(),
        )
        .unwrap();
    assert!(matches!(decoded, Vector::Flat(_)));
    for row in 0..data.num_rows {
        let actual = decoded.get_scalar(row);
        let expected = data.column(0).get_scalar(row);
        match (&actual, &expected) {
            (ScalarValue::Float64(a), ScalarValue::Float64(b)) => {
                assert_eq!(a.to_bits(), b.to_bits())
            }
            (ScalarValue::Float32(a), ScalarValue::Float32(b)) => {
                assert_eq!(a.to_bits(), b.to_bits())
            }
            _ => assert_eq!(actual, expected),
        }
    }
    raw
}

#[test]
fn narrow_packed_groups_roundtrip_partial_final_bytes() {
    for bits in 1..=8 {
        let max = (1i64 << bits) - 1;
        for tail in 0..8 {
            let mut values: Vec<_> = (0..16 + tail)
                .map(|row| ScalarValue::Int64((row * 13) & max))
                .collect();
            values[1] = ScalarValue::Null(DataType::Int64);
            values[2] = ScalarValue::Int64(max);
            let data = one_column(DataType::Int64, values);
            roundtrip_physical(&data, "for", ColumnEncoding::ForBitPack);
        }
    }
}

#[test]
fn physical_encodings_roundtrip_extremes_and_nulls() {
    let ty = DataType::Int64;
    let wide = one_column(
        ty.clone(),
        vec![
            ScalarValue::Int64(i64::MIN),
            ScalarValue::Null(ty.clone()),
            ScalarValue::Int64(i64::MAX),
        ],
    );
    roundtrip_physical(&wide, "for", ColumnEncoding::ForBitPack);
    assert_eq!(
        EncodingChoice::parse(Some("delta"))
            .unwrap()
            .encode(
                wide.schema.field(0),
                wide.column(0),
                EncoderProfile::Balanced,
                CodecChoice::default(),
                wide.decoded_bytes()
            )
            .unwrap_err()
            .code,
        brisk_ir::ErrorCode::Overflow
    );
    let date = one_column(
        DataType::Date32,
        vec![ScalarValue::Date32(i32::MIN), ScalarValue::Date32(i32::MAX)],
    );
    roundtrip_physical(&date, "for", ColumnEncoding::ForBitPack);
    roundtrip_physical(
        &one_column(DataType::Int32, vec![ScalarValue::Int32(7); 10]),
        "for",
        ColumnEncoding::ForBitPack,
    );

    let values = one_column(
        ty.clone(),
        (0..301)
            .map(|n| {
                if n % 43 == 0 {
                    ScalarValue::Null(ty.clone())
                } else {
                    ScalarValue::Int64(-1_000_000_000 - n * 2)
                }
            })
            .collect(),
    );
    roundtrip_physical(&values, "delta", ColumnEncoding::DeltaBitPack);

    let float = one_column(
        DataType::Float64,
        vec![
            ScalarValue::Float64(-0.0),
            ScalarValue::Null(DataType::Float64),
            ScalarValue::Float64(f64::from_bits(0x7ff8_0000_0000_0003)),
            ScalarValue::Float64(f64::NEG_INFINITY),
        ],
    );
    roundtrip_physical(&float, "byte_stream_split", ColumnEncoding::ByteStreamSplit);
    let float32 = one_column(
        DataType::Float32,
        vec![ScalarValue::Float32(-0.0), ScalarValue::Float32(f32::NAN)],
    );
    roundtrip_physical(
        &float32,
        "byte_stream_split",
        ColumnEncoding::ByteStreamSplit,
    );
    let dec = one_column(
        DataType::Decimal(10, 2),
        vec![
            ScalarValue::Decimal128(-999_999_999, 10, 2),
            ScalarValue::Null(DataType::Decimal(10, 2)),
            ScalarValue::Decimal128(43, 10, 2),
        ],
    );
    roundtrip_physical(&dec, "byte_stream_split", ColumnEncoding::ByteStreamSplit);
    roundtrip_physical(&dec, "rle", ColumnEncoding::Rle);

    let text = one_column(
        DataType::Utf8,
        [
            ScalarValue::Utf8("Unicode longer than inline 🦀".into()),
            ScalarValue::Null(DataType::Utf8),
            ScalarValue::Utf8("x".into()),
        ]
        .into_iter()
        .flat_map(|v| std::iter::repeat_n(v, 49))
        .collect(),
    );
    roundtrip_physical(&text, "rle", ColumnEncoding::Rle);
    assert_eq!(
        EncodingChoice::parse(Some("delta"))
            .unwrap()
            .encode(
                text.schema.field(0),
                text.column(0),
                EncoderProfile::Balanced,
                CodecChoice::default(),
                text.decoded_bytes()
            )
            .unwrap_err()
            .code,
        brisk_ir::ErrorCode::InvalidSql
    );
    let boolean = one_column(
        DataType::Boolean,
        [
            ScalarValue::Boolean(true),
            ScalarValue::Null(DataType::Boolean),
            ScalarValue::Boolean(false),
        ]
        .into_iter()
        .flat_map(|v| std::iter::repeat_n(v, 27))
        .collect(),
    );
    roundtrip_physical(&boolean, "rle", ColumnEncoding::Rle);
}

#[test]
fn nested_variant_column_frame_reads_only_complete_payloads() {
    let value =
        brisk_ir::variant::parse_json(r#"{"city":["Zürich",null],"values":[1,2]}"#).unwrap();
    let batch = one_column(DataType::Variant, vec![ScalarValue::Variant(value); 3]);
    let raw = BriskFrame::encode_batch(&batch);
    assert_eq!(mount_frame(&raw), batch);
    for size in 0..raw.len() {
        let partial = brisk_vector::AlignedSlab::from_slice(&raw[..size]);
        assert_eq!(
            BriskFrame::mount_slab(partial).unwrap_err().code,
            brisk_ir::ErrorCode::DataCorruption
        );
    }
}

#[test]
fn malformed_physical_payloads_return_data_corruption() {
    let int = one_column(
        DataType::Int64,
        vec![
            ScalarValue::Int64(11),
            ScalarValue::Null(DataType::Int64),
            ScalarValue::Int64(42),
        ],
    );
    let text = one_column(
        DataType::Utf8,
        vec![ScalarValue::Utf8("over inline length".into()); 8],
    );
    let dec = one_column(
        DataType::Decimal(2, 0),
        vec![ScalarValue::Decimal128(10, 2, 0)],
    );
    for (data, mode, encoding) in [
        (&int, "for", ColumnEncoding::ForBitPack),
        (&int, "delta", ColumnEncoding::DeltaBitPack),
        (&text, "rle", ColumnEncoding::Rle),
        (&dec, "byte_stream_split", ColumnEncoding::ByteStreamSplit),
    ] {
        let raw = roundtrip_physical(data, mode, encoding);
        let read = |payload: &[u8]| {
            encoding.decode_physical(
                payload,
                &data.schema.field(0).data_type,
                data.num_rows,
                data.decoded_bytes(),
            )
        };
        for size in 0..raw.len() {
            assert_eq!(
                read(&raw[..size]).unwrap_err().code,
                brisk_ir::ErrorCode::DataCorruption
            );
        }
        let mut extra = raw.clone();
        extra.push(0);
        assert!(read(&extra).is_err());
        let mut invalid = raw;
        match encoding {
            ColumnEncoding::ForBitPack => invalid[1] = 65,
            ColumnEncoding::DeltaBitPack => invalid[10] = 65,
            ColumnEncoding::Rle => invalid[9] = 0xff,
            ColumnEncoding::ByteStreamSplit => invalid[1] = 127,
            ColumnEncoding::Frame => unreachable!(),
        }
        assert_eq!(
            read(&invalid).unwrap_err().code,
            brisk_ir::ErrorCode::DataCorruption
        );
    }

    let (encoding, mut rle) = encode_column(&text, Some("rle"));
    let data_type = &text.schema.field(0).data_type;
    assert!(encoding
        .decode_physical(&rle, data_type, text.num_rows, text.num_rows * 16)
        .is_err());
    rle[..4].fill(0);
    assert!(encoding
        .decode_physical(&rle, data_type, text.num_rows, text.decoded_bytes())
        .is_err());
}

#[test]
fn compact_encodings_charge_logical_bytes_before_decode() {
    for name in ["rle", "for", "frame"] {
        let dir = TestDir::new();
        let path = dir.0.join("budget.brisk");
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let vector = Arc::new(Vector::new_constant(ScalarValue::Int64(42), 40_000));
        let data = RowVector::new(schema.clone(), vec![vector]).unwrap();
        let mut fragment = BriskFragment::new(
            Cursor::new(Vec::new()),
            &schema,
            &BriskWriteOptions {
                column_options: [(
                    "id".into(),
                    BriskColumnWriteOptions {
                        encoding: Some(name.into()),
                        ..Default::default()
                    },
                )]
                .into(),
                compression: Some("lz4".into()),
                ..BriskWriteOptions::default()
            },
        )
        .unwrap();
        fragment.write_batch(&data).unwrap();
        std::fs::write(&path, fragment.finish().unwrap().0.into_inner()).unwrap();

        let db = inspect(&path);
        let chunk = &db.catalog.tables["data"].stripes[0].columns[0];
        assert!(chunk.uncompressed_len < 1024);
        assert_eq!(chunk.logical_bytes, 320_000);
        let src = db.open_table("data", None).unwrap();
        let (morsels, _) = src.plan_morsels(None, &[], READ_BATCH_ROWS).unwrap();
        assert!(src
            .read_morsel_streaming(&morsels[0], READ_BATCH_ROWS, 4096, &mut |_| panic!(
                "over budget"
            ))
            .is_err());
        let budget = ScanByteBudget::new(Some(4096));
        let _scope = budget.enter();
        let err = src.read_morsel(&morsels[0], READ_BATCH_ROWS).unwrap_err();
        assert!(err.message.contains("max_scan_bytes"));
    }
}

#[test]
fn adaptive_stripes_use_payload_size_and_preserve_exact_row_counts() {
    let dir = TestDir::new();
    let path = dir.0.join("sizes.brisk");
    let make_const = |ty: DataType, value, rows| {
        let schema = Arc::new(Schema::new(vec![Field::new("v", ty, false)]));
        RowVector::new(schema, vec![Arc::new(Vector::new_constant(value, rows))]).unwrap()
    };
    let narrow = make_const(DataType::Int32, ScalarValue::Int32(4), 262_144 + 9);
    BriskDb::append_batches(
        &path,
        "narrow",
        &narrow.schema,
        std::slice::from_ref(&narrow),
    )
    .unwrap();
    let wide = make_const(DataType::Utf8, ScalarValue::Utf8("a".repeat(8192)), 6000);
    BriskDb::append_batches(&path, "wide", &wide.schema, std::slice::from_ref(&wide)).unwrap();
    let huge = make_const(DataType::Utf8, ScalarValue::Utf8("b".repeat(1 << 20)), 70);
    BriskDb::append_batches(&path, "huge", &huge.schema, std::slice::from_ref(&huge)).unwrap();
    let value = brisk_ir::variant::parse_json(&format!("\"{}\"", "c".repeat(8192))).unwrap();
    let variant = make_const(DataType::Variant, ScalarValue::Variant(value), 6000);
    BriskDb::append_batches(
        &path,
        "variant",
        &variant.schema,
        std::slice::from_ref(&variant),
    )
    .unwrap();
    let db = inspect(&path);
    let stripe_rows = |table: &str| {
        db.catalog.tables[table]
            .stripes
            .iter()
            .map(|s| s.num_rows)
            .collect::<Vec<_>>()
    };
    assert_eq!(stripe_rows("narrow"), [65_536, 65_536, 65_536, 65_536, 9]);
    assert_eq!(stripe_rows("wide"), [2048, 2048, 1904]);
    assert_eq!(stripe_rows("huge"), [63, 7]);
    assert_eq!(stripe_rows("variant"), [2048, 2048, 1904]);

    let mut fragment = BriskFragment::new(
        Cursor::new(Vec::new()),
        &narrow.schema,
        &BriskWriteOptions {
            stripe_rows: Some(100_000),
            ..BriskWriteOptions::default()
        },
    )
    .unwrap();
    fragment.write_batch(&narrow.slice(0, 150_000)).unwrap();
    fragment
        .write_batch(&narrow.slice(150_000, narrow.num_rows - 150_000))
        .unwrap();
    let path = dir.0.join("exact.brisk");
    std::fs::write(&path, fragment.finish().unwrap().0.into_inner()).unwrap();
    let db = inspect(&path);
    let rows: Vec<_> = db.catalog.tables["data"]
        .stripes
        .iter()
        .map(|s| s.num_rows)
        .collect();
    assert_eq!(rows, [100_000, 100_000, 62_153]);
    assert!(StripeSizing::default()
        .with_exact_rows(Some(1_048_577))
        .is_err());

    let report = compact_brisk_db(dir.0.join("sizes.brisk"), true).unwrap();
    assert_eq!(report.tables, 4);
    assert_eq!(report.stripes_after, 13);
}

#[test]
fn native_types_round_trip_in_brisk_encodings() {
    let binary = |byte| ScalarValue::Binary(vec![byte; 17]);
    let cases = [
        (
            DataType::Int8,
            ScalarValue::Int8(-128),
            ScalarValue::Int8(127),
        ),
        (
            DataType::Int16,
            ScalarValue::Int16(-32_768),
            ScalarValue::Int16(32_767),
        ),
        (
            DataType::UInt8,
            ScalarValue::UInt8(0),
            ScalarValue::UInt8(u8::MAX),
        ),
        (
            DataType::UInt16,
            ScalarValue::UInt16(0),
            ScalarValue::UInt16(u16::MAX),
        ),
        (
            DataType::UInt32,
            ScalarValue::UInt32(0),
            ScalarValue::UInt32(u32::MAX),
        ),
        (
            DataType::UInt64,
            ScalarValue::UInt64(u64::MAX - 100),
            ScalarValue::UInt64(u64::MAX),
        ),
        (DataType::Binary, binary(255), binary(128)),
    ];
    let dir = TestDir::new();
    for (ty, min, max) in cases {
        let schema = Schema::new(vec![Field::new("v", ty.clone(), true)]);
        let mut values = vec![min; 96];
        values.extend(vec![ScalarValue::Null(ty.clone()); 64]);
        values.extend(vec![max; 96]);
        let expected = batch(&schema, &[values]);
        let mut encodings = vec!["plain", "dictionary", "rle"];
        if ty.is_integer() {
            encodings.extend(["for", "byte_stream_split"]);
            if !matches!(
                ty,
                DataType::Int8
                    | DataType::Int16
                    | DataType::UInt8
                    | DataType::UInt16
                    | DataType::UInt32
            ) {
                encodings.push("delta");
            }
        }
        for encoding in encodings {
            let mut fragment = BriskFragment::new(
                Cursor::new(Vec::new()),
                &schema,
                &BriskWriteOptions {
                    column_options: [(
                        "v".into(),
                        BriskColumnWriteOptions {
                            encoding: Some(encoding.into()),
                            ..Default::default()
                        },
                    )]
                    .into(),
                    ..Default::default()
                },
            )
            .unwrap();
            fragment.write_batch(&expected).unwrap();
            let path = dir.0.join("encoded.brisk");
            std::fs::write(&path, fragment.finish().unwrap().0.into_inner()).unwrap();
            let src = inspect(&path).open_table("data", None).unwrap();
            assert_eq!(src.schema(), &schema);
            let (morsels, _) = src.plan_morsels(None, &[], READ_BATCH_ROWS).unwrap();
            let actual = src.read_morsel(&morsels[0], READ_BATCH_ROWS).unwrap();
            for row in 0..expected.num_rows {
                assert_eq!(
                    actual[0].get_row(row),
                    expected.get_row(row),
                    "{ty} {encoding} row {row}"
                );
            }
        }
    }
}

#[test]
fn catalog_deltas_bound_history_and_checkpoint_without_rewriting_data() {
    let dir = TestDir::new();
    let path = dir.0.join("history.brisk");
    BriskDb::open_or_create_local(&path).unwrap();
    let limit = catalog::MAX_CATALOG_DELTA_CHAIN;
    let keeper = ints(&[-1]);
    BriskDb::append_batches(
        &path,
        "keeper",
        &keeper.schema,
        std::slice::from_ref(&keeper),
    )
    .unwrap();
    let pinned = inspect(&path);
    for value in 0..limit + 2 {
        let rows = ints(&[value as i64]);
        BriskDb::append_batches(&path, "events", &rows.schema, std::slice::from_ref(&rows))
            .unwrap();
        let current = inspect(&path);
        let stats = current.storage_stats();
        assert_eq!(stats.generation, (value + 3) as u64);
        assert_eq!(stats.catalog_delta_depth, (value + 2) % (limit + 1));
        assert_eq!(stats.file_bytes, stats.committed_bytes);
        assert_eq!(stats.stripes, value + 2);
        assert!(stats.live_data_bytes > 0);
        assert_eq!(stats.tables, 2);
    }
    assert!(pinned.open_table("events", Some("events")).is_err());
    let events = inspect(&path).open_table("events", Some("events")).unwrap();
    assert_eq!(
        scan(&events),
        (0..limit + 2)
            .map(|value| ints(&[value as i64]))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        scan(&pinned.open_table("keeper", Some("keeper")).unwrap()),
        [keeper]
    );
}

#[test]
fn catalog_rejects_a_checked_self_reference_and_uses_alternate_root() {
    let dir = TestDir::new();
    let path = dir.0.join("catalog-cycle.brisk");
    let original = ints(&[27]);
    BriskDb::append_batches(
        &path,
        "t",
        &original.schema,
        std::slice::from_ref(&original),
    )
    .unwrap();
    let before = inspect(&path);
    let mut out = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let offset = out.seek(SeekFrom::End(0)).unwrap();
    let payload = serde_json::to_vec(&serde_json::json!({
        "magic": "BRSKDB01",
        "version": VERSION,
        "base": {
            "offset": offset,
            "compressed_len": 1,
            "uncompressed_len": 1,
            "crc32": 0,
        },
        "ops": [{"drop_table": {"name": "t"}}],
    }))
    .unwrap();
    // Publish a valid root and CRC whose catalog chain itself is invalid.
    let mut out = crate::local_io::AdmittedFile::new(out).unwrap();
    publish_local(&mut out, before.root.generation + 1, &payload).unwrap();
    let recovered = inspect(&path);
    assert_eq!(recovered.root, before.root);
    assert_eq!(scan(&recovered.open_table("t", None).unwrap()), [original]);
    assert!(recovered.storage_stats().reclaimable_bytes > 0);
}

#[test]
fn auto_compaction_uses_thresholds_and_preserves_pinned_readers() {
    let dir = TestDir::new();
    let path = dir.0.join("automatic.brisk");
    let live = ints(&[3, 5, 8]);
    let old = ints(&(0..5_000).collect::<Vec<_>>());
    BriskDb::append_batches(&path, "keep", &live.schema, std::slice::from_ref(&live)).unwrap();
    BriskDb::append_batches(&path, "drop", &old.schema, std::slice::from_ref(&old)).unwrap();
    let pinned = inspect(&path);
    BriskDb::drop_table(&path, "drop").unwrap();
    let before = inspect(&path).storage_stats();
    assert!(before.reclaimable_bytes > 0);
    assert!(
        compact_brisk_db_if_needed(&path, &BriskAutoCompactPolicy::default())
            .unwrap()
            .is_none()
    );
    let policy = BriskAutoCompactPolicy {
        min_file_bytes: 0,
        min_reclaimable_bytes: 1,
        min_reclaimable_fraction: 0.0,
    };
    let compacted = compact_brisk_db_if_needed(&path, &policy).unwrap().unwrap();
    assert_eq!(compacted.bytes_before, before.file_bytes);
    assert!(compacted.bytes_after < before.file_bytes);
    let after = inspect(&path);
    assert_eq!(after.storage_stats().catalog_delta_depth, 0);
    assert_eq!(after.storage_stats().generation, before.generation + 1);
    assert_eq!(scan(&after.open_table("keep", None).unwrap()), [live]);
    assert!(after.open_table("drop", Some("drop")).is_err());
    assert!(pinned.open_table("drop", Some("drop")).is_ok());
    assert!(compact_brisk_db_if_needed(&path, &policy)
        .unwrap()
        .is_none());
}

#[test]
fn native_column_options_validate_schema_and_legacy_catalog_json() {
    let old: BriskWriteOptions =
        serde_json::from_str(r#"{"encoding":"for","compression":"lz4","stripe_rows":8}"#).unwrap();
    assert!(old.column_options.is_empty());
    assert_eq!(old.stripe_rows, Some(8));
    let schema = Schema::new(vec![
        Field::new("text", DataType::Utf8, true),
        Field::new("n", DataType::Null, true),
    ]);
    let mut empty = SinkOptions::default();
    empty
        .column_options
        .insert("text".into(), Default::default());
    for options in [
        empty,
        SinkOptions::new().with_column_encoding("text", "delta"),
        SinkOptions::new().with_column_encoding("n", "dictionary"),
        SinkOptions::new().with_column_compression("absent", "lz4"),
        SinkOptions::new().with_column_compression("text", "bogus"),
    ] {
        let err = BriskWriteOptions::from_sink_options(&options)
            .validate_for_schema(&schema)
            .unwrap_err();
        assert_eq!(err.code, brisk_ir::ErrorCode::InvalidSql);
    }
}

#[test]
fn native_reads_hidden_filter_before_payload_and_reopens_changed_generation() {
    let dir = TestDir::new();
    let path = dir.0.join("late.brisk");
    let schema = Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("body", DataType::Utf8, false),
    ]);
    let input = batch(
        &schema,
        &[
            vec![ScalarValue::Int64(1), ScalarValue::Int64(3)],
            vec![
                ScalarValue::Utf8("a".repeat(4096)),
                ScalarValue::Utf8("b".repeat(4096)),
            ],
        ],
    );
    BriskDb::append_batches(&path, "records", &schema, std::slice::from_ref(&input)).unwrap();
    let db = inspect(&path);
    let source = db.open_table("records", None).unwrap();
    let rf = RuntimeFilter::from_i64_keys("id", &[2]);
    let (splits, _) = source
        .plan_morsels_with_runtime_filters(Some(&[1]), &[], &[rf], 1024)
        .unwrap();
    assert_eq!(splits.len(), 1);
    let staged = splits[0].downcast_custom::<BriskMorsel>().unwrap();
    let limit = staged.columns[staged.predicates[0].0].effective_bytes() as usize;
    let rejected = source.read_stripe(&splits[0], limit).unwrap();
    assert_eq!(rejected.num_rows, 0);
    let rf = RuntimeFilter::from_i64_keys("id", &[3]);
    let (splits, _) = source
        .plan_morsels_with_runtime_filters(Some(&[1]), &[], &[rf], 1024)
        .unwrap();
    let kept = source
        .read_stripe(&splits[0], usize::MAX)
        .unwrap()
        .compact();
    assert_eq!(kept.num_rows, 1);
    assert_eq!(kept.get_row(0), input.get_row(1)[1..]);
    BriskDb::append_batches(&path, "records", &schema, &[input]).unwrap();
    assert!(inspect(&path).root.generation > db.root.generation);
}
