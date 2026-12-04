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
use std::collections::HashSet;

use super::estimate_filter_selectivity;
use super::estimate_predicate_selectivity;
use super::scan_bounds;
use crate::Expr;
use crate::StatisticsProvider;
use crate::TableScanSpec;
/// An equality or IN-list provides a domain bound even without footer distinct-value counts.
pub fn literal_domain(e: &Expr, name: &str) -> Option<u64> {
    use crate::BinaryOp;
    let bare = |e: &Expr| matches!(e, Expr::Column {name: n,..} if n == name);
    match e {
        Expr::BinaryExpr {
            op: BinaryOp::Eq,
            left,
            right,
            ..
        } if (bare(left) && matches!(**right, Expr::Literal(_)))
            || (bare(right) && matches!(**left, Expr::Literal(_))) =>
        {
            Some(1)
        }
        Expr::InList {
            expr,
            list,
            negated: false,
        } if bare(expr) && list.iter().all(|v| matches!(v, Expr::Literal(_))) => {
            Some(list.iter().collect::<HashSet<_>>().len() as u64)
        }
        Expr::BinaryExpr {
            op: BinaryOp::And,
            left,
            right,
            ..
        } => literal_domain(left, name)
            .into_iter()
            .chain(literal_domain(right, name))
            .min(),
        Expr::BinaryExpr {
            op: BinaryOp::Or,
            left,
            right,
            ..
        } => Some(literal_domain(left, name)?.saturating_add(literal_domain(right, name)?)),
        _ => None,
    }
}

/// Estimates a set of predicates, charging repeated bounds on one column once.
pub fn filter_selectivity(
    filters: &[Expr],
    scan: Option<(&TableScanSpec, f64)>,
    stats: Option<&dyn StatisticsProvider>,
    ndv: impl Fn(&str) -> Option<u64>,
) -> f64 {
    filter_domains(
        filters,
        scan,
        |name| stats?.column_stats(&scan?.0.table_name, name),
        ndv,
    )
    .0
}

pub fn filter_domains(
    filters: &[Expr],
    scan: Option<(&TableScanSpec, f64)>,
    column: impl Fn(&str) -> Option<crate::ColumnStatistics>,
    ndv: impl Fn(&str) -> Option<u64>,
) -> (f64, &'static str) {
    if filters.is_empty() {
        return (1.0, "unfiltered");
    }
    let terms: Vec<_> = filters
        .iter()
        .cloned()
        .flat_map(crate::split_conjunction)
        .collect();
    let mut seen: HashSet<_> = scan
        .into_iter()
        .flat_map(|(s, _)| terms.iter().flat_map(|f| scan_bounds(f, &s.schema)))
        .collect();
    let terms: Vec<_> = terms
        .into_iter()
        .filter(|f| seen.insert(f.clone()))
        .collect();
    // The same callbacks that price a predicate record the evidence they used.
    let used_default = std::cell::Cell::new(false);
    let used_ndv = std::cell::Cell::new(false);
    let label = |range| match (range, used_default.get(), used_ndv.get()) {
        (true, false, false) => "stats:column-distribution",
        (false, false, true) => "derived:literal-domain-over-ndv",
        (false, _, false) => "default:predicate-selectivity",
        _ => "derived:mixed-predicates",
    };
    let fallback = |e: &Expr| {
        let mut columns = HashSet::new();
        e.referenced_columns(&mut columns);
        let heuristic = || {
            used_default.set(true);
            estimate_predicate_selectivity(e)
        };
        if columns.len() != 1 {
            return (None, heuristic());
        }
        let name = columns.into_iter().next().unwrap();
        let fraction = literal_domain(e, &name)
            .and_then(|n| {
                ndv(&name).map(|d| {
                    used_ndv.set(true);
                    (n as f64 / d.max(1) as f64).min(1.0)
                })
            })
            .unwrap_or_else(heuristic);
        (Some(name), fraction)
    };
    if let Some((spec, base)) = scan {
        if let Some(sel) = estimate_filter_selectivity(
            &terms,
            &spec.schema,
            |field| Some((column(&field.name)?, base)),
            |e| fallback(e).1,
        ) {
            return (sel, label(true));
        }
    }
    used_default.set(false);
    used_ndv.set(false);
    let mut rates = HashMap::<String, f64>::new();
    let mut other = 1.0;
    for term in &terms {
        let (name, rate) = fallback(term);
        if let Some(name) = name {
            rates
                .entry(name)
                .and_modify(|r| *r = r.min(rate))
                .or_insert(rate);
        } else {
            other *= rate;
        }
    }
    (
        (other * rates.values().product::<f64>()).clamp(1e-5, 1.0),
        label(false),
    )
}

/// Estimates the scan fraction using static column statistics and predicate domains.
pub fn scan_selectivity(
    spec: &TableScanSpec,
    filters: &[Expr],
    base: f64,
    stats: Option<&dyn StatisticsProvider>,
    ndv: impl Fn(&str) -> Option<u64>,
) -> f64 {
    filter_selectivity(filters, Some((spec, base)), stats, |name| {
        ndv(name).or_else(|| stats.and_then(|s| s.column_distinct_count(&spec.table_name, name)))
    })
}

/// Live source estimates. A measured frequency describes the full predicate list.
#[derive(Default)]
pub struct ScanRows {
    pub total: Option<u64>,
    pub matching: Option<f64>,
}

/// Row and distinct counts supplied by a source take precedence over single-table
/// catalog estimates. An explicit costing default keeps an unknown source
/// distinct from a source known to have zero rows.
pub fn scan_cardinality(
    spec: &TableScanSpec,
    filters: &[Expr],
    stats: Option<&dyn StatisticsProvider>,
    source: ScanRows,
    fallback: Option<f64>,
    column: impl Fn(&str) -> Option<crate::ColumnStatistics>,
    ndv: impl Fn(&str) -> Option<u64>,
) -> Option<super::CardinalityEstimate> {
    let table = &spec.table_name;
    let base_rows = source
        .total
        .or_else(|| stats?.table_stats(table)?.num_rows)
        .map(|n| n as f64)
        .or(fallback)
        .or(source.matching)?;
    let rows = source.matching.unwrap_or_else(|| {
        base_rows
            * filter_domains(
                filters,
                Some((spec, base_rows)),
                |name| {
                    stats
                        .and_then(|s| s.column_stats(table, name))
                        .or_else(|| column(name))
                },
                |name| ndv(name).or_else(|| stats?.column_distinct_count(table, name)),
            )
            .0
    });
    Some(super::CardinalityEstimate {
        est_rows: rows.min(spec.limit.map_or(f64::INFINITY, |limit| limit as f64)),
        base_rows,
    })
}
