use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Unified error type returned by ClickGo Native core and host APIs.
#[derive(Debug, Error)]
pub enum NativeError {
    #[error("invalid or expired session token")]
    InvalidSession,

    #[error("permission denied for action `{0}`")]
    PermissionDenied(String),

    #[error("scope denied for action `{action}` on target `{target}`")]
    ScopeDenied { action: String, target: String },

    #[error("invalid parameter: {0}")]
    InvalidParam(String),

    #[error("resource not found: {0}")]
    NotFound(String),

    #[error("handle not found: {0}")]
    HandleNotFound(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("network error: {0}")]
    Network(String),

    #[error("database error: {0}")]
    Database(String),

    #[error("secret storage unavailable or failed: {0}")]
    Secret(String),

    #[error("operation cancelled")]
    Cancelled,

    #[error("internal error: {0}")]
    Internal(String),
}

/// Serializable error payload returned across the WebView bridge.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorPayload {
    pub code: &'static str,
    pub message: String,
}

impl NativeError {
    /// Stable machine-readable error code for frontend callers.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidSession => "INVALID_SESSION",
            Self::PermissionDenied(_) => "PERMISSION_DENIED",
            Self::ScopeDenied { .. } => "SCOPE_DENIED",
            Self::InvalidParam(_) => "INVALID_PARAM",
            Self::NotFound(_) => "NOT_FOUND",
            Self::HandleNotFound(_) => "HANDLE_NOT_FOUND",
            Self::Io(_) => "IO_ERROR",
            Self::Network(_) => "NET_ERROR",
            Self::Database(_) => "DB_ERROR",
            Self::Secret(_) => "SECRET_ERROR",
            Self::Cancelled => "CANCELLED",
            Self::Internal(_) => "INTERNAL_ERROR",
        }
    }

    pub fn to_payload(&self) -> ErrorPayload {
        ErrorPayload {
            code: self.code(),
            message: self.to_string(),
        }
    }
}

pub type NativeResult<T> = Result<T, NativeError>;
