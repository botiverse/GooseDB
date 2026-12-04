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

mod equivalent;
mod partitioned;

use std::collections::HashMap;
use std::collections::HashSet;

use goose_ir::col_ref;
use goose_ir::combine_conjunction;
use goose_ir::map_plan_children;
use goose_ir::split_conjunction;
use goose_ir::ColumnKey;
use goose_ir::Expr;
use goose_ir::JoinType;
use goose_ir::LogicalPlan;
use goose_ir::Schema;
use goose_ir::StatisticsProvider;
use goose_ir::Transformed;

use super::bindings::column_key;
use super::bindings::substitute_by_key;
use super::bindings::unalias;
use crate::cardinality::estimate_cardinality_with_ctes;
use crate::cardinality::CardinalityEstimate;
use crate::OptimizerRule;

/// Enumerates connected inner-join trees and restores the original output schema.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct JoinReorder {
    pub workers: usize,
    pub broadcast_threshold: u64,
}
#[derive(Clone, Copy)]
struct Context<'a> {
    stats: Option<&'a dyn StatisticsProvider>,
    pool: JoinReorder,
    admission: bool,
    trace: Option<&'a std::cell::RefCell<String>>,
}

impl JoinReorder {
    pub const LOCAL: Self = Self {
        workers: 1,
        broadcast_threshold: 0,
    };

    /// Optional workers are priced before the execution topology is selected.
    /// Use one connected witness for a base-table join region, without running
    /// subset search or moving a join across a materialized/preserved-side input.
    pub fn admission_shape(
        plan: &LogicalPlan,
        stats: &dyn StatisticsProvider,
    ) -> Option<LogicalPlan> {
        Self::admission_shape_with_trace(plan, stats, None)
    }

    pub fn admission_shape_with_trace(
        plan: &LogicalPlan,
        stats: &dyn StatisticsProvider,
        trace: Option<&std::cell::RefCell<String>>,
    ) -> Option<LogicalPlan> {
        let mut root = plan;
        while !matches!(root, LogicalPlan::Join { .. }) {
            let children = root.children();
            let [child] = children.as_slice() else {
                return None;
            };
            root = child;
        }
        if !matches!(
            root,
            LogicalPlan::Join {
                join_type: JoinType::Inner | JoinType::Cross,
                ..
            }
        ) {
            return None;
        }
        let shaped = reorder(
            plan.clone(),
            Context {
                stats: Some(stats),
                pool: Self::LOCAL,
                admission: true,
                trace,
            },
            &HashMap::new(),
            &HashMap::new(),
        )
        .ok()?;
        if !shaped.transformed {
            return None;
        }
        super::projection_pruning::FinalProjectionPruning
            .optimize(shaped.data)
            .ok()
            .map(|(p, _)| p)
    }
}

impl OptimizerRule for JoinReorder {
    fn name(&self) -> &'static str {
        "JoinReorder"
    }

    fn optimize(&self, plan: LogicalPlan) -> Result<(LogicalPlan, bool), goose_ir::IrError> {
        self.optimize_with_stats(plan, None)
    }

    fn optimize_with_stats(
        &self,
        plan: LogicalPlan,
        stats: Option<&dyn StatisticsProvider>,
    ) -> Result<(LogicalPlan, bool), goose_ir::IrError> {
        self.search(plan, stats, None)
    }
}

impl JoinReorder {
    pub(crate) fn search(
        &self,
        plan: LogicalPlan,
        stats: Option<&dyn StatisticsProvider>,
        trace: Option<&std::cell::RefCell<String>>,
    ) -> Result<(LogicalPlan, bool), goose_ir::IrError> {
        let result = reorder(
            plan,
            Context {
                stats,
                pool: *self,
                admission: false,
                trace,
            },
            &HashMap::new(),
            &HashMap::new(),
        )?;
        Ok((result.data, result.transformed))
    }
}

fn reorder(
    mut plan: LogicalPlan,
    cx: Context,
    cte_plans: &HashMap<u64, &LogicalPlan>,
    cte_ests: &HashMap<u64, CardinalityEstimate>,
) -> Result<Transformed<LogicalPlan>, goose_ir::IrError> {
    let stats = cx.stats;
    match &mut plan {
        LogicalPlan::WithCtes { ctes, body } => {
            let mut changed = false;
            let mut scoped_plans = cte_plans.clone();
            let mut scoped_ests = cte_ests.clone();
            for cte in ctes {
                let r = reorder(cte.plan.take(), cx, &scoped_plans, &scoped_ests)?;
                changed |= r.transformed;
                let est = estimate_cardinality_with_ctes(&r.data, stats, &scoped_ests, |id| {
                    scoped_plans.get(&id).copied()
                });
                scoped_ests.insert(cte.id, est);
                cte.plan = r.data;
                scoped_plans.insert(cte.id, &cte.plan);
            }
            let result = reorder(body.take(), cx, &scoped_plans, &scoped_ests)?;
            changed |= result.transformed;
            **body = result.data;
            Ok(Transformed {
                data: plan,
                transformed: changed,
            })
        }
        LogicalPlan::Join {
            join_type: JoinType::Inner | JoinType::Cross,
            ..
        } => reorder_component(plan, cx, cte_plans, cte_ests),
        _ => map_plan_children(plan, |child| reorder(child, cx, cte_plans, cte_ests)),
    }
}

#[derive(Clone)]
struct EquiEdge {
    left_leaf: usize,
    right_leaf: usize,
    left_expr: Expr,
    right_expr: Expr,
}

/// Returns a column remapping if `Project` only renames, reorders, or subsets bare columns from
/// its input schema without computing derived expressions or duplicating keys.
fn trivial_project_map(
    exprs: &[Expr],
    schema: &Schema,
    input_schema: &Schema,
) -> Option<HashMap<ColumnKey, Expr>> {
    if exprs.len() != schema.len() {
        return None;
    }
    let mut map = HashMap::with_capacity(exprs.len());
    for (expr, field) in exprs.iter().zip(&schema.fields) {
        let in_idx = goose_ir::properties::column_slot(unalias(expr), input_schema)?;
        let target = col_ref(input_schema.field(in_idx));
        if map.insert(field.key(), target).is_some() {
            return None;
        }
    }
    Some(map)
}

fn rewrite_with_map(expr: &Expr, remap: &HashMap<ColumnKey, Expr>) -> Expr {
    substitute_by_key(expr.clone(), remap, false)
}

