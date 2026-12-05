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

#[path = "optimizer_shapes/generator.rs"]
mod generator;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt::Debug;
use std::sync::Arc;

use goose_dataframe::SessionContext;
use goose_exec::ExecutionConfig;
use goose_exec::PhysicalPlanner;
use goose_ir::GlobalContext;
use goose_ir::LogicalPlan;
use goose_ir::ScalarValue;
use goose_optimizer::Optimizer;
use goose_test_utils::eval_oracle;
use goose_test_utils::fixtures::concat_batches_to_rows;
use goose_test_utils::sql_fixture::SqlFixture;

const RULES: [&str; 18] = [
    "SubqueryDecorrelation",
    "InlineCte",
    "MergeSameTableAggregates",
    "ConstantFolding",
    "FilterMerge",
    "JoinReductions",
    "EquivalencePropagation",
    "PredicatePushdown",
    "SharedCteFilters",
    "WindowTopNPushdown",
    "ProjectionPruning",
    "ExistentialSelfJoin",
    "LimitPushdown",
    "RedundantElimination",
    "GroupedMembership",
    "CommonSubplans",
    "FinalProjectionPruning",
    "JoinReorder",
];

struct Input {
    direction: &'static str,
    seed: u64,
    setup: String,
}

impl Input {
    fn checked<T, E: Debug>(&self, r: Result<T, E>, sql: &str, mode: &str) -> T {
        r.unwrap_or_else(|e| {
            panic!(
                "{} seed {} {mode}: {e:?}\n{}\n{sql}",
                self.direction, self.seed, self.setup
            )
        })
    }

    fn physical_rows(
        &self,
        ctx: &SessionContext,
        plan: &LogicalPlan,
        sql: &str,
        mode: &str,
    ) -> Vec<Vec<ScalarValue>> {
        let catalog = self.checked(
            ctx.catalog_for_plan_tables(&plan.referenced_tables(), false),
            sql,
            mode,
        );
        let planner = PhysicalPlanner::new_with_stats(ctx.config(), &catalog, Some(ctx));
        let physical = self.checked(planner.plan(plan), sql, mode);
        let (batches, _) = self.checked(ctx.execute_physical(&physical), sql, mode);
        let mut rows = self.checked(
            concat_batches_to_rows(Arc::new(plan.schema()), &batches),
            sql,
            mode,
        );
        rows.sort();
        rows
    }

    fn compare(
        &self,
        ctx: &SessionContext,
        sql: &str,
        workers: usize,
        threshold: u64,
        hits: &mut BTreeSet<&'static str>,
    ) {
        let query = self.checked(ctx.fixture_query(sql), sql, "bind");
        let bound = query.logical_plan();
        let mut expected = self.checked(eval_oracle(bound, ctx), sql, "bound oracle");
        expected.sort();
        let optimizer = || Optimizer::for_worker_pool(workers, threshold);
        let optimized = self.checked(
            optimizer().optimize_with_trace_and_stats(bound.clone(), Some(ctx)),
            sql,
            "optimize",
        );
        let actual = self.physical_rows(ctx, &optimized.plan, sql, "default rules");
        assert_eq!(
            actual, expected,
            "{} seed {} workers {workers} threshold {threshold}\n{}\n{sql}",
            self.direction, self.seed, self.setup
        );
        hits.extend(
            optimized
                .trace
                .iter()
                .filter(|step| step.changed)
                .map(|step| step.rule_name),
        );
        for rule in RULES {
            let alternate = self.checked(
                optimizer()
                    .without_rule(rule)
                    .optimize_with_stats(bound.clone(), Some(ctx)),
                sql,
                rule,
            );
            // Without mandatory subquery lowering a bound correlated expression can still
            // be present. The interpreter can execute this logical representation directly.
            let rows = if rule == "SubqueryDecorrelation" {
                let mut rows = self.checked(eval_oracle(&alternate, ctx), sql, rule);
                rows.sort();
                rows
            } else {
                self.physical_rows(ctx, &alternate, sql, rule)
            };
            assert_eq!(
                rows, expected,
                "{} seed {} without {rule}, workers {workers}, threshold {threshold}\n{}\n{sql}",
                self.direction, self.seed, self.setup
            );
        }
    }

