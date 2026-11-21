//! The Rhai model: one script, run top to bottom on every tick against a
//! scope that lives as long as the simulation.
//!
//! The scope holds `t` and `dt`, then each input, output and var by name.
//! Before a run the inputs, `t` and `dt` are set; after it the outputs are
//! read. A top-level `let` is local to one tick, like a C stack local: the
//! scope is rewound to the model's own names after every run. A `let` that
//! reuses a model name fails the tick, since what it assigned would be
//! dropped with it. Variables are strict, so a name the scope does not hold
//! fails when the script compiles, not on the first tick that reaches it.
//!
//! `print` and `debug` go to stderr, the daemon's log: the daemon's stdout
//! is `start`'s channel.
//!
//! Model values are addressed by `sim::` paths with the same steps as C
//! paths (`sim::curve[2]`, `sim::pack.r`). Reads expand arrays and maps into
//! their scalar members, as `get` does for C structs.

use rhai::{Dynamic, Engine, Scope};
use serde_json::{Map, Number, Value as Json};

use crate::config::SimConfig;
use crate::error::{Failure, Kind};
use crate::signals;
use crate::symbols::{Path, Repr, Scalar, Step, Value};

/// Rhai operations one tick may run, so that a runaway loop fails the
/// tick instead of stalling the daemon: well over what a plant needs,
/// and tens of milliseconds at most.
pub const MAX_OPERATIONS: u64 = 1_000_000;

/// The prefix that names a model value instead of a C variable.
pub const PREFIX: &str = "sim::";

/// A compiled script and its state.
pub struct Model {
    engine: Engine,
    ast: rhai::AST,
    scope: Scope<'static>,
    /// The scope's length with only the model's names in it.
    base: usize,
    /// The model's names: `t`, `dt`, inputs, outputs, vars.
    names: Vec<String>,
    inputs: Vec<String>,
    outputs: Vec<String>,
}

impl std::fmt::Debug for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Model").field("base", &self.base).finish()
    }
}

/// A model value: a name in the scope and steps into it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimPath {
    /// As given, `sim::` included.
    pub text: String,
    pub name: String,
    pub steps: Vec<Step>,
}

impl SimPath {
    /// The model path `text` names, if it starts with `sim::`.
    pub fn parse(text: &str) -> Option<Result<Self, Failure>> {
        let rest = text.strip_prefix(PREFIX)?;
        let parsed = rest
            .parse::<Path>()
            .map_err(|err| Failure::new(Kind::Request, err.to_string()))
            .and_then(|path| {
                if path.root.owners.is_empty() {
                    Ok(Self {
                        text: text.to_owned(),
                        name: path.root.name,
                        steps: path.steps,
                    })
                } else {
                    Err(Failure::new(
                        Kind::Request,
                        format!("{text}: a sim path is sim::name, with no other ::"),
                    ))
                }
            });
        Some(parsed)
    }
}

impl Model {
    /// Reads and compiles the script, with every value at its start: `t`
    /// and `dt` zero, inputs and outputs `()`, vars as configured.
    pub fn compile(config: &SimConfig) -> Result<Self, Failure> {
        let source = std::fs::read_to_string(&config.script).map_err(|err| {
            Failure::new(
                Kind::Config,
                format!("[sim] script: reading {}: {err}", config.script.display()),
            )
        })?;
        Self::new(config, &source).map_err(|mut failure| {
            failure.message = format!(
                "[sim] script {}: {}",
                config.script.display(),
                failure.message
            );
            failure
        })
    }

    /// Compiles `source` for `config`; see [`Model::compile`].
    pub fn new(config: &SimConfig, source: &str) -> Result<Self, Failure> {
        let mut engine = Engine::new();
        engine
            .set_strict_variables(true)
            .set_max_operations(MAX_OPERATIONS)
            .on_print(|text| eprintln!("sim: {text}"))
            .on_debug(|text, _, position| eprintln!("sim: {text} ({position})"));
        let mut scope = Scope::new();
        scope.push_dynamic("t", Dynamic::from_float(0.0));
        scope.push_dynamic("dt", Dynamic::from_float(0.0));
        for name in config.inputs.keys().chain(config.outputs.keys()) {
            scope.push_dynamic(name.as_str(), Dynamic::UNIT);
        }
        for (name, value) in &config.vars {
            scope.push_dynamic(name.as_str(), from_json(value));
        }
        let ast = engine
            .compile_with_scope(&scope, source)
            .map_err(|err| Failure::new(Kind::Config, err.to_string()))?;
        Ok(Self {
            engine,
            ast,
            base: scope.len(),
            names: scope.iter().map(|(name, ..)| name.to_owned()).collect(),
            scope,
            inputs: config.inputs.keys().cloned().collect(),
            outputs: config.outputs.keys().cloned().collect(),
        })
    }

