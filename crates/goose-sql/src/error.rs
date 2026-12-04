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

/// Structured SQL parsing and binding error carrying a typed `ErrorCode`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlError {
    pub code: ErrorCode,
    pub message: String,
    /// Byte range in the original UTF-8 SQL, when available.
    pub span: Option<crate::SourceSpan>,
}

impl SqlError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            span: None,
        }
    }

    pub fn at(mut self, sql: &str, span: crate::SourceSpan) -> Self {
        if self.span.is_none() {
            if let Some((line, column)) = span.line_column(sql) {
                self.message
                    .push_str(&format!(" at line {line}, column {column}"));
                self.span = Some(span);
            }
        }
        self
    }

    pub fn invalid_sql(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidSql, message)
    }

    pub fn table_not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::TableNotFound, message)
    }

    pub fn ambiguous_column(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::AmbiguousColumn, message)
    }

    pub fn type_mismatch(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::TypeMismatch, message)
    }

    pub fn overflow(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Overflow, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }

    pub fn from_function(err: Exn<FunctionError>) -> Exn<Self> {
        let code = err.code;
        let message = err.message.clone();
        err.raise(Self::new(code, message))
    }
}

impl From<IrError> for SqlError {
    fn from(err: IrError) -> Self {
        Self::new(err.code(), err.to_string())
    }
}

impl fmt::Display for SqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SqlError {}
