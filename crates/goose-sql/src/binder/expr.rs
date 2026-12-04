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

pub(super) mod function;
mod interval;
mod resolve;

use goose_ir::parse_date32;
use goose_ir::BinaryOp;
use goose_ir::DataType;
use goose_ir::Expr;
use goose_ir::ScalarFunc;
use goose_ir::ScalarValue;
use goose_ir::UnaryOp;
use goose_ir::UntypedExpr;
use sqlparser::ast;
use sqlparser::ast::BinaryOperator;
use sqlparser::ast::DateTimeField;
use sqlparser::ast::Expr as SqlExpr;
use sqlparser::ast::InTarget;
use sqlparser::ast::ObjectName;
use sqlparser::ast::UnaryOperator;
use sqlparser::ast::Value;
use stacksafe::stacksafe;

use super::scope::BindScope;
use super::SqlBinder;
use crate::error::SqlError;

// An entry without an expression marks a duplicate explicit alias.
pub(super) type SelectAliases = Vec<(String, Expr)>;

impl SqlBinder<'_> {
    /// Two-phase SQL expression binding: lowers SQL AST into [`UntypedExpr`], then runs
    /// `goose_function::type_check` to resolve types, insert explicit casts, and stamp O(1)
    /// `Expr::get_type()`.
    pub(super) fn bind_expr(
        &self,
        expr: &SqlExpr,
        scope: &BindScope,
    ) -> exn::Result<Expr, SqlError> {
        self.bind_expr_with_aliases(expr, scope, &SelectAliases::new())
    }

    pub(super) fn bind_expr_with_aliases(
        &self,
        expr: &SqlExpr,
        scope: &BindScope,
        aliases: &SelectAliases,
    ) -> exn::Result<Expr, SqlError> {
        let untyped = self.lower_expr(expr, scope, aliases)?;
        let schema = scope.schema();
        goose_function::type_check(untyped, &schema).map_err(SqlError::from_function)
    }

    #[stacksafe]
    fn lower_expr(
        &self,
        expr: &SqlExpr,
        scope: &BindScope,
        aliases: &SelectAliases,
    ) -> exn::Result<UntypedExpr, SqlError> {
        match expr {
            SqlExpr::Identifier(id) => self.resolve_name_untyped(scope, None, id.into(), aliases),
            SqlExpr::CompoundIdentifier(parts) => {
                self.lower_compound_identifier(parts, scope, aliases)
            }
            SqlExpr::Subquery(query) => Ok(UntypedExpr::ScalarSubquery(
                self.bind_expression_query(query, scope, true)?,
            )),
            SqlExpr::Exists { subquery, negated } => Ok(UntypedExpr::Exists {
                subquery: self.bind_expression_query(subquery, scope, false)?,
                negated: *negated,
            }),
            SqlExpr::Interval(_) => exn::bail!(SqlError::invalid_sql(
                "An INTERVAL value requires temporal arithmetic, a bucket width or a series step"
            )),
            SqlExpr::Nested(inner) => self.lower_expr(inner, scope, aliases),
            SqlExpr::Value(val_span) => bind_value_untyped(&val_span.value),
            SqlExpr::TypedString(ts) => bind_typed_string(ts),
            SqlExpr::Trim {
                expr,
                trim_where,
                trim_what,
                trim_characters,
            } => {
                let func = match trim_where {
                    Some(ast::TrimWhereField::Leading) => ScalarFunc::Ltrim,
                    Some(ast::TrimWhereField::Trailing) => ScalarFunc::Rtrim,
                    Some(ast::TrimWhereField::Both) | None => ScalarFunc::Trim,
                };
                let value = self.lower_expr(expr, scope, aliases)?;
                let trim_args = trim_what
                    .iter()
                    .map(Box::as_ref)
                    .chain(trim_characters.iter().flatten())
                    .map(|e| self.lower_expr(e, scope, aliases));
                let args = std::iter::once(Ok(value))
                    .chain(trim_args)
                    .collect::<Result<_, _>>()?;
                Ok(UntypedExpr::ScalarFunction { func, args })
            }
            SqlExpr::Position { expr, r#in } => Ok(UntypedExpr::ScalarFunction {
                func: ScalarFunc::Strpos,
                args: vec![
                    self.lower_expr(r#in, scope, aliases)?,
                    self.lower_expr(expr, scope, aliases)?,
                ],
            }),
            SqlExpr::Floor {
                expr: inner,
                field: ast::CeilFloorKind::DateTimeField(DateTimeField::NoDateTime),
            }
            | SqlExpr::Ceil {
                expr: inner,
                field: ast::CeilFloorKind::DateTimeField(DateTimeField::NoDateTime),
            } => {
                let func = if matches!(expr, SqlExpr::Floor { .. }) {
                    ScalarFunc::Floor
                } else {
                    ScalarFunc::Ceil
                };
                Ok(UntypedExpr::ScalarFunction {
                    func,
                    args: vec![self.lower_expr(inner, scope, aliases)?],
                })
            }
            SqlExpr::Substring {
                expr,
                substring_from,
                substring_for,
                ..
            } => {
                let mut args = vec![
                    self.lower_expr(expr, scope, aliases)?,
                    match substring_from {
                        Some(v) => self.lower_expr(v, scope, aliases)?,
                        None => UntypedExpr::Literal(ScalarValue::Int64(1)),
                    },
                ];
                if let Some(n) = substring_for {
                    args.push(self.lower_expr(n, scope, aliases)?);
                }
                Ok(UntypedExpr::ScalarFunction {
                    func: ScalarFunc::Substring,
                    args,
                })
            }
            SqlExpr::Like {
                expr,
                pattern,
                negated,
                any: false,
                escape_char,
            } => self.lower_like(
                expr,
                pattern,
                escape_char.as_deref(),
                (*negated, false),
                (scope, aliases),
            ),
            SqlExpr::ILike {
                expr,
                pattern,
                negated,
                any: false,
                escape_char,
            } => self.lower_like(
                expr,
                pattern,
                escape_char.as_deref(),
                (*negated, true),
                (scope, aliases),
            ),
            SqlExpr::BinaryOp { left, op, right } => {
                self.lower_binary_op(left, op, right, scope, aliases)
            }
            SqlExpr::IsDistinctFrom(left, right) | SqlExpr::IsNotDistinctFrom(left, right) => {
                let op = if matches!(expr, SqlExpr::IsDistinctFrom(..)) {
                    BinaryOp::IsDistinctFrom
                } else {
                    BinaryOp::IsNotDistinctFrom
                };
                Ok(UntypedExpr::BinaryExpr {
                    left: Box::new(self.lower_expr(left, scope, aliases)?),
                    op,
                    right: Box::new(self.lower_expr(right, scope, aliases)?),
                })
            }
            SqlExpr::CompoundFieldAccess { root, access_chain } => {
                self.lower_compound_field_access(root, access_chain, scope, aliases)
            }
            SqlExpr::UnaryOp { op, expr: inner } => self.lower_unary_op(op, inner, scope, aliases),
            SqlExpr::Cast {
                expr: inner,
                data_type,
                kind: ast::CastKind::Cast | ast::CastKind::DoubleColon,
                format: None,
                ..
            } => Ok(UntypedExpr::Cast {
                expr: Box::new(self.lower_expr(inner, scope, aliases)?),
                data_type: bind_data_type(data_type)?,
            }),
            SqlExpr::Cast {
                expr: inner,
                data_type,
                kind: ast::CastKind::TryCast | ast::CastKind::SafeCast,
                format: None,
                ..
            } => Ok(UntypedExpr::TryCast {
                expr: Box::new(self.lower_expr(inner, scope, aliases)?),
                data_type: bind_data_type(data_type)?,
            }),
            SqlExpr::IsNull(inner) => Ok(UntypedExpr::IsNull(Box::new(
                self.lower_expr(inner, scope, aliases)?,
            ))),
            SqlExpr::IsNotNull(inner) => Ok(UntypedExpr::IsNotNull(Box::new(
                self.lower_expr(inner, scope, aliases)?,
            ))),
            SqlExpr::Between {
                expr: inner,
                negated,
                low,
                high,
            } => Ok(UntypedExpr::Between {
                expr: Box::new(self.lower_expr(inner, scope, aliases)?),
                negated: *negated,
                low: Box::new(self.lower_expr(low, scope, aliases)?),
                high: Box::new(self.lower_expr(high, scope, aliases)?),
            }),
            SqlExpr::In {
                expr: inner,
                target,
                negated,
                ..
            } => self.lower_in(inner, target, *negated, scope, aliases),
            SqlExpr::Case {
                operand,
                conditions,
                else_result,
                ..
            } => {
                let op = operand
                    .as_ref()
                    .map(|o| self.lower_expr(o, scope, aliases).map(Box::new))
                    .transpose()?;
                let mut when_then = Vec::with_capacity(conditions.len());
                for cw in conditions {
                    when_then.push((
                        self.lower_expr(&cw.condition, scope, aliases)?,
                        self.lower_expr(&cw.result, scope, aliases)?,
                    ));
                }
                let el = else_result
                    .as_ref()
                    .map(|e| self.lower_expr(e, scope, aliases).map(Box::new))
                    .transpose()?;
                Ok(UntypedExpr::Case {
                    operand: op,
                    when_then,
                    else_expr: el,
                })
            }
            SqlExpr::Extract { field, expr, .. } => self.lower_extract(field, expr, scope, aliases),
            SqlExpr::Array(array) => Ok(UntypedExpr::ScalarFunction {
                func: ScalarFunc::MakeArray,
                args: array
                    .elem
                    .iter()
                    .map(|element| self.lower_expr(element, scope, aliases))
                    .collect::<Result<_, _>>()?,
            }),
            SqlExpr::Function(func) => self.lower_function(func, scope, aliases),
            other => Err(exn::Exn::new(SqlError::invalid_sql(format!(
                "Unsupported SQL expression: {other}"
            )))),
        }
    }

    fn lower_like(
        &self,
        expr: &SqlExpr,
        pattern: &SqlExpr,
        escape_char: Option<&SqlExpr>,
        (negated, case_insensitive): (bool, bool),
        (scope, aliases): (&BindScope, &SelectAliases),
    ) -> exn::Result<UntypedExpr, SqlError> {
        let wrap = |inner| {
            if case_insensitive {
                UntypedExpr::ScalarFunction {
                    func: ScalarFunc::Lower,
                    args: vec![inner],
                }
            } else {
                inner
            }
        };
        let mut args = vec![
            wrap(self.lower_expr(expr, scope, aliases)?),
            wrap(self.lower_expr(pattern, scope, aliases)?),
        ];
        if let Some(esc) = escape_char {
            args.push(self.lower_expr(esc, scope, aliases)?);
        }
        Ok(maybe_negate(
            UntypedExpr::ScalarFunction {
                func: ScalarFunc::Like,
                args,
            },
            negated,
        ))
    }

    fn lower_binary_op(
        &self,
        left: &SqlExpr,
        op: &BinaryOperator,
        right: &SqlExpr,
        scope: &BindScope,
        aliases: &SelectAliases,
    ) -> exn::Result<UntypedExpr, SqlError> {
        if matches!(op, BinaryOperator::Plus | BinaryOperator::Minus) {
            return self
                .lower_additive(left, op, right, scope, aliases)?
                .into_expr();
        }
        match op {
            BinaryOperator::PGRegexMatch
            | BinaryOperator::PGRegexIMatch
            | BinaryOperator::PGRegexNotMatch
            | BinaryOperator::PGRegexNotIMatch => {
                let mut args = vec![
                    self.lower_expr(left, scope, aliases)?,
                    self.lower_expr(right, scope, aliases)?,
                ];
                if matches!(
                    op,
                    BinaryOperator::PGRegexIMatch | BinaryOperator::PGRegexNotIMatch
                ) {
                    args.push(UntypedExpr::Literal(ScalarValue::Utf8("i".into())));
                }
                Ok(maybe_negate(
                    UntypedExpr::ScalarFunction {
                        func: ScalarFunc::RegexpMatches,
                        args,
                    },
                    matches!(
                        op,
                        BinaryOperator::PGRegexNotMatch | BinaryOperator::PGRegexNotIMatch
                    ),
                ))
            }
            BinaryOperator::StringConcat => Ok(UntypedExpr::ScalarFunction {
                func: ScalarFunc::ConcatStrict,
                args: vec![
                    self.lower_expr(left, scope, aliases)?,
                    self.lower_expr(right, scope, aliases)?,
                ],
            }),
            BinaryOperator::Arrow | BinaryOperator::LongArrow => {
                let l = self.lower_expr(left, scope, aliases)?;
                let r = self.lower_expr(right, scope, aliases)?;
                let is_str = matches!(op, BinaryOperator::LongArrow);
                let is_int_lit = matches!(
                    &r,
                    UntypedExpr::Literal(ScalarValue::Int32(_) | ScalarValue::Int64(_))
                );
                let func = match (is_str, is_int_lit) {
                    (false, false) => ScalarFunc::VariantGetField,
                    (false, true) => ScalarFunc::VariantGet,
                    (true, false) => ScalarFunc::VariantGetFieldStr,
                    (true, true) => ScalarFunc::VariantGetStr,
                };
                Ok(UntypedExpr::ScalarFunction {
                    func,
                    args: vec![l, r],
                })
            }
            _ => {
                let l = self.lower_expr(left, scope, aliases)?;
                let r = self.lower_expr(right, scope, aliases)?;
                let bop = match op {
                    BinaryOperator::Plus => BinaryOp::Add,
                    BinaryOperator::Minus => BinaryOp::Sub,
                    BinaryOperator::Multiply => BinaryOp::Mul,
                    BinaryOperator::Divide => BinaryOp::Div,
                    BinaryOperator::Modulo => BinaryOp::Mod,
                    BinaryOperator::BitwiseAnd => BinaryOp::BitAnd,
                    BinaryOperator::BitwiseOr => BinaryOp::BitOr,
                    BinaryOperator::BitwiseXor | BinaryOperator::PGBitwiseXor => BinaryOp::BitXor,
                    BinaryOperator::PGBitwiseShiftLeft => BinaryOp::ShiftLeft,
                    BinaryOperator::PGBitwiseShiftRight => BinaryOp::ShiftRight,
                    BinaryOperator::Eq => BinaryOp::Eq,
                    BinaryOperator::NotEq => BinaryOp::NotEq,
                    BinaryOperator::Lt => BinaryOp::Lt,
                    BinaryOperator::LtEq => BinaryOp::LtEq,
                    BinaryOperator::Gt => BinaryOp::Gt,
                    BinaryOperator::GtEq => BinaryOp::GtEq,
                    BinaryOperator::And => BinaryOp::And,
                    BinaryOperator::Or => BinaryOp::Or,
                    other => {
                        exn::bail!(SqlError::invalid_sql(format!(
                            "Unsupported binary operator: {other}"
                        )));
                    }
                };
                Ok(UntypedExpr::BinaryExpr {
                    left: Box::new(l),
                    op: bop,
                    right: Box::new(r),
                })
            }
        }
    }

    fn lower_compound_field_access(
        &self,
        root: &SqlExpr,
        access_chain: &[ast::AccessExpr],
        scope: &BindScope,
        aliases: &SelectAliases,
    ) -> exn::Result<UntypedExpr, SqlError> {
        let mut cur = self.lower_expr(root, scope, aliases)?;
        for access in access_chain {
            match access {
                ast::AccessExpr::Subscript(ast::Subscript::Index { index }) => {
                    let idx_expr = self.lower_expr(index, scope, aliases)?;
                    let func = match &idx_expr {
                        UntypedExpr::Literal(ScalarValue::Utf8(_)) => ScalarFunc::VariantGetField,
                        _ => ScalarFunc::ArrayElement,
                    };
                    cur = UntypedExpr::ScalarFunction {
                        func,
                        args: vec![cur, idx_expr],
                    };
                }
                ast::AccessExpr::Subscript(ast::Subscript::Slice {
                    lower_bound,
                    upper_bound,
                    stride: None,
                }) => {
                    let bound = |e: &Option<SqlExpr>, default| {
                        e.as_ref()
                            .map(|e| self.lower_expr(e, scope, aliases))
                            .transpose()
                            .map(|x| x.unwrap_or(UntypedExpr::Literal(ScalarValue::Int64(default))))
                    };
                    cur = UntypedExpr::ScalarFunction {
                        func: ScalarFunc::ArraySlice,
                        args: vec![cur, bound(lower_bound, 1)?, bound(upper_bound, i64::MAX)?],
                    };
                }
                ast::AccessExpr::Dot(dot_expr) => {
                    let SqlExpr::Identifier(id) = dot_expr else {
                        exn::bail!(SqlError::invalid_sql(format!(
                            "Unsupported dot field access: {dot_expr}"
                        )));
                    };
                    cur = UntypedExpr::ScalarFunction {
                        func: ScalarFunc::VariantGetField,
                        args: vec![
                            cur,
                            UntypedExpr::Literal(ScalarValue::Utf8(id.value.clone())),
                        ],
                    };
                }
                other => {
                    exn::bail!(SqlError::invalid_sql(format!(
                        "Unsupported subscript/access expression: {other}"
                    )));
                }
            }
        }
        Ok(cur)
    }

    fn lower_unary_op(
        &self,
        op: &UnaryOperator,
        inner: &SqlExpr,
        scope: &BindScope,
        aliases: &SelectAliases,
    ) -> exn::Result<UntypedExpr, SqlError> {
        let bound = self.lower_expr(inner, scope, aliases)?;
        match op {
            UnaryOperator::Not | UnaryOperator::BangNot => Ok(UntypedExpr::UnaryExpr {
                op: UnaryOp::Not,
                expr: Box::new(bound),
            }),
            UnaryOperator::BitwiseNot => Ok(UntypedExpr::UnaryExpr {
                op: UnaryOp::BitNot,
                expr: Box::new(bound),
            }),
            UnaryOperator::Plus => Ok(bound),
            UnaryOperator::Minus => fold_unary_minus(inner, bound),
            other => Err(exn::Exn::new(SqlError::invalid_sql(format!(
                "Unsupported unary operator: {other}"
            )))),
        }
    }

    fn lower_in(
        &self,
        inner: &SqlExpr,
        target: &InTarget,
        negated: bool,
        scope: &BindScope,
        aliases: &SelectAliases,
    ) -> exn::Result<UntypedExpr, SqlError> {
        if let InTarget::Subquery(q) = target {
            return Ok(UntypedExpr::InSubquery {
                expr: Box::new(self.lower_expr(inner, scope, aliases)?),
                subquery: self.bind_expression_query(q, scope, true)?,
                negated,
            });
        }
        let InTarget::List(items) = target else {
            exn::bail!(SqlError::invalid_sql(
                "Only IN (list) is currently supported"
            ));
        };
        if let SqlExpr::Tuple(keys) = inner {
            let keys = keys
                .iter()
                .map(|k| self.lower_expr(k, scope, aliases))
                .collect::<Result<Vec<_>, _>>()?;
            let mut disjunction: Option<UntypedExpr> = None;
            for item in items {
                let SqlExpr::Tuple(row) = item else {
                    exn::bail!(SqlError::invalid_sql("Expected a row in tuple IN"));
                };
                if row.len() != keys.len() || row.is_empty() {
                    exn::bail!(SqlError::invalid_sql("Tuple IN arity mismatch"));
                }
                let mut comparisons = Vec::with_capacity(keys.len());
                for (k, v) in keys.iter().zip(row) {
                    comparisons.push(UntypedExpr::BinaryExpr {
                        left: Box::new(k.clone()),
                        op: BinaryOp::Eq,
                        right: Box::new(self.lower_expr(v, scope, aliases)?),
                    });
                }
                let conjunction = comparisons
                    .into_iter()
                    .reduce(|a, b| UntypedExpr::BinaryExpr {
                        left: Box::new(a),
                        op: BinaryOp::And,
                        right: Box::new(b),
                    })
                    .expect("non-empty row verified above");
                disjunction = Some(match disjunction {
                    Some(prev) => UntypedExpr::BinaryExpr {
                        left: Box::new(prev),
                        op: BinaryOp::Or,
                        right: Box::new(conjunction),
                    },
                    None => conjunction,
                });
            }
            let result = disjunction.unwrap_or(UntypedExpr::Literal(ScalarValue::Boolean(false)));
            return Ok(maybe_negate(result, negated));
        }
        let mut list = Vec::with_capacity(items.len());
        for item in items {
            list.push(self.lower_expr(item, scope, aliases)?);
        }
        let lhs = self.lower_expr(inner, scope, aliases)?;
        Ok(UntypedExpr::InList {
            expr: Box::new(lhs),
            list,
            negated,
        })
    }

    fn lower_extract(
        &self,
        field: &DateTimeField,
        expr: &SqlExpr,
        scope: &BindScope,
        aliases: &SelectAliases,
    ) -> exn::Result<UntypedExpr, SqlError> {
        use DateTimeField::*;
        let value = self.lower_expr(expr, scope, aliases)?;
        let special = match field {
            Year => Some(ScalarFunc::ExtractYear),
            Month => Some(ScalarFunc::ExtractMonth),
            Day => Some(ScalarFunc::ExtractDay),
            Epoch => Some(ScalarFunc::ExtractEpoch),
            _ => None,
        };
        if let Some(func) = special {
            return Ok(UntypedExpr::ScalarFunction {
                func,
                args: vec![value],
            });
        }
        let part = match field {
            Quarter => "quarter",
            Week(None) | IsoWeek => "week",
            Doy | DayOfYear => "doy",
            Dow | DayOfWeek => "dow",
            Isodow => "isodow",
            Hour => "hour",
            Minute => "minute",
            Second => "second",
            Millisecond | Milliseconds => "millisecond",
            Microsecond | Microseconds => "microsecond",
            _ => exn::bail!(SqlError::invalid_sql(format!(
                "Unsupported EXTRACT field: {field}"
            ))),
        };
        Ok(UntypedExpr::ScalarFunction {
            func: ScalarFunc::DatePart,
            args: vec![UntypedExpr::Literal(ScalarValue::Utf8(part.into())), value],
        })
    }
}

