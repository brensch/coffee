# Architecture

```
                 Browser UI (Leptos, same build everywhere)
                          │  HTTP + WebSocket (coffee-api)
       ┌──────────────────┼──────────────────────────┐
  ESP32 firmware     coffee-engine (PC)        coffee-emu lab API
  (planned: Wi-Fi)   serves UI + API     ⇄     truth, faults, scenarios, time control
        │                  │ lockstep (coffee-io::wire, stdio/TCP/USB)
   real pins          coffee-emu ── coffee-physics ── coffee-scenario
```

## Timing contract

- The engine is ticked **once per mains cycle** (60 Hz in the US, `EngineConfig::mains_hz`), timed by the ESP32-C6's crystal. There is no zero-cross detector. The control period is `dt = 1 / mains_hz`.
- **Zero-crossing switching happens in hardware.** The heater is driven by an external zero-cross SSR, and the pump and the 3-way valve by on-board triacs behind zero-cross opto-triac drivers (MOC3083); each turns on only at a zero crossing. An output raised anywhere in a cycle takes effect at the next crossing, and an output dropped stops at the next current zero. So a load asserted for one crystal window conducts for exactly one full mains cycle, whatever the window's phase against the grid.
- **Switching latency:** the frame for cycle *k* (sensors averaged over that cycle) is ticked at the boundary, and the firmware applies the decision at once, for cycle *k+1*. Lockstep emulation models exactly that, so `sim.actuator_delay_cycles` is 0 (it adds *extra* delay for experiments).
- **Heater:** burst firing. The heater duty goes through a sigma-delta modulator into whole-cycle on/off decisions.
- **Pump:** the vibratory pump strokes only on the positive half wave (it has an internal diode), and a one-period window always holds exactly one positive-going crossing. So "pump on for one cycle" is **one stroke**. Pump duty is the fraction of cycles with a stroke. The flow estimate is the stroke fraction × the pump curve at the measured pressure, and pumped volume adds `curve(P) / mains_hz` per stroke.
- **Missed ticks:** a control loop that falls behind by whole cycles doesn't replay them. The next frame carries the true `cycle` (a gap of more than one, computed with `wrapping_sub`) and the true `t_us`, and the previous actuator frame stayed latched meanwhile (the pump stroked every cycle if it was on, the heater conducted if it was on). The engine takes the gap as elapsed time for every filter, PID, model and timer, counts the latched strokes into the pumped volume and the latched heat into the heater energy balance, and adds the gap to `missed_cycles` (status and telemetry). A gap over 0.5 s (`MAX_TICK_GAP_S`), or a cycle count that goes backwards, latches `CONTROL_STALL`: the heater sat unsupervised, so heater, pump and valve stay off until faults are cleared. A frame repeating the previous `cycle` is answered with the previous decision and changes nothing; it and backwards frames count in `frame_anomalies`. Engine time never goes backwards.
- **Off-nominal grid:** if the grid is not exactly at `mains_hz`, the crystal window slips against it by one crossing per beat period (1/|Δf|; 20 s at ±0.05 Hz). The window where that happens gives 0 or 2 strokes, so the stroke count drifts by at most one per beat period (<0.2 %; `coffee_board::grid` tests). Running the pump continuously delivers exactly the grid's positive half waves.

## Frames carry raw sensor values

