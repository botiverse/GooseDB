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

use ahash::RandomState;
use goose_ir::types::canonical_f32_bits;
use goose_ir::types::canonical_f64_bits;
use goose_ir::ScalarValue;

use crate::runtime_filter::splitmix64;
use crate::vector::FlatVector;
use crate::vector::StringView;
use crate::vector::Vector;

const HASH_SEED0: u64 = 0x517c_c1b7_2722_0a95;
const HASH_SEED1: u64 = 0x9e37_79b9_7f4a_7c15;
const NULL_HASH: u64 = 0xd6e8_feb8_6659_fd93;

#[inline]
fn hash_state() -> RandomState {
    RandomState::with_seeds(HASH_SEED0, HASH_SEED1, 0x1234_5678, 0x9abc_def0)
}

#[inline]
fn combine_hash(h1: u64, h2: u64) -> u64 {
    h1.rotate_left(17) ^ h2.wrapping_mul(HASH_SEED0)
}

#[inline(always)]
fn hash_inline_string_view(view: &StringView) -> u64 {
    let w0 = (view.len as u64) | ((view.prefix_u32_le() as u64) << 32);
    let w1 = view.payload_u64_le();
    splitmix64(w0 ^ splitmix64(w1))
}

#[inline(always)]
fn hash_string_view(
    view: &StringView,
    buffers: &[crate::vector::StringBuffer],
    state: &RandomState,
) -> u64 {
    if view.is_inline() {
        hash_inline_string_view(view)
    } else {
        state.hash_one(view.as_bytes(buffers))
    }
}

/// Vectorized column hashing over raw typed slices (`splitmix64` for primitives & inline
/// StringViews, `ahash` for out-of-line strings).
pub fn hash_vector(vec: &Vector, hashes: &mut [u64], combine: bool) {
    assert_eq!(vec.len(), hashes.len());
    let flat_holder;
    let flat = match vec {
        Vector::Flat(f) => f,
        Vector::Constant(c) => {
            let h = hash_scalar(&c.value);
            if combine {
                for dst in hashes.iter_mut() {
                    *dst = combine_hash(*dst, h);
                }
            } else {
                hashes.fill(h);
            }
            return;
        }
        Vector::Dictionary(dict)
            if dict.values.len() < hashes.len()
                && matches!(dict.values.as_ref(), Vector::Flat(_)) =>
        {
            let mut values = vec![0; dict.values.len()];
            hash_vector(&dict.values, &mut values, false);
            for (row, (dst, &index)) in hashes.iter_mut().zip(dict.indices.as_slice()).enumerate() {
                let h = if dict.nulls.as_ref().is_some_and(|n| !n.is_set(row)) {
                    NULL_HASH
                } else {
                    values[index as usize]
                };
                *dst = if combine { combine_hash(*dst, h) } else { h };
            }
            return;
        }
        Vector::Dictionary(_) => {
            flat_holder = vec.to_flat();
            &flat_holder
        }
    };

    macro_rules! hash_slice_items {
        ($slice:expr, $nulls:expr, $hash_item:expr) => {{
            let slice = $slice;
            match ($nulls, combine) {
                (None, false) => {
                    for (dst, item) in hashes.iter_mut().zip(slice.iter()) {
                        *dst = $hash_item(item);
                    }
                }
                (None, true) => {
                    for (dst, item) in hashes.iter_mut().zip(slice.iter()) {
                        *dst = combine_hash(*dst, $hash_item(item));
                    }
                }
                (Some(n), false) => {
                    for (i, (dst, item)) in hashes.iter_mut().zip(slice.iter()).enumerate() {
                        *dst = if n.is_set(i) {
                            $hash_item(item)
                        } else {
                            NULL_HASH
                        };
                    }
                }
                (Some(n), true) => {
                    for (i, (dst, item)) in hashes.iter_mut().zip(slice.iter()).enumerate() {
                        let h = if n.is_set(i) {
                            $hash_item(item)
                        } else {
                            NULL_HASH
                        };
                        *dst = combine_hash(*dst, h);
                    }
                }
            }
        }};
    }

    match flat {
        FlatVector::Boolean { values, nulls, .. } => {
            for (i, dst) in hashes.iter_mut().enumerate() {
                let h = if nulls.as_ref().is_some_and(|n| !n.is_set(i)) {
                    NULL_HASH
                } else {
                    splitmix64(u64::from(values.is_set(i)) ^ HASH_SEED1)
                };
                *dst = if combine { combine_hash(*dst, h) } else { h };
            }
        }
        FlatVector::Int32 { values, nulls } | FlatVector::Date32 { values, nulls } => {
            hash_slice_items!(values.as_slice(), nulls, |&val: &i32| splitmix64(
                val as i64 as u64
            ));
        }
        FlatVector::Int64 { values, nulls } | FlatVector::TimestampMicros { values, nulls } => {
            hash_slice_items!(values.as_slice(), nulls, |&val: &i64| splitmix64(
                val as u64
            ));
        }
        FlatVector::Int8 { values, nulls } => {
            hash_slice_items!(values.as_slice(), nulls, |&val: &i8| splitmix64(val as u64));
        }
        FlatVector::Int16 { values, nulls } => {
            hash_slice_items!(values.as_slice(), nulls, |&val: &i16| splitmix64(
                val as u64
            ));
        }
        FlatVector::UInt8 { values, nulls } => {
            hash_slice_items!(values.as_slice(), nulls, |&val: &u8| splitmix64(u64::from(
                val
            )));
        }
        FlatVector::UInt16 { values, nulls } => {
            hash_slice_items!(values.as_slice(), nulls, |&val: &u16| splitmix64(
                u64::from(val)
            ));
        }
        FlatVector::UInt32 { values, nulls } => {
            hash_slice_items!(values.as_slice(), nulls, |&val: &u32| splitmix64(
                u64::from(val)
            ));
        }
        FlatVector::UInt64 { values, nulls } => {
            hash_slice_items!(values.as_slice(), nulls, |&val: &u64| splitmix64(val));
        }
        FlatVector::Float32 { values, nulls } => {
            hash_slice_items!(values.as_slice(), nulls, |&val: &f32| splitmix64(
                u64::from(canonical_f32_bits(val))
            ));
        }
        FlatVector::Decimal128 {
            values,
            nulls,
            scale,
            ..
        } => {
            hash_slice_items!(values.as_slice(), nulls, |&val: &i128| splitmix64(
                decimal_hash_bits(val, *scale)
            ));
        }
        FlatVector::Float64 { values, nulls } => {
            hash_slice_items!(values.as_slice(), nulls, |&val: &f64| splitmix64(
                canonical_f64_bits(val)
            ));
        }
        FlatVector::Utf8 {
            views,
            buffers,
            nulls,
        } => {
            // An input without backing buffers consists entirely of inline views.
            // Keep the variable-length byte hashing branch out of that slice loop.
            if buffers.is_empty() {
                hash_slice_items!(views.as_slice(), nulls, hash_inline_string_view);
            } else {
                let state = hash_state();
                hash_slice_items!(views.as_slice(), nulls, |view: &StringView| {
                    hash_string_view(view, buffers, &state)
                });
            }
        }
        FlatVector::Binary {
            views,
            buffers,
            nulls,
        } => {
            let state = hash_state();
            hash_slice_items!(
                views.as_slice(),
                nulls,
                |view: &crate::vector::BinaryView| { hash_string_view(&view.0, buffers, &state) }
            );
        }
        FlatVector::Variant {
            slices,
            arena,
            nulls,
        } => {
            let state = hash_state();
            let arena_bytes = arena.as_slice();
            hash_slice_items!(
                slices.as_slice(),
                nulls,
                |s: &crate::vector::VariantSlice| { state.hash_one(s.as_variant(arena_bytes)) }
            );
        }
    }
}