fn maybe_negate(expr: UntypedExpr, negated: bool) -> UntypedExpr {
    if negated {
        UntypedExpr::UnaryExpr {
            op: UnaryOp::Not,
            expr: Box::new(expr),
        }
    } else {
        expr
    }
}

fn fold_unary_minus(raw_expr: &SqlExpr, bound: UntypedExpr) -> exn::Result<UntypedExpr, SqlError> {
    if let SqlExpr::Value(v) = raw_expr {
        if let Value::Number(s, false) = &v.value {
            if s == "9223372036854775808" {
                return Ok(UntypedExpr::Literal(ScalarValue::Int64(i64::MIN)));
            }
        }
    }
    // Fold unary minus directly onto positive numeric literals.
    match bound {
        UntypedExpr::Literal(ScalarValue::Int32(v)) => Ok(UntypedExpr::Literal(
            v.checked_neg()
                .map_or_else(|| ScalarValue::Int64(-(v as i64)), ScalarValue::Int32),
        )),
        UntypedExpr::Literal(ScalarValue::Int64(v)) => v
            .checked_neg()
            .map(|neg| UntypedExpr::Literal(ScalarValue::Int64(neg)))
            .ok_or_else(|| {
                exn::Exn::new(SqlError::overflow("Integer literal overflow on negation"))
            }),
        UntypedExpr::Literal(ScalarValue::Decimal128(v, p, s)) => v
            .checked_neg()
            .map(|neg| UntypedExpr::Literal(ScalarValue::Decimal128(neg, p, s)))
            .ok_or_else(|| {
                exn::Exn::new(SqlError::overflow("Decimal literal overflow on negation"))
            }),
        UntypedExpr::Literal(ScalarValue::Float32(v)) => {
            Ok(UntypedExpr::Literal(ScalarValue::Float32(-v)))
        }
        UntypedExpr::Literal(ScalarValue::Float64(v)) => {
            Ok(UntypedExpr::Literal(ScalarValue::Float64(-v)))
        }
        other => Ok(UntypedExpr::UnaryExpr {
            op: UnaryOp::Neg,
            expr: Box::new(other),
        }),
    }
}

