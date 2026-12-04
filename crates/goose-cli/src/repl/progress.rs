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

use std::io::IsTerminal;
use std::io::Write;
use std::io::{self};
use std::time::Duration;

use fastant::Instant;
use goose_dataframe::ExecutionProgressSnapshot;

const FIRST: Duration = Duration::from_millis(150);
const INTERVAL: Duration = Duration::from_millis(100);
const CLEAR: &str = "\r\x1b[2K";

pub(crate) struct ProgressLine {
    enabled: bool,
    started: Instant,
    last: Option<Instant>,
}

impl ProgressLine {
    pub fn new() -> Self {
        Self {
            enabled: io::stderr().is_terminal(),
            started: Instant::now(),
            last: None,
        }
    }
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn update(&mut self, progress: &ExecutionProgressSnapshot) {
        let elapsed = self.started.elapsed();
        if !self.enabled
            || elapsed < FIRST
            || self.last.is_some_and(|last| last.elapsed() < INTERVAL)
        {
            return;
        }
        let mut stderr = io::stderr().lock();
        self.last = Some(Instant::now());
        // The phase comes from the coordinator. Keep the line printable and leave room for ^C.
        let phase: String = progress
            .phase
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(16)
            .collect();
        let line = format!(
            "{} {:.1}s · stage {}/{} · splits {}/{} · {} rows · {} scanned · {} spilled",
            phase,
            elapsed.as_secs_f64(),
            progress.current_stage,
            progress.total_stages,
            progress.splits_done,
            progress.splits_total,
            crate::output::rows_count(progress.rows_scanned),
            crate::output::bytes(progress.bytes_scanned),
            crate::output::bytes(progress.spilled_bytes)
        );
        let width = crate::output::tty_columns(true, true, 80).saturating_sub(3);
        let end = line
            .char_indices()
            .nth(width)
            .map_or(line.len(), |(i, _)| i);
        let _ = write!(stderr, "{CLEAR}{}", &line[..end]);
        let _ = stderr.flush();
    }
}
impl Drop for ProgressLine {
    fn drop(&mut self) {
        if self.last.is_some() {
            let mut stderr = io::stderr().lock();
            let _ = stderr.write_all(CLEAR.as_bytes());
            let _ = stderr.flush();
        }
    }
}