fn collect_inner_component_refs<'a>(
    plan: &'a LogicalPlan,
    leaves: &mut Vec<&'a LogicalPlan>,
    raw_on: &mut Vec<(Expr, Expr)>,
    raw_filters: &mut Vec<Expr>,
) -> Option<HashMap<ColumnKey, Expr>> {
    match plan {
        LogicalPlan::Join {
            left,
            right,
            join_type: JoinType::Inner | JoinType::Cross,
            on,
            filter,
            ..
        } => {
            let mut child = |p: &'a LogicalPlan| {
                collect_inner_component_refs(p, leaves, raw_on, raw_filters).unwrap_or_else(|| {
                    leaves.push(p);
                    HashMap::new()
                })
            };
            let mut remap = child(left);
            let right_map = child(right);
            remap.extend(right_map);
            raw_on.extend(
                on.iter()
                    .map(|(l, r)| (rewrite_with_map(l, &remap), rewrite_with_map(r, &remap))),
            );
            if let Some(f) = filter {
                raw_filters.push(rewrite_with_map(f, &remap));
            }
            Some(remap)
        }
        LogicalPlan::Project {
            input,
            exprs,
            schema,
        } => {
            let mapping = trivial_project_map(exprs, schema, &input.schema_ref())?;
            let child = collect_inner_component_refs(input, leaves, raw_on, raw_filters)?;
            Some(
                mapping
                    .into_iter()
                    .map(|(key, expr)| (key, rewrite_with_map(&expr, &child)))
                    .collect(),
            )
        }
        _ => None,
    }
}

fn is_connected(num_leaves: usize, edges: &[EquiEdge]) -> bool {
    if num_leaves <= 1 {
        return true;
    }
    let mut visited = vec![false; num_leaves];
    let mut stack = vec![0usize];
    visited[0] = true;
    let mut seen = 1usize;
    while let Some(u) = stack.pop() {
        for edge in edges {
            let next = if edge.left_leaf == u {
                Some(edge.right_leaf)
            } else if edge.right_leaf == u {
                Some(edge.left_leaf)
            } else {
                None
            };
            if let Some(v) = next {
                if !visited[v] {
                    visited[v] = true;
                    seen += 1;
                    stack.push(v);
                }
            }
        }
    }
    seen == num_leaves
}

fn single_owner_leaf(expr: &Expr, owners: &HashMap<ColumnKey, usize>) -> Option<usize> {
    if let Some(key) = column_key(expr) {
        return owners.get(&key).copied();
    }
    let mut refs = HashSet::new();
    expr.referenced_column_keys(&mut refs);
    let mut refs = refs.iter();
    let owner = owners.get(refs.next()?)?;
    refs.all(|key| owners.get(key) == Some(owner))
        .then_some(*owner)
}

fn leaf_sources<'a>(
    leaf: &'a LogicalPlan,
    stats: Option<&dyn StatisticsProvider>,
    base: f64,
) -> (&'a str, &'static str, &'static str) {
    let table = admission_leaf(leaf).unwrap_or("<subplan>");
    let mut source = leaf;
    let mut filters = Vec::new();
    loop {
        match source {
            LogicalPlan::Filter { input, predicate } => {
                filters.push(predicate.clone());
                source = input;
            }
            LogicalPlan::Project { input, .. } | LogicalPlan::SubqueryAlias { input, .. } => {
                source = input
            }
            _ => break,
        }
    }
    let LogicalPlan::TableScan(scan) = source else {
        return (table, "derived:subplan", "derived:logical-cardinality");
    };
    let base_source = stats
        .filter(|s| {
            s.table_stats(&scan.table_name)
                .and_then(|t| t.num_rows)
                .is_some()
        })
        .map_or("default:base-rows", |s| {
            s.statistics_source(&scan.table_name)
        });
    filters.extend_from_slice(&scan.filters);
    if filters.is_empty() {
        return (table, base_source, base_source);
    }
    let (_, rows) = goose_ir::stats::filter_domains(
        &filters,
        Some((scan, base)),
        |name| stats?.column_stats(&scan.table_name, name),
        |name| stats?.column_distinct_count(&scan.table_name, name),
    );
    (table, base_source, rows)
}

