# Simulating a sensor

A [Rhai](https://rhai.rs) script can close a slow loop through the probe.
This example reads a PWM duty in thousandths, models a bus voltage and
writes an ADC count. Expect tens of hertz with jitter. Keep fast control
loops on the target.

Add the following to [`tiny-hil.toml`](../README.md#run-a-test), using
the C paths from your firmware.

```toml
[sim]
script = "sim/plant.rhai"
period = "20ms"
max_dt = "100ms"

[sim.inputs]
duty = "g_pwm.duty"

[sim.outputs]
v_bus_adc = "g_adc.v_bus"

[sim.vars]
v_bus = 0.0
fault_open = false
```

Save the model as `sim/plant.rhai` relative to the config file.

```rust
let target = if fault_open { 0.0 } else { 48.0 * duty / 1000.0 };
v_bus += (target - v_bus) * dt / 0.05;
v_bus_adc = (v_bus / 60.0 * 4095.0).round().to_int();
```

## Drive the model

```sh
tiny-hil start
tiny-hil get sim::v_bus g_pwm.duty
tiny-hil set '{"sim::fault_open": true}'
tiny-hil status
```

Use `sim::` paths for model values, including array and table members
such as `sim::curve[2]` and `sim::pack.r`. A `set` takes effect between
ticks. Set a variable like `fault_open` for a persistent override. The
next tick refreshes inputs, `t` and `dt`, so `[defaults]` rejects them.

After editing the script, run `restart`. A compile error leaves the
current run intact. Changes to the config file need a new `start`.

## Write a tick

Each tick reads inputs from the firmware, runs the script and writes
outputs back. On boot, outputs start with their firmware values after
defaults. The first tick runs with `dt = 0` before the firmware resumes.

- Keep state in `[sim.vars]`. Assign to it directly. A `let` creates a
  local for one tick and can shadow a model variable inside a block.
  Pass model values to Rhai functions as arguments.
- Integer outputs need integers, even for whole numbers. Use
  `.round().to_int()` to convert a float. An unsigned value above Rhai's
  signed integer range reads as decimal text.
- `dt` is elapsed time in seconds, capped at `max_dt`. By default the cap
  is five periods or 100 ms, whichever is longer. `t` sums those capped
  steps since the last boot. Set `period = "0s"` for back-to-back ticks.

## Check timing and errors

`tiny-hil status` reports `daemon.sim`. Compare `period_ms` (time between
steps) with `tick_ms` (time spent running each tick). `clamped` counts
steps that exceeded `max_dt`.

A halted target pauses the model. A script or output error stops the
model and makes `sim::` reads fail. Check `daemon.sim.error` for the cause.
`print` output goes to the [daemon log](scripting.md#reuse-a-session).
