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

use crossbeam_deque::Injector;
use crossbeam_deque::Steal;
use crossbeam_deque::Stealer;
use crossbeam_deque::Worker;
use parking_lot::Mutex;

/// Work-stealing morsel dispatcher backed by `crossbeam_deque`.
/// Distributes initial morsels evenly across per-driver local queues for cache locality
/// and enables steal-on-empty load balancing across all driver threads.
pub struct MorselDispatcher<T: Send> {
    injector: Injector<T>,
    workers: Vec<Mutex<Option<Worker<T>>>>,
    stealers: Vec<Stealer<T>>,
}

impl<T: Send> MorselDispatcher<T> {
    pub fn new(items: impl IntoIterator<Item = T>, num_drivers: usize) -> Self {
        let n = num_drivers.max(1);
        let injector = Injector::new();
        let mut raw_workers = Vec::with_capacity(n);
        let mut stealers = Vec::with_capacity(n);
        for _ in 0..n {
            let w = Worker::new_fifo();
            stealers.push(w.stealer());
            raw_workers.push(w);
        }
        // Distribute initial morsels round-robin into local queues to avoid global contention
        for (idx, item) in items.into_iter().enumerate() {
            raw_workers[idx % n].push(item);
        }
        let workers = raw_workers
            .into_iter()
            .map(|w| Mutex::new(Some(w)))
            .collect();
        Self {
            injector,
            workers,
            stealers,
        }
    }

    pub fn take_worker(&self, driver_id: usize) -> Worker<T> {
        self.workers[driver_id]
            .lock()
            .take()
            .expect("Driver worker already taken")
    }

    pub fn pop(&self, local: &Worker<T>, driver_id: usize) -> Option<T> {
        if let Some(task) = local.pop() {
            return Some(task);
        }
        loop {
            match self.injector.steal_batch_and_pop(local) {
                Steal::Success(t) => return Some(t),
                Steal::Empty => break,
                Steal::Retry => continue,
            }
        }
        let n = self.stealers.len();
        for offset in 1..n {
            let peer = (driver_id + offset) % n;
            loop {
                match self.stealers[peer].steal_batch_and_pop(local) {
                    Steal::Success(t) => return Some(t),
                    Steal::Empty => break,
                    Steal::Retry => continue,
                }
            }
        }
        None
    }
}
