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

use goose_ir::DataType;
use goose_vector::MutableBitmap;
use goose_vector::MutableBuffer;

use super::*;
use crate::error::ExecError;
use crate::operators::hash_agg::WideDecimal;

pub(super) enum Output {
    Int(MutableBuffer<i64>),
    Double(MutableBuffer<f64>),
    Decimal(MutableBuffer<i128>, u8, i8),
    Winners(Vec<u32>),
    Values(Vec<ScalarValue>, DataType),
    Null(usize),
}
pub(super) struct Column {
    values: Output,
    valid: MutableBitmap,
    has_null: bool,
    value_memory: MemoryReservation,
}
impl Column {
    pub(super) fn new(dt: &DataType, expr: &WindowExpr, pool: Option<Arc<MemoryPool>>) -> Self {
        let func = expr.func;
        Self {
            values: match dt {
                DataType::Null => Output::Null(0),
                _ if func.is_offset() && expr.args.len() == 3 => Output::Values(vec![], dt.clone()),
                _ if func.is_value() => Output::Winners(vec![]),
                _ if matches!(func, WindowFunc::Min | WindowFunc::Max) => Output::Winners(vec![]),
                DataType::Int64 => Output::Int(MutableBuffer::new()),
                DataType::UInt64 => Output::Values(vec![], dt.clone()),
                DataType::Float64 => Output::Double(MutableBuffer::new()),
                DataType::Decimal(p, s) => Output::Decimal(MutableBuffer::new(), *p, *s),
                _ => unreachable!("unexpected window result type {dt:?}"),
            },
            valid: MutableBitmap::new(),
            has_null: false,
            value_memory: MemoryReservation::new(pool, "WindowExecValues"),
        }
    }
    fn present(&mut self, v: bool) {
        self.has_null |= !v;
        self.valid.push(v);
    }
    pub(super) fn integer(&mut self, v: i64, valid: bool) {
        if let Output::Int(b) = &mut self.values {
            b.push(v)
        } else {
            unreachable!()
        };
        self.present(valid);
    }
    fn double(&mut self, v: f64, valid: bool) {
        if let Output::Double(b) = &mut self.values {
            b.push(v)
        } else {
            unreachable!()
        };
        self.present(valid);
    }
    fn decimal(&mut self, v: i128, valid: bool) -> exn::Result<(), ExecError> {
        if let Output::Decimal(b, p, _) = &mut self.values {
            if v.unsigned_abs() >= 10u128.pow((*p).into()) {
                return Err(exn::Exn::new(ExecError::overflow(
                    "Window decimal SUM overflow",
                )));
            }
            b.push(v);
        } else {
            unreachable!()
        };
        self.present(valid);
        Ok(())
    }
    pub(super) fn scalar(&mut self, v: ScalarValue) -> exn::Result<(), ExecError> {
        let valid = !v.is_null();
        match (&mut self.values, v) {
            (Output::Int(b), ScalarValue::Int64(x)) => b.push(x),
            (Output::Double(b), ScalarValue::Float64(x)) => b.push(x),
            (Output::Decimal(b, ..), ScalarValue::Decimal128(x, ..)) => b.push(x),
            (Output::Int(b), ScalarValue::Null(_)) => b.push(0),
            (Output::Double(b), ScalarValue::Null(_)) => b.push(0.0),
            (Output::Decimal(b, ..), ScalarValue::Null(_)) => b.push(0),
            (Output::Null(n), ScalarValue::Null(_)) => *n += 1,
            (Output::Values(values, _), v) => {
                let payload = match &v {
                    ScalarValue::Utf8(s) => s.capacity(),
                    ScalarValue::Binary(b) => b.capacity(),
                    ScalarValue::Variant(v) => v.as_bytes().len(),
                    _ => 0,
                };
                self.value_memory.try_grow(
                    payload
                        .saturating_add(std::mem::size_of::<ScalarValue>())
                        .saturating_mul(2),
                )?;
                values.push(v);
            }
            _ => {
                return Err(exn::Exn::new(ExecError::type_mismatch(
                    "Window result type mismatch",
                )))
            }
        };
        self.present(valid);
        Ok(())
    }
    fn gather(&mut self, input: &FlatVector, row: Option<usize>) {
        let valid = row.is_some_and(|i| input.nulls().is_none_or(|bitmap| bitmap.is_set(i)));
        match &mut self.values {
            Output::Winners(rows) => rows.push(row.unwrap_or(0) as u32),
            Output::Null(len) => *len += 1,
            _ => unreachable!("unsupported gather output"),
        }
        self.present(valid);
    }
    pub(super) fn finish(
        self,
        input: Option<&FlatVector>,
    ) -> exn::Result<(Vector, MemoryReservation), ExecError> {
        let memory = self.value_memory;
        let n = self.has_null.then(|| self.valid.freeze());
        let flat = match self.values {
            Output::Int(b) => FlatVector::Int64 {
                values: b.freeze(),
                nulls: n,
            },
            Output::Double(b) => FlatVector::Float64 {
                values: b.freeze(),
                nulls: n,
            },
            Output::Decimal(b, p, s) => FlatVector::Decimal128 {
                values: b.freeze(),
                precision: p,
                scale: s,
                nulls: n,
            },
            Output::Values(values, dt) => {
                let vector = Vector::from_scalars(&dt, &values).map_err(ExecError::from_vector)?;
                return Ok((vector, memory));
            }
            // The stage reserves winner indices, validity, and result descriptors.
            // Keep variable-width payloads shared with the charged prepared input.
            Output::Winners(rows) => input
                .expect("extremum input")
                .take_shared(&rows)
                .with_validity(n),
            Output::Null(len) => return Ok((Vector::new_null(DataType::Null, len), memory)),
        };
        Ok((Vector::Flat(flat), memory))
    }
}
/// Frame endpoints advance monotonically. Keep exact counts and a signed 192-bit accumulator for
/// decimal sums, including bounded ROWS frames.
pub(super) fn compute(
    w: &PreparedWindow,
    batch: &RowVector,
    rows: &[usize],
    peers: &[std::ops::Range<usize>],
    out: &mut Column,
) -> exn::Result<(), ExecError> {
    let func = w.expr.func;
    if func.is_offset() {
        return offset_values(w, batch, rows, out);
    }
    if func.is_rank() {
        for (d, peer) in peers.iter().enumerate() {
            for i in peer.clone() {
                out.integer(
                    match func {
                        WindowFunc::RowNumber => i + 1,
                        WindowFunc::Rank => peer.start + 1,
                        WindowFunc::DenseRank => d + 1,
                        _ => unreachable!(),
                    } as i64,
                    true,
                );
            }
        }
        return Ok(());
    }
    let frame = w.expr.frame;
    let range = frame.is_none_or(|f| f.units == WindowFrameUnits::Range);
    let lo = frame.map_or(Bound::UnboundedPreceding, |f| f.start);
    let hi = frame.map_or(Bound::CurrentRow, |f| f.end);
    if matches!(func, WindowFunc::FirstValue | WindowFunc::LastValue) {
        let values = w.values.as_ref().unwrap();
        for peer in peers {
            for i in peer.clone() {
                let a = endpoint(lo, i, peer.start, rows.len(), false, range);
                let b = endpoint(hi, i, peer.end, rows.len(), true, range);
                let row = (a < b).then(|| {
                    rows[if func == WindowFunc::FirstValue {
                        a
                    } else {
                        b - 1
                    }]
                });
                out.gather(values, row);
            }
        }
        return Ok(());
    }
    let spec = w.aggregate.as_ref().unwrap();
    let vals = w.values.as_ref();
    if spec.input_type == DataType::Null && func != WindowFunc::Count {
        for _ in rows {
            out.scalar(ScalarValue::Null(spec.output_type.clone()))?;
        }
        return Ok(());
    }
    let numeric = spec.input_type.is_numeric();
    let (mut start, mut end) = (0, 0);
    let (mut cnt, mut low, mut fp) = (0i64, 0i128, 0.0f64);
    let mut slot = AggSlot::new(spec);
    let mut extremum = std::collections::VecDeque::<usize>::new();
    let compare_extremum = matches!(func, WindowFunc::Min | WindowFunc::Max).then(|| {
        crate::operators::ordering::column_comparator(
            vals.expect("extremum input"),
            func == WindowFunc::Max,
            true,
        )
    });
    let valid = |r| {
        w.selected.as_ref().is_none_or(|mask| mask.is_selected(r))
            && (vals.is_none() || spec.input_type != DataType::Null)
            && vals.and_then(FlatVector::nulls).is_none_or(|b| b.is_set(r))
    };
    let mut decimal = WideDecimal::default();
    for peer in peers {
        for i in peer.clone() {
            let a = endpoint(lo, i, peer.start, rows.len(), false, range);
            let b = endpoint(hi, i, peer.end, rows.len(), true, range).max(a);
            if let Some(compare) = &compare_extremum {
                while extremum.front().is_some_and(|p| *p < a) {
                    extremum.pop_front();
                }
                for j in end.max(a)..b {
                    let r = rows[j];
                    if !valid(r) {
                        continue;
                    }
                    while extremum
                        .back()
                        .is_some_and(|p| compare(rows[*p], r).is_lt())
                    {
                        extremum.pop_back();
                    }
                    extremum.push_back(j);
                }
                let winner = extremum.front().map(|&p| rows[p]);
                let Output::Winners(indices) = &mut out.values else {
                    unreachable!()
                };
                indices.push(winner.unwrap_or(0) as u32);
                out.present(winner.is_some());
            } else if func == WindowFunc::Count
                || numeric && matches!(func, WindowFunc::Sum | WindowFunc::Avg)
            {
                let floating = matches!(
                    vals,
                    Some(FlatVector::Float32 { .. } | FlatVector::Float64 { .. })
                );
                if floating && a != start {
                    fp = 0.0;
                    cnt = 0;
                    end = a;
                    start = a;
                }
                let mut add = |j: usize, sign: i64| {
                    let r = rows[j];
                    if !valid(r) {
                        return;
                    }
                    cnt += sign;
                    if func == WindowFunc::Count {
                        return;
                    }
                    match vals.unwrap() {
                        FlatVector::Decimal128 { values, .. } => {
                            if sign > 0 {
                                decimal.add(values[r]);
                            } else {
                                decimal.sub(values[r]);
                            }
                        }
                        FlatVector::Int8 { values, .. } => {
                            low += i128::from(values[r]) * i128::from(sign);
                        }
                        FlatVector::Int16 { values, .. } => {
                            low += i128::from(values[r]) * i128::from(sign);
                        }
                        FlatVector::UInt8 { values, .. } => {
                            low += i128::from(values[r]) * i128::from(sign);
                        }
                        FlatVector::UInt16 { values, .. } => {
                            low += i128::from(values[r]) * i128::from(sign);
                        }
                        FlatVector::UInt32 { values, .. } => {
                            low += i128::from(values[r]) * i128::from(sign);
                        }
                        FlatVector::UInt64 { values, .. } => {
                            low += i128::from(values[r]) * i128::from(sign);
                        }
                        FlatVector::Int32 { values, .. } => {
                            low += i128::from(values[r]) * i128::from(sign)
                        }
                        FlatVector::Int64 { values, .. } => {
                            low += i128::from(values[r]) * i128::from(sign)
                        }
                        FlatVector::Float32 { values, .. } => {
                            fp += f64::from(values[r]) * sign as f64
                        }
                        FlatVector::Float64 { values, .. } => fp += values[r] * sign as f64,
                        _ => {}
                    }
                };
                for j in start..a.min(end) {
                    add(j, -1);
                }
                for j in end.max(a)..b {
                    add(j, 1);
                }
                match (func, vals) {
                    (WindowFunc::Count, _) => out.integer(cnt, true),
                    (
                        WindowFunc::Sum | WindowFunc::Avg,
                        Some(FlatVector::Decimal128 { scale, .. }),
                    ) => {
                        if func == WindowFunc::Sum {
                            out.decimal(
                                decimal.sum().map_err(|_| {
                                    ExecError::overflow("Window decimal SUM overflow")
                                })?,
                                cnt > 0,
                            )?;
                        } else {
                            out.double(
                                decimal.coefficient() / (cnt as f64 * 10f64.powi((*scale).into())),
                                cnt > 0,
                            );
                        }
                    }
                    (WindowFunc::Sum, _) if spec.output_type == DataType::UInt64 => {
                        let value =
                            if cnt > 0 {
                                ScalarValue::UInt64(u64::try_from(low).map_err(|_| {
                                    ExecError::overflow("Window unsigned SUM overflow")
                                })?)
                            } else {
                                ScalarValue::Null(DataType::UInt64)
                            };
                        out.scalar(value)?;
                    }
                    (WindowFunc::Sum, _) if !floating => out.integer(
                        i64::try_from(low)
                            .map_err(|_| ExecError::overflow("Window integer SUM overflow"))?,
                        cnt > 0,
                    ),
                    (WindowFunc::Sum, _) => out.double(fp, cnt > 0),
                    (WindowFunc::Avg, _) => {
                        out.double(if floating { fp } else { low as f64 } / cnt as f64, cnt > 0)
                    }
                    _ => unreachable!(),
                }
            } else {
                if start != a {
                    slot = AggSlot::new(spec);
                    end = a;
                }
                for &r in &rows[end.max(a)..b] {
                    slot.add_scalar(&vals.unwrap().get_scalar(r));
                }
                out.scalar(slot.finalize(&spec.output_type)?)?;
            }
            start = a;
            end = b;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Offset {
    InBounds(usize),
    OutOfBounds,
    Null,
}

fn offset_values(
    w: &PreparedWindow,
    batch: &RowVector,
    rows: &[usize],
    out: &mut Column,
) -> exn::Result<(), ExecError> {
    let source = w.values.as_ref().unwrap();
    let target = |i, row| {
        let n = match w.offsets.as_ref().map(|v| v.get_scalar(row)) {
            None => 1,
            Some(ScalarValue::Int64(n)) if n >= 0 => n as usize,
            Some(ScalarValue::Null(_)) => return Ok(Offset::Null),
            _ => exn::bail!(ExecError::invalid_sql("Window offset must be non-negative")),
        };
        let pos = if w.expr.func == WindowFunc::Lag {
            usize::checked_sub(i, n)
        } else {
            usize::checked_add(i, n)
        };
        Ok(pos
            .and_then(|i| rows.get(i))
            .map_or(Offset::OutOfBounds, |&r| Offset::InBounds(r)))
    };
    if let Some(default) = w.expr.args.get(2) {
        let mut misses = Vec::new();
        let mut lookup = Vec::with_capacity(rows.len());
        for (i, &r) in rows.iter().enumerate() {
            let value = target(i, r)?;
            if matches!(value, Offset::OutOfBounds) {
                misses.push(r as u32);
            }
            lookup.push(value);
        }
        let fallback = if misses.is_empty() {
            None
        } else {
            Some(crate::expr_eval::eval_on_rows(default, batch, &misses)?)
        };
        let mut missed = 0;
        for value in lookup {
            let v = match value {
                Offset::InBounds(r) => source.get_scalar(r),
                Offset::OutOfBounds => {
                    let value = fallback.as_ref().unwrap().get_scalar(missed);
                    missed += 1;
                    value
                }
                Offset::Null => ScalarValue::Null(w.expr.get_type()),
            };
            out.scalar(v)?;
        }
    } else {
        for (i, &r) in rows.iter().enumerate() {
            let row = match target(i, r)? {
                Offset::InBounds(row) => Some(row),
                _ => None,
            };
            out.gather(source, row);
        }
    }
    Ok(())
}