fn bind_typed_string(ts: &ast::TypedString) -> exn::Result<UntypedExpr, SqlError> {
    let raw =
        ts.value.clone().into_string().ok_or_else(|| {
            SqlError::invalid_sql(format!("Expected string in typed literal: {ts}"))
        })?;
    match &ts.data_type {
        ast::DataType::Date => {
            let days = parse_date32(&raw).map_err(SqlError::from)?;
            Ok(UntypedExpr::Literal(ScalarValue::Date32(days)))
        }
        ast::DataType::Timestamp(
            _,
            ast::TimezoneInfo::None | ast::TimezoneInfo::WithoutTimeZone,
        ) => {
            let micros = goose_function::temporal::parse_timestamp_literal(&raw)
                .ok_or_else(|| SqlError::invalid_sql("Invalid UTC timestamp literal"))?;
            Ok(UntypedExpr::Literal(ScalarValue::TimestampMicros(micros)))
        }
        other => Err(exn::Exn::new(SqlError::invalid_sql(format!(
            "Unsupported typed string literal: {other}"
        )))),
    }
}

pub(super) fn alias_if_renamed(expr: Expr, name: &str) -> Expr {
    if expr.output_name() != name {
        expr.alias(name)
    } else {
        expr
    }
}

pub(super) fn ensure_arity_untyped(
    name: &str,
    args: &[UntypedExpr],
    expected: usize,
) -> exn::Result<(), SqlError> {
    if args.len() != expected {
        exn::bail!(SqlError::invalid_sql(format!(
            "Function {name} expects {expected} arguments, got {}",
            args.len()
        )));
    }
    Ok(())
}

