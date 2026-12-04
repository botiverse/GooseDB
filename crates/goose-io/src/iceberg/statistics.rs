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

use std::collections::HashMap;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;
use std::sync::Arc;

use datasketches::common::NumStdDev;
use datasketches::theta::CompactThetaSketch;
use goose_ir::stats::Estimate;
use goose_ir::stats::Provenance;
use serde_json::Value;

use crate::iceberg::metadata::resolve_iceberg_location;
use crate::iceberg::metadata::IcebergTableMetadata;
use crate::ObjectStore;

const THETA: &str = "apache-datasketches-theta-v1";
// Optional planning metadata must never require allocating an entire statistics object.
const MAX_BYTES: usize = 8 << 20;
type Fields = HashMap<i32, Estimate<u64>>;

fn field(blob: &Value, snapshot: i64) -> Option<i32> {
    if blob.get("type")?.as_str()? != THETA || blob.get("snapshot-id")?.as_i64()? != snapshot {
        return None;
    }
    let [field] = blob.get("fields")?.as_array()?.as_slice() else {
        return None;
    };
    i32::try_from(field.as_i64()?).ok()
}

fn ndv(blob: &Value) -> Option<u64> {
    let raw = blob.get("properties")?.get("ndv")?.as_str()?;
    raw.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| raw.parse().ok())
        .flatten()
}

fn decoded(bytes: &[u8], codec: Option<&str>) -> Option<Vec<u8>> {
    let reader: Box<dyn Read + '_> = match codec {
        None => return Some(bytes.to_vec()),
        Some("lz4") => Box::new(lz4_flex::frame::FrameDecoder::new(bytes)),
        Some("zstd") => Box::new(zstd::stream::read::Decoder::new(bytes).ok()?),
        _ => return None,
    };
    let mut result = Vec::new();
    reader
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut result)
        .ok()?;
    (result.len() <= MAX_BYTES).then_some(result)
}

fn read_range(
    store: Option<&Arc<dyn ObjectStore>>,
    key: &str,
    start: u64,
    len: usize,
) -> Option<Vec<u8>> {
    if len > MAX_BYTES {
        return None;
    }
    if let Some(store) = store {
        let bytes = crate::object_store::admitted_range(store.as_ref(), key, start, len).ok()?;
        return (bytes.len() == len).then(|| bytes.to_vec());
    }
    let mut file = crate::local_io::AdmittedFile::open(Path::new(key)).ok()?;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = vec![0; len];
    file.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

fn read_blobs(
    file: &Value,
    snapshot: i64,
    wanted: &[i32],
    read: impl Fn(u64, usize) -> Option<Vec<u8>>,
    output: &mut Fields,
) -> Option<()> {
    let size = file.get("file-size-in-bytes")?.as_u64()?;
    let len = file.get("file-footer-size-in-bytes")?.as_u64()?;
    let offset = size.checked_sub(len)?;
    if offset < 4 || len < 16 || read(0, 4)?.as_slice() != b"PFA1" {
        return None;
    }
    let footer = read(offset, usize::try_from(len).ok()?)?;
    let end = footer.len().checked_sub(12)?;
    if footer.get(..4)? != b"PFA1" || footer.get(end + 8..)? != b"PFA1" {
        return None;
    }
    let payload_size = u32::from_le_bytes(footer.get(end..end + 4)?.try_into().ok()?) as usize;
    if payload_size.checked_add(4)? != end {
        return None;
    }
    let codec = match footer.get(end + 4..end + 8)? {
        [0, 0, 0, 0] => None,
        [1, 0, 0, 0] => Some("lz4"),
        _ => return None,
    };
    let footer: Value = serde_json::from_slice(&decoded(&footer[4..end], codec)?).ok()?;
    for blob in footer.get("blobs")?.as_array()? {
        let Some(id) = field(blob, snapshot).filter(|id| wanted.contains(id)) else {
            continue;
        };
        let estimate = (|| {
            let start = blob.get("offset")?.as_u64()?;
            let length = blob.get("length")?.as_u64()?;
            if start < 4 || start.checked_add(length)? > offset {
                return None;
            }
            let bytes = read(start, usize::try_from(length).ok()?)?;
            let bytes = decoded(
                &bytes,
                blob.get("compression-codec").and_then(Value::as_str),
            )?;
            let sketch = CompactThetaSketch::deserialize(&bytes).ok()?;
            Some(Estimate {
                point: Some(sketch.estimate().round() as u64),
                lo: Some(sketch.lower_bound(NumStdDev::Two).floor() as u64),
                hi: Some(sketch.upper_bound(NumStdDev::Two).ceil() as u64),
                provenance: Provenance::Sketch {
                    source: "puffin-theta",
                    snapshot,
                    standard_deviations: Some(2),
                },
            })
        })();
        if let Some(estimate) = estimate {
            output.insert(id, estimate);
        }
    }
    Some(())
}

pub(super) fn snapshot_ndvs(
    metadata: &IcebergTableMetadata,
    snapshot: i64,
    dir: &Path,
    store: Option<&Arc<dyn ObjectStore>>,
    credentials: &crate::credentials::StorageCredentials,
) -> exn::Result<Fields, crate::IoError> {
    let budget = goose_vector::ScanByteBudget::current();
    let check = || {
        if budget
            .read_cancellation()
            .is_some_and(|v| v.load(std::sync::atomic::Ordering::Acquire))
            || crate::object_store::io_deadline().remaining_ms() == Some(0)
        {
            return Err(exn::Exn::new(crate::IoError::new(
                goose_ir::ErrorCode::Cancelled,
                "Statistics read cancelled",
            )));
        }
        Ok(())
    };
    let mut output = Fields::new();
    let Some(files) = metadata.extra.get("statistics").and_then(Value::as_array) else {
        return Ok(output);
    };
    for file in files {
        check()?;
        if file.get("snapshot-id").and_then(Value::as_i64) != Some(snapshot)
            || file.get("key-metadata").is_some_and(|v| !v.is_null())
        {
            continue;
        }
        let Some(blobs) = file.get("blob-metadata").and_then(Value::as_array) else {
            continue;
        };
        let mut missing = Vec::new();
        for blob in blobs {
            let Some(id) = field(blob, snapshot) else {
                continue;
            };
            if let Some(n) = ndv(blob) {
                output.insert(
                    id,
                    Estimate {
                        point: Some(n),
                        lo: None,
                        hi: None,
                        provenance: Provenance::Sketch {
                            source: "puffin-theta",
                            snapshot,
                            standard_deviations: None,
                        },
                    },
                );
            } else {
                missing.push(id);
            }
        }
        if missing.is_empty() {
            continue;
        }
        if let Some(path) = file.get("statistics-path").and_then(Value::as_str) {
            let key = resolve_iceberg_location(dir, Some(&metadata.location), path);
            if credentials.location_policy().check_read_path(&key).is_ok() {
                read_blobs(
                    file,
                    snapshot,
                    &missing,
                    |start, len| read_range(store, &key, start, len),
                    &mut output,
                );
            }
        }
    }
    check()?;
    Ok(output)
}
