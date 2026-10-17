//! `tiny-hil.toml`: the target, the daemon's idle timeout and the values
//! written after every restart.
//!
//! The file is found by searching upward from the working directory, or
//! named with `--config`. Paths in it are relative to the file; paths given
//! on the command line are relative to the working directory. The result is
//! [`Settings`], resolved once by the CLI and handed to the daemon, which
//! keeps it for its whole life.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{Failure, Kind};

pub const FILE_NAME: &str = "tiny-hil.toml";

/// How long a restart may take to reach `run_to`.
pub const DEFAULT_BOOT_TIMEOUT: Duration = Duration::from_secs(5);

/// Where a restart halts to write the defaults.
pub const DEFAULT_RUN_TO: &str = "main";

/// The environment variable naming the DSLite executable, behind `start
/// --dslite`. It is not searched for: installs can be anywhere, and a
/// toolchain manager such as mise can set the variable.
pub const DSLITE_VAR: &str = "TINY_HIL_DSLITE";

/// How long the daemon waits without a request before it exits.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Everything the daemon needs, with absolute paths.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// The file these came from, if any.
    pub file: Option<PathBuf>,
    /// DSLite, from `start --dslite` or [`DSLITE_VAR`]; only `start` needs
    /// it.
    pub dslite: Option<PathBuf>,
    pub program: PathBuf,
    pub ccxml: PathBuf,
    /// The core to debug: a full DSLite name or its last part, such as
    /// `C28xx_CPU1`. `None` takes the first C28x core.
    pub core: Option<String>,
    /// The function a restart runs to and halts at to write the defaults:
    /// `main`, or one called after the firmware's own initialisation.
    pub run_to: String,
    #[serde(with = "humantime_serde")]
    pub boot_timeout: Duration,
    #[serde(with = "humantime_serde")]
    pub idle_timeout: Duration,
    /// Path to value, as `set` takes them.
    pub defaults: Map<String, Value>,
}

