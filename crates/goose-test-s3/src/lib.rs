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

//! A minimal S3-compatible object store for tests and benchmarks.
//!
//! It serves one bucket from a local directory over path-style requests
//! (`/<bucket>/<key>`), records per-request-type statistics on `/__stats`, and can
//! inject read-side latency, bandwidth limits and short reads. Writes, conditional
//! writes, multipart uploads and write-side faults arrive in later phases.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::BodyExt;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::Method;
use hyper::Request;
use hyper::Response;
use hyper::StatusCode;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;

mod stats;

/// A response body: complete, or one that fails after a prefix.
type ResBody = http_body_util::combinators::BoxBody<Bytes, std::io::Error>;

fn full(bytes: Bytes) -> ResBody {
    Full::new(bytes).map_err(|never| match never {}).boxed()
}

/// What a handler produced, plus the numbers the statistics need.
struct Handled {
    response: Response<ResBody>,
    /// Bytes actually written as the response body.
    body_bytes: u64,
    /// The object size advertised in `Content-Length`, even when there is no body.
    content_length: u64,
}

pub use stats::Stats;

/// How a read is deliberately disturbed, so a client's retry and length validation
/// can be exercised.
#[derive(Clone, Debug, Default)]
pub struct ReadFaults {
    /// Milliseconds to sleep before answering a read.
    pub delay_ms: u64,
    /// Bytes per second cap; 0 means unlimited.
    pub bytes_per_second: u64,
    /// Reserved for the truncated-object fault. Not implemented yet: hyper rejects a
    /// body shorter than its declared `Content-Length`, so this needs either a chunked
    /// response that stops early or a raw socket wrapper in front of hyper.
    pub short_read_bytes: u64,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub bucket: String,
    pub root: PathBuf,
    pub faults: ReadFaults,
}

struct Server {
    config: Config,
    stats: Arc<Stats>,
}

pub async fn serve(
    config: Config,
    listener: TcpListener,
    stats: Arc<Stats>,
) -> std::io::Result<()> {
    let server = Arc::new(Server { config, stats });
    loop {
        let (stream, _peer) = listener.accept().await?;
        let io = TokioIo::new(stream);
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let server = Arc::clone(&server);
                async move { server.handle(request).await }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(io, service)
                .await;
        });
    }
}

impl Server {
    async fn handle(
        &self,
        request: Request<Incoming>,
    ) -> Result<Response<ResBody>, std::convert::Infallible> {
        let method = request.method().clone();
        let path = request.uri().path().to_owned();
        let query = request.uri().query().unwrap_or("").to_owned();
        let range = request
            .headers()
            .get(hyper::header::RANGE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);

        let started = fastant::Instant::now();
        let handled = if path == "/__stats" {
            self.stats_response()
        } else if method == Method::GET && query.contains("list-type=2") {
            self.list_objects(&path, &query).await
        } else if method == Method::HEAD {
            self.head_object(&path).await
        } else if method == Method::GET {
            self.get_object(&path, range.as_deref()).await
        } else {
            error_handled(
                StatusCode::NOT_IMPLEMENTED,
                "NotImplemented",
                "phase 1 serves reads only",
            )
        };
        let elapsed = started.elapsed();
        // A ranged read is its own request type: it transfers a different amount.
        let kind = stats::request_kind(&method, &query, range.is_some());
        self.stats.record(
            kind,
            &path,
            handled.body_bytes,
            handled.content_length,
            elapsed,
        );
        Ok(handled.response)
    }

    fn stats_response(&self) -> Handled {
        let body = serde_json::to_vec_pretty(&self.stats.snapshot()).unwrap_or_default();
        let length = body.len() as u64;
        let response = Response::builder()
            .status(StatusCode::OK)
            .header(hyper::header::CONTENT_TYPE, "application/json")
            .header(hyper::header::CONTENT_LENGTH, length)
            .body(full(Bytes::from(body)))
            .expect("valid response");
        Handled {
            response,
            body_bytes: length,
            content_length: length,
        }
    }

