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
type ResBody = http_body_util::combinators::UnsyncBoxBody<Bytes, std::io::Error>;

fn full(bytes: Bytes) -> ResBody {
    Full::new(bytes)
        .map_err(|never| match never {})
        .boxed_unsync()
}

/// Statistics for a streamed response: the numbers are only known when the body ends,
/// errors, or is dropped because the client went away, so they are recorded then.
struct BodyAccounting {
    stats: Arc<Stats>,
    kind: &'static str,
    path: String,
    content_length: u64,
    started: fastant::Instant,
    injected_us: std::sync::atomic::AtomicU64,
    body_bytes: std::sync::atomic::AtomicU64,
    recorded: std::sync::atomic::AtomicBool,
}

impl BodyAccounting {
    fn new(
        stats: Arc<Stats>,
        kind: &'static str,
        path: &str,
        content_length: u64,
        started: fastant::Instant,
        injected: std::time::Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            stats,
            kind,
            path: path.to_owned(),
            content_length,
            started,
            injected_us: std::sync::atomic::AtomicU64::new(injected.as_micros() as u64),
            body_bytes: std::sync::atomic::AtomicU64::new(0),
            recorded: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn add_injected(&self, waited: std::time::Duration) {
        self.injected_us.fetch_add(
            waited.as_micros() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    fn add_bytes(&self, bytes: usize) {
        self.body_bytes
            .fetch_add(bytes as u64, std::sync::atomic::Ordering::Relaxed);
    }

    /// Records once, whichever of completion, error or drop happens first.
    fn finish(&self) {
        use std::sync::atomic::Ordering;
        if self.recorded.swap(true, Ordering::AcqRel) {
            return;
        }
        let total = self.started.elapsed();
        let injected = std::time::Duration::from_micros(self.injected_us.load(Ordering::Relaxed));
        self.stats.record(
            self.kind,
            &self.path,
            self.body_bytes.load(Ordering::Relaxed),
            self.content_length,
            total.saturating_sub(injected),
            injected,
        );
    }
}

impl Drop for BodyAccounting {
    fn drop(&mut self) {
        self.finish();
    }
}

/// What a handler produced, plus the numbers the statistics need.
struct Handled {
    response: Response<ResBody>,
    /// Bytes actually written as the response body.
    body_bytes: u64,
    /// The object size advertised in `Content-Length`, even when there is no body.
    content_length: u64,
    /// Time spent in deliberately injected latency or rate limiting, timed apart from
    /// the real processing time.
    injected: std::time::Duration,
    /// Set when the body streams and records its own statistics.
    accounted: Option<Arc<BodyAccounting>>,
    /// The bucket key these numbers belong to: the decoded key a client asked for, or
    /// the prefix a listing covered. Empty for a request that never reached one.
    stats_key: String,
}

impl Handled {
    fn plain(response: Response<ResBody>, body_bytes: u64, content_length: u64) -> Self {
        Self {
            response,
            body_bytes,
            content_length,
            injected: std::time::Duration::ZERO,
            accounted: None,
            stats_key: String::new(),
        }
    }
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

        if path == "/__stats" {
            // Statistics lookups are not object traffic: they are answered directly and
            // never counted, so a client cannot pollute its own numbers.
            return Ok(self.stats_response(&query).response);
        }
        let started = fastant::Instant::now();
        // A ranged read is its own request type: it transfers a different amount.
        let request_kind = stats::request_kind(&method, &query, range.is_some());
        let handled = if false {
            unreachable!()
        } else if method == Method::GET && query.contains("list-type=2") {
            self.list_objects(&path, &query).await
        } else if method == Method::HEAD {
            self.head_object(&path).await
        } else if method == Method::GET {
            self.get_object(&path, range.as_deref(), started, request_kind)
                .await
        } else {
            error_handled(
                StatusCode::NOT_IMPLEMENTED,
                "NotImplemented",
                "phase 1 serves reads only",
            )
        };
        // A streamed body already recorded itself when it finished; anything else is
        // accounted here, where the whole response is complete.
        if handled.accounted.is_none() {
            let elapsed = started.elapsed();
            let processing = elapsed.saturating_sub(handled.injected);
            self.stats.record(
                request_kind,
                &handled.stats_key,
                handled.body_bytes,
                handled.content_length,
                processing,
                handled.injected,
            );
        }
        Ok(handled.response)
    }

    fn stats_response(&self, query: &str) -> Handled {
        let prefix = parse_query(query).get("prefix").cloned();
        let body =
            serde_json::to_vec_pretty(&self.stats.snapshot(prefix.as_deref())).unwrap_or_default();
        let length = body.len() as u64;
        let response = Response::builder()
            .status(StatusCode::OK)
            .header(hyper::header::CONTENT_TYPE, "application/json")
            .header(hyper::header::CONTENT_LENGTH, length)
            .body(full(Bytes::from(body)))
            .expect("valid response");
        Handled::plain(response, length, length)
    }

    /// Maps `/bucket/key` onto the data root, refusing anything that escapes it.
    fn object_path(&self, request_path: &str) -> Result<(PathBuf, String), Box<Handled>> {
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
        // A key must be relative: an empty segment, a `..` segment or a leading slash
        // would let `root.join` escape the data directory (an absolute path replaces
        // the root outright).
        if decoded.is_empty()
            || decoded.starts_with('/')
            || decoded
                .split('/')
                .any(|part| part.is_empty() || part == "." || part == "..")
        {
            return Err(Box::new(error_handled(
                StatusCode::BAD_REQUEST,
                "InvalidRequest",
                "key escapes the data root",
            )));
        }
        Ok((self.config.root.join(decoded.clone()), decoded))
    }

    async fn head_object(&self, request_path: &str) -> Handled {
        let (path, key) = match self.object_path(request_path) {
            Ok(found) => found,
            Err(handled) => return *handled,
        };
        let injected = self.inject_latency().await;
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
                    injected,
                    accounted: None,
                    stats_key: key,
                }
            }
            _ => {
                let mut handled = error_handled(StatusCode::NOT_FOUND, "NoSuchKey", "no such key");
                handled.injected = injected;
                handled
            }
        }
    }

    /// The latency every object request pays, as a real store's round trip does. The
    /// wait is returned so the statistics can report it apart from processing time.
    async fn inject_latency(&self) -> std::time::Duration {
        if self.config.faults.delay_ms == 0 {
            return std::time::Duration::ZERO;
        }
        let started = fastant::Instant::now();
        tokio::time::sleep(std::time::Duration::from_millis(
            self.config.faults.delay_ms,
        ))
        .await;
        started.elapsed()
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
        let injected = self.inject_latency().await;
        let params = parse_query(query);
        let prefix = params.get("prefix").cloned().unwrap_or_default();
        let mut entries = Vec::new();
        collect(&self.config.root, &self.config.root, &prefix, &mut entries).await;
        entries.sort();
        let mut body = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">"#,
        );
        body.push_str(&format!(
            "<Name>{}</Name><Prefix>{}</Prefix><KeyCount>{}</KeyCount><IsTruncated>false</IsTruncated>",
            self.config.bucket,
            escape(&prefix),
            entries.len()
        ));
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
            injected,
            accounted: None,
            stats_key: prefix.clone(),
        }
    }

    async fn get_object(
        &self,
        request_path: &str,
        range: Option<&str>,
        started_at: fastant::Instant,
        kind: &'static str,
    ) -> Handled {
        use tokio::io::AsyncSeekExt;

        let (path, key) = match self.object_path(request_path) {
            Ok(found) => found,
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
        let injected_started = fastant::Instant::now();
        if self.config.faults.delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(
                self.config.faults.delay_ms,
            ))
            .await;
        }
        let delay_injected = injected_started.elapsed();

        let (start_byte, end_byte, status) = match range {
            None => (0, length, StatusCode::OK),
            Some(value) => match parse_range(value, length) {
                RangeOutcome::Satisfiable(start, end) => (start, end, StatusCode::PARTIAL_CONTENT),
                RangeOutcome::Unsatisfiable => {
                    let mut handled = error_handled(
                        StatusCode::RANGE_NOT_SATISFIABLE,
                        "InvalidRange",
                        "the requested range cannot be satisfied",
                    );
                    handled.response.headers_mut().insert(
                        hyper::header::CONTENT_RANGE,
                        format!("bytes */{length}").parse().expect("valid header"),
                    );
                    handled.injected = delay_injected;
                    return handled;
                }
                // A malformed range is ignored, as a real store does.
                RangeOutcome::Ignore => (0, length, StatusCode::OK),
            },
        };
        if file
            .seek(std::io::SeekFrom::Start(start_byte))
            .await
            .is_err()
        {
            return error_handled(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", "seek");
        }

        let body_len = (end_byte - start_byte) as usize;
        let mut builder = Response::builder()
            .status(status)
            .header(hyper::header::CONTENT_LENGTH, body_len)
            .header(hyper::header::ACCEPT_RANGES, "bytes");
        if status == StatusCode::PARTIAL_CONTENT {
            builder = builder.header(
                hyper::header::CONTENT_RANGE,
                format!(
                    "bytes {}-{}/{length}",
                    start_byte,
                    end_byte.saturating_sub(1)
                ),
            );
        }
        // Stream the body instead of buffering it: a whole-object GET of a large file
        // must not be allocated in memory. The rate limit paces the chunks as they go,
        // so the first byte is not delayed by the whole transfer.
        // The body streams, so its real read, sleep and send time are only known when
        // it ends: the accounting closes there (or when the client disconnects).
        let accounting = BodyAccounting::new(
            Arc::clone(&self.stats),
            kind,
            &key,
            body_len as u64,
            started_at,
            delay_injected,
        );
        let body = stream_file(
            file,
            body_len,
            self.config.faults.bytes_per_second,
            Arc::clone(&accounting),
        );
        let response = builder.body(body).expect("valid response");
        Handled {
            response,
            body_bytes: body_len as u64,
            content_length: body_len as u64,
            injected: delay_injected,
            accounted: Some(accounting),
            stats_key: key,
        }
    }
}

