//! One target session: DSLite, the core, the image and its signals.
//!
//! `start` programs the image, then runs the restart sequence, so the first
//! load and every restart end the same way: reset, run through C startup to
//! `main` (DSLite's `AutoRunToLabelOnRestart`, on by default), write the
//! defaults, run. Nothing else halts or reloads the target while the session
//! lives.
//!
//! With `[sim]`, a restart first waits for the tick in progress and
//! recompiles the script, so a broken script fails the restart before the
//! target is touched. While the target is halted at `run_to` it starts the
//! model over and writes its first outputs, then lets it tick once the
//! target runs. `get` and `set` serve `sim::` paths from the model and the
//! rest from the target, in one request.
//!
//! Every DSLite command has a time limit. Running past it means DSLite is
//! still busy with the command, and it runs commands in order, so the
//! session is no use after that: the failure is [`Kind::Lost`].

use std::path::PathBuf;
use std::pin::pin;
use std::time::{Duration, SystemTime};

use futures_util::{FutureExt, StreamExt, stream};
use serde_json::{Map, Value as Json, json};
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::watch;
use tokio::time::{Instant, interval_at, timeout};

use crate::config::Settings;
use crate::dslite::{self, Core, Debugger, EVENT_BUFFER, Event, Process, Version};
use crate::error::{Failure, Kind, PathError};
use crate::plan::Planner;
use crate::scheduler::{DEFAULT_LIMIT, Scheduler};
use crate::signals::{self, Signals};
use crate::sim::{self, Model, Sim, SimPath};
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
    state: watch::Receiver<TargetState>,
    defaults: Vec<(String, Write)>,
    sim: Option<Running>,
    /// The program's size and modification time when it was loaded.
    stamp: Option<(u64, SystemTime)>,
    /// DSLite's root connection, kept open as long as the core's.
    debugger: Debugger,
    // Last, so DSLite is killed after the connections are dropped.
    _process: Process,
}

/// A simulation and its tick loop, stopped when dropped.
#[derive(Debug)]
struct Running {
    sim: std::sync::Arc<Sim>,
    defaults: Vec<(SimPath, Json)>,
    task: Option<tokio::task::AbortHandle>,
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

/// What [`check_image`] found: the image, and the defaults and simulation
/// checked against it.
pub struct Checked {
    pub image: Image,
    pub defaults: Vec<(String, Write)>,
    pub sim: Option<(sim::SimPlan, Model)>,
    pub sim_defaults: Vec<(SimPath, Json)>,
}

impl Session {
    /// Brings the target up from `settings`, telling `progress` what it is
    /// doing. Everything that can be checked without the probe is checked
    /// first. Once the core is connected, a failure sets the target running
    /// if it is halted, as the daemon does on its way out.
    pub async fn start(settings: Settings, progress: &dyn Fn(&str)) -> Result<Self, Failure> {
        settings.check_files()?;
        let checked = check_image(&settings)?;
        let dslite = settings.dslite.clone().expect("check_files found DSLite");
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
                Kind::Config,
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

        let planner = Planner::for_image(&checked.image);
        let scheduler = Scheduler::spawn(core.clone(), planner, DEFAULT_LIMIT);
        let sim = match (checked.sim, &settings.sim) {
            (Some((plan, model)), Some(config)) => Some(Running {
                sim: Sim::new(config.clone(), plan, model, scheduler.clone(), core.clone()),
                defaults: checked.sim_defaults,
                task: None,
            }),
            _ => None,
        };
        let mut session = Self {
            settings,
            dslite,
            version,
            core,
            signals: Signals::new(checked.image, scheduler),
            // Flashing runs and halts the core dozens of times, so its
            // state is followed once the target is up.
            state: watch::channel(TargetState::default()).1,
            defaults: checked.defaults,
            sim,
            stamp,
            debugger,
            _process: process,
        };
        if let Err(failure) = session.boot(progress).await {
            // After a time limit DSLite is still busy, so it could not.
            if failure.kind != Kind::Lost {
                session.release().await;
            }
            return Err(failure);
        }
        session.state = watch_state(&session.core);
        if let Some(running) = &mut session.sim {
            running.task = Some(running.sim.spawn().abort_handle());
        }
        Ok(session)
    }

