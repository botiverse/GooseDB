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
use std::fmt;
use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use bytes::Bytes;
use goose_io::ParquetTableSource;
use goose_io::StreamingParquetWriter;
use goose_io::TableSource;
use goose_ir::DataType;
use goose_ir::Field;
use goose_ir::ScalarValue;
use goose_ir::Schema;
use goose_vector::RowVector;
use goose_vector::Vector;
use parking_lot::Mutex;
use serde_json::Value;

use super::JobRecord;
use super::JobState;
use crate::scalar_to_json;
use crate::ControlError;
use crate::QueryExecutionResponse;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageError {
    Expired,
    Io(String),
}

impl fmt::Display for PageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Expired => f.write_str("Inline results expired"),
            Self::Io(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for PageError {}

impl From<exn::Exn<goose_io::IoError>> for PageError {
    fn from(err: exn::Exn<goose_io::IoError>) -> Self {
        Self::Io(err.message.clone())
    }
}

struct Entry {
    id: u64,
    bytes: usize,
    batches: Arc<Vec<RowVector>>,
}
#[derive(Default)]
struct Cache {
    entries: VecDeque<Entry>,
    size: usize,
}
#[derive(Default)]
struct MemorySpills {
    entries: VecDeque<(u64, Bytes)>,
    bytes: usize,
}

impl MemorySpills {
    fn insert(&mut self, id: u64, data: Bytes, limit: usize) {
        if let Some(pos) = self
            .entries
            .iter()
            .position(|(existing, _)| *existing == id)
        {
            if let Some((_, old)) = self.entries.remove(pos) {
                self.bytes = self.bytes.saturating_sub(old.len());
            }
        }
        let new_bytes = data.len();
        while !self.entries.is_empty() && self.bytes.saturating_add(new_bytes) > limit {
            if let Some((_, evicted)) = self.entries.pop_front() {
                self.bytes = self.bytes.saturating_sub(evicted.len());
            }
        }
        self.bytes = self.bytes.saturating_add(new_bytes);
        self.entries.push_back((id, data));
    }

    fn get(&self, id: u64) -> Option<Bytes> {
        self.entries
            .iter()
            .rev()
            .find(|(existing, _)| *existing == id)
            .map(|(_, data)| data.clone())
    }

    fn retain(&mut self, mut keep: impl FnMut(u64) -> bool) {
        self.entries.retain(|(id, _)| keep(*id));
        self.bytes = self
            .entries
            .iter()
            .fold(0usize, |acc, (_, b)| acc.saturating_add(b.len()));
    }
}

struct DiskResult {
    path: PathBuf,
    // A reader can outlive its JobRecord. Keep ownership until the last reader is done.
    _directory_lock: Arc<File>,
}
impl Drop for DiskResult {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub(super) struct Results {
    /// When `None`, spills stay 100% in memory (`memory://job_<id>.parquet`) with zero local
    /// filesystem touches (`readOnlyRootFilesystem: true`).
    directory: Option<PathBuf>,
    directory_lock: Option<Arc<File>>,
    files: Mutex<std::collections::HashMap<u64, Arc<DiskResult>>>,
    memory_spills: Mutex<MemorySpills>,
    inline_limit: usize,
    total_limit: usize,
    cache: Mutex<Cache>,
}
impl Results {
    pub fn new(dir: Option<&Path>, inline: usize, total: usize) -> exn::Result<Self, ControlError> {
        let mut results = Self::memory(inline, total);
        if let Some(root) = dir {
            if root.as_os_str().is_empty() {
                exn::bail!(ControlError::invalid_sql(
                    "scratch directory must not be empty"
                ));
            }
            let path = std::path::absolute(root.join("results")).map_err(|e| {
                ControlError::internal(format!("Cannot resolve scratch directory: {e}"))
            })?;
            let io = |e: std::io::Error| {
                ControlError::internal(format!("Cannot initialize scratch results: {e}"))
            };
            if path.symlink_metadata().is_ok_and(|meta| !meta.is_dir()) {
                exn::bail!(ControlError::invalid_sql(
                    "Scratch results must be a directory"
                ));
            }
            results.prepare_directory(&path)?;
            let lock = goose_io::sink::open_lock_file(&path.join(".owner.lock")).map_err(io)?;
            lock.try_lock().map_err(|e| {
                ControlError::internal(format!("Cannot acquire scratch results directory: {e}"))
            })?;
            for entry in std::fs::read_dir(&path).map_err(io)? {
                let entry = entry.map_err(io)?;
                if entry.file_name() == ".owner.lock" {
                    continue;
                }
                if entry.file_type().map_err(io)?.is_dir() {
                    std::fs::remove_dir_all(entry.path()).map_err(io)?;
                } else {
                    std::fs::remove_file(entry.path()).map_err(io)?;
                }
            }
            results.directory_lock = Some(Arc::new(lock));
            results.directory = Some(path);
        }
        Ok(results)
    }
    pub fn memory(inline: usize, total: usize) -> Self {
        Self {
            directory: None,
            directory_lock: None,
            files: Mutex::default(),
            memory_spills: Mutex::default(),
            inline_limit: inline,
            total_limit: total,
            cache: Mutex::default(),
        }
    }
    pub(super) fn writer(&self, id: u64, schema: &Schema, force: bool) -> ResultWriter {
        ResultWriter {
            id,
            schema: schema.clone(),
            directory: self.directory.clone().zip(self.directory_lock.clone()),
            inline_limit: self.inline_limit.min(self.total_limit),
            force,
            bytes: 0,
            rows: 0,
            inline: Vec::new(),
            spill: None,
        }
    }

    pub fn save(
        &self,
        id: u64,
        q: &QueryExecutionResponse,
        force: bool,
        cancel: &AtomicBool,
    ) -> exn::Result<Option<String>, ControlError> {
        let mut writer = self.writer(id, &q.schema, force);
        for batch in &q.batches {
            if cancel.load(Ordering::Acquire) && !q.committed {
                exn::bail!(ControlError::cancelled("Job cancelled"));
            }
            writer.push(batch.clone())?;
        }
        writer.finish(self)
    }
    fn prepare_directory(&self, dir: &Path) -> exn::Result<(), ControlError> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(dir)
            .map_err(|e| exn::Exn::new(ControlError::internal(e.to_string())))
    }
    /// Prunes Parquet spills whose owning jobs have been evicted from the job store.
    pub fn prune_expired_files(&self, store: &dyn super::JobStore) {
        self.files.lock().retain(|id, _| store.contains(*id));
        self.memory_spills.lock().retain(|id| store.contains(id));
    }

    pub(super) fn discard(&self, id: u64) {
        self.files.lock().remove(&id);
        self.memory_spills.lock().retain(|key| key != id);
        let mut cache = self.cache.lock();
        if let Some(pos) = cache.entries.iter().position(|entry| entry.id == id) {
            if let Some(entry) = cache.entries.remove(pos) {
                cache.size -= entry.bytes;
            }
        }
    }
    pub(super) fn open(&self, r: &JobRecord) -> Result<ResultData, PageError> {
        if r.state != JobState::Succeeded {
            return Err(PageError::Io("Results are not ready".into()));
        }
        let schema = Arc::new(logical_schema(&r.columns)?);
        let storage = if r.total_rows == 0 {
            Storage::Inline(Arc::default())
        } else if let Some(path) = &r.result_uri {
            if path.starts_with("memory://") {
                let bytes = self
                    .memory_spills
                    .lock()
                    .get(r.job_id)
                    .ok_or(PageError::Expired)?;
                Storage::Parquet(
                    Box::new(ParquetTableSource::from_bytes("result", bytes)?),
                    None,
                )
            } else {
                let file = self
                    .files
                    .lock()
                    .get(&r.job_id)
                    .cloned()
                    .ok_or(PageError::Expired)?;
                if !file.path.is_file() {
                    return Err(PageError::Expired);
                }
                let source = ParquetTableSource::open("result", vec![file.path.clone()])?;
                Storage::Parquet(Box::new(source), Some(file))
            }
        } else {
            let mut c = self.cache.lock();
            if let Some(i) = c.entries.iter().position(|e| e.id == r.job_id) {
                let entry = c.entries.remove(i).unwrap();
                let batches = entry.batches.clone();
                c.entries.push_back(entry);
                Storage::Inline(batches)
            } else {
                return Err(PageError::Expired);
            }
        };
        Ok(ResultData { schema, storage })
    }
    pub fn page(
        &self,
        r: &JobRecord,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Vec<Value>>, PageError> {
        let mut out = Vec::new();
        self.open(r)?.visit(offset, limit, |b| {
            for i in 0..b.num_rows {
                out.push(b.get_row(i).iter().map(lossless_value).collect());
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Batches belong to the attempt until finish publishes the completed result.
pub(super) struct ResultWriter {
    id: u64,
    schema: Schema,
    directory: Option<(PathBuf, Arc<File>)>,
    inline_limit: usize,
    force: bool,
    bytes: usize,
    rows: usize,
    inline: Vec<RowVector>,
    spill: Option<SpillWriter>,
}

struct SpillWriter {
    parquet: StreamingParquetWriter,
    file: Option<DiskResult>,
    schema: Arc<Schema>,
}

impl SpillWriter {
    fn push(&mut self, mut out: RowVector) -> exn::Result<(), ControlError> {
        for (i, field) in out.schema.fields.iter().enumerate() {
            if field.data_type == DataType::Null {
                out.columns[i] = Arc::new(Vector::new_null(DataType::Utf8, out.num_rows));
            }
        }
        out.schema = self.schema.clone();
        self.parquet
            .write_batch(&out)
            .map_err(ControlError::from_io)
    }
}

impl ResultWriter {
    pub(super) fn rows(&self) -> usize {
        self.rows
    }

    fn start_spill(&mut self) -> exn::Result<(), ControlError> {
        // Parquet columns need unique names and a physical representation for untyped NULL.
        let mut schema = self.schema.clone();
        for (i, field) in schema.fields.iter_mut().enumerate() {
            field.name = format!("column_{i}");
            if field.data_type == DataType::Null {
                field.data_type = DataType::Utf8;
                field.nullable = true;
            }
        }
        let file = self.directory.as_ref().map(|(dir, lock)| DiskResult {
            path: dir.join(format!("job_{}_{}.tmp", self.id, goose_io::new_run_id())),
            _directory_lock: Arc::clone(lock),
        });
        let parquet = match &file {
            Some(file) => StreamingParquetWriter::new(&file.path, &schema, 4096),
            None => StreamingParquetWriter::new_in_memory(&schema, 4096),
        }
        .map_err(ControlError::from_io)?;
        let mut spill = SpillWriter {
            parquet,
            file,
            schema: Arc::new(schema),
        };
        for batch in self.inline.drain(..) {
            spill.push(batch)?;
        }
        self.spill = Some(spill);
        Ok(())
    }

    pub(super) fn push(&mut self, batch: RowVector) -> exn::Result<(), ControlError> {
        if batch.active_rows() == 0 {
            return Ok(());
        }
        let batch = if batch.selection.is_some() {
            batch.compact()
        } else {
            batch
        };
        self.bytes = self.bytes.saturating_add(batch.approx_memory_bytes());
        self.rows = self.rows.saturating_add(batch.num_rows);
        if self.spill.is_none()
            && !self.schema.is_empty()
            && (self.force || self.bytes > self.inline_limit)
        {
            self.start_spill()?;
        }
        if let Some(spill) = &mut self.spill {
            return spill.push(batch);
        }
        for offset in (0..batch.num_rows).step_by(super::CHUNK_ROWS) {
            self.inline
                .push(batch.slice(offset, (batch.num_rows - offset).min(super::CHUNK_ROWS)));
        }
        Ok(())
    }

    pub(super) fn finish(mut self, results: &Results) -> exn::Result<Option<String>, ControlError> {
        if self.rows() == 0 && self.force && !self.schema.is_empty() && self.spill.is_none() {
            self.start_spill()?;
        }
        if let Some(spill) = self.spill {
            if let Some(mut file) = spill.file {
                spill.parquet.finish().map_err(ControlError::from_io)?;
                let path = file.path.with_extension("parquet");
                std::fs::rename(&file.path, &path)
                    .map_err(|e| exn::Exn::new(ControlError::internal(e.to_string())))?;
                file.path = path;
                let uri = file.path.to_string_lossy().into_owned();
                results.files.lock().insert(self.id, Arc::new(file));
                return Ok(Some(uri));
            }
            let bytes = spill
                .parquet
                .finish_to_bytes()
                .map_err(ControlError::from_io)?;
            results
                .memory_spills
                .lock()
                .insert(self.id, Bytes::from(bytes), results.total_limit);
            return Ok(Some(format!("memory://job_{}.parquet", self.id)));
        }

        let mut cache = results.cache.lock();
        while cache.size.saturating_add(self.bytes) > results.total_limit
            || cache.entries.len() >= 1024
        {
            let Some(old) = cache.entries.pop_front() else {
                break;
            };
            cache.size -= old.bytes;
        }
        cache.size += self.bytes;
        cache.entries.push_back(Entry {
            id: self.id,
            bytes: self.bytes,
            batches: Arc::new(self.inline),
        });
        Ok(None)
    }
}

pub(crate) fn lossless_value(v: &ScalarValue) -> Value {
    const SAFE: u64 = (1 << 53) - 1;
    match v {
        ScalarValue::Int64(n) if n.unsigned_abs() > SAFE => Value::String(n.to_string()),
        ScalarValue::UInt64(n) if *n > SAFE => Value::String(n.to_string()),
        ScalarValue::Binary(_) => Value::String(v.to_string().trim_start_matches("\\x").to_owned()),
        v => scalar_to_json(v),
    }
}

fn logical_schema(fields: &[crate::FieldDto]) -> Result<Schema, PageError> {
    let mut logical = Vec::with_capacity(fields.len());
    for f in fields {
        let dt = match f.data_type.as_str() {
            "BOOLEAN" => DataType::Boolean,
            "UTF8" => DataType::Utf8,
            "NULL" => DataType::Null,
            "BINARY" => DataType::Binary,
            "INT8" => DataType::Int8,
            "INT16" => DataType::Int16,
            "INT32" => DataType::Int32,
            "INT64" => DataType::Int64,
            "UINT8" => DataType::UInt8,
            "UINT16" => DataType::UInt16,
            "UINT32" => DataType::UInt32,
            "UINT64" => DataType::UInt64,
            "FLOAT32" => DataType::Float32,
            "FLOAT64" => DataType::Float64,
            "DATE" => DataType::Date32,
            "TIMESTAMP" => DataType::TimestampMicros,
            "VARIANT" => DataType::Variant,
            s => {
                let (p, s) = s
                    .strip_prefix("DECIMAL(")
                    .and_then(|v| v.strip_suffix(')'))
                    .and_then(|v| v.split_once(','))
                    .and_then(|(p, s)| Some((p.parse().ok()?, s.parse().ok()?)))
                    .ok_or_else(|| PageError::Io("Invalid stored result schema".into()))?;
                DataType::Decimal(p, s)
            }
        };
        logical.push(Field::new(&f.name, dt, f.nullable));
    }
    Ok(Schema::new(logical))
}

enum Storage {
    Inline(Arc<Vec<RowVector>>),
    Parquet(Box<ParquetTableSource>, Option<Arc<DiskResult>>),
}
pub(crate) struct ResultData {
    pub schema: Arc<Schema>,
    storage: Storage,
}
impl ResultData {
    pub fn visit(
        self,
        mut offset: usize,
        mut remaining: usize,
        mut consume: impl FnMut(RowVector) -> Result<(), PageError>,
    ) -> Result<(), PageError> {
        let mut emit = |batch: &RowVector, offset: &mut usize, remaining: &mut usize| {
            let start = (*offset).min(batch.num_rows);
            *offset -= start;
            let n = (*remaining).min(batch.num_rows - start);
            if n > 0 {
                let mut slice = batch.slice(start, n);
                slice.schema = self.schema.clone();
                consume(slice)?;
                *remaining -= n;
            }
            Ok::<_, PageError>(())
        };
        match self.storage {
            Storage::Inline(batches) => {
                for b in batches.iter() {
                    if remaining == 0 {
                        break;
                    }
                    emit(b, &mut offset, &mut remaining)?;
                }
            }
            Storage::Parquet(src, _file) => {
                for m in src.plan_morsels(None, &[], super::CHUNK_ROWS)?.0 {
                    if remaining == 0 {
                        break;
                    }
                    let p = m
                        .downcast_custom::<goose_io::ParquetMorsel>()
                        .ok_or_else(|| PageError::Io("Invalid result morsel".into()))?;
                    if offset >= p.num_rows {
                        offset -= p.num_rows;
                        continue;
                    }
                    for mut b in src.read_morsel(&m, 4096)? {
                        b.schema = self.schema.clone();
                        for (i, f) in self.schema.fields.iter().enumerate() {
                            if f.data_type == DataType::Null {
                                b.columns[i] =
                                    Arc::new(Vector::new_null(DataType::Null, b.num_rows));
                            }
                        }
                        emit(&b, &mut offset, &mut remaining)?;
                        if remaining == 0 {
                            break;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
