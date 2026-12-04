//! The control loop: runs on the high-priority interrupt executor and owns the node,
//! so Wi-Fi, HTTP and USB can never make it wait. It awaits only its own timers
//! (the sample points and the tick).
//!
//! Ticks come from the crystal, once per nominal mains cycle
//! (`EngineConfig::mains_hz`). During each cycle the pressure channel is sampled
//! `SAMPLES` times, evenly spread over the cycle (averaging out the pump's ripple
//! exactly), with ADC1 curve calibration (eFuse) giving millivolts; the 5 V rail is
//! sampled too (through 1/3) and the reading rescaled to the nominal rail, since the
//! transducer is ratiometric to 5 V. The thermocouple is on I2C (GPIO8 SDA, GPIO9 SCL):
//! the MCP3421 converts continuously at 3.75 SPS and is polled at every tick; when it
//! has a fresh conversion, the TMP117 (cold junction) is read too, and both go in that
//! tick's frame. At the tick that ends cycle `k` the readings and the debounced
//! switches form a `SensorFrame`, the node is ticked, and its `ActuatorFrame` is
//! applied at once, for cycle `k + 1`: each zero-cross opto-triac or SSR switches at
//! its next zero crossing.
//!
//! Safety:
//! - outputs are driven low at start;
//! - API requests are handled *after* the cycle's outputs are applied, at most
//!   `link::MAX_PER_CYCLE` per cycle and only while within `link::BUDGET_US`;
//!   the handler (`Node::prepare_http`) only copies data out, and the JSON
//!   encoding happens in the requesting task;
//! - the RTC watchdog (250 ms) is fed once per completed tick, so a stalled loop
//!   resets the chip, and every pin drops to off;
//! - a loop that wakes up late (a flash erase stalls the CPU for tens of ms) never replays
//!   the cycles it missed: it skips ahead to the current one, whose frame carries the true
//!   `cycle` (so the engine sees the gap; the outputs stayed latched meanwhile) and the
//!   samples actually taken. Overruns are counted (`timing_json`, in `/api/device`);
//! - the I2C bus has a hardware SCL timeout and a 2 ms software timeout per transaction, so
//!   a stuck bus is a missing reading (the engine's sensor faults), not a watchdog reset.

use crate::link::{self, BUDGET_US, HttpReply, LINK, MAX_PER_CYCLE, TELEMETRY};
use crate::store::{BUSY, NodeT, OTA_ARMED};
use crate::usb;
use coffee_api::ServerMsg;
use coffee_board::tc::{self, Mcp3421};
use coffee_board::{Activity, CycleClock, Debounce, OtaGate, Oversample, ratiometric, status_led};
use coffee_io::{SensorFrame, input};
use coffee_node::tlog::{LogWriter, Outputs};
use core::sync::atomic::{AtomicU32, Ordering};
use embassy_time::{Instant, Timer};
use esp_hal::analog::adc::{Adc, AdcCalCurve, AdcConfig, Attenuation};
use esp_hal::gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull};
use esp_hal::i2c::master::{BusTimeout, Config as I2cConfig, I2c, SoftwareTimeout};
use esp_hal::peripherals::{self, ADC1};
use esp_hal::rtc_cntl::{Rtc, RwdtStage};
use esp_hal::time::{Duration, Rate};

/// ADC samples per mains cycle (each one-shot conversion takes ~50 us on the
/// C6, so 32 use ~1.6 ms of the 16.7 ms cycle).
const SAMPLES: u32 = 32;
/// Switch levels must hold this many cycles to count (50 ms at 60 Hz).
const DEBOUNCE_CYCLES: u8 = 3;
/// The watchdog resets the chip (all outputs drop to off) if the loop stalls.
const WATCHDOG_MS: u64 = 250;

/// Ticks completed since boot (saturating): `store::validator` waits on it.
pub static GOOD_TICKS: AtomicU32 = AtomicU32::new(0);
/// Late wake-ups that skipped one or more whole cycles, and how many cycles in all.
static OVERRUNS: AtomicU32 = AtomicU32::new(0);
static SKIPPED: AtomicU32 = AtomicU32::new(0);
/// Lateness of the tick (wake-up time minus scheduled time), worst and latest overrun, in us.
static MAX_LATE_US: AtomicU32 = AtomicU32::new(0);
static LAST_LATE_US: AtomicU32 = AtomicU32::new(0);

