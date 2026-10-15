//! Measures debug-probe access on a running target, to recheck the table in
//! docs/design.md with the Rust client, and tests whether 32-bit reads can
//! tear.
//!
//!     cargo run --release --example bench -- --ccxml board.ccxml --program app.out
//!         [--core CPU1] [--dslite path] [--load] [--probe 0x0] [--scratch 0x9400]
//!         [--toggle g_toggle]
//!
//! `--probe` is any readable address (default 0). `--scratch` enables the
//! write checks and must be 16 words of RAM nothing else uses. `--toggle`
//! names a `u32` the firmware flips between 0x0000FFFF and 0x00010000 as
//! fast as it can, as `testdata/fixture.c` does; any other value read is a
//! torn access.

mod common;

use std::process::ExitCode;
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use tiny_hil::dslite::Core;
use tiny_hil::symbols::Image;

use common::{Args, Result, Target, millis, timed};

const TOGGLE_A: u64 = 0x0000_FFFF;
const TOGGLE_B: u64 = 0x0001_0000;
const TEAR_SAMPLES: usize = 200;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args = Args::parse(
        "bench --ccxml F --program F [--core C] [--dslite F] [--load] [--probe A] [--scratch A] [--toggle PATH]",
        &["load", "probe", "scratch", "toggle"],
    );
    let result = match tokio::time::timeout(Duration::from_secs(300), run(&args)).await {
        Ok(result) => result,
        Err(_) => Err("timed out after 300 s".into()),
    };
    common::exit("bench", result)
}

async fn run(args: &Args) -> Result<()> {
    let target = Target::open(args).await?;
    let core = &target.core;
    if !args.load {
        timed("reset + restart", async {
            core.reset().await?;
            core.restart().await
        })
        .await?;
    }
    let probe = args.probe.unwrap_or(0);

    sequential("halted readOne", 20, || core.read_one(probe, Some(16))).await?;
    pipelined("halted readOne", 50, |_| core.read_one(probe, Some(16))).await?;

    timed("run", core.run()).await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    if core.is_halted().await? {
        return Err("target halted by itself after run".into());
    }
    sequential("running readOne", 20, || core.read_one(probe, Some(16))).await?;
    pipelined("running readOne", 50, |_| core.read_one(probe, Some(16))).await?;
    sequential("running read 1024 words", 5, || async {
        let values = core.read(probe, 1024, Some(16)).await?;
        if values.len() != 1024 {
            return Err(format!("read {} values", values.len()).into());
        }
        Ok::<_, Box<dyn std::error::Error>>(values)
    })
    .await?;

    if let Some(scratch) = args.scratch {
        pipelined("running write 1 word", 50, |i| async move {
            core.write(scratch + i as u64 % 16, &[i as u64], Some(16))
                .await
        })
        .await?;
        let want = [0x1234, 0xBEEF, 0x0001, 0xFFFF];
        core.write(scratch, &want, Some(16)).await?;
        let got = core.read(scratch, want.len(), Some(16)).await?;
        if got != want {
            return Err(format!("read back {got:x?}, want {want:x?}").into());
        }
        println!("write read-back                  ok");
    }

    if let Some(toggle) = &args.toggle {
        tearing(core, &args.program, toggle).await?;
    }

    timed("halt", core.halt()).await?;
    target.close().await
}

/// Runs `op` n times one after another and prints the time per operation.
async fn sequential<T, E, F>(
    label: &str,
    n: usize,
    mut op: impl FnMut() -> F,
) -> std::result::Result<(), E>
where
    F: Future<Output = std::result::Result<T, E>>,
{
    let start = Instant::now();
    for _ in 0..n {
        op().await?;
    }
    println!(
        "{label:<32} {:>9.2} ms/op (n={n})",
        millis(start.elapsed()) / n as f64
    );
    Ok(())
}

/// Runs n operations concurrently and prints the time per operation.
async fn pipelined<T, E, F>(
    label: &str,
    n: usize,
    op: impl Fn(usize) -> F,
) -> std::result::Result<(), E>
where
    F: Future<Output = std::result::Result<T, E>>,
{
    let start = Instant::now();
    for result in join_all((0..n).map(op)).await {
        result?;
    }
    println!(
        "{label:<32} {:>9.2} ms/op (n={n}, pipelined)",
        millis(start.elapsed()) / n as f64
    );
    Ok(())
}

/// Samples the toggling word three ways. Separate 16-bit reads are the
/// positive control: they should tear often. A 32-bit access that never
/// tears over many samples is atomic in practice.
async fn tearing(core: &Core, program: &std::path::Path, path: &str) -> Result<()> {
    let image = Image::open(program)?;
    let scalar = image.scalar(&image.lookup(path)?)?;
    if scalar.units != 2 {
        return Err(format!("{path} is {} units, want a 32-bit variable", scalar.units).into());
    }
    let address = scalar.address;
    let mut torn = [0usize; 3];
    let mut unknown = Vec::new();
    for _ in 0..TEAR_SAMPLES {
        let whole = core.read(address, 1, Some(32)).await?;
        let block = core.read(address, 2, Some(16)).await?;
        let low = core.read_one(address, Some(16)).await?;
        let high = core.read_one(address + 1, Some(16)).await?;
        let samples = [whole[0], block[0] | block[1] << 16, low | high << 16];
        for (count, sample) in torn.iter_mut().zip(samples) {
            if sample != TOGGLE_A && sample != TOGGLE_B {
                *count += 1;
                if unknown.len() < 5 {
                    unknown.push(sample);
                }
            }
        }
    }
    let [whole, block, separate] = torn;
    println!("torn reads of {path} out of {TEAR_SAMPLES}:");
    println!("  read(1, bitSize 32)            {whole}");
    println!("  read(2, bitSize 16)            {block}");
    println!("  2 x readOne(bitSize 16)        {separate}  (control: expect many)");
    if !unknown.is_empty() {
        println!("  e.g. {unknown:#x?}");
    }
    if separate == 0 {
        println!("  control never tore: is the firmware toggling {path}?");
    }
    Ok(())
}
