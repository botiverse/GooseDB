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

fn filter_domains(
    filters: &[Expr],
    scan: Option<(&TableScanSpec, f64)>,
    column: impl Fn(&str) -> Option<crate::ColumnStatistics>,
    ndv: impl Fn(&str) -> Option<u64>,
) -> (f64, RowSource) {
    if filters.is_empty() {
        return (1.0, RowSource::Unfiltered);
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
        (true, false, false) => RowSource::Distribution,
        (false, false, true) => RowSource::LiteralOverNdv,
        (false, _, false) => RowSource::PredicateDefault,
        _ => RowSource::Mixed,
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

/// Evidence produced by the operation that computed a row estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowSource {
    Metadata(super::Provenance),
    SourceRows,
    MatchingRows,
    DefaultBase,
    Unfiltered,
    Distribution,
    LiteralOverNdv,
    PredicateDefault,
    Mixed,
    Limit,
    Logical,
}

impl std::fmt::Display for RowSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Metadata(source) => return std::fmt::Display::fmt(source, f),
            Self::SourceRows => "source:row-count",
            Self::MatchingRows => "source:matching-rows",
            Self::DefaultBase => "default:base-rows",
            Self::Unfiltered => "unfiltered",
            Self::Distribution => "stats:column-distribution",
            Self::LiteralOverNdv => "derived:literal-domain-over-ndv",
            Self::PredicateDefault => "default:predicate-selectivity",
            Self::Mixed => "derived:mixed-predicates",
            Self::Limit => "derived:limit",
            Self::Logical => "derived:logical-cardinality",
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RowEstimate {
    pub rows: super::CardinalityEstimate,
    pub base_source: RowSource,
    pub rows_source: RowSource,
}

impl From<super::CardinalityEstimate> for RowEstimate {
    fn from(rows: super::CardinalityEstimate) -> Self {
        Self {
            rows,
            base_source: RowSource::Logical,
            rows_source: RowSource::Logical,
        }
    }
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
) -> Option<RowEstimate> {
    let table = &spec.table_name;
    let (base_rows, base_source) = source
        .total
        .map(|n| (n as f64, RowSource::SourceRows))
        .or_else(|| {
            stats?
                .table_row_count(table)
                .map(|(n, source)| (n as f64, RowSource::Metadata(source)))
        })
        .or_else(|| fallback.map(|n| (n, RowSource::DefaultBase)))
        .or_else(|| source.matching.map(|n| (n, RowSource::MatchingRows)))?;
    let (mut rows, mut rows_source) = source.matching.map_or_else(
        || {
            let (fraction, origin) = filter_domains(
                filters,
                Some((spec, base_rows)),
                |name| {
                    stats
                        .and_then(|s| s.column_stats(table, name))
                        .or_else(|| column(name))
                },
                |name| ndv(name).or_else(|| stats?.column_distinct_count(table, name)),
            );
            (
                base_rows * fraction,
                if origin == RowSource::Unfiltered {
                    base_source
                } else {
                    origin
                },
            )
        },
        |n| (n, RowSource::MatchingRows),
    );
    if let Some(limit) = spec.limit.filter(|&n| (n as f64) < rows) {
        rows = limit as f64;
        rows_source = RowSource::Limit;
    }
    Some(RowEstimate {
        rows: super::CardinalityEstimate {
            est_rows: rows,
            base_rows,
        },
        base_source,
        rows_source,
    })
}
