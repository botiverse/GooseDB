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

use std::os::raw::c_int;
use std::os::raw::c_void;
use std::ptr;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use goose_ir::DataType;
use goose_ir::Field;
use goose_ir::ScalarValue;
use goose_ir::Schema;
use goose_vector::FlatVector;
use goose_vector::RowVector;
use goose_vector::Vector;

use super::export::release_arrow_array;
use super::export::split_arrow_batch;
use super::export::ArrayPrivateData;
use super::*;

#[test]
fn import_honors_struct_offset_validity_and_decimal_precision() {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "value",
        DataType::Int64,
        true,
    )]));
    let vector = Vector::from_scalars(
        &DataType::Int64,
        &[
            ScalarValue::Int64(1),
            ScalarValue::Int64(2),
            ScalarValue::Int64(3),
        ],
    )
    .unwrap();
    let batch = RowVector::new(schema, vec![Arc::new(vector)]).unwrap();
    let (schema, mut array) = export_arrow_batch(&batch).unwrap();
    let bits = [0b0000_0010u8];
    let mut buffers = [bits.as_ptr().cast::<c_void>()];
    array.length = 2;
    array.offset = 1;
    array.null_count = 1;
    array.buffers = buffers.as_mut_ptr();
    // SAFETY: Both structs and the replacement validity buffer live through import.
    let batch = unsafe { import_arrow_batch(&schema, &array) }.unwrap();
    assert_eq!(batch.get_row(0), vec![ScalarValue::Int64(2)]);
    assert_eq!(batch.get_row(1), vec![ScalarValue::Null(DataType::Int64)]);

    let schema = Arc::new(Schema::new(vec![Field::new(
        "value",
        DataType::Decimal(2, 0),
        false,
    )]));
    let decimal = Vector::Flat(FlatVector::Decimal128 {
        values: goose_vector::AlignedBuffer::from_slice(&[123i128]),
        precision: 2,
        scale: 0,
        nulls: None,
    });
    let batch = RowVector::new(schema, vec![Arc::new(decimal)]).unwrap();
    let (schema, array) = export_arrow_batch(&batch).unwrap();
    // SAFETY: Both structs originate in the exporter and remain alive through import.
    let error = unsafe { import_arrow_batch(&schema, &array) }.unwrap_err();
    assert_eq!(error.code, goose_ir::ErrorCode::Overflow);
}

#[test]
fn arrow_stream_partitions_utf8_and_variant_at_the_offset_limit() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("text", DataType::Utf8, false),
        Field::new("variant", DataType::Variant, false),
    ]));
    let text: Vec<_> = ["abcd", "ef", "ghij"]
        .into_iter()
        .map(|text| ScalarValue::Utf8(text.to_owned()))
        .collect();
    let values: Vec<_> = ["1", "\"abcdef\"", "3"]
        .into_iter()
        .map(|json| ScalarValue::Variant(goose_ir::variant::parse_json(json).unwrap()))
        .collect();
    let batch = RowVector::new_with_rows(
        schema,
        vec![
            Arc::new(Vector::from_scalars(&DataType::Utf8, &text).unwrap()),
            Arc::new(Vector::from_scalars(&DataType::Variant, &values).unwrap()),
        ],
        3,
    )
    .unwrap();
    let chunks = split_arrow_batch(batch.clone(), 8).unwrap();
    assert_eq!(
        chunks
            .iter()
            .map(|chunk| chunk.num_rows)
            .collect::<Vec<_>>(),
        [1, 1, 1]
    );
    for (row, chunk) in chunks.iter().enumerate() {
        assert_eq!(chunk.get_row(0), batch.get_row(row));
    }
    assert!(split_arrow_batch(batch, 7).is_err());
}

#[test]
fn arrow_array_release_catches_panicking_owned_buffer() {
    struct PanicOnDrop;
    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("panicking buffer destructor");
        }
    }
    let mut array = ArrowArray {
        release: Some(release_arrow_array),
        private_data: Box::into_raw(Box::new(ArrayPrivateData {
            _kept_alive: vec![Box::new(PanicOnDrop)],
            _buffer_ptrs: Vec::new(),
            _children_ptrs: Vec::new(),
            _children: Box::default(),
        }))
        .cast(),
        ..ArrowArray::empty()
    };
    // SAFETY: The array owns a matching private state and release callback.
    unsafe { release_arrow_array(&mut array) };
    assert!(array.is_released());
    assert!(array.private_data.is_null());
}

