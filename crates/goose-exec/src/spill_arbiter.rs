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

//! Query-scoped arbitration at disk replay admission. Prefer larger consumers, then
//! earlier registrations. Ordinary operator-local spilling does not spend this budget.

use std::cmp::Reverse;
use std::sync::Arc;
use std::sync::Weak;

use goose_ir::ErrorCode;
use parking_lot::Mutex;

use crate::error::ExecError;

pub(crate) trait SpillConsumer: Send + Sync {
    fn reclaimable_bytes(&self) -> usize;
    /// Return exclusively freed state, before deducting growth in writer buffers.
    /// Any error is terminal: partial groups or rows may already have been written.
    fn spill(&self, work: &mut SpillWork) -> exn::Result<usize, ExecError>;
}

/// Charge only writes issued by this eviction. Both measurements are made while
/// holding the partition writer lock so concurrent drivers cannot affect the delta.
pub(crate) struct SpillWork {
    remaining: u64,
    written: u64,
    writer_growth: usize,
}

impl SpillWork {
    fn new(remaining: u64) -> Self {
        Self {
            remaining,
            written: 0,
            writer_growth: 0,
        }
    }

    pub(crate) fn record(
        &mut self,
        written: u64,
        before: usize,
        after: usize,
    ) -> exn::Result<(), ExecError> {
        self.writer_growth = self
            .writer_growth
            .saturating_add(after.saturating_sub(before));
        self.written = self.written.saturating_add(written);
        if self.written > self.remaining {
            exn::bail!(ExecError::memory_limit_exceeded(
                "Disk replay exhausted its query-wide forced spill byte budget"
            ));
        }
        Ok(())
    }
}

/// Bound repeated tiny evictions as well as their cumulative I/O. These limits
/// cover exceptional cross-operator reclamation only. Normal partition writes
/// can process arbitrarily many multiples of the query's resident budget.
const MAX_FORCED_SPILLS: usize = 64;

#[derive(Default, Debug)]
struct SpillUsage {
    attempts: usize,
    written: u64,
}

#[derive(Debug)]
pub(crate) struct SpillArbiter {
    consumers: Mutex<Vec<Weak<dyn SpillConsumer>>>,
    arbitration: Mutex<SpillUsage>,
    byte_limit: u64,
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
    /// Permit up to one complete query memory budget of extra compressed writes.
    pub(crate) fn new(query_limit: usize) -> Self {
        Self {
            consumers: Mutex::default(),
            arbitration: Mutex::default(),
            byte_limit: query_limit as u64,
        }
    }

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
        let mut usage = self.arbitration.lock();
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
        ranked.sort_by_key(|(bytes, _)| Reverse(*bytes));
        // Measuring a collector can wait for another driver's spill to finish. Retry
        // after that synchronization, even when every collector now reports zero.
        for (_, consumer) in ranked {
            check_cancelled()?;
            match read() {
                Err(e) if e.code == ErrorCode::MemoryLimitExceeded => {
                    if usage.attempts >= MAX_FORCED_SPILLS || usage.written >= self.byte_limit {
                        exn::bail!(ExecError::memory_limit_exceeded(format!(
                            "Disk replay exhausted its forced spill budget ({} attempts, {} bytes written)", usage.attempts, usage.written)));
                    }
                    usage.attempts += 1;
                    let mut work = SpillWork::new(self.byte_limit - usage.written);
                    let result = consumer.spill(&mut work);
                    usage.written = usage.written.saturating_add(work.written);
                    // A mutable consumer may have drained part of its state before an
                    // encoder or write failed. Even a memory error must abort the query.
                    let freed = result?;
                    if freed <= work.writer_growth && work.written > 0 {
                        check_cancelled()?;
                        exn::bail!(ExecError::memory_limit_exceeded(format!(
                            "Disk replay spill freed {freed} bytes but retained {} bytes in writers",
                            work.writer_growth
                        )));
                    }
                }
                result => return result,
            }
        }
        check_cancelled()?;
        read()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use super::*;

