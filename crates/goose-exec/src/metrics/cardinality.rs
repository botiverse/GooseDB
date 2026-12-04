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
use std::fmt::Write;

use goose_ir::stats::cardinality::estimate_cardinality;
use goose_ir::LogicalPlan;
use goose_ir::StatisticsProvider;

use super::ExecutionProfile;
use super::ExecutionProfileNode;
use super::ProfileHashAggMode;
use super::ProfileOperatorKind;

/// Compare actual and estimated rows only when the operator and its input relations
/// uniquely identify both ends. Physical splits, fused operators and repeated scans
/// can otherwise assign a plausible-looking error to the wrong operator.
#[derive(Default)]
pub struct CardinalityProfile {
    estimates: HashMap<(ProfileOperatorKind, Vec<String>), Option<f64>>,
}

type Key = (ProfileOperatorKind, Vec<String>);

impl CardinalityProfile {
    pub fn new(plan: &LogicalPlan, stats: &dyn StatisticsProvider) -> Self {
        let mut result = Self::default();
        result.collect(plan, stats);
        result
    }

    #[stacksafe::stacksafe]
    fn collect(&mut self, p: &LogicalPlan, stats: &dyn StatisticsProvider) -> Vec<String> {
        use LogicalPlan as L;
        use ProfileOperatorKind as K;
        let mut sources: Vec<_> = p
            .children()
            .into_iter()
            .flat_map(|c| self.collect(c, stats))
            .collect();
        sources.sort_unstable();
        let kind = match p {
            L::TableScan(s) => {
                sources.push(s.table_name.clone());
                K::Scan {
                    table_name: s.table_name.clone(),
                }
            }
            L::Filter { .. } => K::Filter,
            L::Project { .. } => K::Project,
            L::Aggregate { .. } => K::HashAgg(ProfileHashAggMode::Single),
            L::Join { .. } => K::HashJoin,
            L::AsofJoin { .. } => K::AsofJoin,
            L::TopN { .. } => K::TopN,
            L::Sort { .. } => K::Sort,
            L::Limit { .. } => K::Limit,
            L::Distinct { .. } => K::Distinct { partial: false },
            L::Window { .. } => K::Window,
            L::Unnest { .. } => K::Unnest,
            L::Expand { .. } => K::Expand,
            L::Union { .. } => K::Union,
            L::Values { .. } => K::Values,
            L::EmptyRelation { .. } => K::EmptyRelation,
            L::SetOperation { op, .. } => match op {
                goose_ir::SetOp::Intersect => K::Intersect,
                goose_ir::SetOp::Except => K::Except,
            },
            L::CteRef { id, .. } => {
                sources.push(format!("cte:{id}"));
                return sources;
            }
            L::SubqueryAlias { .. } | L::WithCtes { .. } | L::Sink { .. } => return sources,
        };
        self.estimates
            .entry((kind, sources.clone()))
            .and_modify(|v| *v = None)
            .or_insert_with(|| Some(estimate_cardinality(p, Some(stats)).est_rows));
        sources
    }

    pub fn format(&self, profile: &ExecutionProfile) -> String {
        let mut records = vec![];
        let mut counts = HashMap::<Key, usize>::new();
        if let Some(root) = &profile.root {
            observed(
                root,
                &mut records,
                &mut counts,
                &profile.exchange_profiles,
                &mut HashMap::new(),
            );
        }
        let mut out = String::from("Cardinality estimates (optimizer rows vs observed rows)\n");
        let mut maximum: Option<f64> = None;
        let mut matched = 0;
        for (key, node) in &records {
            let actual = node.metrics.rows_out;
            let estimated = self
                .estimates
                .get(key)
                .copied()
                .flatten()
                .filter(|_| counts.get(key) == Some(&1));
            if let Some(rows) = estimated {
                let error = q_error(rows, actual as f64);
                matched += 1;
                maximum = Some(maximum.map_or(error, |m| m.max(error)));
                writeln!(out,"operator={} estimated={rows} actual={actual} q_error={error} source=logical-cardinality",node.operator).unwrap();
            } else {
                writeln!(out,"operator={} estimated=unknown actual={actual} q_error=unknown source=unmatched",node.operator).unwrap();
            }
        }
        writeln!(
            out,
            "max_q_error={} matched={matched} operators={}",
            maximum.map_or_else(|| "unknown".to_owned(), |n| n.to_string()),
            records.len()
        )
        .unwrap();
        out
    }
}

#[stacksafe::stacksafe]
fn observed<'a>(
    node: &'a ExecutionProfileNode,
    records: &mut Vec<(Key, &'a ExecutionProfileNode)>,
    counts: &mut HashMap<Key, usize>,
    stages: &'a HashMap<u64, ExecutionProfileNode>,
    visited: &mut HashMap<u64, Vec<String>>,
) -> Vec<String> {
    let mut sources: Vec<_> = node
        .children
        .iter()
        .flat_map(|c| observed(c, records, counts, stages, visited))
        .collect();
    if let ProfileOperatorKind::ExchangeSource { exchange_id } = node.kind {
        if let Some(names) = visited.get(&exchange_id) {
            sources.extend(names.iter().cloned());
        } else if let Some(stage) = stages.get(&exchange_id) {
            visited.insert(exchange_id, Vec::new());
            let names = observed(stage, records, counts, stages, visited);
            sources.extend(names.iter().cloned());
            visited.insert(exchange_id, names);
        }
    }
    if let ProfileOperatorKind::Scan { table_name } = &node.kind {
        sources.push(table_name.clone());
    }
    sources.sort_unstable();
    let kind = match &node.kind {
        ProfileOperatorKind::HashAgg(ProfileHashAggMode::Final) => {
            ProfileOperatorKind::HashAgg(ProfileHashAggMode::Single)
        }
        k => k.clone(),
    };
    let key = (kind, sources.clone());
    *counts.entry(key.clone()).or_default() += 1;
    records.push((key, node));
    sources
}

fn q_error(estimate: f64, actual: f64) -> f64 {
    if estimate == actual {
        1.
    } else {
        estimate.max(actual) / estimate.min(actual)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zero_and_symmetric_errors() {
        assert_eq!(q_error(0., 0.), 1.);
        assert_eq!(q_error(0., 3.), f64::INFINITY);
        assert_eq!(q_error(3., 0.), f64::INFINITY);
        assert_eq!(q_error(10., 20.), q_error(20., 10.));
    }
}
