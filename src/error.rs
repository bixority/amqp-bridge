use std::io;
use thiserror::Error;

/// Why the bridge cannot run at all. Problems with the brokers are not errors:
/// they are logged, and the bridge connects again.
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum BridgeError {
    #[error("Configuration error: {0}")]
    Config(String),

    #[error("Health server on {address} failed: {source}")]
    HealthServer { address: String, source: io::Error },
}

pub type Result<T> = std::result::Result<T, BridgeError>;
