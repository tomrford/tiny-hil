//! The Rhai model and the tick loop against an instant fake probe over
//! testdata/fixture.out (see tests/symbols.rs).

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value as Json, json};
use tiny_hil::config::SimConfig;
use tiny_hil::error::Kind;
use tiny_hil::plan::{Block, Planner};
use tiny_hil::scheduler::{DEFAULT_LIMIT, Memory, Pending, Scheduler};
use tiny_hil::sim::{self, Model, Probe, Sim, SimPath};
use tiny_hil::symbols::Image;

const FIXTURE: &str = "testdata/fixture.out";

fn config(inputs: &[(&str, &str)], outputs: &[(&str, &str)], vars: Json) -> SimConfig {
    let table = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|&(name, path)| (name.to_owned(), path.to_owned()))
            .collect()
    };
    let Json::Object(vars) = vars else {
        panic!("vars are an object")
    };
    SimConfig {
        script: PathBuf::from("plant.rhai"),
        period: Duration::from_millis(20),
        max_dt: Duration::from_millis(100),
        inputs: table(inputs),
        outputs: table(outputs),
        vars,
    }
}

fn path(text: &str) -> SimPath {
    SimPath::parse(text).expect("a sim path").unwrap()
}

#[test]
fn the_scope_keeps_model_values_and_drops_lets() {
    let config = config(
        &[("x", "g_block.count")],
        &[("y", "g_block.delta")],
        json!({ "total": 0, "gain": 1.5 }),
    );
    let source = "let scaled = x * 2; total += scaled; y = total; gain = gain * 2.0;";
    let mut model = Model::new(&config, source).unwrap();
    let step = |model: &mut Model, x: i64| -> Json {
        let outputs = model
            .step(0.0, 0.0, vec![rhai::Dynamic::from_int(x)])
            .unwrap();
        sim::model::to_json(&outputs[0])
    };
    assert_eq!(step(&mut model, 1), json!(2));
    // `let scaled` is gone after each tick: declaring it again is fine.
    assert_eq!(step(&mut model, 3), json!(8));
    assert_eq!(
        model.get(&path("sim::gain")).unwrap(),
        Map::from_iter([("sim::gain".to_owned(), json!(6.0))])
    );

    let mut shadow = Model::new(&config, "let total = 5; y = total;").unwrap();
    let err = shadow
        .step(0.0, 0.0, vec![rhai::Dynamic::from_int(0)])
        .unwrap_err();
    assert!(err.contains("`let total`"), "{err}");

    let mut runaway = Model::new(&config, "loop {}").unwrap();
    let err = runaway
        .step(0.0, 0.0, vec![rhai::Dynamic::from_int(0)])
        .unwrap_err();
    assert!(err.to_lowercase().contains("too many operations"), "{err}");

    // Functions see only their arguments: a model name inside one fails the
    // first step, which `start` and `restart` run before the target does.
    let mut function = Model::new(&config, "fn f() { total } y = f();").unwrap();
    let err = function
        .step(0.0, 0.0, vec![rhai::Dynamic::from_int(0)])
        .unwrap_err();
    assert!(err.contains("total"), "{err}");
}

#[test]
fn sim_paths_reach_into_arrays_and_maps() {
    let config = config(
        &[],
        &[],
        json!({ "curve": [0.0, 0.5, 1.0], "pack": { "r": 0.05, "cells": 4 }, "on": true }),
    );
    let mut model = Model::new(&config, "").unwrap();
    assert_eq!(
        Json::Object(model.get(&path("sim::pack")).unwrap()),
        json!({ "sim::pack.cells": 4, "sim::pack.r": 0.05 })
    );
    assert_eq!(
        Json::Object(model.get(&path("sim::curve[1]")).unwrap()),
        json!({ "sim::curve[1]": 0.5 })
    );
    // An integer written to a float stays a float.
    let value = model.prepare(&path("sim::curve[1]"), &json!(2)).unwrap();
    model.set(&path("sim::curve[1]"), value);
    let value = model.prepare(&path("sim::pack.r"), &json!("NaN")).unwrap();
    model.set(&path("sim::pack.r"), value);
    assert_eq!(
        Json::Object(model.get(&path("sim::curve")).unwrap()),
        json!({ "sim::curve[0]": 0.0, "sim::curve[1]": 2.0, "sim::curve[2]": 1.0 })
    );
    assert_eq!(
        Json::Object(model.get(&path("sim::pack.r")).unwrap()),
        json!({ "sim::pack.r": "NaN" })
    );
    for missing in ["sim::nope", "sim::curve[3]", "sim::pack.v", "sim::on[0]"] {
        let err = model.get(&path(missing)).unwrap_err();
        assert_eq!(err.kind, Kind::NoVariable, "{missing}: {err}");
    }
    assert_eq!(
        Json::Object(model.get(&path("sim::t")).unwrap()),
        json!({ "sim::t": 0.0 })
    );
    assert!(SimPath::parse("g_block.count").is_none());
    assert!(SimPath::parse("sim::a::b").unwrap().is_err());
}

