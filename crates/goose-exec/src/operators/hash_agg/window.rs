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

//! Visit one partition across a bounded run of input batches. Each partition sees
//! rows in their original order and keeps the normal group IDs and accumulators.

use super::*;
use crate::error::ExecError;
use crate::memory_pool::MemoryPool;
use crate::memory_pool::MemoryReservation;
use crate::memory_pool::SharedSlabs;

const MAX_BATCHES: usize = 32;
const MAX_BATCH_ROWS: usize = 4096;
const MAX_RETAINED_BYTES: usize = 64 << 20;

struct ProbeBatch {
    keys: Vec<Arc<Vector>>,
    args: [filtered::Argument; 1],
    hashes: Vec<u64>,
    rows: Vec<Vec<usize>>,
    _charge: MemoryReservation,
}

#[derive(Default)]
pub(crate) struct ProbeWindow {
    batches: Vec<ProbeBatch>,
    bytes: usize,
}

impl ProbeWindow {
    pub(crate) fn eligible(exec: &HashAggExec) -> bool {
        let [sum] = exec.agg_specs.as_slice() else {
            return false;
        };
        exec.mode == HashAggMode::Single
            && exec.num_partitions > 1
            && !exec.positional_groups
            && exec.group_exprs.len() > 1
            && exec.key_types.contains(&DataType::Utf8)
            && exec
                .group_exprs
                .iter()
                .all(|expr| matches!(expr, Expr::Column { .. }))
            && sum.func == AggFunc::Sum
            && matches!(sum.input_type, DataType::Decimal(..))
            && matches!(sum.arg_expr, Some(Expr::Column { .. }))
            && !sum.distinct
            && sum.filter_expr.is_none()
            && sum.extra_arg.is_none()
            && sum.order_by.is_empty()
    }

    pub(crate) fn full(&self) -> bool {
        self.batches.len() >= MAX_BATCHES
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.batches.is_empty()
    }

    pub(crate) fn try_push(
        &mut self,
        exec: &HashAggExec,
        state: &DriverAggState,
        batch: &RowVector,
        pool: Option<&Arc<MemoryPool>>,
    ) -> exn::Result<bool, ExecError> {
        let DriverAggState::Row(AdaptiveState::Partitioned { partitions, .. }) = state else {
            return Ok(false);
        };
        // An unpacked string table cannot regain a packed representation on this path.
        if batch.num_rows > MAX_BATCH_ROWS
            || batch.active_rows() == 0
            || !partitions
                .iter()
                .any(|p| p.num_groups > 0 && p.keys.packed.is_none())
        {
            return Ok(false);
        }

        let keys = exec
            .group_exprs
            .iter()
            .map(|expr| eval_expr(expr, batch))
            .collect::<Result<Vec<_>, _>>()?;
        let value = eval_expr(exec.agg_specs[0].arg_expr.as_ref().unwrap(), batch)?;
        if keys
            .iter()
            .chain([&value])
            .any(|v| matches!(v.as_ref(), Vector::Dictionary(_)))
        {
            return Ok(false);
        }
        exec.check_payloads(&keys, batch, "group key")?;

        // Keep only the projected columns. Charge the physical buffers by identity
        // and conservatively cap the window even when several batches share a slab.
        let mut slabs = SharedSlabs::default();
        for col in keys.iter().chain([&value]) {
            col.visit_allocations(&mut |id, size| {
                slabs.insert((id, size), size);
            });
        }
        // Hashes, growing partition row lists, transient selection, group IDs,
        // and per-partition Vec headers. Row lists grow by doubling from four.
        let private = batch.num_rows * 40
            + partitions.len() * (size_of::<Vec<usize>>() + 4 * size_of::<usize>())
            + keys.len() * (size_of::<Arc<Vector>>() + size_of::<KeyColReader<'_>>())
            + 2 * size_of::<ProbeBatch>();
        let bytes = slabs
            .values()
            .fold(private, |sum, n| sum.saturating_add(*n));
        let limit = pool.map_or(MAX_RETAINED_BYTES, |p| {
            MAX_RETAINED_BYTES.min(p.available_bytes() / 8)
        });
        if self.bytes.saturating_add(bytes) > limit {
            return Ok(false);
        }
        let mut charge = MemoryReservation::new(pool.cloned(), "HashAggProbeWindow");
        if let Err(err) = charge.resize_state(private, slabs) {
            if err.code == goose_ir::ErrorCode::MemoryLimitExceeded {
                return Ok(false);
            }
            return Err(err);
        }
        let mut hashes = vec![0; batch.num_rows];
        for (i, key) in keys.iter().enumerate() {
            goose_vector::hash_key_column(key, &mut hashes, i, keys.len());
        }
        let selected: Vec<_> = batch
            .selection
            .iter()
            .filter(|s| !s.is_all_selected())
            .flat_map(|s| s.iter_selected())
            .collect();
        let mut rows = vec![Vec::new(); partitions.len()];
        scatter_partition_rows(
            &mut rows,
            &hashes,
            &selected,
            batch.num_rows,
            None,
            false,
            partitions.len(),
        );
        self.batches.push(ProbeBatch {
            keys,
            args: [filtered::Argument::Ordinary(Some(value))],
            hashes,
            rows,
            _charge: charge,
        });
        self.bytes += bytes;
        Ok(true)
    }

    pub(crate) fn drain(&mut self, state: &mut DriverAggState, pool: Option<&MemoryPool>) {
        let DriverAggState::Row(AdaptiveState::Partitioned {
            partitions,
            part_gids,
            ..
        }) = state
        else {
            unreachable!("buffered rows require partitioned group state");
        };
        let readers: Vec<Vec<_>> = self
            .batches
            .iter()
            .map(|b| {
                b.keys
                    .iter()
                    .map(|v| match v.as_ref() {
                        Vector::Flat(flat) => KeyColReader::from_flat(flat),
                        Vector::Constant(c) => KeyColReader::Const(&c.value),
                        Vector::Dictionary(_) => {
                            unreachable!("dictionary inputs use the ordinary probe")
                        }
                    })
                    .collect()
            })
            .collect();
        for (p, (table, gids)) in partitions.iter_mut().zip(part_gids).enumerate() {
            for (batch, readers) in self.batches.iter().zip(&readers) {
                let rows = &batch.rows[p];
                if rows.is_empty() {
                    continue;
                }
                gids.clear();
                table
                    .keys
                    .prepare_batch_readers(readers, StringArena::headroom(pool));
                table.probe_batch(None, readers, &batch.hashes, rows, gids);
                filtered::update(&mut table.accs, gids.len(), Some(gids), rows, &batch.args);
            }
        }
        self.batches.clear();
        self.bytes = 0;
    }
}