    /// Sets the run-to label, programs the image, then runs the restart
    /// sequence.
    async fn boot(&self, progress: &dyn Fn(&str)) -> Result<(), Failure> {
        // Where a restart halts to write the defaults.
        within(
            COMMAND_TIMEOUT,
            "setting the run-to label",
            self.core
                .set_setting("AutoRunToLabelName", &self.settings.run_to),
        )
        .await??;
        let program = &self.settings.program;
        progress(&format!("flashing {}", program.display()));
        let events = [
            self.debugger.connection().subscribe(),
            self.core.connection().subscribe(),
        ];
        // DSLite runs to `run_to` after loading, as after a restart.
        within(
            LOAD_TIMEOUT + self.settings.boot_timeout,
            &format!(
                "loading the program and running to {}",
                self.settings.run_to
            ),
            reporting(self.core.load_program(program), events, progress),
        )
        .await??;
        progress(&format!(
            "resetting, running to {} and writing the defaults",
            self.settings.run_to
        ));
        self.restart().await
    }

    /// Resets the target, runs it to `run_to`, writes the defaults and lets
    /// it run. With `[sim]`, see the module docs: a script that does not
    /// compile fails with [`Kind::Config`] before the target is touched,
    /// and one that fails its first step with [`Kind::Sim`] after the target
    /// runs again.
    pub async fn restart(&self) -> Result<(), Failure> {
        let sim = match &self.sim {
            Some(running) => {
                let paused = running.sim.pause().await;
                let model = Model::compile(running.sim.config())?;
                Some((running, paused, model))
            }
            None => None,
        };
        within(COMMAND_TIMEOUT, "resetting the target", self.core.reset()).await??;
        within(
            self.settings.boot_timeout,
            &format!("running to {}", self.settings.run_to),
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
        let Some((running, paused, model)) = sim else {
            within(COMMAND_TIMEOUT, "running the target", self.core.run()).await??;
            return Ok(());
        };
        let begun = running.sim.begin(&paused, model, &running.defaults).await;
        if let Err(failure) = &begun
            && failure.kind != Kind::Sim
        {
            return begun;
        }
        within(COMMAND_TIMEOUT, "running the target", self.core.run()).await??;
        running.sim.resume(paused);
        begun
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

    /// Lets go of the target as the daemon exits: sets it running (see
    /// [`Session::resume`]), then disconnects. DSLite killed while still
    /// connected can leave the probe failing the next connect with error
    /// -261 for a few seconds, or until it is reset; a failed disconnect is
    /// logged, as nothing else can be done. Returns whether the target is
    /// running.
    pub async fn release(&self) -> bool {
        if let Some(sim) = &self.sim {
            // Once the tick in progress has written its outputs, if DSLite
            // still answers.
            let _paused = timeout(RESUME_TIMEOUT, sim.sim.pause()).await;
            if let Some(task) = &sim.task {
                task.abort();
            }
        }
        let running = self.resume().await;
        if !matches!(
            timeout(RESUME_TIMEOUT, self.core.disconnect()).await,
            Ok(Ok(()))
        ) {
            eprintln!("could not disconnect the core: the next start may need the probe reset");
        }
        running
    }

    /// Fails if the core has halted since it was set running: the firmware
    /// hit a breakpoint, or reset and stopped in the boot ROM, so the values
    /// read are stale and those written do nothing.
    ///
    /// DSLite answers `isHalted` from its own state without touching the
    /// target (well under 2 ms). While the probe is idle it can take seconds
    /// to notice a halt; the memory access just made shows it, and DSLite
    /// runs commands in order, so asking after the access sees the halt.
    async fn check_running(&self) -> Result<(), Failure> {
        let halted = within(
            COMMAND_TIMEOUT,
            "reading the target's state",
            self.core.is_halted(),
        )
        .await??;
        if !halted {
            return Ok(());
        }
        let state = self.state.borrow().clone();
        let description = if state.halted {
            state.description
        } else {
            "halted".to_owned()
        };
        Err(Failure::new(
            Kind::Halted,
            format!(
                "the target is halted ({description}): the firmware stopped, or reset and did \
                 not boot; run `tiny-hil restart`"
            ),
        ))
    }

    /// Whether the connection to DSLite has ended, or a simulation tick
    /// ran past its time limit, which leaves DSLite as busy.
    pub fn is_closed(&self) -> bool {
        self.core.connection().is_closed()
            || self
                .sim
                .as_ref()
                .is_some_and(|running| running.sim.is_lost())
    }

    /// Resolves when the connection to DSLite has ended, or a simulation
    /// tick lost it, with the reason.
    pub async fn closed(&self) -> String {
        let connection = self.core.connection().closed();
        let Some(running) = &self.sim else {
            return connection.await.to_string();
        };
        tokio::select! {
            reason = connection => reason.to_string(),
            reason = running.sim.lost() => reason,
        }
    }

    /// Reads every scalar under `paths`, in the order asked. Fails if the
    /// target has halted, when any path is the firmware's.
    pub async fn get(&self, paths: &[String]) -> Result<Map<String, Json>, Failure> {
        let (firmware, model) = self.split_paths(paths)?;
        let mut result = if firmware.is_empty() {
            Ok(Map::new())
        } else {
            within(COMMAND_TIMEOUT, "reading", self.signals.get(&firmware)).await?
        };
        let (read, mut errors) = match &mut result {
            Ok(values) => (values, None),
            Err(err) => match err.values.as_deref_mut() {
                Some(values) => (values, Some(&mut err.errors)),
                None => return result,
            },
        };
        if !read.is_empty() {
            // Partial reads need the same stale-value check as complete ones.
            self.check_running().await?;
        }
        if model.is_empty() {
            return result;
        }
        let sim = &self.sim.as_ref().expect("sim paths need a sim").sim;
        let mut values = Map::new();
        for path in paths {
            match SimPath::parse(path) {
                Some(model_path) => match sim.get(&model_path?) {
                    Ok(model_values) => values.extend(model_values),
                    Err(err) => {
                        // A model error must not replace a partial probe result.
                        let Some(errors) = &mut errors else {
                            return Err(err);
                        };
                        errors.push(PathError {
                            path: path.clone(),
                            kind: err.kind,
                            message: err.message,
                        });
                    }
                },
                None => {
                    for scalar in
                        signals::scalars(self.signals.image(), std::slice::from_ref(path))?
                    {
                        if let Some(value) = read.remove(&scalar.path) {
                            values.insert(scalar.path, value);
                        }
                    }
                }
            }
        }
        *read = values;
        result
    }

    /// Writes a `set` object: nothing unless every value fits, then the
    /// model's values at once and each of the firmware's on its own. Fails
    /// if the target has halted, or its state cannot be read, though the
    /// values were written.
    pub async fn set(&self, values: &Map<String, Json>) -> Result<(), Failure> {
        let (firmware, model) = self.split_values(values)?;
        let writes = signals::encode(self.signals.image(), &firmware)?;
        // The firmware's values are checked, so this checks the model's
        // before anything is set or written.
        if let Some(running) = &self.sim
            && !model.is_empty()
        {
            running.sim.set(&model)?;
        }
        let set: Vec<String> = model.iter().map(|(path, _)| path.text.clone()).collect();
        if writes.is_empty() {
            return Ok(());
        }
        let result = within(COMMAND_TIMEOUT, "writing", self.signals.set(writes)).await?;
        result.map_err(|mut failure| {
            failure.written.splice(0..0, set.iter().cloned());
            failure
        })?;
        self.check_running().await.map_err(|mut failure| {
            failure.message.push_str(" (the values were written)");
            failure.written = values.keys().cloned().collect();
            failure
        })
    }

    /// The firmware's paths, and the model's when there is a model.
    fn split_paths(&self, paths: &[String]) -> Result<(Vec<String>, Vec<SimPath>), Failure> {
        let mut firmware = Vec::new();
        let mut model = Vec::new();
        for path in paths {
            match self.sim.as_ref().and_then(|_| SimPath::parse(path)) {
                Some(path) => model.push(path?),
                None => firmware.push(path.clone()),
            }
        }
        Ok((firmware, model))
    }

    fn split_values(&self, values: &Map<String, Json>) -> Result<Split, Failure> {
        split_values(self.sim.is_some(), values)
    }

    /// What the daemon serves, for `status`.
    pub async fn status(&self) -> Result<Json, Failure> {
        let halted = within(
            COMMAND_TIMEOUT,
            "reading the target's state",
            self.core.is_halted(),
        )
        .await??;
        let sim = self.sim.as_ref().map(|running| running.sim.status());
        Ok(json!({
            "version": crate::VERSION,
            "program": self.settings.program,
            "ccxml": self.settings.ccxml,
            "config": self.settings.file,
            "core": self.core.name(),
            "dslite": self.dslite,
            "dslite_version": self.version.version,
            "target": if halted { "halted" } else { "running" },
            "rebuilt": stamp(&self.settings.program) != self.stamp,
            "sim": sim,
        }))
    }
}

/// Reads the program and checks `run_to`, the defaults and `[sim]` against
/// it, and compiles the script: everything about the image and the model
/// that can fail before the probe is touched.
pub fn check_image(settings: &Settings) -> Result<Checked, Failure> {
    let image = Image::open(&settings.program)?;
    if image.functions.binary_search(&settings.run_to).is_err() {
        return Err(Failure::new(
            Kind::Config,
            format!(
                "run_to: {} has no function {}",
                settings.program.display(),
                settings.run_to
            ),
        ));
    }
    let (firmware, sim_defaults) = split_values(settings.sim.is_some(), &settings.defaults)?;
    let defaults = signals::encode(&image, &firmware)?;
    let sim = match &settings.sim {
        Some(config) => {
            let plan = sim::check(&image, config)?;
            let model = Model::compile(config)?;
            Sim::check_defaults(config, &model, &sim_defaults)?;
            Some((plan, model))
        }
        None => None,
    };
    Ok(Checked {
        image,
        defaults,
        sim,
        sim_defaults,
    })
}

/// The firmware's values of a `set` object, and the model's.
type Split = (Map<String, Json>, Vec<(SimPath, Json)>);

/// A `set` object split into the firmware's values and, when there is a
/// model, its `sim::` values.
fn split_values(sim: bool, values: &Map<String, Json>) -> Result<Split, Failure> {
    let mut firmware = Map::new();
    let mut model = Vec::new();
    for (path, value) in values {
        match SimPath::parse(path).filter(|_| sim) {
            Some(parsed) => model.push((parsed?, value.clone())),
            None => {
                firmware.insert(path.clone(), value.clone());
            }
        }
    }
    Ok((firmware, model))
}

/// What DSLite last said about the core.
#[derive(Clone, Debug, Default)]
struct TargetState {
    halted: bool,
    /// Such as `Running` or `Suspended - S/W Breakpoint`.
    description: String,
}

/// Follows the core's `targetState.changed` events, logging when it halts
/// or runs, for the reason a command reports.
fn watch_state(core: &Core) -> watch::Receiver<TargetState> {
    let (sender, receiver) = watch::channel(TargetState::default());
    let mut events = core.connection().subscribe();
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(event) if event.name == "targetState.changed" => {
                    let state = TargetState {
                        halted: event.data["state"]["executionState"] == "Halted",
                        description: event.data["description"]
                            .as_str()
                            .unwrap_or("halted")
                            .to_owned(),
                    };
                    if state.halted != sender.borrow().halted {
                        eprintln!("target: {}", state.description);
                    }
                    if sender.send(state).is_err() {
                        return;
                    }
                }
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return,
            }
        }
    });
    receiver
}