    /// Maps `/bucket/key` onto the data root, refusing anything that escapes it.
    fn object_path(&self, request_path: &str) -> Result<PathBuf, Box<Handled>> {
        let trimmed = request_path.trim_start_matches('/');
        let Some((bucket, key)) = trimmed.split_once('/') else {
            return Err(Box::new(error_handled(
                StatusCode::BAD_REQUEST,
                "InvalidRequest",
                "expected /<bucket>/<key>",
            )));
        };
        if bucket != self.config.bucket {
            return Err(Box::new(error_handled(
                StatusCode::NOT_FOUND,
                "NoSuchBucket",
                "unknown bucket",
            )));
        }
        let decoded = percent_decode(key);
        if decoded.split('/').any(|part| part == "..") {
            return Err(Box::new(error_handled(
                StatusCode::BAD_REQUEST,
                "InvalidRequest",
                "key escapes the data root",
            )));
        }
        Ok(self.config.root.join(decoded))
    }

    async fn head_object(&self, request_path: &str) -> Handled {
        let path = match self.object_path(request_path) {
            Ok(path) => path,
            Err(handled) => return *handled,
        };
        match tokio::fs::metadata(&path).await {
            Ok(metadata) if metadata.is_file() => {
                // A HEAD transfers no body: the object size is only advertised.
                let response = Response::builder()
                    .status(StatusCode::OK)
                    .header(hyper::header::CONTENT_LENGTH, metadata.len())
                    .body(full(Bytes::new()))
                    .expect("valid response");
                Handled {
                    response,
                    body_bytes: 0,
                    content_length: metadata.len(),
                }
            }
            _ => error_handled(StatusCode::NOT_FOUND, "NoSuchKey", "no such key"),
        }
    }

    async fn get_object(&self, request_path: &str, range: Option<&str>) -> Handled {
        use tokio::io::AsyncReadExt;

        let path = match self.object_path(request_path) {
            Ok(path) => path,
            Err(handled) => return *handled,
        };
        let mut file = match tokio::fs::File::open(&path).await {
            Ok(file) => file,
            Err(_) => return error_handled(StatusCode::NOT_FOUND, "NoSuchKey", "no such key"),
        };
        let length = match file.metadata().await {
            Ok(metadata) => metadata.len(),
            Err(_) => {
                return error_handled(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "InternalError",
                    "metadata",
                )
            }
        };
        if self.config.faults.delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(
                self.config.faults.delay_ms,
            ))
            .await;
        }
        let (start, end, status) = match range.and_then(|value| parse_range(value, length)) {
            Some((start, end)) => (start, end, StatusCode::PARTIAL_CONTENT),
            None => (0, length, StatusCode::OK),
        };
        let mut body = vec![0_u8; (end - start) as usize];
        use tokio::io::AsyncSeekExt;
        if file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
            return error_handled(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", "seek");
        }
        if file.read_exact(&mut body).await.is_err() {
            return error_handled(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", "read");
        }
        if self.config.faults.bytes_per_second > 0 {
            let seconds = body.len() as f64 / self.config.faults.bytes_per_second as f64;
            tokio::time::sleep(std::time::Duration::from_secs_f64(seconds.min(60.0))).await;
        }
        let declared = body.len() as u64;
        let mut builder = Response::builder()
            .status(status)
            .header(hyper::header::CONTENT_LENGTH, declared)
            .header(hyper::header::ACCEPT_RANGES, "bytes");
        if status == StatusCode::PARTIAL_CONTENT {
            builder = builder.header(
                hyper::header::CONTENT_RANGE,
                format!("bytes {start}-{}/{length}", end.saturating_sub(1)),
            );
        }
        let response = builder
            .body(full(Bytes::from(body)))
            .expect("valid response");
        Handled {
            response,
            body_bytes: declared,
            content_length: declared,
        }
    }

    async fn list_objects(&self, request_path: &str, query: &str) -> Handled {
        let Some(bucket) = request_path.trim_start_matches('/').split('/').next() else {
            return error_handled(
                StatusCode::BAD_REQUEST,
                "InvalidRequest",
                "expected /<bucket>",
            );
        };
        if bucket != self.config.bucket {
            return error_handled(StatusCode::NOT_FOUND, "NoSuchBucket", "unknown bucket");
        }
        let params = parse_query(query);
        let prefix = params.get("prefix").cloned().unwrap_or_default();
        let mut entries = Vec::new();
        collect(&self.config.root, &self.config.root, &prefix, &mut entries).await;
        entries.sort();
        let mut body = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">"#,
        );
        body.push_str(&format!("<Name>{}</Name><Prefix>{}</Prefix><KeyCount>{}</KeyCount><IsTruncated>false</IsTruncated>", self.config.bucket, escape(&prefix), entries.len()));
        for (key, size) in entries {
            body.push_str(&format!(
                "<Contents><Key>{}</Key><Size>{size}</Size></Contents>",
                escape(&key)
            ));
        }
        body.push_str("</ListBucketResult>");
        let length = body.len() as u64;
        let response = Response::builder()
            .status(StatusCode::OK)
            .header(hyper::header::CONTENT_TYPE, "application/xml")
            .header(hyper::header::CONTENT_LENGTH, length)
            .body(full(Bytes::from(body)))
            .expect("valid response");
        Handled {
            response,
            body_bytes: length,
            content_length: length,
        }
    }
}

