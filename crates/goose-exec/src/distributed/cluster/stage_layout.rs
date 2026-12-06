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
use std::sync::atomic::Ordering;

use goose_ir::JoinType;
use goose_ir::Partitioning;
use parking_lot::Mutex;

use super::stage_dag::PipelineEdge;
use super::Coordinator;
use super::FragmentSources;
use super::StageExchanges;
use super::TcpExecEnv;
use super::SHARED_EXCHANGE;
use crate::distributed::DistributedError;
use crate::operators::hash_agg::HashAggMode;
use crate::planner::properties::distribution_from_children;
use crate::planner::properties::Distribution;
use crate::planner::properties::JoinAlignment;
use crate::planner::PhysicalPlan as P;

/// Layouts of the exchange outputs selected by this execution. An inlined
/// producer has no entry: its operators are visited in the consuming fragment.
#[derive(Default)]
pub(super) struct Layouts {
    sources: Mutex<HashMap<u64, Distribution>>,
    observer: Option<crate::config::DispatchObserver>,
    execution: u64,
}

impl Layouts {
    pub(super) fn new(observer: Option<crate::config::DispatchObserver>, execution: u64) -> Self {
        Self {
            sources: Mutex::default(),
            observer,
            execution,
        }
    }

    pub(super) fn promoted(&self, id: u64) {
        self.sources.lock().insert(id, Distribution::Broadcast);
    }

    pub(super) fn publish(&self, id: u64, part: &Partitioning, plan: &P, input: Distribution) {
        let layout = if id & SHARED_EXCHANGE != 0 && matches!(input, Distribution::Hash(..)) {
            // Shared stage consumers read the bucket of the same producer shard.
            input
        } else {
            Distribution::from_partition(part, &plan.schema_ref())
        };
        self.sources.lock().insert(id, layout);
    }

    pub(super) fn check(
        &self,
        plan: &mut P,
        pipeline: &mut Option<PipelineEdge>,
        env: &TcpExecEnv<'_>,
    ) -> Result<Distribution, DistributedError> {
        self.check_fragment(plan, env.worker_addrs.len(), env.stages, &mut |input, id, partition| {
            let follows = pipeline.as_ref().is_some_and(|edge| {
                let mut found = false;
                input.visit(&mut |p| found |= matches!(p, P::ExchangeSource { exchange_id, .. } if *exchange_id == edge.exchange));
                found
            });
            let live = if follows { pipeline.take() } else { None };
            Coordinator::run_and_record_exchange(input, id, partition, None, live, None, env)?;
            Ok(())
        })
    }

    pub(super) fn check_fragment(
        &self,
        plan: &mut P,
        workers: usize,
        state: &StageExchanges<'_>,
        run: &mut impl FnMut(&P, u64, Partitioning) -> Result<(), DistributedError>,
    ) -> Result<Distribution, DistributedError> {
        if workers == 1 || FragmentSources::inspect(plan, &state.single.lock()).single {
            return Ok(Distribution::Single);
        }
        self.walk(plan, workers, &mut |input, partition, operator| {
            if cfg!(any(debug_assertions, test)) {
                return Err(DistributedError::internal(format!("{operator} requires an additional distributed exchange {partition:?}")));
            }
            let id = state.next_exchange.fetch_add(1, Ordering::Relaxed);
            if let Some(observer) = self.observer {
                (observer.emit)(observer.job, self.execution, crate::config::DispatchEvent::LayoutRepair { exchange:id, operator, required:&partition });
            }
            if matches!(partition, Partitioning::Single) {
                state.single.lock().insert(id);
            }
            // Reading a replicated source on every worker would duplicate its
            // rows during the corrective shuffle. One reader has the full input.
            if matches!(input, P::ExchangeSource { exchange_id, .. } if self.sources.lock().get(exchange_id) == Some(&Distribution::Broadcast)) {
                state.single_reader_outputs.lock().insert(id);
            }
            run(input, id, partition.clone())?;
            *input = state.source(id, input);
            self.publish(id, &partition, input, Distribution::Any);
            Ok(())
        })
    }

