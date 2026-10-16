//! Finding and running the DSLite executable.

use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};

use super::DsliteError;

/// The DSLite executable file name on this platform.
pub const EXECUTABLE: &str = if cfg!(windows) {
    "DSLite.exe"
} else {
    "DSLite"
};

/// Bytes of DSLite's stderr kept for error reports.
const STDERR_TAIL: usize = 4096;

/// Returns the DSLite of the newest CCS installation in the default install
/// locations. Version support is checked after connecting, not here.
pub fn locate() -> Result<PathBuf, DsliteError> {
    let mut roots = vec![PathBuf::from(if cfg!(windows) {
        r"C:\ti"
    } else if cfg!(target_os = "macos") {
        "/Applications/ti"
    } else {
        "/opt/ti"
    })];
    if let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }) {
        roots.push(PathBuf::from(home).join("ti"));
    }
    // Install folders are named ccs<version digits>, e.g. ccs2101 for 21.0.1.
    let newest = roots
        .iter()
        .filter_map(|root| std::fs::read_dir(root).ok())
        .flatten()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name();
            let version: u32 = name.to_str()?.strip_prefix("ccs")?.parse().ok()?;
            let path = entry
                .path()
                .join("ccs/ccs_base/DebugServer/bin")
                .join(EXECUTABLE);
            path.is_file().then_some((version, path))
        })
        .max();
    newest
        .map(|(_, path)| path)
        .ok_or(DsliteError::NotFound { searched: roots })
}

/// A running DSLite server. Dropping it kills the process.
#[derive(Debug)]
pub struct Process {
    port: u16,
    child: Child,
    stderr: Arc<Mutex<Vec<u8>>>,
}

impl Process {
    /// Launches DSLite and waits until it reports its websocket port. Wrap in
    /// a timeout to bound startup: dropping the future kills the process.
    pub async fn start(path: impl AsRef<Path>) -> Result<Self, DsliteError> {
        // Absolute, as Unix resolves a relative program path after changing
        // to the child's directory.
        let path = &std::path::absolute(path.as_ref()).map_err(|source| DsliteError::Io {
            context: format!("resolving {}", path.as_ref().display()),
            source,
        })?;
        let mut child = Command::new(path)
            // DSLite resolves drivers and target files relative to itself.
            .current_dir(path.parent().unwrap_or(Path::new(".")))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|source| DsliteError::Io {
                context: format!("starting {}", path.display()),
                source,
            })?;

        let stderr = Arc::new(Mutex::new(Vec::new()));
        let stderr_task = child.stderr.take().map(|mut pipe| {
            let tail = Arc::clone(&stderr);
            tokio::spawn(async move {
                let mut chunk = [0; 1024];
                while let Ok(read @ 1..) = pipe.read(&mut chunk).await {
                    let mut tail = tail.lock().unwrap_or_else(PoisonError::into_inner);
                    tail.extend_from_slice(&chunk[..read]);
                    let excess = tail.len().saturating_sub(STDERR_TAIL);
                    tail.drain(..excess);
                }
            })
        });

        let mut stdout = BufReader::new(child.stdout.take().expect("stdout is piped"));
        let mut line = Vec::new();
        let port = loop {
            line.clear();
            match stdout.read_until(b'\n', &mut line).await {
                Ok(1..) => {
                    #[derive(Deserialize)]
                    struct Announcement {
                        port: u16,
                    }
                    if let Ok(Announcement { port }) = serde_json::from_slice(&line) {
                        break Some(port);
                    }
                }
                _ => break None,
            }
        };
        let Some(port) = port else {
            let status = child
                .wait()
                .await
                .map_or_else(|err| err.to_string(), |status| status.to_string());
            if let Some(task) = stderr_task {
                let _ = tokio::time::timeout(Duration::from_secs(1), task).await;
            }
            return Err(DsliteError::NoPort {
                status,
                stderr: tail(&stderr),
            });
        };
        // Keep draining so a chatty DSLite never blocks on a full pipe.
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await;
        });
        Ok(Self {
            port,
            child,
            stderr,
        })
    }

    /// The websocket port of the root module.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The last few kilobytes DSLite wrote to stderr.
    pub fn stderr(&self) -> String {
        tail(&self.stderr)
    }

    /// Waits for DSLite to exit.
    pub async fn wait(&mut self) -> Result<ExitStatus, DsliteError> {
        self.child.wait().await.map_err(|source| DsliteError::Io {
            context: "waiting for DSLite".to_owned(),
            source,
        })
    }

    /// Kills DSLite and waits for it to exit.
    pub async fn kill(mut self) -> Result<(), DsliteError> {
        self.child.kill().await.map_err(|source| DsliteError::Io {
            context: "killing DSLite".to_owned(),
            source,
        })
    }
}

fn tail(buffer: &Mutex<Vec<u8>>) -> String {
    let buffer = buffer.lock().unwrap_or_else(PoisonError::into_inner);
    String::from_utf8_lossy(&buffer).trim().to_owned()
}