/// Values from the command line that take the place of the file's.
#[derive(Clone, Debug, Default)]
pub struct Overrides {
    pub program: Option<PathBuf>,
    pub ccxml: Option<PathBuf>,
    pub dslite: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    target: Target,
    #[serde(default)]
    daemon: Daemon,
    #[serde(default)]
    defaults: toml::Table,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    program: Option<PathBuf>,
    ccxml: Option<PathBuf>,
    core: Option<String>,
    run_to: Option<String>,
    #[serde(default, with = "humantime_serde")]
    boot_timeout: Option<Duration>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Daemon {
    #[serde(default, with = "humantime_serde")]
    idle_timeout: Option<Duration>,
}

/// The nearest `tiny-hil.toml` in `dir` or a parent of it.
pub fn find(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .map(|dir| dir.join(FILE_NAME))
        .find(|file| file.is_file())
}

/// Resolves the settings: the named file or the nearest one, if any, with
/// the overrides on top. `cwd` anchors relative paths from the command line.
pub fn load(config: Option<&Path>, overrides: &Overrides, cwd: &Path) -> Result<Settings, Failure> {
    let file = match config {
        Some(path) => Some(cwd.join(path)),
        None => find(cwd),
    };
    let (parsed, base) = match &file {
        Some(path) => {
            let text = std::fs::read_to_string(path).map_err(|err| {
                Failure::new(Kind::Config, format!("reading {}: {err}", path.display()))
            })?;
            let parsed = parse(&text).map_err(|message| {
                Failure::new(Kind::Config, format!("{}: {message}", path.display()))
            })?;
            let base = path.parent().unwrap_or(cwd).to_owned();
            (parsed, base)
        }
        None => (File::default(), cwd.to_owned()),
    };
    let missing = |key: &str, flag: &str| {
        let source = file.as_ref().map_or_else(
            || format!("no {FILE_NAME} found from {}", cwd.display()),
            |file| file.display().to_string(),
        );
        Failure::new(
            Kind::Config,
            format!("no target {key}: set [target] {key} in {FILE_NAME} or pass {flag} ({source})"),
        )
    };
    let program = match (&overrides.program, parsed.target.program) {
        (Some(path), _) => cwd.join(path),
        (None, Some(path)) => base.join(path),
        (None, None) => return Err(missing("program", "--program")),
    };
    let ccxml = match (&overrides.ccxml, parsed.target.ccxml) {
        (Some(path), _) => cwd.join(path),
        (None, Some(path)) => base.join(path),
        (None, None) => return Err(missing("ccxml", "--ccxml")),
    };
    Ok(Settings {
        file: file.map(|file| absolute(&file)),
        dslite: overrides
            .dslite
            .as_ref()
            .map(|path| absolute(&cwd.join(path))),
        program: absolute(&program),
        ccxml: absolute(&ccxml),
        core: parsed.target.core,
        run_to: parsed
            .target
            .run_to
            .unwrap_or_else(|| DEFAULT_RUN_TO.to_owned()),
        boot_timeout: parsed.target.boot_timeout.unwrap_or(DEFAULT_BOOT_TIMEOUT),
        idle_timeout: parsed.daemon.idle_timeout.unwrap_or(DEFAULT_IDLE_TIMEOUT),
        defaults: defaults(parsed.defaults)?,
    })
}

impl Settings {
    /// Fails unless DSLite, the program and the target configuration exist.
    pub fn check_files(&self) -> Result<(), Failure> {
        let example = if cfg!(windows) {
            r"C:\ti\ccs2100\ccs\ccs_base\DebugServer\bin\DSLite.exe"
        } else {
            "/opt/ti/ccs2100/ccs/ccs_base/DebugServer/bin/DSLite"
        };
        match &self.dslite {
            None => {
                return Err(Failure::new(
                    Kind::Config,
                    format!(
                        "no DSLite: pass --dslite or set {DSLITE_VAR} to the DSLite of a CCS \
                         20 or later install, such as {example}"
                    ),
                ));
            }
            Some(path) if !path.is_file() => {
                return Err(Failure::new(
                    Kind::Config,
                    format!("DSLite: {} does not exist", path.display()),
                ));
            }
            Some(_) => {}
        }
        for path in [&self.program, &self.ccxml] {
            if !path.is_file() {
                return Err(Failure::new(
                    Kind::Config,
                    format!("{} does not exist", path.display()),
                ));
            }
        }
        Ok(())
    }
}

fn parse(text: &str) -> Result<File, String> {
    toml::from_str(text).map_err(|err| err.message().to_owned())
}

/// The `[defaults]` table as `set` values. A dotted key without quotes is a
/// nested table in TOML, so it is refused rather than guessed at.
fn defaults(table: toml::Table) -> Result<Map<String, Value>, Failure> {
    let mut values = Map::new();
    for (path, value) in table {
        let value = match value {
            toml::Value::Boolean(value) => Value::Bool(value),
            toml::Value::Integer(value) => Value::from(value),
            toml::Value::Float(value) => serde_json::Number::from_f64(value)
                .map_or_else(|| Value::String(value.to_string()), Value::Number),
            toml::Value::String(value) => Value::String(value),
            toml::Value::Table(table) => {
                let field = table.keys().next().map_or("field", String::as_str);
                return Err(Failure::new(
                    Kind::Config,
                    format!(
                        "[defaults] {path} is a table: quote each path whole, as \"{path}.{field}\" = ..."
                    ),
                ));
            }
            toml::Value::Array(_) | toml::Value::Datetime(_) => {
                return Err(Failure::new(
                    Kind::Config,
                    format!("[defaults] {path}: expected a number, boolean or enumerator name"),
                ));
            }
        };
        values.insert(path, value);
    }
    Ok(values)
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tiny-hil-config-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub/deeper")).unwrap();
        dir
    }

