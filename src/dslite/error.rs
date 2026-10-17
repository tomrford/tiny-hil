use thiserror::Error;
use tokio_tungstenite::tungstenite;

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum DsliteError {
    #[error("{context}: {source}")]
    Io {
        context: String,
        source: std::io::Error,
    },

    #[error("DSLite exited before reporting its port ({status}): {stderr}")]
    NoPort { status: String, stderr: String },

    #[error("connecting to DSLite on port {port}: {source}")]
    Connect {
        port: u16,
        source: Box<tungstenite::Error>,
    },

    #[error("invalid websocket subprotocol {0:?}")]
    Subprotocol(String),

    #[error("encoding {command} request: {source}")]
    Encode {
        command: String,
        source: serde_json::Error,
    },

    #[error("decoding {command} reply {data}: {source}")]
    Decode {
        command: String,
        data: String,
        source: serde_json::Error,
    },

    /// An error reply from DSLite.
    #[error("{command}: {message}")]
    Command {
        command: String,
        message: String,
        data: serde_json::Value,
    },

    #[error("DSLite connection closed: {0}")]
    Closed(String),

    #[error("no core {name:?} in [{}]", cores.join(", "))]
    NoCore { name: String, cores: Vec<String> },
}
