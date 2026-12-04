//! The ESP32-C6 LP core program. See crates/coffee-lp and docs/LP-CORE.md.
//!
//! Every 10 ms: poll the MCP3421 (every 50 ms), and when it has a fresh conversion read the TMP117
//! too and publish both to the mailbox; then step the cutout and drive `ARM` (GPIO2).
//!
//! The HP core loads and starts this program, and must first: select the XTAL_D2 (20 MHz) LP
//! clock (this program's millisecond clock assumes it), configure LP I2C on GPIO6/7, and hand
//! GPIO2 to the LP core as an output. Nothing here waits without a deadline: every I2C
//! transaction gives up after 5 ms.

#![no_std]
#![no_main]

mod i2c;

use coffee_lp::cutout::{Config, Cutout};
use coffee_lp::mailbox::{LAYOUT, MAGIC, Mailbox, Sample};
use coffee_lp::tc::{self, Mcp3421};
use esp_lp_hal::delay::Delay;
use esp_lp_hal::gpio::Output;
use esp_lp_hal::prelude::*;

/// LP clock: XTAL_D2, 20 MHz.
const CYCLES_PER_MS: u64 = 20_000;
const LOOP_MS: u32 = 10;
/// Poll the ADC every this many loops (it converts every ~267 ms).
const ADC_EVERY: u32 = 5;

/// The 64-bit cycle counter, read consistently across the two halves.
pub fn cycles() -> u64 {
    loop {
        let hi: u32;
        let lo: u32;
        let hi2: u32;
        unsafe {
            core::arch::asm!("csrr {0}, mcycleh", "csrr {1}, mcycle", "csrr {2}, mcycleh",
                out(reg) hi, out(reg) lo, out(reg) hi2);
        }
        if hi == hi2 {
            return ((hi as u64) << 32) | lo as u64;
        }
    }
}

fn now_ms() -> u32 {
    (cycles() / CYCLES_PER_MS) as u32
}

#[entry]
fn main(mut arm: Output<2>) -> ! {
    arm.set_output(false);
    let mb = unsafe { Mailbox::at_lp_ram() };
    let mut bus = unsafe { i2c::I2c::steal() };
    let delay = Delay;
    let mut cutout = Cutout::new(Config::DEFAULT);

    let mut tc_count = 0u32;
    let mut cj_count = 0u32;
    let mut cj_cc: Option<i32> = None;
    let mut errors = 0u32;
    let mut configured = false;

    mb.magic.set(MAGIC);
    mb.layout.set(LAYOUT);

    let mut k = 0u32;
    let mut next = now_ms();
    loop {
        let mut fresh = None;
        if k.is_multiple_of(ADC_EVERY) {
            if !configured {
                configured = bus.write(tc::MCP3421_ADDR, &[tc::MCP3421_CONFIG]).is_ok();
                if !configured {
                    errors = errors.wrapping_add(1);
                }
            } else {
                let mut b = [0u8; 4];
                match bus.read(tc::MCP3421_ADDR, &mut b) {
                    Err(_) => {
                        errors = errors.wrapping_add(1);
                        configured = false;
                    }
                    Ok(()) => match tc::mcp3421_decode(b) {
                        Mcp3421::Misconfigured => configured = false,
                        Mcp3421::Stale => {}
                        Mcp3421::Fresh(uv) => {
                            let mut t = [0u8; 2];
                            match bus.write_read(tc::TMP117_ADDR, &[tc::TMP117_REG_TEMP], &mut t) {
                                Ok(()) => {
                                    if let Some(c) = tc::tmp117_centi(t) {
                                        cj_cc = Some(c as i32);
                                        cj_count = cj_count.wrapping_add(1);
                                    }
                                }
                                Err(_) => errors = errors.wrapping_add(1),
                            }
                            tc_count = tc_count.wrapping_add(1);
                            if let Some(cj) = cj_cc {
                                fresh = Some((uv, cj));
                                mb.write_sample(Sample { tc_uv: uv, tc_count, cj_cc: cj, cj_count });
                            }
                        }
                    },
                }
            }
        }

        let now = now_ms();
        arm.set_output(cutout.step(now, fresh));
        mb.lp_ms.set(now);
        mb.i2c_errors.set(errors);
        mb.reason.set(cutout.reason() as u32);
        mb.trips.set(cutout.trips());

        k = k.wrapping_add(1);
        next = next.wrapping_add(LOOP_MS);
        let wait = next.wrapping_sub(now_ms());
        if wait <= LOOP_MS {
            delay.delay_millis(wait);
        } else {
            // late (a slow bus): don't try to catch up
            next = now_ms();
        }
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    // Loads off. The readings stop, so the HP core faults on a stale thermocouple and restarts us.
    if let Some(mut arm) = unsafe { esp_lp_hal::gpio::conjure_output::<2>() } {
        arm.set_output(false);
    }
    loop {
        unsafe { core::arch::asm!("wfi") };
    }
}