- `SensorFrame.tc_uv`: the K-type thermocouple's EMF in microvolts, from the MCP3421 (18 bit, PGA 8, 2 µV per LSB) on I2C. The ADC converts continuously at 3.75 SPS, so this is `Some` only on the tick a fresh conversion lands (about every 16th tick at 60 Hz) and `None` in between or while the chip isn't answering.
- `SensorFrame.cj_cc`: the cold junction in centi-°C, from the TMP117 beside the probe's socket, read with each conversion.
- `SensorFrame.pressure_mv`: the transducer after its 47k/100k divider, ADC1 averaged over 32 evenly spaced samples in the cycle, curve-calibrated from eFuse and rescaled to the nominal 5 V rail. A uniform average over exactly one mains period removes the pump's pressure ripple.
- `SensorFrame.pressure_pp_mv`: the peak-to-peak of the same cycle's samples, i.e. the pump's stroke ripple that the average removes. It is logged for fitting against real machines; no check depends on it yet, because the emulator's hydraulics don't reproduce real ripple amplitudes.
- Switches arrive debounced (stable for 3 cycles) in `inputs`: power, brew and steam. The debouncers start from each switch's position at boot, and the engine takes its first frame's inputs as a baseline, so a rocker left on through a power cut is a position, never a request.
- **Always on (v50).** The controller is fed upstream of the power rocker, so the engine decides when the machine is on. It boots into `Standby`. `config.power.switch` says what the power switch is: `latching` (the stock rocker: on = wake, off = standby) or `momentary` (press = wake, hold 1.5 s = standby). Brew and steam switches wake it too (the brew switch only wakes: no cold shot). The API has `wake` and `standby`. With nothing happening for `auto_standby_min` (60, 5–240; steam mode counts as idle) it goes back to standby. A shot's `brew_done` counts as busy only while its yield settles (`yield_settle_s`): a brew switch left on after a shot no longer holds the machine awake, and once asleep it must be turned off and on again (which only wakes; no shot). Hot water stops by itself after `hot_water_max_s` (90 s); the water switch must then be turned off and on for more. In standby the heater, pump and valve are off. Whenever the heater has no permit (standby, or any fault, asleep or awake), a boiler that warms `power.standby_rise_c` (10 °C) above its coolest reading since is `TEMP_RUNAWAY` (the heater SSR failed shorted: only cutting the mains stops it, e.g. the smart plug).
- The power lamp is on while awake, dark in standby, and fast-blinks on any fault.

The NIST ITS-90 type-K functions are in `coffee_io::typek`, shared by the engine (cold-junction compensation) and the emulator (making the EMF the board would see). The temperature and pressure models, fault detection and calibration live in `coffee-core::sensors` and the engine:

- the probe is open when the EMF is over 15 mV (the board's 10 MΩ bias drives an open input to ~90 mV);
- the probe is reversed when the EMF is under −1.5 mV;
- `TC_ADC` is raised when no conversion has arrived for 1 s;
- `COLD_JUNCTION` is raised when no in-range TMP117 reading has arrived for 2 s;
- the transducer is disconnected when it reads below 200 mV.

Any of the temperature faults turns the heater off. The heater bit itself can only come from `heat::Heater::fire`, which takes a `heat::Permit`. The only constructor of `Permit` checks for no active fault and a valid temperature, and its private field means no other code can make one. A new code path that skips the safety checks therefore fails to compile instead of heating.

Heater energy balance (`HEATER_INEFFECTIVE`): the heat delivered over a window of `heater_ineffective_s`, less the most the boiler can lose, over the most it can hold, is the least the reading must rise. The window slides (a sample every 1/24 of it, each judged against the one a window older), so a stuck or detached probe is caught one window after it starts. `HEATER_INEFFECTIVE` and `TEMP_RUNAWAY` are cleared by `ClearFaults` only in standby: off, clear, on. Clearing doesn't reset the window's evidence, so a probe that is still stuck latches again after roughly 25-50 s of heating, not a fresh window.

`NO_WATER` is keyed on strokes, not on the commanded duty: while brewing or making hot water, the pump strokes at a rate that should deliver at least 0.5 ml/s, yet the pressure stays under `safety.no_water_bar` (0.15) for `no_water_s` (6 s) and for `no_water_ml` (40 ml) of would-be delivery. That works at any duty. The volume allowance covers a slow fill of the group headspace and a dry puck, which runs near 0 bar. When the tank runs dry mid-shot the pressure doesn't fall to zero (the boiler's residual and, hot, saturation pressure stay), so once a run has reached `no_water_collapse_from_bar` (4 bar) the threshold becomes `no_water_collapse_bar` (1 bar) with no volume allowance: detection about 11 s after the tank empties (scenario 44). Against a blind basket (backflush) a dry pump is not detectable from pressure, since nothing flows out and the circuit holds ~8 bar either way; `max_brew_s` bounds it (scenario 45).

