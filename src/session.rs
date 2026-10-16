//! One target session: DSLite, the core, the image and its signals.
//!
//! `start` programs the image, then runs the restart sequence, so the first
//! load and every restart end the same way: reset, run through C startup to
//! `main` (DSLite's `AutoRunToLabelOnRestart`, on by default), write the
//! defaults, run. Nothing else halts or reloads the target while the session
//! lives.
//!
//! Every DSLite command has a time limit. Running past it means DSLite is
//! still busy with the command, and it runs commands in order, so the
//! session is no use after that: the failure is [`Kind::Lost`].

use std::path::PathBuf;
use std::pin::pin;
use std::time::{Duration, SystemTime};

use futures_util::{StreamExt, stream};
use serde_json::{Map, Value as Json, json};
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::time::{Instant, interval_at, timeout};

use crate::config::Settings;
use crate::dslite::{self, Connection, Core, Debugger, Event, Process, Version};
use crate::error::{Failure, Kind};
use crate::plan::Planner;
use crate::scheduler::{DEFAULT_LIMIT, Scheduler};
use crate::signals::{self, Signals};
use crate::symbols::{Image, Write};

/// Spawning DSLite, connecting, reading and writing memory, and other
/// commands that should answer at once.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// Programming the image: about 13 s for 60 k words of flash
/// (docs/access-findings.md).
const LOAD_TIMEOUT: Duration = Duration::from_secs(300);
/// Setting the target running while the daemon stops.
const RESUME_TIMEOUT: Duration = Duration::from_secs(2);
/// How often `start` says it is still loading.
const HEARTBEAT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct Session {
    settings: Settings,
    dslite: PathBuf,
    version: Version,
    core: Core,
    signals: Signals,
    defaults: Vec<(String, Write)>,
    /// The program's size and modification time when it was loaded.
    stamp: Option<(u64, SystemTime)>,
    // Last, so DSLite is killed after the connections are dropped.
    _process: Process,
}

impl Session {
    /// Brings the target up from `settings`, telling `progress` what it is
    /// doing. Everything that can be checked without the probe is checked
    /// first. Once the core is connected, a failure sets the target running
    /// if it is halted, as the daemon does on its way out.
    pub async fn start(settings: Settings, progress: &dyn Fn(&str)) -> Result<Self, Failure> {
        settings.check_files()?;
        let image = Image::open(&settings.program)?;
        let defaults = signals::encode(&image, &settings.defaults)?;
        let dslite = find_dslite()?;
        let stamp = stamp(&settings.program);

        progress(&format!("starting {}", dslite.display()));
        let process = within(COMMAND_TIMEOUT, "starting DSLite", Process::start(&dslite)).await??;
        let debugger = within(
            COMMAND_TIMEOUT,
            "connecting to DSLite",
            Debugger::connect(process.port()),
        )
        .await??;
        let version = within(
            COMMAND_TIMEOUT,
            "reading DSLite's version",
            debugger.version(),
        )
        .await?
        .map_err(|err| {
            Failure::new(
                Kind::Target,
                format!(
                    "{} lacks the scripting API of CCS 20 or later: {err}",
                    dslite.display()
                ),
            )
        })?;
        progress(&format!("configuring {}", settings.ccxml.display()));
        let cores = within(
            COMMAND_TIMEOUT,
            "configuring the target",
            debugger.configure(&settings.ccxml),
        )
        .await??;
        let name = match &settings.core {
            Some(name) => name.clone(),
            None => cores
                .cores
                .iter()
                .find(|core| core.contains("C28"))
                .or(cores.cores.first())
                .cloned()
                .ok_or_else(|| {
                    Failure::new(
                        Kind::Target,
                        format!("{} has no debuggable cores", settings.ccxml.display()),
                    )
                })?,
        };
        let core = within(
            COMMAND_TIMEOUT,
            "opening the core",
            debugger.open_core(&name),
        )
        .await??;
        progress(&format!("connecting to {name}"));
        within(COMMAND_TIMEOUT, "connecting to the target", core.connect()).await??;

        let planner = Planner::for_image(&image);
        let scheduler = Scheduler::spawn(core.clone(), planner, DEFAULT_LIMIT);
        let session = Self {
            settings,
            dslite,
            version,
            core,
            signals: Signals::new(image, scheduler),
            defaults,
            stamp,
            _process: process,
        };
        if let Err(failure) = session.boot(debugger.connection(), progress).await {
            // After a time limit DSLite is still busy, so it could not.
            if failure.kind != Kind::Lost {
                session.resume().await;
            }
            return Err(failure);
        }
        Ok(session)
    }

