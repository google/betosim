// Copyright 2022 The Android Open Source Project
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

use std::{
    fmt,
    io::{self, ErrorKind, Write},
};

use netsim_rest_api::{ErrorResponse, ErrorStatus, RestError, RpcStatus};

const HTTP_BAD_REQUEST: u16 = 400;
const HTTP_UNAUTHORIZED: u16 = 401;
const HTTP_FORBIDDEN: u16 = 403;
const HTTP_NOT_FOUND: u16 = 404;
const HTTP_CONFLICT: u16 = 409;
const HTTP_TOO_MANY_REQUESTS: u16 = 429;
const HTTP_INTERNAL_SERVER_ERROR: u16 = 500;
const HTTP_NOT_IMPLEMENTED: u16 = 501;
const HTTP_SERVICE_UNAVAILABLE: u16 = 503;
const HTTP_GATEWAY_TIMEOUT: u16 = 504;

const FALLBACK_ERROR_JSON: &str =
    r#"{"error":{"code":500,"message":"Internal error","status":"INTERNAL"}}"#;

#[derive(Debug)]
pub enum Error {
    Status { code: u16, status: RpcStatus, message: String },
    HttpStatus { code: u16, message: String },
    Rest(RestError),
    Grpc(grpcio::Error),
    Io(io::Error),
    Hex(hex::FromHexError),
    Json(serde_json::Error),
    BrokenPipe,
    Message(String),
}

impl Error {
    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self::Status {
            code: HTTP_BAD_REQUEST,
            status: RpcStatus::InvalidArgument,
            message: message.into(),
        }
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::Status { code: HTTP_NOT_FOUND, status: RpcStatus::NotFound, message: message.into() }
    }

    pub fn unimplemented(message: impl Into<String>) -> Self {
        Self::Status {
            code: HTTP_NOT_IMPLEMENTED,
            status: RpcStatus::Unimplemented,
            message: message.into(),
        }
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::Status {
            code: HTTP_SERVICE_UNAVAILABLE,
            status: RpcStatus::Unavailable,
            message: message.into(),
        }
    }

    pub fn deadline_exceeded(message: impl Into<String>) -> Self {
        Self::Status {
            code: HTTP_GATEWAY_TIMEOUT,
            status: RpcStatus::DeadlineExceeded,
            message: message.into(),
        }
    }

    pub fn http_status(code: u16, message: impl Into<String>) -> Self {
        Self::HttpStatus { code, message: message.into() }
    }

    pub fn to_error_response(&self) -> ErrorResponse {
        let (code, status, message) = match self {
            Self::Status { code, status, message } => (*code, *status, message.clone()),
            Self::HttpStatus { code, message } => (*code, RpcStatus::from(*code), message.clone()),
            Self::Rest(err) => rest_error_parts(err),
            Self::Grpc(err) => grpc_error_parts(err),
            Self::Io(err) if is_timeout_io_error(err) => {
                (HTTP_GATEWAY_TIMEOUT, RpcStatus::DeadlineExceeded, self.to_string())
            }
            Self::Io(_) | Self::Hex(_) | Self::Json(_) | Self::BrokenPipe | Self::Message(_) => {
                (HTTP_INTERNAL_SERVER_ERROR, RpcStatus::Internal, self.to_string())
            }
        };
        ErrorResponse { error: ErrorStatus { code: i64::from(code), message, status } }
    }

    pub fn write_json(&self, err_out: &mut impl Write) {
        let json = serde_json::to_string(&self.to_error_response())
            .unwrap_or_else(|_| FALLBACK_ERROR_JSON.to_string());
        let _ = writeln!(err_out, "{json}");
        let _ = err_out.flush();
    }
}

fn is_timeout_io_error(err: &io::Error) -> bool {
    matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
}

fn rest_error_parts(err: &RestError) -> (u16, RpcStatus, String) {
    match err {
        RestError::Status { status, message } => {
            let msg = if message.is_empty() { status.to_string() } else { message.clone() };
            (status.as_u16(), RpcStatus::from(*status), msg)
        }
        RestError::Connect(_, io_err) if is_timeout_io_error(io_err) => {
            (HTTP_GATEWAY_TIMEOUT, RpcStatus::DeadlineExceeded, err.to_string())
        }
        RestError::Connect(_, _) => {
            (HTTP_SERVICE_UNAVAILABLE, RpcStatus::Unavailable, err.to_string())
        }
        RestError::Timeout(_) => {
            (HTTP_GATEWAY_TIMEOUT, RpcStatus::DeadlineExceeded, err.to_string())
        }
        RestError::Io(io_err) if is_timeout_io_error(io_err) => {
            (HTTP_GATEWAY_TIMEOUT, RpcStatus::DeadlineExceeded, err.to_string())
        }
        RestError::Io(_) | RestError::Json(_) | RestError::InvalidResponse(_) => {
            (HTTP_INTERNAL_SERVER_ERROR, RpcStatus::Internal, err.to_string())
        }
    }
}