Profiles can't aim at the over-pressure trip: pressure targets and flow-phase pressure limits are validated to at most 11 bar, and run clamped to `safety.max_pressure_bar − 0.5`.

Two more checks come from the board's own parts:
- `PUMP_STUCK_ON` covers a shorted on-board pump triac. With no stroke commanded for over a second, the fault is raised if the pressure rises at least 2 bar within a second, or if it holds above the OPV crack + 0.3 bar for 5 s with the valve closed. The fault latches, keeps the heater and valve off, and the UI says to unplug.
- The power-on self-test raises `PRESSURE_SENSOR` if the transducer reads more than 1 bar off its install zero while the boiler is cold. The engine filters the temperature and its rate on conversions, not ticks. All of this runs identically on silicon and in emulation. The pure firmware logic is in `coffee-board`, which is unit-tested on the host. It covers the cycle clock, oversampling, debounce, the status LED, the grid model, and the MCP3421/TMP117 byte decoding (`coffee_board::tc`).

## One product, two shells

`coffee-node` holds everything with behaviour: the engine, shot recording, the profile library (built-in profiles compiled in), config, the HTTP API as `Node::handle_http(method, path, body)`, telemetry events, and the binary log and shot formats. The shells only provide plumbing:

| | PC (`coffee-engine`) | ESP32 (`firmware/esp32`) |
|---|---|---|
| Frames | emulator over stdio/TCP | real pins, or USB bridge |
| Storage | files under `--data` (memory if omitted) | flash key/value store; writes deferred while brewing |
| HTTP | axum: `/api/*` → `handle_http`; `/api/ws` streams `drain_events()` | queued to the control task → `prepare_http`; encoded by the HTTP worker; `/api/ws` streams events |
| Log | `--log file.clog` | streamed over USB → `coffee-emu capture` |

### Firmware ownership: the control task owns the node

On the ESP32 the control task (high-priority interrupt executor) owns the `Node` by value. Nothing else holds it and there is no lock, so the network can never delay a tick. The control task awaits only its own timers: the ADC sample points and the cycle tick.

- **Requests in** (`coffee_board::link`). HTTP workers and the USB console queue `(method, path, body)` into a bounded channel (8 deep) and wait on their own reply slot, with a 1.5 s timeout.
  - A full queue is answered 503 straight away, and a missed reply 504.
  - Replies carry a sequence number, so a late reply can't be mistaken for the next one.
  - A request whose caller already gave up (timed out, or dropped) is discarded unhandled: a command that got a 504 never takes effect later.
- **Handled after the outputs.** Once per cycle, after the outputs are applied, the control task handles at most 2 requests, and only while it's within 1 ms of starting (the check runs before each request). The handler is `Node::prepare_http`, which routes the request and makes owned copies (the raw history rows, shot list, a decoded shot, the profile library). The JSON encoding runs in the HTTP worker; the history reply (~100 KB of JSON) is streamed to the socket in 1 KB pieces from the ~29 KB row copy, one history request at a time. `prepare_http` never reads storage: a reply that needs a value only flash has (an old shot) comes back as `PreparedHttp::Load`, the worker reads it and repeats the request with the value attached.
- **State out.** Node events go to a pub/sub channel that never blocks the publisher (WebSocket clients lag rather than block). The latest telemetry is a snapshot (`link::Latest`) for `/api/device`, the USB `status` command and the first WebSocket message.
- **Flash.** The control task never touches flash: node saves go to the store's RAM index, and a background task writes them out, one key at a time, only while the machine isn't moving water (pump, valve, brew or hot water, plus a 5 s hold). The store (`kv::SharedKv`) holds its RAM index behind a short critical section and its flash map behind an async lock that only low-priority tasks wait on; no critical section spans a flash operation (each flash command still runs with the cache off inside esp-storage, which stalls the CPU during an erase).
- **Late ticks.** If the control task wakes a whole cycle late or more (a flash erase), it doesn't replay the missed cycles: it jumps to the current one, and that frame carries the true `cycle` and `t_us` (the gap is visible to the engine; the outputs stayed latched meanwhile) and the samples actually taken. The `.clog` writer starts a new chunk at a gap, so the format is unchanged. Overruns are counted in `/api/device` (`control`).

