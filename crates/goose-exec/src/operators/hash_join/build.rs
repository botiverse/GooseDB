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

use std::mem::MaybeUninit;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use fastant::Instant;
use goose_ir::BinaryOp;
use goose_ir::DataType;
use goose_ir::Expr;
use goose_ir::JoinType;
use goose_ir::ScalarValue;
use goose_ir::Schema;
use goose_vector::Bitmap;
use goose_vector::BloomFilter;
use goose_vector::FlatVector;
use goose_vector::MutableBitmap;
use goose_vector::MutableBuffer;
use goose_vector::RowVector;
use goose_vector::RuntimeFilter;
use goose_vector::RuntimeFilterKind;
use goose_vector::StringView;
use goose_vector::Vector;
use goose_vector::EXACT_BITSET_MAX_SPAN;
use parking_lot::Mutex;

use super::direct_memory_budget_from_pool;
use super::filter::fill_exact_bitset_chunks;
use super::filter::visit_int_chunk;
use super::filter::IntKeyChunk;
use super::filter::IntKeySource;
use super::lookup::Lookup;
use super::rf_memory_budget_from_pool;
use super::HashJoinTable;
use super::RF_DEFAULT_SELECTIVITY;
use crate::error::ExecError;
use crate::expr_eval::eval_expr;
use crate::memory_pool::estimate_batches_bytes;
use crate::memory_pool::MemoryPool;
use crate::memory_pool::MemoryReservation;
use crate::metrics::OperatorMetrics;
use crate::pool::MorselThreadPool;

/// Minimum per-column output payload size before splitting a single column copy across multiple
/// workers. Small and medium builds (e.g. `date_dim`, `supplier`, `part` <= ~4 MiB/col) stay on
/// column-level parallelism so thread wakeups and per-buffer page-fault contention never exceed
/// copy work; large builds (e.g. Q09 `lineitem` 261-522 MiB/col, DS78 104-413 MiB/col) fan out
/// proportionally across workers.
const MIN_PARALLEL_COPY_BYTES: usize = 16 * 1024 * 1024;
const BYTES_PER_COPY_WORKER: usize = 4 * 1024 * 1024;

type BuildKeyStats = exn::Result<Option<(Option<Arc<Vector>>, i64, i64, usize)>, ExecError>;

enum PrimSource<'a, T> {
    Flat(&'a [T], Option<&'a Bitmap>),
    Dict {
        indices: &'a [u32],
        values: &'a [T],
        outer_nulls: Option<&'a Bitmap>,
        val_nulls: Option<&'a Bitmap>,
    },
    Const(Option<T>, usize),
}

impl<T: Copy + Default> PrimSource<'_, T> {
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Flat(values, _) => values.len(),
            Self::Dict { indices, .. } => indices.len(),
            Self::Const(_, len) => *len,
        }
    }

    #[inline]
    fn has_nulls(&self) -> bool {
        match self {
            Self::Flat(_, nulls) => nulls.is_some(),
            Self::Dict {
                outer_nulls,
                val_nulls,
                ..
            } => outer_nulls.is_some() || val_nulls.is_some(),
            Self::Const(v, len) => v.is_none() && *len > 0,
        }
    }

    #[inline]
    fn write_into(&self, dst: &mut [MaybeUninit<T>]) {
        debug_assert_eq!(dst.len(), self.len());
        match self {
            Self::Flat(values, _) => {
                debug_assert_eq!(dst.len(), values.len());
                // SAFETY: `values` and `dst` are disjoint slices of length `values.len()`,
                // `MaybeUninit<T>` has identical size and alignment to `T`, and `T: Copy`.
                // Using `copy_nonoverlapping` ensures wide types like `i128` (`Decimal128`)
                // lower directly to `memcpy` instead of a scalar loop.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        values.as_ptr(),
                        dst.as_mut_ptr().cast::<T>(),
                        values.len(),
                    );
                }
            }
            Self::Dict {
                indices,
                values,
                outer_nulls: None,
                ..
            } => {
                for (slot, &idx) in dst.iter_mut().zip(*indices) {
                    slot.write(values[idx as usize]);
                }
            }
            Self::Dict {
                indices,
                values,
                outer_nulls: Some(bm),
                ..
            } => {
                for (r, (slot, &idx)) in dst.iter_mut().zip(*indices).enumerate() {
                    slot.write(if bm.is_set(r) {
                        values[idx as usize]
                    } else {
                        T::default()
                    });
                }
            }
            Self::Const(val, _) => {
                dst.fill(MaybeUninit::new(val.unwrap_or_default()));
            }
        }
    }
}

