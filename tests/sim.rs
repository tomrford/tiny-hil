//! `[sim]` held against testdata/fixture.out (see tests/symbols.rs).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Map, json};
use tiny_hil::config::{Settings, SimConfig};
use tiny_hil::error::{Failure, Kind};
use tiny_hil::session;
use tiny_hil::sim::{self, SimPlan};
use tiny_hil::symbols::Image;

const FIXTURE: &str = "testdata/fixture.out";

fn fixture() -> Image {
    Image::open(FIXTURE).unwrap_or_else(|err| panic!("{FIXTURE}: {err}"))
}

fn config(inputs: &[(&str, &str)], outputs: &[(&str, &str)], vars: &[&str]) -> SimConfig {
    let table = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|&(name, path)| (name.to_owned(), path.to_owned()))
            .collect()
    };
    SimConfig {
        script: PathBuf::from("plant.rhai"),
        period: Duration::from_millis(20),
        max_dt: Duration::from_millis(100),
        inputs: table(inputs),
        outputs: table(outputs),
        vars: vars
            .iter()
            .map(|&name| (name.to_owned(), json!(0)))
            .collect(),
    }
}

fn check(
    inputs: &[(&str, &str)],
    outputs: &[(&str, &str)],
    vars: &[&str],
) -> Result<SimPlan, Failure> {
    sim::check(&fixture(), &config(inputs, outputs, vars))
}

/// The one problem a config has, as `start` would print it.
fn problem(inputs: &[(&str, &str)], outputs: &[(&str, &str)], vars: &[&str]) -> String {
    let err = check(inputs, outputs, vars).expect_err("config has a problem");
    assert_eq!(err.kind, Kind::Config, "{err}");
    assert!(err.errors.is_empty(), "{err:?}");
    err.message
}

#[test]
fn binds_any_fixed_address_scalar() {
    let plan = check(
        &[
            ("count", "g_block.count"),
            ("calls", "fixture_tick::s_calls"),
            ("table", "g_table[1]"),
            ("mode", "g_block.mode"),
        ],
        &[
            // The same path may be read and written.
            ("count_out", "g_block.count"),
            ("counter", "s_counter"),
            // Disjoint bitfields of one word.
            ("low", "g_block.bits.low"),
            ("mid", "g_block.bits.mid"),
            ("tag", "g_anon.tag"),
            ("raw", "g_anon.raw"),
        ],
        &["soc"],
    )
    .unwrap();
    let names = |bindings: &[sim::Binding]| -> Vec<(String, String)> {
        bindings
            .iter()
            .map(|binding| (binding.name.clone(), binding.scalar.path.clone()))
            .collect()
    };
    assert_eq!(
        names(&plan.inputs),
        [
            ("calls".to_owned(), "fixture_tick::s_calls".to_owned()),
            ("count".to_owned(), "g_block.count".to_owned()),
            ("mode".to_owned(), "g_block.mode".to_owned()),
            ("table".to_owned(), "g_table[1]".to_owned()),
        ]
    );
    assert_eq!(plan.outputs.len(), 6);
}

#[test]
fn names_must_be_free_identifiers() {
    for (name, expected) in [
        ("a$b", "a model name must start with a letter"),
        ("1x", "a model name must start with a letter"),
        ("_", "a model name must start with a letter"),
        ("_1x", "a model name must start with a letter"),
        ("", "a model name must start with a letter"),
        ("t", "reserved: tiny-hil sets it on every tick"),
        ("dt", "reserved: tiny-hil sets it on every tick"),
        ("let", "a Rhai keyword"),
        ("print", "a Rhai keyword"),
    ] {
        let message = problem(&[(name, "g_block.count")], &[], &[]);
        let expected = format!("[sim.inputs] {name}: {expected}");
        assert!(message.starts_with(&expected), "{message}");
    }
    assert!(
        check(
            &[
                ("_x1", "g_block.count"),
                ("exit", "g_plain.count"),
                ("global", "g_started"),
            ],
            &[],
            &[]
        )
        .is_ok()
    );

    for (inputs, outputs, vars, expected) in [
        (
            &[("x", "g_block.count")][..],
            &[("x", "g_plain.count")][..],
            &[][..],
            "[sim.outputs] x: already named in [sim.inputs]",
        ),
        (
            &[("x", "g_block.count")],
            &[],
            &["x"],
            "[sim.vars] x: already named in [sim.inputs]",
        ),
        (
            &[],
            &[("x", "g_block.count")],
            &["x"],
            "[sim.vars] x: already named in [sim.outputs]",
        ),
    ] {
        assert_eq!(problem(inputs, outputs, vars), expected);
    }
}