/// Control-loop timing for `/api/device` and the console's `status`.
pub fn timing_json() -> serde_json::Value {
    serde_json::json!({
        "ticks": GOOD_TICKS.load(Ordering::Relaxed),
        "overruns": OVERRUNS.load(Ordering::Relaxed),
        "skipped_cycles": SKIPPED.load(Ordering::Relaxed),
        "max_late_us": MAX_LATE_US.load(Ordering::Relaxed),
        "last_overrun_late_us": LAST_LATE_US.load(Ordering::Relaxed),
    })
}

pub struct Pins {
    pub rtc: peripherals::RTC_TIMER<'static>,
    pub adc1: ADC1<'static>,
    pub pressure: peripherals::GPIO0<'static>,
    pub v5_sense: peripherals::GPIO3<'static>,
    /// Thermocouple ADC (MCP3421) and cold junction (TMP117), 4.7k pull-ups to 3.3 V.
    pub i2c: peripherals::I2C0<'static>,
    pub sda: peripherals::GPIO8<'static>,
    pub scl: peripherals::GPIO9<'static>,
    pub valve: peripherals::GPIO18<'static>,
    pub pump: peripherals::GPIO19<'static>,
    pub heater: peripherals::GPIO20<'static>,
    /// v50: power switch (J7.1), dry contact to GND.
    pub power: peripherals::GPIO14<'static>,
    pub brew: peripherals::GPIO6<'static>,
    pub steam: peripherals::GPIO7<'static>,
    /// Status LED (v24: on U0TXD, so it also flickers with the ROM boot log)
    pub led: peripherals::GPIO16<'static>,
    pub led_power: peripherals::GPIO21<'static>,
    pub led_coffee: peripherals::GPIO22<'static>,
    pub led_steam: peripherals::GPIO23<'static>,
    pub scale_sck: peripherals::GPIO17<'static>,
    pub scale_dout1: peripherals::GPIO4<'static>,
    pub scale_dout2: peripherals::GPIO5<'static>,
}

fn now_us() -> u64 {
    Instant::now().as_micros()
}

async fn until(t_us: u64) {
    Timer::at(Instant::from_micros(t_us)).await
}

