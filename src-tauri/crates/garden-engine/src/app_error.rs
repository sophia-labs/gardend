use std::{error::Error, fmt};

pub type AppResult<T> = Result<T, AppError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppErrorKind {
    Validation,
    NotFound,
    Conflict,
    Capacity,
    Deadline,
    Storage,
    Database,
    Serialization,
    Rdf,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppError {
    kind: AppErrorKind,
    message: String,
    code: Option<&'static str>,
}

impl AppError {
    pub fn validation(message: impl Into<String>) -> Self {
        Self::new(AppErrorKind::Validation, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(AppErrorKind::NotFound, message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(AppErrorKind::Conflict, message)
    }

    pub fn capacity(message: impl Into<String>) -> Self {
        Self::new(AppErrorKind::Capacity, message)
    }

    pub fn deadline(message: impl Into<String>) -> Self {
        Self::new(AppErrorKind::Deadline, message)
    }

    pub fn storage(message: impl Into<String>) -> Self {
        Self::new(AppErrorKind::Storage, message)
    }

    pub fn database(message: impl Into<String>) -> Self {
        Self::new(AppErrorKind::Database, message)
    }

    pub fn serialization(message: impl Into<String>) -> Self {
        Self::new(AppErrorKind::Serialization, message)
    }

    pub fn rdf(message: impl Into<String>) -> Self {
        Self::new(AppErrorKind::Rdf, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(AppErrorKind::Internal, message)
    }

    pub fn kind(&self) -> AppErrorKind {
        self.kind
    }

    pub fn message_ref(&self) -> &str {
        &self.message
    }

    pub fn message(self) -> String {
        self.message
    }

    /// Attach a taxonomy code (`app_error_codes`). Chained onto an existing
    /// constructor so no call site changes shape:
    /// `AppError::conflict(msg).with_code(codes::X)`.
    pub fn with_code(mut self, code: &'static str) -> Self {
        self.code = Some(code);
        self
    }

    pub fn code(&self) -> Option<&'static str> {
        self.code
    }

    /// Rewrite the message, preserving both kind and code. Use this instead
    /// of reconstructing an `AppError` from a re-matched kind, which would
    /// otherwise drop the code silently.
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = message.into();
        self
    }

    fn new(kind: AppErrorKind, message: impl Into<String>) -> Self {
        let message = message.into();
        if message.starts_with("source_body_unavailable:") {
            return Self {
                kind: AppErrorKind::Conflict,
                message,
                code: Some(crate::app_error_codes::SOURCE_BODY_UNAVAILABLE),
            };
        }
        Self {
            kind,
            message,
            code: None,
        }
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for AppError {}

/// Failure of a persistence tail whose room state may already be committed.
/// Keep permanent refusals typed until the executor decides whether to retain
/// the operation. Every site names its class (`permanent`, `transient`, `io`); no `String` converts implicitly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PersistenceError {
    Permanent(String),
    Transient(String),
}

impl PersistenceError {
    pub fn permanent(message: impl Into<String>) -> Self {
        Self::Permanent(message.into())
    }

    /// A failure a later attempt may clear (I/O, a lock, a busy store). Say it at the site: no `String` converts to a
    /// retry class by accident any more.
    pub fn transient(message: impl Into<String>) -> Self {
        Self::Transient(message.into())
    }

    pub fn with_context(self, context: impl fmt::Display) -> Self {
        match self {
            Self::Permanent(message) => Self::Permanent(format!("{context}: {message}")),
            Self::Transient(message) => Self::Transient(format!("{context}: {message}")),
        }
    }

    pub fn io(error: std::io::Error, context: impl fmt::Display) -> Self {
        let message = format!("{context}: {error}");
        match error.kind() {
            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => {
                Self::Permanent(message)
            }
            _ => Self::Transient(message),
        }
    }
}

impl From<AppError> for PersistenceError {
    fn from(error: AppError) -> Self {
        if error.code() == Some("permanent_persistence_failure") {
            return Self::Permanent(error.message());
        }
        match error.kind() {
            AppErrorKind::Validation | AppErrorKind::NotFound | AppErrorKind::Conflict => {
                Self::Permanent(error.message())
            }
            _ => Self::Transient(error.message()),
        }
    }
}

impl fmt::Display for PersistenceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Permanent(message) | Self::Transient(message) => formatter.write_str(message),
        }
    }
}

impl Error for PersistenceError {}

impl std::ops::Deref for PersistenceError {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            Self::Permanent(message) | Self::Transient(message) => message,
        }
    }
}

impl From<PersistenceError> for String {
    fn from(error: PersistenceError) -> Self {
        match error {
            PersistenceError::Permanent(message) | PersistenceError::Transient(message) => message,
        }
    }
}

impl From<PersistenceError> for AppError {
    fn from(error: PersistenceError) -> Self {
        match error {
            PersistenceError::Permanent(message) => {
                Self::storage(message).with_code("permanent_persistence_failure")
            }
            PersistenceError::Transient(message) => Self::storage(message),
        }
    }
}

impl From<AppError> for String {
    fn from(error: AppError) -> Self {
        error.message
    }
}