fn reorder_component(
    orig_plan: LogicalPlan,
    cx: Context,
    cte_plans: &HashMap<u64, &LogicalPlan>,
    cte_ests: &HashMap<u64, CardinalityEstimate>,
) -> Result<Transformed<LogicalPlan>, goose_ir::IrError> {
    use std::fmt::Write;
    let stats = cx.stats;
    let report = |write: &dyn Fn(&mut String)| {
        if let Some(trace) = cx.trace {
            write(&mut trace.borrow_mut());
        }
    };
    let orig_schema = orig_plan.schema();
    let mut leaf_refs = Vec::new();
    let mut raw_on = Vec::new();
    let mut raw_filter_refs = Vec::new();
    let root_remap = collect_inner_component_refs(
        &orig_plan,
        &mut leaf_refs,
        &mut raw_on,
        &mut raw_filter_refs,
    )
    .expect("root is an inner or cross join");
    if cx.admission
        && (!(3..=12).contains(&leaf_refs.len())
            || leaf_refs.iter().any(|p| admission_leaf(p).is_none()))
    {
        report(&|out| out.push_str("join path=abandoned reason=admission constraints\n"));
        return Ok(Transformed::no(orig_plan));
    }
    let (mut edges, allow_equivalents) = {
        // A different split can expose a fallible residual or key to previously
        // unmatched rows. Preserve that evaluation domain.
        if raw_filter_refs.iter().any(|e| !e.is_infallible())
            || raw_on
                .iter()
                .any(|(l, r)| !l.is_infallible() || !r.is_infallible())
        {
            report(&|out| out.push_str("join path=abandoned reason=fallible join expression\n"));
            return map_plan_children(orig_plan, |child| reorder(child, cx, cte_plans, cte_ests));
        }
        // Require pairwise-disjoint leaf ColumnKeys (ColumnIds when bound) so references never
        // collide.
        let mut owners = HashMap::new();
        for (i, leaf) in leaf_refs.iter().enumerate() {
            for field in &leaf.schema_ref().fields {
                if owners.insert(field.key(), i).is_some() {
                    report(&|out| {
                        out.push_str("join path=abandoned reason=ambiguous column ownership\n")
                    });
                    return map_plan_children(orig_plan, |child| {
                        reorder(child, cx, cte_plans, cte_ests)
                    });
                }
            }
        }
        // Map each equijoin pair to its two distinct owner leaves
        let mut edges = Vec::with_capacity(raw_on.len());
        for (l_expr, r_expr) in raw_on {
            let Some(lo) = single_owner_leaf(&l_expr, &owners) else {
                report(&|out| out.push_str("join path=abandoned reason=key ownership\n"));
                return map_plan_children(orig_plan, |child| {
                    reorder(child, cx, cte_plans, cte_ests)
                });
            };
            let Some(ro) = single_owner_leaf(&r_expr, &owners) else {
                report(&|out| out.push_str("join path=abandoned reason=key ownership\n"));
                return map_plan_children(orig_plan, |child| {
                    reorder(child, cx, cte_plans, cte_ests)
                });
            };
            if lo == ro {
                report(&|out| out.push_str("join path=abandoned reason=key ownership\n"));
                return map_plan_children(orig_plan, |child| {
                    reorder(child, cx, cte_plans, cte_ests)
                });
            }
            edges.push(EquiEdge {
                left_leaf: lo,
                right_leaf: ro,
                left_expr: l_expr,
                right_expr: r_expr,
            });
        }
        if edges.is_empty() || !is_connected(leaf_refs.len(), &edges) {
            report(&|out| out.push_str("join path=abandoned reason=disconnected equijoin graph\n"));
            return map_plan_children(orig_plan, |child| reorder(child, cx, cte_plans, cte_ests));
        }
        debug_assert!(raw_filter_refs.iter().all(|f| {
            let mut refs = HashSet::new();
            f.referenced_column_keys(&mut refs);
            refs.iter().all(|key| owners.contains_key(key))
        }));
        (edges, raw_filter_refs.is_empty())
    };
    let mut raw_filters = raw_filter_refs
        .into_iter()
        .flat_map(split_conjunction)
        .collect();
    let leaves = leaf_refs
        .into_iter()
        .map(|leaf| reorder(leaf.clone(), cx, cte_plans, cte_ests).map(|r| r.data))
        .collect::<Result<Vec<_>, _>>()?;
    let ests = leaves
        .iter()
        .map(|l| {
            estimate_cardinality_with_ctes(l, stats, cte_ests, |id| cte_plans.get(&id).copied())
        })
        .collect::<Vec<_>>();
    report(&|out| {
        let path = if leaves.len() == 2 {
            "two-table"
        } else if cx.admission {
            "admission"
        } else if leaves.len() <= 12 {
            "dynamic-programming"
        } else {
            "greedy"
        };
        let component = out
            .lines()
            .filter(|line| line.starts_with("join component="))
            .count();
        writeln!(
            out,
            "join component={component} path={path} leaves={}",
            leaves.len()
        )
        .unwrap();
        for (i, (leaf, est)) in leaves.iter().zip(&ests).enumerate() {
            let (table, base, rows) = leaf_sources(leaf, stats, est.base_rows);
            writeln!(
                out,
                "leaf id={i} table={table} base={} rows={} base_source={base} rows_source={rows}",
                est.base_rows, est.est_rows
            )
            .unwrap();
        }
        for edge in &edges {
            let domain = |i: usize, expr: &Expr| {
                stats
                    .and_then(|s| {
                        goose_ir::stats::cardinality::key_domain(&leaves[i], expr, s, cte_plans)
                    })
                    .map_or_else(|| "unknown(default)".to_owned(), |n| n.to_string())
            };
            writeln!(
                out,
                "edge left={} right={} keys={}={} ndv_left={} ndv_right={}",
                edge.left_leaf,
                edge.right_leaf,
                edge.left_expr,
                edge.right_expr,
                domain(edge.left_leaf, &edge.left_expr),
                domain(edge.right_leaf, &edge.right_expr)
            )
            .unwrap();
            // Only base scans and row-preserving or row-reducing wrappers inherit
            // their source table's guaranteed row cap. Filters can only lower it.
            fn upper(mut plan: &LogicalPlan, stats: &dyn StatisticsProvider) -> Option<u64> {
                loop {
                    match plan {
                        LogicalPlan::Project { input, .. }
                        | LogicalPlan::Filter { input, .. }
                        | LogicalPlan::SubqueryAlias { input, .. } => plan = input,
                        LogicalPlan::TableScan(scan) => {
                            return stats.row_count_upper_bound(&scan.table_name)
                        }
                        _ => return None,
                    }
                }
            }
            if let Some(s) = stats {
                let upper = upper(&leaves[edge.left_leaf], s)
                    .zip(upper(&leaves[edge.right_leaf], s))
                    .map(|(a, b)| u128::from(a) * u128::from(b));
                if let Some(hi) = upper {
                    writeln!(
                        out,
                        "join_bound left={} right={} upper={hi} source=bound:input-row-product",
                        edge.left_leaf, edge.right_leaf
                    )
                    .unwrap();
                }
            }
        }
    });
    let tree = if let [l, r] = ests.as_slice() {
        // Both orientations produce the same join cardinality. The local cost
        // charges more per build row; network search starts at three leaves.
        let (probe, build) = if l.est_rows < r.est_rows {
            (1, 0)
        } else {
            (0, 1)
        };
        Some(JoinTree::join(JoinTree::Leaf(probe), JoinTree::Leaf(build)))
    } else if cx.admission {
        if allow_equivalents {
            equivalent::prepare_bases(&leaves, &mut edges, Some(&ests));
        }
        admission_tree(&leaves, &ests, &edges)
    } else if leaves.len() <= 12 {
        let alternatives = if allow_equivalents {
            equivalent::bases(&leaves, &mut edges)
        } else {
            Vec::new()
        };
        let mut graphs: Vec<_> = std::iter::once(std::mem::take(&mut edges))
            .chain(alternatives)
            .enumerate()
            .map(|(i, basis)| {
                let discounts = composite_discounts(&leaves, &ests, &basis, stats, cte_plans);
                report(&|out| {
                    for factor in &discounts {
                        writeln!(
                            out,
                            "factor basis={i} mask={} multiplier={} source={}",
                            factor.pair, factor.factor, factor.source
                        )
                        .unwrap();
                    }
                });
                let (neighbors, rows) = subset_estimates(&ests, &basis, &discounts);
                (basis, neighbors, rows)
            })
            .collect();
        // Subsets shared by equivalent bases must carry the same fanout estimate.
        // This also prices the smaller dimension-first join output before its exchange.
        let rows = if graphs.len() == 1 {
            std::mem::take(&mut graphs[0].2)
        } else {
            equivalent::common_rows(&graphs)
        };
        report(&|out| {
            for (mask, estimate) in rows.iter().enumerate().skip(1) {
                let rule = if mask.is_power_of_two() {
                    let i = mask.trailing_zeros() as usize;
                    leaf_sources(&leaves[i], stats, ests[i].base_rows).2
                } else if !graphs
                    .iter()
                    .any(|(_, neighbors, _)| equivalent::reachable(mask, neighbors))
                {
                    "unreachable:disconnected"
                } else if mask.count_ones() == 2 {
                    let mut sides = (0..leaves.len()).filter(|i| mask & (1 << i) != 0);
                    let a = ests[sides.next().unwrap()];
                    let b = ests[sides.next().unwrap()];
                    if *estimate == uniform_join_estimate(a, b) {
                        "default:uniform-join"
                    } else {
                        "derived:join-factors"
                    }
                } else {
                    "derived:subset-model"
                };
                let rows = if rule == "unreachable:disconnected" {
                    0.0
                } else {
                    *estimate
                };
                writeln!(out, "subset mask={mask} rows={rows} source={rule}").unwrap();
            }
        });
        let layouts = (cx.pool.workers > 1 && (3..=7).contains(&leaves.len()))
            .then(|| {
                graphs
                    .iter()
                    .map(|(basis, _, _)| partitioned::Layout::new(&leaves, basis, &rows, cx.pool))
                    .collect::<Option<Vec<_>>>()
            })
            .flatten();
        let mut best = None;
        for (i, (basis, neighbors, _)) in graphs.into_iter().enumerate() {
            // Price every equivalent basis in the same units. An unproved layout
            // falls back to row costs for the entire equivalence class.
            let candidate = match &layouts {
                Some(layouts) => partitioned::search::<4>(&neighbors, &rows, Some(&layouts[i])),
                None => partitioned::search::<1>(&neighbors, &rows, None),
            };
            report(&|out| {
                if let Some((tree, cost)) = &candidate {
                    writeln!(out, "candidate basis={i} tree={tree} cost={cost}").unwrap();
                }
            });
            if let Some((tree, cost)) =
                candidate.filter(|(_, cost)| best.as_ref().is_none_or(|(_, old)| cost < old))
            {
                best = Some((tree, cost));
                edges = basis;
            }
        }
        best.map(|(tree, _)| tree)
    } else {
        greedy_tree(&ests, &edges, cx.trace)
    };
    let Some(tree) = tree else {
        report(&|out| out.push_str("join path=abandoned reason=no legal tree\n"));
        return map_plan_children(orig_plan, |child| reorder(child, cx, cte_plans, cte_ests));
    };
    let chosen = cx.trace.map(|_| tree.to_string());
    let mut available = leaves.into_iter().map(Some).collect::<Vec<_>>();
    let (plan, _) = tree.build(&mut available, &edges, &mut raw_filters);
    if !raw_filters.is_empty() {
        report(&|out| out.push_str("join path=abandoned reason=unplaced residual\n"));
        return map_plan_children(orig_plan, |child| reorder(child, cx, cte_plans, cte_ests));
    }
    if let Some(chosen) = chosen {
        report(&|out| {
            writeln!(out, "chosen tree={chosen}").unwrap();
        });
    }
    let plan = if root_remap.is_empty() && plan.schema() == orig_schema {
        plan
    } else {
        let exprs = orig_schema
            .fields
            .iter()
            .map(|f| {
                let base = root_remap
                    .get(&f.key())
                    .cloned()
                    .unwrap_or_else(|| col_ref(f));
                if base.output_name() == f.name {
                    base
                } else {
                    base.alias(&f.name)
                }
            })
            .collect();
        LogicalPlan::Project {
            input: Box::new(plan),
            exprs,
            schema: orig_schema,
        }
    };
    Ok(Transformed {
        transformed: plan != orig_plan,
        data: plan,
    })
}

