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

// Two adjacent scan-progress buckets fit in one four-dot-high Braille cell.
const BUCKETS: usize = 32;

#[derive(Clone, Copy, Default)]
struct Bucket {
    bytes: f64,
    seconds: f64,
}

#[derive(Clone, Copy, Default)]
struct ScanPoint {
    elapsed: Duration,
    completed: u64,
    decoded: u64,
}

#[derive(Default)]
struct ThroughputProfile {
    total: Option<u64>,
    last_advance: ScanPoint,
    buckets: [Bucket; BUCKETS],
    display_scale: Option<f64>,
}

impl ThroughputProfile {
    fn observe(&mut self, total: Option<u64>, now: ScanPoint, restarted: bool) {
        let previous = self.last_advance;
        // Keep startup time in the first measured interval. If a plan changes
        // or the total arrives late, leave unobserved earlier buckets empty.
        if restarted
            || now.completed < previous.completed
            || now.decoded < previous.decoded
            || (self.total != total && (self.total.is_some() || previous.completed > 0))
        {
            *self = Self {
                total,
                last_advance: now,
                ..Self::default()
            };
            return;
        }
        self.total = total;
        if now.completed == previous.completed {
            return;
        }
        self.last_advance = now;
        let Some(total) = total.filter(|&v| v > 0) else {
            return;
        };
        let scaled = |bytes: u64| u128::from(bytes.min(total)) * BUCKETS as u128;
        let start = scaled(previous.completed);
        let end = scaled(now.completed);
        let seconds = now.elapsed.saturating_sub(previous.elapsed).as_secs_f64();
        if end <= start || seconds == 0.0 {
            return;
        }
        // A worker update can cross several buckets. Split both elapsed time
        // and decoded bytes by their overlap in completed storage-byte space.
        let width = u128::from(total);
        let first = (start / width) as usize;
        let last = end.div_ceil(width) as usize;
        for (index, bucket) in self.buckets.iter_mut().enumerate().take(last).skip(first) {
            let left = start.max(index as u128 * width);
            let right = end.min((index + 1) as u128 * width);
            let fraction = (right - left) as f64 / (end - start) as f64;
            bucket.bytes += (now.decoded - previous.decoded) as f64 * fraction;
            bucket.seconds += seconds * fraction;
        }
    }

    fn dots(&mut self) -> String {
        const LEFT: [u32; 5] = [0, 0x40, 0x44, 0x46, 0x47];
        const RIGHT: [u32; 5] = [0, 0x80, 0xa0, 0xb0, 0xb8];
        let rates = self.buckets.map(|bucket| {
            if bucket.seconds > 0.0 {
                bucket.bytes / bucket.seconds
            } else {
                0.0
            }
        });
        // Exclude the startup bucket and partial buckets. A later burst must
        // never change the height of a previously displayed column.
        if self.display_scale.is_none() {
            let completed = self.total.filter(|&n| n > 0).map_or(0, |n| {
                (u128::from(self.last_advance.completed.min(n)) * BUCKETS as u128 / u128::from(n))
                    as usize
            });
            let mut samples = rates
                .iter()
                .take(completed)
                .skip(1)
                .copied()
                .filter(|&r| r > 0.0);
            if let (Some(a), Some(b), Some(c)) = (samples.next(), samples.next(), samples.next()) {
                let mut first = [a, b, c];
                first.sort_unstable_by(f64::total_cmp);
                self.display_scale = Some(first[1]);
            }
        }
        let Some(baseline) = self.display_scale else {
            return " ".repeat(BUCKETS / 2);
        };
        let level = |rate: f64| {
            if rate > 0.0 {
                (2.0 + (rate / baseline).log2()).round().clamp(1.0, 4.0) as usize
            } else {
                0
            }
        };
        rates
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                let mask = LEFT[level(pair[0])] | RIGHT[level(pair[1])];
                if mask == 0 {
                    ' '
                } else {
                    char::from_u32(0x2800 + mask).expect("Braille cell")
                }
            })
            .collect()
    }
}

