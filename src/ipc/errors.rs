//! Serialization of normalized failures for IPC.
pub use crate::failure::{normalize_error, NormalizedError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorEnvelope {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl NormalizedError {
    pub fn into_envelope(self) -> (ErrorEnvelope, Option<String>) {
        (
            ErrorEnvelope {
                code: self.code,
                message: self.message,
                retryable: self.retryable,
                details: self.details,
            },
            self.provider,
        )
    }
}