/// Memory that answers at once.
#[derive(Clone, Default)]
struct Fake(Arc<Mutex<HashMap<u64, u64>>>);

impl Fake {
    fn get(&self, address: u64) -> u64 {
        self.0.lock().unwrap().get(&address).copied().unwrap_or(0)
    }

    fn set(&self, address: u64, value: u64) {
        self.0.lock().unwrap().insert(address, value);
    }
}

impl Memory for Fake {
    fn read(&self, block: Block) -> Pending<Vec<u64>> {
        let units = (block.address..block.end()).map(|a| self.get(a)).collect();
        Box::pin(async move { Ok(units) })
    }

    fn write(&self, address: u64, units: Vec<u64>) -> Pending<()> {
        for (offset, unit) in units.into_iter().enumerate() {
            self.set(address + offset as u64, unit);
        }
        Box::pin(async { Ok(()) })
    }
}

#[derive(Clone, Default)]
struct Halt(Arc<AtomicBool>);

impl Probe for Halt {
    fn is_halted(&self) -> Pending<bool> {
        let halted = self.0.load(Ordering::SeqCst);
        Box::pin(async move { Ok(halted) })
    }
}

struct Rig {
    sim: Arc<Sim>,
    memory: Fake,
    halt: Halt,
    image: Image,
}

impl Rig {
    fn new(config: SimConfig, source: &str) -> Self {
        let image = Image::open(FIXTURE).unwrap();
        let plan = sim::check(&image, &config).unwrap();
        let model = Model::new(&config, source).unwrap();
        let memory = Fake::default();
        let scheduler = Scheduler::spawn(memory.clone(), Planner::for_image(&image), DEFAULT_LIMIT);
        let halt = Halt::default();
        let sim = Sim::new(config, plan, model, scheduler, halt.clone());
        Self {
            sim,
            memory,
            halt,
            image,
        }
    }

    fn address(&self, path: &str) -> u64 {
        self.image.resolve(path).unwrap().address
    }

    async fn begin(
        &self,
        source: &str,
        defaults: &[(&str, Json)],
    ) -> Result<(), tiny_hil::error::Failure> {
        let paused = self.sim.pause().await;
        let model = Model::new(self.sim.config(), source).unwrap();
        let defaults: Vec<_> = defaults
            .iter()
            .map(|(text, value)| (path(text), value.clone()))
            .collect();
        let begun = self.sim.begin(&paused, model, &defaults).await;
        self.sim.resume(paused);
        begun
    }

    fn get(&self, text: &str) -> Json {
        Json::Object(self.sim.get(&path(text)).unwrap())
    }
}

const PLANT: &str = "
    v = v + rate * dt;
    if hold { v = 0.0; }
    out = (v * 10.0).round().to_int() + offset;
";

fn plant() -> SimConfig {
    let mut config = config(
        &[("offset", "g_block.count")],
        &[("out", "g_block.delta")],
        json!({ "v": 0.0, "rate": 10.0, "hold": false }),
    );
    config.max_dt = Duration::from_millis(100);
    config
}