#[derive(Default)]
struct DisplayState {
    samples: VecDeque<Sample>,
    profile: ThroughputProfile,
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
        if styled {
            self.profile.observe(
                p.planned_scan_bytes.filter(|&n| n > 0),
                ScanPoint {
                    elapsed,
                    completed: p.completed_scan_bytes,
                    decoded: now.bytes,
                },
                now.bytes < previous.bytes || now.rows < previous.rows,
            );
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
        if styled && percent.is_some() {
            Some(format!("[{}] {label}", self.profile.dots()))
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

fn paint_line(visible: &str, finished: bool, frontier: Option<usize>) -> String {
    let end = if visible.starts_with('[') {
        visible.find(']').map(|i| i + 1)
    } else {
        visible.find(" · ")
    }
    .unwrap_or(visible.len());
    let color = if finished { "\x1b[32m" } else { "\x1b[36m" };
    let prefix = &visible[..end];
    if let Some((start, cell)) = frontier
        .filter(|_| visible.starts_with('['))
        .and_then(|i| prefix.char_indices().nth(i + 1))
    {
        let stop = start + cell.len_utf8();
        return format!(
            "{color}{}\x1b[4m{cell}\x1b[24m{}\x1b[0m{}",
            &prefix[..start],
            &prefix[stop..],
            &visible[end..]
        );
    }
    format!("{color}{prefix}\x1b[0m{}", &visible[end..])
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
            let frontier = if !finished && elapsed.as_millis() % 1000 < 500 {
                progress.planned_scan_bytes.filter(|&n| n > 0).map(|n| {
                    ((u128::from(progress.completed_scan_bytes) * (BUCKETS / 2) as u128
                        / u128::from(n))
                    .min((BUCKETS / 2 - 1) as u128)) as usize
                })
            } else {
                None
            };
            let painted = paint_line(visible, finished, frontier);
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
    fn progress_buckets_keep_their_position_and_split_sparse_updates() {
        let mut profile = ThroughputProfile::default();
        let point = |milliseconds, completed, decoded| ScanPoint {
            elapsed: Duration::from_millis(milliseconds),
            completed,
            decoded,
        };
        profile.observe(Some(3200), point(400, 400, 4000), false);
        profile.observe(Some(3200), point(500, 400, 4000), false);
        profile.observe(Some(3200), point(1200, 600, 6000), false);
        assert_eq!(profile.dots(), format!("⣤⣤⣀{}", " ".repeat(13)));
        profile.observe(Some(3200), point(1400, 800, 8000), false);
        assert_eq!(profile.dots(), format!("⣤⣤⣀⣤{}", " ".repeat(12)));
        // Finishing a join after the scan stops cannot change earlier rates.
        profile.observe(Some(3200), point(2400, 800, 8000), false);
        assert_eq!(profile.dots(), format!("⣤⣤⣀⣤{}", " ".repeat(12)));
        profile.observe(Some(3200), point(2410, 1000, 108000), false);
        assert_eq!(profile.dots(), format!("⣤⣤⣀⣤⣿{}", " ".repeat(11)));
        profile.observe(Some(6400), point(2500, 800, 8000), false);
        assert_eq!(profile.dots().trim(), "");
        profile.observe(Some(6400), point(2600, 1000, 9000), false);
        assert_eq!(profile.dots().trim(), "");
        profile.observe(Some(6400), point(2700, 10, 1), true);
        assert_eq!(profile.dots().trim(), "");
    }

    #[test]
    fn startup_and_late_spikes_do_not_set_the_scale() {
        let mut profile = ThroughputProfile::default();
        for (end, ms) in [
            (1, 10_000),
            (2, 10_100),
            (3, 10_200),
            (4, 10_300),
            (5, 10_301),
        ] {
            profile.observe(
                Some(32),
                ScanPoint {
                    elapsed: Duration::from_millis(ms),
                    completed: end,
                    decoded: end * 100,
                },
                false,
            );
            let dots = profile.dots();
            if end < 4 {
                assert!(dots.trim().is_empty());
            } else {
                // First pair = slow startup + steady; second pair = two steady buckets.
                assert!(dots.starts_with("⣠⣤"), "{dots}");
                if end == 5 {
                    assert_eq!(dots.chars().nth(2), Some('⡇'));
                }
            }
        }
    }

    #[test]
    fn late_or_unknown_totals_and_skipped_ranges_do_not_invent_throughput() {
        let mut display = DisplayState::default();
        let mut p = snapshot(4_000_000, None);
        let unknown = display
            .line(Duration::from_secs(3), &p, false, true)
            .unwrap();
        assert!(!unknown.starts_with('['));
        p.planned_scan_bytes = Some(p.completed_scan_bytes * 2);
        let known = display
            .line(Duration::from_secs(4), &p, false, true)
            .unwrap();
        assert!(known.starts_with(&format!("[{}] 50%", " ".repeat(16))));
        p.completed_scan_bytes *= 2;
        let done = display
            .line(Duration::from_secs(5), &p, true, true)
            .unwrap();
        assert!(done.starts_with(&format!("[{}] 100%", " ".repeat(16))));
        assert_eq!(paint_line("[⣿⣀", false, None), "\x1b[36m[⣿⣀\x1b[0m");
        assert_eq!(
            paint_line("[⣿ ⣀]", false, Some(1)),
            "\x1b[36m[⣿\x1b[4m \x1b[24m⣀]\x1b[0m"
        );
        assert!(!paint_line("12.3 GiB read · stage 1/2", false, Some(2)).contains("\x1b[4m"));
        assert!(paint_line(&done, true, None).starts_with("\x1b[32m"));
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