#[embassy_executor::task]
pub async fn run(p: Pins, mut node: NodeT) {
    // Outputs first, driven low: every load off until the engine says otherwise.
    let mut valve = Output::new(p.valve, Level::Low, OutputConfig::default());
    let mut pump = Output::new(p.pump, Level::Low, OutputConfig::default());
    let mut heater = Output::new(p.heater, Level::Low, OutputConfig::default());
    let mut led = Output::new(p.led, Level::Low, OutputConfig::default());
    let brew_sw = Input::new(p.brew, InputConfig::default().with_pull(Pull::Up));
    let steam_sw = Input::new(p.steam, InputConfig::default().with_pull(Pull::Up));
    let power_sw = Input::new(p.power, InputConfig::default().with_pull(Pull::Up));
    let mut panel = [
        Output::new(p.led_power, Level::Low, OutputConfig::default()),
        Output::new(p.led_coffee, Level::Low, OutputConfig::default()),
        Output::new(p.led_steam, Level::Low, OutputConfig::default()),
    ];
    let mut scale = crate::scale::Scale::new(
        Output::new(p.scale_sck, Level::Low, OutputConfig::default()),
        // pulled up: with no scale on J10 the lines read "not ready", not noise (review S5)
        Input::new(p.scale_dout1, InputConfig::default().with_pull(Pull::Up)),
        Input::new(p.scale_dout2, InputConfig::default().with_pull(Pull::Up)),
    );

    let mut rtc = Rtc::new(p.rtc);
    rtc.rwdt.set_timeout(RwdtStage::Stage0, Duration::from_millis(WATCHDOG_MS));
    rtc.rwdt.enable();

    // ADC1 at 12 dB (the `_11dB` setting): the 0-3.3 V range, curve-calibrated
    // from eFuse to millivolts.
    let mut adc_cfg = AdcConfig::new();
    let mut ch_pressure = adc_cfg.enable_pin_with_cal::<_, AdcCalCurve<ADC1>>(p.pressure, Attenuation::_11dB);
    let mut ch_v5 = adc_cfg.enable_pin_with_cal::<_, AdcCalCurve<ADC1>>(p.v5_sense, Attenuation::_11dB);
    let mut adc = Adc::new(p.adc1, adc_cfg);

    // I2C at 100 kHz: a 4-byte MCP3421 poll is ~0.5 ms, well inside the tick's budget, and the
    // slow edges suit the short bus beside the mains section. On the C6 the driver's defaults
    // have no timeout at all (the SCL timeout is disabled and there is no software deadline), so
    // a stuck bus would hang the loop until the watchdog fires. Both are set: SCL frozen for ~20
    // bus cycles (0.2 ms) is a hardware timeout, and any transaction gets 2 ms in all (the longest
    // one here, the TMP117 read, takes ~0.5 ms). On a timeout the driver resets the controller and
    // clocks the bus free (9 SCL pulses). The error reads as "no reading" (`Thermo`), which the
    // engine turns into its TC_ADC / COLD_JUNCTION faults; `Thermo` backs off a failing bus.
    let i2c_cfg = I2cConfig::default()
        .with_frequency(Rate::from_khz(100))
        .with_timeout(BusTimeout::BusCycles(20))
        .with_software_timeout(SoftwareTimeout::Transaction(Duration::from_millis(2)));
    let mut i2c = I2c::new(p.i2c, i2c_cfg)
        .unwrap()
        .with_sda(p.sda)
        .with_scl(p.scl);
    let mut thermo = Thermo::default();

    let mains_hz = node.engine.cfg.mains_hz;
    TELEMETRY.publish(node.telemetry().clone());
    let mut log = LogWriter::new(mains_hz as u16, mains_hz);
    usb::event(&alloc::format!(
        r#"{{"event":"boot","version":"{}","mains_hz":{mains_hz}}}"#,
        crate::VERSION
    ));

    let clock = CycleClock::new(now_us(), mains_hz);
    // v50: primed with each switch's position now (the pull-ups have long settled through the
    // setup above), so a rocker left on through a power cut is a position, never a press.
    let mut brew = Debounce::primed(DEBOUNCE_CYCLES, brew_sw.is_low());
    let mut steam = Debounce::primed(DEBOUNCE_CYCLES, steam_sw.is_low());
    let mut power = Debounce::primed(DEBOUNCE_CYCLES, power_sw.is_low());
    let mut ota_gate = OtaGate::default();
    let mut activity = Activity::default();
    let (mut p_acc, mut v5_acc) = (Oversample::default(), Oversample::default());
    // Last raw (uncorrected) readings: the fallback when a cycle has no samples, so the rail
    // correction is applied once per reading and never compounds.
    let (mut p_raw, mut v5_mv) = (0u16, 0u16);
    let mut k: u64 = 0;   // u64: a u32 cycle count wraps after ~828 days at 60 Hz
    // Cycles in a row with no pressure sample (ADC read errors): past STALE_CYCLES the reading
    // goes to 0 V, the transducer-disconnected fault.
    const STALE_CYCLES: u32 = 30;
    let mut p_stale: u32 = 0;

    loop {
        // ---- one mains cycle of sampling: [tick k, tick k+1) ----
        let mut p_fresh = false;
        let cycle_end = clock.tick_us(k + 1);
        for i in 0..SAMPLES {
            // Late (the CPU was stalled): the samples left would all land at once, outside their
            // slots. Keep the ones taken; the mean is over whatever this cycle actually got.
            if now_us() >= cycle_end {
                break;
            }
            until(clock.sample_us(k, i, SAMPLES)).await;
            if let Ok(mv) = nb::block!(adc.read_oneshot(&mut ch_pressure)) {
                p_acc.push(mv);
                p_fresh = true;
            }
            // The rail moves slowly: one sample per 4 slots is plenty.
            if i % 4 == 0 {
                if let Ok(mv) = nb::block!(adc.read_oneshot(&mut ch_v5)) {
                    v5_acc.push(mv);
                }
            }
        }
        k += 1;
        let mut t = clock.tick_us(k);
        until(t).await;
        // Woken late by one or more whole cycles: don't replay them back to back. Jump to the
        // current cycle; its frame carries the true cycle number and time, so the engine sees the
        // gap (the outputs stayed latched at the last frame's values meanwhile).
        let woke = now_us();
        let due = clock.tick_at(woke);
        if due > k {
            let late = woke - t;
            OVERRUNS.fetch_add(1, Ordering::Relaxed);
            SKIPPED.fetch_add((due - k).min(u32::MAX as u64) as u32, Ordering::Relaxed);
            let late = late.min(u32::MAX as u64) as u32;
            MAX_LATE_US.fetch_max(late, Ordering::Relaxed);
            LAST_LATE_US.store(late, Ordering::Relaxed);
            k = due;
            t = clock.tick_us(k);
        }

        // ---- tick k: frame for the cycle that just ended ----
        v5_mv = v5_acc.take(v5_mv);
        // the pump's stroke ripple, before the average removes it (rail-scaled like the average)
        let pressure_pp_mv = ratiometric(p_acc.spread(), v5_mv, 3, 5000);
        p_raw = p_acc.take(p_raw);
        p_stale = if p_fresh { 0 } else { p_stale.saturating_add(1) };
        let (tc_uv, cj_cc) = thermo.poll(&mut i2c, k);
        // Pressure: no samples for STALE_CYCLES reads as 0 V, the transducer-disconnected fault.
        // (+5 V is 4.4-5.25 V between USB and the module, so its sense keeps ratiometric's 15 %.)
        let pressure_mv = if p_stale > STALE_CYCLES { 0 } else { ratiometric(p_raw, v5_mv, 3, 5000) };
        let mut inputs = 0u8;
        if brew.update(brew_sw.is_low()) {
            inputs |= input::BREW;
        }
        if steam.update(steam_sw.is_low()) {
            inputs |= input::STEAM;
        }
        if power.update(power_sw.is_low()) {
            inputs |= input::POWER;
        }
        scale.poll();
        let (scale_mg, scale_ok) = scale.read_mg(&node.engine.cfg.scale);
        if scale_ok {
            inputs |= input::SCALE_OK;
        }
        let s = SensorFrame {
            cycle: k as u32, // wraps after ~828 days at 60 Hz; consumers use wrapping arithmetic
            t_us: t,
            tc_uv,
            cj_cc,
            pressure_mv,
            pressure_pp_mv,
            scale_mg,
            inputs,
        };

        let a = node.tick(&s);
        // Applied now, for cycle k+1: each zero-cross SSR switches at its next zero
        // crossing, so a load raised here conducts for one whole cycle.
        heater.set_level(a.heater.into());
        pump.set_level(a.pump.into());
        valve.set_level(a.valve.into());
        led.set_level(status_led(a.status.state, a.status.faults, t / 1000).into());
        for (o, on) in panel.iter_mut().zip(a.lamps) {   // the engine's lamp outputs, as telemetry reports them
            o.set_level(on.into());
        }
        rtc.rwdt.feed();
        GOOD_TICKS.store(GOOD_TICKS.load(Ordering::Relaxed).saturating_add(1), Ordering::Relaxed); // only this task writes it
        BUSY.store(activity.update(t / 1000, a.status.state, a.pump, a.valve), Ordering::Relaxed);
        // OTA physical presence (coffee_board::OtaGate): steam rocker on, then brew on, held 3 s with
        // the pump and valve idle. A LAN client can't flip a rocker.
        OTA_ARMED.store(ota_gate.update(t / 1000, s.inputs, a.status.state, a.pump, a.valve), Ordering::Relaxed);

        for e in node.drain_events() {
            if let ServerMsg::Telemetry(tm) = &e {
                TELEMETRY.publish(tm.clone());
            }
            crate::net::publish(e);
        }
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
            usb::push(&chunk);
        }

        // ---- API requests, after the outputs: bounded count and time ----
        let start = now_us();
        LINK.serve(
            MAX_PER_CYCLE,
            || now_us().saturating_sub(start) < BUDGET_US,
            |q: link::HttpReq| HttpReply {
                prepared: node.prepare_http_with(&q.method, &q.path, &q.body, q.loaded.as_ref()),
                req: q,
            },
        );
    }
}

