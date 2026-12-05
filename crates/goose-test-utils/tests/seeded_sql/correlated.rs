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

use super::*;

type Row = (Option<i64>, Option<i64>);

fn rows(rng: &mut SplitMixRng) -> Vec<Row> {
    let value = |rng: &mut SplitMixRng| match rng.gen_range(0, 8) {
        0 | 1 => None,
        n => Some(n as i64 - 5),
    };
    (0..rng.gen_range(1, 12))
        .map(|_| (value(rng), value(rng)))
        .collect()
}

fn relation(rows: &[Row], alias: &str) -> String {
    let literal =
        |v: Option<i64>| v.map_or_else(|| "CAST(NULL AS BIGINT)".into(), |x| x.to_string());
    let tuples: Vec<_> = rows
        .iter()
        .map(|&(k, v)| format!("({},{})", literal(k), literal(v)))
        .collect();
    format!("(VALUES {}) {alias}(k,v)", tuples.join(","))
}

#[test]
fn correlated_subqueries_match_per_outer_row_evaluation() {
    let start = setting("GOOSE_SQL_TEST_SEED", 0);
    let ctx = SessionContext::new();
    for offset in 0..setting("GOOSE_SQL_TEST_CASES", 12) {
        let seed = start.wrapping_add(offset);
        let mut rng = SplitMixRng::new(seed ^ 0x98d7_bb01);
        let mut outer = rows(&mut rng);
        let mut inner = rows(&mut rng);
        outer.extend([
            (Some(42), Some(1)),
            (Some(42), Some(1)),
            (Some(43), None),
            (None, None),
        ]);
        inner.extend([(Some(42), Some(1)), (Some(42), None), (None, Some(2))]);
        let inclusive = rng.gen_range(0, 2) != 0;
        let op = if inclusive { "<=" } else { "=" };
        let rhs = format!("FROM {} WHERE i.k {op} o.k", relation(&inner, "i"));
        let comparison = rng.gen_range(0, 6);
        let symbol = ["=", "<>", "<", "<=", ">", ">="][comparison as usize];
        let sql = format!(
            "SELECT o.k, o.v, EXISTS (SELECT 1 {rhs}), o.v IN (SELECT i.v {rhs}),
             (SELECT COUNT(i.v) {rhs}), (SELECT MIN(i.v) {rhs}),
             o.v {symbol} ANY (SELECT i.v {rhs}), o.v {symbol} ALL (SELECT i.v {rhs}),
             (SELECT MAX(g.n) FROM (SELECT COUNT(*) n {rhs}) g)
             FROM {}",
            relation(&outer, "o")
        );
        let case = Case {
            seed,
            drivers: ctx.config().num_drivers,
            sql,
        };
        let query = case.checked(ctx.fixture_query(&case.sql));
        let mut actual = case.checked(concat_batches_to_rows(
            Arc::new(query.schema()),
            &case.checked(query.collect()),
        ));
        let integer = |x: Option<i64>| {
            x.map_or(
                ScalarValue::Null(goose_ir::DataType::Int64),
                ScalarValue::Int64,
            )
        };
        let mut expected = Vec::new();
        for &(k, v) in &outer {
            let values: Vec<_> = inner
                .iter()
                .filter(|(inner_key, _)| match (*inner_key, k) {
                    (Some(a), Some(b)) if inclusive => a <= b,
                    (Some(a), Some(b)) => a == b,
                    _ => false,
                })
                .map(|&(_, v)| v)
                .collect();
            let is_member = if v.is_some() && values.contains(&v) {
                ScalarValue::Boolean(true)
            } else if !values.is_empty() && (v.is_none() || values.contains(&None)) {
                ScalarValue::Null(goose_ir::DataType::Boolean)
            } else {
                ScalarValue::Boolean(false)
            };
            let comparisons: Vec<_> = values
                .iter()
                .map(|&item| {
                    v.zip(item).map(|(left, right)| match comparison {
                        0 => left == right,
                        1 => left != right,
                        2 => left < right,
                        3 => left <= right,
                        4 => left > right,
                        _ => left >= right,
                    })
                })
                .collect();
            let quantified = |all: bool| {
                if comparisons.contains(&Some(!all)) {
                    ScalarValue::Boolean(!all)
                } else if comparisons.contains(&None) {
                    ScalarValue::Null(goose_ir::DataType::Boolean)
                } else {
                    ScalarValue::Boolean(all)
                }
            };
            expected.push(vec![
                integer(k),
                integer(v),
                ScalarValue::Boolean(!values.is_empty()),
                is_member,
                ScalarValue::Int64(values.iter().flatten().count() as i64),
                integer(values.iter().flatten().min().copied()),
                quantified(false),
                quantified(true),
                integer(Some(values.len() as i64)),
            ]);
        }
        actual.sort();
        expected.sort();
        assert_eq!(actual, expected, "seed {seed}\n{}", case.sql);
    }
}
