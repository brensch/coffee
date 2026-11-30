# Wiring: always-on install in a Gaggia Classic Pro E24 (120 V)

This is the machine-side wiring for the controller board, with the controller
always powered and the front power rocker used as a logic input (HARDWARE.md,
"Always-on wiring"). It's written as **functional series chains**, not wire
colours. Gaggia hasn't published an E24 wiring schematic: only the 2019
machine's (SIN035R 100/120 V, `hardware/datasheets/GAGGIA_CLASSIC_2019_120V_Wiring_Schematic.pdf`),
and the E24 uses its own harness ("WIRING CLASSIC EVO 100-120V ASS",
E24 parts list Exp.EG1003 Rev.01, `hardware/datasheets/Gaggia_E24_parts_diagram.pdf`).
**Photograph your machine's wiring before touching anything** and map each
chain below onto it. If something doesn't match, stop and check.

Unplug the machine before opening it. After this conversion **the rocker no
longer isolates anything**: fit the label "ROCKER DOES NOT ISOLATE: UNPLUG
BEFORE OPENING" inside the case.

## What the sources say about the stock machine

| Fact | Source |
|---|---|
| Inlet: IEC C13 cord socket; cord L = black, N = white, earth = yellow/green (US cord) | 2019 120 V schematic; E24 parts list items 106/107 |
| Front on/off, coffee and steam switches are 6-terminal switch bodies; on/off and coffee are double-pole | 2019 120 V schematic |
| Indicator lamps (on/off, coffee temp, steam temp) are separate 2-wire lamps | 2019 120 V schematic |
| Boiler thermal fuse 184 °C; coffee thermostat 107 °C; steam thermostat 145 °C | 2019 120 V schematic; E24 parts list (thermostats 107 °C / 145 °C) |
| No mains fuse anywhere in the machine | 2019 120 V and 230 V schematics |
| No auto-off ("eco") board on 120 V models | Gaggia service manual rev04 (`Gaggia_Classic_service_manual_rev04.pdf`) |
| 2019 machine has a cup heater; the E24 parts list shows none | 2019 schematic vs E24 parts list: **check yours** |
| Pump (120 V): Ulka EFP5/S 120 V 60 Hz | E24 parts list item 207 |

## The chains

`L` and `N` below mean the machine's **incoming** live and neutral, i.e. the
inlet side, *before* the rocker. Everything that used to come off the rocker
now comes from here.

```
INLET L ──┬── [inline 5×20 T500 mA fuse] ──┬── MOV 10D271K ──┐
          │                                ├── IRM-05-5  AC/L │
          │                                └── board J1.2 (L) │   (zero-cross sense)
INLET N ──┼───────────────────────────────────┬──────────────┘
          │                                   ├── IRM-05-5  AC/N
          │                                   └── board J1.1 (N)
          │
          ├── heater-enable relay (NO) ── steam thermostat 145 °C ── thermal fuse 184 °C ── SSR D2425 (load) ── ELEMENT ── N
          ├── SSR G3MB-202P (pump)  ── PUMP  ── N
          └── SSR G3MB-202P (valve) ── 3-WAY SOLENOID ── N

EARTH (yellow/green): inlet earth ── chassis ── boiler (unchanged), plus the SSR heatsink.
```

1. **Supply tap (new).** From the inlet L, through an inline 5×20 mm fuse
   holder with a T500 mA fuse, to the 5 V module's AC input and the board's
   J1.2. From inlet N to the module's other AC input and J1.1. The MOV goes
   across L–N *after* the fuse. Use Wago 221 or crimped ring/fork terminals,
   not twisted joints. (J1 pin order is 1 = N, 2 = L; it's printed on the board next to J1.)
2. **5 V module → board J2:** module +V to J2.1, −V to J2.2.
3. **Heater.** In series, in this order: inlet L → **heater-enable relay
   contacts** (T9AS1D22-5 quick-connects) → steam thermostat → thermal fuse →
   **heater SSR** load terminals → element → N. The brew thermostat is
   removed (the thermocouple goes in its hole) and its two wires are bridged,
   as in GaggiMate's install guide. Leave the thermal fuse where it is
   physically and electrically; it only has to stay *in series*.
   Heater path wire: 16 AWG silicone (the 120 V element is 1370 W, about 11.4 A).
4. **Pump:** inlet L → G3MB-202P (pump) → pump → N.
5. **Solenoid valve:** inlet L → G3MB-202P (valve) → valve → N.
6. **Switches (low voltage only).** Remove *every* mains wire from the on/off,
   coffee and steam switch bodies. Then wire one pole of each as a dry
   contact: coffee → J11.1, steam → J11.2, on/off → J11.3, the other side of
   all three → J11.4 (GND). Never leave a mains wire on a switch that also
   carries low voltage.
7. **Lamps:** disconnected. Insulate and tie back their wires (or remove them).
8. **Cup heater (if your machine has one):** it used to be switched by the
   rocker. Either leave it disconnected and insulated, or put it on its own
   switched feed. Don't wire it to the unswitched inlet.
9. **SSR and relay inputs (low voltage):** J8 → heater SSR input, J9 → pump
   SSR, J10 → valve SSR, J14 → relay coil (pin 1 is +5 V, pin 2 is switched
   low; the board has the flyback diode).
10. **Sensors:** J4 thermocouple (1 = T+, 2 = T−, **ungrounded junction only**:
    the MAX31855 datasheet says T− must not connect to GND), J5 pressure
    transducer (1 = +5 V, 2 = signal, 3 = GND). J6 (group NTC) and J12
    (heater CT) are optional.
11. **Antenna:** the ESP32-C6-WROOM-1U's U.FL connector to a 2.4 GHz antenna
    mounted outside the steel case (or at a plastic opening). Espressif
    recommends ≥ 15 mm of clearance around the antenna in the enclosure.

## Checks before mains (unplugged, multimeter)

| Check | Expect |
|---|---|
| Inlet earth pin → chassis, boiler, SSR heatsink | < 1 Ω |
| Inlet L / N → earth | open (> 1 MΩ on the meter's top range) |
| Rocker on and off: inlet L → heater relay common | **continuous in both positions** (the rocker no longer switches it) |
| Each switch body: any terminal → inlet L or N | open (no mains left on the switches) |
| J11.1/2/3 → J11.4 | closes when the matching switch is on |
| Element resistance (heater leads disconnected from the SSR) | record it: P = V²/R checks the 1370 W rating |
| Thermocouple T+ / T− → boiler | open (ungrounded probe) |

Then follow INSTALL.md §3 "First power-on", starting with the relay coil
(J14) unplugged.