#[test]
fn bindings_must_be_writable_scalars() {
    for (inputs, outputs, expected) in [
        (
            &[("block", "g_block")][..],
            &[][..],
            "[sim.inputs] block: g_block: volatile block_t is not a scalar; bind each of its members on its own",
        ),
        (
            &[],
            &[("cal", "g_block.cal[0]")],
            "[sim.outputs] cal: g_block.cal[0]: cal_t is not a scalar",
        ),
        (
            &[("x", "g_missing")],
            &[],
            "[sim.inputs] x: no variable \"g_missing\"",
        ),
        (
            &[],
            &[("table", "g_table[0]")],
            "[sim.outputs] table: g_table[0] is const (const u16), so it cannot be written each tick",
        ),
    ] {
        let message = problem(inputs, outputs, &[]);
        assert!(message.starts_with(expected), "{message}");
    }
}

#[test]
fn outputs_own_their_bits() {
    for (a, b) in [
        ("g_block.count", "g_block.count"),
        // Union members alias each other.
        ("g_block.word.raw", "g_block.word.value"),
        // A bitfield inside a wider value, and a word inside a wider one.
        ("g_anon.raw", "g_anon.hi"),
        ("g_anon.raw", "g_anon.next"),
        ("g_anon.next", "g_anon.raw"),
    ] {
        let message = problem(&[], &[("a", a), ("b", b)], &[]);
        assert_eq!(
            message,
            format!("[sim.outputs] b: {b} shares bits with a ({a}): each output must own its bits"),
        );
    }
}

#[test]
fn every_problem_is_reported() {
    let err = check(
        &[("t", "g_block.count"), ("x", "g_block")],
        &[("y", "g_table[0]")],
        &[],
    )
    .unwrap_err();
    assert_eq!(err.kind, Kind::Config);
    assert_eq!(err.kind.exit_code(), 1);
    assert_eq!(err.message, "[sim] has 3 problems");
    let paths: Vec<&str> = err.errors.iter().map(|error| error.path.as_str()).collect();
    assert_eq!(paths, ["sim.inputs.t", "sim.inputs.x", "sim.outputs.y"]);
}

#[tokio::test]
async fn start_checks_sim_against_the_image_then_refuses_it() {
    let dir = std::env::temp_dir().join(format!("tiny-hil-sim-start-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dslite = dir.join("fake-dslite");
    let ccxml = dir.join("target.ccxml");
    let script = dir.join("plant.rhai");
    let program = std::path::absolute(FIXTURE).unwrap();
    for file in [&dslite, &ccxml, &script] {
        std::fs::write(file, "").unwrap();
    }

    // Hold the daemon lock to prove `start` checks and refuses `[sim]` before
    // touching or stopping any running daemon.
    let runtime_dir = dir.join("runtime");
    std::fs::create_dir_all(&runtime_dir).unwrap();
    let lock = std::fs::File::create(runtime_dir.join("daemon.lock")).unwrap();
    lock.try_lock().unwrap();

    let run_start = |sim_toml: &str| {
        let cfg = dir.join("tiny-hil.toml");
        std::fs::write(
            &cfg,
            format!(
                "[target]\nprogram = {:?}\nccxml = {:?}\n\n{sim_toml}",
                program.to_string_lossy(),
                ccxml.to_string_lossy(),
            ),
        )
        .unwrap();
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_tiny-hil"))
            .args(["--config", cfg.to_str().unwrap(), "start"])
            .env(tiny_hil::config::DSLITE_VAR, &dslite)
            .env(tiny_hil::daemon::RUNTIME_DIR_VAR, &runtime_dir)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };

    // Invalid binding fails at image check (`config`), before `unavailable`.
    let bad = run_start("[sim]\nscript = \"plant.rhai\"\n[sim.outputs]\ntable = \"g_table[0]\"\n");
    assert_eq!(bad["error"]["kind"], "config", "{bad}");
    assert!(
        bad["error"]["message"]
            .as_str()
            .unwrap()
            .contains("is const"),
        "{bad}"
    );

    // Valid `[sim]` passes file and image checks, then stops with `unavailable`.
    let valid =
        run_start("[sim]\nscript = \"plant.rhai\"\n[sim.outputs]\ncount = \"g_block.count\"\n");
    assert_eq!(valid["error"]["kind"], "unavailable", "{valid}");

    // `Session::start` itself enforces the same guard before spawning DSLite.
    let settings = Settings {
        file: None,
        dslite: Some(dslite),
        program,
        ccxml,
        core: None,
        run_to: "main".to_owned(),
        boot_timeout: Duration::from_secs(5),
        idle_timeout: Duration::from_secs(60),
        defaults: Map::new(),
        sim: Some(SimConfig {
            script,
            period: Duration::from_millis(20),
            max_dt: Duration::from_millis(100),
            inputs: BTreeMap::new(),
            outputs: BTreeMap::from([("count".to_owned(), "g_block.count".to_owned())]),
            vars: Map::new(),
        }),
    };
    let err = session::Session::start(settings, &|_| {})
        .await
        .unwrap_err();
    assert_eq!(err.kind, Kind::Unavailable);

    drop(lock);
    let _ = std::fs::remove_dir_all(&dir);
}
