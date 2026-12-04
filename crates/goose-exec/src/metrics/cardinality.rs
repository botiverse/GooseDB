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

use goose_ir::stats::cardinality::profile_cardinalities;
use goose_ir::stats::cardinality::LogicalCardinalities;
use goose_ir::stats::Estimate;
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
    estimates: HashMap<Key, Option<Estimate<f64>>>,
    domains: HashMap<Key, usize>,
    result_rows: Option<Estimate<f64>>,
}

type Key = (ProfileOperatorKind, Vec<usize>);

// Intern row-changing subtrees. A partial aggregate pushed below a join changes
// the input of that join, even when the same tables occur on both sides.
fn output_domain(domains: &mut HashMap<Key, usize>, key: &Key) -> usize {
    use ProfileOperatorKind as K;
    if let ([child], K::Sort | K::Project | K::ExchangeSource { .. } | K::ShuffleExchange) =
        (key.1.as_slice(), &key.0)
    {
        return *child;
    }
    let next = domains.len() + 1;
    *domains.entry(key.clone()).or_insert(next)
}

impl CardinalityProfile {
    pub fn new(plan: &LogicalPlan, stats: &dyn StatisticsProvider) -> Self {
        let mut result = Self::default();
        let rows = profile_cardinalities(plan, stats);
        result.result_rows = rows.get(plan).map(|estimate| estimate.output);
        result.collect(plan, &rows);
        result
    }

    #[stacksafe::stacksafe]
    fn collect(&mut self, p: &LogicalPlan, rows: &LogicalCardinalities<'_>) -> usize {
        use LogicalPlan as L;
        use ProfileOperatorKind as K;
        let mut sources: Vec<_> = p
            .children()
            .into_iter()
            .map(|c| self.collect(c, rows))
            .collect();

        let kind = match p {
            L::TableScan(s) => K::Scan {
                table_name: s.table_name.clone(),
            },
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
            L::CteRef { id, .. } => K::CteScan { id: Some(*id) },
            L::SubqueryAlias { .. } => return sources[0],
            L::WithCtes { .. } => return *sources.last().expect("CTE body"),
            L::Sink { .. } => K::Sink,
        };
        if matches!(kind, K::HashJoin) {
            sources.sort_unstable();
        }
        let key = (kind, sources);
        let domain = output_domain(&mut self.domains, &key);
        self.estimates
            .entry(key)
            .and_modify(|v| *v = None)
            .or_insert_with(|| {
                // The source may emit a full batch before its parent enforces LIMIT.
                if matches!(p, L::TableScan(spec) if spec.limit.is_some()) {
                    None
                } else {
                    rows.get(p).map(|e| e.output)
                }
            });
        domain
    }

