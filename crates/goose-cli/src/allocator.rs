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

//! Return unused native heap pages between queries. The executable owns this
//! policy; linking the embedded library into a host process does not enable it.

/// Publishing a completed result only signals the worker. One queued signal is
/// enough even when several queries finish while glibc is walking its arenas.
pub(crate) fn after_query() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    glibc::notify();
}

/// An immediately following local query can arrive before the background sweep.
pub(crate) fn before_query(limit: Option<usize>) {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if let Some(limit) = limit.filter(|limit| *limit > 0) {
        glibc::before_query(limit);
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    let _ = limit;
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod glibc {
    use std::sync::mpsc::sync_channel;
    use std::sync::mpsc::SyncSender;
    use std::sync::Mutex;
    use std::sync::OnceLock;

    // madvise can release pages without reducing the arena's free-byte counter.
    // Keep the resident remainder of the last sweep under the same lock as trim.
    static RESIDUAL: Mutex<usize> = Mutex::new(0);

    fn burst_threshold() -> usize {
        const BURST_BYTES: usize = 256 << 20;
        static THRESHOLD: OnceLock<usize> = OnceLock::new();
        *THRESHOLD.get_or_init(|| {
            crate::platform::detect_cgroup_memory_limit_bytes()
                .map_or(BURST_BYTES, |limit| (limit / 4).clamp(1, BURST_BYTES))
        })
    }

    pub(super) fn notify() {
        static SIGNAL: OnceLock<Option<SyncSender<()>>> = OnceLock::new();
        if let Some(signal) = SIGNAL.get_or_init(|| {
            let (tx, rx) = sync_channel(1);
            std::thread::Builder::new()
                .name("goose-heap-reclaim".into())
                .spawn(move || {
                    while rx.recv().is_ok() {
                        reclaim(None);
                    }
                })
                .ok()
                .map(|_| tx)
        }) {
            let _ = signal.try_send(());
        }
    }

    pub(super) fn before_query(limit: usize) {
        // Small heaps avoid both /proc and the sweep lock. A bounded query only
        // waits for ongoing work when the allocator retains more than its budget.
        if allocator_bytes().0 > limit {
            reclaim(Some(limit));
        }
    }

    #[derive(Clone, Copy)]
    struct FreeHeap {
        arena: usize,
        resident: usize,
    }

    impl FreeHeap {
        fn needs_sweep(self, residual: &mut usize, threshold: usize, limit: Option<usize>) -> bool {
            *residual = (*residual).min(self.resident);
            limit.is_none_or(|limit| self.arena > limit) && self.resident - *residual >= threshold
        }
    }

    fn reclaim(limit: Option<usize>) {
        let mut residual = RESIDUAL.lock().unwrap_or_else(|err| err.into_inner());
        // Recheck after taking the lock. The other caller may have already trimmed.
        let Some(heap) = free_heap() else { return };
        if heap.needs_sweep(&mut residual, burst_threshold(), limit) {
            // SAFETY: glibc synchronizes its arenas and accepts zero padding.
            unsafe { libc::malloc_trim(0) };
            *residual = free_heap().map_or(0, |after| after.resident);
        }
    }

    fn free_heap() -> Option<FreeHeap> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let anonymous = status
            .lines()
            .find_map(|line| {
                line.strip_prefix("RssAnon:")?
                    .split_whitespace()
                    .next()?
                    .parse::<usize>()
                    .ok()
            })?
            .checked_mul(1024)?;
        let (arena, live) = allocator_bytes();
        Some(FreeHeap {
            arena,
            resident: arena.min(anonymous.saturating_sub(live)),
        })
    }

    fn allocator_bytes() -> (usize, usize) {
        type Info = unsafe extern "C" fn() -> libc::mallinfo2;
        static INFO: OnceLock<Option<Info>> = OnceLock::new();
        let info = INFO.get_or_init(|| {
            // SAFETY: mallinfo2 has this GNU ABI since glibc 2.33. Dynamic lookup
            // keeps the executable loadable on the manylinux 2.28 baseline.
            unsafe {
                let ptr = libc::dlsym(libc::RTLD_DEFAULT, c"mallinfo2".as_ptr());
                (!ptr.is_null()).then(|| std::mem::transmute::<*mut libc::c_void, Info>(ptr))
            }
        });
        if let Some(info) = info {
            // SAFETY: the function was resolved from the process's glibc.
            let m = unsafe { info() };
            (m.fordblks, m.uordblks.saturating_add(m.hblkhd))
        } else {
            // The old ABI uses narrow counters. Its available free bytes can
            // undercount on large heaps; anonymous RSS still bounds the sweep.
            // SAFETY: mallinfo takes no arguments and synchronizes allocator state.
            let m = unsafe { libc::mallinfo() };
            (
                m.fordblks as u32 as usize,
                (m.uordblks as u32 as usize).saturating_add(m.hblkhd as u32 as usize),
            )
        }
    }

    #[cfg(test)]
    mod tests {
        use super::FreeHeap;

        #[test]
        fn bounded_query_only_sweeps_a_new_resident_burst_above_its_pool() {
            let mut residual = 0;
            let full = FreeHeap {
                arena: 1600,
                resident: 1400,
            };
            assert!(full.needs_sweep(&mut residual, 256, Some(1536)));
            assert!(!full.needs_sweep(&mut residual, 256, Some(1600)));
            let after = FreeHeap {
                arena: 1600,
                resident: 350,
            };
            residual = after.resident;
            assert!(!after.needs_sweep(&mut residual, 256, Some(1536)));
            assert!(!after.needs_sweep(&mut residual, 256, None));
            let small = FreeHeap {
                arena: 60,
                resident: 50,
            };
            assert!(!small.needs_sweep(&mut residual, 256, None));
            assert_eq!(residual, 50);
            // Tiny per-query limits do not turn a few unused pages into a large burst.
            assert!(!small.needs_sweep(&mut 0, 256, Some(1)));
            assert!(after.needs_sweep(&mut residual, 256, None));
        }
    }
}
