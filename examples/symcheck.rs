//! Cross-checks the symbols module against DSLite's own expression evaluator
//! on a real target: for every scalar leaf of every global and file static
//! it compares address and size, then compares values decoded from raw
//! memory with DSLite's typed evaluation.
//!
//!     cargo run --example symcheck -- --ccxml board.ccxml --program app.out
//!         [--core CPU1] [--dslite path] [--load] [--write]
//!
//! `--load` loads the program first (use a RAM-resident build, such as the
//! fixture, to leave flash alone). `--write` also writes test patterns to
//! integer leaves and checks that DSLite reads back what `encode` produced;
//! only use it on a disposable image.
//!
//! Function statics are not checked: DSLite only evaluates them while halted
//! in their function. Float values are not checked: DSLite 21.0 never answers
//! `scripting.expressions.evaluate` for floats.

mod common;

use std::process::ExitCode;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::stream;
use serde_json::Value as Json;
use tiny_hil::dslite::{Core, DsliteError};
use tiny_hil::symbols::{Image, Location, Repr, Scope, Value, Variable};

use common::{Args, Result, Target};

/// Concurrent evaluations; DSLite has crashed under many abandoned ones.
const PIPELINE: usize = 32;
const EVALUATE_TIMEOUT: Duration = Duration::from_secs(5);
const REPORT_LIMIT: usize = 10;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args = Args::parse(
        "symcheck --ccxml F --program F [--core C] [--dslite F] [--load] [--write]",
        &["load", "write"],
    );
    common::exit("symcheck", run(&args).await)
}

async fn run(args: &Args) -> Result<()> {
    let image = Image::open(&args.program)?;
    let mut leaves = Vec::new();
    let mut function_scope = 0;
    for variable in &image.variables {
        match (&variable.scope, &variable.ty) {
            (_, Err(_)) => {}
            (Scope::Function { .. }, _) => function_scope += 1,
            _ => {
                for leaf in image.leaves(&variable.qualified_name)? {
                    let expression = expression(variable, &leaf.path);
                    leaves.push((leaf, expression));
                }
            }
        }
    }
    let unsupported = image.variables.iter().filter(|v| v.ty.is_err()).count();
    println!(
        "{} variables ({function_scope} function-scope and {unsupported} unsupported not checked), {} scalar leaves",
        image.variables.len(),
        leaves.len()
    );

    let target = Target::open(args).await?;
    let layout_failures = layout(&target.core, &image, &leaves).await;
    let value_failures = values(&target.core, &image, &leaves, args.write).await?;
    target.close().await?;
    if layout_failures + value_failures > 0 {
        return Err(
            format!("{layout_failures} layout and {value_failures} value mismatches").into(),
        );
    }
    Ok(())
}

/// The DSLite form of a leaf path. File statics use DSLite's scoped form,
/// `'file.c'::name`.
fn expression(variable: &Variable, path: &str) -> String {
    let members = &path[variable.qualified_name.len()..];
    match &variable.scope {
        Scope::File { file } => {
            let base = file.rsplit('/').next().unwrap_or(file);
            format!("'{base}'::{}{members}", variable.name)
        }
        _ => format!("{}{members}", variable.name),
    }
}

/// Addresses and sizes, pipelined. DSLite cannot take the address of a
/// bitfield, so bitfields are covered by the value checks instead.
async fn layout(core: &Core, image: &Image, leaves: &[(Location, String)]) -> usize {
    let start = Instant::now();
    let checks = leaves.iter().filter(|(leaf, _)| leaf.bits.is_none());
    let answers: Vec<_> = stream::iter(checks)
        .map(|(leaf, expression)| async move {
            let address = evaluate(core, &format!("&({expression})")).await;
            let size = evaluate(core, &format!("sizeof({expression})")).await;
            (leaf, address, size)
        })
        .buffered(PIPELINE)
        .collect()
        .await;
    let mut failures = 0;
    for (leaf, address, size) in &answers {
        let want = (leaf.address, image.ty(leaf.ty).size);
        let got = (
            address.as_ref().ok().and_then(integer),
            size.as_ref().ok().and_then(integer),
        );
        if got != (Some(i128::from(want.0)), Some(i128::from(want.1))) {
            failures += 1;
            report(
                failures,
                "layout",
                &leaf.path,
                format!(
                    "symbols {:#x}/{}, dslite {address:?}/{size:?}",
                    want.0, want.1
                ),
            );
        }
    }
    println!(
        "layout: {}/{} match in {:.0} ms",
        answers.len() - failures,
        answers.len(),
        common::millis(start.elapsed())
    );
    failures
}

