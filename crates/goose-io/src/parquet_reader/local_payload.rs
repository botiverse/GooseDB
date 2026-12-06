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

//! Issue independent full-column reads after the filter has selected rows.
use std::collections::HashMap;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use goose_vector::ContainerMemory;
use goose_vector::RetainedBuffer;
use parquet::file::reader::Length;
use tokio::task::JoinHandle;

use crate::object_store::block_on_io;
use crate::object_store::io_runtime;
use crate::object_store::spawn_blocking_io;
use crate::pread::ColumnChunkSlice;
use crate::pread::PreadFile;
use crate::IoError;

struct ReservedBytes {
    data: Bytes,
    _reservation: RetainedBuffer,
}

impl AsRef<[u8]> for ReservedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

pub(super) struct PendingRead(JoinHandle<exn::Result<ColumnChunkSlice, IoError>>);

impl PendingRead {
    pub(super) fn finish(mut self) -> exn::Result<ColumnChunkSlice, IoError> {
        block_on_io(&mut self.0)
            .map_err(|e| IoError::internal(format!("Local column read task failed: {e}")))?
    }
}

impl Drop for PendingRead {
    fn drop(&mut self) {
        // A submitted syscall may finish, but queued reads can be cancelled.
        self.0.abort();
    }
}

pub(super) fn start(
    file: &PreadFile,
    chunks: impl Iterator<Item = (usize, (u64, u64))>,
    window_bytes: usize,
) -> HashMap<usize, PendingRead> {
    // A driver retains a small window of compressed buffers alongside its decode buffers.
    // Avoid waiting on the same executor when invoked from a custom Tokio blocking pool.
    const MAX_COLUMNS: usize = 8;
    const MAX_BYTES: usize = 4 << 20;
    let mut pending = HashMap::new();
    if tokio::runtime::Handle::try_current().is_ok() {
        return pending;
    }
    let mut remaining = (window_bytes / 4).min(MAX_BYTES);
    let mut ranges = Vec::new();
    for (index, (offset, bytes)) in chunks {
        let Ok(len) = usize::try_from(bytes) else {
            continue;
        };
        if len == 0 || len > remaining || ranges.iter().any(|&(col, _, _)| col == index) {
            continue;
        }
        ranges.push((index, offset, len));
        remaining -= len;
        if ranges.len() == MAX_COLUMNS {
            break;
        }
    }
    if ranges.len() < 2 {
        return pending;
    }
    let memory = ContainerMemory::current();
    let scan = goose_vector::ScanByteBudget::current();
    let runtime = io_runtime();
    let _enter = runtime.enter();
    for (index, offset, len) in ranges {
        let Some(reservation) = ContainerMemory::try_retain_buffer(memory.clone(), len) else {
            continue;
        };
        let file = file.clone();
        let scan = scan.clone();
        let read = spawn_blocking_io(move || {
            if scan
                .read_cancellation()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
            {
                exn::bail!(IoError::new(
                    goose_ir::ErrorCode::Cancelled,
                    "Local column read cancelled"
                ));
            }
            let data = file.read_bytes_at(offset, len)?;
            Ok(ColumnChunkSlice::from_bytes(
                Bytes::from_owner(ReservedBytes {
                    data,
                    _reservation: reservation,
                }),
                offset,
                file.len(),
            ))
        });
        pending.insert(index, PendingRead(read));
    }
    pending
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_reads_keep_their_offsets_and_respect_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ranges");
        std::fs::write(&path, b"abcdefghijklmnop").unwrap();
        let file = PreadFile::open(&path).unwrap();
        let chunks = [(1, (8, 4)), (1, (8, 4)), (2, (0, 4)), (3, (4, 8))];
        let mut pending = start(&file, chunks.into_iter(), 32);
        assert_eq!(pending.len(), 2);
        assert_eq!(
            pending
                .remove(&2)
                .unwrap()
                .finish()
                .unwrap()
                .data()
                .as_ref(),
            b"abcd"
        );
        let later = pending.remove(&1).unwrap().finish().unwrap();
        assert_eq!(later.base_offset(), 8);
        assert_eq!(later.data().as_ref(), b"ijkl");
        assert!(start(&file, chunks.into_iter(), 8).is_empty());
    }
}
