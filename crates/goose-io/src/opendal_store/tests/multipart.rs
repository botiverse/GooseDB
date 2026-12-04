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

use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::net::TcpListener;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use goose_vector::QueryDeadline;
use goose_vector::ShuffleSegmentId;
use goose_vector::ShuffleStore;
use tokio::time::Instant;

use crate::shuffle_store::OpenDalShuffleStore;

fn interrupt_upload(stall_part: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let credentials =
        super::fixture_s3(format!("http://{}", listener.local_addr().unwrap())).credentials;
    let cancel = Arc::new(AtomicBool::new(false));
    let store = OpenDalShuffleStore::open("s3://fixture-bucket/shuffle", credentials)
        .unwrap()
        .with_cancellation(Some(cancel.clone()));
    listener.set_nonblocking(true).unwrap();
    let peer = std::thread::spawn(move || {
        let start = Instant::now();
        let mut stalled = None;
        let mut abort_start = None;
        loop {
            let (mut s, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        && start.elapsed() < Duration::from_secs(8) =>
                {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(e) => panic!("missing multipart request: {e}"),
            };
            s.set_nonblocking(false).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut r = BufReader::new(&mut s);
            let headers = super::read_headers(&mut r);
            let line = headers.lines().next().unwrap();
            let len = headers
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|s| s.trim().parse::<u64>().ok())
                })
                .unwrap_or(0);
            std::io::copy(&mut r.take(len), &mut std::io::sink()).unwrap();
            let (status, extras, body) = if line.starts_with("DELETE ") {
                assert!(stalled.is_some() && line.contains("uploadId=fixture"));
                if let Some(t) = abort_start {
                    assert!(Instant::now().duration_since(t) >= Duration::from_millis(950));
                    write!(
                        s,
                        "HTTP/1.1 204 No Content\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                    )
                    .unwrap();
                    break;
                }
                abort_start = Some(Instant::now());
                (
                    "503 Service Unavailable",
                    "Retry-After: 1\r\n",
                    "<Error><Code>SlowDown</Code></Error>",
                )
            } else if line.starts_with("POST ") && line.contains("?uploads") {
                ("200 OK","","<InitiateMultipartUploadResult><UploadId>fixture</UploadId></InitiateMultipartUploadResult>")
            } else if line.starts_with("PUT ") && !stall_part {
                ("200 OK", "ETag: \"fixture\"\r\n", "")
            } else {
                assert!(
                    stalled.is_none() && line.contains("uploadId=fixture"),
                    "{line}"
                );
                if stall_part {
                    assert!(line.starts_with("PUT "));
                    cancel.store(true, Ordering::Release);
                } else {
                    assert!(line.starts_with("POST "));
                    write!(
                        s,
                        "HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n<"
                    )
                    .unwrap();
                }
                stalled = Some(s);
                continue;
            };
            write!(s,"HTTP/1.1 {status}\r\n{extras}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        }
    });
    let _deadline = QueryDeadline::after_ms(Some(if stall_part { 4000 } else { 800 })).enter();
    let id = ShuffleSegmentId {
        job: 1,
        attempt: 2,
        fragment: 0,
    };
    let mut writer = store.segment_writer(id).unwrap();
    let result = (|| {
        for _ in 0..3 {
            writer.append(vec![1; 5 << 20])?;
        }
        writer.finish()
    })();
    assert_eq!(result.unwrap_err().code, goose_ir::ErrorCode::Cancelled);
    drop(writer);
    peer.join().unwrap();
}

#[test]
fn cancellation_during_upload_part_retries_abort_after_server_cooldown() {
    interrupt_upload(true);
}

#[test]
fn deadline_during_multipart_completion_body_still_aborts_upload() {
    interrupt_upload(false);
}
