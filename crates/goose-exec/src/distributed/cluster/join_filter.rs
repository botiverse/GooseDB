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

//! Propagates committed exchange keys through passthrough scan columns.
use std::collections::HashMap;
use std::sync::Arc;

use goose_ir::binary;
use goose_ir::col_ref;
use goose_ir::lit;
use goose_ir::BinaryOp;
use goose_ir::DataType;
use goose_ir::Expr;
use goose_ir::Partitioning;
use goose_ir::ScalarValue;
use goose_ir::TableScanSpec;
use goose_vector::TableSource;

use crate::distributed::protocol::KeyRange;
use crate::planner::properties::probe_columns;
use crate::planner::properties::LineageUse;
use crate::planner::PhysicalPlan;

pub(super) fn slots(
    probe: &PhysicalPlan,
    build: &PhysicalPlan,
    on: &[(Expr, Expr)],
    null_safe: &[bool],
) -> Option<(usize, usize)> {
    if !on
        .iter()
        .all(|(l, r)| l.is_infallible() && r.is_infallible())
    {
        return None;
    }
    let (left, right) = (probe.schema(), build.schema());
    let result = goose_ir::properties::equal_key_slots(on, null_safe, &left, &right)
        .find(|&(l, _)| matches!(left.field(l).data_type, DataType::Int32 | DataType::Int64));
    result
}

/// Price a second join after a committed domain has reduced its scan. A wide
/// Bloom may admit extra keys: use its bit occupancy as a conservative floor
/// on the fraction of rows priced. No execution decision treats this as exact.
pub(super) fn committed_scan_rows(
    producer: &PhysicalPlan,
    catalog: &HashMap<String, Arc<dyn TableSource>>,
) -> Option<f64> {
    let PhysicalPlan::Exchange { input, .. } = producer else {
        return None;
    };
    let PhysicalPlan::Scan { spec } = input.as_ref() else {
        return None;
    };
    filtered_scan_rows(spec, catalog)
}

pub(super) fn applied_scan_rows<'a>(
    spec: &TableScanSpec,
    catalog: &HashMap<String, Arc<dyn TableSource>>,
    mut domains: impl Iterator<Item = &'a ScanDomain>,
) -> Option<f64> {
    let membership = filtered_scan_rows(spec, catalog);
    let Some(first) = domains.next() else {
        return membership;
    };
    if first.mask == 0 || domains.any(|d| d.mask == 0) {
        return Some(0.);
    }
    // A narrow committed range is represented only by scan predicates.
    crate::engine::estimated_scan_rows(spec, catalog)
        .into_iter()
        .chain(membership)
        .reduce(f64::min)
}

fn filtered_scan_rows(
    spec: &TableScanSpec,
    catalog: &HashMap<String, Arc<dyn TableSource>>,
) -> Option<f64> {
    let set = spec.key_set.as_ref()?;
    let source = catalog.get(&spec.table_name)?;
    let domain = source
        .estimated_distinct_count(&spec.schema.fields.get(set.slot)?.name)?
        .max(1);
    let occupied: u64 = set.words.iter().map(|w| u64::from(w.count_ones())).sum();
    let bits = set.words.len().checked_mul(64)? as u64;
    let mut fraction = occupied as f64 / domain as f64;
    if set.max.abs_diff(set.base) >= bits {
        fraction = fraction.max(occupied as f64 / bits.max(1) as f64);
    }
    Some(
        source
            .estimated_row_count()
            .map(goose_ir::stats::Estimate::costing_value)? as f64
            * fraction.min(1.),
    )
}

