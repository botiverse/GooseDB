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
    /// Set when the handler knows a more precise request type than the method implies.
    kind_override: Option<&'static str>,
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
            kind_override: None,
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
    /// Serve at most this many bytes of an object body, then stop, so a client's length
    /// check can be exercised. 0 serves the whole object.
    pub short_read_bytes: u64,
    /// Fail an upload after this many bytes, leaving no object behind, so a client's
    /// cleanup and retry can be exercised. 0 accepts the whole body.
    pub put_fail_after_bytes: u64,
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
    /// One lock per key, held while a write decides whether it may replace the object.
    /// A conditional write compares the current state and renames inside this lock, so
    /// two requests racing for one key cannot both succeed.
    key_locks: std::sync::Mutex<BTreeMap<String, Arc<std::sync::Mutex<()>>>>,
}

pub async fn serve(
    config: Config,
    listener: TcpListener,
    stats: Arc<Stats>,
) -> std::io::Result<()> {
    let server = Arc::new(Server {
        config,
        stats,
        key_locks: std::sync::Mutex::default(),
    });
    loop {
        let (stream, _peer) = listener.accept().await?;
        let budget = server.config.faults.short_read_bytes;
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let server = Arc::clone(&server);
                async move { server.handle(request).await }
            });
            let builder = hyper::server::conn::http1::Builder::new();
            if budget > 0 {
                // Truncation has to happen at the socket: a body that stops short inside
                // hyper is converted into a connection abort before any byte is sent.
                let _ = builder
                    .serve_connection(TruncatingIo::new(stream, budget), service)
                    .await;
            } else {
                let _ = builder
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            }
        });
    }
}

/// Passes traffic through, but stops writing a response body after a fixed number of
/// bytes and reports an I/O error, so a client sees fewer bytes than the response
/// advertised. Only installed when a truncated read is asked for.
struct TruncatingIo {
    inner: tokio::net::TcpStream,
    budget: u64,
    written_body: u64,
    /// The last three bytes written, so a header boundary split across writes is found.
    tail: Vec<u8>,
    header_done: bool,
    exhausted: bool,
}

impl TruncatingIo {
    fn new(inner: tokio::net::TcpStream, budget: u64) -> Self {
        Self {
            inner,
            budget,
            written_body: 0,
            tail: Vec::new(),
            header_done: false,
            exhausted: false,
        }
    }

    /// How many bytes of `buf` belong to the body, and where the header ends.
    fn split_body(&mut self, buf: &[u8]) -> usize {
        if self.header_done {
            return 0;
        }
        let mut window = self.tail.clone();
        window.extend_from_slice(buf);
        match find_header_end(&window) {
            Some(end) => {
                self.header_done = true;
                // `end` counts from the start of the window, which began with the bytes
                // already written before this buffer.
                end.saturating_sub(self.tail.len())
            }
            None => {
                // Keep only enough to recognise a boundary split across two writes.
                let keep = window.len().saturating_sub(3);
                self.tail = window[keep..].to_vec();
                buf.len()
            }
        }
    }
}

/// The index just past a `\r\n\r\n` sequence, if the buffer holds one.
fn find_header_end(window: &[u8]) -> Option<usize> {
    window
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .map(|index| index + 4)
}

impl hyper::rt::Read for TruncatingIo {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        mut cursor: hyper::rt::ReadBufCursor<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use tokio::io::AsyncRead as _;

        let this = self.get_mut();
        // The read side is untouched: build the buffer hyper offered and hand it over.
        // SAFETY: the buffer is only exposed as uninitialised memory, and the number of
        // bytes actually filled is reported back through `advance`.
        let mut buffer = tokio::io::ReadBuf::uninit(unsafe { cursor.as_mut() });
        let before = buffer.filled().len();
        let result = std::pin::Pin::new(&mut this.inner).poll_read(context, &mut buffer);
        if result.is_ready() {
            let filled = buffer.filled().len() - before;
            unsafe { cursor.advance(filled) };
        }
        result
    }
}

impl hyper::rt::Write for TruncatingIo {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        use tokio::io::AsyncWrite as _;

