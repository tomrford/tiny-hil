//! Running the model against the target: the tick loop, and the model's
//! part of `get`, `set`, `restart` and `status`.
//!
//! A tick reads every input in one access, steps the model, writes every
//! output in one access, then asks DSLite whether the core has halted. All
//! of it holds a gate, which `restart` takes too, so a restart waits for
//! the tick in progress, writes included, before it resets the target, and
//! no tick runs while it boots. The model itself sits behind a plain mutex
//! held only while the script runs or a value is read or set, so `get` and
//! `set` of `sim::` paths land between runs.
//!
//! `dt` is the time measured since the last tick, at most `max_dt`. Ticks
//! that fall behind are delayed, never bunched. A halted core pauses the
//! simulation, and an error stops it, until `restart`. A stopped
//! simulation fails `sim::` accesses rather than serve values that no
//! longer move. A tick that runs past its time limit means DSLite is still
//! busy with it, as for any command ([`Kind::Lost`]): that is reported by
//! [`Sim::lost`], and the daemon exits rather than serve a session whose
//! writes may still land.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Map, Value as Json, json};
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};

use super::SimPlan;
use super::model::{self, Model, SimPath};
use crate::config::SimConfig;
use crate::dslite::Core;
use crate::error::{Failure, Kind};
use crate::plan::Block;
use crate::scheduler::{Pending, Priority, Scheduler};
use crate::symbols::{Repr, Scalar, Write};

/// Reading inputs or writing outputs takes milliseconds; this long means
/// DSLite is stuck.
const ACCESS_TIMEOUT: Duration = Duration::from_secs(30);

/// What the simulation needs of the core besides memory.
pub trait Probe: Send + Sync + 'static {
    fn is_halted(&self) -> Pending<bool>;
}

impl Probe for Core {
    fn is_halted(&self) -> Pending<bool> {
        let core = self.clone();
        Box::pin(async move { core.is_halted().await })
    }
}

/// A simulation bound to a target.
pub struct Sim {
    config: SimConfig,
    plan: SimPlan,
    scheduler: Scheduler,
    probe: Box<dyn Probe>,
    /// Held for a whole tick, and by `restart`.
    gate: tokio::sync::Mutex<()>,
    state: Mutex<State>,
    /// Wakes the tick loop when the simulation runs again.
    resumed: Notify,
    /// Why a tick lost DSLite, once one has.
    lost: watch::Sender<Option<String>>,
}

impl std::fmt::Debug for Sim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sim").field("config", &self.config).finish()
    }
}

#[derive(Debug)]
struct State {
    model: Model,
    run: Run,
    t: f64,
    /// When the last tick stepped the model.
    last: Option<Instant>,
    ticks: u64,
    /// Ticks whose measured `dt` was over `max_dt`.
    clamped: u64,
    /// Time between ticks, summed and at most.
    period_sum: Duration,
    period_max: Duration,
    /// Time a tick took, summed and at most.
    busy_sum: Duration,
    busy_max: Duration,
}

#[derive(Clone, Debug, PartialEq)]
enum Run {
    /// Not yet begun: until the first restart.
    Idle,
    Running,
    /// The core halted; values are kept.
    Halted,
    /// An error, as reported.
    Stopped(String),
}

/// Held by `restart` from before the reset until the target runs again.
pub struct Paused<'a> {
    _gate: tokio::sync::MutexGuard<'a, ()>,
}

