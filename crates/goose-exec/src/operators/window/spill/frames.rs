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

//! Ordered partition frame evaluation.

use super::extrema::ExtremaQueue;
use super::*;

pub(super) struct FrameState<'a> {
    expr: &'a WindowExpr,
    input_type: DataType,
    output_type: DataType,
    from: ValueCursor<'a>,
    until: ValueCursor<'a>,
    start: usize,
    end: usize,
    count: i64,
    integer: i128,
    decimal: crate::operators::hash_agg::WideDecimal,
    float: f64,
    extremum: Option<(usize, ScalarValue)>,
    extremum_memory: MemoryReservation,
    sliding: Option<ExtremaQueue<'a>>,
}

impl<'a> FrameState<'a> {
    pub(super) fn new(
        stage: &'a WindowStage<'a>,
        run: &'a IndexedRun,
        expr: &'a WindowExpr,
        chunk_rows: usize,
    ) -> exn::Result<Self, ExecError> {
        let arg = expr.args.first();
        let filter = expr.filter.as_deref();
        let input_type = arg
            .map(|argument| argument.data_type(&stage.input_schema))
            .transpose()
            .map_err(ExecError::from)?
            .unwrap_or(DataType::Null);
        let start_arg = if expr.func.is_offset() {
            expr.args.get(1)
        } else {
            arg
        };
        let sliding = (matches!(expr.func, WindowFunc::Min | WindowFunc::Max)
            && expr
                .frame
                .is_some_and(|frame| frame.start != Bound::UnboundedPreceding))
        .then(|| {
            ExtremaQueue::new(
                stage,
                &input_type,
                chunk_rows.div_ceil(2).min(128),
                if expr.func == WindowFunc::Min {
                    Ordering::Less
                } else {
                    Ordering::Greater
                },
            )
        });
        Ok(Self {
            expr,
            input_type,
            output_type: expr.get_type(),
            from: ValueCursor::new(stage, run, start_arg, filter),
            until: ValueCursor::new(stage, run, arg, filter),
            start: 0,
            end: 0,
            count: 0,
            integer: 0,
            decimal: Default::default(),
            float: 0.0,
            extremum: None,
            extremum_memory: stage.charge(),
            sliding,
        })
    }

    pub(super) fn compute(
        &mut self,
        payload: &RowVector,
        local: usize,
        position: usize,
        peer: &std::ops::Range<usize>,
        partition: &std::ops::Range<usize>,
        dense_rank: usize,
    ) -> exn::Result<ScalarValue, ExecError> {
        let index = position - partition.start;
        let len = partition.end - partition.start;
        match self.expr.func {
            WindowFunc::RowNumber => return Ok(ScalarValue::Int64((index + 1) as i64)),
            WindowFunc::Rank => {
                return Ok(ScalarValue::Int64(
                    (peer.start - partition.start + 1) as i64,
                ))
            }
            WindowFunc::DenseRank => return Ok(ScalarValue::Int64(dense_rank as i64)),
            WindowFunc::Lag | WindowFunc::Lead => {
                return self.offset(payload, local, index, partition);
            }
            _ => {}
        }
        let frame = self.expr.frame;
        let range = frame.is_none_or(|frame| frame.units == WindowFrameUnits::Range);
        let lo = endpoint(
            frame.map_or(Bound::UnboundedPreceding, |frame| frame.start),
            index,
            peer.start - partition.start,
            len,
            false,
            range,
        ) + partition.start;
        let hi = endpoint(
            frame.map_or(Bound::CurrentRow, |frame| frame.end),
            index,
            peer.end - partition.start,
            len,
            true,
            range,
        ) + partition.start;
        let hi = hi.max(lo);
        match self.expr.func {
            WindowFunc::FirstValue | WindowFunc::LastValue => {
                if lo == hi {
                    Ok(self.null())
                } else {
                    let at = if self.expr.func == WindowFunc::FirstValue {
                        lo
                    } else {
                        hi - 1
                    };
                    self.until.get(at)
                }
            }
            WindowFunc::Min | WindowFunc::Max => self.extremum(lo, hi),
            _ => self.aggregate(lo, hi),
        }
    }

    fn null(&self) -> ScalarValue {
        ScalarValue::Null(self.output_type.clone())
    }

    fn offset(
        &mut self,
        payload: &RowVector,
        local: usize,
        index: usize,
        partition: &std::ops::Range<usize>,
    ) -> exn::Result<ScalarValue, ExecError> {
        let delta = if self.expr.args.len() > 1 {
            match self.from.get(partition.start + index)? {
                ScalarValue::Int64(n) if n >= 0 => usize::try_from(n).unwrap_or(usize::MAX),
                ScalarValue::Null(_) => return Ok(self.null()),
                _ => exn::bail!(ExecError::invalid_sql("Window offset must be non-negative")),
            }
        } else {
            1
        };
        let relative = if self.expr.func == WindowFunc::Lag {
            index.checked_sub(delta)
        } else {
            index.checked_add(delta)
        };
        if let Some(target) = relative.filter(|&at| at < partition.end - partition.start) {
            return self.until.get(partition.start + target);
        }
        if let Some(default) = self.expr.args.get(2) {
            return crate::expr_eval::eval_on_rows(default, payload, &[local as u32])
                .map(|values| values.get_scalar(0));
        }
        Ok(self.null())
    }

