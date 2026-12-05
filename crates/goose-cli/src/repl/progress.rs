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

// Sample decoded throughput once per second. Missing seconds stay blank.
const TREND_SECONDS: usize = 8;

#[derive(Default)]
struct ThroughputTrend {
    points: VecDeque<(u64, f64)>,
}

impl ThroughputTrend {
    fn sample(&mut self, second: u64, bytes_per_second: Option<f64>) {
        let first = second.saturating_sub(TREND_SECONDS as u64 - 1);
        while self.points.front().is_some_and(|&(t, _)| t < first) {
            self.points.pop_front();
        }
        if self.points.back().is_none_or(|&(t, _)| t != second) {
            if let Some(rate) = bytes_per_second {
                self.points.push_back((second, rate));
            }
        }
    }

    fn bars(&self, second: u64) -> String {
        const LEVELS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
        let mut bars = [' '; TREND_SECONDS];
        let peak = self
            .points
            .iter()
            .map(|&(_, rate)| rate)
            .fold(0.0, f64::max);
        for &(t, rate) in &self.points {
            let index = TREND_SECONDS - 1 - (second - t) as usize;
            bars[index] = if rate > 0.0 {
                LEVELS[((rate / peak) * 7.0).round() as usize]
            } else {
                '·'
            };
        }
        bars.iter().collect()
    }
}

#[derive(Default)]
struct DisplayState {
    samples: VecDeque<Sample>,
    trend: ThroughputTrend,
    continuous_since: Duration,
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
        let previous = self.samples.back().copied().unwrap_or_default();
        if elapsed.saturating_sub(previous.elapsed) > WINDOW {
            self.continuous_since = elapsed;
        }
        if now.bytes < previous.bytes || now.rows < previous.rows {
            self.trend.points.clear();
            self.continuous_since = elapsed;
        }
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
        if styled && !finished {
            // A lost poll or restarted execution leaves a gap until a full second is observed.
            let valid = elapsed.saturating_sub(self.continuous_since) >= WINDOW;
            self.trend
                .sample(elapsed.as_secs(), valid.then_some(bytes_per_second));
        }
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
        let label = if let Some(percent) = percent {
            let finishing = if !finished
                && p.planned_scan_bytes
                    .is_some_and(|n| p.completed_scan_bytes >= n)
            {
                " · finishing"
            } else {
                ""
            };
            format!("{percent}% · {stage}{finishing} · {rates}")
        } else {
            let status = if finished { "done · " } else { "" };
            format!(
                "{status}{} read · {stage} · {rates}",
                crate::output::bytes(p.bytes_scanned)
            )
        };
        if styled && !finished {
            Some(format!("[{}] {label}", self.trend.bars(elapsed.as_secs())))
        } else if let Some(percent) = percent {
            let fill = percent as usize / 10;
            Some(format!(
                "[{}{}] {label}",
                "=".repeat(fill),
                " ".repeat(10 - fill)
            ))
        } else {
            Some(label)
        }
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

// The glyphs encode throughput. The background encodes completed scan bytes.
// An underline pulses at the frontier, or travels the track when its total is unknown.
fn paint_line(visible: &str, percent: Option<u64>, elapsed: Duration, finished: bool) -> String {
    if finished {
        let end = visible
            .find(']')
            .map(|i| i + 1)
            .or_else(|| visible.find(' '))
            .unwrap_or(visible.len());
        return format!("\x1b[32m{}\x1b[0m{}", &visible[..end], &visible[end..]);
    }
    let filled = percent.unwrap_or(0) as usize * TREND_SECONDS / 100;
    let tick = elapsed.as_millis() / 500;
    let pulse = if percent.is_some() {
        tick.is_multiple_of(2).then_some(filled)
    } else {
        Some((tick % TREND_SECONDS as u128) as usize)
    };
    let mut out = String::from("\x1b[36m");
    if let Some(inside) = visible.strip_prefix('[') {
        out.push('[');
        let (cells, rest) = inside
            .split_once(']')
            .map_or((inside, None), |(cells, rest)| (cells, Some(rest)));
        for (i, ch) in cells.chars().enumerate() {
            let style = match (i < filled, pulse == Some(i)) {
                (true, _) => "\x1b[0;97;44m",
                (false, true) => "\x1b[0;4;36m",
                (false, false) => "\x1b[0;36m",
            };
            out.push_str(style);
            out.push(ch);
        }
        if let Some(rest) = rest {
            out.push_str("\x1b[0;36m]\x1b[0m");
            out.push_str(rest);
            return out;
        }
    }
    out.push_str("\x1b[0m");
    out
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
            let painted = paint_line(visible, scan_percent(progress, finished), elapsed, finished);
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
    fn trend_preserves_direction_zero_missing_seconds_and_window_size() {
        let mut trend = ThroughputTrend::default();
        for (sec, value) in [0.0, 1.0, 4.0, 8.0, 4.0, 1.0, 0.0].into_iter().enumerate() {
            trend.sample(sec as u64, Some(value));
        }
        trend.sample(6, Some(500.0));
        assert_eq!(trend.bars(6), " ·▂▅█▅▂·");
        trend.sample(9, None);
        assert_eq!(trend.bars(9), "▅█▅▂·   ");
        trend.sample(20, Some(0.0));
        assert_eq!(trend.bars(20), "       ·");
    }

    #[test]
    fn history_is_inside_the_progress_bar_and_activity_does_not_change_its_values() {
        let mut display = DisplayState::default();
        for sec in 0..=3 {
            let p = snapshot(sec * 1_000_000, Some(60_000));
            let line = display.line(Duration::from_secs(sec), &p, false, true);
            if sec == 3 {
                let line = line.unwrap();
                assert!(line.starts_with("[     ███] 50%"), "{line}");
                assert!(line.ends_with("1.0 MB/s"), "{line}");
                let painted = paint_line(&line, Some(50), Duration::from_secs(3), false);
                assert_eq!(painted.matches("\x1b[0;97;44m").count(), 4);
                assert_eq!(painted.matches("\x1b[0;4;36m").count(), 1);
                assert!(painted.contains("]\x1b[0m 50%"));
            }
        }
        let clipped = paint_line("[▂█", None, Duration::ZERO, false);
        assert!(clipped.contains("\x1b[0;4;36m▂"));
        assert!(clipped.ends_with("\x1b[0m"));
        let next = paint_line("[▂█", None, Duration::from_millis(500), false);
        assert!(next.contains("\x1b[0;4;36m█"));
        assert!(!next.contains("44m"));
    }

    #[test]
    fn finishing_starts_with_the_last_range_and_success_stops_the_pulse() {
        let mut state = DisplayState::default();
        let mut p = snapshot(9_990_000, Some(100_000));
        let first = state.line(Duration::from_secs(3), &p, false, true).unwrap();
        assert!(first.contains("99%") && !first.contains("finishing"));
        p.completed_scan_bytes = 100_000;
        let tail = state.line(Duration::from_secs(4), &p, false, true).unwrap();
        assert!(tail.contains("99% · stage 2/3 · finishing"));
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
