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

use fastant::Instant;
use goose_ir::DataType;
use goose_ir::Expr;
use goose_ir::Schema;
use goose_vector::RowVector;

use crate::error::ExecError;
use crate::expr_eval::eval_filter_with_active;
use crate::metrics::OperatorMetrics;

pub struct FilterOp {
    pub predicate: Expr,
    pub compaction_threshold: f64,
    pub metrics: std::sync::Arc<OperatorMetrics>,
}

impl FilterOp {
    /// Only comparisons of already materialized values can move across the output
    /// buffer. Calls, casts and arithmetic keep their evaluation and error ordering.
    pub(crate) fn can_filter_final_groups(&self, schema: &Schema) -> bool {
        let value = |expr: &Expr| matches!(expr, Expr::Column { .. } | Expr::Literal(_));
        match &self.predicate {
            Expr::BinaryExpr {
                left, right, op, ..
            } if (op.is_comparison() || op.is_distinct_comparison())
                && value(left)
                && value(right) =>
            {
                let (Ok(left), Ok(right)) = (left.data_type(schema), right.data_type(schema))
                else {
                    return false;
                };
                // Keep implicit fallible coercions and semi-structured comparisons outside.
                (left == right && !matches!(left, DataType::Variant))
                    || matches!(
                        (left, right),
                        (DataType::Decimal(..), DataType::Decimal(..))
                    )
            }
            Expr::IsNull(expr) | Expr::IsNotNull(expr) => {
                value(expr) && expr.data_type(schema).is_ok()
            }
            _ => false,
        }
    }

    pub fn process(&self, batch: RowVector) -> exn::Result<Option<RowVector>, ExecError> {
        let t0 = Instant::now();
        let in_rows = batch.active_rows() as u64;
        self.metrics.add_rows_in(in_rows);
        self.metrics.add_batches_in(1);

        if batch.num_rows == 0 || in_rows == 0 {
            self.metrics.add_wall_ns(t0.elapsed().as_nanos() as u64);
            return Ok(None);
        }

        let combined = eval_filter_with_active(&self.predicate, &batch, batch.selection.as_ref())?;
        let active = combined.active_count();
        if active == 0 {
            self.metrics.add_wall_ns(t0.elapsed().as_nanos() as u64);
            return Ok(None);
        }

        let mut out = batch.with_selection(combined);
        let ratio = (active as f64) / (out.num_rows as f64);
        if ratio < self.compaction_threshold {
            out = out.compact();
        }

        self.metrics.add_output_bytes(out.decoded_bytes() as u64);
        self.metrics.add_rows_out(active as u64);
        self.metrics.add_batches_out(1);
        self.metrics.add_wall_ns(t0.elapsed().as_nanos() as u64);
        Ok(Some(out))
    }
}
