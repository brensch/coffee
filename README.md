# coffee

An espresso machine controller built emulation-first, in Rust. It's in the spirit of GaggiMate/Gaggiuino, with these differences:

- **One product, two shells.** Everything the machine does (engine, profiles, shot history, the whole HTTP API, logging) lives in the `no_std` crate `coffee-node`. The PC binary and the ESP32 firmware are thin wrappers that differ only in plumbing.
- **A physics emulator stands in for the machine.** It models the boiler and water thermals, the vibratory pump, the over-pressure valve, steam saturation, the puck, the cup and scale, and sensor quirks. It can inject faults and runs coupled in lockstep with the engine.
- **A scenario language scripts tests.** Timed and event-triggered actions, fault injection and expectations make a CI suite: 21 scenarios, about 8 hours of machine time in about 15 s.
- **Real-machine logs calibrate the model.** PC and firmware write the same compact binary log of the hardware boundary (`.clog`, about 2.7 bytes per tick, about 1 MB per machine-hour). `coffee-emu fit` replays it and adjusts model parameters until the simulated sensors match.
- **The web UI is all Rust (Leptos).**
  - **Machine** page: everything live from telemetry (same on the ESP32), including an animated machine diagram, shot chart, controls and temperature.
  - **Experiments**: emulator ground truth beside what the engine believes, fault injection, scenarios, model parameters.
  - Profiles, History (grind advice against a reference shot) and Settings.
  - Brewing is refused until the machine is Ready (water at temperature, group heat-soaked) unless you choose *Brew anyway*. The physical switch always works.
