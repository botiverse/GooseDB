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

use std::borrow::Cow;

use goose_ir::BinaryOp;
use goose_ir::DataType;
use goose_ir::ScalarValue;

use crate::bitmap::Bitmap;
use crate::buffer::MutableBuffer;
use crate::error::VectorError;
use crate::kernels::cast::cast_vector;
use crate::kernels::cmp::eval_comparison;
use crate::kernels::cmp::eval_logical;
use crate::kernels::combine_nulls;
use crate::vector::FlatVector;
use crate::vector::Vector;

pub(super) fn flatten_dictionary(input: &Vector) -> exn::Result<Cow<'_, Vector>, VectorError> {
    if matches!(input, Vector::Dictionary(_)) {
        Ok(Cow::Owned(Vector::Flat(input.try_to_flat()?)))
    } else {
        Ok(Cow::Borrowed(input))
    }
}

// Read native coefficients without constructing a scalar for every operand.
#[derive(Clone, Copy)]
pub(super) enum Coefficients<'a> {
    Decimal(&'a [i128]),
    I8(&'a [i8]),
    I16(&'a [i16]),
    I32(&'a [i32]),
    I64(&'a [i64]),
    U8(&'a [u8]),
    U16(&'a [u16]),
    U32(&'a [u32]),
    U64(&'a [u64]),
    Constant(i128),
}

impl<'a> Coefficients<'a> {
    pub(super) fn from_vector(v: &'a Vector) -> Option<(Self, i8)> {
        Some(match v {
            Vector::Flat(FlatVector::Decimal128 { values, scale, .. }) => {
                (Self::Decimal(values.as_slice()), *scale)
            }
            Vector::Flat(FlatVector::Int8 { values, .. }) => (Self::I8(values.as_slice()), 0),
            Vector::Flat(FlatVector::Int16 { values, .. }) => (Self::I16(values.as_slice()), 0),
            Vector::Flat(FlatVector::Int32 { values, .. }) => (Self::I32(values.as_slice()), 0),
            Vector::Flat(FlatVector::Int64 { values, .. }) => (Self::I64(values.as_slice()), 0),
            Vector::Flat(FlatVector::UInt8 { values, .. }) => (Self::U8(values.as_slice()), 0),
            Vector::Flat(FlatVector::UInt16 { values, .. }) => (Self::U16(values.as_slice()), 0),
            Vector::Flat(FlatVector::UInt32 { values, .. }) => (Self::U32(values.as_slice()), 0),
            Vector::Flat(FlatVector::UInt64 { values, .. }) => (Self::U64(values.as_slice()), 0),
            Vector::Constant(c) => {
                let (v, s) = goose_ir::decimal::coefficient(&c.value)?;
                (Self::Constant(v), s)
            }
            _ => return None,
        })
    }

    #[inline(always)]
    pub(super) fn get(&self, i: usize) -> i128 {
        match self {
            Self::Decimal(v) => v[i],
            Self::I8(v) => i128::from(v[i]),
            Self::I16(v) => i128::from(v[i]),
            Self::I32(v) => i128::from(v[i]),
            Self::I64(v) => i128::from(v[i]),
            Self::U8(v) => i128::from(v[i]),
            Self::U16(v) => i128::from(v[i]),
            Self::U32(v) => i128::from(v[i]),
            Self::U64(v) => i128::from(v[i]),
            Self::Constant(v) => *v,
        }
    }
}

fn decimal_lanes(
    left: Coefficients<'_>,
    right: Coefficients<'_>,
    len: usize,
    nulls: Option<&Bitmap>,
    limit: u128,
    op: impl Fn(i128, i128) -> Option<i128>,
) -> Option<crate::AlignedBuffer<i128>> {
    fn fill(
        pairs: impl ExactSizeIterator<Item = (i128, i128)>,
        nulls: Option<&Bitmap>,
        checked: impl Fn(i128, i128) -> Option<i128>,
    ) -> Option<crate::AlignedBuffer<i128>> {
        let mut out = MutableBuffer::zeroed(pairs.len());
        for (i, (dst, (a, b))) in out.iter_mut().zip(pairs).enumerate() {
            if nulls.is_none_or(|valid| valid.is_set(i)) {
                *dst = checked(a, b)?;
            }
        }
        Some(out.freeze())
    }

    let checked = |a, b| op(a, b).filter(|v| v.unsigned_abs() < limit);
    // Expose plain slice iterators and broadcast constants to the optimizer.
    // Other physical integer widths still use the same checked operation.
    match (left, right) {
        (Coefficients::Decimal(a), Coefficients::Decimal(b)) => {
            fill(a.iter().copied().zip(b.iter().copied()), nulls, checked)
        }
        (Coefficients::Decimal(a), Coefficients::Constant(b)) => {
            fill(a.iter().copied().map(|v| (v, b)), nulls, checked)
        }
        (Coefficients::Constant(a), Coefficients::Decimal(b)) => {
            fill(b.iter().copied().map(|v| (a, v)), nulls, checked)
        }
        _ => fill(
            (0..len).map(|i| (left.get(i), right.get(i))),
            nulls,
            checked,
        ),
    }
}

#[inline]
fn checked_decimal_product(a: i128, b: i128) -> Option<i128> {
    match (i64::try_from(a), i64::try_from(b)) {
        (Ok(a), Ok(b)) => Some(i128::from(a) * i128::from(b)),
        _ => a.checked_mul(b),
    }
}

/// Upper bound on absolute coefficients. Sign normalization maps a negative
/// coefficient to its magnitude minus one, including at the signed minimum.
pub fn decimal_magnitude_bound(values: &[i128]) -> u128 {
    values
        .iter()
        .fold(0u128, |bits, &x| bits | (x ^ (x >> 127)) as u128)
        + 1
}

/// Evaluate a dense exact product with a literal addition or subtraction on one
/// operand. The boolean in `adjustment` identifies a left-hand literal. Any
/// unsupported scale or failed check returns to the ordinary two kernels,
/// preserving their error ordering and wide-intermediate semantics.
pub fn try_adjusted_decimal_product(
    factor: &Vector,
    input: &Vector,
    literal: &goose_ir::ScalarValue,
    adjustment: (BinaryOp, bool),
    intermediate: &DataType,
    output: &DataType,
) -> Option<Vector> {
    try_adjusted_decimal_product_selected(
        factor,
        input,
        literal,
        adjustment,
        intermediate,
        output,
        None,
    )
}

pub fn try_adjusted_decimal_product_selected(
    factor: &Vector,
    input: &Vector,
    literal: &goose_ir::ScalarValue,
    adjustment: (BinaryOp, bool),
    intermediate: &DataType,
    output: &DataType,
    active: Option<&Bitmap>,
) -> Option<Vector> {
    fn dense<'a>(v: &'a Vector, active: Option<&Bitmap>) -> Option<(&'a [i128], i8)> {
        match v {
            Vector::Flat(FlatVector::Decimal128 {
                values,
                precision: p @ 1..=38,
                scale,
                nulls,
            }) if (0..=(*p as i8)).contains(scale)
                && (nulls.is_none() || nulls.as_ref() == active) =>
            {
                Some((values.as_slice(), *scale))
            }
            _ => None,
        }
    }
    let (factor, factor_scale) = dense(factor, active)?;
    let (input, input_scale) = dense(input, active)?;
    let (DataType::Decimal(ip @ 1..=38, is), DataType::Decimal(p @ 1..=38, s)) =
        (intermediate, output)
    else {
        return None;
    };
    let (constant, cs) = goose_ir::decimal::coefficient(literal)?;
    if !(0..=(*ip as i8)).contains(is)
        || !(0..=(*p as i8)).contains(s)
        || cs < 0
        || input_scale != *is
        || cs > *is
        || i16::from(factor_scale) + i16::from(*is) != i16::from(*s)
        || input.len() != factor.len()
        || active.is_some_and(|mask| mask.len() != input.len())
        || !matches!(adjustment.0, BinaryOp::Add | BinaryOp::Sub)
    {
        return None;
    }
    let constant = goose_ir::decimal::rescale(constant, cs, *is).ok()?;
    let inner_limit = 10u128.pow((*ip).into());
    let limit = 10u128.pow((*p).into());
    let narrow = input.len() >= 32 && {
        let adjusted = decimal_magnitude_bound(input).saturating_add(constant.unsigned_abs());
        let f = decimal_magnitude_bound(factor);
        f <= i64::MAX as u128
            && adjusted <= i64::MAX as u128
            && adjusted < inner_limit
            && f * adjusted <= i64::MAX as u128
            && f * adjusted < limit
    };
    fn narrow_products(
        factor: &[i128],
        input: &[i128],
        adjust: impl Fn(i64) -> i64,
    ) -> crate::AlignedBuffer<i128> {
        crate::AlignedBuffer::from_fn(input.len(), |i| {
            i128::from((factor[i] as i64) * adjust(input[i] as i64))
        })
    }
    let values = if narrow {
        let k = constant as i64;
        match adjustment {
            (BinaryOp::Add, _) => narrow_products(factor, input, |x| x + k),
            (BinaryOp::Sub, false) => narrow_products(factor, input, |x| x - k),
            (BinaryOp::Sub, true) => narrow_products(factor, input, |x| k - x),
            _ => return None,
        }
    } else {
        crate::AlignedBuffer::try_from_fn(input.len(), |i| {
            if active.is_some_and(|mask| !mask.is_set(i)) {
                return Some(0);
            }
            let x = input[i];
            let adjusted = match adjustment {
                (BinaryOp::Add, _) => x.checked_add(constant),
                (BinaryOp::Sub, false) => x.checked_sub(constant),
                (BinaryOp::Sub, true) => constant.checked_sub(x),
                _ => None,
            }
            .filter(|x| x.unsigned_abs() < inner_limit)?;
            checked_decimal_product(factor[i], adjusted).filter(|x| x.unsigned_abs() < limit)
        })?
    };
    Some(Vector::Flat(FlatVector::Decimal128 {
        values,
        precision: *p,
        scale: *s,
        nulls: active.cloned(),
    }))
}

fn unscaled_arithmetic(
    left: &Coefficients<'_>,
    right: &Coefficients<'_>,
    scales: (i8, i8),
    op: BinaryOp,
    output: (u8, i8),
    len: usize,
    nulls: &Option<Bitmap>,
) -> Option<exn::Result<Vector, VectorError>> {
    let (precision, scale) = output;
    // Align a broadcast addend once per batch. If scaling does not fit i128,
    // leave it to fixed_arithmetic, which supports wide intermediate cancellation.
    let align = |operand, from| match operand {
        Coefficients::Constant(value)
            if from != scale && matches!(op, BinaryOp::Add | BinaryOp::Sub) =>
        {
            goose_ir::decimal::rescale(value, from, scale)
                .map_or((operand, from), |v| (Coefficients::Constant(v), scale))
        }
        _ => (operand, from),
    };
    let (left, sx) = align(*left, scales.0);
    let (right, sy) = align(*right, scales.1);
    let limit = 10u128.pow(precision.into());
    let values = match op {
        BinaryOp::Add if sx == scale && sy == scale => {
            decimal_lanes(left, right, len, nulls.as_ref(), limit, i128::checked_add)
        }
        BinaryOp::Sub if sx == scale && sy == scale => {
            decimal_lanes(left, right, len, nulls.as_ref(), limit, i128::checked_sub)
        }
        BinaryOp::Mul if i16::from(sx) + i16::from(sy) == i16::from(scale) => {
            // Two signed machine words always have an exact i128 product. The
            // first pair selects a loop; every later pair still checks its width.
            if len > 0 && i64::try_from(left.get(0)).is_ok() && i64::try_from(right.get(0)).is_ok()
            {
                decimal_lanes(
                    left,
                    right,
                    len,
                    nulls.as_ref(),
                    limit,
                    checked_decimal_product,
                )
            } else {
                decimal_lanes(left, right, len, nulls.as_ref(), limit, i128::checked_mul)
            }
        }
        _ => return None,
    };
    let Some(values) = values else {
        return Some(Err(VectorError::overflow(format!(
            "DECIMAL({precision},{scale}) overflow"
        ))
        .into()));
    };
    Some(Ok(Vector::Flat(FlatVector::Decimal128 {
        values,
        precision,
        scale,
        nulls: nulls.clone(),
    })))
}

/// Vectorized binary arithmetic and comparison kernels.
macro_rules! checked_integer_op {
    ($op:expr, $a:expr, $b:expr) => {{
        let a = $a;
        let b = $b;
        let value = match $op {
            BinaryOp::Add => a.checked_add(b),
            BinaryOp::Sub => a.checked_sub(b),
            BinaryOp::Mul => a.checked_mul(b),
            BinaryOp::IntDiv | BinaryOp::Mod if b == 0 => {
                exn::bail!(VectorError::division_by_zero(if $op == BinaryOp::IntDiv {
                    "Division by zero"
                } else {
                    "Modulo by zero"
                }));
            }
            BinaryOp::IntDiv => a.checked_div(b),
            // The divisor has been checked. MIN % -1 has the representable remainder zero.
            BinaryOp::Mod => Some(a.wrapping_rem(b)),
            BinaryOp::BitAnd => Some(a & b),
            BinaryOp::BitOr => Some(a | b),
            BinaryOp::BitXor => Some(a ^ b),
            BinaryOp::ShiftLeft => u32::try_from(b).ok().and_then(|n| a.checked_shl(n)),
            BinaryOp::ShiftRight => u32::try_from(b).ok().and_then(|n| a.checked_shr(n)),
            _ => unreachable!(),
        };
        value.ok_or_else(|| {
            VectorError::overflow(match $op {
                BinaryOp::IntDiv => "Integer division overflow",
                _ => "Integer arithmetic overflow",
            })
        })?
    }};
}

/// Integer inputs use true division with a checked divisor. Preserve the input
/// types until this point so an explicit float divisor retains IEEE semantics.
fn integer_true_division(lhs: &Vector, rhs: &Vector) -> exn::Result<Vector, VectorError> {
    let quotient = |a: i128, b: i128| {
        if b == 0 {
            Err(VectorError::division_by_zero("Division by zero"))
        } else {
            Ok(a as f64 / b as f64)
        }
    };
    let len = lhs.len();
    if len == 0 {
        return Ok(Vector::new_null(DataType::Float64, 0));
    }
    if let (Vector::Constant(a), Vector::Constant(b)) = (lhs, rhs) {
        let value = match (a.value.as_integer(), b.value.as_integer()) {
            (Some(x), Some(y)) => ScalarValue::Float64(quotient(x, y)?),
            _ => ScalarValue::Null(DataType::Float64),
        };
        return Ok(Vector::new_constant(value, len));
    }
    let lhs = flatten_dictionary(lhs)?;
    let rhs = flatten_dictionary(rhs)?;
    let nulls = combine_nulls(lhs.null_bitmap().as_ref(), rhs.null_bitmap().as_ref());
    if nulls.as_ref().is_some_and(|valid| !valid.any_set()) {
        return Ok(Vector::new_null(DataType::Float64, len));
    }
    let (a, _) = Coefficients::from_vector(&lhs).expect("integer dividend");
    let (b, _) = Coefficients::from_vector(&rhs).expect("integer divisor");
    let mut values = MutableBuffer::zeroed(len);
    for (i, value) in values.iter_mut().enumerate() {
        if nulls.as_ref().is_none_or(|valid| valid.is_set(i)) {
            *value = quotient(a.get(i), b.get(i))?;
        }
    }
    Ok(Vector::Flat(FlatVector::Float64 {
        values: values.freeze(),
        nulls,
    }))
}

pub fn eval_binary(lhs: &Vector, op: BinaryOp, rhs: &Vector) -> exn::Result<Vector, VectorError> {
    assert_eq!(lhs.len(), rhs.len());
    let len = lhs.len();

    if op.is_logical() {
        return eval_logical(lhs, op, rhs);
    }
    if op.is_comparison() {
        return eval_comparison(lhs, op, rhs);
    }

    let lt = lhs.data_type();
    let rt = rhs.data_type();
    if matches!(op, BinaryOp::Div | BinaryOp::IntDiv) {
        let result = goose_ir::decimal::arithmetic_type(&lt, op, &rt).ok_or_else(|| {
            VectorError::type_mismatch(format!("Cannot apply {op} to {lt} and {rt}"))
        })?;
        if lt == DataType::Null || rt == DataType::Null {
            return Ok(Vector::new_null(result, len));
        }
        if op == BinaryOp::Div && lt.is_integer() && rt.is_integer() {
            return integer_true_division(lhs, rhs);
        }
    }
    let common = DataType::coerce(&lt, &rt);
    if op.is_bitwise()
        && !common
            .as_ref()
            .is_some_and(|dt| dt.is_integer() || *dt == DataType::Null)
    {
        exn::bail!(VectorError::type_mismatch(
            "Bitwise operations require integer operands"
        ));
    }
    if matches!(lhs.data_type(), DataType::Decimal(..))
        || matches!(rhs.data_type(), DataType::Decimal(..))
        || matches!(common, Some(DataType::Decimal(..)))
    {
        let dt = goose_ir::decimal::arithmetic_type(&lhs.data_type(), op, &rhs.data_type())
            .ok_or_else(|| VectorError::type_mismatch("Incompatible decimal operands"))?;
        if len == 0 {
            return Ok(Vector::new_null(dt, 0));
        }
        if let (Vector::Constant(a), Vector::Constant(b)) = (lhs, rhs) {
            return Ok(Vector::new_constant(
                goose_ir::decimal::arithmetic(&a.value, op, &b.value).map_err(VectorError::from)?,
                len,
            ));
        }
        let nulls = combine_nulls(lhs.null_bitmap().as_ref(), rhs.null_bitmap().as_ref());
        if dt == DataType::Float64 {
            let left = cast_vector(lhs, &dt)?.to_flat();
            let right = cast_vector(rhs, &dt)?.to_flat();
            let (FlatVector::Float64 { values: a, .. }, FlatVector::Float64 { values: b, .. }) =
                (&left, &right)
            else {
                unreachable!()
            };
            let mut out = MutableBuffer::with_capacity(len);
            for (i, (&x, &y)) in a.as_slice().iter().zip(b.as_slice()).enumerate() {
                let valid = nulls.as_ref().is_none_or(|n| n.is_set(i));
                let v = if !valid {
                    0.0
                } else {
                    match op {
                        BinaryOp::Add => x + y,
                        BinaryOp::Sub => x - y,
                        BinaryOp::Mul => x * y,
                        BinaryOp::Div if !lt.is_float() && !rt.is_float() && y == 0.0 => {
                            exn::bail!(VectorError::division_by_zero("Division by zero"));
                        }
                        BinaryOp::Div => x / y,
                        BinaryOp::Mod => x % y,
                        _ => unreachable!(),
                    }
                };
                out.push(v);
            }
            return Ok(Vector::Flat(FlatVector::Float64 {
                values: out.freeze(),
                nulls,
            }));
        }
        let DataType::Decimal(precision, scale) = dt else {
            unreachable!()
        };
        if nulls.as_ref().is_some_and(|n| !n.any_set()) {
            return Ok(Vector::new_null(dt, len));
        }
        let lhs = flatten_dictionary(lhs)?;
        let rhs = flatten_dictionary(rhs)?;
        let mismatch = || VectorError::type_mismatch("Expected fixed-point operand");
        let (left, sx) = Coefficients::from_vector(&lhs).ok_or_else(mismatch)?;
        let (right, sy) = Coefficients::from_vector(&rhs).ok_or_else(mismatch)?;
        if let Some(result) =
            unscaled_arithmetic(&left, &right, (sx, sy), op, (precision, scale), len, &nulls)
        {
            return result;
        }
        let mut out = MutableBuffer::with_capacity(len);
        for i in 0..len {
            if nulls.as_ref().is_some_and(|valid| !valid.is_set(i)) {
                out.push(0);
                continue;
            }
            let a = (left.get(i), sx);
            let b = (right.get(i), sy);
            out.push(
                goose_ir::decimal::fixed_arithmetic(a, op, b, precision, scale)
                    .map_err(VectorError::from)?,
            );
        }
        return Ok(Vector::Flat(FlatVector::Decimal128 {
            values: out.freeze(),
            precision,
            scale,
            nulls,
        }));
    }
    let target_dt = common.ok_or_else(|| {
        VectorError::type_mismatch(format!(
            "Cannot apply {op} to {:?} and {:?}",
            lhs.data_type(),
            rhs.data_type()
        ))
    })?;
    if len == 0 {
        return Ok(Vector::new_null(target_dt, 0));
    }
    if let (Vector::Constant(lc), Vector::Constant(rc)) = (lhs, rhs) {
        let val = eval_scalar_arith(&lc.value, op, &rc.value)?;
        return Ok(Vector::new_constant(val, len));
    }
    let lhs_cast = if lhs.data_type() != target_dt {
        cast_vector(lhs, &target_dt)?
    } else {
        lhs.clone()
    };
    let rhs_cast = if rhs.data_type() != target_dt {
        cast_vector(rhs, &target_dt)?
    } else {
        rhs.clone()
    };

    macro_rules! flat_prim_pair {
        ($variant:ident, $lvec:expr) => {{
            let l_holder;
            let (l_vals, l_nulls) = match &$lvec {
                Vector::Flat(FlatVector::$variant { values, nulls }) => {
                    (values.clone(), nulls.clone())
                }
                _ => {
                    l_holder = $lvec.to_flat();
                    let FlatVector::$variant { values, nulls } = l_holder else {
                        unreachable!()
                    };
                    (values, nulls)
                }
            };
            (l_vals, l_nulls)
        }};
    }

    macro_rules! checked_pairs {
        ($pairs:expr, $nulls:expr, $out:expr, $method:ident) => {{
            $out.resize(len, 0);
            let slots = $out.as_mut_slice().iter_mut().zip($pairs);
            let mut overflow = false;
            if let Some(valid) = $nulls {
                for (i, (slot, (a, b))) in slots.enumerate() {
                    if valid.is_set(i) {
                        let (value, failed) = a.$method(b);
                        *slot = value;
                        overflow |= failed;
                    }
                }
            } else {
                for (slot, (a, b)) in slots {
                    let (value, failed) = a.$method(b);
                    *slot = value;
                    overflow |= failed;
                }
            }
            if overflow {
                exn::bail!(VectorError::overflow("Integer arithmetic overflow"));
            }
        }};
    }

    // Pick the constant or flat right-hand representation once, outside the typed loop.
    macro_rules! arithmetic_lanes {
        ($kind:ident, $ty:ty, $kernel:ident) => {{
            let (left, left_nulls) = flat_prim_pair!($kind, lhs_cast);
            let left = left.as_slice().iter().copied();
            let mut out = MutableBuffer::<$ty>::with_capacity(len);
            let nulls = match &rhs_cast {
                Vector::Constant(c) => {
                    let ScalarValue::$kind(right) = c.value else {
                        return Ok(Vector::new_null(target_dt, len));
                    };
                    $kernel!(left.zip(std::iter::repeat(right)), left_nulls.as_ref(), out);
                    left_nulls
                }
                _ => {
                    let (right, right_nulls) = flat_prim_pair!($kind, rhs_cast);
                    let nulls = combine_nulls(left_nulls.as_ref(), right_nulls.as_ref());
                    $kernel!(
                        left.zip(right.as_slice().iter().copied()),
                        nulls.as_ref(),
                        out
                    );
                    nulls
                }
            };
            Vector::Flat(FlatVector::$kind {
                values: out.freeze(),
                nulls,
            })
        }};
    }

    macro_rules! integer_lanes {
        ($pairs:expr, $nulls:expr, $out:expr) => {{
            match op {
                BinaryOp::Add => checked_pairs!($pairs, $nulls, $out, overflowing_add),
                BinaryOp::Sub => checked_pairs!($pairs, $nulls, $out, overflowing_sub),
                BinaryOp::Mul => checked_pairs!($pairs, $nulls, $out, overflowing_mul),
                BinaryOp::IntDiv | BinaryOp::Mod => {
                    for (i, (a, b)) in $pairs.enumerate() {
                        $out.push(if $nulls.is_none_or(|valid| valid.is_set(i)) {
                            checked_integer_op!(op, a, b)
                        } else {
                            0
                        });
                    }
                }
                _ => unreachable!(),
            }
        }};
    }

    macro_rules! float_lanes {
        ($pairs:expr, $nulls:expr, $out:expr) => {{
            match op {
                BinaryOp::Add => $pairs.for_each(|(a, b)| $out.push(a + b)),
                BinaryOp::Sub => $pairs.for_each(|(a, b)| $out.push(a - b)),
                BinaryOp::Mul => $pairs.for_each(|(a, b)| $out.push(a * b)),
                BinaryOp::Div | BinaryOp::Mod => {
                    for (i, (a, b)) in $pairs.enumerate() {
                        $out.push(if $nulls.is_some_and(|valid| !valid.is_set(i)) {
                            0.0
                        } else if op == BinaryOp::Div {
                            a / b
                        } else {
                            a % b
                        });
                    }
                }
                _ => unreachable!(),
            }
        }};
    }

    macro_rules! checked_arith_loop {
        ($variant:ident) => {{
            let (left, ln) = flat_prim_pair!($variant, lhs_cast);
            let (right, rn) = flat_prim_pair!($variant, rhs_cast);
            let nulls = combine_nulls(ln.as_ref(), rn.as_ref());
            let mut out = MutableBuffer::with_capacity(len);
            for (i, (&a, &b)) in left.iter().zip(right.iter()).enumerate() {
                out.push(if nulls.as_ref().is_none_or(|n| n.is_set(i)) {
                    checked_integer_op!(op, a, b)
                } else {
                    0
                });
            }
            Vector::Flat(FlatVector::$variant {
                values: out.freeze(),
                nulls,
            })
        }};
    }

    let out = match target_dt {
        DataType::Int8 => checked_arith_loop!(Int8),
        DataType::Int16 => checked_arith_loop!(Int16),
        DataType::UInt8 => checked_arith_loop!(UInt8),
        DataType::UInt16 => checked_arith_loop!(UInt16),
        DataType::UInt32 => checked_arith_loop!(UInt32),
        DataType::UInt64 => checked_arith_loop!(UInt64),
        DataType::Int32 if op.is_bitwise() => checked_arith_loop!(Int32),
        DataType::Int64 if op.is_bitwise() => checked_arith_loop!(Int64),
        DataType::Int32 => arithmetic_lanes!(Int32, i32, integer_lanes),
        DataType::Int64 => arithmetic_lanes!(Int64, i64, integer_lanes),
        DataType::Float32 => arithmetic_lanes!(Float32, f32, float_lanes),
        DataType::Float64 => arithmetic_lanes!(Float64, f64, float_lanes),
        DataType::Null => Vector::new_null(DataType::Null, len),
        other => exn::bail!(VectorError::type_mismatch(format!(
            "Arithmetic not supported on {other:?}"
        ))),
    };
    Ok(out)
}

fn eval_scalar_arith(
    l: &ScalarValue,
    op: BinaryOp,
    r: &ScalarValue,
) -> exn::Result<ScalarValue, VectorError> {
    if l.is_null() || r.is_null() {
        let dt = DataType::coerce(&l.data_type(), &r.data_type()).unwrap_or(DataType::Null);
        return Ok(ScalarValue::Null(dt));
    }
    let dt = DataType::coerce(&l.data_type(), &r.data_type())
        .ok_or_else(|| VectorError::type_mismatch(format!("Cannot apply {op} to {l} and {r}")))?;
    let lc = l.cast_to(&dt).map_err(VectorError::from)?;
    let rc = r.cast_to(&dt).map_err(VectorError::from)?;
    macroweave::splice!(
        Var in [Int8, Int16, Int32, Int64, UInt8, UInt16, UInt32, UInt64] {
            match (&lc, &rc) {
                #( (ScalarValue::Var(a), ScalarValue::Var(b)) =>
                    return Ok(ScalarValue::Var(checked_integer_op!(op, *a, *b))), )*
                _ => {}
            }
        }
    );
    macroweave::splice!(
        FltVar in [Float32, Float64] {
            match (lc, rc) {
                #(
                    (ScalarValue::FltVar(a), ScalarValue::FltVar(b)) => Ok(ScalarValue::FltVar(match op {
                        BinaryOp::Add => a + b,
                        BinaryOp::Sub => a - b,
                        BinaryOp::Mul => a * b,
                        BinaryOp::Div => a / b,
                        BinaryOp::Mod => a % b,
                        _ => unreachable!(),
                    })),
                )*
                _ => exn::bail!(VectorError::type_mismatch(format!(
                    "Unsupported arithmetic operands {l} {op} {r}"
                ))),
            }
        }
    )
}

#[inline]
fn eval_checked_int_slice<T: Copy + Default + Send + Sync + 'static>(
    values: &[T],
    nulls: Option<&Bitmap>,
    overflow_msg: &str,
    mut f: impl FnMut(T) -> Option<T>,
) -> exn::Result<crate::buffer::AlignedBuffer<T>, VectorError> {
    let mut out = MutableBuffer::with_capacity(values.len());
    for (i, &v) in values.iter().enumerate() {
        if nulls.is_none_or(|n| n.is_set(i)) {
            let res = f(v).ok_or_else(|| VectorError::overflow(overflow_msg))?;
            out.push(res);
        } else {
            out.push(T::default());
        }
    }
    Ok(out.freeze())
}

macro_rules! eval_signed_unary {
    (
        $vec:expr,
        op_name: $op_name:literal,
        int_overflow: $int_overflow:literal,
        dec_overflow: $dec_overflow:literal,
        int_fn: $int_fn:ident,
        f32_fn: $f32_fn:expr,
        f64_fn: $f64_fn:expr
    ) => {{
        let vec = $vec;
        let f32_fn = $f32_fn;
        let f64_fn = $f64_fn;
        if matches!(vec.data_type(), DataType::Decimal(..)) {
            let FlatVector::Decimal128 {
                values,
                precision,
                scale,
                nulls,
            } = vec.to_flat()
            else {
                unreachable!()
            };
            let frozen = eval_checked_int_slice(
                values.as_slice(),
                nulls.as_ref(),
                $dec_overflow,
                i128::$int_fn,
            )?;
            return Ok(Vector::Flat(FlatVector::Decimal128 {
                values: frozen,
                precision,
                scale,
                nulls,
            }));
        }
        if let Vector::Constant(c) = vec {
            if c.value.is_null() || c.len == 0 {
                return Ok(vec.clone());
            }
            let v = match &c.value {
                ScalarValue::Int8(x) => x
                    .$int_fn()
                    .map(ScalarValue::Int8)
                    .ok_or_else(|| VectorError::overflow($int_overflow))?,
                ScalarValue::Int16(x) => x
                    .$int_fn()
                    .map(ScalarValue::Int16)
                    .ok_or_else(|| VectorError::overflow($int_overflow))?,
                ScalarValue::Int32(x) => x
                    .$int_fn()
                    .map(ScalarValue::Int32)
                    .ok_or_else(|| VectorError::overflow($int_overflow))?,
                ScalarValue::Int64(x) => x
                    .$int_fn()
                    .map(ScalarValue::Int64)
                    .ok_or_else(|| VectorError::overflow($int_overflow))?,
                ScalarValue::Float32(x) => ScalarValue::Float32(f32_fn(*x)),
                ScalarValue::Float64(x) => ScalarValue::Float64(f64_fn(*x)),
                other => exn::bail!(VectorError::type_mismatch(format!(
                    "{} not supported on {other}",
                    $op_name
                ))),
            };
            return Ok(Vector::new_constant(v, c.len));
        }
        let out = match vec.to_flat() {
            FlatVector::Int8 { values, nulls } => FlatVector::Int8 {
                values: eval_checked_int_slice(
                    values.as_slice(),
                    nulls.as_ref(),
                    $int_overflow,
                    i8::$int_fn,
                )?,
                nulls,
            },
            FlatVector::Int16 { values, nulls } => FlatVector::Int16 {
                values: eval_checked_int_slice(
                    values.as_slice(),
                    nulls.as_ref(),
                    $int_overflow,
                    i16::$int_fn,
                )?,
                nulls,
            },
            FlatVector::Int32 { values, nulls } => FlatVector::Int32 {
                values: eval_checked_int_slice(
                    values.as_slice(),
                    nulls.as_ref(),
                    $int_overflow,
                    i32::$int_fn,
                )?,
                nulls,
            },
            FlatVector::Int64 { values, nulls } => FlatVector::Int64 {
                values: eval_checked_int_slice(
                    values.as_slice(),
                    nulls.as_ref(),
                    $int_overflow,
                    i64::$int_fn,
                )?,
                nulls,
            },
            FlatVector::Float32 { values, nulls } => {
                let mut mb = MutableBuffer::with_capacity(values.len());
                for &v in values.as_slice() {
                    mb.push(f32_fn(v));
                }
                FlatVector::Float32 {
                    values: mb.freeze(),
                    nulls,
                }
            }
            FlatVector::Float64 { values, nulls } => {
                let mut mb = MutableBuffer::with_capacity(values.len());
                for &v in values.as_slice() {
                    mb.push(f64_fn(v));
                }
                FlatVector::Float64 {
                    values: mb.freeze(),
                    nulls,
                }
            }
            other => exn::bail!(VectorError::type_mismatch(format!(
                "{} not supported on {:?}",
                $op_name,
                other.data_type()
            ))),
        };
        Ok(Vector::Flat(out))
    }};
}

pub fn eval_unary_neg(vec: &Vector) -> exn::Result<Vector, VectorError> {
    eval_signed_unary!(
        vec,
        op_name: "Negation",
        int_overflow: "Integer negation overflow",
        dec_overflow: "Decimal negation overflow",
        int_fn: checked_neg,
        f32_fn: |v: f32| -v,
        f64_fn: |v: f64| -v
    )
}

pub fn eval_abs(vec: &Vector) -> exn::Result<Vector, VectorError> {
    if vec.data_type().is_unsigned_integer() {
        return Ok(vec.clone());
    }
    eval_signed_unary!(
        vec,
        op_name: "ABS",
        int_overflow: "Integer abs overflow",
        dec_overflow: "Decimal abs overflow",
        int_fn: checked_abs,
        f32_fn: f32::abs,
        f64_fn: f64::abs
    )
}

pub fn eval_bit_not(vec: &Vector) -> exn::Result<Vector, VectorError> {
    if vec.data_type() == DataType::Null {
        return Ok(vec.clone());
    }
    macroweave::splice!(
        Var in [Int8, Int16, Int32, Int64, UInt8, UInt16, UInt32, UInt64] {{
            if let Vector::Constant(c) = vec {
                return match &c.value {
                    #(ScalarValue::Var(v) => Ok(Vector::new_constant(ScalarValue::Var(!v), c.len)),)*
                    ScalarValue::Null(dt) if dt.is_integer() => Ok(vec.clone()),
                    _ => exn::bail!(VectorError::type_mismatch("Bitwise NOT requires an integer")),
                };
            }
            match vec.try_to_flat()? {
                #(FlatVector::Var { values, nulls } => {
                    let mut out = MutableBuffer::with_capacity(values.len());
                    for value in values.iter() { out.push(!value); }
                    Ok(Vector::Flat(FlatVector::Var { values: out.freeze(), nulls }))
                },)*
                _ => exn::bail!(VectorError::type_mismatch("Bitwise NOT requires an integer")),
            }
        }}
    )
}

#[cfg(test)]
mod overflow_tests {
    use super::*;

    #[test]
    fn decimal_column_pairs_and_constants_check_only_valid_lanes() {
        let dt = DataType::Decimal(38, 0);
        let max = 10_i128.pow(38) - 1;
        let values = |v| ScalarValue::Decimal128(v, 38, 0);
        for op in [BinaryOp::Add, BinaryOp::Sub, BinaryOp::Mul] {
            let operand = if op == BinaryOp::Sub { -2 } else { 2 };
            let constant = Vector::new_constant(values(operand), 2);
            let column = Vector::from_scalars(&dt, &[values(3), values(max)]).unwrap();
            for right in [&constant, &Vector::Flat(constant.to_flat())] {
                assert!(eval_binary(&column, op, right).is_err());
                let masked = Vector::Flat(
                    column
                        .to_flat()
                        .with_validity(Some(Bitmap::from_bools(&[true, false]))),
                );
                let result = eval_binary(&masked, op, right).unwrap();
                assert!(result.is_null(1));
                assert_eq!(
                    result.get_scalar(0),
                    goose_ir::decimal::arithmetic(&values(3), op, &values(operand)).unwrap()
                );
            }
        }
    }

    #[test]
    fn mixed_width_decimal_products_match_the_scalar_result_in_both_orders() {
        let ty = DataType::Decimal(38, 0);
        let value = |v| ScalarValue::Decimal128(v, 38, 0);
        for wide_first in [false, true] {
            let mut coefficients = [i128::from(i64::MIN), (1_i128 << 88) + 7, -(1_i128 << 90)];
            if wide_first {
                coefficients.reverse();
            }
            let left = Vector::from_scalars(&ty, &coefficients.map(value)).unwrap();
            let right = Vector::new_constant(value(-3), 3);
            for right in [&right, &Vector::Flat(right.to_flat())] {
                let products = eval_binary(&left, BinaryOp::Mul, right).unwrap();
                for (row, c) in coefficients.iter().enumerate() {
                    assert_eq!(products.get_scalar(row), value(c * -3));
                }
            }
        }
    }

    #[test]
    fn decimal_broadcast_alignment_preserves_wide_cancellation() {
        let scale = 10_i128.pow(35);
        let rhs = Vector::from_scalars(
            &DataType::Decimal(38, 1),
            &[ScalarValue::Decimal128(-900 * scale, 38, 1)],
        )
        .unwrap();
        // This constant cannot be rescaled in i128, but cancellation gives a valid result.
        let large = Vector::new_constant(ScalarValue::Decimal128(172 * scale, 38, 0), 1);
        let small = Vector::new_constant(ScalarValue::Int32(3), 1);
        for (left, right) in [
            (&large, &rhs),
            (&rhs, &large),
            (&small, &rhs),
            (&rhs, &small),
        ] {
            let expected = goose_ir::decimal::arithmetic(
                &left.get_scalar(0),
                BinaryOp::Add,
                &right.get_scalar(0),
            )
            .unwrap();
            assert_eq!(
                eval_binary(left, BinaryOp::Add, right)
                    .unwrap()
                    .get_scalar(0),
                expected
            );
        }
    }

    #[test]
    fn checked_batches_report_only_visible_overflow_for_constants_and_columns() {
        for op in [BinaryOp::Add, BinaryOp::Sub, BinaryOp::Mul] {
            let (bad, operand, good) = match op {
                BinaryOp::Add => (i32::MAX, 1, 4),
                BinaryOp::Sub => (i32::MIN, 1, 2),
                BinaryOp::Mul => (i32::MIN, -1, -3),
                _ => unreachable!(),
            };
            for row in [0, 63, 64, 128] {
                let mut raw = [3_i32; 129];
                raw[row] = bad;
                let left = Vector::Flat(FlatVector::Int32 {
                    values: crate::AlignedBuffer::from_slice(&raw),
                    nulls: None,
                });
                let literal = Vector::new_constant(ScalarValue::Int32(operand), raw.len());
                for right in [&literal, &Vector::Flat(literal.to_flat())] {
                    let err = eval_binary(&left, op, right).unwrap_err();
                    assert_eq!(err.code, goose_ir::ErrorCode::Overflow);
                }
                let mut valid = [true; 129];
                valid[row] = false;
                let right = Vector::Flat(FlatVector::Int32 {
                    values: crate::AlignedBuffer::new_filled(operand, raw.len()),
                    nulls: Some(Bitmap::from_bools(&valid)),
                });
                let out = eval_binary(&left, op, &right).unwrap();
                assert!(out.is_null(row));
                assert_eq!(
                    out.get_scalar((row + 1) % raw.len()),
                    ScalarValue::Int32(good)
                );
            }
        }
    }

    #[test]
    fn signed_arithmetic_skips_null_payloads_in_both_flat_paths() {
        let rhs = Vector::new_constant(ScalarValue::Int64(1), 2);
        let values = crate::AlignedBuffer::from_slice(&[i64::MAX, 2]);
        let left = |nulls| {
            Vector::Flat(FlatVector::Int64 {
                values: values.clone(),
                nulls,
            })
        };
        let right_flat = Vector::Flat(rhs.to_flat());
        for right in [&rhs, &right_flat] {
            let masked = left(Some(Bitmap::from_bools(&[false, true])));
            let computed = eval_binary(&masked, BinaryOp::Add, right).unwrap();
            assert!(computed.is_null(0));
            assert_eq!(computed.get_scalar(1), ScalarValue::Int64(3));
            let err = eval_binary(&left(None), BinaryOp::Add, right).unwrap_err();
            assert_eq!(err.code, goose_ir::ErrorCode::Overflow);
        }
    }
}