fn stamp(path: &std::path::Path) -> Option<(u64, SystemTime)> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()?))
}

/// Runs `work`, passing DSLite's `progress.update` events and its warnings
/// to `progress`
/// and saying every few seconds how long it has taken.
async fn reporting<T>(
    work: impl Future<Output = T>,
    events: impl IntoIterator<Item = broadcast::Receiver<Event>>,
    progress: &dyn Fn(&str),
) -> T {
    let events: Vec<_> = events.into_iter().collect();
    // Every event the subscriptions can hold: what is looked at once the
    // work has ended, so a busy stream cannot hold the result back.
    let at_end = events.len() * EVENT_BUFFER;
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
    let mut steps = Steps::default();
    let mut report = |event: &Event| {
        if event.name == "progress.update" {
            if let Some(line) = steps.line(&event.data) {
                progress(&line);
            }
        } else {
            for line in warning_lines(event) {
                progress(&line);
            }
        }
    };
    loop {
        tokio::select! {
            output = &mut work => {
                // The reply can arrive with warnings still queued. This pass
                // is bounded, so don't mistake a Tokio budget yield for an
                // empty queue.
                for _ in 0..at_end {
                    match tokio::task::unconstrained(events.next()).now_or_never() {
                        Some(Some(event)) => report(&event),
                        _ => break,
                    }
                }
                return output;
            }
            Some(event) = events.next() => report(&event),
            _ = ticks.tick() => {
                progress(&format!("still loading after {} s", start.elapsed().as_secs()));
            }
        }
    }
}

