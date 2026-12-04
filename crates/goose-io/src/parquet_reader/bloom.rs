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

use std::sync::Arc;

use goose_ir::BinaryOp;
use goose_ir::DataType;
use goose_ir::ScalarValue;
use parquet::basic::Type;
use parquet::bloom_filter::Sbbf;
use parquet::bloom_filter::SbbfPushDecoder;
use parquet::DecodeResult;

use super::CachedParquetFile;
use crate::object_store::ByteRange;
use crate::object_store::CoalesceOptions;
use crate::object_store::ObjectStore;
use crate::parquet_decoder::EarlyPredicate;
use crate::IoError;

pub(super) fn excludes(
    file: &CachedParquetFile,
    group: usize,
    predicates: &[(usize, Vec<EarlyPredicate>)],
    store: Option<&Arc<dyn ObjectStore>>,
    coalesce: CoalesceOptions,
) -> exn::Result<bool, IoError> {
    let row_group = file.metadata.row_group(group);
    for (root, tests) in predicates {
        let range = &file.root_leaf_ranges[*root];
        if range.len() != 1 {
            continue;
        }
        let column = row_group.column(range.start);
        if column.bloom_filter_offset().is_none()
            || !matches!(
                super::metadata::scalar_encoding(column.column_descr()),
                Ok(None)
            )
        {
            continue;
        }
        let dtype = &file.file_schema.field(*root).data_type;
        let candidates = tests.iter().filter_map(|test| match test {
            EarlyPredicate::Cmp {
                op: BinaryOp::Eq,
                lit,
            } => Some(std::slice::from_ref(lit)),
            EarlyPredicate::InSet(values) if values.len() <= 64 => Some(values.as_slice()),
            _ => None,
        });
        let mut filter = None;
        for values in candidates {
            if filter.is_none() {
                filter = read_filter(file, column, store, coalesce)?;
            }
            let Some(filter) = &filter else {
                break;
            };
            if values
                .iter()
                .all(|v| may_contain(filter, dtype, column.column_type(), v) == Some(false))
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn read_filter(
    file: &CachedParquetFile,
    column: &parquet::file::metadata::ColumnChunkMetaData,
    store: Option<&Arc<dyn ObjectStore>>,
    coalesce: CoalesceOptions,
) -> exn::Result<Option<Sbbf>, IoError> {
    let Some(mut decoder) =
        SbbfPushDecoder::try_new(column).map_err(crate::object_store::parquet_error_to_io)?
    else {
        return Ok(None);
    };
    loop {
        match decoder
            .try_decode()
            .map_err(crate::object_store::parquet_error_to_io)?
        {
            DecodeResult::Data(filter) => return Ok((filter.num_blocks() != 0).then_some(filter)),
            DecodeResult::Finished => return Ok(None),
            DecodeResult::NeedsData(ranges) => {
                let mut requests = Vec::with_capacity(ranges.len());
                for range in &ranges {
                    if range.end > file.file_size
                        || range.start > range.end
                        || range.end - range.start > 4 * 1024 * 1024
                    {
                        return Ok(None);
                    }
                    requests.push(ByteRange::new(
                        range.start,
                        (range.end - range.start) as usize,
                    ));
                }
                let bytes = super::page_index::read_metadata_ranges(
                    &file.into(),
                    store,
                    &requests,
                    coalesce,
                )?;
                decoder
                    .push_ranges(ranges, bytes)
                    .map_err(crate::object_store::parquet_error_to_io)?;
            }
        }
    }
}

// Hash the physical plain-encoded value. A literal with a different representation
// cannot prove absence until its comparison semantics have been established.
fn may_contain(
    filter: &Sbbf,
    dtype: &DataType,
    physical: Type,
    value: &ScalarValue,
) -> Option<bool> {
    match (dtype, physical, value) {
        (DataType::Utf8, Type::BYTE_ARRAY, ScalarValue::Utf8(s)) => {
            Some(filter.check(s.as_bytes()))
        }
        (
            DataType::Binary,
            Type::BYTE_ARRAY | Type::FIXED_LEN_BYTE_ARRAY,
            ScalarValue::Binary(s),
        ) => Some(filter.check(s.as_slice())),
        (DataType::Int8 | DataType::Int16 | DataType::Int32, Type::INT32, v) => {
            Some(filter.check(&i32::try_from(v.as_integer()?).ok()?.to_le_bytes()[..]))
        }
        (DataType::Int64, Type::INT64, v) => {
            Some(filter.check(&i64::try_from(v.as_integer()?).ok()?.to_le_bytes()[..]))
        }
        (DataType::UInt8, Type::INT32, ScalarValue::UInt8(n)) => {
            Some(filter.check(&u32::from(*n).to_le_bytes()[..]))
        }
        (DataType::UInt16, Type::INT32, ScalarValue::UInt16(n)) => {
            Some(filter.check(&u32::from(*n).to_le_bytes()[..]))
        }
        (DataType::UInt32, Type::INT32, ScalarValue::UInt32(n)) => {
            Some(filter.check(&n.to_le_bytes()[..]))
        }
        (DataType::UInt64, Type::INT64, ScalarValue::UInt64(n)) => {
            Some(filter.check(&n.to_le_bytes()[..]))
        }
        (DataType::Date32, Type::INT32, ScalarValue::Date32(d)) => {
            Some(filter.check(&d.to_le_bytes()[..]))
        }
        _ => None,
    }
}