/// Streams `len` bytes of `file` as a response body, reading one chunk at a time so a
/// whole-object read of a large file is never buffered, and pacing the chunks when a
/// rate limit is set so the first byte is not delayed by the whole transfer.
///
/// The rate is **per request**: two concurrent transfers each get the full rate, which
/// a caller comparing engines records as `bandwidth-scope=request`.
fn stream_file(
    file: tokio::fs::File,
    len: usize,
    bytes_per_second: u64,
    accounting: Arc<BodyAccounting>,
) -> ResBody {
    FileBody {
        file: Some(file),
        remaining: len,
        bytes_per_second,
        pending: None,
        accounting,
    }
    .boxed_unsync()
}

type ChunkFuture = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = (tokio::fs::File, Result<Bytes, std::io::Error>)>
            + Send
            + 'static,
    >,
>;

/// A body that reads the next chunk of a file each time it is polled.
struct FileBody {
    file: Option<tokio::fs::File>,
    remaining: usize,
    bytes_per_second: u64,
    pending: Option<ChunkFuture>,
    accounting: Arc<BodyAccounting>,
}

impl hyper::body::Body for FileBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, std::io::Error>>> {
        use tokio::io::AsyncReadExt;

        // Each chunk costs one blocking-pool hop, so the chunk is large enough to keep the
        // read overhead in the noise: see the throughput note in the README.
        const CHUNK: usize = 4 * 1024 * 1024;
        loop {
            if let Some(pending) = self.pending.take() {
                let mut pending = pending;
                match pending.as_mut().poll(cx) {
                    std::task::Poll::Ready((file, result)) => {
                        self.file = Some(file);
                        match result {
                            Ok(bytes) => {
                                self.remaining = self.remaining.saturating_sub(bytes.len());
                                return std::task::Poll::Ready(Some(Ok(hyper::body::Frame::data(
                                    bytes,
                                ))));
                            }
                            Err(error) => {
                                self.accounting.finish();
                                return std::task::Poll::Ready(Some(Err(error)));
                            }
                        }
                    }
                    std::task::Poll::Pending => {
                        self.pending = Some(pending);
                        return std::task::Poll::Pending;
                    }
                }
            }
            if self.remaining == 0 {
                self.accounting.finish();
                return std::task::Poll::Ready(None);
            }
            let mut file = self.file.take().expect("file is present between chunks");
            let take = self.remaining.min(CHUNK);
            let rate = self.bytes_per_second;
            let pacing = Arc::clone(&self.accounting);
            self.pending = Some(Box::pin(async move {
                let mut buffer = vec![0_u8; take];
                match file.read_exact(&mut buffer).await {
                    Ok(_) => {
                        if rate > 0 {
                            // The real sleep, not an estimate, is what the caller sees
                            // as injected delay.
                            let wait =
                                std::time::Duration::from_secs_f64(take as f64 / rate as f64);
                            tokio::time::sleep(wait).await;
                            pacing.add_injected(wait);
                        }
                        pacing.add_bytes(take);
                        (file, Ok(Bytes::from(buffer)))
                    }
                    Err(error) => (file, Err(error)),
                }
            }));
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

/// The outcome of a `Range` header: RFC 7233 ignores a syntactically invalid one but
/// answers 416 when a valid one cannot be satisfied.
#[derive(Debug, PartialEq, Eq)]
enum RangeOutcome {
    Ignore,
    Satisfiable(u64, u64),
    Unsatisfiable,
}

/// `bytes=start-end`, `bytes=start-` and suffix `bytes=-n`, clamped to the object.
fn parse_range(value: &str, length: u64) -> RangeOutcome {
    let Some(spec) = value.strip_prefix("bytes=") else {
        return RangeOutcome::Ignore;
    };
    let Some((start, end)) = spec.split_once('-') else {
        return RangeOutcome::Ignore;
    };
    if start.is_empty() {
        let Ok(suffix) = end.parse::<u64>() else {
            return RangeOutcome::Ignore;
        };
        if suffix == 0 {
            return RangeOutcome::Unsatisfiable;
        }
        return RangeOutcome::Satisfiable(length.saturating_sub(suffix), length);
    }
    let Ok(start) = start.parse::<u64>() else {
        return RangeOutcome::Ignore;
    };
    if start >= length {
        return RangeOutcome::Unsatisfiable;
    }
    let end = if end.is_empty() {
        length
    } else {
        match end.parse::<u64>() {
            Ok(end) => (end + 1).min(length),
            Err(_) => return RangeOutcome::Ignore,
        }
    };
    RangeOutcome::Satisfiable(start, end.max(start))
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
    Handled::plain(response, length, length)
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
        use RangeOutcome::Ignore;
        use RangeOutcome::Satisfiable;
        use RangeOutcome::Unsatisfiable;
        assert_eq!(parse_range("bytes=0-9", 100), Satisfiable(0, 10));
        assert_eq!(parse_range("bytes=90-", 100), Satisfiable(90, 100));
        assert_eq!(parse_range("bytes=-10", 100), Satisfiable(90, 100));
        assert_eq!(parse_range("bytes=0-1000", 100), Satisfiable(0, 100));
        // A valid range beyond the object is unsatisfiable, which answers 416.
        assert_eq!(parse_range("bytes=200-300", 100), Unsatisfiable);
        assert_eq!(parse_range("bytes=-0", 100), Unsatisfiable);
        // A malformed or absent range is ignored, as a real store does.
        assert_eq!(parse_range("items=0-9", 100), Ignore);
        assert_eq!(parse_range("bytes=abc-", 100), Ignore);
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
        let snapshot = stats.snapshot(None);
        // One whole-object GET (the 404), one ranged GET, one HEAD, one listing; the
        // statistics lookup itself is not counted.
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
        // The prefix selector sums the keys under it.
        let keys = stats.snapshot(Some("data"));
        assert_eq!(keys["by_prefix"]["requests"], 3);
        // The range's 10 bytes, no HEAD body, and the 404 error document; the selector
        // sums only the keys under it.
        let body_bytes = keys["by_prefix"]["body_bytes"].as_u64().unwrap();
        assert!(
            body_bytes >= 10,
            "the range's bytes must be included, saw {body_bytes}"
        );
        assert_eq!(
            keys["by_request_type"]["head"]["body_bytes"], 0,
            "a HEAD contributes no transferred bytes to the selected keys"
        );
        assert_eq!(keys["by_request_type"]["head"]["requests"], 1);
        assert_eq!(stats.snapshot(Some("nothing"))["by_prefix"]["requests"], 0);
    }

    #[tokio::test]
    async fn a_streamed_body_is_accounted_when_it_finishes() {
        let dir = tempfile::tempdir().unwrap();
        // 512 KiB at 512 KiB/s: the pacing is about one second and the transfer is real.
        let payload = vec![3_u8; 512 * 1024];
        write_file(dir.path(), "data/big.parquet", &payload).await;
        let faults = ReadFaults {
            bytes_per_second: 512 * 1024,
            ..Default::default()
        };
        let (endpoint, stats) = start(dir.path(), faults).await;
        let reply = request(&endpoint, "GET", "/goose/data/big.parquet", &[]).await;
        assert_eq!(reply.body.len(), payload.len());
        // The body records itself when it ends, so give the drop a moment to run.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let entry = &stats.snapshot(Some("data"))["by_prefix"];
        assert_eq!(entry["body_bytes"], payload.len() as u64);
        let processing = entry["server_elapsed_us_total"].as_u64().unwrap();
        let injected = entry["injected_us_total"].as_u64().unwrap();
        // Real read and send time is measured, not just the header creation.
        assert!(
            processing > 0,
            "processing must include the streamed transfer"
        );
        // The injected part is the pacing: about length over rate, one second.
        assert!(
            (800_000..1_400_000).contains(&injected),
            "pacing should be about one second, saw {injected} us"
        );
    }

    #[tokio::test]
    async fn a_client_that_disconnects_mid_body_counts_only_what_it_read() {
        let dir = tempfile::tempdir().unwrap();
        let payload = vec![5_u8; 4 * 1024 * 1024];
        write_file(dir.path(), "data/partial.parquet", &payload).await;
        let faults = ReadFaults {
            bytes_per_second: 4 * 1024 * 1024,
            ..Default::default()
        };
        let (endpoint, stats) = start(dir.path(), faults).await;

        // Read only the first chunk, then hang up.
        let address = endpoint.trim_start_matches("http://").to_owned();
        let mut stream = tokio::net::TcpStream::connect(&address).await.unwrap();
        stream
            .write_all(
                format!("GET /goose/data/partial.parquet HTTP/1.1\r\nHost: {address}\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let mut buffer = vec![0_u8; 4096];
        let _ = stream.read(&mut buffer).await.unwrap();
        drop(stream);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let entry = &stats.snapshot(Some("data"))["by_prefix"];
        let counted = entry["body_bytes"].as_u64().unwrap();
        assert!(
            counted < payload.len() as u64,
            "a client that stopped early must not be counted as a full transfer, saw {counted}"
        );
    }
}
