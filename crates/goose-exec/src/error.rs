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
use goose_function::FunctionError;
use goose_ir::ErrorCode;
use goose_ir::IrError;
use goose_vector::IoError;
use goose_vector::VectorError;

use crate::distributed::DistributedError;

/// Structured query execution and physical-planning error carrying a typed `ErrorCode`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecError {
    pub code: ErrorCode,
    pub message: String,
}

impl ExecError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn invalid_sql(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidSql, message)
    }

    pub fn table_not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::TableNotFound, message)
    }

    pub fn type_mismatch(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::TypeMismatch, message)
    }

    pub fn overflow(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Overflow, message)
    }

    pub fn division_by_zero(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::DivisionByZero, message)
    }

    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Cancelled, message)
    }

    pub fn memory_limit_exceeded(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::MemoryLimitExceeded, message)
    }

    pub fn transport(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Transport, message)
    }

    pub fn data_corruption(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::DataCorruption, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }

    pub fn from_vector(err: Exn<VectorError>) -> Exn<Self> {
        let code = err.code;
        let message = err.message.clone();
        err.raise(Self::new(code, message))
    }

    pub fn from_function(err: Exn<FunctionError>) -> Exn<Self> {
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
}

impl From<IrError> for ExecError {
    fn from(err: IrError) -> Self {
        Self::new(err.code(), err.to_string())
    }
}

impl From<DistributedError> for ExecError {
    fn from(err: DistributedError) -> Self {
        Self::new(err.code, err.message)
    }
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ExecError {}
