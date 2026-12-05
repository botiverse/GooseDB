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

use std::collections::HashMap;

use goose_ir::properties::column_slot;
use goose_ir::BinaryOp;
use goose_ir::Expr;
use goose_ir::JoinType;
use goose_ir::LogicalPlan;
use goose_ir::Schema;
use goose_ir::SetOp;
use goose_ir::SourceSpan;
use goose_ir::TypeDiagnostic;

use crate::binder::scope::BindScope;
use crate::binder::SqlBinder;
use crate::error::SqlError;
use crate::syntax::ast::Query;

pub(in crate::binder) enum SubqueryOutput {
    Any,
    Single,
    /// The span is the expression compared with the NOT IN subquery.
    NonNull(Option<SourceSpan>),
}

impl SqlBinder<'_> {
    pub(in crate::binder) fn bind_expression_query(
        &self,
        query: &Query,
        scope: &BindScope,
        output: SubqueryOutput,
    ) -> exn::Result<Box<LogicalPlan>, SqlError> {
        let mut child = self.child_binder();
        child.outer_scopes.push(scope.clone());
        let mut sites = Vec::new();
        let positions = matches!(output, SubqueryOutput::NonNull(_)).then_some(&mut sites);
        let plan = child.bind_query_with_sites(query, positions)?;
        if !matches!(output, SubqueryOutput::Any) && plan.schema_ref().len() != 1 {
            exn::bail!(SqlError::invalid_sql(
                "Subquery requires exactly one output column"
            ));
        }
        if let SubqueryOutput::NonNull(compared) = output {
            let mut proof = NonNullColumns::default();
            proof
                .definitions
                .extend(child.bound_cte_refs().map(|d| (d.id, &d.plan)));
            if !proof.contains(&plan, 0) {
                let mut error = SqlError::type_mismatch("NOT IN subquery can return NULL. Filter its output with IS NOT NULL or use NOT EXISTS.");
                error.diagnostic = Some(TypeDiagnostic::NullableMembership);
                error.span = sites.first().and_then(|site| site.span);
                error.related_span = compared;
                exn::bail!(error);
            }
        }
        Ok(Box::new(plan))
    }
}

/// Binding-time proof for the one output of NOT IN. A join's schema is
/// authoritative for null extension; a nullable outer-join field stays nullable.
#[derive(Default)]
struct NonNullColumns<'a> {
    definitions: HashMap<u64, &'a LogicalPlan>,
    cte_columns: HashMap<(u64, usize), bool>,
}

impl<'a> NonNullColumns<'a> {
    #[stacksafe::stacksafe]
    fn contains(&mut self, plan: &'a LogicalPlan, slot: usize) -> bool {
        if !plan.schema_ref().field(slot).nullable {
            return true;
        }
        match plan {
            LogicalPlan::Values { rows, .. } => rows.iter().all(|row| !row[slot].is_null()),
            LogicalPlan::Filter { input, predicate } => {
                excludes_null(predicate, &input.schema_ref(), slot) || self.contains(input, slot)
            }
            LogicalPlan::Project { input, exprs, .. } => self.expression(input, &exprs[slot]),
            LogicalPlan::Aggregate {
                input,
                group_exprs,
                default_groups,
                ..
            } => group_exprs.get(slot).is_some_and(|key| {
                default_groups.iter().all(|row| !row[slot].is_null()) && self.expression(input, key)
            }),
            LogicalPlan::Join {
                left,
                right,
                join_type: JoinType::Inner,
                on,
                filter,
                schema,
            } => {
                if filter
                    .as_ref()
                    .is_some_and(|predicate| excludes_null(predicate, schema, slot))
                {
                    return true;
                }
                let left_schema = left.schema_ref();
                if slot < left_schema.len() {
                    on.iter()
                        .any(|(key, _)| column_slot(key, &left_schema) == Some(slot))
                        || self.contains(left, slot)
                } else {
                    let index = slot - left_schema.len();
                    let right_schema = right.schema_ref();
                    on.iter()
                        .any(|(_, key)| column_slot(key, &right_schema) == Some(index))
                        || self.contains(right, index)
                }
            }
            LogicalPlan::WithCtes { ctes, body } => {
                // Each binding has a distinct ID, including shadowed names.
                self.definitions
                    .extend(ctes.iter().map(|d| (d.id, &d.plan)));
                self.contains(body, slot)
            }
            LogicalPlan::CteRef { id, .. } => {
                if let Some(&known) = self.cte_columns.get(&(*id, slot)) {
                    return known;
                }
                let known = self
                    .definitions
                    .get(id)
                    .copied()
                    .is_some_and(|p| self.contains(p, slot));
                self.cte_columns.insert((*id, slot), known);
                known
            }
            LogicalPlan::SubqueryAlias { input, .. }
            | LogicalPlan::Distinct { input }
            | LogicalPlan::Limit { input, .. }
            | LogicalPlan::Sort { input, .. }
            | LogicalPlan::TopN { input, .. } => self.contains(input, slot),
            LogicalPlan::Union { inputs, .. } => inputs.iter().all(|p| self.contains(p, slot)),
            LogicalPlan::SetOperation { inputs, op, .. } => match op {
                SetOp::Intersect => inputs.iter().any(|p| self.contains(p, slot)),
                SetOp::Except => inputs.first().is_some_and(|left| self.contains(left, slot)),
            },
            _ => false,
        }
    }

    fn expression(&mut self, input: &'a LogicalPlan, expr: &Expr) -> bool {
        let mut schema = input.schema();
        expr.any_expr(&mut |e| {
            if let Some(i) = column_slot(e, &schema)
                .filter(|&i| schema.field(i).nullable && self.contains(input, i))
            {
                schema.fields[i].nullable = false;
            }
            false
        });
        !expr.nullable(&schema)
    }
}

#[stacksafe::stacksafe]
fn excludes_null(predicate: &Expr, schema: &Schema, slot: usize) -> bool {
    let is_column = |expr: &Expr| column_slot(expr, schema) == Some(slot);
    match predicate {
        Expr::IsNotNull(expr) => is_column(expr),
        Expr::BinaryExpr {
            left, op, right, ..
        } => match op {
            BinaryOp::And => {
                excludes_null(left, schema, slot) || excludes_null(right, schema, slot)
            }
            BinaryOp::Or => excludes_null(left, schema, slot) && excludes_null(right, schema, slot),
            _ if op.is_comparison() => is_column(left) || is_column(right),
            _ => false,
        },
        _ => false,
    }
}
