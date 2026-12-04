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
use goose_ir::ErrorCode;
use goose_ir::IrError;
use goose_vector::IoError;
use goose_vector::VectorError;

use crate::error::ExecError;

pub mod cluster;
pub mod protocol;
mod result_stream;
mod retained;
pub(crate) mod slots;
pub use slots::worker_capacity;
pub use slots::SlotAction;
mod stage_sessions;
pub mod transport;

pub use cluster::Coordinator;
pub use cluster::WorkerNode;

mod inbox;
mod packed;
pub(crate) mod shuffle;

/// Typed error for distributed stage execution and wire RPCs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DistributedError {
    pub code: ErrorCode,
    pub message: String,
}

impl DistributedError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn transport(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Transport, message)
    }

    pub fn memory_limit(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::MemoryLimitExceeded, message)
    }

    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Cancelled, message)
    }

    pub fn data_corruption(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::DataCorruption, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }

    pub fn from_exec(err: Exn<ExecError>) -> Exn<Self> {
        let code = err.code;
        let message = err.message.clone();
        err.raise(Self::new(code, message))
    }

    pub fn from_io(err: Exn<IoError>) -> Exn<Self> {
        let code = err.code;
        let message = err.message.clone();
        err.raise(Self::new(code, message))
    }

    pub fn from_vector(err: Exn<VectorError>) -> Exn<Self> {
        let code = err.code;
        let message = err.message.clone();
        err.raise(Self::new(code, message))
    }

    pub fn from_exec_value(err: &ExecError) -> Self {
        Self::new(err.code, err.message.clone())
    }

    pub fn from_io_value(err: &IoError) -> Self {
        Self::new(err.code, err.message.clone())
    }

    pub fn from_vector_value(err: &VectorError) -> Self {
        Self::new(err.code, err.message.clone())
    }
}

impl From<IrError> for DistributedError {
    fn from(err: IrError) -> Self {
        Self::new(err.code(), err.to_string())
    }
}

impl fmt::Display for DistributedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DistributedError {}

#[cfg(test)]
mod tests {
    use exn::Exn;
    use goose_vector::IoError;

    use super::protocol::WireMessage;
    use super::*;

    #[test]
    fn corrupt_parquet_eof_is_data_corruption_not_transport() {
        let io_err = Exn::new(IoError::data_corruption(
            "Parquet error: EOF: Unexpected EOF while reading page",
        ));
        let err = DistributedError::from_io(io_err);
        assert_eq!(err.code, ErrorCode::DataCorruption);
        let wire = WireMessage::error(err.code, err.message.clone());
        let decoded = WireMessage::decode(&wire.encode()).unwrap();
        match decoded {
            WireMessage::Error { code, message } => {
                assert_eq!(code, ErrorCode::DataCorruption);
                assert_eq!(message, err.message);
            }
            other => panic!("unexpected decoded message: {other:?}"),
        }
    }
}
