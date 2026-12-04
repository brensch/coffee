//! The ESP32-C6 low-power (LP) core: a sensor front end and an independent safety supervisor.
//!
//! The LP core is a second RISC-V CPU (about 20 MHz, 16 KB of its own RAM) that keeps running when
//! the main (HP) core stalls on a flash erase, panics or hangs. It owns the thermocouple I2C bus
//! (LP I2C on GPIO6/7), publishes readings to the HP core through a [`mailbox::Mailbox`] in LP RAM,
//! and drives one LP GPIO, `ARM`, that the board ANDs with the heater, pump and valve drives.
//! [`cutout::Cutout`] decides `ARM`: high only while the LP core has a recent reading below a hard
//! temperature ceiling.
//!
//! Everything here is plain integer code with no allocation, so the same functions run on the
//! LP core, in the HP firmware, in the emulator and in host unit tests. See docs/LP-CORE.md.

#![no_std]

pub mod mailbox;
pub mod cutout;
pub mod tc;
pub mod typek_int;