        let this = self.get_mut();
        if this.exhausted {
            // The client has been served its allowed share; drop the connection.
            return std::task::Poll::Ready(Err(std::io::Error::other("injected truncation")));
        }
        let body_start = this.split_body(buf);
        let header_bytes = &buf[..body_start];
        let body_bytes = &buf[body_start..];
        let remaining = this.budget.saturating_sub(this.written_body) as usize;
        if body_bytes.len() > remaining {
            // Write the part that is still allowed, then stop on the next call.
            let allowed = remaining;
            let mut written = 0;
            if !header_bytes.is_empty() {
                match std::pin::Pin::new(&mut this.inner).poll_write(context, header_bytes) {
                    std::task::Poll::Ready(Ok(count)) => written += count,
                    other => return other,
                }
            }
            if allowed > 0 {
                match std::pin::Pin::new(&mut this.inner)
                    .poll_write(context, &body_bytes[..allowed])
                {
                    std::task::Poll::Ready(Ok(count)) => written += count,
                    other => return other,
                }
            }
            this.written_body += allowed as u64;
            this.exhausted = true;
            return std::task::Poll::Ready(Ok(written));
        }
        this.written_body += body_bytes.len() as u64;
        std::pin::Pin::new(&mut this.inner).poll_write(context, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use tokio::io::AsyncWrite as _;
        std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(context)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use tokio::io::AsyncWrite as _;
        std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(context)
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
        } else if method == Method::PUT {
            let (parts, body) = request.into_parts();
            self.put_object(&path, &parts.headers, body).await
        } else if method == Method::DELETE {
            self.delete_object(&path).await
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
                handled.kind_override.unwrap_or(request_kind),
                &handled.stats_key,
                handled.body_bytes,
                handled.content_length,
                processing,
                handled.injected,
            );
        }
        Ok(handled.response)
    }

    /// Creates or replaces an object. The body streams to a temporary file next to the
    /// target; the decision to publish it, and the rename, happen under the key's lock,
    /// so a conditional write that loses the race never becomes visible.
    async fn put_object(
        &self,
        request_path: &str,
        headers: &hyper::HeaderMap,
        body: Incoming,
    ) -> Handled {
        let (path, key) = match self.object_path(request_path) {
            Ok(found) => found,
            Err(handled) => return *handled,
        };
        let injected = self.inject_latency().await;
        let if_none_match = headers
            .get(hyper::header::IF_NONE_MATCH)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let if_match = headers
            .get(hyper::header::IF_MATCH)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let conditional = if_none_match.is_some() || if_match.is_some();

        // The temporary file lives in the target directory so the rename stays on one
        // file system and is atomic.
        let Some(parent) = path.parent() else {
            return error_handled(
                StatusCode::BAD_REQUEST,
                "InvalidRequest",
                "key has no parent directory",
            );
        };
        if let Err(error) = tokio::fs::create_dir_all(parent).await {
            return io_error_handled(&error);
        }
        let temporary = parent.join(format!(".tmp-{}", next_temporary_name()));
        let written =
            match write_body_to(body, &temporary, self.config.faults.put_fail_after_bytes).await {
                Ok(written) => written,
                Err(handled) => return *handled,
            };

        // Publish, or answer 412 without touching the object that is already there.
        let lock = self.key_lock(&key);
        let outcome = {
            let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let existing = std::fs::metadata(&path).ok().map(|meta| etag_of(&meta));
            let allowed = match (&if_none_match, &if_match) {
                // `If-None-Match: *` means "only if nothing is there".
                (Some(_), _) => existing.is_none(),
                (None, Some(expected)) => existing.as_deref() == Some(expected.as_str()),
                (None, None) => true,
            };
            if allowed {
                match std::fs::rename(&temporary, &path) {
                    Ok(()) => std::fs::metadata(&path).ok().map(|meta| etag_of(&meta)),
                    Err(error) => {
                        let _ = std::fs::remove_file(&temporary);
                        return io_error_handled(&error);
                    }
                }
            } else {
                let _ = std::fs::remove_file(&temporary);
                None
            }
        };

        let Some(etag) = outcome else {
            let response = Response::builder()
                .status(StatusCode::PRECONDITION_FAILED)
                .header(hyper::header::CONTENT_LENGTH, 0)
                .body(full(Bytes::new()))
                .expect("valid response");
            let mut handled = Handled::plain(response, 0, 0);
            // A lost race is its own request type, so the number of conflicts is visible
            // without reading through the successes.
            handled.stats_key = key;
            handled.injected = injected;
            handled.kind_override = Some("put_rejected");
            return handled;
        };

        let response = Response::builder()
            .status(StatusCode::OK)
            .header(hyper::header::ETAG, &etag)
            .header(hyper::header::CONTENT_LENGTH, 0)
            .body(full(Bytes::new()))
            .expect("valid response");
        let mut handled = Handled::plain(response, written, 0);
        handled.stats_key = key;
        handled.injected = injected;
        if conditional {
            handled.kind_override = Some("put_conditional");
        }
        handled
    }

    /// Removes an object. Deleting something that is not there succeeds, as in S3, so a
    /// caller retrying a delete does not fail on its own success.
    async fn delete_object(&self, request_path: &str) -> Handled {
        let (path, key) = match self.object_path(request_path) {
            Ok(found) => found,
            Err(handled) => return *handled,
        };
        let injected = self.inject_latency().await;
        let lock = self.key_lock(&key);
        {
            let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return io_error_handled(&error),
            }
        }
        let response = Response::builder()
            .status(StatusCode::NO_CONTENT)
            .header(hyper::header::CONTENT_LENGTH, 0)
            .body(full(Bytes::new()))
            .expect("valid response");
        let mut handled = Handled::plain(response, 0, 0);
        handled.stats_key = key;
        handled.injected = injected;
        handled
    }

    /// The lock for one key, created on first use. A poisoned lock is recovered: the
    /// critical section only renames, so nothing is left half written.
    fn key_lock(&self, key: &str) -> Arc<std::sync::Mutex<()>> {
        let mut locks = self
            .key_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(locks.entry(key.to_owned()).or_default())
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
                    .header(hyper::header::ETAG, etag_of(&metadata))
                    .body(full(Bytes::new()))
                    .expect("valid response");
                Handled {
                    response,
                    body_bytes: 0,
                    content_length: metadata.len(),
                    injected,
                    accounted: None,
                    stats_key: key,
                    kind_override: None,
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
            kind_override: None,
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
        let metadata = match file.metadata().await {
            Ok(metadata) => metadata,
            Err(_) => {
                return error_handled(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "InternalError",
                    "metadata",
                )
            }
        };
        let length = metadata.len();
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
            .header(hyper::header::ACCEPT_RANGES, "bytes")
            .header(hyper::header::ETAG, etag_of(&metadata));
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
        // A truncated read is produced at the socket (see `TruncatingIo`): the body
        // streams whole here, because hyper converts a body that stops short into an
        // aborted connection before a single byte of it is written.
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
            kind_override: None,
        }
    }
}