enum JoinTree {
    Leaf(usize),
    Join(Box<Self>, Box<Self>),
}

impl std::fmt::Display for JoinTree {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Leaf(n) => write!(f, "{n}"),
            Self::Join(l, r) => write!(f, "({l},{r})"),
        }
    }
}

impl JoinTree {
    fn join(l: Self, r: Self) -> Self {
        Self::Join(Box::new(l), Box::new(r))
    }

    fn build(
        self,
        leaves: &mut [Option<LogicalPlan>],
        edges: &[EquiEdge],
        filters: &mut Vec<Expr>,
    ) -> (LogicalPlan, HashSet<usize>) {
        let (l, r) = match self {
            Self::Leaf(i) => return (leaves[i].take().unwrap(), HashSet::from([i])),
            Self::Join(l, r) => (l, r),
        };
        let (left, mut left_group) = l.build(leaves, edges, filters);
        let (right, right_group) = r.build(leaves, edges, filters);
        let schema = left.schema().merge(&right.schema_ref());
        let mut on = Vec::new();
        for e in edges {
            if left_group.contains(&e.left_leaf) && right_group.contains(&e.right_leaf) {
                on.push((e.left_expr.clone(), e.right_expr.clone()));
            } else if left_group.contains(&e.right_leaf) && right_group.contains(&e.left_leaf) {
                on.push((e.right_expr.clone(), e.left_expr.clone()));
            }
        }
        left_group.extend(right_group);
        let (ready, remaining) = std::mem::take(filters).into_iter().partition(|f: &Expr| {
            let mut refs = HashSet::new();
            f.referenced_column_keys(&mut refs);
            refs.iter().all(|c| schema.index_of_key(c).is_some())
        });
        *filters = remaining;
        (
            LogicalPlan::Join {
                left: Box::new(left),
                right: Box::new(right),
                join_type: JoinType::Inner,
                on,
                filter: combine_conjunction(ready),
                schema,
            },
            left_group,
        )
    }
}

struct PairFactor {
    pair: usize,
    left_leaf: usize,
    right_leaf: usize,
    factor: f64,
    source: &'static str,
    fanout_key_cols: Option<(ColumnKey, ColumnKey)>,
}

fn bare_column_key(expr: &Expr) -> Option<ColumnKey> {
    column_key(unalias(expr))
}

/// Returns `true` when `set` contains an alternative path between `pf.left_leaf` and
/// `pf.right_leaf` that constrains both endpoints on columns distinct from the single M:N key
/// `(ki, kj)` — i.e., a true multi-key join cycle rather than a redundant equivalence triangle.
fn has_independent_cycle(set: usize, pf: &PairFactor, edges: &[EquiEdge]) -> bool {
    let mut visited = 1usize << pf.left_leaf;
    let target = 1usize << pf.right_leaf;
    let mut changed = true;
    while changed {
        changed = false;
        for e in edges {
            if (e.left_leaf == pf.left_leaf && e.right_leaf == pf.right_leaf)
                || (e.left_leaf == pf.right_leaf && e.right_leaf == pf.left_leaf)
            {
                continue;
            }
            if set & (1 << e.left_leaf) == 0 || set & (1 << e.right_leaf) == 0 {
                continue;
            }
            if let Some((ref ki, ref kj)) = pf.fanout_key_cols {
                let touches_same_left = (e.left_leaf == pf.left_leaf
                    && bare_column_key(&e.left_expr).as_ref() == Some(ki))
                    || (e.right_leaf == pf.left_leaf
                        && bare_column_key(&e.right_expr).as_ref() == Some(ki));
                let touches_same_right = (e.left_leaf == pf.right_leaf
                    && bare_column_key(&e.left_expr).as_ref() == Some(kj))
                    || (e.right_leaf == pf.right_leaf
                        && bare_column_key(&e.right_expr).as_ref() == Some(kj));
                if touches_same_left || touches_same_right {
                    continue;
                }
            }
            if visited & (1 << e.left_leaf) != 0 && visited & (1 << e.right_leaf) == 0 {
                visited |= 1 << e.right_leaf;
                changed = true;
            } else if visited & (1 << e.right_leaf) != 0 && visited & (1 << e.left_leaf) == 0 {
                visited |= 1 << e.left_leaf;
                changed = true;
            }
        }
        if visited & target != 0 {
            return true;
        }
    }
    false
}

fn uniform_join_estimate(ei: CardinalityEstimate, ej: CardinalityEstimate) -> f64 {
    let uniform_sel = (ei.est_rows / ei.base_rows.max(1.)).clamp(1e-6, 1.)
        * (ej.est_rows / ej.base_rows.max(1.)).clamp(1e-6, 1.);
    (ei.base_rows.max(ej.base_rows) * uniform_sel).max(1.)
}