/// A completed exchange can prune a grouped peer before its partial aggregate.
pub(super) fn grouped_target(
    left: &mut PhysicalPlan,
    right: &mut PhysicalPlan,
    on: &[(Expr, Expr)],
    null_safe: &[bool],
    catalog: &HashMap<String, Arc<dyn TableSource>>,
) -> Option<super::stage_join::JoinEdge> {
    let (ls, rs) = (left.schema(), right.schema());
    if !on
        .iter()
        .all(|(l, r)| l.is_infallible() && r.is_infallible())
    {
        return None;
    }
    let (target, columns) = crate::engine::partial_group_targets(right, catalog)?;
    let source = catalog.get(&target.table_name)?;
    for (l, r) in goose_ir::properties::equal_key_slots(on, null_safe, &ls, &rs) {
        let Some(Some(column)) = columns.get(r).copied() else {
            continue;
        };
        if !matches!(
            target.schema.field(column).data_type,
            DataType::Int32 | DataType::Int64
        ) {
            continue;
        }
        let Some(domain) = source
            .estimated_distinct_count(&target.schema.field(column).name)
            .or_else(|| {
                source
                    .estimated_row_count()
                    .map(goose_ir::stats::Estimate::costing_value)
            })
        else {
            continue;
        };
        let selective = |rows| crate::planner::build_side::selective(rows, domain as f64);
        let semi = semi_key_build(left, l);
        let observed = matches!(semi, Some(PhysicalPlan::Exchange { partitioning: Partitioning::Broadcast, input }) if crate::engine::plan_has_filter_or_reduction(input));
        if observed
            || semi
                .and_then(|input| crate::engine::estimated_filter_rows(input, catalog))
                .is_some_and(selective)
            || probe_columns(left, l, true, false, catalog)
                .iter()
                .any(|(spec, _)| {
                    !spec.filters.is_empty()
                        && crate::engine::estimated_scan_rows(spec, catalog).is_some_and(selective)
                })
        {
            let mut edge = super::stage_join::JoinEdge::new(
                true,
                Some(l.try_into().ok()?),
                vec![(target, column)],
                false,
                true,
            );
            if observed {
                // The semi-join already needs the filtered broadcast. Its committed
                // row count bounds the distinct matching keys without guessing the
                // selectivity of the build predicate.
                edge.observed_limit =
                    Some(domain as f64 / crate::planner::build_side::FILTER_RATIO as f64);
            }
            return Some(edge);
        }
    }
    None
}

// A semi-join can emit only matching keys of its build. This prices a
// dependency; only the completed producer's actual output is published.
fn semi_key_build(plan: &PhysicalPlan, slot: usize) -> Option<&PhysicalPlan> {
    let PhysicalPlan::Exchange { input, .. } = plan else {
        return None;
    };
    let PhysicalPlan::HashJoin {
        join_type: goose_ir::JoinType::LeftSemi,
        left,
        right,
        on,
        null_equals_null,
        output_projection,
        ..
    } = input.as_ref()
    else {
        return None;
    };
    let (ls, rs) = (left.schema(), right.schema());
    let (slot, _) =
        crate::planner::properties::join_input_slots(slot, ls.len(), output_projection.as_ref());
    let slot = slot?;
    if !goose_ir::properties::equal_key_slots(on, null_equals_null, &ls, &rs)
        .any(|(i, _)| i == slot)
    {
        return None;
    }
    Some(right)
}