#[test]
fn arrow_c_stream_roundtrip_all_types_nulls_and_variant_extension() {
    let schema = Schema::new(vec![
        Field::new("b", DataType::Boolean, true),
        Field::new("i32", DataType::Int32, true),
        Field::new("i64", DataType::Int64, true),
        Field::new("f32", DataType::Float32, true),
        Field::new("f64", DataType::Float64, true),
        Field::new("dt", DataType::Date32, true),
        Field::new("ts", DataType::TimestampMicros, true),
        Field::new("dec", DataType::Decimal(10, 2), true),
        Field::new("s", DataType::Utf8, true),
        Field::new("v", DataType::Variant, true),
        Field::new("n", DataType::Null, true),
    ]);

    let v0 = goose_ir::variant::parse_json(r#"{"role":"user","steps":[1,2]}"#).unwrap();
    let v2 = goose_ir::variant::parse_json(r#"["ok",true]"#).unwrap();

    let batch = RowVector::new_with_rows(
        Arc::new(schema.clone()),
        vec![
            Arc::new(
                Vector::from_scalars(
                    &DataType::Boolean,
                    &[
                        ScalarValue::Boolean(true),
                        ScalarValue::Null(DataType::Boolean),
                        ScalarValue::Boolean(false),
                    ],
                )
                .unwrap(),
            ),
            Arc::new(
                Vector::from_scalars(
                    &DataType::Int32,
                    &[
                        ScalarValue::Int32(-7),
                        ScalarValue::Null(DataType::Int32),
                        ScalarValue::Int32(42),
                    ],
                )
                .unwrap(),
            ),
            Arc::new(
                Vector::from_scalars(
                    &DataType::Int64,
                    &[
                        ScalarValue::Int64(1_000_000_000_000),
                        ScalarValue::Int64(0),
                        ScalarValue::Null(DataType::Int64),
                    ],
                )
                .unwrap(),
            ),
            Arc::new(
                Vector::from_scalars(
                    &DataType::Float32,
                    &[
                        ScalarValue::Float32(1.5),
                        ScalarValue::Null(DataType::Float32),
                        ScalarValue::Float32(-2.25),
                    ],
                )
                .unwrap(),
            ),
            Arc::new(
                Vector::from_scalars(
                    &DataType::Float64,
                    &[
                        ScalarValue::Float64(3.125),
                        ScalarValue::Float64(-0.5),
                        ScalarValue::Null(DataType::Float64),
                    ],
                )
                .unwrap(),
            ),
            Arc::new(
                Vector::from_scalars(
                    &DataType::Date32,
                    &[
                        ScalarValue::Date32(20_000),
                        ScalarValue::Null(DataType::Date32),
                        ScalarValue::Date32(20_001),
                    ],
                )
                .unwrap(),
            ),
            Arc::new(
                Vector::from_scalars(
                    &DataType::TimestampMicros,
                    &[
                        ScalarValue::TimestampMicros(1_700_000_000_123_456),
                        ScalarValue::Null(DataType::TimestampMicros),
                        ScalarValue::TimestampMicros(0),
                    ],
                )
                .unwrap(),
            ),
            Arc::new(
                Vector::from_scalars(
                    &DataType::Decimal(10, 2),
                    &[
                        ScalarValue::Decimal128(12345, 10, 2),
                        ScalarValue::Null(DataType::Decimal(10, 2)),
                        ScalarValue::Decimal128(-99, 10, 2),
                    ],
                )
                .unwrap(),
            ),
            Arc::new(
                Vector::from_scalars(
                    &DataType::Utf8,
                    &[
                        ScalarValue::Utf8("short".into()),
                        ScalarValue::Null(DataType::Utf8),
                        ScalarValue::Utf8("a much longer out-of-line utf8 string".into()),
                    ],
                )
                .unwrap(),
            ),
            Arc::new(
                Vector::from_scalars(
                    &DataType::Variant,
                    &[
                        ScalarValue::Variant(v0.clone()),
                        ScalarValue::Null(DataType::Variant),
                        ScalarValue::Variant(v2.clone()),
                    ],
                )
                .unwrap(),
            ),
            Arc::new(Vector::new_null(DataType::Null, 3)),
        ],
        3,
    )
    .unwrap();

    let mut stream = export_arrow_stream(schema.clone(), vec![batch.clone(), batch.clone()]);
    assert!(!stream.is_released());
    // SAFETY: `stream` was just initialized by `export_arrow_stream`.
    let (imported_schema, imported_batches) = unsafe { import_arrow_stream(&mut stream) }.unwrap();
    assert!(stream.is_released());
    assert_eq!(imported_schema.fields.len(), schema.fields.len());
    for (a, b) in imported_schema.fields.iter().zip(schema.fields.iter()) {
        assert_eq!(a.name, b.name);
        assert_eq!(a.data_type, b.data_type);
        assert_eq!(a.nullable, b.nullable);
    }
    assert_eq!(imported_batches.len(), 2);
    for rb in &imported_batches {
        assert_eq!(rb.num_rows, 3);
        for r in 0..3 {
            assert_eq!(rb.get_row(r), batch.get_row(r));
        }
    }
}

#[test]
fn arrow_c_stream_release_callback_always_fires() {
    static RELEASED: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn dummy_get_schema(
        _s: *mut ArrowArrayStream,
        out: *mut ArrowSchema,
    ) -> c_int {
        let schema =
            export_arrow_schema(&Schema::new(vec![Field::new("x", DataType::Int64, false)]))
                .unwrap();
        // SAFETY: `out` is caller-allocated.
        unsafe { ptr::write(out, schema) };
        0
    }
    unsafe extern "C" fn dummy_get_next(_s: *mut ArrowArrayStream, out: *mut ArrowArray) -> c_int {
        // SAFETY: `out` is caller-allocated.
        unsafe { ptr::write(out, ArrowArray::empty()) };
        0
    }
    unsafe extern "C" fn dummy_release(s: *mut ArrowArrayStream) {
        RELEASED.fetch_add(1, Ordering::SeqCst);
        // SAFETY: `s` is non-null.
        unsafe { (*s).release = None };
    }

    let mut st = ArrowArrayStream {
        get_schema: Some(dummy_get_schema),
        get_next: Some(dummy_get_next),
        get_last_error: None,
        release: Some(dummy_release),
        private_data: ptr::null_mut(),
    };
    let before = RELEASED.load(Ordering::SeqCst);
    // SAFETY: `st` is a valid ArrowArrayStream.
    let (schema, batches) = unsafe { import_arrow_stream(&mut st) }.unwrap();
    assert_eq!(schema.len(), 1);
    assert!(batches.is_empty());
    assert_eq!(RELEASED.load(Ordering::SeqCst), before + 1);
    assert!(st.is_released());
}