fn fk_or_mn_pair_factor(
    (i, j): (usize, usize),
    (left, right): (&LogicalPlan, &LogicalPlan),
    (ei, ej): (CardinalityEstimate, CardinalityEstimate),
    (l, r): (&Expr, &Expr),
    single_key_cols: Option<(ColumnKey, ColumnKey)>,
    stats: &dyn StatisticsProvider,
    cte_refs: &HashMap<u64, &LogicalPlan>,
) -> Option<PairFactor> {
    let uniform = uniform_join_estimate(ei, ej);
    if let Some(fk) = crate::cardinality::foreign_key_estimate_with_ctes(
        (left, l, ei),
        (right, r, ej),
        uniform,
        stats,
        cte_refs,
    )
    .or_else(|| {
        crate::cardinality::foreign_key_estimate_with_ctes(
            (right, r, ej),
            (left, l, ei),
            uniform,
            stats,
            cte_refs,
        )
    }) {
        let factor = (fk / uniform).clamp(0.05, 20.0);
        return ((factor - 1.0).abs() > 1e-3).then_some(PairFactor {
            pair: (1usize << i) | (1usize << j),
            left_leaf: i,
            right_leaf: j,
            factor,
            source: "derived:key-domain",
            fanout_key_cols: None,
        });
    }
    // Model single-key M:N non-unique joins (e.g., fact-to-fact on item_sk or
    // date_dim self-join on week_seq) so the DP does not treat an unconstrained
    // M:N join as a 1:1 PK-FK join and delay a cycle-closing dimension key.
    let left_domain = goose_ir::stats::cardinality::key_domain(left, l, stats, cte_refs)?;
    let right_domain = goose_ir::stats::cardinality::key_domain(right, r, stats, cte_refs)?;
    let a = left_domain.costing_value()? as f64;
    let b = right_domain.costing_value()? as f64;
    if a * 2.0 < ei.base_rows && b * 2.0 < ej.base_rows {
        let fanout = ei.base_rows.min(ej.base_rows) / a.max(b).max(1.0);
        // Marginal upper bounds do not measure the occupied domain. Keep the
        // conservative cap for them but use observed domains for M:N fanout.
        let measured = |domain: goose_ir::stats::Estimate<u64>| {
            matches!(
                domain.provenance,
                goose_ir::stats::Provenance::Exact(_) | goose_ir::stats::Provenance::Sketch { .. }
            )
        };
        let bounds = |plan, key| {
            let (table, col) = goose_ir::stats::cardinality::source_column(plan, key)?;
            let s = stats.column_stats(table, &col)?;
            Some((s.min_value?, s.max_value?))
        };
        let overlap = bounds(left, l)
            .zip(bounds(right, r))
            .is_some_and(|((a, b), (c, d))| {
                a.sql_partial_cmp(&d).is_some_and(|o| o.is_le())
                    && c.sql_partial_cmp(&b).is_some_and(|o| o.is_le())
            });
        const UNVERIFIED_FANOUT_CAP: f64 = 1000.;
        let mn = if measured(left_domain) && measured(right_domain) && overlap {
            fanout
        } else {
            fanout.min(UNVERIFIED_FANOUT_CAP)
        };
        return (mn > 1.05).then_some(PairFactor {
            pair: (1usize << i) | (1usize << j),
            left_leaf: i,
            right_leaf: j,
            factor: mn,
            source: "derived:key-domain",
            fanout_key_cols: single_key_cols,
        });
    }
    None
}

fn multi_key_pair_factor(
    (i, j): (usize, usize),
    (left, right): (&LogicalPlan, &LogicalPlan),
    (ei, ej): (CardinalityEstimate, CardinalityEstimate),
    keys: &[(&Expr, &Expr)],
    stats: &dyn StatisticsProvider,
    cte_refs: &HashMap<u64, &LogicalPlan>,
) -> Option<PairFactor> {
    let mut domain = 1.;
    let mut used_left = HashSet::new();
    let mut used_right = HashSet::new();
    for &(l, r) in keys {
        let (Some(lk), Some(rk)) = (column_key(l), column_key(r)) else {
            return None;
        };
        if !used_left.insert(lk) || !used_right.insert(rk) {
            return None;
        }
        let a = crate::cardinality::key_ndv_expr_with_ctes(left, l, stats, cte_refs)? as f64;
        let b = crate::cardinality::key_ndv_expr_with_ctes(right, r, stats, cte_refs)? as f64;
        // Additional equalities against a near-key often check dependent
        // attributes. The usual key/foreign-key model is safer there.
        if a * 2. >= ei.base_rows || b * 2. >= ej.base_rows {
            return None;
        }
        domain *= a.max(b).max(1.);
    }
    let ratio = ei.base_rows.min(ej.base_rows) / domain;
    // Marginal estimates cannot prove independence.
    (ratio < 1.).then(|| PairFactor {
        pair: (1usize << i) | (1usize << j),
        left_leaf: i,
        right_leaf: j,
        factor: ratio.max(0.05),
        source: "derived:key-domain",
        fanout_key_cols: None,
    })
}

/// Two large inputs equated on the same key as a smaller third input can
/// multiply before the independent join keys become available. Without either
/// key's NDV, cost this avoidable intermediate at the Cartesian size. The
/// smaller input does not establish an NDV for either unjoined input.
fn unknown_fanout(
    (i, j): (usize, usize),
    key_cols: (ColumnKey, ColumnKey),
    edges: &[EquiEdge],
    estimates: &[CardinalityEstimate],
) -> Option<PairFactor> {
    let smaller = estimates[i].base_rows.min(estimates[j].base_rows);
    let shares_key = |leaf, expr: &Expr, other: usize| {
        if other == i || other == j || estimates[other].base_rows >= smaller {
            return false;
        }
        let key = bare_column_key(expr);
        (leaf == i && key.as_ref() == Some(&key_cols.0))
            || (leaf == j && key.as_ref() == Some(&key_cols.1))
    };
    let shared = edges.iter().any(|e| {
        shares_key(e.left_leaf, &e.left_expr, e.right_leaf)
            || shares_key(e.right_leaf, &e.right_expr, e.left_leaf)
    });
    let factor = PairFactor {
        pair: (1 << i) | (1 << j),
        left_leaf: i,
        right_leaf: j,
        factor: smaller,
        source: "risk:unknown-key-multiplicity",
        fanout_key_cols: Some(key_cols),
    };
    (shared && has_independent_cycle((1 << estimates.len()) - 1, &factor, edges)).then_some(factor)
}

