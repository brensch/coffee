//! ESP32-C6 firmware.
//!
//! This is the ESP32 shell around `coffee_node::Node`, the same node the PC
//! binary runs. All behaviour (engine, profiles, shot recording, API) lives there.
//!
//! Default build: drives the real machine. Every mains zero crossing it samples
//! the sensors into a `SensorFrame`, ticks the node, and applies the
//! `ActuatorFrame` to the SSR / triac / solenoid pins. Each tick is also streamed
//! over USB as the binary `.clog` format (`coffee-emu capture`), so
//! `coffee-emu fit` can calibrate the model from real hardware.
//!
//! `--features bridge`: hardware-in-the-loop. Sensor frames arrive from the
//! emulator over USB (lockstep wire protocol) instead of from the pins, so the
//! real chip runs the real engine against the emulated machine. Machine outputs
//! are held off.
//!
//! Pin map (ESP32-C6; the S3 map is in `main`). Outputs drive AO3400 low-side
//! MOSFETs (gate pulled down on the board), so every load is OFF while the chip
//! is in reset, booting, flashing or halted.
//!
//! | Signal                    | C6 GPIO | Notes                                  |
//! |---------------------------|---------|----------------------------------------|
//! | Zero-cross in             | 4       | opto output, EXTERNAL pull-up (board R6); high pulse at each crossing |
//! | Heater SSR                | 5       | MOSFET -> zero-cross SSR input, active high |
//! | Pump SSR                  | 18      | MOSFET -> zero-cross SSR input, active high |
//! | 3-way solenoid SSR        | 19      | MOSFET -> zero-cross SSR input, active high |
//! | Heater-enable relay       | 11      | MOSFET -> relay coil (series with heater SSR) |
//! | Brew switch in            | 20      | dry contact to GND, pull-up            |
//! | Steam switch in           | 21      | dry contact to GND, pull-up            |
//! | Power rocker in           | 1       | dry contact to GND, pull-up (always-on wiring) |
//! | MAX31855 SCK / MISO / CS  | 6 / 2 / 7 |                                      |
//! | ADS1115 SDA / SCL         | 22 / 23 | address 0x48, AIN0 = pressure          |
//!
//! Safety nets in this shell (the engine has its own):
//! - RTC watchdog (1 s): a hung or panicked loop resets the chip, and reset
//!   leaves every output pin floating, i.e. OFF via the gate pull-downs.
//! - Zero-cross timeout: no mains crossings for 50 ms => all outputs off.
//! - The USB log never blocks: with no host attached (the normal case inside
//!   the machine) bytes that don't fit the FIFO are dropped.

#![no_std]
#![cfg_attr(feature = "bridge", allow(dead_code, unused_imports))]
#![no_main]

extern crate alloc;

use coffee_api::Info;
use coffee_io::{SensorFrame, input};
use coffee_node::tlog::{LogWriter, Outputs};
use coffee_node::{MemStorage, Node, NodeOptions};
use core::fmt::Write as _;
use esp_backtrace as _;
use esp_hal::clock::CpuClock;
use esp_hal::gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull};
use esp_hal::i2c::master::{Config as I2cConfig, I2c};
use esp_hal::rtc_cntl::{Rtc, RwdtStage};
use esp_hal::spi::Mode;
use esp_hal::spi::master::{Config as SpiConfig, Spi};
use esp_hal::time::{Duration, Instant, Rate};
use esp_hal::usb::usb_serial_jtag::UsbSerialJtag;

esp_bootloader_esp_idf::esp_app_desc!();

