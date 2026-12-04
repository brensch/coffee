# The low-power (LP) core

The ESP32-C6 has a second RISC-V core: the LP core, about 20 MHz, with 16 KB of its own RAM and
access only to the LP peripherals (GPIO0-7, LP I2C on GPIO6/7, LP UART). It keeps running while
the main (HP) core is stalled by a flash erase, busy with Wi-Fi, panicking or hung.

We give it two jobs:

1. **Sensor front end.** It owns the thermocouple bus (MCP3421 + TMP117 on LP I2C) and publishes
   each fresh conversion to the HP core through a mailbox in LP RAM. The HP engine consumes it
   exactly as it consumed its own I2C reads before.
2. **Over-temperature cutout.** It drives one LP GPIO, `ARM` (GPIO2), that the board ANDs with
   the heater, pump and valve drives. `ARM` is high only while the LP core has a reading no older
   than 2 s and the boiler is below 160 °C (with 10 °C of hysteresis on the way back). The ceiling
   is a constant in the LP program: no HP setting, API call or bug can raise it.

## Simple by design

There is no cross-core heartbeat or arming handshake. Liveness comes from mechanisms we already
have:

| Failure | What catches it |
|---|---|
| HP core stalls or hangs | RTC watchdog (250 ms) resets the chip; every output drops |
| LP core stalls, hangs or panics | its readings stop changing; the engine's stale-thermocouple fault turns the heater off, and the HP restarts the LP core |
| Thermocouple bus stuck | every LP I2C transaction has a 5 ms deadline (`firmware/lp/src/i2c.rs`); the readings go stale, as above, and `ARM` drops after 2 s |
| Boiler overheats while the HP believes all is well | `ARM` drops at 160 °C, independently of the HP core |
| Heater SSR shorted / chip dead | not this layer: the boiler's thermostats and thermal fuse, and the smart plug |

The LP core is on the same chip, power and reset as the HP core, so it is a second line of
defence against software failures, not against hardware ones.

## Code

| Path | What |
|---|---|
| `crates/coffee-lp` | shared, `no_std`, no alloc, no floats: mailbox layout, `Cutout`, MCP3421/TMP117 decoding, integer type K maths. Unit-tested on the host |
| `firmware/lp` | the LP program (3.7 KB). Built on its own: `cd firmware/lp && cargo build --release` |
| `firmware/esp32` | (to do) embeds the LP ELF with `esp_hal::load_lp_code!`, starts it, reads the mailbox |

### Mailbox

The last 256 bytes of LP RAM (`0x5000_3F00`); the LP linker script (`firmware/lp/link-coffee-lp.x`)
ends the LP program's RAM and stack below it and asserts so. Every word is written only by the LP
core with volatile stores; the sensor record is behind a sequence lock so the HP core never reads
half an update. The HP side must not place anything of its own in LP RAM (`#[ram(rtc_fast)]`
statics would collide with the LP program).

### Integer temperature

The LP core has no FPU and no room for soft-float code, and it never needs degrees: it compares
EMFs. Hot-junction EMF = measured EMF + `E(cold junction)`, with `E` a cubic fit to NIST ITS-90
over -10..85 °C (within 1 µV, about 0.03 °C; tested against the reference function). The ceiling
is `E(160 °C)` = 6540 µV.

## HP-side integration (to do)

1. Select the XTAL_D2 (20 MHz) LP clock: `LpCore::new_with_clock(.., LpCoreClockSource::XtalD2Clk)`
   (the LP program's millisecond clock assumes it).
2. Configure LP I2C on GPIO6/7 (esp-hal `LpI2c::new`, 100 kHz) and hand GPIO2 to the LP core as a
   `LowPowerOutput`.
3. `load_lp_code!("../lp/target/riscv32imac-unknown-none-elf/release/coffee-lp-core")` and run it;
   `build.rs` builds the LP crate first (with a clean environment: the HP `rustflags` must not leak).
4. The control loop reads `Mailbox::read_sample()` instead of the I2C bus; a sample whose
   `tc_count` hasn't changed is "no fresh conversion", exactly as before.
5. If the readings stay stale for 2 s, raise the existing thermocouple fault and restart the LP
   core (`LpCore::stop` then run again).
6. Show `reason`, `trips` and `i2c_errors` in telemetry.
7. `coffee-board::tc` becomes a re-export of `coffee_lp::tc`.

## Emulator (to do)

Run `Cutout` in lockstep in the emulator between the engine's actuator frame and the physics, fed
from the same simulated MCP3421/TMP117 readings, and add scenarios: engine commands heat past
160 °C (probe-offset fault) and `ARM` drops; the LP readings stop and the engine faults.

## Hardware

**Devkit prototype** (no board change): MCP3421 and TMP117 breakouts (plus, later, an
MB85RC256V FRAM, Adafruit 1895) on GPIO6 (SDA) / GPIO7 (SCL) with 4.7k pull-ups to 3.3 V; an LED
on GPIO2 stands in for `ARM`.

**Board respin:**
- Move the thermocouple I2C from GPIO8/9 to GPIO6/7, and the brew/steam switches off GPIO6/7.
  Mind the strapping pins: GPIO9 low at reset selects download mode, so a switch closed to ground
  at power-up must not sit on it.
- `ARM` (GPIO2) gates the drive of all three loads, failing safe: pulled down, so a reset or an
  unprogrammed LP core means off. One way: `ARM` switches the supply of the three opto/SSR LED
  drivers through an N-FET and a P-FET (AO3400A / AO3401A, already on the BOM).
- Optional: an I2C FRAM (MB85RC256V, 32 KB, or FM24V10, 128 KB) on the same bus, for an
  event log that never erases flash.