#[tokio::test(start_paused = true)]
async fn ticks_read_step_and_write() {
    let rig = Rig::new(plant(), PLANT);
    let offset = rig.address("g_block.count");
    let out = rig.address("g_block.delta");
    rig.memory.set(offset, 3);
    rig.memory.set(out, 0xFFFF);

    // The firmware's value seeds the output, and the dt = 0 step is written
    // before the target runs.
    rig.begin(PLANT, &[("sim::rate", json!(20))]).await.unwrap();
    assert_eq!(rig.memory.get(out), 3);
    assert_eq!(rig.get("sim::rate"), json!({ "sim::rate": 20.0 }));
    assert_eq!(rig.sim.status()["state"], "running");

    tokio::time::advance(Duration::from_millis(50)).await;
    rig.sim.tick().await;
    // v = 20 * 0.05 = 1.0, out = 10 + 3.
    assert_eq!(rig.memory.get(out), 13);
    assert_eq!(rig.get("sim::t"), json!({ "sim::t": 0.05 }));

    // A long gap is clamped to max_dt.
    tokio::time::advance(Duration::from_secs(5)).await;
    rig.sim.tick().await;
    assert_eq!(rig.get("sim::v"), json!({ "sim::v": 3.0 }));
    let status = rig.sim.status();
    assert_eq!(
        (status["ticks"].clone(), status["clamped"].clone()),
        (json!(2), json!(1))
    );

    // Values set between ticks are what the next tick sees.
    rig.sim.set(&[(path("sim::hold"), json!(true))]).unwrap();
    rig.memory.set(offset, 7);
    tokio::time::advance(Duration::from_millis(20)).await;
    rig.sim.tick().await;
    assert_eq!(rig.memory.get(out), 7);
    let err = rig.sim.set(&[
        (path("sim::hold"), json!(false)),
        (path("sim::nope"), json!(1)),
    ]);
    assert_eq!(err.unwrap_err().kind, Kind::NoVariable);
    assert_eq!(
        rig.get("sim::hold"),
        json!({ "sim::hold": true }),
        "nothing set"
    );

    // A halted core pauses the simulation; a restart begins it again.
    rig.halt.0.store(true, Ordering::SeqCst);
    tokio::time::advance(Duration::from_millis(20)).await;
    rig.sim.tick().await;
    assert_eq!(rig.sim.status()["state"], "halted");
    let ticks = rig.sim.status()["ticks"].clone();
    rig.sim.tick().await;
    assert_eq!(rig.sim.status()["ticks"], ticks);
    rig.halt.0.store(false, Ordering::SeqCst);
    rig.begin(PLANT, &[]).await.unwrap();
    assert_eq!(rig.sim.status()["state"], "running");
    assert_eq!(rig.get("sim::hold"), json!({ "sim::hold": false }));
}

#[tokio::test(start_paused = true)]
async fn errors_stop_the_simulation_until_restart() {
    let rig = Rig::new(plant(), PLANT);
    let out = rig.address("g_block.delta");

    // A float into an integer output fails the step, and is not written.
    let err = rig.begin("out = 1.5;", &[]).await.unwrap_err();
    assert_eq!(err.kind, Kind::Sim);
    assert!(err.message.contains("output out (g_block.delta)"), "{err}");
    assert_eq!(rig.memory.get(out), 0);
    let status = rig.sim.status();
    assert_eq!(status["state"], "stopped");
    assert!(
        status["error"].as_str().unwrap().contains("out"),
        "{status}"
    );
    let err = rig.sim.get(&path("sim::v")).unwrap_err();
    assert_eq!(err.kind, Kind::Sim);
    assert!(err.message.contains("run `tiny-hil restart`"), "{err}");

    rig.begin(PLANT, &[]).await.unwrap();
    rig.begin("if t > 0.0 { throw \"boom\"; } out = 1;", &[])
        .await
        .unwrap();
    tokio::time::advance(Duration::from_millis(20)).await;
    rig.sim.tick().await;
    let status = rig.sim.status();
    assert_eq!(status["state"], "stopped");
    assert!(
        status["error"].as_str().unwrap().contains("boom"),
        "{status}"
    );
}

#[tokio::test(start_paused = true)]
async fn the_loop_ticks_at_its_period() {
    let rig = Rig::new(plant(), PLANT);
    let task = rig.sim.spawn();
    rig.begin(PLANT, &[]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1010)).await;
    let status = rig.sim.status();
    let ticks = status["ticks"].as_u64().unwrap();
    assert!((49..=51).contains(&ticks), "{status}");
    assert_eq!(status["period_ms"]["max"], json!(20.0), "{status}");
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn values_keep_their_type_through_the_model() {
    // A u64 past i64 is seeded and written back exactly.
    let config = config(&[], &[("stamp", "g_block.stamp")], json!({}));
    let rig = Rig::new(config, "");
    let stamp = rig.image.resolve("g_block.stamp").unwrap();
    let units = stamp
        .encode(&tiny_hil::symbols::Value::Uint(u64::MAX - 1))
        .unwrap();
    for (offset, unit) in units.units.iter().enumerate() {
        rig.memory.set(stamp.address + offset as u64, *unit);
    }
    rig.begin("", &[]).await.unwrap();
    let after: Vec<u64> = (0..units.units.len() as u64)
        .map(|offset| rig.memory.get(stamp.address + offset))
        .collect();
    assert_eq!(after, units.units);

    // A whole float into an integer output fails the first step, not a
    // later one.
    let rig = Rig::new(plant(), PLANT);
    let err = rig
        .begin("out = v * 4.0; v += 0.3;", &[])
        .await
        .unwrap_err();
    assert!(err.message.contains("is a float"), "{err}");

    // Numbers as text into a float var stay floats.
    rig.begin(PLANT, &[]).await.unwrap();
    rig.sim.set(&[(path("sim::v"), json!("0x10"))]).unwrap();
    assert_eq!(rig.get("sim::v"), json!({ "sim::v": 16.0 }));
}

