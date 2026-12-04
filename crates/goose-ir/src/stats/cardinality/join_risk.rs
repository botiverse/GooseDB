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

use crate::stats::CardinalityEstimate;
use crate::stats::Estimate;
use crate::LogicalPlan;
use crate::StatisticsProvider;

/// Row limits survive projection, renaming and filtering. Table providers may
/// omit a limit when the snapshot only contains a statistical row estimate.
pub fn input_row_limit(mut plan: &LogicalPlan, stats: &dyn StatisticsProvider) -> Option<u64> {
    loop {
        match plan {
            LogicalPlan::Project { input, .. }
            | LogicalPlan::SubqueryAlias { input, .. }
            | LogicalPlan::Filter { input, .. } => plan = input,
            LogicalPlan::TableScan(scan) => {
                return stats.table_stats(&scan.table_name)?.num_rows?.upper_bound()
            }
            _ => return None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum JoinRowsSource {
    Uniform,
    KeyDomain,
    UnknownMultiplicity,
    InputProduct,
}

impl std::fmt::Display for JoinRowsSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Uniform => "default:max-base-selectivity",
            Self::KeyDomain => "derived:key-domain",
            Self::UnknownMultiplicity => "risk:unknown-key-multiplicity",
            Self::InputProduct => "bound:input-row-product",
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct JoinRows<T> {
    pub rows: T,
    pub source: JoinRowsSource,
}

#[derive(Debug, Clone, Copy)]
pub struct JoinEstimate {
    pub assumed_domain: f64,
    uniform_rows: f64,
    pub point: JoinRows<f64>,
    pub risk: JoinRows<f64>,
    pub upper: Option<JoinRows<u128>>,
}

fn input_product(limits: [Option<u64>; 2]) -> Option<JoinRows<u128>> {
    let (a, b) = limits[0].zip(limits[1])?;
    Some(JoinRows {
        rows: u128::from(a) * u128::from(b),
        source: JoinRowsSource::InputProduct,
    })
}

/// Two inputs with unmeasured equality keys. S is a costing prior for the
/// common domain: the smallest base in the equality class, optionally narrowed
/// by the supplied caps on both distinct counts. It need not bound either input's NDV.
/// Under a uniform prior on D = 1..S and uniform values conditional on D,
/// the expected match rate is sum(1/D)/S = H(S)/S. A certified product of
/// input row limits is an independent upper bound even for skewed data.
pub fn uncertain_join(
    left: CardinalityEstimate,
    right: CardinalityEstimate,
    class_size: f64,
    domains: [Option<Estimate<u64>>; 2],
    limits: [Option<u64>; 2],
) -> Option<JoinEstimate> {
    let measured = domains.map(|value| value.and_then(Estimate::point).map(|n| n.max(1) as f64));
    if measured.iter().all(Option::is_some) {
        return None;
    }
    let cap = domains[0]
        .and_then(Estimate::upper_bound)
        .zip(domains[1].and_then(Estimate::upper_bound))
        .map(|(l, r)| l.max(r));
    let size = cap
        .map_or(class_size, |n| class_size.min(n as f64))
        .round()
        .max(1.);
    // With one measured marginal K, a uniform join uses max(D,K) as its
    // denominator: the first min(K,S) terms have the same match rate.
    let match_rate = match measured.into_iter().flatten().next() {
        None => harmonic(size) / size,
        Some(k) if k >= size => 1. / k,
        Some(k) => (1. + harmonic(size) - harmonic(k)) / size,
    };
    let product = left.est_rows * right.est_rows;
    let uniform_rows = product / left.base_rows.min(right.base_rows).max(1.);
    let point_domain = cap
        .map_or(left.base_rows.min(right.base_rows), |n| n as f64)
        .max(1.);
    let point = product / point_domain;
    let upper = input_product(limits);
    let safe = |rows: f64| upper.map_or(rows, |bound| rows.min(bound.rows as f64));
    Some(JoinEstimate {
        assumed_domain: size,
        uniform_rows,
        point: JoinRows {
            rows: safe(point),
            source: if cap.is_some() {
                JoinRowsSource::KeyDomain
            } else {
                JoinRowsSource::Uniform
            },
        },
        risk: JoinRows {
            rows: safe(product * match_rate.min(1.)).max(safe(point)),
            source: JoinRowsSource::UnknownMultiplicity,
        },
        upper,
    })
}

fn harmonic(size: f64) -> f64 {
    // Sum small domains exactly. At S > 32, the next Euler–Maclaurin term
    // 1/(120*S^4) contributes less than 3e-10 to the mean probability.
    if size <= 32. {
        (1..=size as u32).map(|d| 1. / f64::from(d)).sum()
    } else {
        size.ln() + std::f64::consts::EULER_GAMMA + 0.5 / size - 1. / (12. * size.powi(2))
    }
}

/// Price a subset under one uncertain key domain at a time. Without joint
/// statistics, multiplying their uncertainty factors would assume independent
/// fanouts. Take the highest of these alternative scenarios, in output rows.
pub fn price_join_uncertainty(point: f64, alternatives: impl Iterator<Item = JoinEstimate>) -> f64 {
    alternatives.fold(point, |largest, estimate| {
        if estimate.uniform_rows == 0. {
            largest
        } else {
            largest.max(point * (estimate.risk.rows / estimate.uniform_rows))
        }
    })
}

#[cfg(test)]
mod uncertainty_tests {
    use super::*;
    use crate::stats::Provenance;

    #[test]
    fn uniform_domain_prior_is_the_mean_of_the_conditional_match_rates() {
        let rows = CardinalityEstimate {
            base_rows: 1024.,
            est_rows: 128.,
        };
        for n in [1u32, 2, 25, 33, 1024] {
            let expected = (1..=n).map(|d| 128. * 128. / f64::from(d)).sum::<f64>() / f64::from(n);
            let evidence =
                uncertain_join(rows, rows, f64::from(n), [None; 2], [Some(1024); 2]).unwrap();
            assert!((evidence.risk.rows - expected).abs() < expected * 2e-8);
            assert_eq!(evidence.point.rows, 16.);
            assert_eq!(evidence.upper.unwrap().rows, 1024 * 1024);
        }
    }

    #[test]
    fn missing_domains_and_certificates_are_independent() {
        let rows = CardinalityEstimate {
            base_rows: 100.,
            est_rows: 50.,
        };
        let bound = |limit| {
            Some(Estimate::Upper {
                limit,
                source: Provenance::LiteralDomain,
            })
        };
        let unknown = uncertain_join(rows, rows, 100., [None; 2], [None; 2]).unwrap();
        let one_cap = uncertain_join(rows, rows, 100., [bound(3), None], [None; 2]).unwrap();
        assert_eq!(one_cap.risk.rows, unknown.risk.rows);
        assert!(one_cap.upper.is_none());
        let both =
            uncertain_join(rows, rows, 100., [bound(3), bound(5)], [Some(u64::MAX); 2]).unwrap();
        assert_eq!(both.point.rows, 500.);
        assert!(both.risk.rows > one_cap.risk.rows);
        assert_eq!(both.upper.unwrap().rows, u128::from(u64::MAX).pow(2));
        let point = Estimate::Point {
            value: 7,
            source: Provenance::Catalog,
        };
        let partial = uncertain_join(rows, rows, 25., [Some(point), None], [None; 2]).unwrap();
        let expected = (1..=25).map(|d| 2500. / f64::from(d.max(7))).sum::<f64>() / 25.;
        assert!((partial.risk.rows - expected).abs() < 1e-8);
        assert!(uncertain_join(rows, rows, 100., [Some(point); 2], [None; 2]).is_none());
        let empty = uncertain_join(rows, rows, 100., [None; 2], [Some(0), Some(100)]).unwrap();
        assert_eq!((empty.risk.rows, empty.point.rows), (0., 0.));
    }
}
