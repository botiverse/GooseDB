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

use super::*;

pub(super) enum DictBytes<'a> {
    Chunk(&'a [u8]),
    Scratch(usize),
}

impl<'a> DictBytes<'a> {
    #[inline(always)]
    pub(super) fn as_slice<'b>(&'b self, scratch_dict_buf: &'b [u8]) -> &'b [u8]
    where
        'a: 'b,
    {
        match self {
            DictBytes::Chunk(s) => s,
            DictBytes::Scratch(len) => &scratch_dict_buf[..*len],
        }
    }
}

pub(super) struct PendingDict<'a> {
    pub(super) compressed: &'a [u8],
    pub(super) uncompressed_size: usize,
    pub(super) num_values: usize,
}

pub(super) enum FilterDictState<'a> {
    None,
    /// Zero-copy fixed-width dictionary bytes
    /// (`Int32`/`Date32`/`Int64`/`TimestampMicros`/`Float32`/`Float64`) backed by either the
    /// chunk slice (uncompressed) or reusable `scratch.dict_buf` (compressed).
    RawFixed {
        buf: DictBytes<'a>,
        num_values: usize,
        /// `Some(pass_count)` when `scratch.dict_pass_words` has been populated; `None` when
        /// lazy active-only evaluation is active (`active_in.len() * 2 < num_values`).
        pass_count: Option<usize>,
    },
    Decoded {
        values: DictionaryValues<'a>,
        pass: SelectivityVector,
    },
}

pub(super) enum DictionaryValues<'a> {
    Vector(Arc<Vector>),
    Bytes {
        buf: DictBytes<'a>,
        offsets: Vec<u32>,
    },
    Omitted,
}

impl DictionaryValues<'_> {
    pub(super) fn take(
        &self,
        ids: &[u32],
        dt: &DataType,
        scratch: &[u8],
    ) -> exn::Result<Vector, IoError> {
        let DictionaryValues::Bytes { buf, offsets } = self else {
            return match self {
                Self::Vector(vector) => Ok(vector.take(ids)),
                _ => exn::bail!(IoError::internal("Missing Parquet dictionary payload")),
            };
        };
        let data = buf.as_slice(scratch);
        if *dt == DataType::Utf8
            && data.len().saturating_add(
                offsets
                    .len()
                    .saturating_mul(size_of::<goose_vector::StringView>()),
            ) <= ids
                .len()
                .saturating_mul(size_of::<goose_vector::StringView>() / 2)
        {
            if ids.iter().any(|&id| id as usize >= offsets.len()) {
                exn::bail!(IoError::data_corruption(
                    "Parquet dictionary ID out of range"
                ));
            }
            // Copy the small dictionary once. Repeated IDs copy only their views.
            let values =
                super::rle_bitpack::gather_plain_utf8(data, offsets.len(), None, 0..offsets.len())?;
            return Ok(values.take_shared(ids));
        }
        let bytes = |id: u32| -> exn::Result<&[u8], IoError> {
            let id = id as usize;
            let end = *offsets
                .get(id)
                .ok_or_else(|| IoError::data_corruption("Parquet dictionary ID out of range"))?
                as usize;
            let previous = id.checked_sub(1).map_or(0, |i| offsets[i] as usize);
            Ok(&data[previous + 4..end])
        };
        if *dt == DataType::Utf8 {
            let mut builder = StringViewBuilder::with_capacity(ids.len());
            for &id in ids {
                let text = std::str::from_utf8(bytes(id)?)
                    .map_err(|_| IoError::data_corruption("Invalid Parquet dictionary UTF-8"))?;
                builder
                    .try_append_str(text)
                    .map_err(crate::error::from_vector)?;
            }
            Ok(Vector::Flat(builder.finish()))
        } else {
            let mut builder = BinaryViewBuilder::with_capacity(ids.len());
            for &id in ids {
                builder
                    .try_append(bytes(id)?)
                    .map_err(crate::error::from_vector)?;
            }
            Ok(Vector::Flat(builder.finish()))
        }
    }
}

pub(super) enum GatherDictState<'a> {
    None,
    RawFixed(DictBytes<'a>),
    Decoded(DictionaryValues<'a>, usize),
}

pub(super) fn load_column_chunk_slice<F>(
    col_meta: &ColumnChunkMetaData,
    load_chunk: F,
) -> exn::Result<ColumnChunkSlice, IoError>
where
    F: FnOnce(u64, usize) -> exn::Result<ColumnChunkSlice, IoError>,
{
    let (chunk_start, chunk_len) = col_meta.byte_range();
    let chunk_len = usize::try_from(chunk_len)
        .map_err(|_| IoError::data_corruption("Parquet column chunk exceeds addressable size"))?;
    load_chunk(chunk_start, chunk_len)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_long_dictionary_values_share_one_payload() {
        let text = "a repeated non-inline UTF-8 value 🪲";
        let mut bytes = Vec::from((text.len() as u32).to_le_bytes());
        bytes.extend_from_slice(text.as_bytes());
        let dict = DictionaryValues::Bytes {
            buf: DictBytes::Chunk(&bytes),
            offsets: vec![bytes.len() as u32],
        };
        let mut ids = [0; 257];
        let result = dict.take(&ids, &DataType::Utf8, &[]).unwrap();
        assert_eq!(result.get_scalar(256), ScalarValue::Utf8(text.into()));
        let Vector::Flat(FlatVector::Utf8 { buffers, .. }) = result else {
            panic!("expected string views")
        };
        assert_eq!(buffers.iter().map(|b| b.len()).sum::<usize>(), text.len());
        ids[144] = 1;
        assert!(dict.take(&ids, &DataType::Utf8, &[]).is_err());
    }
}
