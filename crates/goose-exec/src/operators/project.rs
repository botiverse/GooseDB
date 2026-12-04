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

use fastant::Instant;
use goose_ir::Expr;
use goose_ir::Schema;
use goose_vector::RowVector;

use crate::error::ExecError;
use crate::expr_eval::eval_expr;
use crate::metrics::OperatorMetrics;

pub struct ProjectOp {
    pub exprs: Vec<Expr>,
    pub output_schema: Arc<Schema>,
    pub metrics: Arc<OperatorMetrics>,
}

impl ProjectOp {
    pub fn new(
        exprs: Vec<Expr>,
        output_schema: Arc<Schema>,
        metrics: Arc<OperatorMetrics>,
    ) -> Self {
        Self {
            exprs,
            output_schema,
            metrics,
        }
    }

    pub fn process(&self, mut batch: RowVector) -> exn::Result<RowVector, ExecError> {
        let t0 = Instant::now();
        let in_rows = batch.active_rows() as u64;
        self.metrics.add_rows_in(in_rows);
        self.metrics.add_batches_in(1);

        if batch.selection.is_some()
            && self
                .exprs
                .iter()
                .any(|e| !goose_function::expr_is_infallible(e, Some(&batch.schema)))
        {
            batch = batch.compact();
        }

        let mut cols = Vec::with_capacity(self.exprs.len());
        for expr in &self.exprs {
            cols.push(eval_expr(expr, &batch)?);
        }

        let mut out =
            RowVector::new_with_rows(Arc::clone(&self.output_schema), cols, batch.num_rows)
                .map_err(ExecError::from_vector)?;
        if let Some(sel) = batch.selection {
            out = out.with_selection(sel);
        }

        self.metrics.add_rows_out(in_rows);
        self.metrics.add_batches_out(1);
        self.metrics.add_wall_ns(t0.elapsed().as_nanos() as u64);
        Ok(out)
    }
}
