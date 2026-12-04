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

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::Arc;

use crate::io_scheduler::WeightedIoLimiter;

/// Limits for one query on one worker. An absent limit inherits host admission.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadLimits {
    pub max_inflight: Option<NonZeroU32>,
    pub stores: BTreeMap<String, NonZeroU32>,
}

impl ReadLimits {
    /// Combine independently configured ceilings without relaxing either authority.
    pub fn intersect(&mut self, other: Self) {
        self.max_inflight = self
            .max_inflight
            .into_iter()
            .chain(other.max_inflight)
            .min();
        for (key, limit) in other.stores {
            self.stores
                .entry(key)
                .and_modify(|old| *old = (*old).min(limit))
                .or_insert(limit);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.max_inflight.is_none() && self.stores.is_empty()
    }
}

pub(super) struct ReadAdmission {
    pub(super) limits: ReadLimits,
    query: Option<Arc<WeightedIoLimiter>>,
    stores: BTreeMap<String, Arc<WeightedIoLimiter>>,
}

impl ReadAdmission {
    pub(super) fn new(limits: ReadLimits) -> Self {
        let limiter = |limit: NonZeroU32| Arc::new(WeightedIoLimiter::new(limit.get() as usize));
        Self {
            query: limits.max_inflight.map(limiter),
            stores: limits
                .stores
                .iter()
                .map(|(id, n)| (id.clone(), limiter(*n)))
                .collect(),
            limits,
        }
    }

    pub(super) fn for_store(&self, key: &str) -> [Option<Arc<WeightedIoLimiter>>; 2] {
        // A throttled bucket must not reserve query-wide credits while it waits.
        [self.stores.get(key).cloned(), self.query.clone()]
    }
}

impl std::fmt::Debug for ReadAdmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.limits.fmt(f)
    }
}
