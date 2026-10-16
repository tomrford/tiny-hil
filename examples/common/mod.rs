//! Shared setup for the hardware examples: flag parsing and bringing up a
//! core. The daemon's session module will replace the bring-up.

use std::error::Error;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use tiny_hil::dslite::{Core, Debugger, Process};

/// Covers the program load and the run to `main` that follows it.
const LOAD_TIMEOUT: Duration = Duration::from_secs(60);

pub type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Prints an error readably instead of as `Debug`.
pub fn exit(name: &str, result: Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{name}: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Flags shared by the examples. `flags` lists the ones an example accepts
/// besides `--ccxml`, `--program`, `--core` and `--dslite`.
#[derive(Debug, Default)]
pub struct Args {
    pub ccxml: PathBuf,
    pub program: PathBuf,
    pub core: Option<String>,
    pub dslite: Option<PathBuf>,
    pub load: bool,
    pub write: bool,
    pub probe: Option<u64>,
    pub scratch: Option<u64>,
    pub toggle: Option<String>,
}

impl Args {
    pub fn parse(usage: &str, flags: &[&str]) -> Self {
        let fail = |message: String| -> ! {
            eprintln!("{message}\nusage: {usage}");
            std::process::exit(2)
        };
        let mut args = Self::default();
        let mut words = std::env::args().skip(1);
        while let Some(flag) = words.next() {
            let name = flag.trim_start_matches('-');
            let known =
                ["ccxml", "program", "core", "dslite"].contains(&name) || flags.contains(&name);
            if !known {
                fail(format!("unknown flag {flag}"));
            }
            match name {
                "load" => args.load = true,
                "write" => args.write = true,
                _ => {
                    let value = words
                        .next()
                        .unwrap_or_else(|| fail(format!("{flag} needs a value")));
                    let address = || {
                        parse_address(&value)
                            .unwrap_or_else(|| fail(format!("{flag}: bad address {value}")))
                    };
                    match name {
                        "ccxml" => args.ccxml = PathBuf::from(&value),
                        "program" => args.program = PathBuf::from(&value),
                        "core" => args.core = Some(value.clone()),
                        "dslite" => args.dslite = Some(PathBuf::from(&value)),
                        "probe" => args.probe = Some(address()),
                        "scratch" => args.scratch = Some(address()),
                        "toggle" => args.toggle = Some(value.clone()),
                        _ => unreachable!(),
                    }
                }
            }
        }
        if args.ccxml.as_os_str().is_empty() || args.program.as_os_str().is_empty() {
            fail("--ccxml and --program are required".to_owned());
        }
        args
    }
}

fn parse_address(text: &str) -> Option<u64> {
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

/// A connected core and what keeps it alive.
pub struct Target {
    pub process: Process,
    pub core: Core,
    /// Kept open: the core's session belongs to the root module.
    _root: Debugger,
}

impl Target {
    /// Starts DSLite, configures the target and connects the core, then
    /// loads the program (`--load`) or only its symbols. The core is left
    /// halted: at `main` after a load.
    pub async fn open(args: &Args) -> Result<Self> {
        let path = match &args.dslite {
            Some(path) => path.clone(),
            None => tiny_hil::dslite::locate()?,
        };
        let process = timed("start DSLite", Process::start(&path)).await?;
        let debugger = Debugger::connect(process.port()).await?;
        let version = debugger.version().await?;
        println!("DSLite {} at {}", version.version, path.display());
        let cores = timed("configure", debugger.configure(&args.ccxml)).await?;
        let name = match &args.core {
            Some(name) => name.clone(),
            None => cores
                .cores
                .first()
                .ok_or("target has no debug cores")?
                .clone(),
        };
        let core = debugger.open_core(&name).await?;
        timed("connect", core.connect()).await?;
        if args.load {
            // A load also runs to `main` (DSLite's AutoRunToLabelOnRestart)
            // and only returns once the core halts there.
            let load = tokio::time::timeout(LOAD_TIMEOUT, core.load_program(&args.program));
            match timed("load program, run to main", load).await {
                Ok(result) => result?,
                Err(_) => {
                    let secs = LOAD_TIMEOUT.as_secs();
                    return Err(format!("load did not halt at main within {secs} s").into());
                }
            }
        } else {
            timed("load symbols", core.load_symbols(&args.program)).await?;
        }
        if !core.is_halted().await? {
            core.halt().await?;
        }
        Ok(Self {
            process,
            core,
            _root: debugger,
        })
    }

    pub async fn close(self) -> Result<()> {
        let _ = self.core.disconnect().await;
        self.process.kill().await?;
        Ok(())
    }
}

/// Awaits a step and prints how long it took.
pub async fn timed<T, E>(
    label: &str,
    step: impl Future<Output = std::result::Result<T, E>>,
) -> std::result::Result<T, E> {
    let start = Instant::now();
    let result = step.await;
    println!("{label:<32} {:>9.1} ms", millis(start.elapsed()));
    result
}

pub fn millis(elapsed: Duration) -> f64 {
    elapsed.as_secs_f64() * 1000.0
}