/// Only earlier probe-side exchanges need a broadcast producer's committed key
/// summary. A scan in the same stage already gets the worker's local filter.
pub(super) fn broadcast_targets<'a>(
    left: &'a mut PhysicalPlan,
    right: &PhysicalPlan,
    on: &[(Expr, Expr)],
    null_safe: &[bool],
    catalog: &HashMap<String, Arc<dyn TableSource>>,
) -> Option<(u32, Vec<(&'a mut TableScanSpec, usize)>)> {
    let (l, r) = slots(left, right, on, null_safe)?;
    if !crate::engine::plan_has_filter_or_reduction(right) {
        return None;
    }
    let rows = crate::engine::estimated_filter_rows(right, catalog)?;
    let build_rows = crate::planner::cardinality::published_probe_keys(right, r, catalog)
        .map_or(rows, |keys| keys.min(rows));
    let mut targets = probe_columns(left, l, true, true, catalog);
    retain_selective_targets(&mut targets, build_rows, catalog);
    (!targets.is_empty()).then_some((u32::try_from(r).ok()?, targets))
}

/// A statically broadcast build can contain expensive earlier shuffles. Price
/// their reachable scans before adding a stage for a much smaller probe.
pub(super) fn reversed_broadcast_targets<'a>(
    probe: &PhysicalPlan,
    build: &'a mut PhysicalPlan,
    on: &[(Expr, Expr)],
    null_safe: &[bool],
    catalog: &HashMap<String, Arc<dyn TableSource>>,
    min_shuffle_bytes: u64,
) -> Option<(u32, Vec<(&'a mut TableScanSpec, usize)>)> {
    if !crate::planner::properties::ProbeScope::Sharded.safe(probe)
        || !crate::engine::plan_has_filter_or_reduction(probe)
    {
        return None;
    }
    let (l, r) = slots(probe, build, on, null_safe)?;
    let probe_rows = crate::engine::estimated_filter_rows(probe, catalog)?;
    let probe_bytes = probe_rows * probe.schema().nominal_row_bytes() as f64;
    let PhysicalPlan::Exchange {
        input,
        partitioning: Partitioning::Broadcast,
    } = build
    else {
        return None;
    };
    let mut targets = probe_columns(input, r, true, true, catalog);
    targets.retain(|(spec, slot)| {
        let Some(source) = catalog.get(&spec.table_name) else {
            return false;
        };
        let Some(rows) = crate::engine::estimated_scan_rows(spec, catalog) else {
            return false;
        };
        let domain = source
            .estimated_distinct_count(&spec.schema.field(*slot).name)
            .map_or(rows, |ndv| ndv as f64);
        let shuffle_bytes = rows * spec.projected_schema().nominal_row_bytes() as f64;
        probe_rows * 2. < domain
            && crate::planner::build_side::selective(probe_bytes, shuffle_bytes)
            && shuffle_bytes >= min_shuffle_bytes as f64
    });
    (!targets.is_empty()).then_some((u32::try_from(l).ok()?, targets))
}

/// When the producer is unfiltered, its row count compared with the scan key
/// domain estimates whether collecting membership can discard many probe rows.
pub(super) fn retain_selective_targets(
    targets: &mut Vec<(&mut TableScanSpec, usize)>,
    build_rows: f64,
    catalog: &HashMap<String, Arc<dyn TableSource>>,
) {
    targets.retain(|(spec, slot)| {
        catalog
            .get(&spec.table_name)
            .and_then(|s| {
                s.estimated_distinct_count(&spec.schema.field(*slot).name)
                    .or_else(|| {
                        s.estimated_row_count()
                            .map(goose_ir::stats::Estimate::costing_value)
                    })
            })
            .is_some_and(|domain| crate::planner::build_side::selective(build_rows, domain as f64))
    });
}

/// The input which supplied the published values bounds their distinct count,
/// even when joining a few probe rows produces many matching build keys.
pub(super) fn key_source_exchange(plan: &PhysicalPlan, slot: usize) -> Option<u64> {
    let (source, _) =
        crate::planner::properties::filter_origin(plan, slot, LineageUse::ExchangeSource)?;
    match source {
        PhysicalPlan::ExchangeSource { exchange_id, .. } => Some(*exchange_id),
        _ => None,
    }
}

pub(super) struct ScanDomain {
    min: i64,
    max: i64,
    mask: u64,
    set: Option<Box<goose_ir::ScanKeySet>>,
}

impl From<KeyRange> for ScanDomain {
    fn from(key: KeyRange) -> Self {
        Self {
            min: key.min,
            max: key.max,
            mask: key.mask,
            set: key.into_scan_set(0),
        }
    }
}

impl ScanDomain {
    pub(super) fn attach(&self, spec: &mut TableScanSpec, slot: usize) {
        apply(spec, slot, self.min, self.max, self.mask);
        if let Some(set) = &self.set {
            // Every published range remains conjunctive. A scan has one dense
            // membership slot; keep the sparser observed bitmap on a collision.
            fn occupancy(set: &goose_ir::ScanKeySet) -> f64 {
                let occupied: u64 = set.words.iter().map(|w| u64::from(w.count_ones())).sum();
                let domain = set
                    .max
                    .abs_diff(set.base)
                    .saturating_add(1)
                    .min(set.words.len() as u64 * 64);
                occupied as f64 / domain.max(1) as f64
            }
            if spec
                .key_set
                .as_ref()
                .is_some_and(|old| occupancy(old) < occupancy(set))
            {
                return;
            }
            let mut mapped = set.clone();
            mapped.slot = slot;
            spec.key_set = Some(mapped);
        }
    }
}

fn apply(spec: &mut TableScanSpec, slot: usize, min: i64, max: i64, mask: u64) {
    let field = spec.schema.field(slot);
    let column = col_ref(field);
    let val = |n| {
        lit(if field.data_type == DataType::Int32 {
            ScalarValue::Int32(n as i32)
        } else {
            ScalarValue::Int64(n)
        })
    };
    // In a wide range, distinct integers can share a mask bit. Use it only to reject
    // absent residues. Keep the range separate so file readers can prune row groups.
    if max.abs_diff(min) >= 64 && (1..=8).contains(&mask.count_ones()) {
        spec.filters.push(Expr::InList {
            expr: Box::new(binary(column.clone(), BinaryOp::BitAnd, val(63))),
            list: (0..64).filter(|n| mask & (1 << n) != 0).map(val).collect(),
            negated: false,
        });
    }
    let predicate = if mask == 0 {
        lit(false)
    } else if min == max {
        binary(column, BinaryOp::Eq, val(min))
    } else if max.abs_diff(min) < 64 && u64::from(mask.count_ones()) <= max.abs_diff(min) / 2 {
        Expr::InList {
            expr: Box::new(column),
            list: (min..=max)
                .filter(|n| mask & (1 << (*n as u64 & 63)) != 0)
                .map(val)
                .collect(),
            negated: false,
        }
    } else {
        binary(
            binary(column.clone(), BinaryOp::GtEq, val(min)),
            BinaryOp::And,
            binary(column, BinaryOp::LtEq, val(max)),
        )
    };
    spec.filters.push(predicate);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grouped_filter_uses_secondary_semijoin_key_only_through_safe_measures() {
        use goose_ir::col;
        use goose_ir::Field;
        use goose_ir::Schema;
        use goose_vector::MemoryTableSource;
        use goose_vector::RowVector;
        use goose_vector::Vector;
        use PhysicalPlan as P;
        let ints = |names: &[&str]| {
            Schema::new(
                names
                    .iter()
                    .map(|name| Field::new(*name, DataType::Int64, false))
                    .collect(),
            )
        };
        let raw = Schema::new(vec![
            Field::new("a", DataType::Int64, false),
            Field::new("b", DataType::Int64, false),
            Field::new("m", DataType::Decimal(8, 2), false),
        ]);
        let cols = [
            ScalarValue::Int64(1),
            ScalarValue::Int64(2),
            ScalarValue::Decimal128(3, 8, 2),
        ]
        .map(|v| Arc::new(Vector::new_constant(v, 128)))
        .to_vec();
        let batch = RowVector::new(Arc::new(raw.clone()), cols).unwrap();
        let catalog: HashMap<String, Arc<dyn TableSource>> = HashMap::from([(
            "fact".to_owned(),
            Arc::new(MemoryTableSource::new("fact", raw.clone(), vec![batch]))
                as Arc<dyn TableSource>,
        )]);
        let exchange = |input: P| P::Exchange {
            input: Box::new(input),
            partitioning: Partitioning::Hash(vec![col("b")], 2),
        };
        let values = |names: &[&str]| {
            Box::new(P::Values {
                schema: ints(names),
                rows: vec![vec![ScalarValue::Int64(1); names.len()]],
            })
        };
        let mut left = exchange(P::HashJoin {
            build_side: Default::default(),
            left: values(&["u", "v"]),
            right: values(&["id"]),
            join_type: goose_ir::JoinType::LeftSemi,
            on: vec![(col("v"), col("id"))],
            null_equals_null: vec![],
            filter: None,
            schema: ints(&["u", "v"]),
            output_projection: None,
        });
        let agg = goose_ir::sum(col_ref(raw.field(2)));
        let schema = Schema::new(vec![
            raw.field(0).clone(),
            raw.field(1).clone(),
            Field::new("total", agg.data_type(&raw).unwrap(), true),
        ]);
        let group = |input: P, mode| P::HashAgg {
            default_key_positions: vec![],
            default_groups: vec![],
            input: Box::new(input),
            group_exprs: vec![col("a"), col("b")],
            aggr_exprs: vec![agg.clone()],
            mode,
            schema: schema.clone(),
        };
        let partial = group(
            P::Scan {
                spec: TableScanSpec::new("fact", raw.clone()),
            },
            crate::HashAggMode::Partial,
        );
        let final_group = group(exchange(partial), crate::HashAggMode::Final);
        let projected = |precision| P::Project {
            input: Box::new(final_group.clone()),
            exprs: vec![
                col("a"),
                col("b"),
                Expr::BinaryExpr {
                    left: Box::new(col_ref(schema.field(2))),
                    op: BinaryOp::Mul,
                    right: Box::new(lit(ScalarValue::Decimal128(2, 1, 0))),
                    data_type: DataType::Decimal(precision, 2),
                },
            ],
            schema: Schema::new(vec![
                raw.field(0).clone(),
                raw.field(1).clone(),
                Field::new("doubled", DataType::Decimal(precision, 2), true),
            ]),
        };
        let keys = [(col("u"), col("a")), (col("v"), col("b"))];
        let mut safe = projected(20);
        let target = probe_columns(&mut safe, 1, true, true, &catalog);
        assert_eq!(target.len(), 1);
        assert_eq!((&*target[0].0.table_name, target[0].1), ("fact", 1));
        assert!(probe_columns(&mut safe, 2, true, true, &catalog).is_empty());
        assert!(probe_columns(&mut projected(4), 1, true, true, &catalog).is_empty());
        let selected = grouped_target(&mut left, &mut safe, &keys, &[], &catalog).unwrap();
        assert_eq!((selected.key, selected.targets[0].1), (Some(1), 1));
        assert!(selected.observed_limit.is_none());
        let PhysicalPlan::Exchange { input, .. } = &mut left else {
            unreachable!()
        };
        let PhysicalPlan::HashJoin { right, .. } = input.as_mut() else {
            unreachable!()
        };
        let mut spec = TableScanSpec::new("dim", ints(&["id"]));
        spec.filters
            .push(binary(col("id"), BinaryOp::Gt, lit(ScalarValue::Int64(0))));
        **right = PhysicalPlan::Exchange {
            partitioning: Partitioning::Broadcast,
            input: Box::new(PhysicalPlan::Scan { spec }),
        };
        let observed = grouped_target(&mut left, &mut safe, &keys, &[], &catalog).unwrap();
        assert_eq!(observed.observed_limit, Some(16.));
        assert_eq!(observed.key, Some(1));
        assert!(grouped_target(&mut left, &mut safe, &keys, &[false, true], &catalog).is_none());
        assert!(grouped_target(&mut left, &mut projected(4), &keys, &[], &catalog).is_none());
    }

    #[test]
    fn membership_follows_projected_build_keys_to_their_completed_source() {
        use goose_ir::col;
        use goose_ir::lit;
        use goose_ir::Field;
        use goose_ir::JoinType;
        use goose_ir::Schema;
        let schema = |names: &[&str]| {
            Schema::new(
                names
                    .iter()
                    .map(|name| Field::new(*name, DataType::Int64, false))
                    .collect(),
            )
        };
        let source = |id, names: &[&str]| {
            Box::new(PhysicalPlan::ExchangeSource {
                exchange_id: id,
                schema: schema(names),
                estimated_base_rows: None,
                has_filter_or_reduction: false,
            })
        };
        let join = PhysicalPlan::HashJoin {
            build_side: Default::default(),
            left: source(10, &["probe_join", "probe_key"]),
            right: source(20, &["build_key", "build_join"]),
            join_type: JoinType::Inner,
            on: vec![(col("probe_join"), col("build_join"))],
            null_equals_null: vec![],
            filter: None,
            output_projection: Some((vec![1], vec![0])),
            schema: schema(&["probe_key", "build_key"]),
        };
        let projected = PhysicalPlan::Project {
            input: Box::new(PhysicalPlan::Filter {
                input: Box::new(join),
                predicate: lit(true),
            }),
            exprs: vec![
                col("build_key").alias("published"),
                col("probe_key"),
                lit(42i64),
            ],
            schema: schema(&["published", "probe_key", "computed"]),
        };
        assert_eq!(key_source_exchange(&projected, 0), Some(20));
        assert_eq!(key_source_exchange(&projected, 1), Some(10));
        assert_eq!(key_source_exchange(&projected, 2), None);
        let grouped = PhysicalPlan::HashAgg {
            input: source(30, &["raw"]),
            group_exprs: vec![col("raw")],
            aggr_exprs: vec![goose_ir::count(col("raw"))],
            default_groups: vec![],
            default_key_positions: vec![],
            mode: crate::HashAggMode::Final,
            schema: schema(&["group", "count"]),
        };
        let ordered = PhysicalPlan::Sort {
            input: Box::new(PhysicalPlan::Distinct {
                input: Box::new(grouped),
                partial: false,
            }),
            exprs: vec![],
        };
        assert_eq!(key_source_exchange(&ordered, 0), Some(30));
        assert_eq!(key_source_exchange(&ordered, 1), None);
    }

    #[test]
    fn colliding_memberships_keep_the_sparser_observed_domain_in_both_orders() {
        let mut sparse = KeyRange {
            words: vec![0; 4],
            ..Default::default()
        };
        let mut dense = sparse.clone();
        for k in [0, 127] {
            sparse.insert(k, None);
        }
        for k in (0..128).step_by(3) {
            dense.insert(k, None);
        }
        let domains = [ScanDomain::from(sparse), ScanDomain::from(dense)];
        assert!(domains.iter().all(|d| d.set.is_some()));
        let schema = goose_ir::Schema::new(
            ["a", "b"]
                .into_iter()
                .map(|n| goose_ir::Field::new(n, DataType::Int64, true))
                .collect(),
        );
        for order in [[0, 1], [1, 0]] {
            let mut spec = TableScanSpec::new("t", schema.clone());
            for i in order {
                domains[i].attach(&mut spec, i);
            }
            assert_eq!(spec.key_set.unwrap().slot, 0);
            assert!(spec.filters.iter().any(|f| f.to_string().contains("a")));
            assert!(spec.filters.iter().any(|f| f.to_string().contains("b")));
        }
    }

    #[test]
    fn committed_domains_merge_exact_windows_and_hash_wide_keys_within_budget() {
        let summarize = |keys: &[i64], admitted: bool| {
            let mut range = KeyRange::default();
            if admitted {
                range.words = vec![0; KeyRange::MAX_WORDS];
            }
            for &x in keys {
                range.insert(x, None);
            }
            range
        };
        let original = summarize(&[-65, -1, 0], true);
        let mut merged = original.clone();
        merged.merge(summarize(&[0, 64, 130], true), None);
        let set = merged.into_scan_set(1).unwrap();
        let decode = (set.base..=set.max)
            .filter(|&n| {
                let offset = (n - set.base) as usize;
                set.words[offset / 64] & (1 << (offset % 64)) != 0
            })
            .collect::<Vec<_>>();
        assert_eq!(decode, [-65, -1, 0, 64, 130]);
        let mut partial = original.clone();
        partial.merge(summarize(&[5], false), None);
        assert!(partial.into_scan_set(0).is_none());
        let mut denied = original.clone();
        denied.insert(i64::MAX, Some(&crate::MemoryPool::new(1024)));
        assert!(denied.into_scan_set(0).is_none());
        let mut wide = original;
        wide.merge(summarize(&[i64::MIN, i64::MAX], true), None);
        let set = wide.into_scan_set(0).unwrap();
        let bits = goose_vector::BloomFilter::from_blocks(set.words);
        for key in [i64::MIN, -65, -1, 0, i64::MAX] {
            assert!(bits.might_contain_hash(goose_ir::hash::hash_u64(key as u64)));
        }
        assert!(!bits.might_contain_hash(goose_ir::hash::hash_u64(1)));
    }
}