fn concat_prim_nulls<T: Copy + Default>(
    sources: &[PrimSource<'_, T>],
    total_rows: usize,
) -> Bitmap {
    let mut out = MutableBitmap::with_capacity(total_rows);
    for src in sources {
        match src {
            PrimSource::Flat(values, nulls) => out.append_range(*nulls, values.len()),
            PrimSource::Dict {
                indices,
                outer_nulls,
                val_nulls: None,
                ..
            } => out.append_range(*outer_nulls, indices.len()),
            PrimSource::Dict {
                indices,
                outer_nulls,
                val_nulls: Some(val_nulls),
                ..
            } => {
                for (r, &idx) in indices.iter().enumerate() {
                    let valid =
                        outer_nulls.is_none_or(|bm| bm.is_set(r)) && val_nulls.is_set(idx as usize);
                    out.push(valid);
                }
            }
            PrimSource::Const(Some(_), len) => out.append_range(None, *len),
            PrimSource::Const(None, len) => {
                for _ in 0..*len {
                    out.push(false);
                }
            }
        }
    }
    out.freeze()
}

fn parallel_copy_sources<T: Copy + Default + Send + Sync + 'static>(
    sources: &[PrimSource<'_, T>],
    total_rows: usize,
    drivers: usize,
) -> MutableBuffer<T> {
    parallel_copy_sources_with_threshold(
        sources,
        total_rows,
        drivers,
        MIN_PARALLEL_COPY_BYTES,
        BYTES_PER_COPY_WORKER,
    )
}

fn parallel_copy_sources_with_threshold<T: Copy + Default + Send + Sync + 'static>(
    sources: &[PrimSource<'_, T>],
    total_rows: usize,
    drivers: usize,
    min_parallel_bytes: usize,
    bytes_per_worker: usize,
) -> MutableBuffer<T> {
    let mut out = MutableBuffer::<T>::with_capacity(total_rows);
    if total_rows == 0 {
        return out;
    }
    let pool = MorselThreadPool::global();
    let total_bytes = total_rows.saturating_mul(std::mem::size_of::<T>());
    let byte_workers = if drivers <= 1 || total_bytes < min_parallel_bytes {
        1
    } else {
        (total_bytes / bytes_per_worker.max(1)).clamp(1, drivers)
    };
    let workers = byte_workers.min(sources.len()).max(1);
    if workers <= 1 {
        let dst = &mut out.spare_capacity_mut()[..total_rows];
        let mut off = 0usize;
        for s in sources {
            let n = s.len();
            s.write_into(&mut dst[off..off + n]);
            off += n;
        }
        assert_eq!(off, total_rows);
        // SAFETY: `off == total_rows`, so every element in `0..total_rows` was written above.
        unsafe {
            out.set_len(total_rows);
        }
        return out;
    }

    // Partition sources into `workers` contiguous groups so each worker owns a disjoint slice.
    let target = total_rows.div_ceil(workers);
    let mut groups: Vec<(usize, usize, usize)> = Vec::with_capacity(workers);
    let mut g_start = 0usize;
    let mut g_rows = 0usize;
    for (i, s) in sources.iter().enumerate() {
        g_rows += s.len();
        if g_rows >= target && groups.len() + 1 < workers && i + 1 < sources.len() {
            groups.push((g_start, i + 1, g_rows));
            g_start = i + 1;
            g_rows = 0;
        }
    }
    if g_start < sources.len() {
        groups.push((g_start, sources.len(), g_rows));
    }

    let mut rem = &mut out.spare_capacity_mut()[..total_rows];
    let mut dst_chunks: Vec<Mutex<&mut [MaybeUninit<T>]>> = Vec::with_capacity(groups.len());
    for &(_, _, rows) in &groups {
        let (head, tail) = rem.split_at_mut(rows);
        dst_chunks.push(Mutex::new(head));
        rem = tail;
    }
    assert!(rem.is_empty());

    pool.scope(groups.len(), &|gid| {
        let (s_start, s_end, _) = groups[gid];
        let mut dst = dst_chunks[gid].lock();
        let mut off = 0usize;
        for s in &sources[s_start..s_end] {
            let n = s.len();
            s.write_into(&mut dst[off..off + n]);
            off += n;
        }
        assert_eq!(off, dst.len());
    });
    // SAFETY: `rem.is_empty()` guarantees `dst_chunks` partition `0..total_rows` completely,
    // and each worker wrote every element of its disjoint chunk before `scope` returned.
    unsafe {
        out.set_len(total_rows);
    }
    out
}

fn parallel_copy_elem_bytes(dt: &DataType) -> Option<usize> {
    match dt {
        DataType::Int8 | DataType::UInt8 => Some(1),
        DataType::Int16 | DataType::UInt16 => Some(2),
        DataType::Int32 | DataType::UInt32 | DataType::Date32 | DataType::Float32 => Some(4),
        DataType::Int64 | DataType::UInt64 | DataType::TimestampMicros | DataType::Float64 => {
            Some(8)
        }
        DataType::Decimal(..) | DataType::Utf8 => Some(16),
        _ => None,
    }
}

fn supports_parallel_column(dt: &DataType, col_vecs: &[&Vector], total_rows: usize) -> bool {
    if col_vecs.len() < 2 {
        return false;
    }
    let Some(elem_bytes) = parallel_copy_elem_bytes(dt) else {
        return false;
    };
    if total_rows.saturating_mul(elem_bytes) < MIN_PARALLEL_COPY_BYTES {
        return false;
    }
    match dt {
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::UInt8
        | DataType::UInt16
        | DataType::UInt32
        | DataType::UInt64
        | DataType::Date32
        | DataType::TimestampMicros
        | DataType::Float32
        | DataType::Float64
        | DataType::Decimal(..) => col_vecs.iter().all(|v| match v {
            Vector::Flat(_) | Vector::Constant(_) => true,
            Vector::Dictionary(d) => matches!(d.values.as_ref(), Vector::Flat(_)),
        }),
        DataType::Utf8 => col_vecs.iter().all(|v| {
            matches!(
                v,
                Vector::Flat(FlatVector::Utf8 {
                    buffers,
                    nulls: None,
                    ..
                }) if buffers.is_empty()
            )
        }),
        _ => false,
    }
}

fn concat_column_fast(
    dt: &DataType,
    col_vecs: &[&Vector],
    total_rows: usize,
    drivers: usize,
) -> exn::Result<Vector, ExecError> {
    let qualifies = col_vecs.len() >= 2
        && drivers > 1
        && parallel_copy_elem_bytes(dt)
            .is_some_and(|w| total_rows.saturating_mul(w) >= MIN_PARALLEL_COPY_BYTES);
    if qualifies {
        if col_vecs.iter().any(|v| v.data_type() != *dt) {
            return Err(exn::Exn::new(ExecError::type_mismatch(
                "Type mismatch during hash join column concat",
            )));
        }
        macro_rules! primitive {
            ($variant:ident, $scalar:pat => $val:expr $(, $field:ident = $fval:expr)*) => {{
                let mut sources = Vec::with_capacity(col_vecs.len());
                let mut nullable = false;
                for v in col_vecs {
                    let src = match v {
                        Vector::Flat(FlatVector::$variant { values, nulls, .. }) => {
                            PrimSource::Flat(values.as_slice(), nulls.as_ref())
                        }
                        Vector::Dictionary(d) => match d.values.as_ref() {
                            Vector::Flat(FlatVector::$variant { values, nulls, .. }) => {
                                PrimSource::Dict {
                                    indices: d.indices.as_slice(),
                                    values: values.as_slice(),
                                    outer_nulls: d.nulls.as_ref(),
                                    val_nulls: nulls.as_ref(),
                                }
                            }
                            _ => {
                                return Vector::concat(dt, col_vecs).map_err(ExecError::from_vector);
                            }
                        },
                        Vector::Constant(c) => match &c.value {
                            ScalarValue::Null(_) => PrimSource::Const(None, c.len),
                            $scalar => PrimSource::Const(Some($val), c.len),
                            _ => {
                                return Vector::concat(dt, col_vecs).map_err(ExecError::from_vector);
                            }
                        },
                        _ => {
                            return Vector::concat(dt, col_vecs).map_err(ExecError::from_vector);
                        }
                    };
                    nullable |= src.has_nulls();
                    sources.push(src);
                }
                let nulls = nullable.then(|| concat_prim_nulls(&sources, total_rows));
                let values = parallel_copy_sources(&sources, total_rows, drivers).freeze();
                return Ok(Vector::Flat(FlatVector::$variant { values, nulls, $($field: $fval,)* }));
            }}
        }
        match dt {
            DataType::Int8 => primitive!(Int8, ScalarValue::Int8(v) => *v),
            DataType::Int16 => primitive!(Int16, ScalarValue::Int16(v) => *v),
            DataType::Int32 => primitive!(Int32, ScalarValue::Int32(v) => *v),
            DataType::Int64 => primitive!(Int64, ScalarValue::Int64(v) => *v),
            DataType::UInt8 => primitive!(UInt8, ScalarValue::UInt8(v) => *v),
            DataType::UInt16 => primitive!(UInt16, ScalarValue::UInt16(v) => *v),
            DataType::UInt32 => primitive!(UInt32, ScalarValue::UInt32(v) => *v),
            DataType::UInt64 => primitive!(UInt64, ScalarValue::UInt64(v) => *v),
            DataType::Date32 => primitive!(Date32, ScalarValue::Date32(v) => *v),
            DataType::TimestampMicros => {
                primitive!(TimestampMicros, ScalarValue::TimestampMicros(v) => *v)
            }
            DataType::Float32 => primitive!(Float32, ScalarValue::Float32(v) => *v),
            DataType::Float64 => primitive!(Float64, ScalarValue::Float64(v) => *v),
            DataType::Decimal(p, s) => {
                primitive!(Decimal128, ScalarValue::Decimal128(v, ..) => *v, precision = *p, scale = *s)
            }
            DataType::Utf8 => {
                // Fast parallel copy for inline-only non-null StringView columns (strings <= 12
                // bytes).
                let mut sources: Vec<PrimSource<'_, StringView>> =
                    Vec::with_capacity(col_vecs.len());
                let mut all_inline = true;
                for v in col_vecs {
                    if let Vector::Flat(FlatVector::Utf8 {
                        views,
                        buffers,
                        nulls: None,
                    }) = v
                    {
                        if buffers.is_empty() {
                            sources.push(PrimSource::Flat(views.as_slice(), None));
                            continue;
                        }
                    }
                    all_inline = false;
                    break;
                }
                if all_inline {
                    let views = parallel_copy_sources(&sources, total_rows, drivers).freeze();
                    return Ok(Vector::Flat(FlatVector::Utf8 {
                        views,
                        buffers: Arc::new(Vec::new()),
                        nulls: None,
                    }));
                }
            }
            _ => {}
        }
    }
    Vector::concat(dt, col_vecs).map_err(ExecError::from_vector)
}

fn compact_batches_fast(batches: Vec<RowVector>, drivers: usize) -> Vec<RowVector> {
    let total_raw: usize = batches.iter().map(|b| b.num_rows).sum();
    let needs_compact = batches.iter().any(|b| b.selection.is_some());
    if !needs_compact {
        return batches.into_iter().filter(|b| b.num_rows > 0).collect();
    }
    let workers = MorselThreadPool::effective_workers(total_raw, 8, drivers);
    if workers <= 1 || batches.len() < 4 {
        return batches
            .into_iter()
            .map(|b| b.compact())
            .filter(|b| b.num_rows > 0)
            .collect();
    }
    MorselThreadPool::global()
        .map(batches.len(), workers, |i| batches[i].compact())
        .into_iter()
        .filter(|b| b.num_rows > 0)
        .collect()
}

fn concat_projected_columns(
    compacted: &[RowVector],
    out_schema: Arc<Schema>,
    orig_cols: &[usize],
    total_rows: usize,
    drivers: usize,
) -> exn::Result<RowVector, ExecError> {
    let eff_drivers = MorselThreadPool::effective_workers(total_rows, 8, drivers);
    let col_inputs: Vec<Vec<&Vector>> = orig_cols
        .iter()
        .map(|&orig| compacted.iter().map(|b| b.columns[orig].as_ref()).collect())
        .collect();
    let mut cols: Vec<Option<Arc<Vector>>> = vec![None; orig_cols.len()];
    let mut parallel_slots = Vec::new();
    let mut other_slots = Vec::new();
    for (slot, inputs) in col_inputs.iter().enumerate() {
        let dt = &out_schema.field(slot).data_type;
        if eff_drivers > 1 && supports_parallel_column(dt, inputs, total_rows) {
            parallel_slots.push(slot);
        } else {
            other_slots.push(slot);
        }
    }
    // Large parallelizable columns (>= 16 MiB/col): run across columns concurrently while giving
    // each column a share of the driver budget so all cores stay busy without 16 threads slamming
    // one buffer's page faults or running null-bitmap concat serially on the main thread.
    if parallel_slots.len() == 1 {
        let slot = parallel_slots[0];
        let dt = &out_schema.field(slot).data_type;
        cols[slot] = Some(Arc::new(concat_column_fast(
            dt,
            &col_inputs[slot],
            total_rows,
            drivers,
        )?));
    } else if parallel_slots.len() > 1 {
        let outer_workers = parallel_slots.len().min(drivers);
        let per_col_drivers = (drivers / outer_workers).max(1);
        let built = MorselThreadPool::global().map(parallel_slots.len(), outer_workers, |i| {
            let slot = parallel_slots[i];
            let dt = &out_schema.field(slot).data_type;
            concat_column_fast(dt, &col_inputs[slot], total_rows, per_col_drivers).map(Arc::new)
        });
        for (slot, vec) in parallel_slots.into_iter().zip(built) {
            cols[slot] = Some(vec?);
        }
    }
    // Small/medium columns (< 16 MiB/col) and fallback columns (e.g. out-of-line Utf8): keep the
    // original column-level parallelism when all inputs are Flat (avoiding multiplied dictionary
    // flattening scratch and avoiding per-column parallel wakeup overhead on small builds).
    let serial_workers = eff_drivers.min(other_slots.len());
    if serial_workers > 1
        && other_slots.iter().all(|&slot| {
            col_inputs[slot]
                .iter()
                .all(|v| matches!(v, Vector::Flat(_)))
        })
    {
        let built = MorselThreadPool::global().map(other_slots.len(), serial_workers, |i| {
            let slot = other_slots[i];
            let dt = &out_schema.field(slot).data_type;
            concat_column_fast(dt, &col_inputs[slot], total_rows, 1).map(Arc::new)
        });
        for (slot, vec) in other_slots.into_iter().zip(built) {
            cols[slot] = Some(vec?);
        }
    } else {
        for slot in other_slots {
            let dt = &out_schema.field(slot).data_type;
            cols[slot] = Some(Arc::new(concat_column_fast(
                dt,
                &col_inputs[slot],
                total_rows,
                drivers,
            )?));
        }
    }
    let cols = cols.into_iter().map(Option::unwrap).collect();
    RowVector::new_with_rows(out_schema, cols, total_rows).map_err(ExecError::from_vector)
}

fn build_pruned_right_batch(
    compacted: &[RowVector],
    build_schema: &Arc<Schema>,
    right_output_indices: Option<&[usize]>,
    drivers: usize,
) -> exn::Result<(RowVector, Option<Vec<usize>>, usize), ExecError> {
    let total_rows = compacted.iter().try_fold(0usize, |rows, batch| {
        rows.checked_add(batch.num_rows)
            .ok_or_else(|| ExecError::overflow("Hash join build row count overflow"))
    })?;
    // u32::MAX is the chain terminator and must never identify a row.
    if total_rows > super::EMPTY_BUCKET as usize {
        return Err(exn::Exn::new(ExecError::overflow(
            "Hash join build has too many rows for its row IDs",
        )));
    }
    let Some(r_idxs) = right_output_indices else {
        let build_batch = if compacted.is_empty() {
            RowVector::empty(Arc::clone(build_schema))
        } else if compacted.len() == 1 {
            compacted[0].clone()
        } else if MorselThreadPool::effective_workers(total_rows, 8, drivers) > 1 {
            let all_cols: Vec<usize> = (0..build_schema.len()).collect();
            concat_projected_columns(
                compacted,
                Arc::clone(build_schema),
                &all_cols,
                total_rows,
                drivers,
            )?
        } else {
            RowVector::concat(Arc::clone(build_schema), compacted)
                .map_err(ExecError::from_vector)?
        };
        return Ok((build_batch, None, total_rows));
    };

    let mut slot_map = vec![usize::MAX; build_schema.len()];
    let mut kept_orig = Vec::new();
    for &orig in r_idxs {
        if orig < build_schema.len() && slot_map[orig] == usize::MAX {
            slot_map[orig] = kept_orig.len();
            kept_orig.push(orig);
        }
    }
    let kept_schema = Arc::new(build_schema.project(&kept_orig).map_err(ExecError::from)?);
    let build_batch = if total_rows == 0 {
        RowVector::empty(kept_schema)
    } else if kept_orig.is_empty() {
        RowVector::new_with_rows(kept_schema, vec![], total_rows).map_err(ExecError::from_vector)?
    } else if compacted.len() == 1 {
        let cols: Vec<Arc<Vector>> = kept_orig
            .iter()
            .map(|&ci| Arc::clone(&compacted[0].columns[ci]))
            .collect();
        RowVector::new_with_rows(kept_schema, cols, total_rows).map_err(ExecError::from_vector)?
    } else {
        concat_projected_columns(compacted, kept_schema, &kept_orig, total_rows, drivers)?
    };
    Ok((build_batch, Some(slot_map), total_rows))
}

fn try_build_typed_exact_rf(
    batches: &[RowVector],
    build_key_expr: &Expr,
    join_type: JoinType,
    probe_col: (&str, &DataType),
    estimated_selectivity: f64,
    metrics: &Arc<OperatorMetrics>,
    charge: &mut MemoryReservation,
) -> exn::Result<Option<RuntimeFilter>, ExecError> {
    let (probe_col_name, probe_col_type) = probe_col;
    let start = Instant::now();
    let rows = batches.iter().map(RowVector::active_rows).sum::<usize>();
    let budget = rf_memory_budget_from_pool(charge.pool());
    if BloomFilter::estimated_bytes(rows) > budget {
        return Ok(None);
    }
    let scratch = rows.saturating_mul(16);
    let max_filter = BloomFilter::estimated_bytes(rows)
        .saturating_mul(4)
        .max(8192)
        .min(((EXACT_BITSET_MAX_SPAN as usize) + 1).div_ceil(8))
        .min(budget);
    if charge
        .try_resize(scratch.saturating_add(max_filter))
        .is_err()
    {
        return Ok(None);
    }
    let vectors = batches
        .iter()
        .filter(|b| b.active_rows() > 0)
        .map(|b| eval_expr(build_key_expr, &b.compact()).map(|v| v.to_flat()))
        .collect::<Result<Vec<_>, _>>()?;
    let Some(rf) = RuntimeFilter::from_key_vectors_with_budget(
        probe_col_name,
        probe_col_type,
        &vectors,
        budget,
    )
    .filter(RuntimeFilter::is_exact) else {
        let _ = charge.try_resize(0);
        return Ok(None);
    };
    if join_type == JoinType::Inner {
        let valid = vectors
            .iter()
            .map(|v| v.nulls().map_or(v.len(), Bitmap::count_ones))
            .sum::<usize>();
        let distinct = match &rf.kind {
            RuntimeFilterKind::Empty => 0,
            RuntimeFilterKind::Int64 {
                exact_bitset: Some(set),
                ..
            } => set.cardinality(),
            _ => {
                let _ = charge.try_resize(0);
                return Ok(None);
            }
        };
        if valid != distinct {
            let _ = charge.try_resize(0);
            return Ok(None);
        }
    }
    metrics.add_rows_in(rows as u64);
    metrics.add_wall_ns(start.elapsed().as_nanos() as u64);
    charge.try_resize(rf.allocated_bytes())?;
    Ok(Some(rf.with_selectivity(estimated_selectivity)))
}

/// Borrows a collector's charge while attempting to build an index. Keeping the
/// loan reserved until success makes rollback atomic even under parallel builds.
struct BuildCharge<'a> {
    reservation: Option<MemoryReservation>,
    lender: Option<&'a mut MemoryReservation>,
    loan_bytes: usize,
}

