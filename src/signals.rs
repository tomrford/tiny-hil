//! Reading and writing the firmware's variables by name, as JSON.
//!
//! `get` takes paths and answers with an object of path to value, in the
//! order asked, with a struct or array expanded into its scalar members.
//! `set` takes the same shape of object. A value reads back in the form a
//! write accepts: numbers and booleans as such, an enum as its enumerator's
//! name, and a float that JSON cannot hold (`NaN`, `inf`) as a string.

use std::collections::HashSet;

use futures_util::future::join_all;
use serde_json::{Map, Number, Value as Json};

use crate::error::{Failure, Kind, PathError};
use crate::plan::Block;
use crate::scheduler::{Priority, Scheduler};
use crate::symbols::{Image, Repr, Scalar, Value, Write};

/// The image's variables over a running scheduler.
#[derive(Debug)]
pub struct Signals {
    image: Image,
    scheduler: Scheduler,
}

impl Signals {
    pub fn new(image: Image, scheduler: Scheduler) -> Self {
        Self { image, scheduler }
    }

    pub fn image(&self) -> &Image {
        &self.image
    }

    /// Reads every scalar under `paths` in one batch.
    pub async fn get(&self, paths: &[String]) -> Result<Map<String, Json>, Failure> {
        let scalars = scalars(&self.image, paths)?;
        let blocks = scalars
            .iter()
            .map(|scalar| Block::new(scalar.address, scalar.units))
            .collect();
        let units = self
            .scheduler
            .read_partial(Priority::Interactive, blocks)
            .await?;
        let mut values = Map::new();
        let mut errors = Vec::new();
        for (scalar, units) in scalars.iter().zip(units) {
            match units {
                Ok(units) => {
                    let value = scalar.decode(&units)?;
                    values.insert(scalar.path.clone(), to_json(scalar, &value));
                }
                Err(err) => errors.push(PathError {
                    path: scalar.path.clone(),
                    kind: Kind::Target,
                    message: err.to_string(),
                }),
            }
        }
        if errors.is_empty() {
            return Ok(values);
        }
        Err(Failure {
            kind: Kind::Target,
            message: if scalars.len() == 1 {
                errors[0].message.clone()
            } else {
                format!(
                    "failed to read {} of {} firmware values",
                    errors.len(),
                    scalars.len()
                )
            },
            errors,
            values: Some(Box::new(values)),
            written: Vec::new(),
        })
    }

    /// Writes values already checked by [`encode`], each as its own access.
    /// They are submitted together, so the scheduler still plans them into
    /// shared requests, but each value is written or fails on its own. A
    /// failure lists the paths written and those not, in the order given.
    ///
    /// They are submitted by address, so the scheduler, which sends the
    /// oldest access's run first, writes them in increasing address order
    /// whatever order they came in: firmware can put a flag or counter after
    /// the data it guards.
    pub async fn set(&self, writes: Vec<(String, Write)>) -> Result<(), Failure> {
        let count = writes.len();
        let mut writes: Vec<(usize, (String, Write))> = writes.into_iter().enumerate().collect();
        writes.sort_by_key(|(_, (_, write))| write.address);
        let pending = writes.into_iter().map(|(index, (path, write))| {
            let done = self.scheduler.write(Priority::Interactive, vec![write]);
            async move { (index, path, done.await) }
        });
        let mut results = join_all(pending).await;
        results.sort_by_key(|(index, ..)| *index);
        let mut written = Vec::new();
        let mut errors = Vec::new();
        for (_, path, result) in results {
            match result {
                Ok(()) => written.push(path),
                Err(err) => errors.push(PathError {
                    path,
                    kind: Kind::Target,
                    message: err.to_string(),
                }),
            }
        }
        if errors.is_empty() {
            return Ok(());
        }
        Err(Failure {
            kind: Kind::Target,
            message: if count == 1 {
                format!("failed to write {}", errors[0].path)
            } else {
                format!(
                    "failed to write {} of {count} firmware values",
                    errors.len()
                )
            },
            errors,
            written,
            values: None,
        })
    }
}

