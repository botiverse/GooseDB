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

use std::fmt;

use exn::Exn;
use goose_control::ControlError;
use goose_exec::DistributedError;
use goose_io::IoError;
use goose_ir::ErrorCode;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliError {
    pub code: ErrorCode,
    pub message: String,
    interrupted: bool,
    output_kind: Option<std::io::ErrorKind>,
}

impl CliError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            interrupted: false,
            output_kind: None,
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }

    pub fn invalid_arg(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidSql, message)
    }

    pub fn auth_required(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::AuthRequired, message)
    }

    pub fn transport(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Transport, message)
    }

    pub fn interrupted() -> Self {
        Self {
            interrupted: true,
            ..Self::new(ErrorCode::Cancelled, "Interrupted")
        }
    }

    pub fn is_interrupted(&self) -> bool {
        self.interrupted
    }

    pub fn from_output(error: std::io::Error) -> Self {
        Self {
            output_kind: Some(error.kind()),
            ..Self::transport(format!("Could not write output: {error}"))
        }
    }

    pub fn is_broken_pipe(&self) -> bool {
        self.output_kind == Some(std::io::ErrorKind::BrokenPipe)
    }

    pub fn is_output_error(&self) -> bool {
        self.output_kind.is_some()
    }

    pub fn from_dataframe(err: Exn<goose_dataframe::DataFrameError>) -> Exn<Self> {
        let code = err.code;
        let message = err.message.clone();
        err.raise(Self::new(code, message))
    }

    pub fn from_control(err: Exn<ControlError>) -> Exn<Self> {
        let code = err.code;
        let message = err.message.clone();
        err.raise(Self::new(code, message))
    }

    pub fn from_io(err: Exn<IoError>) -> Exn<Self> {
        let code = err.code;
        let message = err.message.clone();
        err.raise(Self::new(code, message))
    }

    pub fn from_distributed(err: Exn<DistributedError>) -> Exn<Self> {
        let code = err.code;
        let message = err.message.clone();
        err.raise(Self::new(code, message))
    }

    pub fn from_code_or_status(
        error_code: Option<&str>,
        status: u16,
        message: impl Into<String>,
    ) -> Self {
        match error_code.and_then(ErrorCode::from_str_name) {
            Some(code) => Self::new(code, message),
            None => Self::from_http_status(status, message),
        }
    }

    pub fn from_http_status(status: u16, message: impl Into<String>) -> Self {
        let code = match status {
            400 => ErrorCode::InvalidSql,
            401 => ErrorCode::AuthRequired,
            403 => ErrorCode::AccessDenied,
            404 => ErrorCode::TableNotFound,
            409 => ErrorCode::CasConflict,
            410 => ErrorCode::Expired,
            500 => ErrorCode::Internal,
            507 => ErrorCode::MemoryLimitExceeded,
            _ => ErrorCode::Transport,
        };
        Self::new(code, message)
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_http_codes_override_proxy_status_fallback() {
        assert_eq!(
            CliError::from_code_or_status(Some("table_not_found"), 400, "missing").code,
            ErrorCode::TableNotFound
        );
        assert_eq!(
            CliError::from_code_or_status(Some("new_code"), 403, "denied").code,
            ErrorCode::AccessDenied
        );
        assert_eq!(
            CliError::from_code_or_status(None, 502, "upstream").code,
            ErrorCode::Transport
        );
    }
}
