# Hardware

Target: **Gaggia Classic Pro E24** (brass boiler). For why this machine, see the
README. This page is the v1 (modules) bill of materials, the audit behind each
choice, the wiring, and the PCB and enclosure plan. **The controller board design
(schematic as code, calculations, generated BOM) is [CIRCUIT.md](CIRCUIT.md).** To install it, see [INSTALL.md](INSTALL.md).
To measure the machine for the models, see [CALIBRATION.md](CALIBRATION.md).

## Design rules (from the audit)

1. **No mains on anything we design.** Every mains-side part is a certified,
   off-the-shelf module (SSRs, AC-DC supply). Our electronics, and the PCB we
   design, are SELV (≤5 V) only. That leaves one exception, zero-cross sensing;
   see below.
2. **Hardware protection stays in series with the heater.** Keep the stock
   steam thermostat (145 °C) and the thermal fuse (184 °C on the 2019 120 V
   machine per its [wiring schematic](https://www.wholelattelove.com/cdn/shop/files/GAGGIA_CLASSIC_2019_Wiring_Schematic.pdf); the E24 rating isn't published).
   Both stay in series with the heater. Add the **heater-enable relay** (a normally-open mechanical relay in
   series with the SSR): SSRs fail shorted, and without the relay software can
   only *flag* that (scenario 12); with it, software can stop it (scenario 23).
   This matters most with always-on wiring, where nobody is there to unplug it.
3. **Whole half-cycle switching only.** The engine never does phase-angle
   control. So zero-cross SSRs drive all three loads, including the pump. No
   triac dimmer module is needed for the pump (Gaggiuino needs one because it
   does phase control).
4. **Outputs are applied just before the next zero crossing** (firmware
   `OUTPUT_LEAD_US`). This is because a zero-cross SSR can only turn on near 0 V.
   The emulator models the resulting one-half-cycle latency.
5. **Measure what the model needs.** Each sensor below maps to model
   parameters. Anything we can't sense is estimated, and the UI says so.

## Bill of materials (v1: modules, no custom PCB)

Prices are rough (USD, 2026) for planning.

| # | Part | Qty | ~$ | Why / audit notes |
|---|---|---|---|---|
| 1 | **ESP32-C6-DevKitC-1-N8** (or **ESP32-S3-DevKitC-1-N8R2**) | 1 | 10 | Both supported by the firmware. C6: stable Rust, Wi-Fi 6. S3: two cores and optional PSRAM (more memory headroom, what GaggiMate uses), Espressif's Rust toolchain. Native USB for flashing. |
| 2 | **MAX31855K breakout** (Adafruit 269 or clone) | 1 | 15 | K-type with cold-junction compensation and open/short fault bits. The engine decodes the raw word, fault bits included. |
| 3 | **K-type thermocouple, M4 thread, ungrounded junction**, ≥1 m, glass-fibre or PTFE lead | 1 | 8 | Goes in the brew-thermostat hole. **Hand-tight**: the M4 stud snaps. Must be *ungrounded*: the boiler is earthed and the logic ground reaches the PC over USB. Measures the boiler *wall* (the engine estimates the water). |
| 4 | **Pressure transducer 0–1.6 MPa, 5 V, 0.5–4.5 V, G1/4 male** | 1 | 20 | 16 bar range covers the pump's ~15 bar dead-head. G1/4 to match the plumbing kit's transducer fitting. |
| 4a | **[GaggiMate plumbing kit](https://shop.gaggimate.eu/products/gaggimate-plumbing-kit)** (~$26): G1/8 elbow + G1/8 push T-fitting (at the pump/OPV), 30 cm 0406 PTFE tube, G1/4 transducer fitting, PTFE tape, tube cutter | 1 | 26 | Known-good fit for the Classic Pro; sold separately from their controller. Fitting steps: GaggiMate GCP install guide. |
| 5 | **ADS1115 breakout** | 1 | 6 | 16-bit ADC (the ESP's ADC is too non-linear). AIN0 = pressure through a 2/3 divider (10k/20k). **Audit:** the transducer is *ratiometric* to its 5 V supply, so wire **AIN1 = 5 V rail through a second 2/3 divider** for supply correction. Wiring is ready; firmware support is a TODO. |
| 6 | **Heater SSR, zero-cross, 25 A**: genuine **Crydom D2425** from Digi-Key/Mouser, on an aluminium heatsink sized from the datasheet's derating chart, thermal pad, terminal cover **Crydom KS101** | 1 | 35–50 | [Crydom Series 1 datasheet](https://www.farnell.com/datasheets/2362870.pdf): input 3–32 VDC (min turn-on 3.0 V), zero-voltage turn-on, 25 A, max on-state drop 1.15 V → ≤ ~14 W at 12 A; Rjc 0.8 °C/W; "heat sinking required". The 120 V E24 boiler element is 1370 W (~11.4 A) per [Gaggia NA](https://gaggia-na.com/products/gaggia-classic-pro). Counterfeit "Fotek" SSRs are a fire risk. Alternative: Omron G3NA-225B-UTU DC5-24 ([datasheet](https://files.omron.eu/downloads/latest/datasheet/en/j166_g3na_solid_state_relays_datasheet_en.pdf): 5–24 VDC input, zero cross, 1.6 V drop, so more heat). |
| 6a | **Heater-enable relay**: TE **T9AS1D22-5** (1 NO, 5 VDC coil 25 Ω / 1 W = 200 mA, contacts on 6.35 mm quick-connects, coil on PCB pins; UL E58304, 30 A 240 VAC general purpose) | 1 | 8 | [TE T9A datasheet](https://datasheet.chipsmall.com/T9AS5D12-12/238647.pdf). In series with the heater SSR; the engine opens it in standby and on heater faults, so a shorted SSR can be stopped. Coil wires are soldered to its PCB pins and sleeved. Driven by the board's 4th MOSFET channel (J14, flyback diode on board). Not T9AS1D**12**-5: that one has PCB pins on the contacts too. |
| 7 | **Pump + solenoid SSRs: Omron G3MB-202P-DC5** (bare relay) | 2 | 6 | [Omron G3MB datasheet](https://people.ece.cornell.edu/land/courses/ece4760/FinalProjects/s2004/daw33/RemoteOutlet/datasheets/D20G3MB0503.pdf): 5 VDC input (4–6 V), zero cross, **built-in snubber**, 0.1–2 A at 75–264 VAC. The 120 V pump is an Ulka EFP5/S, 52 W ([Gaggia E24 parts list](https://gaggia-na.com/pages/gaggia-classic-pro-evo-e24-manuals)). Not Crydom CX240D5: [its datasheet](https://www.farnell.com/datasheets/2572570.pdf) recommends random-fire for inductive loads, and the engine relies on zero-cross switching. |
| 8 | **Zero-cross detector**: on the PCB (H11AA1, fused, behind an isolation slot) | – | – | The one mains-touching part we can't buy certified. **Don't use a RobotDyn dimmer** for this or for the pump: per [RobotDyn's page](https://robotdyn.com/ac-light-dimmer-module-1-channel-3-3v-5v-logic-ac-50-60hz-220v-110v.html) it's discontinued, has "no fuse, no snubber", and its Z-C output is pulled up to the module's VCC (5 V if powered from 5 V, which isn't ESP-tolerant). Its opto-triac part isn't named, so its switching mode isn't documented. Don't hand-build an H11AA1 circuit on perfboard either. |
| 9 | **5 V module: Mean Well IRM-05-5** + inline 5×20 mm fuse holder with T500 mA fuse + MOV (**10D271K at 120 V**, 10D561K at 230 V) | 1 | 12 | [IRM-05 spec](https://www.meanwell.com/Upload/PDF/IRM-05/IRM-05-SPEC.PDF): 5 V 1 A, 85–305 VAC, UL/IEC 62368-1, no-load < 0.1 W. [MOV datasheet](https://semiware.com/uploads/datasheet/MOV-10D.pdf): 10D271K = 175 VAC max continuous (120 V mains), 10D561K = 350 VAC (230 V). Fed from mains *upstream* of the rocker (always-on wiring). The GCP has no mains fuse of its own, only a 184 °C thermal fuse ([2019 120 V schematic](https://www.wholelattelove.com/cdn/shop/files/GAGGIA_CLASSIC_2019_Wiring_Schematic.pdf)), so the inline fuse is that branch's only over-current protection. Fuse rating chosen by us, not from a datasheet: check against the module's inrush. Budget ~0.42 A average with the relay, 0.62 A peak (CIRCUIT.md). (Hi-Link HLK-5M05 is not recommended: its datasheet only claims "designed to meet" UL and rates it to 60 °C.) |
| 10 | Switch rewiring | 3 | – | Brew, steam **and the power rocker** become dry-contact logic inputs on the board (J11). Remove all mains wiring from the switch bodies; the lamps go dark. |
| 11 | *(on the PCB)* AO3400A low-side drivers ×4 with 4.7k gate pull-downs | – | – | Drive the SSR inputs and relay coil from 5 V. Every load is off while the ESP is reset, booting, flashing or halted. |
| 12 | High-temperature wire: silicone **16 AWG for the heater path**, 18 AWG other mains, 22–24 AWG signal with ≥ 300 V insulation; Wago 221 for the mains tap; ferrules; Faston 6.3 mm (some GCP tabs may be 4.8 mm: check yours), piggyback Fastons, heat-shrink, fibreglass sleeve, high-temp cable ties, earth ring lug | – | 25 | It's hot inside the case (60–70 °C near the boiler). No PVC near the boiler. |
| 12a | **USB isolator**, full-speed (12 Mbit/s) capable | 1 | 10 | For any laptop connection while the machine is on mains. The ESP32-C6's USB is full speed only ([C6 datasheet](https://www.espressif.com/sites/default/files/documentation/esp32-c6_datasheet_en.pdf)). Use an ADuM3160-based isolator: the [ADuM3160 datasheet](https://www.analog.com/media/en/technical-documentation/data-sheets/ADuM3160.pdf) gives full/low speed (12/1.5 Mbps) and 2500 V rms for 1 minute (UL 1577). |
| 13 | **Bluetooth scale** with a known protocol (Decent Scale, Bookoo, Acaia) | 1 | 60–200 | Weight stop and puck model. **Audit:** the firmware BLE driver isn't written yet. Until then, shots stop on time or profile exits. |
| 14 | Optional: higher OPV setting (US 120 V units) | 1 | 5 | US units ship with a 9 bar OPV ([Gaggia NA](https://gaggia-na.com/products/gaggia-classic-pro)); Gaggiuino recommends 10–12 bar for pressure profiling ([guide](https://gaggiuino.github.io/guides/machine-specific-guide.md)). |
| 15 | Optional: **100k NTC ring-lug thermistor** (3950) under a group screw + 100k reference resistor | 1 | 3 | Measures the group head on ADS1115 **AIN2**, replacing the estimate's guesswork about pre-warming flushes or a portafilter left on the counter. It doesn't see the portafilter itself (removable), which stays estimated and is calibrated once (CALIBRATION.md test 9). Firmware support is a TODO; the PCB reserves the connector. |

**Calibration tools** (see CALIBRATION.md): a plug-in power meter (Kill-A-Watt),
a multimeter, a fast probe thermometer (Thermapen-style), a kitchen scale (0.1 g),
a blind basket, a stopwatch. Optional: a Scace device (borrow one).

### Things the audit removed or changed

- **Triac dimmer for the pump:** not needed. With whole-cycle control, a
  zero-cross SSR does the job with certified isolation.
- **Driving SSRs straight from 3.3 V GPIO:** replaced with MOSFET drivers at 5 V.
- **The RobotDyn dimmer module:** dropped (see item 8).
- **An ESP ADC for pressure:** never used. ADS1115 only, plus 5 V ratiometric
  correction.
- **A flow meter:** not needed. Flow is estimated from the pump model, and
  calibrated once with a scale (CALIBRATION.md §Pump). It can be added later
  for validation.
- **A water-level sensor:** skipped for v1. "No water" is detected from pump
  duty against pressure (scenario 13).

## Wiring

The firmware builds for either chip (`firmware/esp32`): the C6 by default, the S3 with
`cargo +esp build-s3`. The signals are the same; the GPIO numbers differ, because the S3's USB is
on GPIO19/20 and its strapping pins are 0/3/45/46.

| Signal | ESP32-C6 GPIO | ESP32-S3 GPIO | Goes to |
|---|---|---|---|
| Zero-cross in | 4 | 4 | ZC opto output, external pull-up (no internal pull), one rising edge per crossing |
| Heater SSR | 5 | 5 | MOSFET → heater SSR input |
| Heater-enable relay | 11 | 18 | MOSFET → relay coil (flyback diode) |
| Pump SSR | 18 | 6 | MOSFET → pump SSR input |
| Solenoid SSR | 19 | 7 | MOSFET → solenoid SSR input |
| Brew switch | 20 | 15 | switch to GND (pull-up) |
| Steam switch | 21 | 16 | switch to GND (pull-up) |
| Power rocker | 1 | 17 | switch to GND (pull-up), always-on wiring |
| MAX31855 SCK / MISO / CS | 6 / 2 / 7 | 12 / 13 / 10 | thermocouple amp |
| ADS1115 SDA / SCL | 22 / 23 | 8 / 9 | 0x48; AIN0 pressure, AIN1 5 V monitor |

The custom board in CIRCUIT.md uses the C6 module. An S3 version would be the same circuit with this pin map.

Mains side (unchanged machine wiring except where noted):
- **Heater:** live → **heater-enable relay** → (stock steam thermostat / limiter) → (thermal fuse) →
  heater SSR → element → neutral.
- **Pump:** live → pump SSR (+ snubber) → pump (thermal fuse if fitted) → neutral.
- **Solenoid:** live → solenoid SSR (+ snubber) → 3-way valve → neutral.
- **Brew-thermostat terminals:** bridged (the probe replaces it), as in GaggiMate's guide.

### Always-on wiring (power rocker as a logic input)

The controller stays powered and the rocker becomes a request: **on = heat,
off = standby**. This lets the machine be woken remotely or on a schedule.
(Remote wake needs the Wi-Fi/HTTP shell, which isn't written yet. Until then
the rocker and the brew/steam switches are the only way to wake it.)

- **Tap mains upstream of the rocker** (the machine's incoming L and N, after
  the inlet), through **one inline 5×20 mm fuse (T500 mA)**, then the MOV, to the
  5 V module and to the board's zero-cross input J1. The loads (heater relay and SSR, pump
  SSR, valve SSR) are fed from the same incoming mains (they used to come off the rocker).
- **Rocker:** disconnect *all* mains from it and wire one pole as a dry contact
  to J11.3/J11.4. Its neon lamp goes dark.
- **The rocker no longer de-energises the machine.** Put a label inside the
  case: "ROCKER DOES NOT ISOLATE: UNPLUG BEFORE OPENING".
- **No auto-off board on US units:** Gaggia's service manual lists the 20-min
  automatic shut-off only for the 230/240 V STAND-BY versions; the 120 V models
  are "No" ([manuals](https://gaggia-na.com/pages/gaggia-classic-pro-evo-e24-manuals)).
  (EU/UK machines: GaggiMate's install guide covers deactivating the Eco PCB.)
- **E24 wiring isn't published** (only the 2019 schematic is). Photograph your
  machine's harness before cutting anything and work out the tap point from it.
- **Behaviour** (engine `power` config, scenarios 30–33):
  - Boots into **Standby**, even if the rocker is on: a power cut never
    starts an unattended heat-up. Switch edges are ignored for 2 s after boot.
  - Rocker on → heat. Rocker off → standby (a running shot is stopped).
  - Brew or steam switch flipped while in standby → wakes it (heats; never
    starts a cold shot).
  - **Auto-standby** after 60 min with nothing happening (`power.auto_standby_min`,
    0 = never). A steam switch left on also times out.
  - In standby the heater-enable relay is open, and the engine watches the
    boiler: if it warms by more than `power.standby_rise_c` (10 °C) with the
    heater off, something is powering it: TEMP_RUNAWAY fault.
- Without the rocker input (stock wiring, rocker still cuts the controller),
  set `ALWAYS_ON = false` in `firmware/esp32/src/main.rs`.

## Should we design a PCB? Yes, in two steps

**Step 1: modules on a carrier (now).** Build v1 from the modules above on
perfboard or a breadboard. Bring it up first in **HIL bridge mode**: the real
ESP32 runs against the emulator, with no mains connected. Then install it. This
proves the pin map, timing and sensors before we freeze a board.

**Step 2: a custom SELV controller board.** Once v1 works:

- ESP32-C6-WROOM-1 module (or a DevKitC socket for easy swapping), USB-C.
- MAX31855 and ADS1115 on board. Thermocouple mini-connector; 3-pin JST for the
  transducer (5 V, signal, GND) with dividers, the 5 V monitor and ESD/TVS
  protection.
- 3× AO3400 SSR drivers with LED indicators to 2-pin screw terminals.
- 2× switch inputs with RC filter and ESD; a spare I2C header (display, scale bridge).
- 2-pin connector to ADS1115 AIN2 for the optional group-head NTC.
- **Isolated zero-cross section**: H11AA1 with ≥6.4 mm creepage and a milled
  slot. This is the only mains on the board, behind a fuse, clearly marked.
- 5 V input from the HLK-PM05 mounted *off-board* by default (an on-board
  footprint behind the same isolation slot is optional).
- 2-layer, ~60 × 80 mm, JLCPCB assembly. About $30–60 for 5 assembled boards.

I can write the board as code (atopile or SKiDL) to produce the KiCad
schematic, netlist and BOM. The layout gets autorouted (freerouting) and then
needs a human review before ordering. That's the next step if you want it.

## Enclosure

- **Where:** inside the Classic's case, on the side or rear panel, as far from
  the boiler as possible. The heater SSR bolts to the metal chassis (it's the
  heatsink) and is **not** in the printed box.
- **Material:** PETG minimum, ASA or PC better. PLA softens at ~55 °C, and the
  case interior reaches 60–70 °C near the boiler.
- **Design:** parametric OpenSCAD around the final board. Standoffs, strain
  relief for the thermocouple and transducer leads, vents, a USB-C cut-out
  reachable from outside. Designed after the board's dimensions are fixed. To
  fit it, I'll need a few measurements of the free space inside your case.
