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

//! Per-driver aggregation state and its spill lifetime.
use std::sync::Arc;

use goose_ir::ErrorCode;
use goose_vector::RowVector;
use parking_lot::Mutex;

use crate::error::ExecError;
use crate::memory_pool::MemoryPool;
use crate::memory_pool::MemoryReservation;
use crate::operators::hash_agg::spill::AggSpillCoordinator;
use crate::operators::hash_agg::DriverAggState;
use crate::operators::hash_agg::HashAggExec;
use crate::spill_arbiter::SpillConsumer;
use crate::spill_arbiter::SpillRegistration;

pub(in crate::engine) struct AggregateDriver {
    exec: Arc<HashAggExec>,
    state: DriverAggState,
    reservation: MemoryReservation,
    spill: Option<Arc<AggSpillCoordinator>>,
}

impl AggregateDriver {
    fn ingest(&mut self, batch: &RowVector) -> exn::Result<(), ExecError> {
        self.exec.ingest_batch(&mut self.state, batch)?;
        let (private, slabs) = self.state.memory_breakdown();
        match self.reservation.resize_state(private, slabs) {
            Err(err)
                if err.code == ErrorCode::MemoryLimitExceeded
                    && self.spill.is_some()
                    && self.state.has_groups() =>
            {
                self.spill_groups()
            }
            result => result,
        }
    }

    fn spill_groups(&mut self) -> exn::Result<(), ExecError> {
        let spill = self.spill.as_ref().expect("registered aggregate can spill");
        let state = std::mem::replace(&mut self.state, self.exec.new_driver_state());
        spill.spill_driver_state(state, &mut self.reservation)?;
        self.reservation.clear();
        Ok(())
    }
}

impl SpillConsumer for Mutex<AggregateDriver> {
    fn reclaimable_bytes(&self) -> usize {
        let driver = self.lock();
        if driver.state.has_groups() {
            driver.reservation.reclaimable_bytes()
        } else {
            0
        }
    }

    fn spill(&self) -> exn::Result<(), ExecError> {
        let mut driver = self.lock();
        if driver.state.has_groups() {
            driver.spill_groups()?;
        }
        Ok(())
    }
}

pub(in crate::engine) enum AggregateSink {
    Local(Box<AggregateDriver>),
    Spillable(Arc<Mutex<AggregateDriver>>, SpillRegistration),
}

impl AggregateSink {
    pub(in crate::engine) fn new(
        exec: Arc<HashAggExec>,
        spill: Option<Arc<AggSpillCoordinator>>,
        pool: Option<Arc<MemoryPool>>,
    ) -> Self {
        let arbiter = spill
            .as_ref()
            .and(pool.as_ref())
            .map(|pool| &pool.spill_arbiter);
        let driver = AggregateDriver {
            state: exec.new_driver_state(),
            exec,
            spill,
            reservation: MemoryReservation::new(pool.clone(), "HashAggExec"),
        };
        match arbiter {
            Some(arbiter) => {
                let state = Arc::new(Mutex::new(driver));
                let registration = arbiter.register(&state);
                Self::Spillable(state, registration)
            }
            None => Self::Local(Box::new(driver)),
        }
    }

    pub(in crate::engine) fn ingest(&mut self, batch: &RowVector) -> exn::Result<(), ExecError> {
        match self {
            Self::Local(state) => state.ingest(batch),
            Self::Spillable(state, _) => state.lock().ingest(batch),
        }
    }

    pub(in crate::engine) fn finish(
        self,
    ) -> exn::Result<(DriverAggState, MemoryReservation), ExecError> {
        let mut driver = match self {
            Self::Local(state) => *state,
            Self::Spillable(state, registration) => {
                drop(registration);
                Arc::into_inner(state)
                    .expect("detached aggregate driver")
                    .into_inner()
            }
        };
        driver.state.finish_ingest(&mut driver.reservation)?;
        Ok((driver.state, driver.reservation))
    }
}
