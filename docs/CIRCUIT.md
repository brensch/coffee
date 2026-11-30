# Controller circuit

The controller board, as code: [`hardware/controller/controller.py`](../hardware/controller/controller.py)
(SKiDL). Running it does four things:
- runs an electrical rules check
- checks **isolation** (mains nets may only touch the zero-cross input)
- checks that the **firmware pin map** lands on the right signals
- checks that every load driver (3 SSRs + heater-enable relay) is held off at boot by a 4.7k gate pull-down
- checks that the relay coil has a flyback diode

Then it writes a KiCad netlist and a BOM:

```sh
python3 -m venv .venv && .venv/bin/pip install -r hardware/controller/requirements.txt
.venv/bin/python hardware/controller/controller.py              # 230 V build
MAINS_V=120 .venv/bin/python hardware/controller/controller.py  # 120 V build
# -> hardware/controller/build/coffee-controller-<V>v.net, bom-<V>v.csv
```

The 230 V and 120 V builds differ only in the two mains resistors of the zero-cross input.

## What gets instrumented

| Quantity | Sensor | Interface | Engine use |
|---|---|---|---|
| Boiler wall temperature | K thermocouple (ungrounded, M4) | MAX31855 → SPI | temperature loop, water observer, faults |
| Pump-side pressure | 0–1.6 MPa ratiometric transducer | ADS1115 AIN0 | pressure loop, flow estimate, OPV/no-water faults |
| 5 V supply | divider | ADS1115 AIN1 | ratiometric correction of pressure (firmware TODO) |
| Group head temperature *(opt)* | 100k NTC ring lug | ADS1115 AIN2 | replaces the portafilter-model guess (TODO) |
| Spare analog *(opt)* | e.g. tank level | ADS1115 AIN3 | – |
| Mains phase / frequency | H11AA1 zero-cross | GPIO4 edge | the tick clock, SSR timing, mains fault |
| Heater current *(opt)* | SCT-013-020 clamp CT | ESP ADC (GPIO0) | proves the heater draws current (SSR stuck on/off, open element) (TODO) |
| Brew / steam switches | front-panel switches as dry contacts | GPIO20/21 | user input |
| Power rocker | front-panel rocker as a dry contact (always-on wiring) | GPIO1 | wake / standby |
| Cup weight | Bluetooth scale | radio | weight stop, puck model (driver TODO) |
| **Actuators** | heater / pump / valve SSRs | GPIO5/18/19 → MOSFET → SSR input | – |
| **Heater-enable relay** | normally-open relay coil, contacts in series with the heater SSR | GPIO11 → MOSFET → coil | opened in standby and on any fault |

## Block diagram

```
 MAINS (machine wiring, unchanged except SSRs)            SELV (≤ 5 V) controller board
 ────────────────────────────────────────────        ┌───────────────────────────────────────────┐
  L/N (upstream of rocker) ─ fuse ─ MOV ─ 5 V module ─ 5V ─▶ J2 ─ D1 ┐                            │
                                                     │ USB-C ─ D2 ┴─ +5V ─ AP2112K ─ +3V3        │
  L/N ─────────────────────────────────── J1 ║slot║ F1 R4 R5 ─▶ H11AA1 ─▶ ZC (GPIO4)               │
                                                     │                                           │
  heater:  L ─ RELAY ─ steam stat ─ fuse ─ SSR1 ─ element ─ N                                       │
             ▲ coil ◀──────────────────────────── J14 ◀─ Q4 ◀─ GPIO11 (+ flyback D11)            │
                                    SSR1 input ◀─ J8 ◀─ Q1 ◀─ GPIO5                               │
  pump:    L ─ SSR2(+snubber) ─ pump ─ N               ◀─ J9 ◀─ Q2 ◀─ GPIO18     ESP32-C6-WROOM-1 │
  valve:   L ─ SSR3(+snubber) ─ 3-way valve ─ N        ◀─ J10◀─ Q3 ◀─ GPIO19                      │
                                                     │                                           │
  thermocouple (in brew-thermostat hole) ────────────▶ J4 ─ MAX31855 ─ SPI (6/2/7)                 │
  pressure transducer (pump outlet tee) ─────────────▶ J5 ─ ÷⅔ ─ ADS1115 AIN0 ┐                    │
                                       +5V ─ ÷⅔ ─────────────────────── AIN1 ├ I2C (22/23)        │
  group NTC (opt) ───────────────────────────────────▶ J6 ─ 10k ref ─── AIN2 │                    │
  spare (opt) ───────────────────────────────────────▶ J7 ──────────── AIN3 ┘                    │
  heater CT clamp (opt, around live wire) ───────────▶ J12 ─ bias ─ GPIO0 (ADC)                    │
  brew / steam / power switches (dry contacts) ──────▶ J11 ─ RC + ESD ─ GPIO20/21/1                │
  I2C expansion (display, scale bridge) ─────────────▶ J15 ─ SDA/SCL                               │
                                                     └───────────────────────────────────────────┘
```

