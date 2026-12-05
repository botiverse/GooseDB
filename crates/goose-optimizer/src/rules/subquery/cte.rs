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

//! Attach correlated WITH definitions to their binding domain before lifting them.
use std::collections::HashMap;

use goose_ir::transform_expr_up;
use goose_ir::transform_plan_exprs;
use goose_ir::transform_plan_up;
use goose_ir::Expr;
use goose_ir::IrError;
use goose_ir::LogicalPlan;
use goose_ir::Schema;
use goose_ir::Transformed;

use super::dependent::DependentJoin;
use super::has_parent_reference;
use super::restore;
use super::Rewrite;
use crate::rules::bindings::wrap_filter;

struct BoundCte {
    schema: Schema,
    predicates: Vec<Expr>,
}

#[stacksafe::stacksafe]
fn bind_consumers(
    plan: LogicalPlan,
    bound: &HashMap<u64, BoundCte>,
    depth: usize,
) -> Result<LogicalPlan, IrError> {
    if bound.is_empty() {
        return Ok(plan);
    }
    Ok(transform_plan_up(plan, &mut |node| {
        if let LogicalPlan::CteRef { id, schema } = &node {
            if let Some(cte) = bound.get(id) {
                let source = LogicalPlan::CteRef {
                    id: *id,
                    schema: cte.schema.clone(),
                };
                let mut predicates = Vec::new();
                for predicate in &cte.predicates {
                    let adjusted = transform_expr_up(predicate.clone(), &mut |mut e| {
                        if let Expr::OuterColumn { depth: d, .. } = &mut e {
                            *d = depth;
                        }
                        Ok(Transformed::yes(e))
                    })?;
                    predicates.push(adjusted.data);
                }
                return Ok(Transformed::yes(restore(
                    wrap_filter(source, predicates),
                    schema.clone(),
                )));
            }
        }
        transform_plan_exprs(node, &mut |expr| {
            transform_expr_up(expr, &mut |mut e| match &mut e {
                Expr::ScalarSubquery(q)
                | Expr::Exists { subquery: q, .. }
                | Expr::InSubquery { subquery: q, .. } => {
                    **q = bind_consumers(q.take(), bound, depth + 1)?;
                    Ok(Transformed::yes(e))
                }
                _ => Ok(Transformed::no(e)),
            })
        })
    })?
    .data)
}

impl Rewrite {
    pub(super) fn lift_subquery_ctes(
        &mut self,
        plan: LogicalPlan,
        outer: &mut LogicalPlan,
        guard: Option<&Expr>,
    ) -> Result<LogicalPlan, IrError> {
        Ok(transform_plan_up(plan, &mut |mut node| {
            let LogicalPlan::WithCtes { ctes, body } = &mut node else {
                return Ok(Transformed::no(node));
            };
            let mut bound = HashMap::new();
            for mut cte in std::mem::take(ctes) {
                let definition = bind_consumers(cte.plan, &bound, 1)?;
                cte.plan = if has_parent_reference(&definition) {
                    self.share_outer(outer);
                    let source = wrap_filter(outer.clone(), guard.cloned().into_iter().collect());
                    let domain = DependentJoin::new(source, &definition, self)?;
                    let pulled = domain.eliminate(definition, self)?;
                    bound.insert(
                        cte.id,
                        BoundCte {
                            schema: pulled.plan.schema(),
                            predicates: pulled.predicates,
                        },
                    );
                    self.plan(pulled.plan)?
                } else {
                    self.plan(definition)?
                };
                self.lifted_ctes.push(cte);
            }
            self.changed = true;
            Ok(Transformed::yes(bind_consumers(body.take(), &bound, 1)?))
        })?
        .data)
    }
}