impl<'a> BuildCharge<'a> {
    fn new(
        pool: Option<Arc<MemoryPool>>,
        mut lender: Option<&'a mut MemoryReservation>,
        input_bytes: usize,
    ) -> exn::Result<Self, ExecError> {
        let mut reservation = MemoryReservation::new(pool, "HashJoinBuild");
        let loan_bytes = if let Some(lender) = lender.as_deref_mut() {
            let loan = lender.bytes().min(input_bytes);
            reservation.take_charge(lender, input_bytes)?;
            loan
        } else {
            reservation.try_grow(input_bytes)?;
            0
        };
        Ok(Self {
            reservation: Some(reservation),
            lender,
            loan_bytes,
        })
    }

    fn bytes(&self) -> usize {
        self.reservation.as_ref().expect("build charge").bytes()
    }

    fn resize(&mut self, bytes: usize) -> exn::Result<(), ExecError> {
        self.reservation
            .as_mut()
            .expect("build charge")
            .try_resize(bytes.max(self.loan_bytes))
    }

    fn finish(mut self, bytes: usize) -> exn::Result<MemoryReservation, ExecError> {
        self.resize(bytes)?;
        self.lender = None;
        let mut reservation = self.reservation.take().expect("build charge");
        reservation.shrink(reservation.bytes().saturating_sub(bytes));
        Ok(reservation)
    }
}

