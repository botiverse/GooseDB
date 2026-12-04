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

//! Collect exclusive thread intervals in the isolated SQL process.
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::io::BufWriter;
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::sync::OnceLock;

use fastant::Instant;
use goose_ir::timeline::Activity;
use goose_ir::timeline::Event;
use serde::Serialize;
use serde_json::json;

// A full buffer stops retaining intervals. Totals still include all transitions.
const MAX_INTERVALS: usize = 1_000_000;
const FLUSH_AT: usize = 1024;

static CAPTURE: OnceLock<Capture> = OnceLock::new();
thread_local! {
    static LANE: RefCell<Lane> = RefCell::new(Lane::default());
}

struct Capture {
    origin: Instant,
    counters: Option<super::counters::Counts>,
    data: Mutex<Data>,
}
#[derive(Default)]
struct Data {
    threads: Vec<String>,
    intervals: Vec<(usize, Interval)>,
    totals: BTreeMap<(usize, Label), Total>,
    dropped: u64,
    first_dropped_ns: Option<u64>,
}
#[derive(Clone, Copy, Default, Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct Label {
    state: &'static str,
    operator: &'static str,
    pipeline: usize,
    driver: usize,
}
#[derive(Clone, Copy)]
struct Frame {
    label: Label,
    morsel: Option<u64>,
}
#[derive(Default, Serialize)]
struct Total {
    wall_ns: u64,
    cpu_ns: Option<u64>,
    missing_cpu: bool,
    input_rows: u64,
    output_rows: u64,
    output_bytes: u64,
}
#[derive(Clone, Copy)]
struct Tick {
    wall: u64,
    cpu: Option<u64>,
}
struct Interval {
    frame: Frame,
    start: u64,
    duration: u64,
}
#[derive(Default)]
struct Lane {
    tid: Option<usize>,
    stack: Vec<Frame>,
    previous: Option<Tick>,
    intervals: Vec<Interval>,
    totals: BTreeMap<Label, Total>,
}

pub(crate) fn start() -> Result<(), &'static str> {
    CAPTURE
        .set(Capture {
            origin: Instant::now(),
            counters: super::counters::read(),
            data: Mutex::default(),
        })
        .map_err(|_| "a capture is already active")?;
    // The calibration run measures process counters over the same SQL boundary
    // with event collection disabled. Both runs still use an isolated child.
    if goose_ir::GlobalContext::current()
        .env_var_os("GOOSE_PROFILE_COUNTERS_ONLY")
        .is_none()
    {
        goose_ir::timeline::install(record).map_err(|_| "a trace observer is already installed")?;
    }
    Ok(())
}

fn record(event: Event) {
    let capture = CAPTURE.get().expect("observer installed after capture");
    LANE.with_borrow_mut(|lane| {
        if let Event::Output { rows, bytes } = event {
            if let Some(frame) = lane.stack.last() {
                let total = lane.totals.entry(frame.label).or_default();
                total.output_rows += rows as u64;
                total.output_bytes += bytes as u64;
            }
            return;
        }
        let tick = Tick {
            wall: capture.origin.elapsed().as_nanos() as u64,
            cpu: goose_ir::GlobalContext::current().thread_cpu_time_ns(),
        };
        let tid = *lane.tid.get_or_insert_with(|| {
            let mut d = capture.data.lock().unwrap();
            let id = d.threads.len();
            d.threads
                .push(std::thread::current().name().unwrap_or("worker").to_owned());
            id
        });
        if let (Some(&frame), Some(last)) = (lane.stack.last(), lane.previous) {
            let duration = tick.wall.saturating_sub(last.wall);
            let total = lane.totals.entry(frame.label).or_default();
            total.wall_ns += duration;
            if let Some(delta) = tick
                .cpu
                .zip(last.cpu)
                .and_then(|(now, before)| now.checked_sub(before))
            {
                *total.cpu_ns.get_or_insert(0) += delta;
            } else {
                total.missing_cpu = true;
            }
            lane.intervals.push(Interval {
                frame,
                start: last.wall,
                duration,
            });
        }
        match event {
            Event::Output { .. } => unreachable!(),
            Event::Leave => {
                lane.stack.pop().expect("trace span on its original thread");
            }
            Event::Enter(action) => {
                let mut frame = lane.stack.last().copied().unwrap_or(Frame {
                    label: Label {
                        state: "unattributed",
                        operator: "execution",
                        ..Default::default()
                    },
                    morsel: None,
                });
                match action {
                    Activity::Query => frame.label.operator = "query",
                    Activity::Morsel { id } => frame.morsel = Some(id),
                    Activity::Driver { pipeline, driver } => {
                        frame.label.pipeline = pipeline;
                        frame.label.driver = driver;
                        frame.label.operator = "driver";
                        frame.label.state = "unattributed";
                    }
                    Activity::Compute { operator, rows } => {
                        frame.label.operator = operator;
                        frame.label.state = "compute";
                        lane.totals.entry(frame.label).or_default().input_rows += rows as u64;
                    }
                    Activity::Wait(reason) => frame.label.state = reason,
                    Activity::Spill => frame.label.state = "spill",
                }
                lane.stack.push(frame);
            }
        }
        lane.previous = Some(tick);
        if lane.stack.is_empty() || lane.intervals.len() >= FLUSH_AT {
            let mut d = capture.data.lock().unwrap();
            let room = MAX_INTERVALS.saturating_sub(d.intervals.len());
            for (i, interval) in lane.intervals.drain(..).enumerate() {
                if i < room {
                    d.intervals.push((tid, interval));
                } else {
                    d.first_dropped_ns = Some(
                        d.first_dropped_ns
                            .map_or(interval.start, |t| t.min(interval.start)),
                    );
                    d.dropped += 1;
                }
            }
            for (label, value) in std::mem::take(&mut lane.totals) {
                let total = d.totals.entry((tid, label)).or_default();
                total.wall_ns += value.wall_ns;
                if let Some(ns) = value.cpu_ns {
                    *total.cpu_ns.get_or_insert(0) += ns;
                }
                total.missing_cpu |= value.missing_cpu;
                total.input_rows += value.input_rows;
                total.output_rows += value.output_rows;
                total.output_bytes += value.output_bytes;
            }
        }
    });
}