fn grpc_error_parts(err: &grpcio::Error) -> (u16, RpcStatus, String) {
    match err {
        grpcio::Error::RpcFailure(status) | grpcio::Error::RpcFinished(Some(status)) => {
            let (code, rpc_status) = match status.code() {
                grpcio::RpcStatusCode::INVALID_ARGUMENT => {
                    (HTTP_BAD_REQUEST, RpcStatus::InvalidArgument)
                }
                grpcio::RpcStatusCode::FAILED_PRECONDITION => {
                    (HTTP_BAD_REQUEST, RpcStatus::FailedPrecondition)
                }
                grpcio::RpcStatusCode::OUT_OF_RANGE => (HTTP_BAD_REQUEST, RpcStatus::OutOfRange),
                grpcio::RpcStatusCode::UNAUTHENTICATED => {
                    (HTTP_UNAUTHORIZED, RpcStatus::Unauthenticated)
                }
                grpcio::RpcStatusCode::PERMISSION_DENIED => {
                    (HTTP_FORBIDDEN, RpcStatus::PermissionDenied)
                }
                grpcio::RpcStatusCode::NOT_FOUND => (HTTP_NOT_FOUND, RpcStatus::NotFound),
                grpcio::RpcStatusCode::ALREADY_EXISTS => (HTTP_CONFLICT, RpcStatus::AlreadyExists),
                grpcio::RpcStatusCode::RESOURCE_EXHAUSTED => {
                    (HTTP_TOO_MANY_REQUESTS, RpcStatus::ResourceExhausted)
                }
                grpcio::RpcStatusCode::UNIMPLEMENTED => {
                    (HTTP_NOT_IMPLEMENTED, RpcStatus::Unimplemented)
                }
                grpcio::RpcStatusCode::UNAVAILABLE => {
                    (HTTP_SERVICE_UNAVAILABLE, RpcStatus::Unavailable)
                }
                grpcio::RpcStatusCode::DEADLINE_EXCEEDED => {
                    (HTTP_GATEWAY_TIMEOUT, RpcStatus::DeadlineExceeded)
                }
                _ => (HTTP_INTERNAL_SERVER_ERROR, RpcStatus::Internal),
            };
            let msg = if status.message().is_empty() {
                err.to_string()
            } else {
                status.message().to_string()
            };
            (code, rpc_status, msg)
        }
        grpcio::Error::RemoteStopped
        | grpcio::Error::QueueShutdown
        | grpcio::Error::RpcFinished(None) => {
            (HTTP_SERVICE_UNAVAILABLE, RpcStatus::Unavailable, err.to_string())
        }
        _ => (HTTP_INTERNAL_SERVER_ERROR, RpcStatus::Internal, err.to_string()),
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Status { message, .. } | Error::Message(message) => write!(f, "{message}"),
            Error::HttpStatus { code, message } => write!(f, "HTTP Error {code}: {message}"),
            Error::Rest(e) => write!(f, "{e}"),
            Error::Grpc(e) => write!(f, "gRPC error: {e}"),
            Error::Io(e) => write!(f, "IO error: {e}"),
            Error::Hex(e) => write!(f, "Hex parsing error: {e}"),
            Error::Json(e) => write!(f, "{e}"),
            Error::BrokenPipe => write!(f, "Broken pipe"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Rest(e) => Some(e),
            Error::Grpc(e) => Some(e),
            Error::Io(e) => Some(e),
            Error::Hex(e) => Some(e),
            Error::Json(e) => Some(e),
            Error::Status { .. }
            | Error::HttpStatus { .. }
            | Error::BrokenPipe
            | Error::Message(_) => None,
        }
    }
}

impl From<grpcio::Error> for Error {
    fn from(err: grpcio::Error) -> Self {
        Error::Grpc(err)
    }
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Error::Io(err)
    }
}

impl From<hex::FromHexError> for Error {
    fn from(err: hex::FromHexError) -> Self {
        Error::Hex(err)
    }
}

impl From<&str> for Error {
    fn from(s: &str) -> Self {
        Error::Message(s.to_string())
    }
}

impl From<serde_json::Error> for Error {
    fn from(err: serde_json::Error) -> Self {
        Error::Json(err)
    }
}

impl From<String> for Error {
    fn from(s: String) -> Self {
        Error::Message(s)
    }
}

impl From<RestError> for Error {
    fn from(err: RestError) -> Self {
        Error::Rest(err)
    }
}

pub type Result<T> = std::result::Result<T, Error>;