impl Drop for BuildCharge<'_> {
    fn drop(&mut self) {
        if let Some(lender) = self.lender.take() {
            lender
                .take_charge(
                    self.reservation.as_mut().expect("build charge"),
                    self.loan_bytes,
                )
                .expect("restoring a held input charge cannot require new memory");
        }
    }
}

impl HashJoinTable {
    #[cfg(test)]
    pub fn build(
        batches: Vec<RowVector>,
        build_schema: Arc<Schema>,
        build_key_exprs: &[Expr],
        join_type: JoinType,
        right_output_indices: Option<&[usize]>,
        metrics: Arc<OperatorMetrics>,
    ) -> exn::Result<Self, ExecError> {
        Self::build_with_drivers(
            batches,
            build_schema,
            build_key_exprs,
            join_type,
            right_output_indices,
            metrics,
            MorselThreadPool::global().num_workers(),
        )
    }

    #[cfg(test)]
    pub(crate) fn build_with_drivers(
        batches: Vec<RowVector>,
        build_schema: Arc<Schema>,
        build_key_exprs: &[Expr],
        join_type: JoinType,
        right_output_indices: Option<&[usize]>,
        metrics: Arc<OperatorMetrics>,
        drivers: usize,
    ) -> exn::Result<Self, ExecError> {
        Self::build_with_drivers_and_pool(
            batches,
            build_schema,
            build_key_exprs,
            join_type,
            right_output_indices,
            metrics,
            drivers,
            None,
            &[],
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Mirrors HashJoinTable::build_with_drivers plus the optional query MemoryPool"
    )]
    pub(crate) fn build_with_drivers_and_pool(
        batches: Vec<RowVector>,
        build_schema: Arc<Schema>,
        build_key_exprs: &[Expr],
        join_type: JoinType,
        right_output_indices: Option<&[usize]>,
        metrics: Arc<OperatorMetrics>,
        drivers: usize,
        memory_pool: Option<Arc<MemoryPool>>,
        null_equals_null: &[bool],
    ) -> exn::Result<Self, ExecError> {
        Self::build_with_input_charge(
            batches,
            build_schema,
            build_key_exprs,
            join_type,
            right_output_indices,
            metrics,
            drivers,
            memory_pool,
            None,
            null_equals_null,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Transfer the previous build-side charge into the join table"
    )]
    pub(crate) fn build_with_input_charge(
        batches: Vec<RowVector>,
        build_schema: Arc<Schema>,
        build_key_exprs: &[Expr],
        join_type: JoinType,
        right_output_indices: Option<&[usize]>,
        metrics: Arc<OperatorMetrics>,
        drivers: usize,
        memory_pool: Option<Arc<MemoryPool>>,
        input_charge: Option<&mut MemoryReservation>,
        null_equals_null: &[bool],
    ) -> exn::Result<Self, ExecError> {
        let drivers = drivers.max(1).min(MorselThreadPool::global().num_workers());
        let t0 = Instant::now();
        if join_type.appends_subquery_value() {
            return Err(exn::Exn::new(ExecError::internal(
                "Scalar and mark joins require the subquery join executor",
            )));
        }
        let rf_memory_budget = rf_memory_budget_from_pool(memory_pool.as_ref());
        let max_direct_bytes = direct_memory_budget_from_pool(memory_pool.as_ref());
        let input_bytes = estimate_batches_bytes(&batches);
        let mut reservation = BuildCharge::new(memory_pool.clone(), input_charge, input_bytes)?;
        let compacted = {
            let _phase = goose_ir::timeline::phase("compact input");
            compact_batches_fast(batches, drivers)
        };
        let (build_batch, right_col_map, n) = {
            let _phase = goose_ir::timeline::phase("copy build columns");
            build_pruned_right_batch(&compacted, &build_schema, right_output_indices, drivers)?
        };

        let matched_bytes = if matches!(join_type, JoinType::Right | JoinType::Full) {
            n
        } else {
            0
        };
        let payload_bytes = build_batch
            .approx_memory_bytes()
            .saturating_add(matched_bytes);
        reservation.resize(payload_bytes.max(reservation.bytes()))?;

        let matched_build = if matches!(join_type, JoinType::Right | JoinType::Full) {
            (0..n).map(|_| AtomicBool::new(false)).collect()
        } else {
            Vec::new()
        };

        if n == 0 || join_type == JoinType::Cross {
            let reservation = reservation.finish(payload_bytes)?;
            metrics.add_rows_in(n as u64);
            metrics.add_wall_ns(t0.elapsed().as_nanos() as u64);
            return Ok(Self {
                build_batch,
                right_col_map,
                index: None,
                rf_reservation: Mutex::new(MemoryReservation::new(
                    memory_pool.clone(),
                    "RuntimeFilter",
                )),
                rf_pool: memory_pool,
                build_key_col: None,
                matched_build,
                drivers,
                rf_memory_budget,
                join_type,
                metrics,
                _reservation: reservation,
            });
        }

        let key_ordinal = |key: &Expr| {
            let expr = match key {
                Expr::Alias { expr, .. } => expr.as_ref(),
                other => other,
            };
            if let Expr::Column {
                id,
                qualifier,
                name,
                ..
            } = expr
            {
                build_schema.resolve_column(*id, qualifier.as_deref(), name)
            } else {
                None
            }
        };
        let build_key_col = match build_key_exprs {
            [key] => key_ordinal(key),
            _ => None,
        };

        let keys_phase = goose_ir::timeline::phase("evaluate build keys");
        let mut build_keys = Vec::with_capacity(build_key_exprs.len());
        for ke in build_key_exprs {
            let slot = key_ordinal(ke).map(|i| right_col_map.as_ref().map_or(i, |map| map[i]));
            if let Some(col) = slot.and_then(|slot| build_batch.columns.get(slot)) {
                build_keys.push(Arc::clone(col));
            } else if compacted.len() == 1 {
                build_keys.push(eval_expr(ke, &compacted[0])?);
            } else {
                let pool = MorselThreadPool::global();
                let key_drivers = MorselThreadPool::effective_workers(n, 8, drivers);
                let parts = pool
                    .map(compacted.len(), key_drivers, |i| {
                        eval_expr(ke, &compacted[i])
                    })
                    .into_iter()
                    .collect::<Result<Vec<_>, _>>()?;
                let dt = parts[0].data_type();
                let refs: Vec<&Vector> = parts.iter().map(|v| v.as_ref()).collect();
                build_keys.push(Arc::new(concat_column_fast(&dt, &refs, n, drivers)?));
            }
        }
        drop(compacted);
        drop(keys_phase);
        let lookup = {
            let _phase = goose_ir::timeline::phase("construct lookup");
            Lookup::build_reserved(
                build_keys.iter().map(|v| v.to_flat()).collect(),
                n,
                drivers,
                max_direct_bytes,
                null_equals_null,
                |bytes| reservation.resize(payload_bytes.saturating_add(bytes)),
            )?
        };
        let index = (!lookup.is_all_null_single_int()).then_some(lookup);
        let total_table_bytes = build_batch
            .approx_memory_bytes()
            .saturating_add(matched_bytes)
            .saturating_add(index.as_ref().map_or(0, Lookup::approx_memory_bytes));
        let reservation = reservation.finish(total_table_bytes)?;
        metrics.add_rows_in(n as u64);
        metrics.add_wall_ns(t0.elapsed().as_nanos() as u64);
        Ok(Self {
            build_batch,
            right_col_map,
            rf_reservation: Mutex::new(MemoryReservation::new(
                memory_pool.clone(),
                "RuntimeFilter",
            )),
            rf_pool: memory_pool,
            build_key_col,
            index,
            matched_build,
            drivers,
            rf_memory_budget,
            join_type,
            metrics,
            _reservation: reservation,
        })
    }