fn decimal_hash_bits(v: i128, s: i8) -> u64 {
    let (v, s) = goose_ir::decimal::normalize(v, s);
    if s == 0 && i64::try_from(v).is_ok() {
        return v as u64;
    }
    combine_hash(v as u64, combine_hash((v >> 64) as u64, s as u64))
}

fn hash_scalar(v: &ScalarValue) -> u64 {
    match v {
        ScalarValue::Null(_) => NULL_HASH,
        ScalarValue::Boolean(b) => splitmix64(u64::from(*b) ^ HASH_SEED1),
        ScalarValue::Int32(x) | ScalarValue::Date32(x) => splitmix64(*x as i64 as u64),
        ScalarValue::Int64(x) | ScalarValue::TimestampMicros(x) => splitmix64(*x as u64),
        ScalarValue::Int8(x) => splitmix64(*x as u64),
        ScalarValue::Int16(x) => splitmix64(*x as u64),
        ScalarValue::UInt8(x) => splitmix64(u64::from(*x)),
        ScalarValue::UInt16(x) => splitmix64(u64::from(*x)),
        ScalarValue::UInt32(x) => splitmix64(u64::from(*x)),
        ScalarValue::UInt64(x) => splitmix64(*x),
        ScalarValue::Float32(x) => splitmix64(u64::from(canonical_f32_bits(*x))),
        ScalarValue::Decimal128(v, _, s) => splitmix64(decimal_hash_bits(*v, *s)),
        ScalarValue::Float64(x) => splitmix64(canonical_f64_bits(*x)),
        ScalarValue::Utf8(s) => hash_byte_value(s.as_bytes()),
        ScalarValue::Binary(b) => hash_byte_value(b),
        ScalarValue::Variant(v) => hash_state().hash_one(v.as_ref()),
    }
}

fn hash_byte_value(bytes: &[u8]) -> u64 {
    if bytes.len() <= StringView::INLINE_MAX {
        hash_inline_string_view(&StringView::new_inline(bytes))
    } else {
        hash_state().hash_one(bytes)
    }
}
