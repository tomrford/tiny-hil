# Options: simulation and expressions

Which crates could cover the `sim` module and the expressions that `wait`
and simulation share, and whether Simulink plants exported as FMUs fit the
probe's tick. Desk research and host benchmarks only; nothing here is
measured on hardware or decided. Shortlist: Rhai for expressions, FMI for
plant models. Simulation is not needed for the alpha.

## Expressions: Rhai

`wait` needs a condition language in the alpha, and a later simulation
would most naturally reuse it. Candidates, from crates.io on 2026-10-16,
measured in a scratch crate (x64 Linux, release; an empty binary is
0.45 MB):

| Crate | Licence | Added deps | Binary | Release build | Per eval | Fit |
| --- | --- | --- | --- | --- | --- | --- |
| `rhai` 1.26 | MIT/Apache | 27 | 4.2 MB | 38 s | 0.7 µs | Conditions and stateful models; pure Rust; sandboxed, with operation limits. |
| `cel` 0.15 | MIT | 47 | 8.1 MB | 30 s | 0.4 µs | Conditions only, no state. |
| `exmex` 0.21 | MIT/Apache | 9 | 3.0 MB | 9 s | 0.05 µs | Numeric maths only. |

Ruled out: `evalexpr` (AGPL-3.0 since 12.0.0), `mlua` (builds C Lua, an
extra toolchain on Windows), `starlark` (heavy, values freeze after load),
`fasteval` and `meval` (unmaintained since 2020 and 2018).

For Rhai, the measured tick was
`speed += dt * (cmd - speed) / tau; temp = 25.0 + 0.01 * speed;` with
`f32_float`, `sync`, `no_module` and `no_custom_syntax`. Two things to know
when implementing:

- A reused `Scope` keeps every `let` from every run; `scope.rewind(len)`
  after each run stops it growing (without it the tick took 0.95 ms).
- C paths like `motor.speed` parse as property access, so values are
  exposed as nested object maps built from the `symbols` paths, or resolved
  lazily with `Engine::on_var`.

The cheap alternative is a hand-written `wait` grammar (`path op value`
joined by `&&` and `||`), at the cost of a second syntax once simulation
arrives.

## Blocks

No usable block-diagram crate exists: `continuous-blocks` is AGPL and
barely used, `control-sys` has one release. Small permissive crates exist
for parts (`pid`, `biquad`, `idsp`, `ode_solvers`), but at the probe's
tick rate forward Euler on the measured `dt` is enough, and a lag,
integrator, delay, rate limiter, saturation or step, ramp and sine source
is a few lines each. If written, they would be Rhai functions.

## Plant models: FMI

`fmi` and `fmi-sim` (0.8 and 0.7, MIT/Apache, jondo2010/rust-fmi) load
FMI 2.0 and 3.0 FMUs, which Simulink, Modelica and OpenModelica export. The
crates are a work in progress.

**Real time is set by the probe, not the FMU.** A fixed-step FMU is
compiled generated C and should step far faster than real time (expected,
not yet measured on a real plant). The loop is: read the plant inputs from
the target, step the FMU by the wall-clock time since the last tick, write
its outputs. Over the probe that runs at about 10 to 200 Hz, with a ~15 ms
stall about every 500 ms ([access-findings.md](access-findings.md)). The
firmware therefore sees each plant output held for a tick and one to two
ticks late. Thermal models, state of charge, slow mechanics and supervisory
logic fit; anything the firmware closes a fast loop around (current, PWM)
does not, and belongs on the target.

From MathWorks'
[FMU export documentation](https://www.mathworks.com/help/fmuexport/ug/export-simulink-models-to-functional-mock-up-units.html):

- Export **fixed-step**. Variable-step FMUs need MATLAB or a matching
  MATLAB Runtime installed to run.
- The communication step must be a whole multiple of the model's sample
  time, so each tick is rounded down to whole steps and the remainder
  carried to the next.
- Co-simulation FMUs add one step of delay between input and output
  (FMI 3.0 event mode can remove it).
- The binary is built for the exporting OS only (Linux from Windows is
  possible, macOS is not covered). Including the C sources (needs Simulink
  Coder) lets the FMU be compiled on the other hosts.
- Export needs Simulink FMU Builder; Embedded Coder (ERT) FMUs are the
  smallest and fastest.

## Checking a real Simulink FMU

To be run at work on one representative plant. Proprietary FMUs stay out of
this repository; only the numbers come back here.

1. Export the plant as a standalone, fixed-step, co-simulation FMU, FMI 2.0
   or 3.0, with sources if Simulink Coder is available. Note the sample
   time.
2. Record the `.fmu` size and the size of the library under `binaries/`.
3. With [FMPy](https://github.com/CATIA-Systems/FMPy)
   (`python -m pip install fmpy`):
   - `fmpy info plant.fmu`: FMI version, interface types, inputs and
     outputs, default step size.
   - `fmpy simulate plant.fmu --stop-time 600 --output-interval 0.01`,
     timed (`Measure-Command` in PowerShell, `time` in bash). Ten minutes
     of plant time at a 100 Hz tick is 60 000 steps; dividing the wall
     time by that gives an upper bound per tick, since FMPy adds Python
     overhead to every step.
   - If sources were included: `fmpy compile plant.fmu`, to check it
     builds for another host.
4. Bring back: sizes, sample time, step time, the number of inputs and
   outputs, and whether any input or output needs a C type tiny-hil cannot
   write (strings, for example).

The same FMU then goes through the `fmi` crate to confirm it loads and
steps from Rust before anything in `sim` is designed around it.