/// Streams a request body into `temporary`, returning the number of bytes written.
async fn write_body_to(
    mut body: Incoming,
    temporary: &std::path::Path,
    fail_after_bytes: u64,
) -> Result<u64, Box<Handled>> {
    use http_body_util::BodyExt as _;

    let mut file = match tokio::fs::File::create(temporary).await {
        Ok(file) => file,
        Err(error) => return Err(Box::new(io_error_handled(&error))),
    };
    let mut written = 0_u64;
    while let Some(frame) = body.frame().await {
        let frame = match frame {
            Ok(frame) => frame,
            Err(_) => {
                // The client went away mid-upload: keep nothing of a partial object.
                let _ = tokio::fs::remove_file(temporary).await;
                return Err(Box::new(error_handled(
                    StatusCode::BAD_REQUEST,
                    "IncompleteBody",
                    "the request body ended early",
                )));
            }
        };
        let Some(chunk) = frame.data_ref() else {
            continue;
        };
        if let Err(error) = tokio::io::AsyncWriteExt::write_all(&mut file, chunk).await {
            let _ = tokio::fs::remove_file(temporary).await;
            return Err(Box::new(io_error_handled(&error)));
        }
        written += chunk.len() as u64;
        if fail_after_bytes > 0 && written >= fail_after_bytes {
            // A storage failure part-way through: nothing of the object may remain, so
            // the client's retry starts from a known state.
            let _ = tokio::fs::remove_file(temporary).await;
            return Err(Box::new(error_handled(
                StatusCode::INTERNAL_SERVER_ERROR,
                "InjectedWriteFailure",
                "the upload was failed on purpose",
            )));
        }
    }
    if let Err(error) = file.sync_all().await {
        let _ = tokio::fs::remove_file(temporary).await;
        return Err(Box::new(io_error_handled(&error)));
    }
    Ok(written)
}

