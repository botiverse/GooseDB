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

#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod glibc {
    use std::sync::mpsc::sync_channel;
    use std::sync::mpsc::SyncSender;
    use std::sync::OnceLock;

    pub(super) fn notify() {
        static SIGNAL: OnceLock<Option<SyncSender<()>>> = OnceLock::new();
        if let Some(signal) = SIGNAL.get_or_init(|| {
            let (tx, rx) = sync_channel(1);
            std::thread::Builder::new()
                .name("goose-heap-reclaim".into())
                .spawn(move || {
                    // Trigger on a large burst, scaled down for small containers.
                    const BURST_BYTES: usize = 256 << 20;
                    let threshold = crate::platform::detect_cgroup_memory_limit_bytes()
                        .map_or(BURST_BYTES, |limit| (limit / 4).clamp(1, BURST_BYTES));
                    let mut residual = 0;
                    while rx.recv().is_ok() {
                        if let Some(free) = resident_free_bytes() {
                            residual = residual.min(free);
                            if free - residual >= threshold {
                                // SAFETY: glibc synchronizes its arenas and accepts zero padding.
                                unsafe { libc::malloc_trim(0) };
                                // madvise can discard physical pages without reducing fordblks.
                                residual = resident_free_bytes().unwrap_or(0);
                            }
                        }
                    }
                })
                .ok()
                .map(|_| tx)
        }) {
            let _ = signal.try_send(());
        }
    }

    fn resident_free_bytes() -> Option<usize> {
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
        let (free, live) = if let Some(info) = info {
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
        };
        Some(free.min(anonymous.saturating_sub(live)))
    }
}
