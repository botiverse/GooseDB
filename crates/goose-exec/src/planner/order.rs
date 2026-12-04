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

//! Ordered limit alternatives.

use super::*;

impl PhysicalPlanner<'_> {
    #[expect(
        clippy::too_many_arguments,
        reason = "Ordered LIMIT alternatives share the input cost, required properties and memo search budget"
    )]
    pub(super) fn plan_ordered_limit(
        &self,
        child: PhysicalPlan,
        input: &LogicalPlan,
        required: &Required,
        fetch: usize,
        workers: usize,
        sizes: &mut size::PlanSizer,
        search: bool,
    ) -> PhysicalPlan {
        use size::Strategy;
        let keys = &required.order;
        let gather = required.needs_exchange(&child);
        let partial = if gather && search {
            let estimate = sizes.size(input);
            // Local K bounds transmitted rows without assuming any particular key distribution.
            // Estimates rank implementations but cannot admit an unbounded in-memory sort.
            let partial_rows = (fetch.saturating_mul(workers) as f64).min(estimate.est_rows);
            let partial_bytes = (estimate.est_bytes as f64 * partial_rows
                / estimate.est_rows.max(1.0))
            .ceil() as u64;
            let gather_safe = self
                .config
                .memory_limit_bytes
                .is_none_or(|m| m == usize::MAX)
                || sizes
                    .row_bound(input)
                    .is_some_and(|rows| rows <= fetch as u64);
            sizes.choose_cost(
                "global ordered LIMIT",
                &[
                    (
                        Strategy::GatherThenLimit,
                        gather_safe.then_some(size::Cost::movement(
                            estimate.est_bytes,
                            estimate.est_bytes,
                        )),
                    ),
                    (
                        Strategy::PartialThenGather,
                        Some(size::Cost::movement(
                            partial_bytes,
                            estimate.est_bytes.saturating_add(partial_bytes),
                        )),
                    ),
                ],
            ) == Some(Strategy::PartialThenGather)
        } else {
            gather
        };
        let bounded = |child: PhysicalPlan, sizes: &mut size::PlanSizer| {
            let strategy = sizes.ordered_limit_strategy(
                input,
                &child.schema(),
                keys,
                fetch,
                self.config,
                child.ordered_on(keys),
            );
            match strategy {
                Strategy::OrderedLimit => PhysicalPlan::Limit {
                    input: Box::new(child),
                    skip: 0,
                    fetch: Some(fetch),
                },
                Strategy::ColumnarSort => PhysicalPlan::Limit {
                    input: Box::new(child.require_order(keys)),
                    skip: 0,
                    fetch: Some(fetch),
                },
                _ => PhysicalPlan::TopN {
                    input: Box::new(child),
                    exprs: keys.clone(),
                    fetch,
                },
            }
        };
        let input = if partial {
            bounded(child, sizes)
        } else {
            child
        };
        bounded(required.enforce_distribution(input), sizes)
    }
}
