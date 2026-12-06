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

//! Opt-in per-table, per-column Parquet scan profiler enabled via
//! `GOOSE_SCAN_COLUMN_PROFILE=1`. Records pages, bytes, selected-page ratio,
//! I/O, decompression, and decode thread times with zero overhead when off.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::sync::OnceLock;

use fastant::Instant;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ColProfileKey {
    pub table: String,
    pub column: String,
    pub stage: &'static str,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ColProfileStats {
    pub calls: u64,
    pub rows_morsel: u64,
    pub rows_in: u64,
    pub rows_out: u64,
    pub io_bytes: u64,
    pub io_ns: u64,
    pub chunk_data_pages: u64,
    pub window_pages: u64,
    pub selected_pages: u64,
    pub dict_pages: u64,
    pub rows_in_selected_pages: u64,
    pub comp_bytes_decomp: u64,
    pub uncomp_bytes_decomp: u64,
    pub decompress_ns: u64,
    pub decode_ns: u64,
    pub total_ns: u64,
    pub fallback_calls: u64,
}

impl ColProfileStats {
    fn add_assign(&mut self, other: &Self) {
        self.calls += other.calls;
        self.rows_morsel += other.rows_morsel;
        self.rows_in += other.rows_in;
        self.rows_out += other.rows_out;
        self.io_bytes += other.io_bytes;
        self.io_ns += other.io_ns;
        self.chunk_data_pages += other.chunk_data_pages;
        self.window_pages += other.window_pages;
        self.selected_pages += other.selected_pages;
        self.dict_pages += other.dict_pages;
        self.rows_in_selected_pages += other.rows_in_selected_pages;
        self.comp_bytes_decomp += other.comp_bytes_decomp;
        self.uncomp_bytes_decomp += other.uncomp_bytes_decomp;
        self.decompress_ns += other.decompress_ns;
        self.decode_ns += other.decode_ns;
        self.total_ns += other.total_ns;
        self.fallback_calls += other.fallback_calls;
    }
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static REGISTRY: OnceLock<Mutex<BTreeMap<ColProfileKey, ColProfileStats>>> = OnceLock::new();

thread_local! {
    static CURRENT_TABLE: RefCell<Option<String>> = const { RefCell::new(None) };
}

pub fn enable() {
    ENABLED.store(true, Ordering::Release);
}

#[inline]
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

fn registry() -> &'static Mutex<BTreeMap<ColProfileKey, ColProfileStats>> {
    REGISTRY.get_or_init(|| Mutex::new(BTreeMap::new()))
}

pub fn normalize_table_label(file_key: &str, filter_tag: &str) -> String {
    let path = Path::new(file_key);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file_key);
    let base = if stem.starts_with("part") || stem.starts_with("data") {
        path.parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or(stem)
    } else {
        stem
    };
    if filter_tag.is_empty() {
        base.to_owned()
    } else {
        format!("{base}[{filter_tag}]")
    }
}

pub struct TableScopeGuard {
    prev: Option<String>,
    active: bool,
}

impl TableScopeGuard {
    #[inline]
    pub fn enter(file_key: &str, filter_tag: impl FnOnce() -> String) -> Self {
        if !enabled() {
            return Self {
                prev: None,
                active: false,
            };
        }
        let label = normalize_table_label(file_key, &filter_tag());
        let prev = CURRENT_TABLE.with(|cell| cell.borrow_mut().replace(label));
        Self { prev, active: true }
    }
}

impl Drop for TableScopeGuard {
    fn drop(&mut self) {
        if self.active {
            let prev = self.prev.take();
            let _ = CURRENT_TABLE.try_with(|cell| {
                *cell.borrow_mut() = prev;
            });
        }
    }
}

pub struct ColumnRecorder {
    active: bool,
    column: String,
    stage: &'static str,
    started: Instant,
    pub stats: ColProfileStats,
}