    /// Returns `(original_right_key_col, key_data_type)` when this table is backed by a
    /// runtime-verified unique integer key, proving every build column is
    /// functionally determined by the join key.
    pub(crate) fn unique_integer_key_col(&self) -> Option<(usize, DataType)> {
        let col = self.build_key_col?;
        let dt = self.index.as_ref()?.unique_integer_type()?;
        Some((col, dt))
    }

    /// Attempts to build ONLY an exact bitset (or empty) `RuntimeFilter` for an Inner or LeftSemi
    /// equijoin without allocating `buckets`, `next`, or concatenating `build_batch`.
    ///
    /// For `JoinType::Inner`, strictly verifies key uniqueness (returning `Ok(None)` immediately
    /// on any duplicate key so caller falls back to full hash table build).
    #[cfg(test)]
    pub(super) fn try_build_exact_rf_only(
        batches: &[RowVector],
        build_key_expr: &Expr,
        join_type: JoinType,
        probe_col_name: &str,
        probe_col_type: &DataType,
        estimated_selectivity: f64,
        metrics: &Arc<OperatorMetrics>,
    ) -> exn::Result<Option<RuntimeFilter>, ExecError> {
        let mut charge = MemoryReservation::new(None, "RuntimeFilter");
        Self::try_build_reserved_exact_rf(
            batches,
            build_key_expr,
            join_type,
            probe_col_name,
            probe_col_type,
            estimated_selectivity,
            metrics,
            &mut charge,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "The elision proof shares the join's runtime-filter reservation"
    )]
    pub(crate) fn try_build_reserved_exact_rf(
        batches: &[RowVector],
        build_key_expr: &Expr,
        join_type: JoinType,
        probe_col_name: &str,
        probe_col_type: &DataType,
        estimated_selectivity: f64,
        metrics: &Arc<OperatorMetrics>,
        charge: &mut MemoryReservation,
    ) -> exn::Result<Option<RuntimeFilter>, ExecError> {
        if matches!(join_type, JoinType::Inner | JoinType::LeftSemi)
            && matches!(
                probe_col_type,
                DataType::TimestampMicros | DataType::Decimal(..)
            )
        {
            return try_build_typed_exact_rf(
                batches,
                build_key_expr,
                join_type,
                (probe_col_name, probe_col_type),
                estimated_selectivity,
                metrics,
                charge,
            );
        }
        if !matches!(join_type, JoinType::Inner | JoinType::LeftSemi)
            || !matches!(
                probe_col_type,
                DataType::Int32 | DataType::Date32 | DataType::Int64
            )
        {
            return Ok(None);
        }

        let t0 = Instant::now();
        let total_active: usize = batches.iter().map(|b| b.active_rows()).sum();
        if total_active == 0 {
            metrics.add_rows_in(0);
            metrics.add_wall_ns(t0.elapsed().as_nanos() as u64);
            return Ok(Some(RuntimeFilter::empty(probe_col_name)));
        }

        let probe_is_i32 = matches!(probe_col_type, DataType::Int32 | DataType::Date32);
        let check_unique = join_type == JoinType::Inner;

        let eval_batch_minmax = |b: &RowVector| -> BuildKeyStats {
            if b.active_rows() == 0 {
                return Ok(Some((None, i64::MAX, i64::MIN, 0)));
            }
            let kv = eval_expr(build_key_expr, b)?;
            if (kv.data_type() == DataType::Date32) != (*probe_col_type == DataType::Date32)
                || !matches!(
                    kv.data_type(),
                    DataType::Int32 | DataType::Date32 | DataType::Int64
                )
            {
                return Ok(None);
            }
            let (mut lo, mut hi, mut cnt) = (i64::MAX, i64::MIN, 0usize);
            let chunk = IntKeyChunk::new(
                IntKeySource::Vector(kv.as_ref()),
                b.selection.as_ref(),
                0..b.num_rows,
            );
            if visit_int_chunk(&chunk, probe_is_i32, |v| {
                lo = lo.min(v);
                hi = hi.max(v);
                cnt += 1;
                true
            })
            .is_none()
            {
                return Ok(None);
            }
            Ok(Some((Some(kv), lo, hi, cnt)))
        };

        let use_parallel = batches.len() >= 2
            && MorselThreadPool::effective_workers(
                total_active,
                8,
                MorselThreadPool::global().num_workers(),
            ) > 1;
        let batch_stats: Vec<BuildKeyStats> = if use_parallel {
            MorselThreadPool::global().map(
                batches.len(),
                MorselThreadPool::global().num_workers(),
                |bi| eval_batch_minmax(&batches[bi]),
            )
        } else {
            batches.iter().map(eval_batch_minmax).collect()
        };

        let mut eval_keys = Vec::with_capacity(batches.len());
        let mut min_k = i64::MAX;
        let mut max_k = i64::MIN;
        let mut valid_cnt = 0usize;
        for (bi, stat) in batch_stats.into_iter().enumerate() {
            let Some((kv, lo, hi, cnt)) = stat? else {
                return Ok(None);
            };
            if cnt > 0 {
                min_k = min_k.min(lo);
                max_k = max_k.max(hi);
                valid_cnt += cnt;
                eval_keys.push((
                    kv.expect("non-empty batch key"),
                    batches[bi].selection.clone(),
                ));
            }
        }

        if valid_cnt == 0 {
            metrics.add_rows_in(total_active as u64);
            metrics.add_wall_ns(t0.elapsed().as_nanos() as u64);
            return Ok(Some(RuntimeFilter::empty(probe_col_name)));
        }

        let span = (max_k as i128) - (min_k as i128);
        let budget = rf_memory_budget_from_pool(charge.pool());
        if !goose_vector::exact_bitset_allowed_with_budget(span, valid_cnt, budget) {
            // Elision replaces the entire lookup. Its buckets and row links alone
            // can cost more than an exact bitmap on a moderately sparse key.
            // If the bucket count overflows, no lookup savings can be credited.
            let lookup_bytes = super::hash_bucket_count(valid_cnt).ok().map_or(0, |slots| {
                slots
                    .saturating_add(valid_cnt)
                    .saturating_mul(size_of::<u32>())
            });
            if (span + 1 + 63) / 64 * 8 > budget.min(lookup_bytes) as i128 {
                return Ok(None);
            }
        }

        let num_words = ((span as usize) + 1).div_ceil(64);
        if charge.try_resize(num_words.saturating_mul(8)).is_err() {
            return Ok(None);
        }
        let chunks: Vec<_> = eval_keys
            .iter()
            .map(|(kv, sel)| {
                IntKeyChunk::new(IntKeySource::Vector(kv.as_ref()), sel.as_ref(), 0..kv.len())
            })
            .collect();
        let Some(bitset) = fill_exact_bitset_chunks(
            &chunks,
            (min_k, max_k),
            probe_is_i32,
            check_unique,
            use_parallel,
            None,
        ) else {
            let _ = charge.try_resize(0);
            return Ok(None);
        };
        let Some(rf) = RuntimeFilter::from_int_domain(
            probe_col_name,
            probe_col_type,
            min_k,
            max_k,
            Some(bitset.into()),
            estimated_selectivity,
        ) else {
            let _ = charge.try_resize(0);
            return Ok(None);
        };
        metrics.add_rows_in(total_active as u64);
        metrics.add_wall_ns(t0.elapsed().as_nanos() as u64);
        Ok(Some(rf))
    }