const ADS1115_ADDR: u8 = 0x48;
/// Continuous conversion, AIN0 vs GND, +/-4.096 V, 860 SPS, comparator off.
const ADS1115_CONFIG: [u8; 3] = [0x01, 0x42, 0xE3];
/// Zero-cross edges closer than this are treated as noise.
const ZC_DEBOUNCE_US: u64 = 6_000;
/// No zero crossing for this long => mains lost or detector broken: all off.
const ZC_TIMEOUT_US: u64 = 50_000;
/// Apply outputs this long before the predicted next zero crossing, so
/// zero-cross SSRs (which can only turn on near 0 V) switch exactly at it.
/// Calibrate against the zero-cross module's pulse offset with a scope.
const OUTPUT_LEAD_US: u64 = 1_500;
/// The controller is wired upstream of the power rocker, which is a logic
/// input (docs/HARDWARE.md, "Always-on wiring"). Boots into Standby. Set to
/// `false` only if the rocker still cuts power to the controller.
const ALWAYS_ON: bool = true;
/// Reset the chip if the main loop stops for this long.
const WATCHDOG_MS: u64 = 1_000;
/// Platform string reported by the API.
#[cfg(feature = "esp32c6")]
const PLATFORM: &str = "esp32c6";
#[cfg(feature = "esp32s3")]
const PLATFORM: &str = "esp32s3";

fn now_us() -> u64 {
    Instant::now().duration_since_epoch().as_micros()
}

