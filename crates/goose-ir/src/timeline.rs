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

//! Optional observer for synchronous operator and wait boundaries.
//! An independent, single-query diagnostic process installs its observer once.
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug)]
pub enum Activity {
    Query,
    Driver { pipeline: usize, driver: usize },
    Morsel { id: u64 },
    Compute { operator: &'static str, rows: usize },
    Wait(&'static str),
    Spill,
}

#[derive(Clone, Copy, Debug)]
pub enum Event {
    Enter(Activity),
    Leave,
    Output { rows: usize, bytes: usize },
}

type Observer = fn(Event);

/// A capture-local identity, allocated once per physical pipeline. Zero is unassigned.
pub fn pipeline_id() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    if OBSERVER.get().is_some() {
        NEXT.fetch_add(1, Ordering::Relaxed)
    } else {
        0
    }
}

#[inline]
pub fn output(rows: usize, bytes: usize) {
    if let Some(record) = OBSERVER.get() {
        record(Event::Output { rows, bytes });
    }
}
static OBSERVER: OnceLock<Observer> = OnceLock::new();

pub fn install(observer: Observer) -> Result<(), Observer> {
    OBSERVER.set(observer)
}

#[must_use]
pub struct Span(Option<Observer>, PhantomData<Rc<()>>);

/// Build labels and take timestamps only when a recorder is attached. Spans
/// cannot move between threads; asynchronous driver waits use separate tracks.
#[inline]
pub fn enter(activity: impl FnOnce() -> Activity) -> Span {
    let observer = OBSERVER.get().copied();
    if let Some(record) = observer {
        record(Event::Enter(activity()));
    }
    Span(observer, PhantomData)
}

impl Drop for Span {
    #[inline]
    fn drop(&mut self) {
        if let Some(record) = self.0 {
            record(Event::Leave);
        }
    }
}
