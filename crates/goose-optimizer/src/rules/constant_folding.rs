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

use goose_function::FuncRegistry;
use goose_ir::transform_expr_up;
use goose_ir::transform_plan_exprs;
use goose_ir::transform_plan_up;
use goose_ir::BinaryOp;
use goose_ir::Expr;
use goose_ir::LogicalPlan;
use goose_ir::ScalarValue;
use goose_ir::Transformed;
use goose_ir::UnaryOp;

use crate::OptimizerRule;

/// Evaluates constant expressions via 1-row `FuncRegistry` evaluation and simplifies
/// boolean/arithmetic algebraic identities.
pub struct ConstantFolding;

impl OptimizerRule for ConstantFolding {
    fn name(&self) -> &'static str {
        "ConstantFolding"
    }

    fn optimize(&self, plan: LogicalPlan) -> Result<(LogicalPlan, bool), goose_ir::IrError> {
        let res = transform_plan_up(plan, &mut |node| {
            let mut cached_schema: Option<goose_ir::Schema> = None;
            let input_schema = || -> goose_ir::Schema {
                let inputs = node.children();
                match inputs.as_slice() {
                    [] => node.schema(),
                    [one] => one.schema(),
                    [left, right] => left.schema().merge(&right.schema()),
                    _ => node.schema(),
                }
            };
            if matches!(
                node,
                LogicalPlan::Limit { .. }
                    | LogicalPlan::Distinct { .. }
                    | LogicalPlan::WithCtes { .. }
                    | LogicalPlan::CteRef { .. }
                    | LogicalPlan::SubqueryAlias { .. }
                    | LogicalPlan::Union { .. }
                    | LogicalPlan::SetOperation { .. }
                    | LogicalPlan::Sink { .. }
            ) {
                return Ok(Transformed::no(node));
            }
            let schema = cached_schema.get_or_insert_with(input_schema).clone();
            let expr_res = transform_plan_exprs(node, &mut |expr| fold_expr(expr, &schema))?;
            Ok(expr_res)
        })?;
        Ok((res.data, res.transformed))
    }
}

fn fold_bounded(reg: &FuncRegistry, node: &Expr) -> Option<ScalarValue> {
    fn small(value: &ScalarValue) -> bool {
        match value {
            ScalarValue::Utf8(text) => text.len() <= goose_vector::MAX_STRING_BYTES,
            ScalarValue::Variant(value) => value.as_bytes().len() <= goose_vector::MAX_STRING_BYTES,
            _ => true,
        }
    }
    let children: &[&Expr] = match node {
        Expr::BinaryExpr { left, right, .. } => &[left, right],
        Expr::UnaryExpr { expr, .. } | Expr::Cast { expr, .. } | Expr::TryCast { expr, .. } => {
            &[expr]
        }
        Expr::ScalarFunction { args, .. } => {
            let safe = args
                .iter()
                .all(|arg| matches!(arg, Expr::Literal(value) if small(value)));
            return safe
                .then(|| reg.eval_constant_expr(node).filter(small))
                .flatten();
        }
        _ => &[],
    };
    if children
        .iter()
        .all(|child| matches!(child, Expr::Literal(value) if small(value)))
    {
        reg.eval_constant_expr(node).filter(small)
    } else {
        None
    }
}

fn try_fold_literal_node(reg: &FuncRegistry, node: &Expr, all_literals: bool) -> Option<Expr> {
    all_literals
        .then(|| fold_bounded(reg, node).map(Expr::Literal))
        .flatten()
}

fn fold_boolean_identity(op: BinaryOp, left: &mut Expr, right: &mut Expr) -> Option<Expr> {
    let (identity, absorb) = match op {
        BinaryOp::And => (true, false),
        BinaryOp::Or => (false, true),
        _ => return None,
    };
    if matches!(right, Expr::Literal(ScalarValue::Boolean(b)) if *b == identity) {
        return Some(left.take());
    }
    if matches!(left, Expr::Literal(ScalarValue::Boolean(b)) if *b == identity) {
        return Some(right.take());
    }
    if matches!(right, Expr::Literal(ScalarValue::Boolean(b)) if *b == absorb)
        || matches!(left, Expr::Literal(ScalarValue::Boolean(b)) if *b == absorb)
    {
        return Some(Expr::Literal(ScalarValue::Boolean(absorb)));
    }
    None
}