#[esp_hal::main]
fn main() -> ! {
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    esp_alloc::heap_allocator!(size: 160 * 1024);

    let mut usb = UsbSerialJtag::new(p.USB_DEVICE);

    // Pin map per chip. Same signals, different GPIO numbers: the S3's USB lives
    // on GPIO19/20, and its strapping pins are 0, 3, 45, 46 (all avoided).
    #[cfg(feature = "esp32c6")]
    let (
        zc_pin,
        heater_pin,
        pump_pin,
        valve_pin,
        brew_pin,
        steam_pin,
        sck_pin,
        miso_pin,
        cs_pin,
        sda_pin,
        scl_pin,
    ) = (
        p.GPIO4, p.GPIO5, p.GPIO18, p.GPIO19, p.GPIO20, p.GPIO21, p.GPIO6, p.GPIO2, p.GPIO7,
        p.GPIO22, p.GPIO23,
    );
    #[cfg(feature = "esp32c6")]
    let (power_pin, relay_pin) = (p.GPIO1, p.GPIO11);
    #[cfg(feature = "esp32s3")]
    let (
        zc_pin,
        heater_pin,
        pump_pin,
        valve_pin,
        brew_pin,
        steam_pin,
        sck_pin,
        miso_pin,
        cs_pin,
        sda_pin,
        scl_pin,
    ) = (
        p.GPIO4, p.GPIO5, p.GPIO6, p.GPIO7, p.GPIO15, p.GPIO16, p.GPIO12, p.GPIO13, p.GPIO10,
        p.GPIO8, p.GPIO9,
    );
    #[cfg(feature = "esp32s3")]
    let (power_pin, relay_pin) = (p.GPIO17, p.GPIO18);

    let mut heater = Output::new(heater_pin, Level::Low, OutputConfig::default());
    let mut pump = Output::new(pump_pin, Level::Low, OutputConfig::default());
    let mut valve = Output::new(valve_pin, Level::Low, OutputConfig::default());
    let mut relay = Output::new(relay_pin, Level::Low, OutputConfig::default());
    // No internal pull: the detector has its own pull-up (board R6, 47k). An
    // internal pull-down here would form a divider and hold the line below
    // the logic-high threshold.
    let zc = Input::new(zc_pin, InputConfig::default().with_pull(Pull::None));
    let brew_sw = Input::new(brew_pin, InputConfig::default().with_pull(Pull::Up));
    let steam_sw = Input::new(steam_pin, InputConfig::default().with_pull(Pull::Up));
    let power_sw = Input::new(power_pin, InputConfig::default().with_pull(Pull::Up));

    let mut tc_cs = Output::new(cs_pin, Level::High, OutputConfig::default());
    let mut spi = Spi::new(
        p.SPI2,
        SpiConfig::default()
            .with_frequency(Rate::from_mhz(4))
            .with_mode(Mode::_0),
    )
    .expect("spi")
    .with_sck(sck_pin)
    .with_miso(miso_pin);
    let mut i2c = I2c::new(
        p.I2C0,
        I2cConfig::default().with_frequency(Rate::from_khz(400)),
    )
    .expect("i2c")
    .with_sda(sda_pin)
    .with_scl(scl_pin);
    let ads_ok = i2c.write(ADS1115_ADDR, &ADS1115_CONFIG).is_ok();

    // Storage is RAM for now; flash-backed storage (esp-storage) slots in here.
    let mut node = Node::new(
        MemStorage::default(),
        NodeOptions {
            info: Info {
                name: "coffee".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                platform: PLATFORM.into(),
                emulated: cfg!(feature = "bridge"),
                lab_url: None,
            },
            max_shots: 20, // compressed, ~2.6 KB each
            persist_shots: false,
            history_capacity: 1200, // 4 min at 5 Hz, 29 KB
            history_hz: 5.0,
        },
    );
    if ALWAYS_ON && !cfg!(feature = "bridge") {
        let mut cfg = node.engine.cfg.clone();
        cfg.power.always_on = true;
        let _ = node.set_config(cfg);
    }
    let _ = writeln!(
        Usb(&mut usb),
        "# coffee firmware {} ads1115={}",
        env!("CARGO_PKG_VERSION"),
        ads_ok
    );

    #[cfg(feature = "bridge")]
    {
        let _ = (
            &zc, &brew_sw, &steam_sw, &power_sw, &mut tc_cs, &mut spi, &mut i2c,
        );
        heater.set_low();
        pump.set_low();
        valve.set_low();
        relay.set_low();
        bridge::run(&mut usb, &mut node);
    }

    #[cfg(not(feature = "bridge"))]
    {
        let mut rtc = Rtc::new(p.RTC_TIMER);
        rtc.rwdt
            .set_timeout(RwdtStage::Stage0, Duration::from_millis(WATCHDOG_MS));
        rtc.rwdt.enable();

        let mut log = LogWriter::new(100);
        // Outputs decided at crossing k, applied just before crossing k+1.
        let mut pending: Option<(u64, bool, bool, bool, bool)> = None;
        let mut half_cycle: u32 = 0;
        let mut last_zc = now_us();
        let mut zc_prev = zc.is_high();
        let mut tc_word: u32 = 0;
        let mut last_tc_read = 0u64;
        let mut pressure_adc: i16 = 0;

        loop {
            rtc.rwdt.feed();
            let t = now_us();

            // Mains watchdog: no zero crossings => everything off.
            if t - last_zc > ZC_TIMEOUT_US {
                heater.set_low();
                pump.set_low();
                valve.set_low();
                relay.set_low();
            }

            if let Some((at, h, p, v, r)) = pending
                && t >= at
            {
                heater.set_level(h.into());
                pump.set_level(p.into());
                valve.set_level(v.into());
                // Applied with the SSR command, just before the crossing:
                // when both drop, the SSR stops conducting at that crossing,
                // ahead of the relay's ~5 ms release, so the relay opens
                // with no current (unless the SSR has failed shorted, which
                // is what the relay is for).
                relay.set_level(r.into());
                pending = None;
            }

            // Rising edge on the zero-cross detector = start of a half-cycle.
            let level = zc.is_high();
            let edge = level && !zc_prev;
            zc_prev = level;
            if !edge || t - last_zc < ZC_DEBOUNCE_US {
                continue;
            }
            let half_period = (t - last_zc) as u32;
            last_zc = t;

            // Sensors. MAX31855 converts every ~100 ms; read at 10 Hz.
            if t - last_tc_read >= 100_000 {
                last_tc_read = t;
                let mut b = [0u8; 4];
                tc_cs.set_low();
                let ok = spi.read(&mut b).is_ok();
                tc_cs.set_high();
                tc_word = if ok { u32::from_be_bytes(b) } else { 0 };
            }
            let mut buf = [0u8; 2];
            if i2c.write_read(ADS1115_ADDR, &[0x00], &mut buf).is_ok() {
                pressure_adc = i16::from_be_bytes(buf);
            }
            let mut inputs = 0u8;
            if brew_sw.is_low() {
                inputs |= input::BREW;
            }
            if steam_sw.is_low() {
                inputs |= input::STEAM;
            }
            if power_sw.is_low() {
                inputs |= input::POWER;
            }

            let s = SensorFrame {
                half_cycle,
                t_us: t,
                half_period_us: half_period,
                max31855: tc_word,
                pressure_adc,
                scale_mg: 0,
                inputs,
            };
            let a = node.tick(&s);
            // No Wi-Fi yet: events have nowhere to go, so drop them.
            let _ = node.drain_events();
            let apply_at = t + (half_period as u64).saturating_sub(OUTPUT_LEAD_US);
            pending = Some((apply_at, a.heater, a.pump, a.valve, a.heater_enable));
            half_cycle = half_cycle.wrapping_add(1);

            log.push(
                &s,
                Outputs {
                    heater: a.heater,
                    pump: a.pump,
                    valve: a.valve,
                },
            );
            let chunk = log.take();
            if !chunk.is_empty() {
                write_nonblocking(&mut usb, &chunk);
            }
        }
    }
}

