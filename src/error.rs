//! Failures as the CLI reports them: a kind an agent can branch on, a
//! message, and the exit code the kind maps to.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json};

use crate::dslite::DsliteError;
use crate::scheduler::ScheduleError;
use crate::symbols::SymbolsError;

/// A failed command. Printed as `{"error": ...}`; sent as is from the
/// daemon to the CLI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct Failure {
    pub kind: Kind,
    pub message: String,
    /// One entry per affected path for probe errors or batch validation failures.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<PathError>,
    /// The paths a failed `set` did write.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub written: Vec<String>,
    /// Complete values returned alongside probe errors in a failed `get`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<Box<Map<String, Json>>>,
}

/// Why one path of a batch failed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathError {
    pub path: String,
    pub kind: Kind,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// The command line itself.
    Usage,
    /// `tiny-hil.toml`, or the files and programs it names.
    Config,
    /// A command that needs the daemon, with none running.
    NotStarted,
    /// Another `start` took the daemon first.
    AlreadyStarted,
    /// The daemon is starting or exiting, and takes no commands yet.
    Busy,
    /// A path, value or JSON document that does not fit the image.
    Request,
    /// No variable by that name.
    NoVariable,
    /// A static name shared by several files or functions.
    Ambiguous,
    /// A value outside its C type's range, or of the wrong kind.
    Value,
    /// DSLite, the probe or the target.
    Target,
    /// DSLite stopped answering, or went away. The daemon exits.
    Lost,
    /// The target halted by itself: the firmware hit a breakpoint, or
    /// reset and did not boot. `restart` brings it back.
    Halted,
    /// The daemon process or its socket.
    Daemon,
    /// The running daemon is another version of tiny-hil. `start`
    /// replaces it.
    Version,
    /// The simulation's script failed, or the simulation stopped on an
    /// earlier failure. `restart` runs it again.
    Sim,
    /// A command reserved for later.
    Unavailable,
}

impl Kind {
    /// 1 for a request that could not be right, 2 for one that could not
    /// be carried out.
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Busy
            | Self::Target
            | Self::Lost
            | Self::Halted
            | Self::Daemon
            | Self::Sim
            | Self::Version => 2,
            _ => 1,
        }
    }
}

impl Failure {
    pub fn new(kind: Kind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            errors: Vec::new(),
            written: Vec::new(),
            values: None,
        }
    }

    /// One failure for several failed paths, or the failure itself if
    /// there is only one.
    pub fn batch(mut errors: Vec<PathError>) -> Self {
        if errors.len() == 1 {
            let error = errors.remove(0);
            return Self::new(error.kind, error.message);
        }
        Self {
            kind: Kind::Request,
            message: format!("{} paths failed", errors.len()),
            errors,
            written: Vec::new(),
            values: None,
        }
    }
}

impl PathError {
    pub fn new(path: &str, err: &SymbolsError) -> Self {
        let failure = Failure::from(err);
        Self {
            path: path.to_owned(),
            kind: failure.kind,
            message: failure.message,
        }
    }
}

impl From<&SymbolsError> for Failure {
    fn from(err: &SymbolsError) -> Self {
        let kind = match err {
            SymbolsError::NoVariable(_) => Kind::NoVariable,
            SymbolsError::Ambiguous { .. } => Kind::Ambiguous,
            SymbolsError::OutOfRange { .. }
            | SymbolsError::NotInteger { .. }
            | SymbolsError::NoEnumerator { .. }
            | SymbolsError::Mismatch { .. } => Kind::Value,
            _ => Kind::Request,
        };
        Self::new(kind, err.to_string())
    }
}

impl From<SymbolsError> for Failure {
    fn from(err: SymbolsError) -> Self {
        Self::from(&err)
    }
}

impl From<DsliteError> for Failure {
    fn from(err: DsliteError) -> Self {
        Self::new(Kind::Target, err.to_string())
    }
}

impl From<ScheduleError> for Failure {
    fn from(err: ScheduleError) -> Self {
        Self::new(Kind::Target, err.to_string())
    }
}