/// The lines for a `statusMessage` event DSLite marks as a warning, such as
/// the loader saying a section falls in memory it cannot write: one
/// `warning: ` line per line of the message, without a prefix it already has.
fn warning_lines(event: &Event) -> Vec<String> {
    if event.name != "statusMessage" || event.data["type"] != "warning" {
        return Vec::new();
    }
    let message = event.data["message"].as_str().unwrap_or_default();
    message
        .lines()
        .map(str::trim)
        .map(|line| line.strip_prefix("warning:").map_or(line, str::trim))
        .filter(|line| !line.is_empty())
        .map(|line| format!("warning: {line}"))
        .collect()
}

/// Shapes DSLite's `progress.update` events into a few lines. A load sends
/// about 150: one per flash sector erased and one per percent of loading
/// symbols, each naming the whole program path. This keeps the first of
/// each activity, every 25 % after it, and its end.
#[derive(Debug, Default)]
struct Steps {
    /// The activity last reported, and the percent it was at.
    last: Option<(String, i64)>,
}

impl Steps {
    fn line(&mut self, data: &Json) -> Option<String> {
        let name = data["name"].as_str()?;
        // "Loading Program: <path>": `start` has already named the file.
        let name = name.split_once(": ").map_or(name, |(name, _)| name);
        let percent = data["percent"].as_i64().unwrap_or(0);
        let complete = data["isComplete"].as_bool().unwrap_or(false);
        let report = match &self.last {
            Some((last, at)) if last == name => complete || percent >= at + 25,
            _ => true,
        };
        if !report {
            return None;
        }
        self.last = Some((name.to_owned(), percent));
        let detail = data["subActivity"].as_str().unwrap_or_default().trim();
        Some(if complete {
            format!("{name}: done")
        } else if detail.is_empty() {
            format!("{name}: {percent}%")
        } else {
            format!("{name}: {percent}%, {detail}")
        })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_keeps_a_few_lines_per_activity() {
        let update = |name: &str, percent: i64, detail: &str, complete: bool| {
            json!({
                "id": 1, "isCancellable": true, "isComplete": complete,
                "isFirstUpdate": false, "name": name, "percent": percent,
                "subActivity": detail, "task": "probe/C28xx_CPU1",
            })
        };
        let load = "Loading Program: /build/app.out";
        let mut steps = Steps::default();
        let mut lines = Vec::new();
        for data in [
            update(load, 0, "", false),
            update(load, 0, "Preparing ... ", false),
            update("Erasing Flash", 0, "", false),
            update("Erasing Flash", 2, "Erasing Bank 0, Sector 1", false),
            update("Erasing Flash", 50, "Erasing Bank 1, Sector 0", false),
            update("Erasing Flash", 52, "Erasing Bank 1, Sector 1", false),
            update("Erasing Flash", 94, "Erasing Bank 1, Sector 15", true),
            update(load, 41, ".text: 32752 of 60156 at 0x8e100", false),
            update(load, 77, "Finished", false),
            update(load, 77, "Setting PC to entry point.", true),
        ] {
            lines.extend(steps.line(&data));
        }
        assert_eq!(
            lines,
            [
                "Loading Program: 0%",
                "Erasing Flash: 0%",
                "Erasing Flash: 50%, Erasing Bank 1, Sector 0",
                "Erasing Flash: done",
                "Loading Program: 41%, .text: 32752 of 60156 at 0x8e100",
                "Loading Program: 77%, Finished",
                "Loading Program: done",
            ]
        );
    }

    #[tokio::test]
    async fn a_dslite_warning_reaches_the_progress_lines() {
        let (events, rx) = broadcast::channel(8);
        let warning = json!({
            "type": "warning",
            "message": "C28xx_CPU1: Loader: One or more sections of your program falls into a memory region that is not writable.\n",
        });
        events
            .send(Event {
                name: "statusMessage".into(),
                data: warning,
            })
            .unwrap();
        let info = json!({ "type": "info", "message": "not shown" });
        events
            .send(Event {
                name: "statusMessage".into(),
                data: info,
            })
            .unwrap();
        let lines = std::cell::RefCell::new(Vec::new());
        let work = async {
            for _ in 0..5 {
                tokio::task::yield_now().await;
            }
        };
        reporting(work, [rx], &|line: &str| {
            lines.borrow_mut().push(line.to_owned())
        })
        .await;
        assert_eq!(
            *lines.borrow(),
            [
                "warning: C28xx_CPU1: Loader: One or more sections of your program falls into a memory region that is not writable."
            ]
        );
    }

    #[tokio::test]
    async fn a_warning_queued_when_the_work_ends_is_still_shown() {
        let (events, rx) = broadcast::channel(8);
        let warning = json!({ "type": "warning", "message": "sent before the reply" });
        events
            .send(Event {
                name: "statusMessage".into(),
                data: warning,
            })
            .unwrap();
        let lines = std::cell::RefCell::new(Vec::new());
        reporting(async {}, [rx], &|line: &str| {
            lines.borrow_mut().push(line.to_owned())
        })
        .await;
        assert_eq!(*lines.borrow(), ["warning: sent before the reply"]);
    }

    fn status(kind: &str, message: &str) -> Event {
        Event {
            name: "statusMessage".into(),
            data: json!({ "type": kind, "message": message }),
        }
    }

    #[tokio::test]
    async fn a_warning_behind_two_full_subscriptions_is_still_shown() {
        let (first, first_rx) = broadcast::channel(EVENT_BUFFER);
        let (second, second_rx) = broadcast::channel(EVENT_BUFFER);
        for _ in 0..EVENT_BUFFER {
            first.send(status("info", "not shown")).unwrap();
        }
        for _ in 1..EVENT_BUFFER {
            second.send(status("info", "not shown")).unwrap();
        }
        second.send(status("warning", "last in its queue")).unwrap();
        let lines = std::cell::RefCell::new(Vec::new());
        let progress = |line: &str| lines.borrow_mut().push(line.to_owned());
        // A DSLite reply, unlike an empty future, uses Tokio's task budget.
        let (reply, work) = tokio::sync::oneshot::channel();
        reply.send(()).unwrap();
        reporting(work, [first_rx, second_rx], &progress)
            .await
            .unwrap();
        assert_eq!(*lines.borrow(), ["warning: last in its queue"]);
    }

    #[tokio::test]
    async fn a_busy_event_stream_does_not_hold_back_finished_work() {
        // More ready events than a subscription holds in use: the work's
        // result comes back without reading them all.
        let (events, rx) = broadcast::channel(16 * EVENT_BUFFER);
        for _ in 0..15 * EVENT_BUFFER {
            events.send(status("info", "not shown")).unwrap();
        }
        events.send(status("warning", "past the bound")).unwrap();
        let lines = std::cell::RefCell::new(Vec::new());
        let progress = |line: &str| lines.borrow_mut().push(line.to_owned());
        reporting(async {}, [rx], &progress).await;
        assert!(lines.borrow().is_empty(), "{:?}", lines.borrow());
    }

    #[test]
    fn warning_lines_handle_prefixes_and_several_lines() {
        let event = |kind: &str, message: Json| Event {
            name: "statusMessage".into(),
            data: json!({ "type": kind, "message": message }),
        };
        assert_eq!(
            warning_lines(&event("warning", json!("warning: already prefixed\n"))),
            ["warning: already prefixed"]
        );
        assert_eq!(
            warning_lines(&event("warning", json!("first\nsecond\n\n"))),
            ["warning: first", "warning: second"]
        );
        assert!(warning_lines(&event("warning", json!(""))).is_empty());
        assert!(warning_lines(&event("warning", Json::Null)).is_empty());
        assert!(warning_lines(&event("info", json!("not shown"))).is_empty());
    }
}
