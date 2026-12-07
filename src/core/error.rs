use thiserror::Error;

pub type Result<T> = std::result::Result<T, GyumuError>;

#[derive(Debug, Error)]
pub enum GyumuError {
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("conflict: {0}")]
    Conflict(String),

    #[error("unauthorized: {0}")]
    Unauthorized(String),

    #[error("limit exceeded: {0}")]
    LimitExceeded(String),

    #[error("unsupported: {0}")]
    Unsupported(String),

    #[error("external tool error ({tool}): {message}")]
    External { tool: String, message: String },

    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("toml deserialize error: {0}")]
    TomlDe(#[from] toml::de::Error),

    #[error("toml serialize error: {0}")]
    TomlSer(#[from] toml::ser::Error),
}