pub(super) fn object_name_str(name: &ObjectName) -> String {
    name.0
        .iter()
        .filter_map(|part| part.as_ident().map(|id| id.value.as_str()))
        .collect::<Vec<_>>()
        .join(".")
}

fn bind_value_untyped(val: &Value) -> exn::Result<UntypedExpr, SqlError> {
    match val {
        Value::Number(s, _) => {
            if !s.contains(['e', 'E']) && (s.contains('.') || s.parse::<i64>().is_err()) {
                let (a, b) = s.split_once('.').unwrap_or((s.as_str(), ""));
                let p = u8::try_from((a.trim_start_matches('0').len() + b.len()).max(1))
                    .map_err(|_| SqlError::invalid_sql("Decimal literal too wide"))?;
                let scale = i8::try_from(b.len())
                    .map_err(|_| SqlError::invalid_sql("Decimal scale exceeds 38"))?;
                Ok(UntypedExpr::Literal(
                    goose_ir::decimal::parse(s, p, scale).map_err(SqlError::from)?,
                ))
            } else if s.contains(['e', 'E']) {
                let v = s.parse::<f64>().map_err(|e| {
                    SqlError::invalid_sql(format!("Invalid float literal '{s}': {e}"))
                })?;
                Ok(UntypedExpr::Literal(ScalarValue::Float64(v)))
            } else {
                let v = s.parse::<i64>().map_err(|e| {
                    SqlError::invalid_sql(format!("Invalid integer literal '{s}': {e}"))
                })?;
                Ok(UntypedExpr::Literal(ScalarValue::Int64(v)))
            }
        }
        Value::SingleQuotedString(s)
        | Value::EscapedStringLiteral(s)
        | Value::NationalStringLiteral(s) => Ok(UntypedExpr::Literal(ScalarValue::Utf8(s.clone()))),
        Value::HexStringLiteral(s) => Ok(UntypedExpr::Literal(ScalarValue::Binary(
            goose_ir::types::decode_hex(s).map_err(|e| SqlError::invalid_sql(e.to_string()))?,
        ))),
        Value::Boolean(b) => Ok(UntypedExpr::Literal(ScalarValue::Boolean(*b))),
        Value::Null => Ok(UntypedExpr::Literal(ScalarValue::Null(DataType::Null))),
        other => Err(exn::Exn::new(SqlError::invalid_sql(format!(
            "Unsupported SQL literal value: {other}"
        )))),
    }
}