/// The scalars under `paths`, each once, in the order asked. Every path
/// that fails is reported.
pub fn scalars(image: &Image, paths: &[String]) -> Result<Vec<Scalar>, Failure> {
    let mut scalars: Vec<Scalar> = Vec::new();
    let mut seen = HashSet::new();
    let mut errors = Vec::new();
    for path in paths {
        let leaves = image.leaves(path).and_then(|leaves| {
            leaves
                .iter()
                .map(|leaf| image.scalar(leaf))
                .collect::<Result<Vec<_>, _>>()
        });
        match leaves {
            Ok(leaves) => {
                for leaf in leaves {
                    if seen.insert(leaf.path.clone()) {
                        scalars.push(leaf);
                    }
                }
            }
            Err(err) => errors.push(PathError::new(path, &err)),
        }
    }
    if errors.is_empty() {
        Ok(scalars)
    } else {
        Err(Failure::batch(errors))
    }
}

/// Checks and encodes every value of a `set` object, with its path.
/// Nothing is written unless all of them fit.
pub fn encode(image: &Image, values: &Map<String, Json>) -> Result<Vec<(String, Write)>, Failure> {
    let mut writes = Vec::new();
    let mut errors = Vec::new();
    for (path, json) in values {
        let write = image.resolve(path).and_then(|scalar| {
            let value =
                from_json(json).map_err(|reason| crate::symbols::SymbolsError::Mismatch {
                    path: path.clone(),
                    ty: scalar.type_name.clone(),
                    value: reason,
                })?;
            scalar.encode(&value)
        });
        match write {
            Ok(write) => writes.push((path.clone(), write)),
            Err(err) => errors.push(PathError::new(path, &err)),
        }
    }
    if errors.is_empty() {
        Ok(writes)
    } else {
        Err(Failure::batch(errors))
    }
}

/// The paths a `get` names: arguments as given, or one argument holding a
/// JSON array of them. A path never starts with `[`.
pub fn parse_paths(args: &[String]) -> Result<Vec<String>, Failure> {
    match args {
        [] => Err(Failure::new(Kind::Usage, "get needs at least one path")),
        [json] if json.trim_start().starts_with('[') => serde_json::from_str(json).map_err(|err| {
            Failure::new(
                Kind::Request,
                format!("expected a JSON array of paths: {err}"),
            )
        }),
        paths => Ok(paths.to_vec()),
    }
}

/// The object a `set` takes.
pub fn parse_values(arg: &str) -> Result<Map<String, Json>, Failure> {
    serde_json::from_str(arg).map_err(|err| {
        Failure::new(
            Kind::Request,
            format!("expected a JSON object of path to value: {err}"),
        )
    })
}

/// A decoded value as JSON. Floats print in their shortest exact form for
/// their width, so `1.1f` reads as `1.1`.
pub fn to_json(scalar: &Scalar, value: &Value) -> Json {
    match *value {
        Value::Bool(value) => Json::Bool(value),
        Value::Int(value) => Json::from(value),
        Value::Uint(value) => Json::from(value),
        Value::Float(value) => {
            let shortest = match scalar.repr {
                Repr::Float32 => (value as f32).to_string().parse().unwrap_or(value),
                _ => value,
            };
            Number::from_f64(shortest).map_or_else(|| Json::String(float_name(value)), Json::Number)
        }
        Value::Enum {
            name: Some(ref name),
            ..
        } => Json::String(name.clone()),
        Value::Enum { value, name: None } => i64::try_from(value)
            .map(Json::from)
            .or_else(|_| u64::try_from(value).map(Json::from))
            .unwrap_or_else(|_| Json::String(value.to_string())),
        Value::Name(ref name) => Json::String(name.clone()),
    }
}