## Blocks and calculations

### Power
- **Off-board 5 V module:** Mean Well **IRM-05-5** ([spec](https://www.meanwell.com/Upload/PDF/IRM-05/IRM-05-SPEC.PDF): 5 V 1 A, UL/IEC 62368-1, < 0.1 W no-load). Its mains side has a **5×20 mm T500 mA fuse** then a MOV: **10D271K for 120 V**, 10D561K for 230 V. With always-on wiring this supply is fed from *upstream* of the power rocker, so the fuse at the tap is the only protection on that branch (the GCP has no internal fuse). Kept off-board: it's a certified part, its heat stays off the PCB, and the PCB stays SELV except the zero-cross island.
- **OR-ing:** D1 (from the HLK) and D2 (from USB VBUS) feed +5V, so the board can be powered from USB on the bench without backfeeding the PC. The SS14 drops about 0.3 V, giving 4.7 V; the transducer's ratiometric correction (AIN1) absorbs that.
- **3.3 V: AP2112K-3.3 (SOT-23-5)**, not an AMS1117. The 1117's ~1.1 V dropout leaves almost no margin from 4.3–4.7 V (USB 4.75 V minus the OR diode), and it needs ESR (tantalum) on its output and can oscillate with the ceramic C4. The AP2112K is 600 mA, ~250 mV dropout, ceramic-stable:

  | | dropout × current | dissipation |
  |---|---|---|
  | Wi-Fi transmit peak (ms bursts) | (4.7 − 3.3) V × 0.35 A | ≈ 0.5 W |
  | average | 1.4 V × ~0.12 A | ≈ 0.17 W |

  The [AP2112 datasheet](https://www.diodes.com/assets/Datasheets/AP2112.pdf) gives θJA 184 °C/W for SOT25: average +31 °C over a 60 °C case interior, ~91 °C junction. (Its maximum junction temperature wasn't part of the check: confirm it in the datasheet.)
- **Budget (5 V):**
  - ESP32 via LDO: 0.12 A average, 0.35 A peak
  - transducer: ~5 mA
  - 3 SSR inputs: ~45 mA
  - heater-enable relay coil: 0.2 A (T9AS1D22-5: 25 Ω, 1 W, [datasheet](https://datasheet.chipsmall.com/T9AS5D12-12/238647.pdf))
  - LEDs: ~16 mA
  - **Total: ≈ 0.4 A average while heating, 0.62 A peak**: fits a 5 W (1 A) module.

### MCU (ESP32-C6-WROOM-1-N8)
- Decoupling 10 µF + 100 nF at pin 2. EN RC (10k / 1 µF) plus a RESET button. A BOOT button on GPIO9 (low at reset = download mode).
- **Native USB** (GPIO12/13 = D−/D+) behind a USBLC6-2SC6, with 5.1k CC pull-downs (USB-C device). That one port does flashing, the `.clog` stream and the HIL bridge.
- **Strapping pins** (datasheet table 4-1):
  - GPIO8 has a 10k pull-up (R39): download mode is GPIO9 low *and* GPIO8 high.
  - GPIO15 has a 10k pull-up (R40). It has no internal pull and the [WROOM-1 datasheet](https://www.espressif.com/sites/default/files/documentation/esp32-c6-wroom-1_datasheet_en.pdf) §4.4 says it must not be left high-impedance; with the default eFuse it's ignored and JTAG goes to USB Serial/JTAG (Table 4-7).
  - GPIO9 has the BOOT button.
  - GPIO4/GPIO5 (MTMS/MTDI) carry zero-cross and the heater drive. Those straps only select an SDIO clock edge, which we don't use, so this is harmless.
- Pins used match `firmware/esp32/src/main.rs`; the build fails if they drift. GPIO1 = power rocker, GPIO11 = heater-enable relay. New on the board, firmware TODO: GPIO0 (heater CT), GPIO3 (status LED), GPIO10 (ADS1115 data-ready). Spare: UART0 on J13, I2C on J15.
- **Every output pin is OFF while the chip is in reset, booting, flashing or halted**: reset leaves the GPIOs as inputs and the 4.7k gate pull-downs hold the MOSFETs off. In normal running, the firmware's 1 s RTC watchdog turns a hang or panic into a reset, which gives the same result.

### Zero cross: the only mains on the board
```
 L ─ F1 100 mA ─ R4 ─┐            ┌─ C (pin 5) ─┬─ R6 47k ─ +3V3
                     ├ H11AA1 1/2 │             ├─ C8 100 pF ─ GND
 N ───────────── R5 ─┘   (LEDs)   └─ E (pin 4) ─ GND        ZC ─▶ GPIO4
            ║ ≥ 6.4 mm creepage, milled slot under the opto ║
                          the firmware uses NO internal pull on GPIO4: R6 is the pull-up
```
- **230 V:** R4 = R5 = 47 kΩ, 1 W, 2512, with working voltage ≥ 250 V.
  - Peak LED current: 325 V / 94 kΩ = **3.5 mA**.
  - Dissipation: 230² / 94k = 0.56 W total, **0.28 W per resistor** (50% derated).
- **120 V:** R4 = R5 = 22 kΩ. Peak 170 V / 44 kΩ = 3.9 mA; 0.16 W each.
- **Pulse width.** The output stays low while the transistor can sink the pull-up current.
  - With 47k (0.07 mA) and a worst-case CTR of about 15%, the LED current must exceed about 0.47 mA. That's |v| > 44 V, so the output is **high for ~0.9 ms, centred on each crossing**.
  - With 10k it would be about 4.4 ms wide. Hence 47k.
- **Timing.** The firmware uses the rising edge, which is about 0.45 ms before the true crossing; `OUTPUT_LEAD_US` absorbs it. Improvement (TODO): timestamp both edges and use the midpoint.
- **F1:** Littelfuse **37201000411**, TR5 372 series, 100 mA time-lag, 250 V, pins 5.08 mm apart ([datasheet](https://www.mouser.com/datasheet/2/240/Littelfuse_Fuse_372_Datasheet_pdf-357504.pdf); part number = 372 + amp code 0100 + packaging 0411). Matches KiCad's `Fuse_Littelfuse_372_D8.50mm` footprint. Check stock when you order.
- **H11AA1SR2M** = H11AA1M in the SMT lead-bend package, tape and reel ([onsemi H11AA1M datasheet](https://www.mouser.com/datasheet/2/149/H11AA1M-278418.pdf): 4170 VAC isolation for 1 min, external creepage and clearance ≥ 7 mm, CTR ≥ 20 % at ±10 mA). Footprint `coffee:H11AA1_SMT_LeadBend` is the datasheet's recommended land pattern (pad gap across the barrier 7.49 mm). The milled slot runs under the package between the pad rows. No drop-in substitute: the LTV-814 is a 4-pin part ([Lite-On datasheet](https://optoelectronics.liteon.com/upload/download/DS70-2015-0025/LTV-814%20series%20Aug25%20revE.PDF)).
- **R4/R5:** 2512, e.g. Vishay CRCW2512 (1 W, 500 V operating, 300 V insulation, [datasheet](https://www.vishay.com/docs/20035/dcrcwe3.pdf)) or KOA HV73 2512 (1 W, 3000 V DC, [datasheet](https://www.koaspeer.com/pdfs/HV73.pdf)). Each sees about half the mains voltage.

### Thermocouple (MAX31855K)
- **The probe must be ungrounded (insulated junction).** The boiler is earthed, and the board's ground reaches the PC over USB. A grounded-junction probe shorts T− to ground: the MAX31855 then reports SCG faults, or worse, picks up ground-loop noise.
- 10 nF across T+/T− (datasheet) and 100 nF on VCC. CS has a 10k pull-up so it's deselected during boot.
- Place the MAX31855 **away from the LDO and the SSR connectors**: its internal cold-junction sensor *is* the board temperature. Run T+/T− as a symmetric pair.

### Pressure, 5 V monitor, NTC, spare (ADS1115)
- **ADC setup:** ±4.096 V range, 860 SPS, address 0x48, I2C pull-ups 4.7k, ALERT/RDY to GPIO10.
- **AIN0, pressure:** 10k / 20k (0.1%) divider, so 4.5 V becomes 3.0 V. That's below VDD + 0.3 V even at full scale (3.3 V is never exceeded), with a PESD5V0 on the connector side.
  - Resolution: 125 µV LSB over 2.67 V for 16 bar ≈ **0.75 mbar** per count.
  - 100 nF filter: fc ≈ 240 Hz. That keeps the pump's 50 Hz stroke ripple, which the engine uses, and kills RF.
- **AIN1, 5 V monitor:** the same divider on +5V. The transducer output is *ratiometric*: pressure = (V0 / V5 − 0.1) / 0.8 × 16 bar. Measuring V5 removes the ±5% supply error and the OR-diode drop.
- **AIN2, group NTC (optional):** 10k 0.1% reference to 3.3 V. A 100k B3950 NTC gives ~1.4 V at 90 °C and ~3.0 V at 25 °C.
- **AIN3, spare** analog input (1k + 100 nF), with 3.3 V on the connector.

### Load drivers (×4: three SSRs + heater-enable relay)
```
 +5V ─┬─────────────── J8.1 (SSR in +)           relay only: D11 SS14, K to +5V,
      └─ R 1k ─ LED ─┐                                       A to the drain (coil flyback)
 GPIO ─ R 100 Ω ─┬── Q AO3400A gate        drain ─ J8.2 (SSR in −)
                 └─ R 4.7k ─ GND           source ─ GND
```
- **SSRs:**
  - Heater: Crydom D2425 (input 3–32 VDC). The Omron G3NA-225B is a **5–24 VDC** input part, also fine here because the MOSFET switches it from the 5 V rail.
  - Pump and valve: Omron G3MB-202P-DC5 ([datasheet](https://people.ece.cornell.edu/land/courses/ece4760/FinalProjects/s2004/daw33/RemoteOutlet/datasheets/D20G3MB0503.pdf): 5 VDC input, zero cross, built-in snubber, 2 A).
  - All **zero-cross types**. The engine only switches whole half-cycles, and the firmware applies outputs about 1.5 ms before the next crossing.
- The **4.7k gate pull-down holds all loads off** while the ESP32 boots, resets or is being flashed (design check #3). Not 100k: GPIO18–21 (pump, valve) have the weak pull-up (45 kΩ typ) **enabled during reset** ([C6 datasheet](https://www.espressif.com/sites/default/files/documentation/esp32-c6_datasheet_en.pdf) Table 2-1 and Table 5-4). With 100k that's ~2.3 V on the gate, above the [AO3400A](https://aosmd.com/res/datasheets/AO3400A.pdf)'s 0.65 V minimum VGS(th): the pump and valve would fire on every reset. 4.7k gives ~0.31 V.
- **Heater-enable relay (J14/Q4):** coil of a TE T9AS1D22-5 ([datasheet](https://datasheet.chipsmall.com/T9AS5D12-12/238647.pdf): 1 NO, 5 V coil 200 mA, contacts on 6.35 mm quick-connects, UL E58304), mounted off-board on the chassis like the SSRs. Its contacts sit in series with the heater SSR. The engine closes it ~4 half-cycles before letting the SSR conduct and drops the SSR before opening it, so in normal use it never makes or breaks load. It only breaks current when the SSR has failed shorted, which is what it's for.
- AO3400A: Vgs(th) ≤ 1.45 V, comfortably on at 3.3 V for a ~15 mA SSR input. The LEDs mirror each output.

### Switches
- Brew, steam and the **power rocker** rewired as **dry contacts** to J11 (1 BREW, 2 STEAM, 3 POWER, 4 GND), which is how GaggiMate does brew/steam. Remove *all* mains wiring from each switch body (never mix mains and SELV on one switch). The switch lamps go dark.
- Each input: 10k pull-up, 1k series, 100 nF (0.1 ms), PESD5V0 at the connector. The leads run near mains wiring inside the case.

### Heater current (optional)
- **SCT-013-020** clamp CT (20 A gives 1 V, burden built in) around the heater *live* wire. It's non-invasive and inherently isolated.
- Biased at 1.65 V (10k/10k + 10 µF) into GPIO0 (ADC1_CH0) through 1k / 1 nF.
- The ESP samples it to confirm that "heater commanded" matches "current flowing". That catches the SSR stuck-on/off and open-element faults directly, rather than inferring them from temperature after 60 s.

## Layout (generated: `hardware/controller/layout.py`)

The board is laid out as code too, in KiCad 9:

```sh
python3 hardware/controller/layout.py   # needs KiCad 9 (pcbnew), pip kinet2pcb, Freerouting 2.5 (Java)
# -> build/coffee-controller.kicad_pcb, build/fab/ (gerbers zip, drill, placement CSV, 3D render)
```

It places every part from a table, draws the outline, the slot and the keep-outs, autoroutes with
Freerouting, hand-draws the mains tracks, pours GND on both layers, adds collision-checked
stitching vias, then runs KiCad's DRC with the custom rules in `build/coffee-controller.kicad_dru`.
It **refuses to finish unless DRC reports 0 unconnected items and 0 errors** (Freerouting isn't
deterministic, so it retries). Open the result in KiCad and review it before ordering.

- **2 layers, 80 × 76 mm**, GND pour both sides. Default 0.25 mm tracks / 0.2 mm clearance;
  power 0.4 mm; relay coil 0.5 mm; mains 1.0 mm; vias 0.6/0.3 mm.
- **Module:** top edge, antenna end hanging 6 mm off the board (Espressif HW design guidelines,
  "Positioning a Module on a Base Board"). The footprint takes the WROOM-1 or WROOM-1U; the BOM
  uses the **1U** with an external antenna because the board lives inside a steel case.
- **Mains island (bottom-left):** J1, F1, R4, R5 and U5's mains pins, inside a box nothing else may
  enter, surrounded by a 6.5 mm copper keep-out, with a 1 mm milled slot from the board edge up
  under U5. DRC rule: mains to any other copper ≥ 6.4 mm. **Measured minimum: 7.1 mm** (mains
  track to the GND pour; a rule set to 8 mm flags it, at 6.4 mm nothing).
- **Load terminals** along the bottom edge (wires drop to the SSRs), sensor/switch terminals on the
  right edge, USB-C on the left edge away from the antenna, MAX31855 in the top-right corner away
  from the LDO and the drivers. Screw-terminal wire openings face the board edges (checked against
  the KiCad 3D models).
- **4 × M3** non-plated mounting holes.
- **Silkscreen** carries "MAINS – J1: 1=N 2=L" and "6.4 mm ISOLATION, NO COPPER" in the barrier band.
  Small passives' references are on the fab layer (see the placement CSV).
- **Enclosure required** (PETG/ASA; the case reaches 60–70 °C, HARDWARE.md).

**Before ordering:** open the board in KiCad and look at it yourself (especially the mains island and
the module footprint against the datasheet drawing), and check JLC's DFM preview. For assembly,
JLC needs LCSC part numbers mapped to the BOM; those aren't in this repo yet.

## Board BOM (generated)
The exact list with references, values, footprints and populate flags is
`hardware/controller/build/bom-230v.csv` (and `-120v`): 99 parts. Key ICs:

| Ref | Part | MPN |
|---|---|---|
| U2 | ESP32-C6 module, 8 MB | ESP32-C6-WROOM-1-N8 |
| U3 | thermocouple converter | MAX31855KASA+T |
| U4 | 16-bit ADC | ADS1115IDGSR |
| U5 | AC-input optocoupler | onsemi H11AA1SR2M |
| U1 | 3.3 V LDO (SOT-23-5) | AP2112K-3.3TRG1 |
| U6 | USB ESD | USBLC6-2SC6 |
| Q1–Q4 | SSR + relay drivers | AO3400A |
| F1 | zero-cross fuse, 100 mA T, 250 VAC | Littelfuse TR5 372-series (or Schurter MSF 250) |
| J3 | USB-C | GCT USB4105-GF-A |

Footprints are standard KiCad library names (verified against kicad-footprints master), **except the ESP32-C6-WROOM-1**: the official library has none (only the C6-MINI-1). The netlist uses `coffee:ESP32-C6-WROOM-1`, which has to be created from the [WROOM-1 datasheet](https://www.espressif.com/sites/default/files/documentation/esp32-c6-wroom-1_datasheet_en.pdf) land pattern before layout.

## Off-board BOM (both v1 modules and v2 board)

| Item | Part | Qty |
|---|---|---|
| Mains tap fuse | inline 5×20 mm holder + T500 mA fuse, at the tap upstream of the rocker (feeds the 5 V module and J1) | 1 |
| 5 V supply | Mean Well IRM-05-5 + MOV after the fuse (10D271K at 120 V, 10D561K at 230 V) | 1 |
| Heater SSR | Crydom D2425 on an aluminium heatsink sized from the datasheet derating chart, thermal pad, KS101 cover | 1 |
| Heater-enable relay | TE T9AS1D22-5 (1 NO, 5 V coil, QC contacts) | 1 |
| Pump / valve SSR | Omron G3MB-202P-DC5 (zero cross, built-in snubber) | 2 |
| Thermocouple | K-type, **ungrounded junction**, M4 thread, glass-fibre lead | 1 |
| Pressure transducer | 0–1.6 MPa, 5 V, 0.5–4.5 V, **G1/4 male** | 1 |
| Plumbing | GaggiMate plumbing kit (G1/8 elbow + push tee, 0406 PTFE tube, G1/4 transducer fitting) | 1 |
| Group NTC *(opt)* | 100k B3950 ring-lug NTC | 1 |
| Heater CT *(opt)* | YHDC SCT-013-020 | 1 |
| Scale | Bluetooth (Decent / Bookoo / Acaia) | 1 |
| Wiring | **16 AWG** silicone for the heater path (11–12 A at 120 V), 18 AWG other mains, 22–24 AWG signal (300 V+ insulation: it runs beside mains), Faston 6.3 mm (check for 4.8 mm tabs on your machine), ferrules, fibreglass sleeve | – |
| USB isolator | ADuM3160-based (Analog Devices datasheet: full/low speed 12/1.5 Mbps, 2500 V rms for 1 min, UL 1577), for any laptop connection while on mains | 1 |
| Enclosure | PETG/ASA print (OpenSCAD, after layout) | 1 |

## Bring-up (board, before the machine)
1. **USB only, no mains.** 3.3 V present; the board enumerates as a USB serial/JTAG device. Flash the bridge build and run `coffee-emu serve --engine-serial …`, so the real board runs against the emulated machine.
2. **Sensors on the bench:**
   - thermocouple ~room temperature, pinched ~35 °C
   - transducer 0 bar, AIN1 ≈ 3.13 V on USB power
   - NTC ~3.0 V at room temperature
   - switch inputs toggle
3. **SSR and relay outputs into LEDs/loads off-mains.** All off during reset and flashing (watch the LEDs while holding RESET; measure each gate: < 0.4 V).
4. **Watchdog and no-host test:** power from the 5 V input with USB unplugged for an hour; the outputs must keep following the engine (the USB log must not stall the loop).
5. **Zero cross, mains in a closed box:** a scope on ZC shows ~0.9 ms pulses every 10.0 ms (50 Hz) or 8.33 ms (60 Hz). The firmware reports the half-period.
6. Then follow INSTALL.md §3.

## Firmware TODOs this board enables
- AIN1 ratiometric pressure correction
- AIN2 group NTC feeding the portafilter model
- GPIO0 heater-current fault check (also: current while the heater is commanded off = SSR stuck, open the relay)
- GPIO3 status LED
- ZC midpoint timing
- the Bluetooth scale driver

Each needs a matching emulator sensor model, so the work stays emulation-first.
