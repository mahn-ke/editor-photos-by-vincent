//! Errors carried through route handlers, with what the JS error handlers look at:
//! `error.status` (< 500 → answered as is), `ImmichUnauthorized` (→ signed out) and the message.

use crate::immich::ImmichError;

#[derive(Debug, Clone)]
pub struct AppError {
    pub status: Option<u16>,
    pub message: String,
    pub unauthorized: bool,
}

impl AppError {
    pub fn new(status: u16, message: impl Into<String>) -> AppError {
        AppError { status: Some(status), message: message.into(), unauthorized: false }
    }
    pub fn other(message: impl Into<String>) -> AppError {
        AppError { status: None, message: message.into(), unauthorized: false }
    }
    /// A client error the routes answer with its own status and message
    pub fn client_status(&self) -> Option<u16> {
        self.status.filter(|s| *s > 0 && *s < 500)
    }
}

impl From<ImmichError> for AppError {
    fn from(e: ImmichError) -> AppError {
        AppError { status: e.status(), message: e.message(), unauthorized: e.is_unauthorized() }
    }
}

impl From<String> for AppError {
    fn from(m: String) -> AppError {
        AppError::other(m)
    }
}

impl From<crate::suggest::ImmichOrOther> for AppError {
    fn from(e: crate::suggest::ImmichOrOther) -> AppError {
        match e {
            crate::suggest::ImmichOrOther::Immich(i) => i.into(),
            crate::suggest::ImmichOrOther::Other(m) => AppError::other(m),
        }
    }
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub type AppResult<T> = Result<T, AppError>;