    /// Runs the script once with `t`, `dt` and the inputs, in the order
    /// of `[sim.inputs]`, and returns the outputs in the order of
    /// `[sim.outputs]`.
    pub fn step(&mut self, t: f64, dt: f64, inputs: Vec<Dynamic>) -> Result<Vec<Dynamic>, String> {
        self.put("t", Dynamic::from_float(t));
        self.put("dt", Dynamic::from_float(dt));
        for (index, value) in inputs.into_iter().enumerate() {
            let name = self.inputs[index].clone();
            self.put(&name, value);
        }
        let result = self.engine.run_ast_with_scope(&mut self.scope, &self.ast);
        // The model's names are unique, so one seen twice was shadowed.
        let shadow = (self.scope.len() > self.base)
            .then(|| {
                self.names.iter().find(|own| {
                    self.scope
                        .iter_raw()
                        .filter(|(name, ..)| name == own)
                        .count()
                        > 1
                })
            })
            .flatten()
            .cloned();
        self.scope.rewind(self.base);
        result.map_err(|err| err.to_string())?;
        if let Some(name) = shadow {
            return Err(format!(
                "`let {name}` makes a new local each tick, and the value is dropped at the end \
                 of it: assign the model's {name} without `let`"
            ));
        }
        Ok(self.outputs.iter().map(|name| self.value(name)).collect())
    }

    /// Sets a model name's value, as the firmware's values before a tick.
    pub fn put(&mut self, name: &str, value: Dynamic) {
        if let Some(slot) = self.scope.get_mut(name) {
            *slot = value;
        }
    }

    /// The output names, in the order [`Model::step`] returns them.
    pub fn outputs(&self) -> &[String] {
        &self.outputs
    }

    fn value(&self, name: &str) -> Dynamic {
        self.scope
            .get(name)
            .map_or(Dynamic::UNIT, Dynamic::flatten_clone)
    }

    /// The scalars under `path`, as `get` returns them: path to value.
    pub fn get(&self, path: &SimPath) -> Result<Map<String, Json>, Failure> {
        let mut value = self.root(path)?;
        let mut text = format!("{PREFIX}{}", path.name);
        for step in &path.steps {
            value = match step {
                Step::Index(index) => value
                    .as_array_ref()
                    .ok()
                    .and_then(|array| array.get(*index as usize).cloned()),
                Step::Field(field) => value
                    .as_map_ref()
                    .ok()
                    .and_then(|map| map.get(field.as_str()).cloned()),
            }
            .ok_or_else(|| missing(path, &text, step))?;
            push_step(&mut text, step);
        }
        let mut values = Map::new();
        leaves(&text, &value, &mut values);
        Ok(values)
    }

    /// Checks that `path` names a value and converts `json` for it: a
    /// number for a float value is written as a float.
    pub fn prepare(&self, path: &SimPath, json: &Json) -> Result<Dynamic, Failure> {
        let mut current = self.root(path)?;
        let mut text = format!("{PREFIX}{}", path.name);
        for step in &path.steps {
            current = match step {
                Step::Index(index) => current
                    .as_array_ref()
                    .ok()
                    .and_then(|array| array.get(*index as usize).cloned()),
                Step::Field(field) => current
                    .as_map_ref()
                    .ok()
                    .and_then(|map| map.get(field.as_str()).cloned()),
            }
            .ok_or_else(|| missing(path, &text, step))?;
            push_step(&mut text, step);
        }
        if current.is_float() {
            let float = match signals::from_json(json) {
                Ok(Value::Float(value)) => Some(value),
                Ok(Value::Uint(value)) => Some(value as f64),
                Ok(Value::Int(value)) => Some(value as f64),
                _ => None,
            };
            if let Some(float) = float {
                return Ok(Dynamic::from_float(float));
            }
        }
        Ok(from_json(json))
    }

    /// Writes a value [`Model::prepare`] made for `path`.
    pub fn set(&mut self, path: &SimPath, value: Dynamic) {
        if let Some(slot) = self.scope.get_mut(&path.name) {
            assign(slot, &path.steps, value);
        }
    }

    fn root(&self, path: &SimPath) -> Result<Dynamic, Failure> {
        if !self.names.contains(&path.name) {
            return Err(Failure::new(
                Kind::NoVariable,
                format!(
                    "{}: the simulation has no {}; model values are t, dt and the names in \
                     [sim.inputs], [sim.outputs] and [sim.vars]",
                    path.text, path.name
                ),
            ));
        }
        Ok(self.value(&path.name))
    }
}

fn missing(path: &SimPath, at: &str, step: &Step) -> Failure {
    let what = match step {
        Step::Index(index) => format!("{at} has no element {index}"),
        Step::Field(field) => format!("{at} has no member {field}"),
    };
    Failure::new(Kind::NoVariable, format!("{}: {what}", path.text))
}

fn push_step(text: &mut String, step: &Step) {
    match step {
        Step::Index(index) => text.push_str(&format!("[{index}]")),
        Step::Field(field) => {
            text.push('.');
            text.push_str(field);
        }
    }
}