#[tokio::test]
async fn a_set_cannot_name_a_value_and_its_member() {
    let rig = Rig::new(
        config(&[], &[], json!({ "pack": { "r": 0.05, "cells": 4 } })),
        "",
    );
    let err = rig
        .sim
        .set(&[
            (path("sim::pack"), json!({ "r": 1.0 })),
            (path("sim::pack.cells"), json!(5)),
        ])
        .unwrap_err();
    assert_eq!(err.kind, Kind::Request, "{err}");
    assert_eq!(
        rig.get("sim::pack"),
        json!({ "sim::pack.cells": 4, "sim::pack.r": 0.05 })
    );
}

#[test]
fn defaults_refuse_what_every_tick_overwrites() {
    let config = plant();
    let model = Model::new(&config, PLANT).unwrap();
    for name in ["sim::offset", "sim::t"] {
        let err = Sim::check_defaults(&config, &model, &[(path(name), json!(1))]).unwrap_err();
        assert_eq!(err.kind, Kind::Config, "{err}");
    }
    Sim::check_defaults(
        &config,
        &model,
        &[(path("sim::v"), json!(1)), (path("sim::out"), json!(1))],
    )
    .unwrap();
}

/// Memory and a probe that never answer, as DSLite still busy with a
/// command.
#[derive(Clone)]
struct Stuck;

impl Memory for Stuck {
    fn read(&self, _block: Block) -> Pending<Vec<u64>> {
        Box::pin(std::future::pending())
    }

    fn write(&self, _address: u64, _units: Vec<u64>) -> Pending<()> {
        Box::pin(std::future::pending())
    }
}

impl Probe for Stuck {
    fn is_halted(&self) -> Pending<bool> {
        Box::pin(std::future::pending())
    }
}

fn stuck(config: &SimConfig) -> Arc<Sim> {
    let image = Image::open(FIXTURE).unwrap();
    let plan = sim::check(&image, config).unwrap();
    let model = Model::new(config, "").unwrap();
    let scheduler = Scheduler::spawn(Stuck, Planner::for_image(&image), DEFAULT_LIMIT);
    Sim::new(config.clone(), plan, model, scheduler, Stuck)
}

#[tokio::test(start_paused = true)]
async fn a_tick_past_its_time_limit_reports_dslite_lost() {
    // A restart whose reads never answer fails as `lost`, which the daemon
    // exits on.
    let config = plant();
    let sim = stuck(&config);
    let paused = sim.pause().await;
    let err = sim
        .begin(&paused, Model::new(&config, PLANT).unwrap(), &[])
        .await
        .unwrap_err();
    assert_eq!(err.kind, Kind::Lost, "{err}");
    drop(paused);

    // A tick that never hears back stops the simulation and reports it,
    // since the daemon learns of it only through `lost`. With no bindings,
    // `begin` needs no memory and the tick waits on the probe.
    let config = SimConfig {
        inputs: BTreeMap::new(),
        outputs: BTreeMap::new(),
        ..plant()
    };
    let sim = stuck(&config);
    let paused = sim.pause().await;
    sim.begin(&paused, Model::new(&config, "").unwrap(), &[])
        .await
        .unwrap();
    sim.resume(paused);
    let lost = tokio::spawn({
        let sim = Arc::clone(&sim);
        async move { sim.lost().await }
    });
    assert!(!sim.is_lost());
    sim.tick().await;
    assert!(sim.is_lost());
    assert!(lost.await.unwrap().contains("took longer than"));
    assert_eq!(sim.status()["state"], "stopped");
}