    #[cfg(test)]
    pub(super) fn build_runtime_filter(
        &self,
        probe_col_name: &str,
        probe_col_type: &DataType,
        estimated_selectivity: f64,
    ) -> Option<RuntimeFilter> {
        self.build_runtime_filter_at(0, probe_col_name, probe_col_type, estimated_selectivity)
    }

    /// Builds an advisory min/max range runtime filter for a probe column constrained by a
    /// normalized residual inequality `probe_col <op> build_col` (`Lt`, `LtEq`, `Gt`, `GtEq`).
    pub(crate) fn build_residual_bound_rf(
        &self,
        build_col_idx: usize,
        op: BinaryOp,
        probe_col_name: &str,
        probe_col_type: &DataType,
    ) -> Option<RuntimeFilter> {
        if !matches!(
            self.join_type,
            JoinType::Inner | JoinType::LeftSemi | JoinType::Right
        ) || !matches!(
            op,
            BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq
        ) {
            return None;
        }
        let phys_idx = match &self.right_col_map {
            Some(map) => *map.get(build_col_idx)?,
            None => build_col_idx,
        };
        let col = self.build_batch.columns.get(phys_idx)?;
        let n = self.build_batch.num_rows;
        if n == 0 {
            return Some(RuntimeFilter::empty(probe_col_name));
        }

        let col_dt = col.data_type();
        let probe_is_i32 = match (probe_col_type, &col_dt) {
            (DataType::Int32, DataType::Int32 | DataType::Int64)
            | (DataType::Date32, DataType::Date32) => true,
            (DataType::Int64, DataType::Int32 | DataType::Int64)
            | (DataType::TimestampMicros, DataType::TimestampMicros) => false,
            _ => return None,
        };

        let scan_bounds = |start: usize, end: usize| -> (i64, i64, usize) {
            let (mut min_b, mut max_b, mut cnt) = (i64::MAX, i64::MIN, 0usize);
            let chunk = IntKeyChunk::new(IntKeySource::Vector(col.as_ref()), None, start..end);
            visit_int_chunk(&chunk, false, |v| {
                min_b = min_b.min(v);
                max_b = max_b.max(v);
                cnt += 1;
                true
            });
            (min_b, max_b, cnt)
        };

        let bound_workers = MorselThreadPool::effective_workers(n, 8, self.drivers);
        let (min_b, max_b, valid_cnt) = if bound_workers > 1 {
            let chunk = n.div_ceil(bound_workers);
            let tasks = n.div_ceil(chunk);
            let parts = MorselThreadPool::global().map(tasks, bound_workers, |tid| {
                let start = tid * chunk;
                let end = (start + chunk).min(n);
                scan_bounds(start, end)
            });
            parts.into_iter().fold(
                (i64::MAX, i64::MIN, 0usize),
                |(lo, hi, c), (plo, phi, pc)| {
                    if pc == 0 {
                        (lo, hi, c)
                    } else {
                        (lo.min(plo), hi.max(phi), c + pc)
                    }
                },
            )
        } else {
            scan_bounds(0, n)
        };

        if valid_cnt == 0 {
            return Some(RuntimeFilter::empty(probe_col_name));
        }

        let (dom_min, dom_max) = if probe_is_i32 {
            (i32::MIN as i128, i32::MAX as i128)
        } else {
            (i64::MIN as i128, i64::MAX as i128)
        };
        let (lo_128, hi_128) = match op {
            BinaryOp::Lt => (dom_min, (max_b as i128) - 1),
            BinaryOp::LtEq => (dom_min, max_b as i128),
            BinaryOp::Gt => ((min_b as i128) + 1, dom_max),
            BinaryOp::GtEq => (min_b as i128, dom_max),
            _ => return None,
        };
        let lo = lo_128.max(dom_min);
        let hi = hi_128.min(dom_max);
        if lo > hi {
            return Some(RuntimeFilter::empty(probe_col_name));
        }
        if lo == dom_min && hi == dom_max {
            return None;
        }
        RuntimeFilter::from_int_domain(
            probe_col_name,
            probe_col_type,
            lo as i64,
            hi as i64,
            None,
            RF_DEFAULT_SELECTIVITY,
        )
    }
}