    #[test]
    fn loads_the_nearest_file_relative_to_itself() {
        let dir = temp();
        std::fs::write(
            dir.join(FILE_NAME),
            r#"
[target]
program = "build/app.out"
ccxml = "target.ccxml"
core = "C28xx_CPU1"
run_to = "app_ready"
boot_timeout = "2s"

[daemon]
idle_timeout = "1m"

[defaults]
"g_cfg.enable" = true
"g_cal.gain[2]" = 1.5
"motor.c::s_mode" = "MANUAL"
"g_count" = -3
"#,
        )
        .unwrap();
        let settings = load(None, &Overrides::default(), &dir.join("sub/deeper")).unwrap();
        assert_eq!(settings.file, Some(dir.join(FILE_NAME)));
        assert_eq!(settings.program, dir.join("build/app.out"));
        assert_eq!(settings.ccxml, dir.join("target.ccxml"));
        assert_eq!(settings.core.as_deref(), Some("C28xx_CPU1"));
        assert_eq!(settings.run_to, "app_ready");
        assert_eq!(settings.boot_timeout, Duration::from_secs(2));
        assert_eq!(settings.idle_timeout, Duration::from_secs(60));
        assert_eq!(
            Value::Object(settings.defaults),
            serde_json::json!({
                "g_cfg.enable": true,
                "g_cal.gain[2]": 1.5,
                "motor.c::s_mode": "MANUAL",
                "g_count": -3,
            })
        );

        // Overrides are relative to the working directory.
        let overrides = Overrides {
            program: Some("other.out".into()),
            ccxml: None,
            dslite: None,
        };
        let settings = load(None, &overrides, &dir.join("sub")).unwrap();
        assert_eq!(settings.program, dir.join("sub/other.out"));
        assert_eq!(settings.ccxml, dir.join("target.ccxml"));
    }

    #[test]
    fn works_without_a_file_given_both_paths() {
        let dir = temp();
        let overrides = Overrides {
            program: Some("a.out".into()),
            ccxml: Some("a.ccxml".into()),
            dslite: None,
        };
        let settings = load(None, &overrides, &dir.join("sub")).unwrap();
        assert_eq!(settings.file, None);
        assert_eq!(settings.program, dir.join("sub/a.out"));
        assert_eq!(settings.boot_timeout, DEFAULT_BOOT_TIMEOUT);
        assert_eq!(settings.run_to, DEFAULT_RUN_TO);
        assert!(settings.defaults.is_empty());

        let err = load(None, &Overrides::default(), &dir).unwrap_err();
        assert_eq!(err.kind, Kind::Config);
        assert!(err.message.contains("--program"), "{err}");
    }

    #[test]
    fn checks_dslite_first() {
        let dir = temp();
        for file in ["a.out", "a.ccxml", "DSLite"] {
            std::fs::write(dir.join(file), "").unwrap();
        }
        let overrides = Overrides {
            program: Some("a.out".into()),
            ccxml: Some("a.ccxml".into()),
            dslite: None,
        };
        let mut settings = load(None, &overrides, &dir).unwrap();
        for (dslite, expected) in [
            (None, "pass --dslite or set TINY_HIL_DSLITE"),
            (Some(dir.join("missing")), "does not exist"),
        ] {
            settings.dslite = dslite;
            let err = settings.check_files().unwrap_err();
            assert_eq!(err.kind, Kind::Config);
            assert!(err.message.contains(expected), "{err}");
        }
        settings.dslite = Some(dir.join("DSLite"));
        settings.check_files().unwrap();
    }

    #[test]
    fn rejects_unknown_keys_and_unquoted_paths() {
        for (text, expected) in [
            ("[target]\nprogam = \"a.out\"\n", "unknown field `progam`"),
            ("[sim]\nrate = 1\n", "unknown field `sim`"),
            (
                "[target]\nprogram = \"a\"\nccxml = \"b\"\n[defaults]\ng_cfg.enable = true\n",
                "quote each path whole, as \"g_cfg.enable\"",
            ),
            (
                "[target]\nprogram = \"a\"\nccxml = \"b\"\n[defaults]\n\"x\" = [1]\n",
                "expected a number",
            ),
        ] {
            let dir = temp();
            std::fs::write(dir.join(FILE_NAME), text).unwrap();
            let err = load(None, &Overrides::default(), &dir).unwrap_err();
            assert_eq!(err.kind, Kind::Config);
            assert!(err.message.contains(expected), "{text}: {err}");
        }
    }
}
