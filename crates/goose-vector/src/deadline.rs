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

use std::cell::Cell;
use std::time::Duration;
use std::time::UNIX_EPOCH;

/// An admission deadline on this host. RPCs transmit only the remaining duration.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct QueryDeadline(Option<u64>);

thread_local! { static ACTIVE: Cell<QueryDeadline> = const { Cell::new(QueryDeadline(None)) }; }

impl QueryDeadline {
    pub fn after_ms(timeout: Option<u64>) -> Self {
        Self(timeout.map(|ms| now_ms().saturating_add(ms)))
    }
    pub fn current() -> Self {
        ACTIVE.get()
    }
    pub fn remaining_ms(self) -> Option<u64> {
        self.0.map(|end| end.saturating_sub(now_ms()))
    }
    pub fn cap(self, duration: Duration) -> Duration {
        self.remaining_ms()
            .map_or(duration, |ms| duration.min(Duration::from_millis(ms)))
    }
    /// Restore the previous deadline when a synchronous operation leaves its thread.
    #[must_use]
    pub fn enter(self) -> impl Drop {
        let previous = ACTIVE.get();
        Self(previous.0.into_iter().chain(self.0).min()).replace()
    }

    /// Installs an independent deadline for cleanup that must outlive a query.
    #[must_use]
    pub fn replace(self) -> impl Drop {
        struct Restore(QueryDeadline, std::marker::PhantomData<std::rc::Rc<()>>);
        impl Drop for Restore {
            fn drop(&mut self) {
                ACTIVE.set(self.0);
            }
        }
        Restore(ACTIVE.replace(self), std::marker::PhantomData)
    }
}
fn now_ms() -> u64 {
    goose_ir::GlobalContext::current()
        .now_system_time()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
