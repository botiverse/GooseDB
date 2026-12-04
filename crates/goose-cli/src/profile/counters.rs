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

//! Process counters are attributable to the one query in the isolated child.
use serde::Serialize;

#[derive(Clone, Copy, Serialize)]
pub(super) struct Counts {
    instructions: u64,
    cycles: u64,
}

impl Counts {
    pub(super) fn since(self, start: Self) -> Option<Self> {
        let delta = Self {
            instructions: self.instructions.checked_sub(start.instructions)?,
            cycles: self.cycles.checked_sub(start.cycles)?,
        };
        (delta.instructions != 0 && delta.cycles != 0).then_some(delta)
    }
}

#[cfg(target_os = "macos")]
pub(super) fn read() -> Option<Counts> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage_info_v4>::uninit();
    // SAFETY: the flavor selects the exact layout and the kernel fills the
    // caller-owned buffer before a successful return.
    let usage = unsafe {
        if libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V4,
            usage.as_mut_ptr().cast(),
        ) != 0
        {
            return None;
        }
        usage.assume_init()
    };
    Some(Counts {
        instructions: usage.ri_instructions,
        cycles: usage.ri_cycles,
    })
}

#[cfg(not(target_os = "macos"))]
pub(super) fn read() -> Option<Counts> {
    None
}