impl ColumnRecorder {
    #[inline]
    pub fn start(column: &str, stage: &'static str, rows_morsel: usize, rows_in: usize) -> Self {
        if !enabled() {
            return Self {
                active: false,
                column: String::new(),
                stage,
                started: Instant::now(),
                stats: ColProfileStats::default(),
            };
        }
        let stats = ColProfileStats {
            calls: 1,
            rows_morsel: rows_morsel as u64,
            rows_in: rows_in as u64,
            ..Default::default()
        };
        Self {
            active: true,
            column: column.to_owned(),
            stage,
            started: Instant::now(),
            stats,
        }
    }

    #[inline]
    pub fn is_active(&self) -> bool {
        self.active
    }

    #[inline]
    pub fn record_io(&mut self, bytes: usize, elapsed_ns: u64) {
        if self.active {
            self.stats.io_bytes += bytes as u64;
            self.stats.io_ns += elapsed_ns;
        }
    }

    #[inline]
    pub fn record_decompress(&mut self, comp_bytes: usize, uncomp_bytes: usize, elapsed_ns: u64) {
        if self.active {
            self.stats.comp_bytes_decomp += comp_bytes as u64;
            self.stats.uncomp_bytes_decomp += uncomp_bytes as u64;
            self.stats.decompress_ns += elapsed_ns;
        }
    }

    #[inline]
    pub fn finish(mut self, rows_out: usize) {
        if !self.active {
            return;
        }
        let total = self.started.elapsed().as_nanos() as u64;
        self.stats.rows_out = rows_out as u64;
        self.stats.total_ns = total;
        self.stats.decode_ns = total
            .saturating_sub(self.stats.io_ns)
            .saturating_sub(self.stats.decompress_ns);
        let table = CURRENT_TABLE
            .try_with(|cell| cell.borrow().clone())
            .ok()
            .flatten()
            .unwrap_or_else(|| "<unknown>".to_owned());
        let key = ColProfileKey {
            table,
            column: self.column,
            stage: self.stage,
        };
        registry()
            .lock()
            .unwrap()
            .entry(key)
            .or_default()
            .add_assign(&self.stats);
    }
}

pub fn record_extra(column: &str, stage: &'static str, stats: ColProfileStats) {
    if !enabled() {
        return;
    }
    let table = CURRENT_TABLE
        .try_with(|cell| cell.borrow().clone())
        .ok()
        .flatten()
        .unwrap_or_else(|| "<unknown>".to_owned());
    let key = ColProfileKey {
        table,
        column: column.to_owned(),
        stage,
    };
    registry()
        .lock()
        .unwrap()
        .entry(key)
        .or_default()
        .add_assign(&stats);
}