pub(crate) fn finish(dir: &Path) -> io::Result<()> {
    let capture = CAPTURE.get().expect("capture started");
    let counters = super::counters::read()
        .zip(capture.counters)
        .and_then(|(end, start)| end.since(start));
    let query_wall_ns = capture.origin.elapsed().as_nanos() as u64;
    let data = capture.data.lock().unwrap();
    let mut trace = BufWriter::new(File::create(dir.join("trace.json"))?);
    write!(trace, "{{\"displayTimeUnit\":\"ns\",\"traceEvents\":[")?;
    let mut first = true;
    let mut event = |value| -> io::Result<()> {
        if !std::mem::take(&mut first) {
            trace.write_all(b",")?;
        }
        serde_json::to_writer(&mut trace, &value)?;
        Ok(())
    };
    for (tid, name) in data.threads.iter().enumerate() {
        event(json!({"ph":"M","name":"thread_name","pid":1,"tid":tid,"args":{"name":name}}))?;
    }
    for (tid, interval) in &data.intervals {
        let label = interval.frame.label;
        event(
            json!({"ph":"X","name":label.operator,"cat":label.state,"pid":1,"tid":tid,
            "ts":interval.start as f64 / 1000.0,"dur":interval.duration as f64 / 1000.0,
            "args":{"state":label.state,"pipeline":label.pipeline,"driver":label.driver,"morsel":interval.frame.morsel}}),
        )?;
    }
    write!(
        trace,
        "],\"dropped\":{},\"firstDroppedNs\":{}}}",
        data.dropped,
        serde_json::to_string(&data.first_dropped_ns)?
    )?;
    trace.flush()?;
    let groups = data.totals.iter().map(|((tid, label), t)| {
        let cpu = t.cpu_ns.filter(|_| !t.missing_cpu);
        let denominator = if label.operator == "Scan" { t.output_rows } else { t.input_rows };
        json!({"tid":tid,"pipeline":label.pipeline,"driver":label.driver,"operator":label.operator,
               "state":label.state,"wall_ns":t.wall_ns,"thread_cpu_ns":cpu,"input_rows":t.input_rows,
               "output_rows":(label.operator == "Scan" && label.state == "compute").then_some(t.output_rows),
               "output_bytes":(label.operator == "Scan" && label.state == "compute").then_some(t.output_bytes),
               "cpu_ns_per_row":cpu.filter(|_| denominator != 0).map(|ns| ns as f64 / denominator as f64)})
    }).collect::<Vec<_>>();
    let mut out = BufWriter::new(File::create(dir.join("profile.json"))?);
    serde_json::to_writer(
        &mut out,
        &json!({"query_wall_ns":query_wall_ns,"process_counters":counters,
        "groups":groups,"dropped_intervals":data.dropped,
        "first_dropped_ns":data.first_dropped_ns}),
    )?;
    out.flush()
}
