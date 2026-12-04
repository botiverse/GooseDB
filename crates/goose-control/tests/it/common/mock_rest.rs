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

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

pub struct MockIcebergRestServer {
    pub addr: SocketAddr,
    task: JoinHandle<()>,
}

impl MockIcebergRestServer {
    pub async fn start(
        reply: impl Fn(SocketAddr, &str, &str, &str) -> (u16, String) + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let reply = Arc::new(reply);
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let reply = Arc::clone(&reply);
                tokio::spawn(async move {
                    let mut socket = BufReader::new(socket);
                    let mut request = String::new();
                    loop {
                        let start = request.len();
                        if socket.read_line(&mut request).await.unwrap_or(0) == 0 {
                            return;
                        }
                        if &request[start..] == "\r\n" {
                            break;
                        }
                    }
                    let mut line = request
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .split_whitespace();
                    let method = line.next().unwrap_or_default();
                    let path = line.next().unwrap_or("/");
                    let (status, body) = reply(addr, method, path, &request);
                    let response = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.get_mut().write_all(response.as_bytes()).await;
                });
            }
        });
        Self { addr, task }
    }
}

impl Drop for MockIcebergRestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}
