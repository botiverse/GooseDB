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

// Two half-second samples share one four-dot-high Braille cell.
const CPU_STEP: Duration = Duration::from_millis(500);
const CPU_COLUMNS: usize = 16;

#[derive(Default)]
struct CpuWindow {
    last: Option<(Duration, Option<(u64, u64)>)>,
    // CPU readings at exact half-second boundaries. Two form one interval.
    edges: VecDeque<Option<(u64, u64)>>,
}

impl CpuWindow {
    fn observe(&mut self, elapsed: Duration, cpu: Option<(u64, u64)>) {
        let previous = self.last.replace((elapsed, cpu));
        let Some((then, prior)) = previous else {
            return;
        };
        let tick = |t: Duration| t.as_millis() / CPU_STEP.as_millis();
        let end = tick(elapsed);
        let first = (tick(then) + 1).max(end.saturating_sub(CPU_COLUMNS as u128));
        for edge in first..=end {
            let point = prior.zip(cpu).and_then(|((old, capacity), (new, cores))| {
                if new < old || capacity != cores || cores == 0 || elapsed - then > WINDOW {
                    return None;
                }
                let offset = edge * CPU_STEP.as_nanos() - then.as_nanos();
                let delta = (new - old) as u128 * offset / (elapsed - then).as_nanos();
                Some((old + delta as u64, capacity))
            });
            if self.edges.len() == CPU_COLUMNS + 1 {
                self.edges.pop_front();
            }
            self.edges.push_back(point);
        }
    }

    fn interval(&self, index: usize) -> Option<(f64, u64)> {
        let (start, cores) = self.edges.get(index).copied().flatten()?;
        let (end, next_cores) = self.edges.get(index + 1).copied().flatten()?;
        (cores > 0 && cores == next_cores && end >= start)
            .then(|| ((end - start) as f64 / CPU_STEP.as_nanos() as f64, cores))
    }

    fn dots(&self) -> String {
        const LEFT: [u32; 5] = [0, 0x40, 0x44, 0x46, 0x47];
        const RIGHT: [u32; 5] = [0, 0x80, 0xa0, 0xb0, 0xb8];
        let padding = (CPU_COLUMNS + 1).saturating_sub(self.edges.len());
        let level = |col: usize| {
            col.checked_sub(padding)
                .and_then(|i| self.interval(i))
                .map_or(0, |(used, cores)| {
                    (4.0 * used / cores as f64).ceil().clamp(0., 4.) as usize
                })
        };
        (0..CPU_COLUMNS)
            .step_by(2)
            .map(|i| {
                let dots = LEFT[level(i)] | RIGHT[level(i + 1)];
                if dots == 0 {
                    ' '
                } else {
                    char::from_u32(0x2800 + dots).expect("Braille")
                }
            })
            .collect()
    }

    fn label(&self, styled: bool) -> Option<String> {
        let latest = self
            .edges
            .len()
            .checked_sub(2)
            .and_then(|i| self.interval(i));
        let reading = match (latest, self.last) {
            (Some((used, cores)), Some((_, Some(_)))) => format!("{used:.1}/{cores} cores"),
            _ if self.edges.iter().any(Option::is_some) => "—".to_owned(),
            _ => return None,
        };
        Some(if styled {
            format!("CPU [{}] {reading}", self.dots())
        } else {
            format!("CPU {reading}")
        })
    }
}

#[derive(Default)]
struct DisplayState {
    samples: VecDeque<Sample>,
    cpu: CpuWindow,
}

impl DisplayState {
    fn line(
        &mut self,
        elapsed: Duration,
        p: &ExecutionProgressSnapshot,
        finished: bool,
        styled: bool,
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
        self.cpu.observe(elapsed, p.cpu);
        if self.samples.is_empty() {
            self.samples.push_back(Sample::default());
        }
        let cutoff = elapsed.saturating_sub(WINDOW);
        while self.samples.get(1).is_some_and(|s| s.elapsed <= cutoff) {
            self.samples.pop_front();
        }
        self.samples.push_back(now);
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
        let bytes_per_second = rate(|s| s.bytes);
        if elapsed <= FIRST {
            return None;
        }
        let rate_label = if finished { "avg " } else { "" };
        let rates = format!(
            "{rate_label}{} rows/s · {:.1} MB/s",
            crate::output::rows_count(rate(|s| s.rows).round() as u64),
            bytes_per_second / 1e6
        );
        let stage = format!("stage {}/{}", p.current_stage, p.total_stages);
        let percent = scan_percent(p, finished);
        let position = if let Some(percent) = percent {
            if finished {
                format!("done {percent}%")
            } else if p
                .planned_scan_bytes
                .is_some_and(|n| p.completed_scan_bytes >= n)
            {
                format!("scan {percent}% · finishing")
            } else {
                format!("scan {percent}%")
            }
        } else {
            let status = if finished { "done · " } else { "" };
            format!("{status}{} read", crate::output::bytes(p.bytes_scanned))
        };
        let cpu = self
            .cpu
            .label(styled)
            .map_or_else(String::new, |s| format!(" · {s}"));
        Some(format!("{position}{cpu} · {stage} · {rates}"))
    }
}

