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
use std::io;
use std::io::IsTerminal;
use std::io::Write;
use std::time::Duration;

use fastant::Instant;
use goose_dataframe::ExecutionProgressSnapshot;

const FIRST: Duration = Duration::from_secs(2);
const WINDOW: Duration = Duration::from_secs(1);
const INTERVAL: Duration = Duration::from_millis(100);
const CLEAR: &str = "\r\x1b[2K";

#[derive(Clone, Copy, Default)]
struct Sample {
    elapsed: Duration,
    rows: u64,
    bytes: u64,
}

#[derive(Default)]
struct DisplayState {
    samples: VecDeque<Sample>,
}

impl DisplayState {
    fn line(
        &mut self,
        elapsed: Duration,
        p: &ExecutionProgressSnapshot,
        finished: bool,
    ) -> Option<String> {
        if !finished
            && self
                .samples
                .back()
                .is_some_and(|s| elapsed.saturating_sub(s.elapsed) < INTERVAL)
        {
            return None;
        }
        let now = Sample {
            elapsed,
            rows: p.rows_scanned,
            bytes: p.bytes_scanned,
        };
        if self.samples.is_empty() {
            self.samples.push_back(Sample::default());
        }
        let cutoff = elapsed.saturating_sub(WINDOW);
        while self.samples.get(1).is_some_and(|s| s.elapsed <= cutoff) {
            self.samples.pop_front();
        }
        self.samples.push_back(now);
        if elapsed <= FIRST {
            return None;
        }
        let first = self.samples[0];
        let second = self.samples[1];
        // Interpolate only the interval straddling the edge of the one-second window.
        let fraction = cutoff.saturating_sub(first.elapsed).as_secs_f64()
            / second
                .elapsed
                .saturating_sub(first.elapsed)
                .as_secs_f64()
                .max(f64::EPSILON);
        let rate = |count: fn(Sample) -> u64| {
            if finished {
                count(now) as f64 / elapsed.as_secs_f64()
            } else {
                (count(now).saturating_sub(count(first)) as f64
                    - count(second).saturating_sub(count(first)) as f64 * fraction)
                    .max(0.0)
                    / (elapsed - cutoff).as_secs_f64()
            }
        };
        let rate_label = if finished { "avg " } else { "" };
        let rates = format!(
            "{rate_label}{} rows/s · {:.1} MB/s",
            crate::output::rows_count(rate(|s| s.rows).round() as u64),
            rate(|s| s.bytes) / 1e6
        );
        let stage = format!("stage {}/{}", p.current_stage, p.total_stages);
        if let Some(total) = p.planned_scan_bytes.filter(|v| *v > 0) {
            let percent = if finished {
                100
            } else {
                ((u128::from(p.completed_scan_bytes) * 100 / u128::from(total)).min(99)) as u64
            };
            // A fallback execution can restart at a lower byte count or with a new plan.
            let fill = percent as usize / 10;
            Some(format!(
                "[{}{}] {}% · {stage} · {rates}",
                "=".repeat(fill),
                " ".repeat(10 - fill),
                percent
            ))
        } else {
            let status = if finished { "done · " } else { "" };
            Some(format!(
                "{status}{} read · {stage} · {rates}",
                crate::output::bytes(p.bytes_scanned)
            ))
        }
    }
}

pub(crate) struct ProgressLine {
    enabled: bool,
    started: Instant,
    visible: bool,
    display: DisplayState,
}

impl ProgressLine {
    pub fn new() -> Self {
        Self {
            enabled: io::stderr().is_terminal(),
            started: Instant::now(),
            visible: false,
            display: DisplayState::default(),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn update(&mut self, progress: &ExecutionProgressSnapshot) {
        self.draw(progress, false);
    }

    pub fn finish(&mut self, progress: &ExecutionProgressSnapshot) {
        self.draw(progress, true);
    }

    fn draw(&mut self, progress: &ExecutionProgressSnapshot, finished: bool) {
        if !self.enabled {
            return;
        }
        let Some(line) = self
            .display
            .line(self.started.elapsed(), progress, finished)
        else {
            return;
        };
        let width = crate::output::tty_columns(true, true, 80).saturating_sub(3);
        let end = line
            .char_indices()
            .nth(width)
            .map_or(line.len(), |(i, _)| i);
        let mut stderr = io::stderr().lock();
        let _ = write!(stderr, "{CLEAR}{}", &line[..end]);
        if finished {
            let _ = writeln!(stderr);
        }
        let _ = stderr.flush();
        self.visible = !finished;
    }
}

impl Drop for ProgressLine {
    fn drop(&mut self) {
        if self.visible {
            let mut stderr = io::stderr().lock();
            let _ = stderr.write_all(CLEAR.as_bytes());
            let _ = stderr.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(bytes: u64, total: Option<u64>) -> ExecutionProgressSnapshot {
        ExecutionProgressSnapshot {
            phase: "running".into(),
            current_stage: 2,
            total_stages: 3,
            splits_done: 1,
            splits_total: 4,
            rows_scanned: bytes / 1_000,
            bytes_scanned: bytes,
            completed_scan_bytes: bytes / 100,
            planned_scan_bytes: total,
            spilled_bytes: 0,
        }
    }

    #[test]
    fn uses_storage_bytes_for_percent_and_last_second_of_decoded_output_for_rates() {
        let mut state = DisplayState::default();
        let total = Some(100_000);
        let line = |state: &mut DisplayState, ms, bytes, finished| {
            state.line(Duration::from_millis(ms), &snapshot(bytes, total), finished)
        };
        assert!(line(&mut state, 2000, 2_000_000, false).is_none());
        let first = line(&mut state, 3000, 5_000_000, false).unwrap();
        assert!(
            first.contains("50% · stage 2/3 · 3.0k rows/s · 3.0 MB/s"),
            "{first}"
        );
        assert!(line(&mut state, 4000, 4_000_000, false)
            .unwrap()
            .contains("40%"));
        assert!(line(&mut state, 5000, 10_000_000, false)
            .unwrap()
            .contains("99%"));
        assert!(line(&mut state, 5000, 10_000_000, true)
            .unwrap()
            .contains("100% · stage 2/3 · avg 2.0k rows/s · 2.0 MB/s"));
    }

    #[test]
    fn unknown_and_empty_inputs_show_counts_and_successful_average() {
        for total in [None, Some(0)] {
            let mut state = DisplayState::default();
            let final_line = state
                .line(Duration::from_secs(3), &snapshot(0, total), true)
                .unwrap();
            assert_eq!(
                final_line,
                "done · 0 B read · stage 2/3 · avg 0 rows/s · 0.0 MB/s"
            );
        }
    }
}