    /// Programs the image, then runs the restart sequence.
    async fn boot(&self, root: &Connection, progress: &dyn Fn(&str)) -> Result<(), Failure> {
        let program = &self.settings.program;
        progress(&format!("flashing {}", program.display()));
        let events = [root.subscribe(), self.core.connection().subscribe()];
        // DSLite runs to `main` after loading, as after a restart.
        within(
            LOAD_TIMEOUT + self.settings.boot_timeout,
            "loading the program and running to main",
            reporting(self.core.load_program(program), events, progress),
        )
        .await??;
        progress("resetting, running to main and writing the defaults");
        self.restart().await
    }

    /// Resets the target, runs it to `main`, writes the defaults and lets it
    /// run.
    pub async fn restart(&self) -> Result<(), Failure> {
        within(COMMAND_TIMEOUT, "resetting the target", self.core.reset()).await??;
        within(
            self.settings.boot_timeout,
            "running to main",
            self.core.restart(),
        )
        .await?
        .map_err(Failure::from)?;
        within(
            COMMAND_TIMEOUT,
            "writing the defaults",
            self.signals.set(self.defaults.clone()),
        )
        .await??;
        within(COMMAND_TIMEOUT, "running the target", self.core.run()).await??;
        Ok(())
    }

    /// Sets the target running if it is halted, as a failed restart can
    /// leave it, provided DSLite answers quickly. Returns whether the target
    /// is running.
    pub async fn resume(&self) -> bool {
        let resume = async {
            if self.core.is_halted().await? {
                self.core.run().await?;
            }
            Ok::<_, dslite::DsliteError>(())
        };
        matches!(timeout(RESUME_TIMEOUT, resume).await, Ok(Ok(())))
    }

    /// Whether the connection to DSLite has ended.
    pub fn is_closed(&self) -> bool {
        self.core.connection().is_closed()
    }

    /// Resolves when the connection to DSLite has ended, with the reason.
    pub async fn closed(&self) -> String {
        self.core.connection().closed().await.to_string()
    }

    /// Reads every scalar under `paths`.
    pub async fn get(&self, paths: &[String]) -> Result<Map<String, Json>, Failure> {
        within(COMMAND_TIMEOUT, "reading", self.signals.get(paths)).await?
    }

    /// Writes a `set` object: nothing unless every value fits, then each
    /// value on its own.
    pub async fn set(&self, values: &Map<String, Json>) -> Result<(), Failure> {
        let writes = signals::encode(self.signals.image(), values)?;
        within(COMMAND_TIMEOUT, "writing", self.signals.set(writes)).await?
    }

    /// What the daemon serves, for `status`.
    pub async fn status(&self) -> Result<Json, Failure> {
        let halted = within(
            COMMAND_TIMEOUT,
            "reading the target's state",
            self.core.is_halted(),
        )
        .await??;
        Ok(json!({
            "program": self.settings.program,
            "ccxml": self.settings.ccxml,
            "config": self.settings.file,
            "core": self.core.name(),
            "dslite": self.dslite,
            "dslite_version": self.version.version,
            "target": if halted { "halted" } else { "running" },
            "rebuilt": stamp(&self.settings.program) != self.stamp,
        }))
    }
}

/// DSLite from `PATH`, else from the newest CCS install in its default
/// location.
pub fn find_dslite() -> Result<PathBuf, Failure> {
    let on_path = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(dslite::EXECUTABLE))
            .find(|file| file.is_file())
    });
    match on_path {
        Some(path) => Ok(path),
        None => dslite::locate().map_err(|err| {
            Failure::new(
                Kind::Config,
                format!("{} is not on PATH, and {err}", dslite::EXECUTABLE),
            )
        }),
    }
}

fn stamp(path: &std::path::Path) -> Option<(u64, SystemTime)> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()?))
}

/// Runs `work`, passing DSLite's `progress.update` events to `progress`
/// and saying every few seconds how long it has taken.
async fn reporting<T>(
    work: impl Future<Output = T>,
    events: impl IntoIterator<Item = broadcast::Receiver<Event>>,
    progress: &dyn Fn(&str),
) -> T {
    let mut events = stream::select_all(events.into_iter().map(|events| {
        Box::pin(stream::unfold(events, |mut events| async move {
            loop {
                match events.recv().await {
                    Ok(event) => return Some((event, events)),
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return None,
                }
            }
        }))
    }));
    let start = Instant::now();
    let mut ticks = interval_at(start + HEARTBEAT, HEARTBEAT);
    let mut work = pin!(work);
    loop {
        tokio::select! {
            output = &mut work => return output,
            Some(event) = events.next() => {
                if event.name == "progress.update" {
                    progress(&format!("DSLite: {}", event.data));
                }
            }
            _ = ticks.tick() => {
                progress(&format!("still loading after {} s", start.elapsed().as_secs()));
            }
        }
    }
}

async fn within<T>(
    limit: Duration,
    doing: &str,
    future: impl Future<Output = T>,
) -> Result<T, Failure> {
    timeout(limit, future)
        .await
        .map_err(|_| Failure::new(Kind::Lost, format!("{doing} took longer than {limit:?}")))
}