## History formats

- **Tick log (`.clog` v2, [`tlog`](../crates/coffee-node/src/tlog.rs)).** Only the hardware boundary is stored: actuator bits, sensor millivolts, switches and timing. Engine-derived values are reproducible by replay, so they're left out.
  - Ticks store only changed fields, with deltas as zig-zag varints.
  - Timestamps are predicted from the crystal grid, so on-grid ticks cost nothing.
  - Chunks are self-contained and 1 s long, so a capture can start mid-stream.
  - A steady tick is 1 byte; a noisy one 2–3.
- **Shots (`.cshot`, [`shotpack`](../crates/coffee-node/src/shotpack.rs)).** A JSON metadata header, then quantised, delta-varint columns. More than 8× smaller than JSON. The API still serves JSON to the UI.

## Three run modes, one engine

| Mode | Engine runs on | Sensors come from |
|---|---|---|
| Simulation | PC (`coffee-engine`) | `coffee-emu` over stdio or TCP |
| Hardware-in-the-loop | ESP32 (`--features bridge`) | `coffee-emu` over USB serial (the `Hello` carries the mains frequency) |
| Real machine | ESP32 | Real pins |

The emulator never links the engine; it only speaks the wire protocol.

## Engine control

- **Pressure:** a PID whose output is a *flow command* (ml/s), turned into a stroke duty by the inverse pump curve (Ulka E5 datasheet). It adds setpoint-rate feed-forward on ramps (flow needed to fill system + puck compliance) and uses back-calculation anti-windup against flow and pressure limits. Exit conditions read a slower-filtered pressure, so vibratory-pump ripple can't end a phase early.
- **Temperature is a cascade on the water, not the probe.**
  - The probe sits on the boiler wall. An observer integrates C_w·dTw/dt = h·(T_wall − Tw) − q·c_p·(Tw − T_in) to estimate the hidden water temperature. In emulation it tracks the true water within about 0.5 °C.
  - While water flows, the wall target becomes setpoint + q·c_p·ΔT/h (feed-forward) + k·(setpoint − Tw_est) (outer loop). The inner PID runs ×4 stiffer while flowing.
  - The boost fades out over the predicted last 8 s of a weight-stopped shot, so heat stored in the wall doesn't overshoot the water afterwards.
- **Ready = the water is on target** (judged on the water estimate, tolerating up to 2.5 °C hot after a shot). The engine also estimates the group/portafilter temperature. While it's cold, the UI warns how much cooler the first shot will land and offers a **warm-up flush** (`Command::Flush`: steady flow through the empty basket, no weight stop, not recorded as a shot). Set `ready_requires_heat_soak = true` to make Ready wait for the portafilter. In the emulator, brewing at water-ready costs about 5 °C at the puck; a 40 s flush recovers most of it 4 min sooner than waiting. Both numbers rest on guessed portafilter couplings (CALIBRATION.md test 9).
- **Profile exits:** sensor-based exits are held off for 0.5 s per phase, because the valve vents pressure trapped from the previous shot.
- **Yield** keeps updating for 4 s after the stop while drips land.
- **Grind advice** compares against a shot you mark as the reference.

Emulated results for the classic profile on the E24 model (`tools/iterate.sh`): true water averages 92.4 °C during extraction (target 93), never below 89; at most 94.6 °C after the shot; pressure holds 9.0 ± 0.1 bar; settled yield 36.0 g. These are only as true as the model's `thermal.*` values until those are fitted.

## API

Route tables are in [`crates/coffee-api/src/lib.rs`](../crates/coffee-api/src/lib.rs); the implementation is `Node::handle_http` in [`crates/coffee-node`](../crates/coffee-node/src/lib.rs). Telemetry streams over `/api/ws` at about 25 Hz. The lab's ground truth streams over `/lab/ws`.