pub fn format_scan_column_profile() -> Option<String> {
    use std::fmt::Write as _;

    if !enabled() {
        return None;
    }
    let map = registry().lock().unwrap();
    if map.is_empty() {
        return None;
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "\n=== GOOSE_SCAN_COLUMN_PROFILE (cumulative thread time across drivers) ==="
    );
    let _ = writeln!(
        out,
        "{:<34} {:<24} {:<11} {:>6} {:>10} {:>10} {:>7} {:>7} {:>7} {:>7} {:>9} {:>9} {:>9} {:>8} {:>8} {:>8} {:>8} {:>4}",
        "table",
        "column",
        "stage",
        "calls",
        "rows_in",
        "rows_out",
        "chk_pg",
        "win_pg",
        "sel_pg",
        "sel/win",
        "io_MiB",
        "cmp_MiB",
        "unc_MiB",
        "io_ms",
        "dcmp_ms",
        "dec_ms",
        "tot_ms",
        "fb"
    );
    let mut tot_io = 0u64;
    let mut tot_decomp = 0u64;
    let mut tot_dec = 0u64;
    let mut tot_all = 0u64;
    let mut tot_io_bytes = 0u64;
    let mut tot_comp_bytes = 0u64;
    let mut tot_uncomp_bytes = 0u64;
    for (k, s) in map.iter() {
        tot_io += s.io_ns;
        tot_decomp += s.decompress_ns;
        tot_dec += s.decode_ns;
        tot_all += s.total_ns;
        tot_io_bytes += s.io_bytes;
        tot_comp_bytes += s.comp_bytes_decomp;
        tot_uncomp_bytes += s.uncomp_bytes_decomp;
        let sel_ratio = if s.window_pages > 0 {
            format!(
                "{:6.1}%",
                100.0 * s.selected_pages as f64 / s.window_pages as f64
            )
        } else {
            "   n/a ".to_owned()
        };
        let row_density = if s.rows_in_selected_pages > 0 {
            format!(
                " row_dens={:.1}%",
                100.0 * s.rows_out as f64 / s.rows_in_selected_pages as f64
            )
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "{:<34} {:<24} {:<11} {:>6} {:>10} {:>10} {:>7} {:>7} {:>7} {:>7} {:>9.2} {:>9.2} {:>9.2} {:>8.2} {:>8.2} {:>8.2} {:>8.2} {:>4}{}",
            k.table,
            k.column,
            k.stage,
            s.calls,
            s.rows_in,
            s.rows_out,
            s.chunk_data_pages,
            s.window_pages,
            s.selected_pages,
            sel_ratio,
            s.io_bytes as f64 / (1024.0 * 1024.0),
            s.comp_bytes_decomp as f64 / (1024.0 * 1024.0),
            s.uncomp_bytes_decomp as f64 / (1024.0 * 1024.0),
            s.io_ns as f64 / 1e6,
            s.decompress_ns as f64 / 1e6,
            s.decode_ns as f64 / 1e6,
            s.total_ns as f64 / 1e6,
            s.fallback_calls,
            row_density
        );
    }
    let _ = writeln!(
        out,
        "{:<34} {:<24} {:<11} {:>6} {:>10} {:>10} {:>7} {:>7} {:>7} {:>7} {:>9.2} {:>9.2} {:>9.2} {:>8.2} {:>8.2} {:>8.2} {:>8.2}",
        "TOTAL",
        "-",
        "-",
        "-",
        "-",
        "-",
        "-",
        "-",
        "-",
        "-",
        tot_io_bytes as f64 / (1024.0 * 1024.0),
        tot_comp_bytes as f64 / (1024.0 * 1024.0),
        tot_uncomp_bytes as f64 / (1024.0 * 1024.0),
        tot_io as f64 / 1e6,
        tot_decomp as f64 / 1e6,
        tot_dec as f64 / 1e6,
        tot_all as f64 / 1e6
    );
    let mut by_table: BTreeMap<&str, ColProfileStats> = BTreeMap::new();
    for (k, s) in map.iter() {
        by_table.entry(k.table.as_str()).or_default().add_assign(s);
    }
    let _ = writeln!(out, "\n=== GOOSE_SCAN_TABLE_SUBTOTALS ===");
    let _ = writeln!(
        out,
        "{:<34} {:>9} {:>9} {:>9} {:>8} {:>8} {:>8} {:>8} {:>4}",
        "table", "io_MiB", "cmp_MiB", "unc_MiB", "io_ms", "dcmp_ms", "dec_ms", "tot_ms", "fb"
    );
    for (tbl, s) in by_table {
        let _ = writeln!(
            out,
            "{:<34} {:>9.2} {:>9.2} {:>9.2} {:>8.2} {:>8.2} {:>8.2} {:>8.2} {:>4}",
            tbl,
            s.io_bytes as f64 / (1024.0 * 1024.0),
            s.comp_bytes_decomp as f64 / (1024.0 * 1024.0),
            s.uncomp_bytes_decomp as f64 / (1024.0 * 1024.0),
            s.io_ns as f64 / 1e6,
            s.decompress_ns as f64 / 1e6,
            s.decode_ns as f64 / 1e6,
            s.total_ns as f64 / 1e6,
            s.fallback_calls
        );
    }
    Some(out)
}
