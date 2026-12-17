use thiserror::Error;

/// Crate-wide result alias.
pub type Result<T> = std::result::Result<T, LightsError>;

/// Top-level error type for the lighting controller.
#[derive(Debug, Error)]
pub enum LightsError {
    /// I/O or socket failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Configuration serialization or deserialization failure.
    #[error("configuration error: {0}")]
    Config(String),

    /// Invalid protocol, parameter, or state value.
    #[error("invalid value: {0}")]
    InvalidInput(String),

    /// LIFX LAN protocol encoding or decoding failure.
    #[error("LIFX protocol error: {0}")]
    Protocol(String),
}
