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

use std::time::Duration;

use goose_io::http_client as io_http;
pub use goose_io::http_client::HttpResponse;

use crate::ControlError;

pub async fn http_request(
    method: &str,
    url: &str,
    body: Option<&[u8]>,
    headers: &[(&str, &str)],
) -> exn::Result<HttpResponse, ControlError> {
    io_http::http_request(method, url, body, headers)
        .await
        .map_err(ControlError::from_io)
}

pub async fn http_request_with_timeout(
    method: &str,
    url: &str,
    body: Option<&[u8]>,
    headers: &[(&str, &str)],
    timeout: Option<Duration>,
) -> exn::Result<HttpResponse, ControlError> {
    io_http::http_request_with_timeout(method, url, body, headers, timeout)
        .await
        .map_err(ControlError::from_io)
}

pub async fn http_post_json<T: serde::Serialize>(
    url: &str,
    payload: &T,
) -> exn::Result<HttpResponse, ControlError> {
    io_http::http_post_json(url, payload)
        .await
        .map_err(ControlError::from_io)
}
