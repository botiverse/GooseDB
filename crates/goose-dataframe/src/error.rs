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
use goose_exec::DistributedError;
use goose_exec::ExecError;
use goose_function::FunctionError;
use goose_io::IoError;
use goose_ir::ErrorCode;
use goose_ir::IrError;
use goose_sql::SqlError;
use goose_vector::VectorError;

/// Structured DataFrame / SessionContext error carrying a typed `ErrorCode`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataFrameError {
    pub code: ErrorCode,
    pub message: String,
    pub sql_error: Option<Box<SqlError>>,
}

macro_rules! from_crate_error {
    ($fn_name:ident, $err_ty:ty) => {
        pub fn $fn_name(err: Exn<$err_ty>) -> Exn<Self> {
            let code = err.code;
            let message = err.message.clone();
            err.raise(Self::new(code, message))
        }
    };
}

impl DataFrameError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            sql_error: None,
        }
    }

    pub fn access_denied(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::AccessDenied, message)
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

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }

    pub fn from_sql(err: Exn<SqlError>) -> Exn<Self> {
        let sql = (*err).clone();
        err.raise(Self {
            code: sql.code,
            message: sql.to_string(),
            sql_error: Some(Box::new(sql)),
        })
    }

    pub(crate) fn remap_sql(
        err: Exn<Self>,
        source: &str,
        map: impl Fn(goose_ir::SourceSpan) -> goose_ir::SourceSpan,
    ) -> Exn<Self> {
        let Some(sql) = err.sql_error.as_deref().filter(|e| e.span.is_some()) else {
            return err;
        };
        let sql = sql.clone().remap(source, map);
        err.raise(Self {
            code: sql.code,
            message: sql.to_string(),
            sql_error: Some(Box::new(sql)),
        })
    }
    from_crate_error!(from_io, IoError);
    from_crate_error!(from_exec, ExecError);
    from_crate_error!(from_distributed, DistributedError);
    from_crate_error!(from_vector, VectorError);
    from_crate_error!(from_function, FunctionError);
}

impl From<IrError> for DataFrameError {
    fn from(err: IrError) -> Self {
        Self::new(err.code(), err.to_string())
    }
}

impl fmt::Display for DataFrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DataFrameError {}
