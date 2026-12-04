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

//! Query-scoped arbitration for mutable state that can safely be spilled.

use std::cmp::Reverse;
use std::sync::Arc;
use std::sync::Weak;

use goose_ir::ErrorCode;
use parking_lot::Mutex;

use crate::error::ExecError;

pub(crate) trait SpillConsumer: Send + Sync {
    fn reclaimable_bytes(&self) -> usize;
    fn spill(&self) -> exn::Result<(), ExecError>;
}

#[derive(Default, Debug)]
pub(crate) struct SpillArbiter {
    consumers: Mutex<Vec<Weak<dyn SpillConsumer>>>,
    arbitration: Mutex<()>,
}

/// Dropping the registration waits for any outstanding spill before the operator
/// seals or transfers its state. The registry does not keep a finished plan alive.
pub(crate) struct SpillRegistration {
    arbiter: Arc<SpillArbiter>,
    consumer: Weak<dyn SpillConsumer>,
}

impl Drop for SpillRegistration {
    fn drop(&mut self) {
        let _guard = self.arbiter.arbitration.lock();
        self.arbiter
            .consumers
            .lock()
            .retain(|c| !c.ptr_eq(&self.consumer));
    }
}

impl SpillArbiter {
    pub(crate) fn register<T: SpillConsumer + 'static>(
        self: &Arc<Self>,
        consumer: &Arc<T>,
    ) -> SpillRegistration {
        let weak = Arc::downgrade(consumer) as Weak<dyn SpillConsumer>;
        self.consumers.lock().push(weak.clone());
        SpillRegistration {
            arbiter: self.clone(),
            consumer: weak,
        }
    }

    /// Call only at a source boundary, before publishing rows and outside consumer locks.
    /// Recheck admission under the gate before spending I/O on behalf of another driver.
    pub(crate) fn retry<T>(
        &self,
        read: impl Fn() -> exn::Result<T, ExecError>,
        check_cancelled: impl Fn() -> exn::Result<(), ExecError>,
    ) -> exn::Result<T, ExecError> {
        match read() {
            Err(e) if e.code == ErrorCode::MemoryLimitExceeded => {}
            result => return result,
        }
        let _guard = self.arbitration.lock();
        check_cancelled()?;
        let consumers: Vec<_> = self
            .consumers
            .lock()
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        let mut ranked: Vec<_> = consumers
            .into_iter()
            .map(|consumer| (consumer.reclaimable_bytes(), consumer))
            .filter(|(bytes, _)| *bytes != 0)
            .collect();
        ranked.sort_unstable_by_key(|(bytes, _)| Reverse(*bytes));
        // Measuring a collector can wait for another driver's spill to finish. Retry
        // after that synchronization, even when every collector now reports zero.
        for (_, consumer) in ranked {
            check_cancelled()?;
            match read() {
                Err(e) if e.code == ErrorCode::MemoryLimitExceeded => consumer.spill()?,
                result => return result,
            }
        }
        check_cancelled()?;
        read()
    }
}
