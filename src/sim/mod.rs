//! Simulation: a host-side model the daemon steps against the running
//! firmware, configured by `[sim]` in `tiny-hil.toml`.
//!
//! Each tick reads `[sim.inputs]` from the target, steps the model, and
//! writes `[sim.outputs]` back. The model sees each binding and each of
//! `[sim.vars]` as a variable of that name, plus `t` and `dt`. The model
//! is a Rhai script ([`model`]); [`runner`] ticks it against the target.
//!
//! [`check`] holds a `[sim]` table against the image before the probe is
//! touched. What it checks does not depend on the model's language:
//!
//! - Every model name is an identifier in C and in Rhai, is not `t` or
//!   `dt`, is not a Rhai keyword, and appears once across inputs, outputs
//!   and vars.
//! - Every binding's path is one scalar. Its range against the model's
//!   number types is left to the model.
//! - No output is `const`: it would be in flash, and every write would
//!   fail.
//! - No two outputs share a bit, so neither silently undoes the other.
//!   Disjoint bitfields of one word are fine, and an input may read what
//!   an output writes.

pub mod model;
pub mod runner;

pub use model::{Model, SimPath};
pub use runner::{Paused, Probe, Sim};

use crate::config::SimConfig;
use crate::error::{Failure, Kind, PathError};
use crate::symbols::{Image, Scalar, SymbolsError};

/// Names the model gets from tiny-hil on every tick: the time since the
/// simulation started and since the last tick, in seconds.
pub const RESERVED: &[&str] = &["t", "dt"];

/// Rhai 1.x keywords, keyword functions and words reserved for later
/// versions, none of which can name a variable. Checked here so a config
/// fails the same way whichever backend later runs it.
#[rustfmt::skip]
const KEYWORDS: &[&str] = &[
    // Keywords.
    "as", "break", "catch", "const", "continue", "do", "else", "export", "false", "fn", "for",
    "if", "import", "in", "is", "let", "loop", "private", "return", "switch", "this",
    "throw", "true", "try", "until", "while",
    // Keyword functions.
    "Fn", "call", "curry", "debug", "eval", "is_def_fn", "is_def_var", "is_shared", "print",
    "type_of",
    // Reserved.
    "async", "await", "case", "default", "go", "goto", "match", "module", "new", "nil",
    "null", "package", "protected", "public", "shared", "spawn", "static", "super", "sync",
    "thread", "use", "var", "void", "with", "yield",
];

/// A `[sim]` table resolved against the image.
#[derive(Clone, Debug, PartialEq)]
pub struct SimPlan {
    /// Read before each tick, by model name.
    pub inputs: Vec<Binding>,
    /// Written after each tick, by model name.
    pub outputs: Vec<Binding>,
}

/// A model variable and the firmware value it is bound to.
#[derive(Clone, Debug, PartialEq)]
pub struct Binding {
    pub name: String,
    pub scalar: Scalar,
}

