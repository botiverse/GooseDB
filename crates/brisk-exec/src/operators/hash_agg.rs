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

mod adaptive;
mod count_distinct;
mod exec;
mod extended;
mod filtered;
mod moments;
mod numeric;
mod ordered;
mod packed;
mod probe;
pub(crate) mod rollup;
mod runs;
#[cfg(test)]
mod scaling_tests;
mod shared;
mod shifted_sum;
mod slot;
pub(crate) mod spill;
mod table;

use std::collections::HashSet;
use std::sync::Arc;

pub use adaptive::DriverAggState;
use adaptive::*;
use brisk_ir::types::canonical_f32_bits;
use brisk_ir::types::canonical_f64_bits;
use brisk_ir::AggFunc;
use brisk_ir::DataType;
use brisk_ir::Expr;
#[cfg(test)]
use brisk_ir::Field;
use brisk_ir::ScalarValue;
use brisk_ir::Schema;
use brisk_vector::Bitmap;
use brisk_vector::FlatVector;
use brisk_vector::MutableBitmap;
use brisk_vector::MutableBuffer;
use brisk_vector::RowVector;
#[cfg(test)]
use brisk_vector::StringView;
use brisk_vector::Vector;
#[cfg(test)]
use exec::compute_local_spill_threshold;
#[cfg(test)]
use exec::est_agg_entry_bytes;
#[cfg(test)]
use exec::should_use_radix_scatter;
pub use exec::HashAggExec;
pub(crate) use numeric::WideDecimal;
pub use slot::AggSlot;
pub use slot::AggSpec;
pub use slot::ColumnarAccs;
pub use slot::DecimalAverage;
pub use slot::HashAggMode;
use slot::*;
pub(crate) use table::GenericAggTable;
use table::*;

use crate::expr_eval::eval_expr;
use crate::metrics::OperatorMetrics;

/// Processes a fully merged batch on its partition's finalization thread. Returning
/// a batch retains it in partition order; returning None consumes it completely.
pub(crate) type FinalGroupSink<'a> = &'a (dyn Fn(
    brisk_vector::RowVector,
) -> exn::Result<Option<brisk_vector::RowVector>, crate::ExecError>
         + Sync);