/// Best-effort USB write. `UsbSerialJtag::write` spins until a host drains the
/// FIFO, which never happens with no host attached. Here a full FIFO drops the
/// rest of the chunk; the `.clog` reader resynchronises on the next chunk.
fn write_nonblocking(usb: &mut UsbSerialJtag<'_, esp_hal::Blocking>, data: &[u8]) {
    for &b in data {
        if usb.write_byte_nb(b).is_err() {
            break;
        }
    }
    let _ = usb.flush_tx_nb();
}

struct Usb<'a, 'd>(&'a mut UsbSerialJtag<'d, esp_hal::Blocking>);
impl core::fmt::Write for Usb<'_, '_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        write_nonblocking(self.0, s.as_bytes());
        Ok(())
    }
}

#[cfg(feature = "bridge")]
mod bridge {
    use super::*;
    use coffee_io::wire::{self, MAX_FRAME, Message, PROTOCOL_VERSION};

    fn read_exact(usb: &mut UsbSerialJtag<'_, esp_hal::Blocking>, buf: &mut [u8]) {
        for b in buf.iter_mut() {
            *b = nb::block!(usb.read_byte()).unwrap_or(0);
        }
    }

    pub fn run(usb: &mut UsbSerialJtag<'_, esp_hal::Blocking>, node: &mut Node<MemStorage>) -> ! {
        let mut buf = [0u8; MAX_FRAME];
        let mut out = [0u8; MAX_FRAME];
        loop {
            read_exact(usb, &mut buf[..3]);
            let len = u16::from_le_bytes([buf[0], buf[1]]) as usize;
            if len > MAX_FRAME - 3 {
                continue; // resync: drop garbage
            }
            read_exact(usb, &mut buf[3..3 + len]);
            let reply = match wire::decode(&buf[..3 + len]) {
                Ok((Message::Hello { .. }, _)) => {
                    node.reset_session();
                    Some(Message::Hello {
                        version: PROTOCOL_VERSION,
                    })
                }
                Ok((Message::Sensors(s), _)) => {
                    let a = node.tick(&s);
                    let _ = node.drain_events();
                    Some(Message::Actuators(a))
                }
                _ => None,
            };
            if let Some(m) = reply {
                let n = wire::encode(&m, &mut out);
                let _ = usb.write(&out[..n]);
                let _ = usb.flush_tx();
            }
        }
    }
}