pub(super) fn bind_data_type(dt: &ast::DataType) -> exn::Result<DataType, SqlError> {
    match dt {
        ast::DataType::Boolean | ast::DataType::Bool => Ok(DataType::Boolean),
        ast::DataType::Int(_)
        | ast::DataType::Integer(_)
        | ast::DataType::Int4(_)
        | ast::DataType::Int32 => Ok(DataType::Int32),
        ast::DataType::TinyInt(_) => Ok(DataType::Int8),
        ast::DataType::SmallInt(_) | ast::DataType::Int2(_) | ast::DataType::Int16 => {
            Ok(DataType::Int16)
        }
        ast::DataType::TinyIntUnsigned(_) | ast::DataType::UTinyInt | ast::DataType::UInt8 => {
            Ok(DataType::UInt8)
        }
        ast::DataType::SmallIntUnsigned(_)
        | ast::DataType::Int2Unsigned(_)
        | ast::DataType::USmallInt
        | ast::DataType::UInt16 => Ok(DataType::UInt16),
        ast::DataType::IntUnsigned(_)
        | ast::DataType::IntegerUnsigned(_)
        | ast::DataType::Int4Unsigned(_)
        | ast::DataType::UInt32 => Ok(DataType::UInt32),
        ast::DataType::BigIntUnsigned(_)
        | ast::DataType::Int8Unsigned(_)
        | ast::DataType::UBigInt
        | ast::DataType::UInt64 => Ok(DataType::UInt64),
        ast::DataType::Binary(_)
        | ast::DataType::Varbinary(_)
        | ast::DataType::Bytea
        | ast::DataType::Blob(_) => Ok(DataType::Binary),
        ast::DataType::BigInt(_) | ast::DataType::Int8(_) | ast::DataType::Int64 => {
            Ok(DataType::Int64)
        }
        ast::DataType::Float(_) | ast::DataType::Real | ast::DataType::Float4 => {
            Ok(DataType::Float32)
        }
        ast::DataType::Double(_)
        | ast::DataType::DoublePrecision
        | ast::DataType::Float64
        | ast::DataType::Float8 => Ok(DataType::Float64),
        ast::DataType::Decimal(info) | ast::DataType::Numeric(info) | ast::DataType::Dec(info) => {
            let (p, s) = match info {
                ast::ExactNumberInfo::None => (18, 3),
                ast::ExactNumberInfo::Precision(p) => (*p, 0),
                ast::ExactNumberInfo::PrecisionAndScale(p, s) => (*p, *s),
            };
            goose_ir::decimal::decimal_type(
                p.try_into()
                    .map_err(|_| SqlError::invalid_sql("Invalid precision"))?,
                s.try_into()
                    .map_err(|_| SqlError::invalid_sql("Invalid scale"))?,
            )
            .map_err(|e| exn::Exn::new(SqlError::from(e)))
        }
        ast::DataType::Varchar(_)
        | ast::DataType::Char(_)
        | ast::DataType::Character(_)
        | ast::DataType::Text
        | ast::DataType::String(_) => Ok(DataType::Utf8),
        ast::DataType::Date => Ok(DataType::Date32),
        ast::DataType::Timestamp(_, _) => Ok(DataType::TimestampMicros),
        ast::DataType::JSON | ast::DataType::JSONB => Ok(DataType::Variant),
        ast::DataType::Custom(name, _) => {
            match object_name_str(name).to_ascii_uppercase().as_str() {
                "VARIANT" | "JSON" | "JSONB" => Ok(DataType::Variant),
                "INT1" => Ok(DataType::Int8),
                "UINT8" => Ok(DataType::UInt8),
                "UINT" | "UINTEGER" => Ok(DataType::UInt32),
                _ => exn::bail!(SqlError::invalid_sql(format!(
                    "Unsupported SQL data type: {dt}"
                ))),
            }
        }
        other => Err(exn::Exn::new(SqlError::invalid_sql(format!(
            "Unsupported SQL data type: {other}"
        )))),
    }
}
