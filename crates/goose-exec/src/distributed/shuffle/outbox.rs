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

use std::collections::VecDeque;
use std::time::Duration;

use fastant::Instant;
use parking_lot::Condvar;
use parking_lot::Mutex;

use super::DistributedError;
use super::Frame;

// Each destination keeps its head until acknowledgement and queues a bounded burst of small bucket
// frames. Only destinations with work appear in the ready rotation.
#[derive(Default)]
struct Destination {
    occupied: bool,
    queued: VecDeque<Frame>,
    queued_bytes: usize,
}

struct State {
    destinations: Vec<Destination>,
    ready: VecDeque<(usize, Frame, Instant)>,
    closed: bool,
}

pub(super) struct Outbox {
    queue_frames: usize,
    queue_bytes: usize,
    state: Mutex<State>,
    wake: Condvar,
    pub(super) credit: std::sync::Arc<crate::pool::DriverSignal>,
}

impl Outbox {
    pub(super) fn new(destinations: usize, virtual_buckets: usize, pool_limit: usize) -> Self {
        Self {
            queue_bytes: (pool_limit / 8 / destinations.max(1))
                .min(super::COMMITTED_CHUNK_TARGET_BYTES),
            queue_frames: if virtual_buckets > destinations {
                virtual_buckets.min(64)
            } else {
                1
            },
            state: Mutex::new(State {
                destinations: (0..destinations).map(|_| Destination::default()).collect(),
                ready: VecDeque::new(),
                closed: false,
            }),
            wake: Condvar::new(),
            credit: Default::default(),
        }
    }

    pub(super) fn offer(&self, destination: usize, frame: Frame) -> Result<(), Frame> {
        let mut state = self.state.lock();
        let dest = &mut state.destinations[destination];
        if dest.occupied {
            let bytes = dest.queued_bytes.saturating_add(frame.bytes.capacity());
            // Every queued frame already owns its pool charge. Bound both the
            // retained bytes and the metadata for bursts of tiny virtual buckets.
            if !dest.queued.is_empty()
                && (bytes > self.queue_bytes || dest.queued.len() >= self.queue_frames)
            {
                return Err(frame);
            }
            dest.queued_bytes = bytes;
            dest.queued.push_back(frame);
            return Ok(());
        }
        dest.occupied = true;
        state.ready.push_back((destination, frame, Instant::ZERO));
        self.wake.notify_one();
        Ok(())
    }

    pub(super) fn next(
        &self,
        check: impl Fn() -> Result<(), DistributedError>,
    ) -> Result<Option<(usize, Frame)>, DistributedError> {
        let mut state = self.state.lock();
        loop {
            check()?;
            let now = Instant::now();
            let mut wait = Duration::MAX;
            for _ in 0..state.ready.len() {
                let (dest, frame, at) = state.ready.pop_front().expect("ready destination");
                if at <= now {
                    return Ok(Some((dest, frame)));
                }
                wait = wait.min(at - now);
                state.ready.push_back((dest, frame, at));
            }
            if state.ready.is_empty() {
                if state.closed {
                    // The last in-flight sender drains retries and queued successors.
                    return Ok(None);
                }
                self.wake.wait(&mut state);
            } else {
                self.wake.wait_for(&mut state, wait);
            }
        }
    }

    pub(super) fn complete(&self, destination: usize, retry: Option<(Frame, Duration)>) {
        let mut state = self.state.lock();
        if let Some((frame, delay)) = retry {
            state
                .ready
                .push_back((destination, frame, Instant::now() + delay));
            self.wake.notify_one();
        } else if let Some(next) = state.destinations[destination].queued.pop_front() {
            self.credit.notify();
            state.destinations[destination].queued_bytes -= next.bytes.capacity();
            state.ready.push_back((destination, next, Instant::ZERO));
            self.wake.notify_one();
        } else {
            state.destinations[destination].occupied = false;
            self.credit.notify();
        }
    }

    pub(super) fn has_outstanding(&self) -> bool {
        self.state.lock().destinations.iter().any(|d| d.occupied)
    }

    pub(super) fn close(&self) {
        self.state.lock().closed = true;
        self.credit.notify();
        self.wake.notify_all();
    }
}
