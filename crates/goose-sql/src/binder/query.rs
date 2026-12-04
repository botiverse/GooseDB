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

mod order;
mod transform;

use goose_ir::cast;
use goose_ir::col_ref;
use goose_ir::next_column_id;
use goose_ir::DataType;
use goose_ir::Expr;
use goose_ir::Field;
use goose_ir::JoinType;
use goose_ir::LogicalPlan;
use goose_ir::Schema;
use sqlparser::ast;
use sqlparser::ast::Expr as SqlExpr;
use sqlparser::ast::JoinConstraint;
use sqlparser::ast::LimitClause;
use sqlparser::ast::Query;
use sqlparser::ast::Select;
use sqlparser::ast::SelectItem;
use sqlparser::ast::SelectItemQualifiedWildcardKind;
use sqlparser::ast::SetExpr;
use sqlparser::ast::SetOperator;
use sqlparser::ast::SetQuantifier;
use sqlparser::ast::TableWithJoins;
use sqlparser::ast::Value;
pub(super) use transform::allocate_cte_id;
use transform::build_aggregate_plan;
pub(super) use transform::reject_unnest;

use super::declared_name;
use super::expr::alias_if_renamed;
use super::expr::SelectAliases;
use super::grouping::Grouping;
use super::join::is_lateral;
use super::scan::rename_table_columns;
use super::scope::assign_project_ids;
use super::scope::build_output_scope;
use super::scope::ident_parts;
use super::scope::BindScope;
use super::BoundSelect;
use super::SqlBinder;
use crate::error::SqlError;