/// Checks a `[sim]` table against the image, reporting every problem.
pub fn check(image: &Image, sim: &SimConfig) -> Result<SimPlan, Failure> {
    let mut errors = Vec::new();
    let mut fail = |section: &str, name: &str, message: String| {
        errors.push(PathError {
            path: format!("sim.{section}.{name}"),
            kind: Kind::Config,
            message: format!("[sim.{section}] {name}: {message}"),
        });
    };

    let mut seen: Vec<(&str, &str)> = Vec::new();
    let names = (sim.inputs.keys().map(|name| ("inputs", name)))
        .chain(sim.outputs.keys().map(|name| ("outputs", name)))
        .chain(sim.vars.keys().map(|name| ("vars", name)));
    for (section, name) in names {
        if let Some(problem) = name_problem(name) {
            fail(section, name, problem.to_owned());
        } else if let Some((first, _)) = seen.iter().find(|(_, seen)| *seen == name) {
            fail(section, name, format!("already named in [sim.{first}]"));
        }
        seen.push((section, name));
    }

    let mut resolve = |section: &str, name: &str, path: &str| {
        let scalar = image.resolve(path).map_err(|err| match err {
            SymbolsError::NotScalar { .. } => {
                format!("{err}; bind each of its members on its own")
            }
            err => err.to_string(),
        });
        scalar
            .map_err(|message| fail(section, name, message))
            .ok()
            .map(|scalar| Binding {
                name: name.to_owned(),
                scalar,
            })
    };
    let inputs: Vec<Binding> = (sim.inputs.iter())
        .filter_map(|(name, path)| resolve("inputs", name, path))
        .collect();
    let outputs: Vec<Binding> = (sim.outputs.iter())
        .filter_map(|(name, path)| resolve("outputs", name, path))
        .collect();

    for (index, output) in outputs.iter().enumerate() {
        let scalar = &output.scalar;
        if scalar.is_const {
            fail(
                "outputs",
                &output.name,
                format!(
                    "{} is const ({}), so it cannot be written each tick",
                    scalar.path, scalar.type_name
                ),
            );
        }
        if let Some(other) = outputs[..index]
            .iter()
            .find(|other| overlap(&other.scalar, scalar))
        {
            fail(
                "outputs",
                &output.name,
                format!(
                    "{} shares bits with {} ({}): each output must own its bits",
                    scalar.path, other.name, other.scalar.path
                ),
            );
        }
    }

    match errors.len() {
        0 => Ok(SimPlan { inputs, outputs }),
        1 => Err(Failure::new(Kind::Config, errors.remove(0).message)),
        count => Err(Failure {
            kind: Kind::Config,
            message: format!("[sim] has {count} problems"),
            errors,
            written: Vec::new(),
            values: None,
        }),
    }
}

/// Why `name` cannot name a model variable, if it cannot.
///
/// Rhai requires at least one ASCII letter and no digit before the first
/// letter (`_*[A-Za-z][A-Za-z0-9_]*`), which is also a valid C identifier.
fn name_problem(name: &str) -> Option<&'static str> {
    let rest = name.trim_start_matches('_');
    let identifier = rest
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && rest.chars().all(|c| c == '_' || c.is_ascii_alphanumeric());
    if !identifier {
        Some(
            "a model name must start with a letter (optionally after _) and use only letters, digits or _",
        )
    } else if RESERVED.contains(&name) {
        Some("reserved: tiny-hil sets it on every tick")
    } else if KEYWORDS.contains(&name) {
        Some("a Rhai keyword")
    } else {
        None
    }
}

/// Whether two scalars own any bit in common.
fn overlap(a: &Scalar, b: &Scalar) -> bool {
    let (a_mask, b_mask) = (a.mask(), b.mask());
    a_mask.iter().enumerate().any(|(offset, a_bits)| {
        a.address
            .checked_add(offset as u64)
            .and_then(|address| address.checked_sub(b.address))
            .and_then(|b_offset| usize::try_from(b_offset).ok())
            .and_then(|b_offset| b_mask.get(b_offset))
            .is_some_and(|b_bits| a_bits & b_bits != 0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords_are_the_ones_rhai_refuses() {
        let engine = rhai::Engine::new();
        let refused = |name: &str| engine.compile(format!("let {name} = 0;")).is_err();
        for keyword in KEYWORDS {
            assert!(refused(keyword), "Rhai takes {keyword} as a variable name");
        }
        for name in ["soc", "_x1", "global", "fn_", "Fn_", "v_bus", "letx"] {
            assert!(!refused(name), "Rhai refuses {name}");
            assert_eq!(name_problem(name), None, "{name}");
        }
    }

    #[test]
    fn overlap_handles_u64_max_address_without_overflow() {
        let image = Image::open("testdata/fixture.out").unwrap();
        let mut high = image.resolve("g_block.count").unwrap();
        let mut other = image.resolve("g_plain.count").unwrap();
        high.address = u64::MAX;
        other.address = 0x1000;
        assert!(!overlap(&high, &other));
        assert!(overlap(&high, &high));
    }
}