/// The thermocouple chips' driver state: polled once per tick, never blocking beyond one
/// short I2C transaction each.
#[derive(Default)]
struct Thermo {
    /// The MCP3421 has our config (continuous, 18 bit, PGA 8) as far as we know.
    adc_configured: bool,
    /// The TMP117 answered with its device ID.
    cj_present: bool,
    /// No bus traffic before this tick (retry slot or back-off).
    next_try: u64,
    /// Bus errors in a row: past `BACKOFF_AFTER` the bus is left alone for `BACKOFF_TICKS`
    /// between attempts (each failing attempt may spend the driver's timeout and bus clear).
    fails: u32,
}

impl Thermo {
    /// Re-probe a chip that's missing or misconfigured this often (ticks): ~1 s.
    const RETRY_TICKS: u64 = 64;
    const BACKOFF_AFTER: u32 = 3;
    /// ~10 s: a dead bus costs one short attempt per 10 s, not one per second.
    const BACKOFF_TICKS: u64 = 600;

    /// A transaction failed on the bus: retry later, and less often while it keeps failing.
    fn bus_error(&mut self, k: u64) {
        self.fails = self.fails.saturating_add(1);
        self.next_try = k + if self.fails >= Self::BACKOFF_AFTER { Self::BACKOFF_TICKS } else { Self::RETRY_TICKS };
    }

