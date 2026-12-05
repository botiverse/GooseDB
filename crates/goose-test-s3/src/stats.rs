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

//! Per-request statistics, so a client-side timing can be split into server work and
//! everything else.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use hyper::Method;
use serde_json::json;

/// The kinds of request the store reports separately.
pub const KINDS: [&str; 4] = ["head", "get", "list", "other"];

#[derive(Default, Debug, Clone)]
pub struct Totals {
    pub requests: u64,
    pub bytes: u64,
    /// Cumulative server processing time, excluding any injected delay.
    pub processing_ns: u64,
    /// Fixed-bucket histogram of processing time, in milliseconds.
    pub histogram: BTreeMap<u64, u64>,
}

impl Totals {
    fn record(&mut self, bytes: u64, processing: Duration) {
        self.requests += 1;
        self.bytes += bytes;
        self.processing_ns += processing.as_nanos() as u64;
        let bucket = bucket_ms(processing);
        *self.histogram.entry(bucket).or_default() += 1;
    }

    fn quantile(&self, fraction: f64) -> u64 {
        let total: u64 = self.histogram.values().sum();
        if total == 0 {
            return 0;
        }
        let target = (total as f64 * fraction).ceil() as u64;
        let mut seen = 0;
        for (bucket, count) in &self.histogram {
            seen += count;
            if seen >= target {
                return *bucket;
            }
        }
        *self.histogram.keys().next_back().unwrap_or(&0)
    }

    fn to_json(&self) -> serde_json::Value {
        json!({
            "requests": self.requests,
            "bytes": self.bytes,
            "processing_ms_total": self.processing_ns as f64 / 1e6,
            "processing_ms_mean": if self.requests == 0 { 0.0 } else { self.processing_ns as f64 / 1e6 / self.requests as f64 },
            "processing_ms_p50": self.quantile(0.50),
            "processing_ms_p95": self.quantile(0.95),
            "processing_ms_p99": self.quantile(0.99),
            "histogram_ms": self.histogram,
        })
    }
}

/// Processing-time bucket: 1, 2, 4, ... 64 ms, then one bucket for anything slower.
fn bucket_ms(processing: Duration) -> u64 {
    let millis = processing.as_millis() as u64;
    if millis <= 1 {
        return 1;
    }
    if millis > 64 {
        return 64_000;
    }
    millis.next_power_of_two()
}

pub fn request_kind(method: &Method, _path: &str, query: &str) -> &'static str {
    if query.contains("list-type=2") {
        "list"
    } else if *method == Method::HEAD {
        "head"
    } else if *method == Method::GET {
        "get"
    } else {
        "other"
    }
}

#[derive(Default, Debug)]
pub struct Stats {
    by_kind: Mutex<BTreeMap<&'static str, Totals>>,
    by_prefix: Mutex<BTreeMap<String, Totals>>,
}

impl Stats {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one served request. The prefix is the first two path segments, which
    /// is what a single query run writes under.
    pub fn record(&self, kind: &'static str, path: &str, bytes: u64, processing: Duration) {
        if let Ok(mut map) = self.by_kind.lock() {
            map.entry(kind).or_default().record(bytes, processing);
        }
        let prefix = prefix_of(path);
        if let Ok(mut map) = self.by_prefix.lock() {
            map.entry(prefix).or_default().record(bytes, processing);
        }
    }

    pub fn snapshot(&self) -> serde_json::Value {
        let by_kind = self
            .by_kind
            .lock()
            .map(|map| map.clone())
            .unwrap_or_default();
        let by_prefix = self
            .by_prefix
            .lock()
            .map(|map| map.clone())
            .unwrap_or_default();
        let mut kinds = serde_json::Map::new();
        for kind in KINDS {
            let totals = by_kind.get(kind).cloned().unwrap_or_default();
            kinds.insert(kind.to_owned(), totals.to_json());
        }
        let mut prefixes = serde_json::Map::new();
        for (prefix, totals) in by_prefix {
            prefixes.insert(prefix, totals.to_json());
        }
        json!({ "by_request_type": kinds, "by_prefix": prefixes })
    }
}

/// `/<bucket>/<first>/<second>` becomes `/bucket/first`, the granularity of one run.
fn prefix_of(path: &str) -> String {
    let mut parts = path.trim_start_matches('/').split('/');
    let bucket = parts.next().unwrap_or("");
    match parts.next() {
        Some(first) if !first.is_empty() => format!("/{bucket}/{first}"),
        _ => format!("/{bucket}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_and_prefixes_are_counted_separately() {
        let stats = Stats::new();
        stats.record("get", "/b/data/one.parquet", 100, Duration::from_millis(3));
        stats.record("get", "/b/data/two.parquet", 50, Duration::from_millis(5));
        stats.record("head", "/b/data/one.parquet", 0, Duration::from_millis(1));
        let snapshot = stats.snapshot();
        assert_eq!(snapshot["by_request_type"]["get"]["requests"], 2);
        assert_eq!(snapshot["by_request_type"]["get"]["bytes"], 150);
        assert_eq!(snapshot["by_request_type"]["head"]["requests"], 1);
        assert_eq!(snapshot["by_prefix"]["/b/data"]["requests"], 3);
        assert!(
            snapshot["by_request_type"]["get"]["processing_ms_p50"]
                .as_u64()
                .unwrap()
                >= 1
        );
    }

    #[test]
    fn buckets_grow_with_processing_time() {
        assert_eq!(bucket_ms(Duration::from_micros(100)), 1);
        assert_eq!(bucket_ms(Duration::from_millis(3)), 4);
        assert_eq!(bucket_ms(Duration::from_millis(40)), 64);
        // Anything slower than 64 ms shares the last bucket.
        assert_eq!(bucket_ms(Duration::from_millis(100)), 64_000);
        assert_eq!(bucket_ms(Duration::from_secs(120)), 64_000);
    }
}