    fn aggregate(&mut self, lo: usize, hi: usize) -> exn::Result<ScalarValue, ExecError> {
        // A floating frame that drops a value must restart the same ordered fold
        // used by the in-memory path. Subtracting would change rounding and NaNs.
        if self.input_type.is_float() && lo != self.start && self.expr.func != WindowFunc::Count {
            self.count = 0;
            self.float = 0.0;
            self.end = lo;
        } else {
            for at in self.start..lo.min(self.end) {
                let value = self.from.get(at)?;
                self.accumulate(value, -1);
            }
        }
        for at in self.end.max(lo)..hi {
            let value = self.until.get(at)?;
            self.accumulate(value, 1);
        }
        self.start = lo;
        self.end = hi;
        if self.expr.func == WindowFunc::Count {
            return Ok(ScalarValue::Int64(self.count));
        }
        if self.count == 0 {
            return Ok(self.null());
        }
        match (self.expr.func, &self.input_type) {
            (WindowFunc::Sum, DataType::Decimal(_, scale)) => Ok(ScalarValue::Decimal128(
                self.decimal
                    .sum()
                    .map_err(|_| ExecError::overflow("Window decimal SUM overflow"))?,
                38,
                *scale,
            )),
            (WindowFunc::Avg, DataType::Decimal(_, scale)) => Ok(ScalarValue::Float64(
                self.decimal.coefficient() / (self.count as f64 * 10f64.powi(i32::from(*scale))),
            )),
            (WindowFunc::Sum, dt) if dt.is_float() => Ok(ScalarValue::Float64(self.float)),
            (WindowFunc::Sum, dt) if dt.is_unsigned_integer() => Ok(ScalarValue::UInt64(
                u64::try_from(self.integer)
                    .map_err(|_| ExecError::overflow("Window unsigned SUM overflow"))?,
            )),
            (WindowFunc::Sum, _) => Ok(ScalarValue::Int64(
                i64::try_from(self.integer)
                    .map_err(|_| ExecError::overflow("Window integer SUM overflow"))?,
            )),
            (WindowFunc::Avg, dt) => {
                let value = if dt.is_float() {
                    self.float
                } else {
                    self.integer as f64
                };
                Ok(ScalarValue::Float64(value / self.count as f64))
            }
            _ => Err(ExecError::internal("Unsupported spilled window aggregate").into()),
        }
    }

    fn accumulate(&mut self, value: ScalarValue, sign: i64) {
        if value.is_null() {
            return;
        }
        self.count += sign;
        if self.expr.func == WindowFunc::Count {
            return;
        }
        match value {
            ScalarValue::Decimal128(value, ..) if sign > 0 => self.decimal.add(value),
            ScalarValue::Decimal128(value, ..) => self.decimal.sub(value),
            ScalarValue::Float32(value) => self.float += f64::from(value) * sign as f64,
            ScalarValue::Float64(value) => self.float += value * sign as f64,
            value => self.integer += value.as_integer().unwrap_or_default() * i128::from(sign),
        }
    }

    fn extremum(&mut self, lo: usize, hi: usize) -> exn::Result<ScalarValue, ExecError> {
        if let Some(queue) = &mut self.sliding {
            queue.discard_before(lo)?;
            for at in self.end.max(lo)..hi {
                queue.push(at, self.until.get(at)?)?;
            }
            self.end = hi;
            return Ok(queue.result()?.unwrap_or_else(|| self.null()));
        }
        let mut scan = self.end.max(lo);
        if self.extremum.as_ref().is_some_and(|(at, _)| *at < lo) {
            self.extremum = None;
            self.extremum_memory.clear();
            scan = lo;
        }
        for at in scan..hi {
            let value = self.until.get(at)?;
            if value.is_null() {
                continue;
            }
            let better = self.extremum.as_ref().is_none_or(|(_, winner)| {
                if self.expr.func == WindowFunc::Min {
                    value < *winner
                } else {
                    value > *winner
                }
            });
            if better {
                self.extremum_memory.try_resize(scalar_bytes(&value))?;
                self.extremum = Some((at, value));
            }
        }
        self.start = lo;
        self.end = hi;
        Ok(self
            .extremum
            .as_ref()
            .map_or_else(|| self.null(), |(_, value)| value.clone()))
    }
}
