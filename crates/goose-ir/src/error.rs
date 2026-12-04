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

/// Compact 1-byte machine-readable error classification shared across wire RPCs,
/// HTTP status mapping and cluster retry/eviction policies.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    InvalidSql = 1,
    TableNotFound = 2,
    AmbiguousColumn = 3,
    TypeMismatch = 4,
    Overflow = 5,
    DivisionByZero = 6,
    AuthRequired = 7,
    CasConflict = 8,
    Cancelled = 9,
    MemoryLimitExceeded = 10,
    Transport = 11,
    DataCorruption = 12,
    Expired = 13,
    Internal = 14,
    AccessDenied = 15,
    QuotaExceeded = 16,
}

impl ErrorCode {
    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::InvalidSql),
            2 => Some(Self::TableNotFound),
            3 => Some(Self::AmbiguousColumn),
            4 => Some(Self::TypeMismatch),
            5 => Some(Self::Overflow),
            6 => Some(Self::DivisionByZero),
            7 => Some(Self::AuthRequired),
            8 => Some(Self::CasConflict),
            9 => Some(Self::Cancelled),
            10 => Some(Self::MemoryLimitExceeded),
            11 => Some(Self::Transport),
            12 => Some(Self::DataCorruption),
            13 => Some(Self::Expired),
            14 => Some(Self::Internal),
            15 => Some(Self::AccessDenied),
            16 => Some(Self::QuotaExceeded),
            _ => None,
        }
    }

    /// Whether a value-level evaluation failure can become NULL inside TRY.
    pub const fn is_try_recoverable(self) -> bool {
        matches!(
            self,
            Self::DivisionByZero | Self::Overflow | Self::TypeMismatch | Self::InvalidSql
        )
    }

    pub const fn http_status(self) -> u16 {
        match self {
            Self::InvalidSql
            | Self::AmbiguousColumn
            | Self::TypeMismatch
            | Self::Overflow
            | Self::DivisionByZero => 400,
            Self::AuthRequired => 401,
            Self::AccessDenied => 403,
            Self::QuotaExceeded => 429,
            Self::TableNotFound => 404,
            Self::CasConflict | Self::Cancelled => 409,
            Self::Expired => 410,
            Self::MemoryLimitExceeded => 507,
            Self::Transport | Self::DataCorruption | Self::Internal => 500,
        }
    }
}

impl ErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidSql => "invalid_sql",
            Self::TableNotFound => "table_not_found",
            Self::AmbiguousColumn => "ambiguous_column",
            Self::TypeMismatch => "type_mismatch",
            Self::Overflow => "overflow",
            Self::DivisionByZero => "division_by_zero",
            Self::AuthRequired => "auth_required",
            Self::AccessDenied => "access_denied",
            Self::QuotaExceeded => "quota_exceeded",
            Self::CasConflict => "cas_conflict",
            Self::Cancelled => "cancelled",
            Self::MemoryLimitExceeded => "memory_limit_exceeded",
            Self::Transport => "transport",
            Self::DataCorruption => "data_corruption",
            Self::Expired => "expired",
            Self::Internal => "internal",
        }
    }

    pub fn from_str_name(name: &str) -> Option<Self> {
        (1..=Self::QuotaExceeded.as_u8())
            .filter_map(Self::from_u8)
            .find(|code| code.as_str() == name)
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Zero-dependency structured IR error type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IrError {
    TypeMismatch(String),
    Overflow(String),
    DivisionByZero(String),
    ColumnNotFound(String),
    AmbiguousColumn(String),
    InvalidDecimal(String),
    InvalidPlan(String),
    InvalidSql(String),
}

impl IrError {
    pub fn type_mismatch(msg: impl Into<String>) -> Self {
        Self::TypeMismatch(msg.into())
    }

    pub fn overflow(msg: impl Into<String>) -> Self {
        Self::Overflow(msg.into())
    }

    pub fn division_by_zero(msg: impl Into<String>) -> Self {
        Self::DivisionByZero(msg.into())
    }

    pub fn column_not_found(msg: impl Into<String>) -> Self {
        Self::ColumnNotFound(msg.into())
    }

    pub fn ambiguous_column(msg: impl Into<String>) -> Self {
        Self::AmbiguousColumn(msg.into())
    }

    pub fn invalid_decimal(msg: impl Into<String>) -> Self {
        Self::InvalidDecimal(msg.into())
    }

    pub fn invalid_plan(msg: impl Into<String>) -> Self {
        Self::InvalidPlan(msg.into())
    }

    pub fn invalid_sql(msg: impl Into<String>) -> Self {
        Self::InvalidSql(msg.into())
    }

    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::TypeMismatch(_) => ErrorCode::TypeMismatch,
            Self::Overflow(_) => ErrorCode::Overflow,
            Self::DivisionByZero(_) => ErrorCode::DivisionByZero,
            Self::ColumnNotFound(_) | Self::InvalidDecimal(_) | Self::InvalidSql(_) => {
                ErrorCode::InvalidSql
            }
            Self::AmbiguousColumn(_) => ErrorCode::AmbiguousColumn,
            Self::InvalidPlan(_) => ErrorCode::Internal,
        }
    }
}

impl fmt::Display for IrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TypeMismatch(m)
            | Self::Overflow(m)
            | Self::DivisionByZero(m)
            | Self::ColumnNotFound(m)
            | Self::AmbiguousColumn(m)
            | Self::InvalidDecimal(m)
            | Self::InvalidPlan(m)
            | Self::InvalidSql(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for IrError {}

#[cfg(test)]
mod tests {
    use super::ErrorCode;
    use super::IrError;

    #[test]
    fn error_code_roundtrip_http() {
        let cases = [
            (ErrorCode::InvalidSql, 1, 400),
            (ErrorCode::TableNotFound, 2, 404),
            (ErrorCode::AmbiguousColumn, 3, 400),
            (ErrorCode::TypeMismatch, 4, 400),
            (ErrorCode::Overflow, 5, 400),
            (ErrorCode::DivisionByZero, 6, 400),
            (ErrorCode::AuthRequired, 7, 401),
            (ErrorCode::AccessDenied, 15, 403),
            (ErrorCode::QuotaExceeded, 16, 429),
            (ErrorCode::CasConflict, 8, 409),
            (ErrorCode::Cancelled, 9, 409),
            (ErrorCode::MemoryLimitExceeded, 10, 507),
            (ErrorCode::Transport, 11, 500),
            (ErrorCode::DataCorruption, 12, 500),
            (ErrorCode::Expired, 13, 410),
            (ErrorCode::Internal, 14, 500),
        ];
        for (code, raw, status) in cases {
            assert_eq!(code.as_u8(), raw);
            assert_eq!(ErrorCode::from_u8(raw), Some(code));
            assert_eq!(code.http_status(), status);
        }
        assert_eq!(ErrorCode::from_u8(0), None);
        assert_eq!(ErrorCode::from_u8(17), None);
        assert_eq!(
            IrError::ambiguous_column("x").code(),
            ErrorCode::AmbiguousColumn
        );
        assert_eq!(
            IrError::division_by_zero("x").code(),
            ErrorCode::DivisionByZero
        );
        assert_eq!(IrError::overflow("x").code(), ErrorCode::Overflow);
    }
}