impl Sim {
    pub fn new(
        config: SimConfig,
        plan: SimPlan,
        model: Model,
        scheduler: Scheduler,
        probe: impl Probe,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            plan,
            scheduler,
            probe: Box::new(probe),
            gate: tokio::sync::Mutex::new(()),
            state: Mutex::new(State::new(model)),
            resumed: Notify::new(),
            lost: watch::channel(None).0,
        })
    }

    /// Whether a tick has lost DSLite.
    pub fn is_lost(&self) -> bool {
        self.lost.borrow().is_some()
    }

    /// Resolves once a tick has lost DSLite, with the reason.
    pub async fn lost(&self) -> String {
        let mut lost = self.lost.subscribe();
        // The sender lives as long as `self`, so this cannot fail.
        let reason = lost
            .wait_for(Option::is_some)
            .await
            .map(|reason| reason.clone());
        reason.ok().flatten().unwrap_or_default()
    }

    pub fn config(&self) -> &SimConfig {
        &self.config
    }

    /// Starts ticking on the current runtime until the task is aborted.
    pub fn spawn(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let sim = Arc::clone(self);
        tokio::spawn(async move { sim.run().await })
    }

    async fn run(&self) {
        let period = self.config.period;
        let mut ticks = (!period.is_zero()).then(|| {
            let mut ticks = interval(period);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
            ticks
        });
        loop {
            if self.lock().run != Run::Running {
                self.resumed.notified().await;
                if let Some(ticks) = &mut ticks {
                    ticks.reset();
                }
                continue;
            }
            match &mut ticks {
                Some(ticks) => {
                    ticks.tick().await;
                }
                // Back to back, but never starving the connections.
                None => tokio::task::yield_now().await,
            }
            self.tick().await;
        }
    }

    /// Runs one tick, if the simulation is running. An error stops it.
    pub async fn tick(&self) {
        let _gate = self.gate.lock().await;
        if self.lock().run != Run::Running {
            return;
        }
        let started = Instant::now();
        let result = self.step().await;
        let mut state = self.lock();
        match result {
            Ok(halted) => {
                let busy = started.elapsed();
                state.busy_sum += busy;
                state.busy_max = state.busy_max.max(busy);
                if halted {
                    eprintln!("sim: paused at t = {:.3} s: the target halted", state.t);
                    state.run = Run::Halted;
                }
            }
            Err(failure) => {
                eprintln!("sim: stopped at t = {:.3} s: {failure}", state.t);
                if failure.kind == Kind::Lost {
                    self.lost
                        .send_replace(Some(format!("a simulation tick: {}", failure.message)));
                }
                state.run = Run::Stopped(failure.message);
            }
        }
    }

    /// Reads, steps, writes. Returns whether the core has halted.
    async fn step(&self) -> Result<bool, Failure> {
        let inputs = self.read(&self.plan.inputs, Priority::Sim).await?;
        let outputs = {
            let mut state = self.lock();
            let now = Instant::now();
            let elapsed = state.last.map_or(Duration::ZERO, |last| now - last);
            let dt = elapsed.min(self.config.max_dt);
            if elapsed > self.config.max_dt {
                state.clamped += 1;
            }
            state.t += dt.as_secs_f64();
            state.last = Some(now);
            state.ticks += 1;
            state.period_sum += elapsed;
            state.period_max = state.period_max.max(elapsed);
            let t = state.t;
            state
                .model
                .step(t, dt.as_secs_f64(), inputs)
                .map_err(|err| Failure::new(Kind::Sim, err))?
        };
        self.write(outputs, Priority::Sim).await?;
        within("reading the target's state", self.probe.is_halted())
            .await?
            .map_err(Failure::from)
    }

    async fn read(
        &self,
        bindings: &[super::Binding],
        priority: Priority,
    ) -> Result<Vec<rhai::Dynamic>, Failure> {
        let blocks = bindings
            .iter()
            .map(|binding| Block::new(binding.scalar.address, binding.scalar.units))
            .collect();
        let units = within(
            "reading the sim inputs",
            self.scheduler.read(priority, blocks),
        )
        .await?
        .map_err(Failure::from)?;
        bindings
            .iter()
            .zip(units)
            .map(|(binding, units)| {
                let value = binding.scalar.decode(&units)?;
                Ok(model::from_value(&binding.scalar, &value))
            })
            .collect()
    }

    async fn write(&self, outputs: Vec<rhai::Dynamic>, priority: Priority) -> Result<(), Failure> {
        let writes = self
            .plan
            .outputs
            .iter()
            .zip(&outputs)
            .map(|(binding, value)| encode(&binding.name, &binding.scalar, value))
            .collect::<Result<Vec<Write>, Failure>>()?;
        if writes.is_empty() {
            return Ok(());
        }
        within(
            "writing the sim outputs",
            self.scheduler.write(priority, writes),
        )
        .await?
        .map_err(Failure::from)
    }

    /// Holds ticks off for `restart`, once the tick in progress is done.
    pub async fn pause(&self) -> Paused<'_> {
        Paused {
            _gate: self.gate.lock().await,
        }
    }

    /// Starts the simulation over while the target is halted at `run_to`,
    /// with the defaults written: a fresh `model`, the outputs as the
    /// firmware holds them, then `defaults`, then one step with `dt` zero
    /// whose outputs are written before the target runs, so the firmware
    /// never runs on values the model did not choose. A model error is
    /// [`Kind::Sim`] and leaves the simulation stopped; the target can
    /// still be run.
    pub async fn begin(
        &self,
        _paused: &Paused<'_>,
        mut model: Model,
        defaults: &[(SimPath, Json)],
    ) -> Result<(), Failure> {
        let firmware = self.read(&self.plan.outputs, Priority::Interactive).await?;
        let inputs = self.read(&self.plan.inputs, Priority::Interactive).await?;
        for (binding, value) in self.plan.outputs.iter().zip(firmware) {
            model.put(&binding.name, value);
        }
        let stopped = |failure: Failure| Failure::new(Kind::Sim, failure.message);
        let applied = defaults.iter().try_for_each(|(path, json)| {
            let value = model.prepare(path, json)?;
            model.set(path, value);
            Ok(())
        });
        let outputs = applied.map_err(stopped).and_then(|()| {
            model
                .step(0.0, 0.0, inputs)
                .map_err(|err| Failure::new(Kind::Sim, err))
        });
        let result = match outputs {
            Ok(outputs) => self.write(outputs, Priority::Interactive).await,
            Err(failure) => Err(failure),
        };
        let mut state = self.lock();
        *state = State::new(model);
        state.run = match &result {
            Ok(()) => Run::Idle,
            Err(failure) => Run::Stopped(failure.message.clone()),
        };
        result.map_err(|mut failure| {
            if failure.kind != Kind::Sim {
                return failure;
            }
            failure.message = format!("the simulation did not start: {}", failure.message);
            failure
        })
    }

    /// Lets ticks run again once the target runs, timing the first `dt`
    /// from now. A simulation [`Sim::begin`] stopped stays stopped.
    pub fn resume(&self, paused: Paused<'_>) {
        let mut state = self.lock();
        if state.run == Run::Idle {
            state.run = Run::Running;
            state.last = Some(Instant::now());
            self.resumed.notify_one();
        }
        drop(paused);
    }

    /// The values under `path`.
    pub fn get(&self, path: &SimPath) -> Result<Map<String, Json>, Failure> {
        let state = self.lock();
        state.usable()?;
        state.model.get(path)
    }

    /// Checks every value, then sets them all between two ticks.
    pub fn set(&self, values: &[(SimPath, Json)]) -> Result<(), Failure> {
        let mut state = self.lock();
        state.usable()?;
        let mut prepared = Vec::new();
        let mut errors = Vec::new();
        for (index, (path, _)) in values.iter().enumerate() {
            // Each value is checked against the model as it is, so one
            // inside another would be checked against what the other
            // replaces.
            if let Some((other, _)) = values[..index]
                .iter()
                .find(|(other, _)| nested(other, path))
            {
                errors.push(crate::error::PathError {
                    path: path.text.clone(),
                    kind: Kind::Request,
                    message: format!("{} overlaps {} in the same set", path.text, other.text),
                });
            }
        }
        for (path, json) in values {
            match state.model.prepare(path, json) {
                Ok(value) => prepared.push((path, value)),
                Err(failure) => errors.push(crate::error::PathError {
                    path: path.text.clone(),
                    kind: failure.kind,
                    message: failure.message,
                }),
            }
        }
        if !errors.is_empty() {
            return Err(Failure::batch(errors));
        }
        for (path, value) in prepared {
            state.model.set(path, value);
        }
        Ok(())
    }

    /// Checks `defaults` against a model, as a restart will apply them.
    /// Inputs, `t` and `dt` are set by every step, so a default for one
    /// would never be seen.
    pub fn check_defaults(
        config: &SimConfig,
        model: &Model,
        defaults: &[(SimPath, Json)],
    ) -> Result<(), Failure> {
        let errors: Vec<_> = defaults
            .iter()
            .filter_map(|(path, json)| {
                let overwritten = config.inputs.contains_key(&path.name)
                    || super::RESERVED.contains(&path.name.as_str());
                let failure = if overwritten {
                    Failure::new(
                        Kind::Config,
                        format!(
                            "{}: tiny-hil sets {} on every tick, so a default would be lost",
                            path.text, path.name
                        ),
                    )
                } else {
                    model.prepare(path, json).err()?
                };
                Some(crate::error::PathError {
                    path: path.text.clone(),
                    kind: failure.kind,
                    message: format!("[defaults] {}", failure.message),
                })
            })
            .collect();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(Failure::batch(errors))
        }
    }

    /// For `status`.
    pub fn status(&self) -> Json {
        let state = self.lock();
        let ms = |duration: Duration| (duration.as_secs_f64() * 1e4).round() / 10.0;
        let mean = |sum: Duration| match state.ticks {
            0 => Json::Null,
            ticks => json!(ms(sum / u32::try_from(ticks).unwrap_or(u32::MAX))),
        };
        let mut status = json!({
            "state": match state.run {
                Run::Idle => "starting",
                Run::Running => "running",
                Run::Halted => "halted",
                Run::Stopped(_) => "stopped",
            },
            "script": self.config.script,
            "t": (state.t * 1e3).round() / 1e3,
            "ticks": state.ticks,
            "period_ms": {
                "target": ms(self.config.period),
                "mean": mean(state.period_sum),
                "max": ms(state.period_max),
            },
            "tick_ms": {
                "mean": mean(state.busy_sum),
                "max": ms(state.busy_max),
            },
            "clamped": state.clamped,
        });
        if let Run::Stopped(error) = &state.run {
            status["error"] = json!(error);
        }
        status
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl State {
    fn new(model: Model) -> Self {
        Self {
            model,
            run: Run::Idle,
            t: 0.0,
            last: None,
            ticks: 0,
            clamped: 0,
            period_sum: Duration::ZERO,
            period_max: Duration::ZERO,
            busy_sum: Duration::ZERO,
            busy_max: Duration::ZERO,
        }
    }

    /// Fails once the simulation has stopped on an error.
    fn usable(&self) -> Result<(), Failure> {
        match &self.run {
            Run::Stopped(error) => Err(Failure::new(
                Kind::Sim,
                format!(
                    "the simulation stopped at t = {:.3} s: {error}; run `tiny-hil restart`",
                    self.t
                ),
            )),
            _ => Ok(()),
        }
    }
}

/// Whether `inner` is `outer` or inside it, or the other way round.
fn nested(outer: &SimPath, inner: &SimPath) -> bool {
    outer.name == inner.name
        && (outer.steps.starts_with(&inner.steps) || inner.steps.starts_with(&outer.steps))
}

fn encode(name: &str, scalar: &Scalar, value: &rhai::Dynamic) -> Result<Write, Failure> {
    let problem = |message: String| {
        Failure::new(
            Kind::Sim,
            format!("output {name} ({}): {message}", scalar.path),
        )
    };
    // A float that happens to be whole would pass the first step and fail
    // on a later one.
    if value.is_float() && !matches!(scalar.repr, Repr::Float32 | Repr::Float64) {
        return Err(problem(format!(
            "{value} is a float, and {} is not: use .round().to_int()",
            scalar.type_name
        )));
    }
    let value = model::to_value(value).map_err(problem)?;
    scalar
        .encode(&value)
        .map_err(|err| problem(err.to_string()))
}

async fn within<T>(doing: &str, future: impl Future<Output = T>) -> Result<T, Failure> {
    timeout(ACCESS_TIMEOUT, future).await.map_err(|_| {
        Failure::new(
            Kind::Lost,
            format!("{doing} took longer than {ACCESS_TIMEOUT:?}"),
        )
    })
}