fn assign(slot: &mut Dynamic, steps: &[Step], value: Dynamic) {
    let Some((step, rest)) = steps.split_first() else {
        *slot = value;
        return;
    };
    match step {
        Step::Index(index) => {
            if let Ok(mut array) = slot.as_array_mut()
                && let Some(item) = array.get_mut(*index as usize)
            {
                assign(item, rest, value);
            }
        }
        Step::Field(field) => {
            if let Ok(mut map) = slot.as_map_mut()
                && let Some(item) = map.get_mut(field.as_str())
            {
                assign(item, rest, value);
            }
        }
    }
}

/// `value` under `path`, with arrays and maps expanded into their members.
/// An empty one is kept whole.
fn leaves(path: &str, value: &Dynamic, out: &mut Map<String, Json>) {
    if let Ok(array) = value.as_array_ref()
        && !array.is_empty()
    {
        for (index, item) in array.iter().enumerate() {
            leaves(&format!("{path}[{index}]"), item, out);
        }
    } else if let Ok(map) = value.as_map_ref()
        && !map.is_empty()
    {
        for (key, item) in map.iter() {
            leaves(&format!("{path}.{key}"), item, out);
        }
    } else {
        out.insert(path.to_owned(), to_json(value));
    }
}

/// A model value as JSON, in the form `get` prints C values: floats JSON
/// cannot hold as `"NaN"` or `"inf"`, `()` as `null`.
pub fn to_json(value: &Dynamic) -> Json {
    if let Ok(value) = value.as_bool() {
        Json::Bool(value)
    } else if let Ok(value) = value.as_int() {
        Json::from(value)
    } else if let Ok(value) = value.as_float() {
        Number::from_f64(value).map_or_else(|| Json::String(float_name(value)), Json::Number)
    } else if let Ok(value) = value.as_char() {
        Json::String(value.to_string())
    } else if value.is_string() {
        Json::String(value.clone().into_string().unwrap_or_default())
    } else if value.is_unit() {
        Json::Null
    } else if let Ok(array) = value.as_array_ref() {
        Json::Array(array.iter().map(to_json).collect())
    } else if let Ok(map) = value.as_map_ref() {
        Json::Object(
            map.iter()
                .map(|(key, value)| (key.to_string(), to_json(value)))
                .collect(),
        )
    } else {
        Json::String(format!("<{}>", value.type_name()))
    }
}

/// A JSON value as a model value. Integers that fit are integers.
pub fn from_json(json: &Json) -> Dynamic {
    match json {
        Json::Null => Dynamic::UNIT,
        Json::Bool(value) => Dynamic::from_bool(*value),
        Json::Number(number) => number.as_i64().map_or_else(
            || Dynamic::from_float(number.as_f64().unwrap_or(f64::NAN)),
            Dynamic::from_int,
        ),
        Json::String(text) => Dynamic::from(text.clone()),
        Json::Array(values) => Dynamic::from_array(values.iter().map(from_json).collect()),
        Json::Object(map) => Dynamic::from_map(
            map.iter()
                .map(|(key, value)| (key.as_str().into(), from_json(value)))
                .collect(),
        ),
    }
}

/// A firmware value as the model sees it: an integer, a float, a boolean,
/// or an enumerator's name. An integer past Rhai's `i64` is its decimal
/// text, which writes back exactly, where a float would round.
pub fn from_value(scalar: &Scalar, value: &Value) -> Dynamic {
    match value {
        Value::Bool(value) => Dynamic::from_bool(*value),
        Value::Int(value) => Dynamic::from_int(*value),
        Value::Uint(value) => i64::try_from(*value)
            .map_or_else(|_| Dynamic::from(value.to_string()), Dynamic::from_int),
        Value::Float(value) => Dynamic::from_float(match scalar.repr {
            // Shortest form for the width, so 1.1f is 1.1 as `get` reads it.
            Repr::Float32 => (*value as f32).to_string().parse().unwrap_or(*value),
            _ => *value,
        }),
        Value::Enum {
            name: Some(name), ..
        } => Dynamic::from(name.clone()),
        Value::Enum { value, name: None } => i64::try_from(*value)
            .map_or_else(|_| Dynamic::from(value.to_string()), Dynamic::from_int),
        Value::Name(name) => Dynamic::from(name.clone()),
    }
}

/// An output to write: what `set` accepts for a C value.
pub fn to_value(value: &Dynamic) -> Result<Value, String> {
    if let Ok(value) = value.as_bool() {
        Ok(Value::Bool(value))
    } else if let Ok(value) = value.as_int() {
        Ok(u64::try_from(value).map_or(Value::Int(value), Value::Uint))
    } else if let Ok(value) = value.as_float() {
        Ok(Value::Float(value))
    } else if value.is_string() || value.is_char() {
        let text = value.to_string();
        signals::from_json(&Json::String(text))
    } else if value.is_unit() {
        Err("() (never assigned)".to_owned())
    } else {
        Err(format!(
            "a {}, not a number, boolean or enumerator name",
            value.type_name()
        ))
    }
}

fn float_name(value: f64) -> String {
    if value.is_nan() {
        "NaN".to_owned()
    } else if value > 0.0 {
        "inf".to_owned()
    } else {
        "-inf".to_owned()
    }
}