fn collect<'a>(
    root: &'a std::path::Path,
    dir: &'a std::path::Path,
    prefix: &'a str,
    out: &'a mut Vec<(String, u64)>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
    Box::pin(async move {
        let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path.is_dir() {
                collect(root, &path, prefix, out).await;
                continue;
            }
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            let key = relative.to_string_lossy().replace('\\', "/");
            if !key.starts_with(prefix) {
                continue;
            }
            let size = entry
                .metadata()
                .await
                .map(|metadata| metadata.len())
                .unwrap_or(0);
            out.push((key, size));
        }
    })
}

fn parse_query(query: &str) -> BTreeMap<String, String> {
    let mut params = BTreeMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        params.insert(percent_decode(key), percent_decode(value));
    }
    params
}

/// `bytes=start-end`, `bytes=start-` and suffix `bytes=-n`, clamped to the object.
fn parse_range(value: &str, length: u64) -> Option<(u64, u64)> {
    let spec = value.strip_prefix("bytes=")?;
    let (start, end) = spec.split_once('-')?;
    if start.is_empty() {
        let suffix: u64 = end.parse().ok()?;
        let start = length.saturating_sub(suffix);
        return Some((start, length));
    }
    let start: u64 = start.parse().ok()?;
    if start >= length {
        return Some((length, length));
    }
    let end = if end.is_empty() {
        length
    } else {
        let end: u64 = end.parse().ok()?;
        (end + 1).min(length)
    };
    Some((start, end.max(start)))
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn error_handled(status: StatusCode, code: &str, message: &str) -> Handled {
    let response = error_response(status, code, message);
    // An error body is still transferred bytes; nothing is advertised beyond it.
    let length = response
        .headers()
        .get(hyper::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    Handled {
        response,
        body_bytes: length,
        content_length: length,
    }
}

fn error_response(status: StatusCode, code: &str, message: &str) -> Response<ResBody> {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{code}</Code><Message>{message}</Message></Error>"
    );
    Response::builder()
        .status(status)
        .header(hyper::header::CONTENT_TYPE, "application/xml")
        .header(hyper::header::CONTENT_LENGTH, body.len())
        .body(full(Bytes::from(body)))
        .expect("valid response")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_cover_prefix_suffix_and_whole_object() {
        assert_eq!(parse_range("bytes=0-9", 100), Some((0, 10)));
        assert_eq!(parse_range("bytes=90-", 100), Some((90, 100)));
        assert_eq!(parse_range("bytes=-10", 100), Some((90, 100)));
        assert_eq!(parse_range("bytes=0-1000", 100), Some((0, 100)));
        assert_eq!(parse_range("bytes=200-300", 100), Some((100, 100)));
        assert_eq!(parse_range("items=0-9", 100), None);
    }

    #[test]
    fn percent_decoding_keeps_slashes_and_decodes_escapes() {
        assert_eq!(
            percent_decode("data/one%20file.parquet"),
            "data/one file.parquet"
        );
        assert_eq!(percent_decode("a%2Fb"), "a/b");
    }
}

#[cfg(test)]
mod serve_tests {
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;

    use super::*;

    /// A tiny HTTP/1.1 client: these tests only need request lines, a few headers and
    /// a body read to EOF.
    struct Reply {
        status: u16,
        headers: BTreeMap<String, String>,
        body: Vec<u8>,
    }

    async fn request(endpoint: &str, method: &str, path: &str, headers: &[(&str, &str)]) -> Reply {
        let address = endpoint.trim_start_matches("http://");
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut head =
            format!("{method} {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n");
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        // A client that reads to EOF; a truncated body would also end here.
        let _ = stream.read_to_end(&mut raw).await;
        let split = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|index| index + 4)
            .unwrap_or(raw.len());
        let head_text = String::from_utf8_lossy(&raw[..split]).into_owned();
        let mut lines = head_text.split("\r\n");
        let status = lines
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse().ok())
            .unwrap_or(0);
        let mut map = BTreeMap::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                map.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
            }
        }
        Reply {
            status,
            headers: map,
            body: raw[split..].to_vec(),
        }
    }

    async fn start(root: &std::path::Path, faults: ReadFaults) -> (String, Arc<Stats>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let stats = Arc::new(Stats::new());
        let config = Config {
            bucket: "goose".into(),
            root: root.to_path_buf(),
            faults,
        };
        let stats_clone = Arc::clone(&stats);
        tokio::spawn(async move { serve(config, listener, stats_clone).await });
        (format!("http://{address}"), stats)
    }

    async fn write_file(root: &std::path::Path, name: &str, bytes: &[u8]) {
        let path = root.join(name);
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(path, bytes).await.unwrap();
    }

    #[tokio::test]
    async fn serves_ranges_listing_and_stats() {
        let dir = tempfile::tempdir().unwrap();
        let payload: Vec<u8> = (0..1000_u32).map(|value| value as u8).collect();
        write_file(dir.path(), "data/one.parquet", &payload).await;
        write_file(dir.path(), "data/two.parquet", b"second").await;
        let (endpoint, stats) = start(dir.path(), ReadFaults::default()).await;

        // A suffix range comes back as 206 with the object length.
        let reply = request(
            &endpoint,
            "GET",
            "/goose/data/one.parquet",
            &[("Range", "bytes=-10")],
        )
        .await;
        assert_eq!(reply.status, 206);
        assert_eq!(reply.headers["content-range"], "bytes 990-999/1000");
        assert_eq!(reply.body.len(), 10);

        // HEAD reports the size without a body.
        let reply = request(&endpoint, "HEAD", "/goose/data/one.parquet", &[]).await;
        assert_eq!(reply.status, 200);
        assert_eq!(reply.headers["content-length"], "1000");
        assert!(reply.body.is_empty());

        // Listing carries both keys under the requested prefix.
        let reply = request(&endpoint, "GET", "/goose?list-type=2&prefix=data/", &[]).await;
        let listing = String::from_utf8_lossy(&reply.body).into_owned();
        assert!(listing.contains("<Key>data/one.parquet</Key>"), "{listing}");
        assert!(listing.contains("<Key>data/two.parquet</Key>"), "{listing}");

        // A missing key is a 404, and the stats separate the request kinds.
        let reply = request(&endpoint, "GET", "/goose/data/missing.parquet", &[]).await;
        assert_eq!(reply.status, 404);
        let snapshot = stats.snapshot();
        // One whole-object GET (the 404), one ranged GET, one HEAD, one listing.
        assert_eq!(snapshot["by_request_type"]["get"]["requests"], 1);
        assert_eq!(snapshot["by_request_type"]["range"]["requests"], 1);
        assert_eq!(snapshot["by_request_type"]["range"]["body_bytes"], 10);
        assert_eq!(
            snapshot["by_request_type"]["range"]["content_length_bytes"],
            10
        );
        assert_eq!(snapshot["by_request_type"]["head"]["requests"], 1);
        // A HEAD transfers nothing; its advertised size is recorded separately.
        assert_eq!(snapshot["by_request_type"]["head"]["body_bytes"], 0);
        assert_eq!(
            snapshot["by_request_type"]["head"]["content_length_bytes"],
            1000
        );
        assert_eq!(snapshot["by_request_type"]["list"]["requests"], 1);
        // Three requests touch data keys; the listing belongs to the bucket prefix.
        assert_eq!(snapshot["by_prefix"]["/goose/data"]["requests"], 3);
        assert_eq!(snapshot["by_prefix"]["/goose"]["requests"], 1);
    }
}