/// Estimate multi-column fact-to-fact discounts, single-key FK overlap adjustments, and M:N
/// non-unique join fanout factors.
fn composite_discounts(
    leaves: &[LogicalPlan],
    estimates: &[CardinalityEstimate],
    edges: &[EquiEdge],
    stats: Option<&dyn StatisticsProvider>,
    cte_plans: &HashMap<u64, &LogicalPlan>,
) -> Vec<PairFactor> {
    let Some(stats) = stats else { return vec![] };
    let mut pairs = std::collections::BTreeMap::<(usize, usize), Vec<(&Expr, &Expr)>>::new();
    for e in edges {
        let (i, j, l, r) = if e.left_leaf < e.right_leaf {
            (e.left_leaf, e.right_leaf, &e.left_expr, &e.right_expr)
        } else {
            (e.right_leaf, e.left_leaf, &e.right_expr, &e.left_expr)
        };
        pairs.entry((i, j)).or_default().push((l, r));
    }
    pairs
        .into_iter()
        .filter_map(|((i, j), keys)| {
            let single_key_cols = if keys.len() == 1 {
                bare_column_key(keys[0].0).zip(bare_column_key(keys[0].1))
            } else {
                None
            };
            if keys.len() == 1 {
                return fk_or_mn_pair_factor(
                    (i, j),
                    (&leaves[i], &leaves[j]),
                    (estimates[i], estimates[j]),
                    keys[0],
                    single_key_cols.clone(),
                    stats,
                    cte_plans,
                )
                .or_else(|| {
                    let (l, r) = keys[0];
                    let unknown = |leaf: usize, key: &Expr| {
                        goose_ir::stats::cardinality::key_domain(
                            &leaves[leaf],
                            key,
                            stats,
                            cte_plans,
                        )
                        .is_none()
                    };
                    if unknown(i, l) && unknown(j, r) {
                        unknown_fanout((i, j), single_key_cols?, edges, estimates)
                    } else {
                        None
                    }
                });
            }
            multi_key_pair_factor(
                (i, j),
                (&leaves[i], &leaves[j]),
                (estimates[i], estimates[j]),
                &keys,
                stats,
                cte_plans,
            )
        })
        .collect()
}

fn subset_estimates(
    ests: &[CardinalityEstimate],
    edges: &[EquiEdge],
    discounts: &[PairFactor],
) -> (Vec<usize>, Vec<f64>) {
    let size = 1usize << ests.len();
    let mut adjacency = vec![0; ests.len()];
    for edge in edges {
        adjacency[edge.left_leaf] |= 1 << edge.right_leaf;
        adjacency[edge.right_leaf] |= 1 << edge.left_leaf;
    }
    let mut neighbors = vec![0; size];
    let mut rows = vec![0.; size];
    for set in 1..size {
        let leaf = set.trailing_zeros() as usize;
        let rest = set & (set - 1);
        neighbors[set] = neighbors[rest] | adjacency[leaf];
        if rest == 0 {
            rows[set] = ests[leaf].est_rows;
            continue;
        }
        let mut base = 1.0_f64;
        let mut sel = 1.0;
        for (_, est) in ests.iter().enumerate().filter(|(i, _)| set & (1 << i) != 0) {
            base = base.max(est.base_rows);
            sel *= (est.est_rows / est.base_rows.max(1.)).clamp(1e-6, 1.);
        }
        let internal = edges
            .iter()
            .filter(|e| set & (1 << e.left_leaf) != 0 && set & (1 << e.right_leaf) != 0)
            .count();
        let extra = internal.saturating_sub(set.count_ones() as usize - 1);
        for pf in discounts {
            if set & pf.pair == pf.pair {
                if pf.factor > 1.0 && extra > 0 && has_independent_cycle(set, pf, edges) {
                    continue;
                }
                sel *= pf.factor;
            }
        }
        rows[set] = (base * sel * crate::cardinality::extra_key_selectivity(extra)).max(1.);
    }
    (neighbors, rows)
}

/// The local cost ignores delivery, so a single winner per subset suffices.
#[cfg(test)]
fn best_connected_tree(neighbors: &[usize], rows: &[f64]) -> Option<JoinTree> {
    partitioned::search::<1>(neighbors, rows, None).map(|(tree, _)| tree)
}

/// Enumerate oriented connected bipartitions in deterministic submask order.
fn connected_splits(set: usize, neighbors: &[usize]) -> impl Iterator<Item = (usize, usize)> + '_ {
    std::iter::successors(Some((set - 1) & set), move |&left| {
        (left != 0).then(|| (left - 1) & set)
    })
    .filter_map(move |left| {
        let right = set ^ left;
        (neighbors[left] & right != 0).then_some((left, right))
    })
}

fn join_work(rows: &[f64], left: usize, right: usize) -> f64 {
    rows[left] + 2.75 * rows[right] + rows[left | right]
}

fn admission_leaf(mut input: &LogicalPlan) -> Option<&str> {
    let mut name = None;
    loop {
        match input {
            LogicalPlan::Filter { input: child, .. }
            | LogicalPlan::Project { input: child, .. } => input = child,
            LogicalPlan::SubqueryAlias {
                input: child,
                alias,
                ..
            } => {
                name.get_or_insert(alias.as_str());
                input = child;
            }
            LogicalPlan::TableScan(s) => return Some(name.unwrap_or(&s.table_name)),
            _ => return None,
        }
    }
}

fn admission_tree(
    leaves: &[LogicalPlan],
    ests: &[CardinalityEstimate],
    edges: &[EquiEdge],
) -> Option<JoinTree> {
    // Visit the smallest connected input pairs first. No subset table or
    // competing execution candidates are constructed during pool admission.
    let mut forest: Vec<_> = (0..ests.len())
        .map(|i| (1usize << i, JoinTree::Leaf(i)))
        .collect();
    let names = leaves
        .iter()
        .map(admission_leaf)
        .collect::<Option<Vec<_>>>()?;
    let pair = |e: &EquiEdge| {
        let (l, r) = (names[e.left_leaf], names[e.right_leaf]);
        (l.min(r), l.max(r))
    };
    let mut order: Vec<_> = edges.iter().collect();
    order.sort_by(|a, b| {
        let volume = |e: &EquiEdge| ests[e.left_leaf].est_rows + ests[e.right_leaf].est_rows;
        volume(a)
            .total_cmp(&volume(b))
            .then_with(|| pair(a).cmp(&pair(b)))
    });
    for edge in order {
        let index = |leaf| {
            forest
                .iter()
                .position(|(mask, _)| mask & (1usize << leaf) != 0)
                .unwrap()
        };
        let (a, b) = (index(edge.left_leaf), index(edge.right_leaf));
        if a != b {
            let (rm, r) = forest.swap_remove(a.max(b));
            let (lm, l) = forest.swap_remove(a.min(b));
            forest.push((lm | rm, JoinTree::join(l, r)));
        }
    }
    forest.pop().map(|(_, tree)| tree)
}