impl SqlBinder<'_> {
    pub fn bind_query(&mut self, query: &Query) -> exn::Result<LogicalPlan, SqlError> {
        let outer_windows = std::mem::take(&mut self.named_windows);
        let bound = self.bind_query_scoped(query);
        self.named_windows = outer_windows;
        bound
    }

    fn bind_query_scoped(&mut self, query: &Query) -> exn::Result<LogicalPlan, SqlError> {
        Self::validate_query_modifiers(query)?;
        let Some(with) = &query.with else {
            return self.bind_query_body(query);
        };
        if with.recursive {
            exn::bail!(SqlError::invalid_sql("Recursive CTEs are not supported"));
        }

        self.ctes.push(super::CteScope::new());
        let outer_defs = self.cte_defs.len();
        let result = self.bind_with(query, &with.cte_tables);
        self.cte_defs.truncate(outer_defs);
        self.ctes.pop();
        result
    }

    pub(super) fn validate_query_modifiers(query: &Query) -> exn::Result<(), SqlError> {
        if query.for_clause.is_some()
            || query.format_clause.is_some()
            || query.settings.is_some()
            || !query.pipe_operators.is_empty()
        {
            exn::bail!(SqlError::invalid_sql("Unsupported query modifier"));
        }
        if query.fetch.is_some() {
            exn::bail!(SqlError::invalid_sql(
                "FETCH is not supported; use LIMIT for a fixed row count"
            ));
        }
        if !query.locks.is_empty() {
            exn::bail!(SqlError::invalid_sql("Query locks are not supported"));
        }
        Ok(())
    }

    fn bind_with(
        &mut self,
        query: &Query,
        definitions: &[ast::Cte],
    ) -> exn::Result<LogicalPlan, SqlError> {
        let first_local = self.cte_defs.len();
        for cte in definitions {
            let cte_name = declared_name(&cte.alias.name);
            if self
                .ctes
                .last()
                .expect("active WITH scope")
                .contains_key(&cte_name)
            {
                exn::bail!(SqlError::invalid_sql(format!(
                    "Duplicate CTE name '{cte_name}'"
                )));
            }
            let mut plan = self.bind_query(&cte.query)?;
            if let LogicalPlan::WithCtes { ctes: inner, body } = &mut plan {
                self.cte_defs.append(inner);
                plan = body.take();
            }
            let plan = rename_table_columns(plan, &cte.alias.columns)?;
            let id = allocate_cte_id();
            let schema = plan.schema();
            self.cte_defs.push(goose_ir::CteDef { id, plan });
            self.ctes
                .last_mut()
                .expect("active WITH scope")
                .insert(cte_name, (id, schema));
        }

        let mut body = self.bind_query_body(query)?;
        let mut local_ctes = self.cte_defs.split_off(first_local);
        if local_ctes.is_empty() {
            return Ok(body);
        }
        match &mut body {
            LogicalPlan::WithCtes { ctes: inner, body } => {
                local_ctes.extend(std::mem::take(inner));
                Ok(LogicalPlan::WithCtes {
                    ctes: local_ctes,
                    body: Box::new(body.take()),
                })
            }
            _ => Ok(LogicalPlan::WithCtes {
                ctes: local_ctes,
                body: Box::new(body),
            }),
        }
    }

    fn bind_query_body(&mut self, query: &Query) -> exn::Result<LogicalPlan, SqlError> {
        let plan = match query.body.as_ref() {
            SetExpr::Select(sel) => self.bind_select_with_order(sel, query.order_by.as_ref())?.0,
            other => {
                let mut p = self.bind_set_expr(other)?;
                if let Some(order) = &query.order_by {
                    let out_scope = BindScope::from_schema(None, &p.schema());
                    p = self.bind_order_by(p, &out_scope, order)?;
                }
                p
            }
        };

        Self::apply_limit(plan, query.limit_clause.as_ref())
    }

    pub(super) fn apply_limit(
        mut plan: LogicalPlan,
        limit: Option<&LimitClause>,
    ) -> exn::Result<LogicalPlan, SqlError> {
        if let Some(limit_clause) = limit {
            let (skip, fetch) = match limit_clause {
                LimitClause::LimitOffset {
                    limit,
                    offset,
                    limit_by,
                } => {
                    if !limit_by.is_empty() {
                        exn::bail!(SqlError::invalid_sql("LIMIT BY is not supported"));
                    }
                    let fetch = limit.as_ref().map(eval_usize_expr).transpose()?;
                    let skip = offset
                        .as_ref()
                        .map(|off| eval_usize_expr(&off.value))
                        .transpose()?
                        .unwrap_or(0);
                    (skip, fetch)
                }
                LimitClause::OffsetCommaLimit { offset, limit } => {
                    (eval_usize_expr(offset)?, Some(eval_usize_expr(limit)?))
                }
            };
            plan = LogicalPlan::Limit {
                input: Box::new(plan),
                skip,
                fetch,
            };
        }

        Ok(plan)
    }

    fn bind_set_expr(&mut self, set_expr: &SetExpr) -> exn::Result<LogicalPlan, SqlError> {
        match set_expr {
            SetExpr::Select(sel) => Ok(self.bind_select(sel)?.0),
            SetExpr::Query(q) => self.bind_query(q),
            SetExpr::SetOperation {
                left,
                op,
                set_quantifier,
                right,
            } => self.bind_set_operation(left, op, set_quantifier, right),
            SetExpr::Values(values) => self.bind_values(&values.rows),
            other => Err(exn::Exn::new(SqlError::invalid_sql(format!(
                "Unsupported query body: {other}"
            )))),
        }
    }

    fn bind_set_operation(
        &mut self,
        left: &SetExpr,
        op: &SetOperator,
        set_quantifier: &SetQuantifier,
        right: &SetExpr,
    ) -> exn::Result<LogicalPlan, SqlError> {
        let l_plan = self.bind_set_expr(left)?;
        let r_plan = self.bind_set_expr(right)?;
        let l_schema = l_plan.schema();
        let r_schema = r_plan.schema();
        if l_schema.len() != r_schema.len() {
            exn::bail!(SqlError::invalid_sql(format!(
                "UNION column count mismatch: {} vs {}",
                l_schema.len(),
                r_schema.len()
            )));
        }
        let all = match set_quantifier {
            SetQuantifier::All => true,
            SetQuantifier::Distinct | SetQuantifier::None => false,
            _ => {
                exn::bail!(SqlError::invalid_sql(format!(
                    "Unsupported UNION quantifier: {set_quantifier}"
                )));
            }
        };
        let schema = Schema::new(
            l_schema
                .fields
                .iter()
                .zip(&r_schema.fields)
                .map(|(l, r)| {
                    let t = DataType::coerce(&l.data_type, &r.data_type).ok_or_else(|| {
                        SqlError::type_mismatch(format!(
                            "Incompatible set column types {} and {}",
                            l.data_type, r.data_type
                        ))
                    })?;
                    Ok::<_, exn::Exn<SqlError>>(
                        Field::new(l.name.clone(), t, l.nullable || r.nullable)
                            .with_id(next_column_id()),
                    )
                })
                .collect::<Result<Vec<_>, _>>()?,
        );
        let align = |plan: LogicalPlan| {
            let src = plan.schema();
            let same_types = src.len() == schema.len()
                && src
                    .fields
                    .iter()
                    .zip(&schema.fields)
                    .all(|(a, b)| a.data_type == b.data_type);
            if same_types {
                return plan;
            }
            let exprs = src
                .fields
                .iter()
                .zip(&schema.fields)
                .map(|(f, out)| {
                    let e = col_ref(f);
                    let e = if f.data_type != out.data_type {
                        cast(e, out.data_type.clone())
                    } else {
                        e
                    };
                    e.alias(&out.name)
                })
                .collect();
            let branch_schema = Schema::new(
                schema
                    .fields
                    .iter()
                    .map(|f| f.clone().with_id(next_column_id()))
                    .collect(),
            );
            LogicalPlan::Project {
                input: Box::new(plan),
                exprs,
                schema: branch_schema,
            }
        };
        let inputs = vec![align(l_plan), align(r_plan)];
        match op {
            SetOperator::Union => Ok(LogicalPlan::Union {
                inputs,
                all,
                schema,
            }),
            SetOperator::Intersect | SetOperator::Except => Ok(LogicalPlan::SetOperation {
                inputs,
                op: if *op == SetOperator::Intersect {
                    goose_ir::SetOp::Intersect
                } else {
                    goose_ir::SetOp::Except
                },
                all,
                schema,
            }),
            other => Err(exn::Exn::new(SqlError::invalid_sql(format!(
                "Unsupported set operator {other}"
            )))),
        }
    }

    fn bind_values(
        &self,
        values: &[ast::Parens<Vec<SqlExpr>>],
    ) -> exn::Result<LogicalPlan, SqlError> {
        let Some(first) = values.first() else {
            return Ok(LogicalPlan::EmptyRelation {
                produce_one_row: false,
                schema: Schema::empty(),
            });
        };
        let scope = BindScope::default();
        let mut types = vec![DataType::Null; first.len()];
        let mut rows = Vec::with_capacity(values.len());
        let mut literals = true;
        for row in values {
            if row.len() != types.len() {
                exn::bail!(SqlError::invalid_sql(
                    "VALUES rows must have identical column counts"
                ));
            }
            let mut exprs = Vec::with_capacity(row.len());
            for (i, (cell, target)) in row.iter().zip(&mut types).enumerate() {
                let expr = self.bind_expr(cell, &scope)?;
                let source = expr.get_type();
                if source != DataType::Null {
                    *target = if *target == DataType::Null {
                        source
                    } else {
                        DataType::coerce(target, &source).ok_or_else(|| {
                            SqlError::type_mismatch(format!(
                                "Incompatible types in VALUES column {}: {target} and {source}",
                                i + 1
                            ))
                        })?
                    };
                }
                literals &= matches!(expr, Expr::Literal(_));
                exprs.push(expr);
            }
            rows.push(exprs);
        }
        let schema = Schema::new(
            types
                .iter()
                .enumerate()
                .map(|(i, ty)| {
                    Field::new(format!("column{}", i + 1), ty.clone(), true)
                        .with_id(next_column_id())
                })
                .collect(),
        );
        if literals {
            let rows = rows
                .into_iter()
                .map(|row| {
                    row.into_iter()
                        .zip(&types)
                        .map(|(expr, ty)| {
                            let Expr::Literal(ref scalar) = expr else {
                                unreachable!("checked literal VALUES")
                            };
                            if ty != &DataType::Null && scalar.data_type() != *ty {
                                scalar.cast_to(ty).map_err(SqlError::from)
                            } else {
                                Ok(scalar.clone())
                            }
                        })
                        .collect()
                })
                .collect::<std::result::Result<Vec<Vec<_>>, _>>()?;
            return Ok(LogicalPlan::Values { schema, rows });
        }

        let mut inputs: Vec<_> = rows
            .into_iter()
            .map(|row| {
                let exprs = row
                    .into_iter()
                    .zip(&schema.fields)
                    .map(|(expr, field)| {
                        let expr = if expr.get_type() != field.data_type {
                            cast(expr, field.data_type.clone())
                        } else {
                            expr
                        };
                        expr.alias(&field.name)
                    })
                    .collect();
                LogicalPlan::Project {
                    input: Box::new(LogicalPlan::EmptyRelation {
                        produce_one_row: true,
                        schema: Schema::empty(),
                    }),
                    exprs,
                    schema: schema.clone(),
                }
            })
            .collect();
        if inputs.len() == 1 {
            Ok(inputs.pop().unwrap())
        } else {
            Ok(LogicalPlan::Union {
                inputs,
                all: true,
                schema,
            })
        }
    }

    fn bind_select(&mut self, select: &Select) -> exn::Result<BoundSelect, SqlError> {
        self.bind_select_with_order(select, None)
    }

    // Single-pass SELECT + optional ORDER BY binding: resolves ordinals, visible SELECT aliases,
    // and hidden sort keys (aggregates, windows, GROUPING, or unprojected FROM columns) together
    // without cloning or re-binding the Select AST.
    fn bind_select_with_order(
        &mut self,
        select: &Select,
        order_by: Option<&ast::OrderBy>,
    ) -> exn::Result<BoundSelect, SqlError> {
        let distinct = validate_select_shape(select)?;
        let source = self.bind_select_from(&select.from)?;
        let windows = super::expr::function::resolve_named_windows(&select.named_window)?;
        let previous = std::mem::replace(&mut self.named_windows, windows);
        let bound = self.bind_select_clauses_with_order(select, order_by, distinct, source);
        self.named_windows = previous;
        bound
    }

    fn bind_select_clauses_with_order(
        &mut self,
        select: &Select,
        order_by: Option<&ast::OrderBy>,
        distinct: bool,
        (mut plan, mut from_scope): BoundSelect,
    ) -> exn::Result<BoundSelect, SqlError> {
        let (mut proj_exprs, mut aliases) =
            self.bind_select_projection(&select.projection, &from_scope)?;

        if let Some(selection) = &select.selection {
            plan = self.bind_where_filter(plan, selection, &from_scope, &aliases)?;
        }

        plan = self.lift_unnests(plan, &mut from_scope, &mut proj_exprs, &mut aliases)?;
        let grouping = Grouping::bind(
            self,
            &select.group_by,
            &from_scope,
            &plan.schema(),
            &proj_exprs,
            &aliases,
        )?;
        let from_schema = plan.schema();
        let order = self.plan_select_order(
            order_by,
            distinct,
            &select.projection,
            (&from_scope, &from_schema),
            &aliases,
            &mut proj_exprs,
        )?;

        let bound_having = select
            .having
            .as_ref()
            .map(|h| self.bind_expr_with_aliases(h, &from_scope, &aliases))
            .transpose()?;
        let bound_qualify = select
            .qualify
            .as_ref()
            .map(|q| self.bind_expr_with_aliases(q, &from_scope, &aliases))
            .transpose()?;

        validate_select_clauses(&grouping, &proj_exprs, &bound_having, &bound_qualify)?;

        let has_agg = grouping.sets.is_some()
            || !grouping.exprs.is_empty()
            || proj_exprs.iter().any(Expr::contains_aggregate)
            || bound_having.as_ref().is_some_and(Expr::contains_aggregate)
            || bound_qualify.as_ref().is_some_and(Expr::contains_aggregate);

        let (projections, qualify) = if has_agg {
            let (next_plan, projs, qualify) =
                build_aggregate_plan(plan, grouping, proj_exprs, bound_having, bound_qualify)?;
            plan = next_plan;
            (projs, qualify)
        } else {
            if bound_having.is_some() {
                exn::bail!(SqlError::invalid_sql(
                    "HAVING without GROUP BY or an aggregate is not supported"
                ));
            }
            (proj_exprs, bound_qualify)
        };

        let (window_plan, final_projs) = self.lift_windows(plan, projections, qualify)?;
        let window_schema = window_plan.schema();
        let mut final_fields: Vec<Field> = final_projs
            .iter()
            .map(|e| e.to_field(&window_schema).map_err(SqlError::from))
            .collect::<Result<_, _>>()?;
        assign_project_ids(&final_projs, &mut final_fields);
        let final_schema = Schema::new(final_fields);
        let out_scope = build_output_scope(&final_schema, &final_projs, &from_scope);
        plan = LogicalPlan::Project {
            input: Box::new(window_plan),
            exprs: final_projs,
            schema: final_schema,
        };
        if distinct {
            plan = LogicalPlan::Distinct {
                input: Box::new(plan),
            };
        }

        self.apply_planned_order(plan, out_scope, order)
    }

    fn bind_select_from(&mut self, from: &[TableWithJoins]) -> exn::Result<BoundSelect, SqlError> {
        let mut iter = from.iter();
        let Some(first) = iter.next() else {
            return Ok((
                LogicalPlan::EmptyRelation {
                    produce_one_row: true,
                    schema: Schema::empty(),
                },
                BindScope::default(),
            ));
        };
        let (mut acc_plan, mut acc_scope) = self.bind_table_with_joins(first)?;
        for next_twj in iter {
            if super::join::is_unnest(&next_twj.relation) {
                (acc_plan, acc_scope) =
                    self.bind_table_unnest(acc_plan, acc_scope, &next_twj.relation)?;
                (acc_plan, acc_scope) = self.bind_joins(acc_plan, acc_scope, &next_twj.joins)?;
                continue;
            }
            let (r_plan, r_scope) = if is_lateral(&next_twj.relation) {
                self.outer_scopes.push(acc_scope.clone());
                let bound = self.bind_table_with_joins(next_twj);
                self.outer_scopes.pop();
                bound?
            } else {
                self.bind_table_with_joins(next_twj)?
            };
            (acc_plan, acc_scope) = self.apply_join(
                acc_plan,
                acc_scope,
                r_plan,
                r_scope,
                JoinType::Cross,
                &JoinConstraint::None,
            )?;
        }
        Ok((acc_plan, acc_scope))
    }

    fn bind_select_projection(
        &self,
        projection: &[SelectItem],
        from_scope: &BindScope,
    ) -> exn::Result<(Vec<Expr>, SelectAliases), SqlError> {
        let mut proj_exprs = Vec::new();
        let mut aliases = SelectAliases::new();
        if projection.is_empty() {
            return Ok((
                self.expand_wildcard(from_scope, None, &Default::default(), &mut aliases)?,
                aliases,
            ));
        }
        for item in projection {
            match item {
                SelectItem::UnnamedExpr(e) => {
                    let expr = self.bind_expr(e, from_scope)?;
                    fn source_name(scope: &BindScope, id: goose_ir::ColumnId) -> Option<&str> {
                        scope
                            .cols
                            .iter()
                            .find(|column| column.id == id)
                            .map(|column| column.orig_name.as_str())
                    }
                    let name = match &expr {
                        Expr::Column { id, .. } => source_name(from_scope, *id),
                        Expr::OuterColumn { id, depth, .. } => self
                            .outer_scopes
                            .iter()
                            .rev()
                            .nth(depth.saturating_sub(1))
                            .and_then(|scope| source_name(scope, *id)),
                        _ => None,
                    }
                    .or(match e {
                        SqlExpr::Identifier(id) => Some(id.value.as_str()),
                        SqlExpr::CompoundIdentifier(ids) => ids.last().map(|id| id.value.as_str()),
                        _ => None,
                    });
                    proj_exprs.push(match name {
                        Some(n) => alias_if_renamed(expr, n),
                        None => expr,
                    });
                }
                SelectItem::ExprWithAlias { expr, alias } => {
                    let ir = self.bind_expr(expr, from_scope)?;
                    let name = declared_name(alias);
                    aliases.push((name.clone(), ir.clone()));
                    proj_exprs.push(ir.alias(name));
                }
                SelectItem::Wildcard(opts) => {
                    proj_exprs.extend(self.expand_wildcard(
                        from_scope,
                        None,
                        opts,
                        &mut aliases,
                    )?);
                }
                SelectItem::QualifiedWildcard(kind, opts) => {
                    let SelectItemQualifiedWildcardKind::ObjectName(name) = kind else {
                        exn::bail!(SqlError::invalid_sql(
                            "Expected a table qualifier for wildcard"
                        ));
                    };
                    proj_exprs.extend(self.expand_wildcard(
                        from_scope,
                        Some(&ident_parts(name)),
                        opts,
                        &mut aliases,
                    )?);
                }
                SelectItem::ExprWithAliases { .. } => {
                    exn::bail!(SqlError::invalid_sql(
                        "Multi-alias projections are not supported"
                    ));
                }
            }
        }
        Ok((proj_exprs, aliases))
    }

    fn bind_where_filter(
        &self,
        plan: LogicalPlan,
        selection: &SqlExpr,
        from_scope: &BindScope,
        aliases: &SelectAliases,
    ) -> exn::Result<LogicalPlan, SqlError> {
        let pred = self.bind_expr_with_aliases(selection, from_scope, aliases)?;
        reject_unnest(&pred, "WHERE")?;
        if pred.contains_aggregate() {
            exn::bail!(SqlError::invalid_sql(
                "Aggregate functions are not allowed in WHERE"
            ));
        }
        if pred.contains_grouping() {
            exn::bail!(SqlError::invalid_sql("GROUPING is not allowed in WHERE"));
        }
        if pred.contains_window() {
            exn::bail!(SqlError::invalid_sql(
                "Window functions are not allowed in WHERE"
            ));
        }
        Ok(LogicalPlan::Filter {
            input: Box::new(plan),
            predicate: pred,
        })
    }
}