/// A name no other in-flight upload will pick.
fn next_temporary_name() -> String {
    use std::sync::atomic::AtomicU64;
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let ticket = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // Monotonic since process start, which with the counter is enough to separate
    // two uploads that begin in the same tick.
    let nanos = fastant::Instant::now().elapsed().as_nanos();
    format!("{}-{nanos}-{ticket}", std::process::id())
}

/// An opaque tag for the current state of an object. It is derived from the length and
/// modification time rather than the content, which is enough to tell a client whether
/// the object changed since it looked, and costs no read of a large object.
fn etag_of(metadata: &std::fs::Metadata) -> String {
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|since| since.as_nanos())
        .unwrap_or_default();
    format!("\"{:x}-{modified:x}\"", metadata.len())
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

/// Reports a file-system failure the way a storage service would.
fn io_error_handled(error: &std::io::Error) -> Handled {
    let status = match error.kind() {
        std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
        std::io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let message = error.to_string();
    error_handled(status, "IoError", &message)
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

    async fn request_with_body(
        endpoint: &str,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Reply {
        let address = endpoint.trim_start_matches("http://");
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\nContent-Length: {}\r\n",
            body.len()
        );
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
        let mut raw = Vec::new();
        let _ = stream.read_to_end(&mut raw).await;
        let split = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|index| index + 4)
            .unwrap_or(raw.len());
        let head_text = String::from_utf8_lossy(&raw[..split]).into_owned();
        let status = head_text
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse().ok())
            .unwrap();
        let mut parsed = BTreeMap::new();
        for line in head_text.lines().skip(1) {
            if let Some((name, value)) = line.split_once(':') {
                parsed.insert(name.trim().to_lowercase(), value.trim().to_owned());
            }
        }
        Reply {
            status,
            headers: parsed,
            body: raw[split..].to_vec(),
        }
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
    async fn writes_read_back_and_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let (endpoint, stats) = start(dir.path(), ReadFaults::default()).await;

        let reply = request_with_body(
            &endpoint,
            "PUT",
            "/goose/runs/one/data.parquet",
            &[],
            b"payload",
        )
        .await;
        assert_eq!(reply.status, 200);
        assert!(reply.headers.contains_key("etag"));

        let read = request(&endpoint, "GET", "/goose/runs/one/data.parquet", &[]).await;
        assert_eq!(read.status, 200);
        assert_eq!(read.body, b"payload");
        assert!(
            !dir.path()
                .join("runs/one")
                .join(".tmp-placeholder")
                .exists(),
            "no temporary file is left behind"
        );
        let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("runs/one"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(leftovers.len(), 1, "only the object remains: {leftovers:?}");

        let deleted = request(&endpoint, "DELETE", "/goose/runs/one/data.parquet", &[]).await;
        assert_eq!(deleted.status, 204);
        let gone = request(&endpoint, "GET", "/goose/runs/one/data.parquet", &[]).await;
        assert_eq!(gone.status, 404);
        // Deleting what is not there still succeeds, so a retry is not an error.
        let again = request(&endpoint, "DELETE", "/goose/runs/one/data.parquet", &[]).await;
        assert_eq!(again.status, 204);

        let totals = &stats.snapshot(Some("runs/one"))["by_request_type"];
        assert_eq!(totals["put"]["requests"], 1);
        assert_eq!(totals["delete"]["requests"], 2);
    }

    #[tokio::test]
    async fn a_conditional_write_answers_412_when_the_object_changed() {
        let dir = tempfile::tempdir().unwrap();
        let (endpoint, stats) = start(dir.path(), ReadFaults::default()).await;

        // `If-None-Match: *` creates only when nothing is there.
        let created = request_with_body(
            &endpoint,
            "PUT",
            "/goose/table/metadata.json",
            &[("If-None-Match", "*")],
            b"first",
        )
        .await;
        assert_eq!(created.status, 200);
        let etag = created.headers["etag"].clone();
        let duplicate = request_with_body(
            &endpoint,
            "PUT",
            "/goose/table/metadata.json",
            &[("If-None-Match", "*")],
            b"second",
        )
        .await;
        assert_eq!(duplicate.status, 412);
        let read = request(&endpoint, "GET", "/goose/table/metadata.json", &[]).await;
        assert_eq!(
            read.body, b"first",
            "the loser must not overwrite the winner"
        );

        // `If-Match` replaces only when the caller saw the current state.
        let stale = request_with_body(
            &endpoint,
            "PUT",
            "/goose/table/metadata.json",
            &[("If-Match", "\"stale-tag\"")],
            b"third",
        )
        .await;
        assert_eq!(stale.status, 412);
        let replacing = request_with_body(
            &endpoint,
            "PUT",
            "/goose/table/metadata.json",
            &[("If-Match", &etag)],
            b"fourth",
        )
        .await;
        assert_eq!(replacing.status, 200);
        let read = request(&endpoint, "GET", "/goose/table/metadata.json", &[]).await;
        assert_eq!(read.body, b"fourth");

        let totals = &stats.snapshot(Some("table/metadata.json"))["by_request_type"];
        assert_eq!(totals["put_conditional"]["requests"], 2);
        assert_eq!(totals["put_rejected"]["requests"], 2);
    }

    #[tokio::test]
    async fn concurrent_conditional_writes_have_one_winner() {
        let dir = tempfile::tempdir().unwrap();
        let (endpoint, stats) = start(dir.path(), ReadFaults::default()).await;

        // Both requests want to create the same key with `If-None-Match: *`; exactly one
        // may win, whichever order they run in.
        let first = request_with_body(
            &endpoint,
            "PUT",
            "/goose/race/metadata.json",
            &[("If-None-Match", "*")],
            b"one",
        );
        let second = request_with_body(
            &endpoint,
            "PUT",
            "/goose/race/metadata.json",
            &[("If-None-Match", "*")],
            b"two",
        );
        let (first, second) = tokio::join!(first, second);
        let statuses = [first.status, second.status];
        assert!(
            statuses.contains(&200),
            "one write must succeed, saw {statuses:?}"
        );
        assert_eq!(
            statuses.iter().filter(|status| **status == 412).count(),
            1,
            "and exactly one must lose, saw {statuses:?}"
        );
        let stored = std::fs::read(dir.path().join("race/metadata.json")).unwrap();
        let winner = if first.status == 200 {
            b"one".to_vec()
        } else {
            b"two".to_vec()
        };
        assert_eq!(stored, winner, "the object holds the winner's bytes");
        let totals = &stats.snapshot(Some("race/metadata.json"))["by_request_type"];
        assert_eq!(totals["put_conditional"]["requests"], 1);
        assert_eq!(totals["put_rejected"]["requests"], 1);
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
    async fn a_failed_upload_leaves_no_object_behind() {
        let dir = tempfile::tempdir().unwrap();
        let faults = ReadFaults {
            put_fail_after_bytes: 8,
            ..Default::default()
        };
        let (endpoint, _stats) = start(dir.path(), faults).await;

        let reply = request_with_body(
            &endpoint,
            "PUT",
            "/goose/runs/failed/data.parquet",
            &[],
            b"0123456789abcdef",
        )
        .await;
        assert_eq!(reply.status, 500);
        assert!(
            std::fs::metadata(dir.path().join("runs/failed/data.parquet")).is_err(),
            "a failed upload must not publish an object"
        );
        let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("runs/failed"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(
            leftovers.is_empty(),
            "and must not leave its temporary file: {leftovers:?}"
        );
    }

    #[tokio::test]
    async fn a_truncated_read_stops_short_of_the_advertised_length() {
        let dir = tempfile::tempdir().unwrap();
        let payload: Vec<u8> = (0..4096_u32).map(|value| value as u8).collect();
        write_file(dir.path(), "data/big.parquet", &payload).await;
        let faults = ReadFaults {
            short_read_bytes: 100,
            ..Default::default()
        };
        let (endpoint, _stats) = start(dir.path(), faults).await;

        let reply = request(&endpoint, "GET", "/goose/data/big.parquet", &[]).await;
        let advertised = reply
            .headers
            .get("content-length")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap();
        assert_eq!(advertised, payload.len(), "the length is the whole object");
        assert_eq!(
            reply.body.len(),
            100,
            "but the body stops where it was told to"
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
