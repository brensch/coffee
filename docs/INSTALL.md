# Install

## 1. Software (your PC)

```sh
# Rust + targets
rustup target add riscv32imac-unknown-none-elf wasm32-unknown-unknown
cargo install espflash trunk          # flashing + UI bundler

# Build and check everything in emulation
cargo build --release
(cd ui && trunk build --release)
./target/release/coffee-emu test      # all scenarios should pass
./target/release/coffee-emu serve --spawn-engine   # UI at http://localhost:8080
```

On WSL, pass the ESP32's USB device through with `usbipd` (Windows) to get
`/dev/ttyACM0`.

## 2. Bench bring-up (no mains, no machine)

1. Wire the ESP32, MAX31855 + thermocouple, ADS1115 + transducer, and the switch
   inputs on the bench. Power over USB.
2. **Bridge mode (hardware-in-the-loop):**
   `cd firmware/esp32 && cargo run --release --features bridge`, then
   `coffee-emu serve --engine-serial /dev/ttyACM0`.
   The real chip now runs the real engine against the emulated machine. Pull
   shots in the UI and run the scenarios from Experiments.
3. **Machine mode on the bench:** `cargo run --release`. It boots into
   **standby** (always-on firmware): flip the power-rocker input (J11.3 to GND)
   to wake it. Check the thermocouple reads room temperature (and ~37 °C
   pinched in your fingers). Check the pressure reads 0 bar, and the switches
   toggle. The relay LED comes on at wake, then the heater SSR LED blinks with
   heater demand. Hold RESET and while flashing: every output LED stays off
   (gate voltages < 0.4 V). Capture the log
   (`coffee-emu capture … --out bench.clog`) and inspect it
   (`coffee-emu log bench.clog`).
4. Check the zero-cross path with the ZC detector on mains *in a closed box*:
   the firmware measures a 10.0 ms (50 Hz) or 8.33 ms (60 Hz) half-period.
5. **No-host test:** power the board from its 5 V input with USB unplugged for
   an hour, outputs into LEDs. They must keep following the engine (the USB
   log never blocks; the 1 s watchdog resets a hung loop).

## 3. Machine install (unplugged; get it checked if unsure)

1. Unplug, drain, let it cool. Photograph all wiring before touching it.
2. Remove the brew thermostat. Fit the M4 thermocouple **hand-tight**. Bridge
   the brew-thermostat wires (GaggiMate GCP guide, BT.A to BT.B).
3. **Keep the 145 °C steam thermostat and the thermal fuse in
   series** with the heater SSR.
4. Fit the pressure T-fitting at the pump outlet. Run the pump with the case
   open and check for leaks at room temperature *and* hot.
5. Mount the heater SSR on its aluminium heatsink (thermal pad) and fit its
   terminal cover. Mount the heater-enable relay; wire it in series with the
   SSR in the heater live (16 AWG). Mount the pump and solenoid SSRs with snubbers.
6. **Always-on wiring** (HARDWARE.md): tap the incoming L/N *upstream of the
   rocker* through the inline T500 mA fuse, then the MOV, to the 5 V module and
   board J1; feed the loads from the incoming mains too. Remove all mains from
   the rocker, brew and steam switches and wire them as dry contacts to J11.
   Check for (and deal with) an auto-off board. Fit the label "ROCKER DOES NOT
   ISOLATE: UNPLUG BEFORE OPENING". Check earth continuity (chassis, boiler,
   heatsink) with the multimeter.
7. Mount the controller box away from the boiler. Route the thermocouple and
   signal wires away from mains, using fibreglass sleeve near the boiler.
8. **First power-on:** start with the heater relay coil (J14) unplugged, so
   the heater can't run. It boots into standby: confirm nothing heats. Flip
   the rocker on, check pressure and pump. Then plug J14 back in and watch
   the first heat-up live, hand on the plug. Flip the rocker off and confirm
   the heater stops and the relay clicks open.
9. Run the calibration logs ([CALIBRATION.md](CALIBRATION.md)), fit the model,
   re-run `coffee-emu test`, and update the engine config.