fn validate_select_shape(select: &Select) -> exn::Result<bool, SqlError> {
    if select.into.is_some() {
        exn::bail!(SqlError::invalid_sql("SELECT INTO is not supported"));
    }
    let distinct = match &select.distinct {
        None | Some(ast::Distinct::All) => false,
        Some(ast::Distinct::Distinct) => true,
        Some(ast::Distinct::On(_)) => {
            exn::bail!(SqlError::invalid_sql("DISTINCT ON is not supported"));
        }
    };
    if select.top.is_some()
        || select.prewhere.is_some()
        || select.exclude.is_some()
        || select.value_table_mode.is_some()
        || select.select_modifiers.is_some()
        || !select.lateral_views.is_empty()
        || !select.connect_by.is_empty()
        || !select.cluster_by.is_empty()
        || !select.distribute_by.is_empty()
        || !select.sort_by.is_empty()
    {
        exn::bail!(SqlError::invalid_sql("Unsupported SELECT modifier"));
    }
    Ok(distinct)
}

fn validate_select_clauses(
    grouping: &Grouping,
    proj_exprs: &[Expr],
    bound_having: &Option<Expr>,
    bound_qualify: &Option<Expr>,
) -> exn::Result<(), SqlError> {
    if let Some(predicate) = bound_having {
        reject_unnest(predicate, "HAVING")?;
        if predicate.contains_window() {
            exn::bail!(SqlError::invalid_sql(
                "Window functions are not allowed in HAVING"
            ));
        }
    }
    if let Some(predicate) = bound_qualify {
        reject_unnest(predicate, "QUALIFY")?;
    }
    for expr in proj_exprs.iter().chain(bound_having).chain(bound_qualify) {
        if expr.any_expr(&mut |e| {
            matches!(e, Expr::Aggregate { args, .. }
                if args.iter().any(|a| a.contains_grouping() || a.contains_window()))
        }) {
            exn::bail!(SqlError::invalid_sql(
                "Aggregate arguments cannot contain GROUPING or window functions"
            ));
        }
        if expr.any_expr(&mut |e| {
            matches!(e, Expr::WindowFunction(w)
                if w.expressions().any(Expr::contains_window))
        }) {
            exn::bail!(SqlError::invalid_sql("Window functions cannot be nested"));
        }
        if expr.contains_grouping() && grouping.exprs.is_empty() && grouping.sets.is_none() {
            exn::bail!(SqlError::invalid_sql("GROUPING requires GROUP BY"));
        }
    }
    Ok(())
}

fn eval_usize_expr(expr: &SqlExpr) -> exn::Result<usize, SqlError> {
    match expr {
        SqlExpr::Value(v) => match &v.value {
            Value::Number(s, _) => s.parse::<usize>().map_err(|e| {
                exn::Exn::new(SqlError::invalid_sql(format!(
                    "Invalid LIMIT/OFFSET number '{s}': {e}"
                )))
            }),
            other => Err(exn::Exn::new(SqlError::invalid_sql(format!(
                "Expected integer for LIMIT/OFFSET, got {other}"
            )))),
        },
        other => Err(exn::Exn::new(SqlError::invalid_sql(format!(
            "Expected integer literal for LIMIT/OFFSET, got {other}"
        )))),
    }
}
