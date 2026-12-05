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

//! Additive per-exchange measurements. A shared endpoint denotes work performed
//! once for several peers, for example encoding a broadcast before fan-out.
use std::collections::BTreeMap;
use std::sync::Arc;

use parking_lot::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ShuffleEdge {
    pub exchange: u64,
    pub sender: Option<u32>,
    pub receiver: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum ShuffleMetric {
    EncodedFrames,
    RawBytes,
    EncodedBytes,
    EncodeCpuNs,
    CompressCpuNs,
    SentFrames,
    SentBytes,
    ReceivedFrames,
    ReceivedBytes,
    SendCpuNs,
    ReceiveCpuNs,
    DecodeCpuNs,
    CreditWaitNs,
    InputWaitNs,
    InboxSpillBytes,
    RetainedSpillBytes,
    UnavailableCpuSamples,
    SentWireBytes,
    ReceivedWireBytes,
    PullSendCpuNs,
    PullReceiveCpuNs,
    PullReadNs,
    ObjectGetRequests,
    ObjectGetBytes,
    ObjectGetIncomplete,
    ObjectGetNs,
    ObjectGetUnder1ms,
    ObjectGetUnder5ms,
    ObjectGetUnder20ms,
    ObjectGetUnder100ms,
    ObjectGetUnder500ms,
    ObjectGetSlow,
    ObjectPutRequests,
    ObjectPutBytes,
    ObjectPutIncomplete,
    ObjectPutNs,
    ObjectPutUnder1ms,
    ObjectPutUnder5ms,
    ObjectPutUnder20ms,
    ObjectPutUnder100ms,
    ObjectPutUnder500ms,
    ObjectPutSlow,
    ObjectReadWaitNs,
}

impl ShuffleMetric {
    pub const ALL: &[Self] = &[
        Self::EncodedFrames,
        Self::RawBytes,
        Self::EncodedBytes,
        Self::EncodeCpuNs,
        Self::CompressCpuNs,
        Self::SentFrames,
        Self::SentBytes,
        Self::ReceivedFrames,
        Self::ReceivedBytes,
        Self::SendCpuNs,
        Self::ReceiveCpuNs,
        Self::DecodeCpuNs,
        Self::CreditWaitNs,
        Self::InputWaitNs,
        Self::InboxSpillBytes,
        Self::RetainedSpillBytes,
        Self::UnavailableCpuSamples,
        Self::SentWireBytes,
        Self::ReceivedWireBytes,
        Self::PullSendCpuNs,
        Self::PullReceiveCpuNs,
        Self::PullReadNs,
        Self::ObjectGetRequests,
        Self::ObjectGetBytes,
        Self::ObjectGetIncomplete,
        Self::ObjectGetNs,
        Self::ObjectGetUnder1ms,
        Self::ObjectGetUnder5ms,
        Self::ObjectGetUnder20ms,
        Self::ObjectGetUnder100ms,
        Self::ObjectGetUnder500ms,
        Self::ObjectGetSlow,
        Self::ObjectPutRequests,
        Self::ObjectPutBytes,
        Self::ObjectPutIncomplete,
        Self::ObjectPutNs,
        Self::ObjectPutUnder1ms,
        Self::ObjectPutUnder5ms,
        Self::ObjectPutUnder20ms,
        Self::ObjectPutUnder100ms,
        Self::ObjectPutUnder500ms,
        Self::ObjectPutSlow,
        Self::ObjectReadWaitNs,
    ];

    /// Display each observation once, on the side that performed the work.
    pub(crate) fn receiver_side(self) -> bool {
        use ShuffleMetric::*;
        matches!(
            self,
            ReceivedFrames
                | ReceivedBytes
                | ReceivedWireBytes
                | ReceiveCpuNs
                | PullReceiveCpuNs
                | DecodeCpuNs
                | InputWaitNs
                | InboxSpillBytes
                | PullReadNs
                | ObjectReadWaitNs
                | ObjectGetRequests
                | ObjectGetBytes
                | ObjectGetIncomplete
                | ObjectGetNs
                | ObjectGetUnder1ms
                | ObjectGetUnder5ms
                | ObjectGetUnder20ms
                | ObjectGetUnder100ms
                | ObjectGetUnder500ms
                | ObjectGetSlow
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::EncodedFrames => "encoded_frames",
            Self::RawBytes => "raw_bytes",
            Self::EncodedBytes => "encoded_bytes",
            Self::EncodeCpuNs => "encode_cpu_ns",
            Self::CompressCpuNs => "compress_cpu_ns",
            Self::SentFrames => "sent_frames",
            Self::SentBytes => "sent_bytes",
            Self::ReceivedFrames => "received_frames",
            Self::ReceivedBytes => "received_bytes",
            Self::SendCpuNs => "send_cpu_ns",
            Self::ReceiveCpuNs => "receive_cpu_ns",
            Self::DecodeCpuNs => "decode_cpu_ns",
            Self::CreditWaitNs => "credit_wait_ns",
            Self::InputWaitNs => "input_wait_ns",
            Self::InboxSpillBytes => "inbox_spill_bytes",
            Self::RetainedSpillBytes => "retained_spill_bytes",
            Self::SentWireBytes => "sent_wire_bytes",
            Self::ReceivedWireBytes => "received_wire_bytes",
            Self::PullSendCpuNs => "pull_send_cpu_ns",
            Self::PullReceiveCpuNs => "pull_receive_cpu_ns",
            Self::PullReadNs => "pull_read_ns",
            Self::ObjectGetRequests => "object_get_requests",
            Self::ObjectGetBytes => "object_get_bytes",
            Self::ObjectGetIncomplete => "object_get_incomplete",
            Self::ObjectGetNs => "object_get_ns",
            Self::ObjectGetUnder1ms => "object_get_under_1_ms",
            Self::ObjectGetUnder5ms => "object_get_1_to_5_ms",
            Self::ObjectGetUnder20ms => "object_get_5_to_20_ms",
            Self::ObjectGetUnder100ms => "object_get_20_to_100_ms",
            Self::ObjectGetUnder500ms => "object_get_100_to_500_ms",
            Self::ObjectGetSlow => "object_get_at_least_500_ms",
            Self::ObjectPutRequests => "object_put_requests",
            Self::ObjectPutBytes => "object_put_bytes",
            Self::ObjectPutIncomplete => "object_put_incomplete",
            Self::ObjectPutNs => "object_put_ns",
            Self::ObjectPutUnder1ms => "object_put_under_1_ms",
            Self::ObjectPutUnder5ms => "object_put_1_to_5_ms",
            Self::ObjectPutUnder20ms => "object_put_5_to_20_ms",
            Self::ObjectPutUnder100ms => "object_put_20_to_100_ms",
            Self::ObjectPutUnder500ms => "object_put_100_to_500_ms",
            Self::ObjectReadWaitNs => "object_read_wait_ns",
            Self::ObjectPutSlow => "object_put_at_least_500_ms",
            Self::UnavailableCpuSamples => "unavailable_cpu_samples",
        }
    }
}

pub type ShuffleCounters = BTreeMap<ShuffleMetric, u64>;
pub type ShuffleProfile = BTreeMap<ShuffleEdge, ShuffleCounters>;

pub fn merge(profile: &mut ShuffleProfile, other: &ShuffleProfile) {
    for (edge, counters) in other {
        let totals = profile.entry(*edge).or_default();
        for (metric, value) in counters {
            let count = totals.entry(*metric).or_default();
            *count = count.saturating_add(*value);
        }
    }
}

/// Bind one handle per stream or producer bucket, outside the row loop. The
/// map lock is used to find handles and to collect the completed job only.
#[derive(Default)]
pub(crate) struct ShuffleRecorder {
    peers: Mutex<BTreeMap<ShuffleEdge, PeerCounters>>,
}

pub(crate) type PeerCounters = Arc<Mutex<ShuffleCounters>>;

impl ShuffleRecorder {
    pub(crate) fn peer(&self, edge: ShuffleEdge) -> PeerCounters {
        self.peers.lock().entry(edge).or_default().clone()
    }

    pub(crate) fn snapshot(&self) -> ShuffleProfile {
        self.peers
            .lock()
            .iter()
            .filter_map(|(edge, peer)| {
                let counters = peer.lock();
                (!counters.is_empty()).then(|| (*edge, counters.clone()))
            })
            .collect()
    }
}

pub(crate) fn record(peer: &PeerCounters, values: &[(ShuffleMetric, u64)]) {
    let mut counters = peer.lock();
    for &(metric, value) in values {
        let count = counters.entry(metric).or_default();
        *count = count.saturating_add(value);
    }
}

pub(crate) fn cpu_now() -> Option<u64> {
    goose_ir::GlobalContext::current().thread_cpu_time_ns()
}

pub(crate) fn cpu_delta(metric: ShuffleMetric, start: Option<u64>) -> (ShuffleMetric, u64) {
    match start.and_then(|start| cpu_now()?.checked_sub(start)) {
        Some(ns) => (metric, ns),
        None => (ShuffleMetric::UnavailableCpuSamples, 1),
    }
}

/// Distributed profiles collect exchange counters by default. A coordinator
/// can disable the collector when measuring its overhead on the same plan.
pub(crate) fn enabled() -> bool {
    goose_ir::GlobalContext::current()
        .env_var("GOOSE_SHUFFLE_PROFILE")
        .as_deref()
        != Some("0")
}

pub(crate) fn observe_store(
    store: &Arc<dyn goose_vector::ShuffleStore>,
    peer: Option<PeerCounters>,
) -> Arc<dyn goose_vector::ShuffleStore> {
    use ShuffleMetric::*;
    let Some(peer) = peer else {
        return store.clone();
    };
    let observer = Arc::new(
        move |get: bool, bytes: u64, elapsed: std::time::Duration, success: bool| {
            let (requests, payload, duration, incomplete, buckets) = if get {
                (
                    ObjectGetRequests,
                    ObjectGetBytes,
                    ObjectGetNs,
                    ObjectGetIncomplete,
                    [
                        ObjectGetUnder1ms,
                        ObjectGetUnder5ms,
                        ObjectGetUnder20ms,
                        ObjectGetUnder100ms,
                        ObjectGetUnder500ms,
                        ObjectGetSlow,
                    ],
                )
            } else {
                (
                    ObjectPutRequests,
                    ObjectPutBytes,
                    ObjectPutNs,
                    ObjectPutIncomplete,
                    [
                        ObjectPutUnder1ms,
                        ObjectPutUnder5ms,
                        ObjectPutUnder20ms,
                        ObjectPutUnder100ms,
                        ObjectPutUnder500ms,
                        ObjectPutSlow,
                    ],
                )
            };
            let bucket = [1, 5, 20, 100, 500].partition_point(|ms| *ms <= elapsed.as_millis());
            record(
                &peer,
                &[
                    (requests, 1),
                    (payload, bytes),
                    (duration, elapsed.as_nanos() as u64),
                    (incomplete, u64::from(!success)),
                    (buckets[bucket], 1),
                ],
            );
        },
    );
    store
        .with_request_observer(observer)
        .unwrap_or_else(|| store.clone())
}