    /// One tick's poll: the conversion (if a fresh one landed) and, with it, the cold junction.
    /// Every error is a `None`: the engine times the faults (TC_ADC, COLD_JUNCTION), so a chip
    /// that stops answering can never freeze the temperature.
    fn poll(&mut self, i2c: &mut I2c<'_, esp_hal::Blocking>, k: u64) -> (Option<i32>, Option<i16>) {
        if k < self.next_try {
            return (None, None);
        }
        if !self.adc_configured {
            self.adc_configured = i2c.write(tc::MCP3421_ADDR, &[tc::MCP3421_CONFIG]).is_ok();
            if self.adc_configured {
                self.fails = 0;
            } else {
                self.bus_error(k);
            }
            return (None, None);
        }
        let mut b = [0u8; 4];
        let uv = match i2c.read(tc::MCP3421_ADDR, &mut b).map(|_| tc::mcp3421_decode(b)) {
            Ok(Mcp3421::Fresh(uv)) => uv,
            Ok(Mcp3421::Stale) => return (None, None),
            Ok(Mcp3421::Misconfigured) => {
                self.adc_configured = false; // rewrite the config on the next retry slot
                self.next_try = k + Self::RETRY_TICKS;
                return (None, None);
            }
            Err(_) => {
                self.adc_configured = false;
                self.bus_error(k);
                return (None, None);
            }
        };
        self.fails = 0;
        (Some(uv), self.cold_junction(i2c))
    }

    fn cold_junction(&mut self, i2c: &mut I2c<'_, esp_hal::Blocking>) -> Option<i16> {
        let mut b = [0u8; 2];
        if !self.cj_present {
            // At power-on the TMP117 runs continuous conversions by itself (1 s cycle, 8 averages):
            // nothing to configure, only check it's really there.
            self.cj_present = i2c.write_read(tc::TMP117_ADDR, &[tc::TMP117_REG_ID], &mut b).is_ok() && tc::tmp117_id_ok(b);
            if !self.cj_present {
                return None;
            }
        }
        match i2c.write_read(tc::TMP117_ADDR, &[tc::TMP117_REG_TEMP], &mut b) {
            Ok(()) => tc::tmp117_centi(b),
            Err(_) => {
                self.cj_present = false;
                None
            }
        }
    }
}