    pub fn format(mut self, profile: &ExecutionProfile) -> String {
        let mut records = vec![];
        let mut counts = HashMap::<Key, usize>::new();
        if let Some(root) = &profile.root {
            observed(
                root,
                &mut records,
                &mut counts,
                &profile.exchange_profiles,
                &mut HashMap::new(),
                &mut self.domains,
            );
        }
        let mut out = String::from("Cardinality estimates (optimizer rows vs observed rows)\n");
        let mut maximum: Option<f64> = None;
        let mut matched = 0;
        let mut zero_actual = 0;
        let mut bound_violations = 0;
        for (key, node) in &records {
            let actual = node.metrics.rows_out;
            zero_actual += usize::from(actual == 0);
            let estimated = self
                .estimates
                .get(key)
                .copied()
                .flatten()
                .filter(|_| counts.get(key) == Some(&1));
            // The executed root emits the query result even when physical planning
            // fuses or splits its logical operators.
            let estimated = if profile
                .root
                .as_ref()
                .is_some_and(|root| std::ptr::eq(root, *node))
            {
                self.result_rows
            } else {
                estimated
            };
            if let Some(estimate) = estimated {
                write!(out, "operator={} ", node.operator).unwrap();
                if let Some(rows) = estimate.point() {
                    let error = q_error(rows, actual as f64);
                    matched += 1;
                    maximum = Some(maximum.map_or(error, |m| m.max(error)));
                    write!(
                        out,
                        "estimated={rows} actual={actual} q_error={error} source={}",
                        estimate.source()
                    )
                    .unwrap();
                } else {
                    write!(out, "actual={actual}").unwrap();
                }
                if let Some((limit, source)) = estimate.certificate() {
                    let within = u128::from(actual) <= limit as u128;
                    bound_violations += usize::from(!within);
                    write!(
                        out,
                        " bound={limit} within_bound={within} bound_source={source}"
                    )
                    .unwrap();
                }
                out.push('\n');
            } else {
                writeln!(out,"operator={} estimated=unknown actual={actual} q_error=unknown source=unmatched",node.operator).unwrap();
            }
        }
        writeln!(out, "bound_violations={bound_violations}").unwrap();
        writeln!(
            out,
            "max_q_error={} matched={matched} operators={} zero_actual={zero_actual}",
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
    visited: &mut HashMap<u64, usize>,
    domains: &mut HashMap<Key, usize>,
) -> usize {
    use ProfileOperatorKind as K;
    let mut children: Vec<_> = node
        .children
        .iter()
        .map(|c| observed(c, records, counts, stages, visited, domains))
        .collect();
    if let K::ExchangeSource { exchange_id } = node.kind {
        if let Some(&id) = visited.get(&exchange_id) {
            children.push(id);
        } else if let Some(stage) = stages.get(&exchange_id) {
            visited.insert(exchange_id, 0);
            let id = observed(stage, records, counts, stages, visited, domains);
            visited.insert(exchange_id, id);
            children.push(id);
        }
    }
    let kind = match &node.kind {
        K::MaterializeCte { id } | K::CteScan { id } => {
            children.clear();
            K::CteScan { id: *id }
        }
        K::HashAgg(ProfileHashAggMode::Final) => K::HashAgg(ProfileHashAggMode::Single),
        k => k.clone(),
    };
    if matches!(kind, K::HashJoin) {
        children.sort_unstable();
    }
    let key = (kind, children);
    let domain = output_domain(domains, &key);
    *counts.entry(key.clone()).or_default() += 1;
    records.push((key, node));
    domain
}

fn q_error(estimate: f64, actual: f64) -> f64 {
    let (estimate, actual) = (estimate.max(1.), actual.max(1.));
    estimate.max(actual) / estimate.min(actual)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn profiles_check_certificates_independently_of_point_errors() {
        use goose_ir::stats::Provenance;
        let profile = ExecutionProfile {
            root: Some(ExecutionProfileNode {
                kind: ProfileOperatorKind::Project,
                operator: "test".into(),
                metrics: crate::metrics::MetricsSnapshot {
                    rows_out: 5,
                    ..Default::default()
                },
                rf_meta: Default::default(),
                children: Vec::new(),
            }),
            ..Default::default()
        };
        let render = |estimate| {
            CardinalityProfile {
                result_rows: Some(estimate),
                ..Default::default()
            }
            .format(&profile)
        };
        let bound = render(Estimate::Upper {
            limit: 25.,
            source: Provenance::GroupDomain,
        });
        assert!(bound.contains("actual=5 bound=25 within_bound=true"));
        assert!(bound.contains("max_q_error=unknown matched=0"));
        let capped = render(Estimate::Capped {
            point: 2.,
            point_source: Provenance::Logical,
            limit: 4.,
            limit_source: Provenance::GroupDomain,
        });
        assert!(capped.contains("estimated=2 actual=5 q_error=2.5"));
        assert!(capped.contains("bound=4 within_bound=false"));
        assert!(capped.contains("bound_violations=1"));
    }

    #[test]
    fn early_grouping_changes_join_input_domain() {
        use ProfileOperatorKind as K;
        let mut domains = HashMap::new();
        let fact = output_domain(
            &mut domains,
            &(
                K::Scan {
                    table_name: "fact".into(),
                },
                vec![],
            ),
        );
        let dimension = output_domain(
            &mut domains,
            &(
                K::Scan {
                    table_name: "dimension".into(),
                },
                vec![],
            ),
        );
        let projected = output_domain(&mut domains, &(K::Project, vec![fact]));
        let grouped = output_domain(
            &mut domains,
            &(K::HashAgg(ProfileHashAggMode::Partial), vec![fact]),
        );
        assert_eq!(fact, projected);
        let join = output_domain(&mut domains, &(K::HashJoin, vec![fact, dimension]));
        assert_ne!(
            join,
            output_domain(&mut domains, &(K::HashJoin, vec![grouped, dimension]))
        );
    }

    #[test]
    fn zero_and_symmetric_errors() {
        assert_eq!(q_error(0., 0.), 1.);
        assert_eq!(q_error(0., 3.), 3.);
        assert_eq!(q_error(3., 0.), 3.);
        assert_eq!(q_error(10., 20.), q_error(20., 10.));
    }
}