    #[stacksafe::stacksafe]
    fn walk(
        &self,
        plan: &mut P,
        workers: usize,
        repair: &mut impl FnMut(&mut P, Partitioning, &'static str) -> Result<(), DistributedError>,
    ) -> Result<Distribution, DistributedError> {
        if let P::ExchangeSource { exchange_id, .. } = plan {
            return self
                .sources
                .lock()
                .get(exchange_id)
                .cloned()
                .ok_or_else(|| {
                    DistributedError::internal(format!("Missing exchange layout {exchange_id}"))
                });
        }
        if matches!(plan, P::OrderedProducer { .. }) {
            return Ok(Distribution::Single);
        }
        let mut children = Vec::new();
        let mut status = Ok(());
        plan.for_each_child_mut(|p| {
            if status.is_ok() {
                status = self.walk(p, workers, repair).map(|d| children.push(d));
            }
        });
        status?;
        match plan {
            P::HashAgg {
                input,
                mode: HashAggMode::Final,
                group_exprs,
                default_groups,
                default_key_positions,
                ..
            } => {
                let part = if group_exprs.is_empty() {
                    Partitioning::Single
                } else {
                    Partitioning::Hash(
                        crate::planner::partition_keys(group_exprs, default_key_positions),
                        workers,
                    )
                };
                if !children[0].colocates(&input.schema_ref(), &part, default_groups.is_empty()) {
                    repair(input, part.clone(), "Final aggregate")?;
                    children[0] = Distribution::from_partition(&part, &input.schema_ref());
                }
            }
            P::HashJoin { .. } | P::AsofJoin { .. } => {
                let (left, right, on, broadcast_right, broadcast_left) = match plan {
                    P::HashJoin {
                        left,
                        right,
                        on,
                        join_type,
                        ..
                    } => (
                        left,
                        right,
                        on,
                        !matches!(join_type, JoinType::Full | JoinType::Right),
                        matches!(
                            join_type,
                            JoinType::Inner | JoinType::Right | JoinType::Cross
                        ),
                    ),
                    P::AsofJoin {
                        left, right, on, ..
                    } => (left, right, on, true, false),
                    _ => unreachable!(),
                };
                let l = &children[0];
                let r = &children[1];
                let broadcast = (*r == Distribution::Broadcast
                    && *l != Distribution::Broadcast
                    && broadcast_right)
                    || (*l == Distribution::Broadcast
                        && *r != Distribution::Broadcast
                        && broadcast_left);
                if !(broadcast || l == &Distribution::Single && r == &Distribution::Single) {
                    let compatible = on.iter().all(|(a, b)| {
                        a.data_type(&left.schema_ref())
                            .ok()
                            .zip(b.data_type(&right.schema_ref()).ok())
                            .is_some_and(|(a, b)| a == b)
                    });
                    let alignment = JoinAlignment::from_layouts(
                        (left, l.clone()),
                        (right, r.clone()),
                        if compatible { on } else { &[] },
                        workers,
                        true,
                    );
                    for (idx, (input, keys)) in [(left, alignment.left), (right, alignment.right)]
                        .into_iter()
                        .enumerate()
                    {
                        if let Some(keys) = keys {
                            let part = if keys.is_empty() {
                                Partitioning::Single
                            } else {
                                Partitioning::Hash(keys, workers)
                            };
                            repair(input, part.clone(), "Join")?;
                            children[idx] =
                                Distribution::from_partition(&part, &input.schema_ref());
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(distribution_from_children(plan, |i, _| children[i].clone()))
    }
}

#[cfg(test)]
mod tests {
    use goose_ir::col;
    use goose_ir::DataType;
    use goose_ir::Field;
    use goose_ir::Schema;

    use super::*;

    #[test]
    fn missing_probe_exchange_needs_the_build_key_position() {
        let schema = Schema::new(vec![Field::new("k", DataType::Int32, false)]);
        let source = |exchange_id| P::ExchangeSource {
            exchange_id,
            schema: schema.clone(),
            has_filter_or_reduction: false,
            estimated_base_rows: None,
        };
        let mut join = P::HashJoin {
            left: Box::new(source(1)),
            right: Box::new(source(2)),
            on: vec![(col("k"), col("k"))],
            join_type: JoinType::Inner,
            null_equals_null: vec![],
            output_projection: None,
            filter: None,
            build_side: Default::default(),
            schema: schema.merge(&schema),
        };
        let layouts = Layouts::default();
        let part = Partitioning::Hash(vec![col("k")], 4);
        layouts.publish(
            1,
            &Partitioning::RoundRobin(4),
            &source(1),
            Distribution::Any,
        );
        layouts.publish(2, &part, &source(2), Distribution::Any);
        let catalog = HashMap::new();
        let state = StageExchanges::new(&catalog, None);
        let mut run = |_: &P, _: u64, _: Partitioning| panic!("debug validation must not dispatch");
        let error = layouts
            .check_fragment(&mut join, 4, &state, &mut run)
            .unwrap_err();
        assert!(error
            .message
            .contains("Join requires an additional distributed exchange Hash"));
        layouts.publish(1, &part, &source(1), Distribution::Any);
        layouts
            .check_fragment(&mut join, 4, &state, &mut run)
            .unwrap();
        layouts.promoted(2);
        layouts
            .check_fragment(&mut join, 4, &state, &mut run)
            .unwrap();
    }
}
