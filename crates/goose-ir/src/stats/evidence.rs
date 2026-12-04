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

//! Evidence supplied by a statistics source. A costing value can be used to
//! rank plans; only a measured exact value or a proven cap bounds the domain.
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provenance {
    Catalog,
    ColumnRange,
    ParquetFooter,
    LiteralDomain,
    IcebergTheta { snapshot: i64 },
}

impl fmt::Display for Provenance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Catalog => f.write_str("catalog"),
            Self::ColumnRange => f.write_str("column-range"),
            Self::ParquetFooter => f.write_str("parquet-footer"),
            Self::LiteralDomain => f.write_str("literal-domain"),
            Self::IcebergTheta { snapshot } => write!(f, "iceberg-theta,snapshot={snapshot}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Estimate<T> {
    Exact {
        value: T,
        source: Provenance,
    },
    Point {
        value: T,
        source: Provenance,
    },
    Upper {
        limit: T,
        source: Provenance,
    },
    /// A model of a filtered domain with an independently proven cap.
    Capped {
        point: T,
        limit: T,
        source: Provenance,
    },
    Sketch {
        point: T,
        interval: Option<(T, T)>,
        source: Provenance,
    },
}

impl<T: Copy> Estimate<T> {
    pub fn costing_value(self) -> T {
        match self {
            Self::Exact { value, .. } | Self::Point { value, .. } => value,
            Self::Upper { limit, .. } => limit,
            Self::Capped { point, .. } | Self::Sketch { point, .. } => point,
        }
    }

    pub fn upper_bound(self) -> Option<T> {
        match self {
            Self::Exact { value, .. }
            | Self::Upper { limit: value, .. }
            | Self::Capped { limit: value, .. } => Some(value),
            Self::Point { .. } | Self::Sketch { .. } => None,
        }
    }
}

impl<T: Copy + Ord> Estimate<T> {
    pub fn restricted_to(self, limit: T, source: Provenance) -> Self {
        let limit = self.upper_bound().map_or(limit, |old| old.min(limit));
        let point = self.costing_value();
        if point < limit {
            Self::Capped {
                point,
                limit,
                source,
            }
        } else {
            Self::Upper { limit, source }
        }
    }
}

impl<T: fmt::Display> fmt::Display for Estimate<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exact { value, source } => write!(f, "exact({source}):point={value}"),
            Self::Point { value, source } => write!(f, "stats({source}):point={value}"),
            Self::Upper { limit, source } => write!(f, "bound({source}):hi={limit}"),
            Self::Capped {
                point,
                limit,
                source,
            } => write!(f, "derived({source}):point={point}:hi={limit}"),
            Self::Sketch {
                point,
                interval,
                source,
            } => {
                write!(f, "sketch({source}):point={point}")?;
                if let Some((lo, hi)) = interval {
                    write!(f, ":lo={lo}:hi={hi}")?;
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confidence_intervals_do_not_prove_cardinality_bounds() {
        let sketch = Estimate::Sketch {
            point: 8,
            interval: Some((6, 10)),
            source: Provenance::IcebergTheta { snapshot: 17 },
        };
        assert_eq!(sketch.upper_bound(), None);
        let filtered = sketch.restricted_to(20, Provenance::LiteralDomain);
        assert_eq!(filtered.costing_value(), 8);
        assert_eq!(filtered.upper_bound(), Some(20));
        let smaller = filtered.restricted_to(3, Provenance::LiteralDomain);
        assert_eq!(smaller.costing_value(), 3);
        assert_eq!(smaller.upper_bound(), Some(3));
    }
}