    struct Victim {
        held: usize,
        written: u64,
        growth: usize,
        fail_after_write: bool,
        calls: AtomicUsize,
    }

    impl Victim {
        fn new(held: usize, written: u64) -> Self {
            Self {
                held,
                written,
                growth: 0,
                fail_after_write: false,
                calls: 0.into(),
            }
        }
    }

    impl SpillConsumer for Victim {
        fn reclaimable_bytes(&self) -> usize {
            self.held
        }

        fn spill(&self, work: &mut SpillWork) -> exn::Result<usize, ExecError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            work.record(self.written, 0, self.growth)?;
            if self.fail_after_write {
                exn::bail!(ExecError::memory_limit_exceeded(
                    "could not encode second partial group"
                ));
            }
            Ok(self.held)
        }
    }

    fn denied() -> exn::Result<(), ExecError> {
        exn::bail!(ExecError::memory_limit_exceeded("blocked frame admission"))
    }

    #[test]
    fn partial_spill_failure_is_terminal_even_for_memory_errors() {
        let arbiter = Arc::new(SpillArbiter::new(4096));
        let first = Arc::new(Victim {
            fail_after_write: true,
            ..Victim::new(1024, 80)
        });
        let second = Arc::new(Victim::new(1024, 40));
        let _first = arbiter.register(&first);
        let _second = arbiter.register(&second);
        let err = arbiter.retry(denied, || Ok(())).unwrap_err();
        assert_eq!(err.code, ErrorCode::MemoryLimitExceeded);
        assert!(err.to_string().contains("second partial group"));
        assert_eq!(arbiter.arbitration.lock().written, 80);
        assert_eq!(first.calls.load(Ordering::SeqCst), 1);
        assert_eq!(second.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn registered_empty_and_cancelled_consumers_are_not_spilled() {
        let arbiter = Arc::new(SpillArbiter::new(4096));
        let empty = Arc::new(Victim::new(0, 5));
        let _empty = arbiter.register(&empty);
        assert_eq!(
            arbiter.retry(denied, || Ok(())).unwrap_err().code,
            ErrorCode::MemoryLimitExceeded
        );
        let live = Arc::new(Victim::new(64, 50));
        let _live = arbiter.register(&live);
        let result = arbiter.retry(denied, || {
            Err(exn::Exn::new(ExecError::cancelled("cancel")))
        });
        assert_eq!(result.unwrap_err().code, ErrorCode::Cancelled);
        assert_eq!(arbiter.arbitration.lock().attempts, 0);
    }

    #[test]
    fn forced_io_is_bounded_across_distinct_replay_frames() {
        for (limit, written, attempts) in [(100, 20, 5), (1000, 1, MAX_FORCED_SPILLS)] {
            let arbiter = Arc::new(SpillArbiter::new(limit));
            let victim = Arc::new(Victim::new(64, written));
            let _registration = arbiter.register(&victim);
            for frame in 0..attempts {
                arbiter
                    .retry(
                        || {
                            if victim.calls.load(Ordering::SeqCst) > frame {
                                Ok(())
                            } else {
                                denied()
                            }
                        },
                        || Ok(()),
                    )
                    .unwrap();
            }
            let error = arbiter.retry(denied, || Ok(())).unwrap_err();
            assert!(error.to_string().contains("forced spill budget"));
            assert_eq!(victim.calls.load(Ordering::SeqCst), attempts);
        }
    }

    #[test]
    fn writer_buffers_can_consume_all_the_released_memory() {
        let arbiter = Arc::new(SpillArbiter::new(4096));
        let victim = Arc::new(Victim {
            growth: 1024,
            ..Victim::new(900, 2)
        });
        let ignored = Arc::new(Victim::new(100, 1));
        let _first = arbiter.register(&victim);
        let _second = arbiter.register(&ignored);
        let error = arbiter.retry(denied, || Ok(())).unwrap_err();
        assert_eq!(error.code, ErrorCode::MemoryLimitExceeded);
        assert_eq!(ignored.calls.load(Ordering::SeqCst), 0);
    }
}
