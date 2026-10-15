//! Typed commands for the root module and for cores.

use std::path::Path;

use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Connection, DsliteError, NO_ARGS};

/// The DSLite root module: target configuration and core lookup.
#[derive(Clone, Debug)]
pub struct Debugger {
    connection: Connection,
}

/// The DSLite build.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Version {
    pub version: String,
    pub major: u32,
    pub minor: u32,
    pub revision: u32,
    pub build: u32,
}

/// The cores of a configured target by full name, such as
/// `Texas Instruments XDS110 USB Debug Probe_0/C28xx_CPU1`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct Cores {
    pub cores: Vec<String>,
    pub non_debug_cores: Vec<String>,
}

impl Debugger {
    pub async fn connect(port: u16) -> Result<Self, DsliteError> {
        Ok(Self {
            connection: Connection::connect(port, None).await?,
        })
    }

    /// The root connection, for commands without a typed wrapper.
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    /// Fails on releases without the scripting API (before CCS 20).
    pub async fn version(&self) -> Result<Version, DsliteError> {
        self.connection.call("scripting.versionInfo", NO_ARGS).await
    }

    /// Loads a target configuration (`.ccxml`) and returns its cores.
    pub async fn configure(&self, ccxml: &Path) -> Result<Cores, DsliteError> {
        self.connection
            .call("scripting.configure", (absolute(ccxml)?,))
            .await
    }

    pub async fn deconfigure(&self) -> Result<(), DsliteError> {
        let _: IgnoredAny = self
            .connection
            .call("scripting.deconfigure", NO_ARGS)
            .await?;
        Ok(())
    }

    /// Opens a session with the configured core whose full name equals or
    /// ends with `/name`.
    pub async fn open_core(&self, name: &str) -> Result<Core, DsliteError> {
        let cores: Cores = self.connection.call("scripting.listCores", NO_ARGS).await?;
        let full = cores
            .cores
            .iter()
            .chain(&cores.non_debug_cores)
            .find(|core| *core == name || core.ends_with(&format!("/{name}")))
            .ok_or_else(|| DsliteError::NoCore {
                name: name.to_owned(),
                cores: cores.cores.clone(),
            })?;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Module {
            port: u16,
            sub_protocol: String,
        }
        let module: Module = self.connection.call("createSubModule", (full,)).await?;
        Ok(Core {
            name: full.clone(),
            connection: Connection::connect(module.port, Some(&module.sub_protocol)).await?,
        })
    }
}

/// A debug session with one core. Addresses are in the target's addressable
/// units (16-bit words on C28x); a `bit_size` of `None` uses the target word
/// size.
#[derive(Clone, Debug)]
pub struct Core {
    name: String,
    connection: Connection,
}

impl Core {
    /// The full core name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The core connection, for commands without a typed wrapper.
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    async fn command(&self, command: &str, args: impl Serialize) -> Result<(), DsliteError> {
        let _: IgnoredAny = self
            .connection
            .call(&format!("scripting.{command}"), args)
            .await?;
        Ok(())
    }

    pub async fn connect(&self) -> Result<(), DsliteError> {
        self.command("target.connect", NO_ARGS).await
    }

    pub async fn disconnect(&self) -> Result<(), DsliteError> {
        self.command("target.disconnect", NO_ARGS).await
    }

    /// Resets the core with the default reset type.
    pub async fn reset(&self) -> Result<(), DsliteError> {
        self.command("target.reset", NO_ARGS).await
    }

    /// Sets the program counter to the loaded program's entry point.
    pub async fn restart(&self) -> Result<(), DsliteError> {
        self.command("target.restart", NO_ARGS).await
    }

    /// Resumes the core and returns once it is running.
    pub async fn run(&self) -> Result<(), DsliteError> {
        // false: return at once rather than wait for the next halt.
        self.command("target.run", (false,)).await
    }

    pub async fn halt(&self) -> Result<(), DsliteError> {
        self.command("target.halt", NO_ARGS).await
    }

    pub async fn is_halted(&self) -> Result<bool, DsliteError> {
        self.connection
            .call("scripting.target.isHalted", NO_ARGS)
            .await
    }

    /// Loads an executable (programming flash where needed) and its symbols,
    /// leaving the core halted at the entry point.
    pub async fn load_program(&self, path: &Path) -> Result<(), DsliteError> {
        self.command("memory.loadProgram", (absolute(path)?,)).await
    }

    /// Replaces DSLite's symbols with those of an executable without touching
    /// target memory.
    pub async fn load_symbols(&self, path: &Path) -> Result<(), DsliteError> {
        self.command("symbols.load", (absolute(path)?,)).await
    }

    /// Evaluates a debugger expression. Only for cross-checks: DSLite never
    /// answers for float-typed expressions.
    pub async fn evaluate(&self, expression: &str) -> Result<Value, DsliteError> {
        self.connection
            .call("scripting.expressions.evaluate", (expression,))
            .await
    }

    /// Reads `count` values of `bit_size` bits starting at `address`.
    pub async fn read(
        &self,
        address: u64,
        count: usize,
        bit_size: Option<u32>,
    ) -> Result<Vec<u64>, DsliteError> {
        self.connection
            .call("scripting.memory.read", (address, count, bit_size))
            .await
    }

    pub async fn read_one(&self, address: u64, bit_size: Option<u32>) -> Result<u64, DsliteError> {
        self.connection
            .call("scripting.memory.readOne", (address, bit_size))
            .await
    }

    /// Writes values of `bit_size` bits starting at `address`.
    pub async fn write(
        &self,
        address: u64,
        values: &[u64],
        bit_size: Option<u32>,
    ) -> Result<(), DsliteError> {
        self.command("memory.write", (address, values, bit_size))
            .await
    }

    /// Sets a debugger setting, such as `AllowInterruptsWhenHalted`.
    pub async fn set_setting(&self, id: &str, value: impl Serialize) -> Result<(), DsliteError> {
        self.command("settings.set", (id, value)).await
    }
}

/// DSLite runs in its own directory, so paths are made absolute here.
fn absolute(path: &Path) -> Result<String, DsliteError> {
    let path = std::path::absolute(path).map_err(|source| DsliteError::Io {
        context: format!("resolving {}", path.display()),
        source,
    })?;
    Ok(path.to_string_lossy().into_owned())
}
