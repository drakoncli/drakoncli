//! Structured error types for DRAKON.
//!
//! The agent runtime mixes application-level failures (bad config, missing
//! credentials) with recoverable per-tool failures. Those two categories are
//! handled very differently: configuration problems abort startup, while a
//! failed tool call is reported back to the model so it can adapt. Keeping them
//! distinguishable avoids stringly-typed error routing.

use std::path::PathBuf;

use thiserror::Error;

/// Errors raised by the model gateway.
#[derive(Debug, Clone, Error)]
pub enum ProviderError {
    #[error("no provider is configured; set `general.provider` in the config or DRAKON_PROVIDER")]
    NotConfigured,

    #[error("unknown provider `{0}`")]
    UnknownProvider(String),

    #[error("missing credentials for provider `{provider}` (tried {hint})")]
    MissingCredentials { provider: String, hint: String },

    #[error("provider `{provider}` request failed: {message}")]
    Request { provider: String, message: String },

    #[error("provider `{provider}` returned HTTP {status}: {body}")]
    Http {
        provider: String,
        status: u16,
        body: String,
    },

    #[error("provider `{provider}` returned a malformed response: {message}")]
    Protocol { provider: String, message: String },

    #[error("provider `{provider}` does not support {capability}")]
    Unsupported {
        provider: String,
        capability: &'static str,
    },

    #[error("request to provider `{provider}` timed out after {seconds}s")]
    Timeout { provider: String, seconds: u64 },

    #[error("request to provider `{provider}` was cancelled")]
    Cancelled { provider: String },

    #[error("network error talking to provider `{provider}`: {message}")]
    Transport { provider: String, message: String },
}

impl ProviderError {
    /// Whether retrying the identical request could plausibly succeed.
    pub fn is_retryable(&self) -> bool {
        match self {
            ProviderError::Http { status, .. } => {
                matches!(status, 408 | 409 | 425 | 429 | 500..=599)
            }
            ProviderError::Timeout { .. } | ProviderError::Transport { .. } => true,
            _ => false,
        }
    }
}

/// Errors raised by the tool runtime and permission engine.
#[derive(Debug, Error)]
pub enum ToolError {
    #[error("unknown tool `{0}`")]
    Unknown(String),

    #[error("invalid arguments for `{tool}`: {message}")]
    InvalidArguments { tool: String, message: String },

    #[error("permission denied: {0}")]
    Denied(String),

    #[error("path `{path}` escapes the workspace `{root}`")]
    PathEscape { root: PathBuf, path: PathBuf },

    #[error("path `{0}` does not exist")]
    NotFound(PathBuf),

    #[error("tool `{tool}` timed out after {seconds}s")]
    Timeout { tool: String, seconds: u64 },

    #[error("tool `{tool}` was cancelled")]
    Cancelled { tool: String },

    #[error("tool `{tool}` failed: {message}")]
    Execution { tool: String, message: String },
}

impl ToolError {
    /// Whether the failure is something the model can act on (bad input, denied
    /// permission, expired timeout) rather than a fault in the runtime.
    ///
    /// Correctable failures become tool results so the agent can adapt — try a
    /// different path, pick a cheaper command, shorten a search. Cancellation is
    /// deliberately *not* correctable: it means the task itself is over.
    pub fn is_model_correctable(&self) -> bool {
        matches!(
            self,
            ToolError::Unknown(_)
                | ToolError::InvalidArguments { .. }
                | ToolError::PathEscape { .. }
                | ToolError::NotFound(_)
                | ToolError::Denied(_)
                | ToolError::Timeout { .. }
        )
    }
}

/// Errors raised by the memory subsystem.
#[derive(Debug, Error)]
pub enum MemoryError {
    #[error("could not open memory database at {path}: {message}")]
    Open { path: PathBuf, message: String },

    #[error("memory query failed: {0}")]
    Query(String),

    #[error("invalid memory input: {0}")]
    InvalidInput(String),

    #[error("memory schema version {found} is newer than supported version {supported}")]
    SchemaTooNew { found: i64, supported: i64 },
}

impl From<rusqlite::Error> for MemoryError {
    fn from(error: rusqlite::Error) -> Self {
        MemoryError::Query(error.to_string())
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Error::Memory(error.into())
    }
}

/// Top-level application error.
#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Provider(#[from] ProviderError),

    #[error(transparent)]
    Tool(#[from] ToolError),

    #[error(transparent)]
    Memory(#[from] MemoryError),

    #[error("agent runtime error: {0}")]
    Agent(String),

    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("{0}")]
    Message(String),
}

impl Error {
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Error::Io {
            path: path.into(),
            source,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(source: std::io::Error) -> Self {
        Error::Io {
            path: PathBuf::from("<unknown>"),
            source,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