fn scan_percent(p: &ExecutionProgressSnapshot, finished: bool) -> Option<u64> {
    let total = p.planned_scan_bytes.filter(|&n| n > 0)?;
    Some(if finished {
        100
    } else {
        ((u128::from(p.completed_scan_bytes) * 100 / u128::from(total)).min(99)) as u64
    })
}

fn paint_line(visible: &str, finished: bool) -> String {
    let end = visible
        .find(" · stage ")
        .or_else(|| visible.find(" · "))
        .unwrap_or(visible.len());
    let color = if finished { "\x1b[32m" } else { "\x1b[36m" };
    format!("{color}{}\x1b[0m{}", &visible[..end], &visible[end..])
}

pub(crate) struct ProgressLine {
    enabled: bool,
    styled: bool,
    started: Instant,
    visible: bool,
    display: DisplayState,
}

impl ProgressLine {
    pub fn new(color: bool) -> Self {
        Self {
            enabled: io::stderr().is_terminal(),
            styled: color
                && super::color_enabled()
                && goose_ir::GlobalContext::current()
                    .env_var("TERM")
                    .as_deref()
                    != Some("dumb"),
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
        let elapsed = self.started.elapsed();
        let Some(line) = self.display.line(elapsed, progress, finished, self.styled) else {
            return;
        };
        let width = crate::output::tty_columns(true, true, 80).saturating_sub(3);
        let end = line
            .char_indices()
            .nth(width)
            .map_or(line.len(), |(i, _)| i);
        let mut stderr = io::stderr().lock();
        let visible = &line[..end];
        let _ = write!(stderr, "{CLEAR}");
        if self.styled {
            let painted = paint_line(visible, finished);
            let _ = stderr.write_all(painted.as_bytes());
        } else {
            let _ = write!(stderr, "{visible}");
        }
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
            cpu: None,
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
            state.line(
                Duration::from_millis(ms),
                &snapshot(bytes, total),
                finished,
                false,
            )
        };
        assert!(line(&mut state, 2000, 2_000_000, false).is_none());
        let first = line(&mut state, 3000, 5_000_000, false).unwrap();
        assert!(
            first.starts_with("scan 50% · stage 2/3 · 3.0k rows/s · 3.0 MB/s"),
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
            .starts_with("done 100% · stage 2/3 · avg 2.0k rows/s · 2.0 MB/s"));
    }

    #[test]
    fn cpu_history_tracks_time_and_capacity_across_scan_stalls() {
        let mut window = CpuWindow::default();
        for i in 0..=18 {
            window.observe(CPU_STEP * i, Some((u64::from(i) * 1_000_000_000, 4)));
        }
        assert_eq!(window.dots(), "⣤".repeat(8));
        assert_eq!(window.label(false).as_deref(), Some("CPU 2.0/4 cores"));
        window.observe(CPU_STEP * 19, None);
        assert!(window.label(true).unwrap().ends_with("—"));
        window.observe(CPU_STEP * 20, Some((30, 2)));
        window.observe(CPU_STEP * 21, Some((30, 2)));
        window.observe(CPU_STEP * 22, Some((30, 2)));
        assert_eq!(window.label(false).as_deref(), Some("CPU 0.0/2 cores"));
        window.observe(CPU_STEP * 43, Some((30, 2)));
        assert!(window.dots().trim().is_empty());
    }

    #[test]
    fn finishing_starts_with_the_last_range_and_success_stops_the_pulse() {
        let mut state = DisplayState::default();
        let mut p = snapshot(9_990_000, Some(100_000));
        let first = state.line(Duration::from_secs(3), &p, false, true).unwrap();
        assert!(first.contains("99%") && !first.contains("finishing"));
        p.completed_scan_bytes = 100_000;
        let tail = state.line(Duration::from_secs(4), &p, false, true).unwrap();
        assert!(tail.starts_with("scan 99% · finishing · stage 2/3"));
        let done = state.line(Duration::from_secs(5), &p, true, true).unwrap();
        assert!(done.contains("100%") && done.ends_with("MB/s"));
        assert!(!done.contains("finishing"));
    }

    #[test]
    fn unknown_and_empty_inputs_show_counts_and_successful_average() {
        for total in [None, Some(0)] {
            let mut state = DisplayState::default();
            let final_line = state
                .line(Duration::from_secs(3), &snapshot(0, total), true, false)
                .unwrap();
            assert_eq!(
                final_line,
                "done · 0 B read · stage 2/3 · avg 0 rows/s · 0.0 MB/s"
            );
        }
    }
}