#[cfg(test)]
mod parallel_copy_tests {
    use super::*;

    #[test]
    fn parallel_copy_sources_i128_memcpy_dict_and_const_match_serial() {
        let flat_a: Vec<i128> = (0..1_000).map(|i| i as i128 * 100 - 500).collect();
        let flat_b: Vec<i128> = (0..777).map(|i| (i as i128) * -17).collect();
        let dict_vals: Vec<i128> = vec![10, 20, 30, 40];
        let dict_idx: Vec<u32> = (0..650).map(|i| (i % 4) as u32).collect();
        let mut outer = MutableBitmap::with_capacity(650);
        for i in 0..650 {
            outer.push(i % 9 != 0);
        }
        let outer = outer.freeze();
        let sources = vec![
            PrimSource::Flat(&flat_a, None),
            PrimSource::Dict {
                indices: &dict_idx,
                values: &dict_vals,
                outer_nulls: Some(&outer),
                val_nulls: None,
            },
            PrimSource::Const(Some(999_999), 513),
            PrimSource::Flat(&flat_b, None),
            PrimSource::Const(None, 222),
        ];
        let total = 1_000 + 650 + 513 + 777 + 222;
        let seq = parallel_copy_sources_with_threshold(&sources, total, 1, 1024, 1024).freeze();
        for workers in [2usize, 3, 4, 7] {
            let par =
                parallel_copy_sources_with_threshold(&sources, total, workers, 1024, 1024).freeze();
            assert_eq!(par.as_slice(), seq.as_slice(), "workers={workers}");
        }
    }
}
