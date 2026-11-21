//! The command line. Every command prints one JSON document on stdout, on
//! success and on failure, and exits 0, 1 (a request that could not be
//! right) or 2 (one that could not be carried out). Only `--help` and
//! `--version` print text.

use std::ffi::OsString;
use std::path::PathBuf;

use serde_json::{Value as Json, json};
use usage_rs::{Args, Cli, Subcommands};

use crate::config::{self, Overrides};
use crate::daemon::{self, Request};
use crate::error::{Failure, Kind};
use crate::{session, signals};

/// Drive firmware on a C2000 target over its debug probe
#[derive(Debug, Cli)]
#[usage(bin = "tiny-hil", version = "0.1.0")]
pub struct TinyHil {
    /// Config file [default: tiny-hil.toml here or in a parent directory]
    #[usage(long, global, value_name = "FILE")]
    config: Option<PathBuf>,

    #[usage(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommands)]
enum Command {
    /// Start the daemon, stopping a running one: flash the image, reset, run to main, write the defaults, run
    Start(Start),
    /// Stop the daemon, leaving the target running
    Stop,
    /// Reset the target, run to main, write the defaults, run
    Restart,
    /// Show the configuration and the daemon's state
    Status,
    /// Read values by C path
    Get(Get),
    /// Write values from a JSON object of path to value
    Set(Set),
    /// Reserved for a later agent guide
    #[usage(hide)]
    Skill,
    /// Run the daemon (started by `start`)
    #[usage(name = "__daemon", hide)]
    Daemon(DaemonArgs),
}

#[derive(Debug, Args)]
struct Start {
    /// The program to flash, instead of [target] program
    #[usage(long, value_name = "FILE")]
    program: Option<PathBuf>,
    /// The target configuration, instead of [target] ccxml
    #[usage(long, value_name = "FILE")]
    ccxml: Option<PathBuf>,
    /// The DSLite executable of a CCS 20 or later install
    #[usage(long, env = "TINY_HIL_DSLITE", value_name = "FILE")]
    dslite: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct Get {
    /// Paths such as g_block.cal[2].gain, or one JSON array of them
    #[usage(value_name = "PATH")]
    paths: Vec<String>,
}

#[derive(Debug, Args)]
struct Set {
    /// A JSON object such as {"g_mode": "RUN", "g_gain": 1.5}
    #[usage(value_name = "JSON")]
    values: String,
}

#[derive(Debug, Args)]
struct DaemonArgs {
    /// The resolved settings, as JSON
    settings: String,
}

/// Runs the CLI and returns the process exit code.
pub fn main() -> i32 {
    let argv: Vec<OsString> = std::env::args_os().skip(1).collect();
    let cli = match TinyHil::embedded_outcome(&argv) {
        usage_rs::embedded::Outcome::Parsed(cli) => cli,
        usage_rs::embedded::Outcome::Exit(exit) if exit.code == 0 => {
            print!("{}", exit.text);
            return 0;
        }
        usage_rs::embedded::Outcome::Exit(exit) => {
            return fail(&Failure::new(Kind::Usage, strip_ansi(exit.text.trim())));
        }
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime");
    if let Command::Daemon(args) = cli.command {
        return runtime.block_on(run_daemon(&args.settings));
    }
    match runtime.block_on(run(cli)) {
        Ok(json) => {
            println!("{}", serde_json::to_string_pretty(&json).expect("JSON"));
            0
        }
        Err(failure) => fail(&failure),
    }
}

fn fail(failure: &Failure) -> i32 {
    let json = json!({ "error": failure });
    println!("{}", serde_json::to_string_pretty(&json).expect("JSON"));
    failure.kind.exit_code()
}

async fn run(cli: TinyHil) -> Result<Json, Failure> {
    let config = cli.config.as_deref();
    match cli.command {
        Command::Start(start) => {
            let overrides = Overrides {
                program: start.program,
                ccxml: start.ccxml,
                dslite: start.dslite,
            };
            let settings = config::load(config, &overrides, &cwd()?)?;
            // Everything that can fail without the probe fails here, before
            // a running daemon is stopped or a new one spawned.
            settings.check_files()?;
            session::check_image(&settings)?;
            daemon::start(&settings).await
        }
        Command::Stop => daemon::stop().await,
        Command::Restart => daemon::call_started(&Request::Restart).await,
        Command::Status => status(config).await,
        Command::Get(get) => {
            let paths = signals::parse_paths(&get.paths)?;
            daemon::call_started(&Request::Get { paths }).await
        }
        Command::Set(set) => {
            let values = signals::parse_values(&set.values)?;
            daemon::call_started(&Request::Set { values }).await
        }
        Command::Skill => Err(Failure::new(
            Kind::Unavailable,
            "`tiny-hil skill` is reserved for a later release",
        )),
        Command::Daemon(_) => unreachable!("handled before the runtime starts"),
    }
}

/// What `start` would use, and what the daemon is doing.
async fn status(config: Option<&std::path::Path>) -> Result<Json, Failure> {
    let overrides = Overrides {
        // Match `start` (usage_rs reads UTF-8 env vars and ignores non-UTF-8).
        dslite: std::env::var(config::DSLITE_VAR).ok().map(PathBuf::from),
        ..Overrides::default()
    };
    let settings = match config::load(config, &overrides, &cwd()?) {
        Ok(settings) => serde_json::to_value(settings).expect("settings serialise"),
        Err(failure) => json!({ "error": failure }),
    };
    let (runtime_dir, daemon) = match daemon::runtime_dir() {
        Ok(dir) => (json!(dir), daemon::status().await?),
        Err(failure) => (json!({ "error": failure }), Json::Null),
    };
    Ok(json!({
        "settings": settings,
        "runtime_dir": runtime_dir,
        "daemon": daemon,
    }))
}

async fn run_daemon(settings: &str) -> i32 {
    let settings = match serde_json::from_str(settings) {
        Ok(settings) => settings,
        Err(err) => {
            eprintln!("unreadable settings: {err}");
            return 2;
        }
    };
    match daemon::serve(settings).await {
        Ok(()) => 0,
        Err(failure) => {
            eprintln!("{failure}");
            failure.kind.exit_code()
        }
    }
}

fn cwd() -> Result<PathBuf, Failure> {
    std::env::current_dir().map_err(|err| {
        Failure::new(
            Kind::Config,
            format!("reading the working directory: {err}"),
        )
    })
}

/// Parse errors are rendered for a terminal; JSON wants plain text.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // CSI: ESC [ ... final byte in @..~
            if chars.next() == Some('[') {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}