/// Values, one at a time: the target is halted, so memory is stable.
async fn values(
    core: &Core,
    image: &Image,
    leaves: &[(Location, String)],
    write: bool,
) -> Result<usize> {
    let bits = Some(image.unit_bits);
    let (mut matched, mut failures) = (0, 0);
    for (leaf, expression) in leaves {
        let scalar = image.scalar(leaf)?;
        if matches!(scalar.repr, Repr::Float32 | Repr::Float64) {
            continue;
        }
        if write {
            let value = pattern(scalar.repr, leaf.bits.is_some());
            let encoded = scalar.encode(value)?;
            let units = if encoded.is_partial() {
                encoded.apply(&core.read(scalar.address, scalar.units, bits).await?)?
            } else {
                encoded.units
            };
            core.write(scalar.address, &units, bits).await?;
        }
        let mine = scalar.decode(&core.read(scalar.address, scalar.units, bits).await?)?;
        let theirs = evaluate(core, expression)
            .await
            .map_err(|err| format!("{}: {err}", leaf.path))?;
        let mine_number = match mine {
            Value::Bool(value) => Some(i128::from(value)),
            Value::Int(value) => Some(i128::from(value)),
            Value::Uint(value) => Some(i128::from(value)),
            Value::Float(_) => None,
        };
        if mine_number.is_some() && mine_number == integer(&theirs) {
            matched += 1;
        } else {
            failures += 1;
            report(
                failures,
                "value",
                &leaf.path,
                format!("symbols {mine}, dslite {theirs}"),
            );
        }
    }
    println!(
        "values: {matched}/{} match (floats skipped)",
        matched + failures
    );
    Ok(failures)
}

/// A value that sets the top and bottom bits of a bitfield, or alternating
/// bits of a whole integer, and fits the representation.
fn pattern(repr: Repr, bitfield: bool) -> Value {
    let raw = |width: u32| {
        let mask = if width >= 64 {
            u64::MAX
        } else {
            (1 << width) - 1
        };
        if bitfield {
            (1 << (width - 1) | 1) & mask
        } else {
            0x5A5A_5A5A_5A5A_5A5A & mask
        }
    };
    match repr {
        Repr::Bool => Value::Bool(true),
        Repr::Unsigned(width) => Value::Uint(raw(width)),
        Repr::Signed(width) => {
            let shift = 64 - width;
            Value::Int((raw(width) << shift) as i64 >> shift)
        }
        Repr::Float32 | Repr::Float64 => Value::Float(1.5),
    }
}

/// Bounds each evaluation: a request DSLite never answers would otherwise
/// stall the check.
async fn evaluate(core: &Core, expression: &str) -> std::result::Result<Json, String> {
    match tokio::time::timeout(EVALUATE_TIMEOUT, core.evaluate(expression)).await {
        Ok(result) => result.map_err(|err: DsliteError| err.to_string()),
        Err(_) => Err("no reply".to_owned()),
    }
}

/// An integer from DSLite's evaluator, which may answer with a number or a
/// numeric string such as "0x9000".
fn integer(value: &Json) -> Option<i128> {
    match value {
        Json::Number(number) => number
            .as_i64()
            .map(i128::from)
            .or_else(|| number.as_u64().map(i128::from))
            .or_else(|| {
                number
                    .as_f64()
                    .filter(|f| f.fract() == 0.0)
                    .map(|f| f as i128)
            }),
        Json::String(text) => match text.strip_prefix("0x") {
            Some(hex) => i128::from_str_radix(hex, 16).ok(),
            None => text.parse().ok(),
        },
        Json::Bool(value) => Some(i128::from(*value)),
        _ => None,
    }
}

fn report(count: usize, kind: &str, path: &str, detail: String) {
    if count <= REPORT_LIMIT {
        println!("  {kind} mismatch {path}: {detail}");
    }
}