fn greedy_tree(
    ests: &[CardinalityEstimate],
    edges: &[EquiEdge],
    trace: Option<&std::cell::RefCell<String>>,
) -> Option<JoinTree> {
    let n = ests.len();
    // Seed left-deep chain with largest estimated relation (probe side), breaking ties by base_rows
    let root = (0..n)
        .max_by(|&a, &b| {
            ests[a]
                .est_rows
                .total_cmp(&ests[b].est_rows)
                .then_with(|| ests[a].base_rows.total_cmp(&ests[b].base_rows))
                .then_with(|| b.cmp(&a))
        })
        .unwrap();

    let mut in_tree = vec![false; n];
    in_tree[root] = true;
    let mut order = Vec::with_capacity(n);
    order.push(root);

    for _ in 1..n {
        let mut best: Option<(f64, f64, usize)> = None;
        for cand in 0..n {
            if in_tree[cand] {
                continue;
            }
            let connected = edges.iter().any(|e| {
                (e.left_leaf == cand && in_tree[e.right_leaf])
                    || (e.right_leaf == cand && in_tree[e.left_leaf])
            });
            if !connected {
                continue;
            }
            let sel = (ests[cand].est_rows / ests[cand].base_rows.max(1.0)).clamp(1e-4, 1.0);
            let key = (sel, ests[cand].est_rows, cand);
            let better = match best {
                None => true,
                Some(cur) => {
                    key.0 < cur.0 - 1e-9
                        || ((key.0 - cur.0).abs() <= 1e-9
                            && (key.1 < cur.1 - 1e-6
                                || ((key.1 - cur.1).abs() <= 1e-6 && key.2 < cur.2)))
                }
            };
            if better {
                best = Some(key);
            }
        }
        let (selectivity, rows, next_leaf) = best?;
        if let Some(out) = trace {
            use std::fmt::Write;
            writeln!(
                out.borrow_mut(),
                "greedy step={} chosen={next_leaf} selectivity={selectivity} rows={rows}",
                order.len()
            )
            .unwrap();
        }
        in_tree[next_leaf] = true;
        order.push(next_leaf);
    }
    order.into_iter().map(JoinTree::Leaf).reduce(JoinTree::join)
}

#[cfg(test)]
mod tests {
    use goose_ir::col;

    use super::*;

    fn chain(count: usize) -> Vec<EquiEdge> {
        (1..count)
            .map(|i| EquiEdge {
                left_leaf: i - 1,
                right_leaf: i,
                left_expr: col(format!("k{}", i - 1)),
                right_expr: col(format!("k{i}")),
            })
            .collect()
    }

    #[test]
    fn binary_joins_choose_the_smaller_build_without_join_output_statistics() {
        use goose_ir::stats::TableStatistics;

        use crate::test_utils::inner_join;
        use crate::test_utils::scan;
        use crate::test_utils::MockStats;

        struct InputsOnly(MockStats);
        impl StatisticsProvider for InputsOnly {
            fn table_stats(&self, name: &str) -> Option<TableStatistics> {
                self.0.table_stats(name)
            }
            fn column_distinct_count(&self, _: &str, _: &str) -> Option<u64> {
                panic!("join output size is common to both orientations");
            }
        }
        for (a, b, probe) in [(20, 3, "a"), (3, 20, "b"), (5, 5, "a")] {
            let stats = InputsOnly(MockStats::rows([("a", a), ("b", b)]));
            let plan = inner_join(
                scan("a", &["k1"]),
                scan("b", &["k2"]),
                vec![(goose_ir::col("k1"), goose_ir::col("k2"))],
            );
            let expected = plan.schema();
            let (plan, _) = JoinReorder::LOCAL
                .optimize_with_stats(plan, Some(&stats))
                .unwrap();
            assert_eq!(plan.schema(), expected);
            let join = match &plan {
                LogicalPlan::Project { input, .. } => input.as_ref(),
                plan => plan,
            };
            assert!(
                matches!(join, LogicalPlan::Join {left, ..} if matches!(left.as_ref(), LogicalPlan::TableScan(s) if s.table_name == probe))
            );
        }
    }

    #[test]
    fn missing_key_multiplicity_plans() {
        use crate::test_utils::inner_join;
        use crate::test_utils::scan;
        use crate::test_utils::MockStats;
        let rows = [
            ("people", 1500000),
            ("purchases", 15000000),
            ("items", 60000000),
            ("vendors", 100000),
            ("zones", 25),
        ];
        let base = MockStats::rows(rows);
        let measured = MockStats::rows(rows)
            .with_ndvs([("people", "p_zone", 100000), ("vendors", "v_zone", 100000)]);
        for (label, stats, cycle, snapshot) in [
            (
                "unknown",
                &base,
                true,
                include_str!("snapshots/shared_key_unknown.plan"),
            ),
            (
                "known",
                &measured,
                true,
                include_str!("snapshots/shared_key_measured.plan"),
            ),
            (
                "tree",
                &base,
                false,
                include_str!("snapshots/shared_key_tree.plan"),
            ),
        ] {
            let pair = |l, r| (col(l), col(r));
            let people = scan("people", &["person", "p_zone"]);
            let purchases = scan("purchases", &["buyer", "purchase"]);
            let items = scan("items", &["item_order", "item_vendor"]);
            let vendors = scan("vendors", &["vendor", "v_zone"]);
            let zones = scan("zones", &["zone"]);
            let lhs = inner_join(people, purchases, vec![pair("person", "buyer")]);
            let lhs = inner_join(lhs, items, vec![pair("purchase", "item_order")]);
            let mut on = vec![pair("p_zone", "v_zone")];
            if cycle {
                on.push(pair("item_vendor", "vendor"));
            }
            let lhs = inner_join(lhs, vendors, on);
            let plan = inner_join(lhs, zones, vec![pair("v_zone", "zone")]);
            let trace = std::cell::RefCell::new(String::new());
            let plan = reorder(
                plan,
                Context {
                    stats: Some(stats),
                    pool: JoinReorder::LOCAL,
                    admission: false,
                    trace: Some(&trace),
                },
                &HashMap::new(),
                &HashMap::new(),
            )
            .unwrap()
            .data;
            let risk = trace.borrow().contains("risk:unknown-key-multiplicity");
            assert_eq!(risk, label == "unknown");
            assert_eq!(plan.display_tree(), snapshot, "{label}");
        }
    }

    #[test]
    fn snowflake_optimizes_both_build_and_probe_subtrees() {
        let fact = CardinalityEstimate {
            base_rows: 1_000_000.,
            est_rows: 1_000_000.,
        };
        let dim = CardinalityEstimate {
            base_rows: 10_000.,
            est_rows: 100.,
        };
        let est = [dim, fact, fact, dim];
        let (n, rows) = subset_estimates(&est, &chain(4), &[]);
        let JoinTree::Join(l, r) = best_connected_tree(&n, &rows).unwrap() else {
            panic!()
        };
        assert!(matches!((*l, *r), (JoinTree::Join(..), JoinTree::Join(..))));
        let (n, rows) = subset_estimates(&est, &chain(3), &[]);
        assert!(best_connected_tree(&n, &rows).is_none());
    }