- **Always-on wiring.** The controller is fed upstream of the power rocker, which becomes a logic input (on = heat, off = standby). The machine boots into Standby, times out after an idle hour, and a heater-enable relay in series with the SSR lets the engine actually cut the heater on any fault. See [docs/HARDWARE.md](docs/HARDWARE.md#always-on-wiring-power-rocker-as-a-logic-input).

Target machine: **Gaggia Classic Pro E24** (models for 230 V, 120 V, and the 2019 aluminium boiler are included). See [docs/HARDWARE.md](docs/HARDWARE.md).

## Quick start

```sh
cargo build --release                       # engine, emulator, tools
(cd ui && trunk build --release)            # web UI (needs `trunk`, wasm32 target)

./target/release/coffee-emu test            # run the scenario suite
./target/release/coffee-emu serve --spawn-engine
#   -> UI at http://127.0.0.1:8080  (Experiments tab drives the emulator)
```

Other things to try:

```sh
coffee-emu run scenarios/02_shot_classic.scn --trace out/shot.csv --events
coffee-emu signals                          # everything you can read / set / fit
coffee-emu fit --log real.clog --params thermal.boiler_mass_kg,thermal.loss_boiler_w_k --out models/mine.toml
coffee-emu import-gaggimate path/to/*.json  # convert GaggiMate profiles
```

Firmware: ESP32-C6 (default, stable Rust) or ESP32-S3 (Espressif's Xtensa toolchain):

```sh
cd firmware/esp32
# ESP32-S3 instead of C6: `cargo install espup && espup install`, source its export file, then
#   cargo +esp build-s3        (or build-s3-bridge, run-s3)
cargo run --release                         # real machine (needs espflash)
coffee-emu capture --port /dev/ttyACM0 --out real.clog   # record its log
cargo run --release --features bridge       # hardware-in-the-loop
coffee-emu serve --engine-serial /dev/ttyACM0   # emulator drives the real chip
```

## Bill of materials

The build is the **controller PCB** ([docs/CIRCUIT.md](docs/CIRCUIT.md), generated BOM in
`hardware/controller/build/`) plus these off-board parts. Prices are rough USD. The audit behind
each choice is in [docs/HARDWARE.md](docs/HARDWARE.md). (An all-modules build without the PCB
isn't recommended: the zero-cross detector is the one mains part that can't be bought certified,
and the cheap dimmer modules that provide one are unsuitable, see HARDWARE.md item 8.)

| Item | What to buy | Qty | ~$ | Notes |
|---|---|---|---|---|
| Controller | **Controller PCB** (ESP32-C6-WROOM-1, MAX31855, ADS1115, zero-cross, 4 load drivers) | 1 | 10–15 | JLCPCB assembly, about $30–60 for 5. |
| Thermocouple | **K-type, M4 thread, ungrounded junction**, 0.5–1 m, glass-fibre lead | 1 | 8 | Goes in the brew-thermostat hole, hand-tight. |
| Pressure sensor | **Transducer 0–1.6 MPa, 5 V supply, 0.5–4.5 V out, G1/4 male** | 1 | 20 | |
| Plumbing | **[GaggiMate plumbing kit](https://shop.gaggimate.eu/products/gaggimate-plumbing-kit)** | 1 | 26 | Or generic: 4/6 mm PTFE tube, PL 06-01, PLF 06-02, G1/8 F-M-F tee, 1/4" silicone gasket, PTFE tape. |
| Heater SSR | **Genuine Crydom D2425**, Digi-Key/Mouser only, + aluminium heatsink (size from the datasheet derating chart), thermal pad, **KS101** cover | 1 | 45 | Up to ~14 W of heat at 120 V (1.15 V max drop × ~11.4 A). Avoid generic "40-DA" / "Fotek" listings: counterfeit-prone fire risk. |
| Heater-enable relay | **TE T9AS1D22-5** (1 NO, 5 V coil 200 mA, quick-connect contacts) | 1 | 8 | In series with the heater SSR, opened in standby and on heater faults: stops a failed-shorted SSR. |
| Pump + valve SSRs | **Omron G3MB-202P-DC5** (bare relay) | 2 | 8 | Zero cross, built-in snubber, 2 A. |
| 5 V supply | **Mean Well IRM-05-5** | 1 | 10 | UL/IEC 62368-1, < 0.1 W no-load, always energised. |
| Mains tap protection | **Inline 5×20 mm fuse holder + T500 mA fuses**, **MOV 10D271K** (120 V) / 10D561K (230 V), Wago 221 | 1 | 8 | The tap upstream of the rocker has no other protection. |
| Wiring | **16 AWG** silicone (heater path), 18 AWG silicone (other mains), 22–24 AWG silicone (signal), 6.3 mm + 4.8 mm Fastons, piggybacks, ferrules, fibreglass sleeve, heat-shrink, earth ring lug | – | 25 | |
| USB isolator | ADuM3160-based (Analog Devices datasheet: full/low speed 12/1.5 Mbps, 2500 V rms for 1 min, UL 1577) | 1 | 10 | For laptop connections while on mains. |
| Scale *(optional)* | Bluetooth scale (Decent / Bookoo / Acaia) | 1 | 60+ | Weight stop. Firmware driver not written yet. |
| **Total** | | | **≈ $190** | without the scale |

**Keep in the machine:** the 145 °C steam thermostat and the thermal fuse, in series
with the heater. **Tools:** wire stripper, ratcheting crimper, multimeter, Phillips screwdriver,
4/5 mm Allen keys, 14 mm spanner. **Calibration extras:** plug-in power meter, probe thermometer,
0.1 g scale, blind basket ([docs/CALIBRATION.md](docs/CALIBRATION.md)).

## Layout

| Path | What |
|---|---|
| `crates/coffee-io` | Hardware boundary: `SensorFrame` / `ActuatorFrame` (raw MAX31855 words, ADS1115 counts), lockstep wire protocol. `no_std`. |
| `crates/coffee-core` | The engine: sensor conversion, filters, PID + feed-forward, pump-model flow linearisation, profiles, state machine, safety. `no_std + alloc`. |
| `crates/coffee-api` | HTTP/WS API types, shot recorder, grind advice, GaggiMate importer. Shared by engine, firmware and UI. |
| `crates/coffee-node` | **The product**: engine plus shot recorder, profile library (built-ins compiled in), config, the HTTP API as a pure function, telemetry, binary log (`tlog`) and shot (`shotpack`) formats. `no_std + alloc`. |
| `crates/coffee-engine` | PC shell: lockstep link (stdio / TCP), file storage (`--data`), axum passing `/api/*` to the node, UI hosting. |
| `crates/coffee-physics` | Coupled machine model with fault injection. Parameters live in `models/*.toml`. |
| `crates/coffee-scenario` | Scenario DSL: parser and runner. |
| `crates/coffee-emu` | Emulator suite: `run`, `test`, `serve` (live lab), `replay`, `fit`, `import-gaggimate`. |
| `ui/` | Leptos web UI. |
| `hardware/controller` | Controller board as code (SKiDL): ERC, isolation and pin-map checks, KiCad netlist, BOM. |
| `tools/` | `iterate.sh`: rebuild, run diagnostic shots, print control-quality metrics. |
| `firmware/esp32` | ESP32 firmware, C6 or S3 (machine mode and USB bridge mode). |
| `models/`, `profiles/`, `scenarios/` | Machine models, shot profiles, test scenarios. |

Docs: [ARCHITECTURE](docs/ARCHITECTURE.md) · [HARDWARE & BOM](docs/HARDWARE.md) · [CIRCUIT](docs/CIRCUIT.md) · [INSTALL](docs/INSTALL.md) · [CALIBRATION](docs/CALIBRATION.md) · [MODELS](docs/MODELS.md) · [SCENARIOS](docs/SCENARIOS.md)

## Status

- **Working and tested in emulation:**
  - engine, physics, DSL, test suite
  - calibration loop (including a test that recovers known parameters from synthetic data)
  - live lab and UI
  - GaggiMate import
- **Compiles, not yet run on hardware:** ESP32 firmware for the C6 and S3 (machine and bridge modes), and the controller board design (schematic as code, ERC-clean, KiCad netlist and BOM generated; PCB layout not done).
- **Not built yet:**
  - serving the UI from the ESP32 over Wi-Fi (planned: embassy + esp-radio + picoserve, same API)
  - a Bluetooth scale driver
  - the motorised grinder
- **Every model parameter is an estimate until fitted to logs from your machine.** See [docs/MODELS.md](docs/MODELS.md).

⚠️ This controls a mains-powered heater and a 15 bar pump. Keep the machine's hardware thermal protection in series. See the safety section in [docs/HARDWARE.md](docs/HARDWARE.md).