pub(super) fn fold_expr(
    expr: Expr,
    schema: &goose_ir::Schema,
) -> Result<Transformed<Expr>, goose_ir::IrError> {
    let reg = FuncRegistry::get();
    transform_expr_up(expr, &mut |mut node| {
        let all_lit = match &node {
            Expr::BinaryExpr { left, right, .. } => matches!(
                (left.as_ref(), right.as_ref()),
                (Expr::Literal(_), Expr::Literal(_))
            ),
            Expr::UnaryExpr { expr: inner, .. }
            | Expr::Cast { expr: inner, .. }
            | Expr::TryCast { expr: inner, .. } => matches!(inner.as_ref(), Expr::Literal(_)),
            Expr::Try(inner) => !inner.any_expr(&mut |expr| {
                matches!(expr, Expr::Literal(value)
                    if matches!(value, ScalarValue::Utf8(text) if text.len() > goose_vector::MAX_STRING_BYTES)
                    || matches!(value, ScalarValue::Variant(value) if value.as_bytes().len() > goose_vector::MAX_STRING_BYTES))
            }),
            Expr::ScalarFunction { args, .. } => {
                !args.is_empty() && args.iter().all(|a| matches!(a, Expr::Literal(_)))
            }
            _ => false,
        };
        if let Some(folded) = try_fold_literal_node(reg, &node, all_lit) {
            return Ok(Transformed::yes(folded));
        }
        match &mut node {
            Expr::BinaryExpr {
                left, op, right, ..
            } => {
                if all_lit {
                    return Ok(Transformed::no(node));
                }
                // Algebraic & 3-valued boolean identities
                if let Some(folded) = fold_boolean_identity(*op, left, right) {
                    return Ok(Transformed::yes(folded));
                }
                if matches!(*op, BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul) {
                    let op = *op;
                    let identity = if op == BinaryOp::Mul {
                        is_one_lit
                    } else {
                        is_zero_lit
                    };
                    let operand_is_left = if identity(right) {
                        Some(true)
                    } else if op != BinaryOp::Sub && identity(left) {
                        Some(false)
                    } else {
                        None
                    };
                    if let (Some(is_left), Ok(left_type), Ok(right_type)) = (
                        operand_is_left,
                        left.data_type(schema),
                        right.data_type(schema),
                    ) {
                        let result_type =
                            goose_ir::decimal::arithmetic_type(&left_type, op, &right_type);
                        let operand_type = if is_left { &left_type } else { &right_type };
                        if result_type.as_ref() == Some(operand_type) {
                            return Ok(Transformed::yes(if is_left {
                                left.take()
                            } else {
                                right.take()
                            }));
                        }
                    }
                }
                Ok(Transformed::no(node))
            }
            Expr::UnaryExpr {
                op, expr: inner, ..
            } => {
                if let (
                    UnaryOp::Not,
                    Expr::UnaryExpr {
                        op: UnaryOp::Not,
                        expr: double_inner,
                        ..
                    },
                ) = (*op, inner.as_mut())
                {
                    return Ok(Transformed::yes(double_inner.take()));
                }
                Ok(Transformed::no(node))
            }
            Expr::IsNull(inner) => {
                if let Expr::Literal(v) = inner.as_ref() {
                    return Ok(Transformed::yes(Expr::Literal(ScalarValue::Boolean(
                        v.is_null(),
                    ))));
                }
                Ok(Transformed::no(node))
            }
            Expr::IsNotNull(inner) => {
                if let Expr::Literal(v) = inner.as_ref() {
                    return Ok(Transformed::yes(Expr::Literal(ScalarValue::Boolean(
                        !v.is_null(),
                    ))));
                }
                Ok(Transformed::no(node))
            }
            _ => Ok(Transformed::no(node)),
        }
    })
}

fn is_zero_lit(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Literal(ScalarValue::Int32(0) | ScalarValue::Int64(0))
    )
}

fn is_one_lit(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Literal(ScalarValue::Int32(1) | ScalarValue::Int64(1))
    )
}