    #[test]
    fn connected_greedy_fallback_handles_more_than_one_machine_word() {
        let est = vec![
            CardinalityEstimate {
                base_rows: 10.,
                est_rows: 10.
            };
            70
        ];
        let tree = greedy_tree(&est, &chain(est.len()), None).unwrap();
        fn walk(tree: JoinTree, seen: &mut HashSet<usize>) {
            match tree {
                JoinTree::Leaf(i) => assert!(seen.insert(i)),
                JoinTree::Join(l, r) => {
                    walk(*l, seen);
                    walk(*r, seen);
                }
            }
        }
        let mut seen = HashSet::new();
        walk(tree, &mut seen);
        assert_eq!(seen.len(), est.len());
    }

    #[test]
    fn reorders_three_way_join_through_trivial_using_projects_with_fk_ndv() {
        use goose_ir::col_ref;
        use goose_ir::lit;
        use goose_ir::DataType;

        use crate::test_utils::bound_field;
        use crate::test_utils::bound_scan;
        use crate::test_utils::inner_join;
        use crate::test_utils::MockStats;

        let stats = MockStats::rows([("fact", 1_000_000), ("dim_a", 50_000), ("dim_b", 50_000)])
            .with_ndvs([
                ("fact", "k", 1_000),
                ("dim_a", "k", 50_000),
                ("dim_b", "k", 50_000),
            ]);
        let key = || bound_field("k", DataType::Int64);
        let (fact_key, a_key, b_key, using_key) = (key(), key(), key(), key());
        let value = bound_field("v", DataType::Int64);
        let fact = bound_scan("fact", &[&fact_key], vec![]);
        let dim_a = bound_scan("dim_a", &[&a_key], vec![]);
        let dim_b = bound_scan(
            "dim_b",
            &[&b_key, &value],
            vec![col_ref(&value).eq(lit(42_i64))],
        );

        let j1 = inner_join(fact, dim_a, vec![(col_ref(&fact_key), col_ref(&a_key))]);
        let using_proj = LogicalPlan::Project {
            input: Box::new(j1),
            exprs: vec![col_ref(&fact_key).alias("k")],
            schema: Schema::new(vec![using_key.clone()]),
        };
        let j2 = inner_join(
            using_proj,
            dim_b,
            vec![(col_ref(&using_key), col_ref(&b_key))],
        );
        let (reordered, changed) = JoinReorder::LOCAL
            .optimize_with_stats(j2, Some(&stats))
            .unwrap();
        assert!(
            changed,
            "Expected 3-way JOIN through trivial USING Project to reorder"
        );
        // The lower join must consume the selective dimension. With equivalent
        // keys it may first reduce dim_a, before either dimension probes the fact.
        let mut nodes = vec![&reordered];
        let mut lower = None;
        while let Some(node) = nodes.pop() {
            if matches!(node, LogicalPlan::Join { .. }) {
                let tables = node.referenced_tables();
                if tables.len() == 2 {
                    lower = Some(tables);
                }
            }
            nodes.extend(node.children());
        }
        assert!(
            lower.unwrap().iter().any(|name| name == "dim_b"),
            "Expected the selective dimension in the lower join:\n{}",
            reordered.display_tree()
        );
    }

    #[test]
    fn cyclic_mn_join_keeps_cycle_closing_dimension_before_large_fact() {
        use goose_ir::col_ref;
        use goose_ir::lit;
        use goose_ir::DataType;

        use crate::test_utils::bound_field;
        use crate::test_utils::bound_scan;
        use crate::test_utils::inner_join;
        use crate::test_utils::MockStats;

        // Models a cyclic 4-way join:
        //   inv(399M) --(item_sk, M:N)--> sales(144M) --(sold_date_sk)--> d1(filtered 365/73k)
        //      \--(date_sk)---------------- d2(73k) --(week_seq, 7x fanout)--/
        // Distinct-value estimates keep both item and date in the inventory probe.
        let stats = MockStats::rows([
            ("inv", 399_330_000),
            ("sales", 144_000_000),
            ("d1", 73_049),
            ("d2", 73_049),
        ])
        .with_ndvs([
            ("inv", "inv_item_sk", 204_000),
            ("sales", "cs_item_sk", 204_000),
            ("inv", "inv_date_sk", 261),
            ("sales", "cs_sold_date_sk", 1_826),
            ("d1", "d_date_sk", 73_049),
            ("d2", "d_date_sk", 73_049),
            ("d1", "d_week_seq", 10_436),
            ("d2", "d_week_seq", 10_436),
        ]);
        let key = |name| bound_field(name, DataType::Int32);
        let [inv_item, inv_date, cs_item, cs_date] = [
            "inv_item_sk",
            "inv_date_sk",
            "cs_item_sk",
            "cs_sold_date_sk",
        ]
        .map(key);
        let [d1_sk, d1_wk, d1_yr] = ["d_date_sk", "d_week_seq", "d_year"].map(key);
        let [d2_sk, d2_wk] = ["d_date_sk", "d_week_seq"].map(key);

        let inv = bound_scan("inv", &[&inv_item, &inv_date], vec![]);
        let sales = bound_scan(
            "sales",
            &[&cs_item, &cs_date],
            vec![col_ref(&cs_item).gt(lit(0_i32))],
        );
        let d1 = bound_scan(
            "d1",
            &[&d1_sk, &d1_wk, &d1_yr],
            vec![col_ref(&d1_yr).eq(lit(1999_i32))],
        );
        let d2 = bound_scan("d2", &[&d2_sk, &d2_wk], vec![]);
        let j1 = inner_join(sales, d1, vec![(col_ref(&cs_date), col_ref(&d1_sk))]);
        let j2 = inner_join(j1, inv, vec![(col_ref(&cs_item), col_ref(&inv_item))]);
        let j3 = inner_join(
            j2,
            d2,
            vec![
                (col_ref(&d1_wk), col_ref(&d2_wk)),
                (col_ref(&inv_date), col_ref(&d2_sk)),
            ],
        );
        let (reordered, _) = JoinReorder::LOCAL
            .optimize_with_stats(j3, Some(&stats))
            .unwrap();
        let tree = reordered.display_tree();
        // Neither fact table may be joined on single-key M:N `inv_item_sk = cs_item_sk` alone:
        // the cycle-closing date dimension (`d2`) must join before `inv` and `sales` meet so the
        // outer join carries BOTH the item key and the date key.
        let root_join_line = tree
            .lines()
            .find(|l| l.trim_start().starts_with("Join (Inner):"))
            .expect("root inner join");
        assert!(
            root_join_line.contains("inv_item_sk") && root_join_line.contains("inv_date_sk"),
            "Expected inv to join with BOTH inv_item_sk and inv_date_sk at the top, got:\n{tree}"
        );
        assert!(
            !tree
                .lines()
                .any(|l| l.contains("on=[inv_item_sk = cs_item_sk]")
                    || l.contains("on=[cs_item_sk = inv_item_sk]")),
            "Must never produce an unconstrained single-key M:N inv_item_sk = cs_item_sk join:\n{tree}"
        );
    }
}
