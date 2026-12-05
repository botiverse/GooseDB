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
pub const KINDS: [&str; 5] = ["head", "get", "range", "list", "other"];

#[derive(Default, Debug, Clone)]
pub struct Totals {
    pub requests: u64,
    /// Bytes actually written as response bodies; a HEAD transfers none.
    pub body_bytes: u64,
    /// Object sizes advertised in `Content-Length`, kept apart from transferred bytes.
    pub content_length_bytes: u64,
    /// Cumulative server processing time, excluding any injected delay.
    pub processing_us: u64,
    /// Fixed-bucket histogram of processing time, in microseconds.
    pub histogram_us: BTreeMap<u64, u64>,
}

impl Totals {
    fn record(&mut self, body_bytes: u64, content_length: u64, processing: Duration) {
        self.requests += 1;
        self.body_bytes += body_bytes;
        self.content_length_bytes += content_length;
        self.processing_us += processing.as_micros() as u64;
        *self.histogram_us.entry(bucket_us(processing)).or_default() += 1;
    }

    fn quantile(&self, fraction: f64) -> u64 {
        let total: u64 = self.histogram_us.values().sum();
        if total == 0 {
            return 0;
        }
        let target = (total as f64 * fraction).ceil() as u64;
        let mut seen = 0;
        for (bucket, count) in &self.histogram_us {
            seen += count;
            if seen >= target {
                return *bucket;
            }
        }
        *self.histogram_us.keys().next_back().unwrap_or(&0)
    }

    fn to_json(&self) -> serde_json::Value {
        json!({
            "requests": self.requests,
            "body_bytes": self.body_bytes,
            "content_length_bytes": self.content_length_bytes,
            "processing_us_total": self.processing_us,
            "processing_us_mean": if self.requests == 0 {
                0.0
            } else {
                self.processing_us as f64 / self.requests as f64
            },
            "processing_us_p50": self.quantile(0.50),
            "processing_us_p95": self.quantile(0.95),
            "processing_us_p99": self.quantile(0.99),
            "histogram_us": self.histogram_us,
        })
    }
}

/// Processing-time bucket, in microseconds: 1, 2, 4, ... up to one second, then one
/// bucket. Finer than milliseconds because a served read is often far below one.
fn bucket_us(processing: Duration) -> u64 {
    let micros = processing.as_micros() as u64;
    if micros <= 1 {
        return 1;
    }
    if micros > 1_000_000 {
        return 1_048_576;
    }
    micros.next_power_of_two()
}

pub fn request_kind(method: &Method, query: &str, ranged: bool) -> &'static str {
    if query.contains("list-type=2") {
        "list"
    } else if *method == Method::HEAD {
        "head"
    } else if *method == Method::GET {
        // A ranged read transfers a different amount from a whole-object read, so the
        // two are reported apart and a throughput figure cannot mix them.
        if ranged {
            "range"
        } else {
            "get"
        }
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
    pub fn record(
        &self,
        kind: &'static str,
        path: &str,
        body_bytes: u64,
        content_length: u64,
        processing: Duration,
    ) {
        if let Ok(mut map) = self.by_kind.lock() {
            map.entry(kind)
                .or_default()
                .record(body_bytes, content_length, processing);
        }
        let prefix = prefix_of(path);
        if let Ok(mut map) = self.by_prefix.lock() {
            map.entry(prefix)
                .or_default()
                .record(body_bytes, content_length, processing);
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
        stats.record(
            "get",
            "/b/data/one.parquet",
            100,
            100,
            Duration::from_millis(3),
        );
        stats.record(
            "range",
            "/b/data/two.parquet",
            50,
            4000,
            Duration::from_millis(5),
        );
        stats.record(
            "head",
            "/b/data/one.parquet",
            0,
            4000,
            Duration::from_millis(1),
        );
        let snapshot = stats.snapshot();
        assert_eq!(snapshot["by_request_type"]["get"]["requests"], 1);
        assert_eq!(snapshot["by_request_type"]["get"]["body_bytes"], 100);
        assert_eq!(snapshot["by_request_type"]["range"]["requests"], 1);
        assert_eq!(snapshot["by_request_type"]["range"]["body_bytes"], 50);
        assert_eq!(
            snapshot["by_request_type"]["range"]["content_length_bytes"],
            4000
        );
        // A HEAD transfers no body; only the advertised object size is recorded.
        assert_eq!(snapshot["by_request_type"]["head"]["requests"], 1);
        assert_eq!(snapshot["by_request_type"]["head"]["body_bytes"], 0);
        assert_eq!(
            snapshot["by_request_type"]["head"]["content_length_bytes"],
            4000
        );
        assert_eq!(snapshot["by_prefix"]["/b/data"]["requests"], 3);
        assert!(
            snapshot["by_request_type"]["get"]["processing_us_p50"]
                .as_u64()
                .unwrap()
                >= 1000
        );
    }

    #[test]
    fn buckets_grow_with_processing_time() {
        assert_eq!(bucket_us(Duration::from_micros(1)), 1);
        assert_eq!(bucket_us(Duration::from_micros(3)), 4);
        assert_eq!(bucket_us(Duration::from_millis(3)), 4096);
        // Anything slower than a second shares the last bucket.
        assert_eq!(bucket_us(Duration::from_secs(120)), 1_048_576);
    }
}