    fn check_filter(&self, ctx: &SessionContext, source: &str, limit: u64) {
        let condition = format!("probe<{limit}");
        let filtered = format!("SELECT COUNT(*) FROM ({source}) q WHERE {condition}");
        let projected = format!("SELECT COUNT(CASE WHEN {condition} THEN 1 END) FROM ({source}) q");
        let result = |sql: &str| {
            let q = self.checked(ctx.fixture_query(sql), sql, "NoREC");
            let batches = self.checked(q.collect(), sql, "NoREC");
            self.checked(
                concat_batches_to_rows(Arc::new(q.schema()), &batches),
                sql,
                "NoREC",
            )
        };
        assert_eq!(
            result(&filtered),
            result(&projected),
            "NoREC {} seed {}\n{}\n{filtered}\n{projected}",
            self.direction,
            self.seed,
            self.setup
        );
        let unrestricted = format!("SELECT probe FROM ({source}) q");
        let restricted = format!("{unrestricted} WHERE {condition}");
        let estimate = |sql: &str| {
            let q = self.checked(ctx.fixture_query(sql), sql, "CERT");
            let p = self.checked(q.optimized_plan(), sql, "CERT");
            goose_ir::stats::cardinality::estimate_cardinality(&p, Some(ctx)).est_rows
        };
        let before = estimate(&unrestricted);
        let after = estimate(&restricted);
        assert!(after<=before,"CERT {} seed {}: restricted estimate {after} exceeds {before}\n{}\n{unrestricted}\n{restricted}",self.direction,self.seed,self.setup);
    }
}

fn run(direction: &'static str, start: u64, count: u64, workers: usize, threshold: u64) {
    let mut totals = BTreeMap::new();
    for offset in 0..count {
        let seed = start.wrapping_add(offset);
        let mut rng = generator::stream(direction, seed);
        let mut ctx = SessionContext::with_config(ExecutionConfig::default().with_num_drivers(1));
        let mut input = Input {
            direction,
            seed,
            setup: String::new(),
        };
        for i in 0..if direction == "joins" { 6 } else { 2 } {
            let name = format!("t{i}");
            let values = generator::rows(&mut rng, i);
            let select = format!("SELECT * FROM (VALUES {values}) t(id,k,v)");
            input
                .setup
                .push_str(&format!("CREATE TABLE {name} AS {select};\n"));
            let q = input.checked(ctx.fixture_query(&select), &select, "setup");
            let schema = q.schema();
            let batches = input.checked(q.collect(), &select, "setup");
            ctx.register_memory(name, schema, batches);
        }
        let mut hits = BTreeSet::new();
        for sql in generator::queries(direction, &mut rng) {
            input.compare(&ctx, &sql, workers, threshold, &mut hits);
        }
        let probe = match direction {
            "joins" => "SELECT a.v AS probe FROM t0 a LEFT JOIN t1 b ON a.k=b.k",
            "subqueries" => "SELECT v AS probe FROM t0 WHERE k IN (SELECT k FROM t1)",
            "aggregate_window" => "SELECT COUNT(*) AS probe FROM t0 GROUP BY k",
            "sets_ctes" => {
                "WITH x AS (SELECT v FROM t0) SELECT v AS probe FROM x UNION ALL SELECT v FROM t1"
            }
            _ => "SELECT v AS probe FROM t0 WHERE k IS NOT NULL",
        };
        input.check_filter(&ctx, probe, rng.gen_range(2, 6));
        for rule in hits {
            *totals.entry(rule).or_insert(0u64) += 1;
        }
    }
    for name in RULES {
        eprintln!(
            "{direction} workers={workers} broadcast={threshold} {name} {}/{count}",
            totals.get(name).unwrap_or(&0)
        );
    }
    for &(name, percent) in generator::thresholds(direction) {
        let hits = totals.get(name).copied().unwrap_or_default();
        assert!(u128::from(hits)*100>=u128::from(count)*u128::from(percent),
            "{direction} start={start} workers={workers} threshold={threshold}: {name} changed {hits}/{count}, minimum {percent}%");
    }
}

#[test]
fn optimizer_rule_coverage_and_differential_results() {
    let env = GlobalContext::global();
    let choice = env.env_var("GOOSE_SQL_DIRECTION");
    let start = env
        .env_var("GOOSE_SQL_TEST_SEED")
        .map_or(0, |s| s.parse().expect("invalid starting seed"));
    let count = env
        .env_var("GOOSE_SQL_TEST_CASES")
        .map_or(4, |s| s.parse().expect("invalid case count"));
    assert!(count > 0);
    assert!(
        choice
            .as_deref()
            .is_none_or(|d| generator::DIRECTIONS.contains(&d)),
        "unknown direction {choice:?}"
    );
    let default = ExecutionConfig::default().broadcast_threshold_bytes;
    for direction in generator::DIRECTIONS {
        if choice.as_deref().is_some_and(|d| d != direction) {
            continue;
        }
        if direction == "joins" {
            for workers in [1, 4] {
                for threshold in [0, default] {
                    run(direction, start, count, workers, threshold);
                }
            }
        } else {
            run(direction, start, count, 1, default);
        }
    }
}