/// A JSON value to write. A string is a number written as text (`"0x8000"`,
/// `"NaN"`, `"-inf"`) or else an enumerator name.
pub fn from_json(json: &Json) -> Result<Value, String> {
    match json {
        Json::Bool(value) => Ok(Value::Bool(*value)),
        Json::Number(number) => Ok(number
            .as_u64()
            .map(Value::Uint)
            .or_else(|| number.as_i64().map(Value::Int))
            .or_else(|| number.as_f64().map(Value::Float))
            .expect("a JSON number is u64, i64 or f64")),
        Json::String(text) => Ok(number(text).unwrap_or_else(|| Value::Name(text.clone()))),
        Json::Null | Json::Array(_) | Json::Object(_) => Err(json.to_string()),
    }
}

fn number(text: &str) -> Option<Value> {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let radix = [("0x", 16), ("0X", 16), ("0b", 2), ("0B", 2)]
        .iter()
        .find_map(|(prefix, radix)| digits.strip_prefix(prefix).map(|rest| (rest, *radix)));
    if let Some((rest, radix)) = radix {
        let magnitude = u64::from_str_radix(&rest.replace('_', ""), radix).ok()?;
        return if negative {
            i64::try_from(i128::from(magnitude).checked_neg()?)
                .ok()
                .map(Value::Int)
        } else {
            Some(Value::Uint(magnitude))
        };
    }
    if let Ok(value) = text.parse::<u64>() {
        return Some(Value::Uint(value));
    }
    if let Ok(value) = text.parse::<i64>() {
        return Some(Value::Int(value));
    }
    match text {
        "NaN" | "nan" => Some(Value::Float(f64::NAN)),
        "inf" | "+inf" | "infinity" => Some(Value::Float(f64::INFINITY)),
        "-inf" | "-infinity" => Some(Value::Float(f64::NEG_INFINITY)),
        _ if text.starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '.') => {
            text.parse().ok().map(Value::Float)
        }
        _ => None,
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strings_are_numbers_or_names() {
        let cases = [
            (json!(true), Value::Bool(true)),
            (json!(7), Value::Uint(7)),
            (json!(-7), Value::Int(-7)),
            (json!(1.5), Value::Float(1.5)),
            (json!("0x8000"), Value::Uint(0x8000)),
            (json!("-0x10"), Value::Int(-16)),
            (json!("0b101"), Value::Uint(5)),
            (json!("12"), Value::Uint(12)),
            (json!("-2.5"), Value::Float(-2.5)),
            (json!("-inf"), Value::Float(f64::NEG_INFINITY)),
            (json!("RUN"), Value::Name("RUN".to_owned())),
            (json!("0xZZ"), Value::Name("0xZZ".to_owned())),
        ];
        for (json, expected) in cases {
            assert_eq!(from_json(&json).unwrap(), expected, "{json}");
        }
        assert!(matches!(from_json(&json!("NaN")), Ok(Value::Float(v)) if v.is_nan()));
        assert!(from_json(&json!(null)).is_err());
        assert!(from_json(&json!([1])).is_err());
    }

    #[test]
    fn scalars_keep_the_first_of_each_leaf_in_order() {
        let image = Image::open("testdata/fixture.out").unwrap();
        let paths = ["g_shared.offset", "g_shared", "g_shared.gain"].map(str::to_owned);
        let scalars = scalars(&image, &paths).unwrap();
        let paths: Vec<_> = scalars.iter().map(|scalar| scalar.path.as_str()).collect();
        assert_eq!(paths, ["g_shared.offset", "g_shared.gain"]);
    }

    #[test]
    fn paths_are_arguments_or_one_json_array() {
        let args = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            parse_paths(&args(&["a", "b.c[2]"])).unwrap(),
            ["a", "b.c[2]"]
        );
        assert_eq!(parse_paths(&args(&[r#"["a", "b"]"#])).unwrap(), ["a", "b"]);
        assert_eq!(
            parse_paths(&args(&["[1]"])).unwrap_err().kind,
            Kind::Request
        );
        assert_eq!(parse_paths(&[]).unwrap_err().kind, Kind::Usage);
        assert_eq!(parse_values("[]").unwrap_err().kind, Kind::Request);
    }
}
