//! The parts of the ESP32-C6 firmware that are pure logic, kept here so they are
//! unit-tested on the host. The firmware (`firmware/esp32`) is then only pin and
//! peripheral plumbing around these and `coffee_node::Node`.
//!
//! Timing model: there is no zero-cross detector. The firmware ticks on the
//! crystal once per nominal mains period ([`CycleClock`]); the zero-cross SSR
//! modules switch only at zero crossings, so whatever the window's phase against
//! the grid, a load asserted for one window conducts for one full mains cycle,
//! and the pump (diode in series) makes exactly one stroke. [`grid`] models what
//! happens when the grid is not exactly at nominal frequency.

//!
//! Networking and provisioning are here too, for the same reason: the USB
//! [`console`] protocol, the [`http`] server's request parsing, [`ws`] framing,
//! the [`mdns`] responder, the flash key/value store ([`kv`]), and the [`link`]
//! between the network tasks and the control loop (no lock the loop can wait on).

#![no_std]

extern crate alloc;

pub mod console;
pub mod http;
pub mod kv;
pub mod link;
pub mod mdns;
pub mod ota;
pub mod tc;
pub mod ws;

use coffee_io::EngineState;

/// `coffee_node::Storage` over a [`kv::SharedKv`] (the firmware keeps the store in a static
/// so the flush task, the network tasks and the node can all reach it).
///
/// The node lives in the control loop, so nothing here may wait: saves and listings only
/// touch the RAM index, and a load that needs the flash while another task holds it reads
/// as "absent". (After start-up the node doesn't load: `Node::prepare_http` hands storage
/// reads back to the caller as `PreparedHttp::Load`.)
pub struct KvStorage<'a, F: embedded_storage::nor_flash::NorFlash>(pub &'a kv::SharedKv<F>);

impl<F: embedded_storage::nor_flash::NorFlash> coffee_node::Storage for KvStorage<'_, F>
where
    F::Error: core::fmt::Debug,
{
    fn load(&mut self, key: &str) -> Option<alloc::vec::Vec<u8>> {
        self.0.try_get(key).ok().flatten()
    }
    fn save(&mut self, key: &str, data: &[u8]) -> Result<(), alloc::string::String> {
        self.0.put(key, data);
        Ok(())
    }
    fn list(&mut self, prefix: &str) -> alloc::vec::Vec<alloc::string::String> {
        self.0.list(prefix)
    }
}

/// Crystal-timed tick schedule. Tick `k` is at `t0 + round(k * period_ns / 1000)`
/// microseconds: no accumulated rounding error, and exactly the timestamps the
/// `.clog` format predicts (so steady logs cost nothing for timing).
#[derive(Clone, Copy, Debug)]
pub struct CycleClock {
    pub t0_us: u64,
    pub period_ns: u64,
}

impl CycleClock {
    pub fn new(t0_us: u64, mains_hz: f32) -> Self {
        let hz = if mains_hz.is_finite() {
            mains_hz.clamp(40.0, 70.0)
        } else {
            60.0
        };
        Self {
            t0_us,
            period_ns: (1e9 / hz as f64 + 0.5) as u64,
        }
    }

    /// Time of tick `k` (the boundary between cycle `k - 1` and cycle `k`).
    pub fn tick_us(&self, k: u64) -> u64 {
        self.t0_us + (k * self.period_ns + 500) / 1000
    }

    /// The last tick at or before `t_us` (0 before `t0`): where a late control loop resumes.
    pub fn tick_at(&self, t_us: u64) -> u64 {
        let Some(d) = t_us.checked_sub(self.t0_us) else { return 0 };
        // tick_us(k) <= t  <=>  (k * p + 500) / 1000 <= d  <=>  k * p <= (d + 1) * 1000 - 501
        ((d + 1) * 1000 - 501) / self.period_ns
    }

    /// Time of ADC sample `i` of `n` in the cycle that starts at tick `k`. The
    /// samples are spread uniformly across the whole cycle, so their mean is the
    /// true cycle average of anything periodic with the mains (pump pressure
    /// ripple, mains pickup).
    pub fn sample_us(&self, k: u64, i: u32, n: u32) -> u64 {
        let base = k * self.period_ns * n as u64 + (2 * i as u64 + 1) * self.period_ns / 2;
        self.t0_us + (base / n as u64 + 500) / 1000
    }
}

/// Accumulates calibrated millivolt samples over one cycle.
#[derive(Clone, Copy, Debug, Default)]
pub struct Oversample {
    sum: u32,
    n: u32,
    min: u16,
    max: u16,
}

impl Oversample {
    pub fn push(&mut self, mv: u16) {
        if self.n == 0 {
            (self.min, self.max) = (mv, mv);
        }
        self.sum += mv as u32;
        self.n += 1;
        self.min = self.min.min(mv);
        self.max = self.max.max(mv);
    }
    /// Peak-to-peak of this cycle's samples so far (0 with fewer than two). Call before `take`.
    pub fn spread(&self) -> u16 {
        self.max - self.min
    }
    /// Rounded mean, clamped to the 3.3 V rail; resets the accumulator. With no
    /// samples (an overrun) returns `fallback`.
    pub fn take(&mut self, fallback: u16) -> u16 {
        let r = if self.n == 0 {
            fallback
        } else {
            ((self.sum + self.n / 2) / self.n).min(3300) as u16
        };
        *self = Self::default();
        r
    }
}

/// A switch input that only changes state once the raw level has held for
/// `need` consecutive cycles (3 cycles = 50 ms at 60 Hz: dry contacts bounce
/// for a few ms, and nobody can operate a lever faster than that).
#[derive(Clone, Copy, Debug)]
pub struct Debounce {
    state: bool,
    candidate: bool,
    count: u8,
    need: u8,
}

impl Debounce {
    pub const fn new(need: u8) -> Self {
        Self {
            state: false,
            candidate: false,
            count: 0,
            need,
        }
    }

    /// Starts from the switch's position at power-up instead of "open": a rocker that was on when
    /// mains came back is a position, not a press (v50: the engine boots into standby and only a
    /// switch *moving* wakes it).
    pub const fn primed(need: u8, raw: bool) -> Self {
        Self {
            state: raw,
            candidate: raw,
            count: 0,
            need,
        }
    }

    /// Feed this cycle's raw level (true = closed); returns the debounced state.
    pub fn update(&mut self, raw: bool) -> bool {
        if raw == self.state {
            self.count = 0;
        } else if raw == self.candidate && self.count > 0 {
            self.count += 1;
        } else {
            self.candidate = raw;
            self.count = 1;
        }
        if self.count >= self.need {
            self.state = raw;
            self.count = 0;
        }
        self.state
    }

    pub fn state(&self) -> bool {
        self.state
    }
}

/// Status LED: fast blink on any fault, slow heartbeat while warming up, solid
/// once the machine is usable (ready, brewing, steaming, ...).
/// Rescale a sensor reading taken against a rail measured as `sense_mv * ratio`
/// (through a 1/`ratio` divider) to what it would read on the nominal rail.
/// The pressure transducer is ratiometric to 5 V, so this cancels the rail's
/// tolerance (USB vs the board's supply) and the ADC's gain error. Falls back to the raw
/// reading when the rail measurement is more than 15 % off nominal, so a broken
/// sense divider can't distort the sensors.
pub fn ratiometric(raw: u16, sense_mv: u16, ratio: u32, nominal_mv: u32) -> u16 {
    let rail = sense_mv as u32 * ratio;
    if rail * 100 < nominal_mv * 85 || rail * 100 > nominal_mv * 115 {
        return raw;
    }
    ((raw as u32 * nominal_mv + rail / 2) / rail).min(u16::MAX as u32) as u16
}

pub use coffee_io::panel_leds;

/// OTA physical-presence gate (v35). An update is accepted only after someone at the machine has
/// held the **steam rocker on and then the brew rocker on** for [`OtaGate::HOLD_MS`], with the pump
/// and valve idle. In steam mode the engine ignores the brew rocker, so this combination does
/// nothing in normal use and never runs the pump; rockers in the other order start a shot, which
/// the pump/valve condition rejects. Nobody on the network can flip a rocker, so a LAN client can't
/// replace the firmware. (Until v35 the gate was "power rocker off + steam on"; the power rocker is
/// a mains switch now, so the board is unpowered when it's off.)
#[derive(Clone, Copy, Debug, Default)]
pub struct OtaGate {
    since_ms: Option<u64>,
}

impl OtaGate {
    pub const HOLD_MS: u64 = 3000;

    /// Call once per tick, after the engine: `inputs` are this tick's debounced switches, `state`,
    /// `pump` and `valve` what the engine just decided. Returns whether an upload is allowed now.
    pub fn update(&mut self, t_ms: u64, inputs: u8, state: EngineState, pump: bool, valve: bool) -> bool {
        use coffee_io::input::{BREW, STEAM};
        let held = inputs & BREW != 0 && inputs & STEAM != 0 && state == EngineState::Steam && !pump && !valve;
        if !held {
            self.since_ms = None;
            return false;
        }
        let since = *self.since_ms.get_or_insert(t_ms);
        t_ms.saturating_sub(since) >= Self::HOLD_MS
    }
}

/// "The machine is moving water": the pump or valve is on, or a brew / hot-water draw is under
/// way, or was within the last [`Activity::HOLD_MS`]. Flash erases (which stall the CPU for
/// tens of ms) wait while this holds, and an OTA upload is aborted. The hold bridges the
/// pump's off-cycles at partial duty, so a flush can't slip into a gap between strokes.
#[derive(Clone, Copy, Debug, Default)]
pub struct Activity {
    last_ms: Option<u64>,
}

impl Activity {
    pub const HOLD_MS: u64 = 5000;

    /// Call once per tick with what the engine just decided. Returns whether it's busy.
    pub fn update(&mut self, t_ms: u64, state: EngineState, pump: bool, valve: bool) -> bool {
        if pump || valve || matches!(state, EngineState::Brewing | EngineState::HotWater) {
            self.last_ms = Some(t_ms);
        }
        self.last_ms.is_some_and(|l| t_ms.saturating_sub(l) < Self::HOLD_MS)
    }
}

pub fn status_led(state: EngineState, faults: u16, t_ms: u64) -> bool {
    match state {
        _ if faults != 0 => t_ms % 200 < 100,
        EngineState::Fault => t_ms % 200 < 100,
        EngineState::Boot | EngineState::Heating => t_ms % 1000 < 120,
        // v50: a short blip every 3 s says the controller is alive while the machine is off
        EngineState::Standby => t_ms % 3000 < 60,
        _ => true,
    }
}

/// What actually reaches the pump when the crystal and the grid disagree.
///
/// The opto-triac fires at a positive-going zero crossing only if its LED is lit
/// at that instant, and the pump's diode passes only that positive half wave, so
/// the strokes delivered while the pump output is asserted over `[a, b)` are the
/// positive-going crossings in `[a, b)`. Crossings sit on a lattice of spacing
/// `T_mains`; a window of the crystal's nominal period `T` holds exactly one of
/// them when `T == T_mains`, and otherwise one, except in the single window per
/// beat period `1 / |f - f_nominal|` whose edge a crossing slips across (0 or 2).
/// Times are integer picoseconds so the lattice arithmetic is exact.
pub mod grid {
    /// Positive-going crossings at `phase_ps + j * period_ps` lying in `[a, b)`.
    pub fn crossings_in(a_ps: i64, b_ps: i64, period_ps: i64, phase_ps: i64) -> i64 {
        let ceil_div = |x: i64| x.div_euclid(period_ps) + (x.rem_euclid(period_ps) != 0) as i64;
        ceil_div(b_ps - phase_ps) - ceil_div(a_ps - phase_ps)
    }

    /// Mains period in picoseconds for a frequency in millihertz.
    pub fn period_ps(mhz: i64) -> i64 {
        1_000_000_000_000_000 / mhz
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn ratiometric_rescales_to_the_nominal_rail() {
        use super::ratiometric;
        // a reading taken against a rail 3 % low comes back to what the nominal rail gives
        assert_eq!(ratiometric(3200, 1600, 2, 3300), 3300);
        // Nominal rail: unchanged.
        assert_eq!(ratiometric(1650, 1650, 2, 3300), 1650);
        // 5 V rail at 5.1 V (1700 mV through 1/3): 3000 mV raw pressure -> 2941 mV.
        assert_eq!(ratiometric(3000, 1700, 3, 5000), 2941);
        // Broken sense divider (reads 0 or far off): raw passes through.
        assert_eq!(ratiometric(1234, 0, 2, 3300), 1234);
        assert_eq!(ratiometric(1234, 2500, 2, 3300), 1234);
    }

    use super::*;

    #[test]
    fn clock_has_no_drift_and_spreads_samples() {
        let c = CycleClock::new(1_000, 60.0);
        assert_eq!(c.period_ns, 16_666_667);
        assert_eq!(c.tick_us(0), 1_000);
        assert_eq!(c.tick_us(3), 1_000 + 50_000);
        // No accumulated rounding: an hour of ticks is off nominal only by the
        // 1/3 ns the period was rounded to (72 us/h = 0.02 ppm, far below the
        // crystal's own +/-10 ppm).
        let k = 60 * 3600;
        assert!((c.tick_us(k) as i64 - (1_000 + 3_600_000_000)).abs() <= 73);
        // Samples are inside their cycle, evenly spaced, centred in their slots.
        let n = 32;
        let s: [u64; 32] = core::array::from_fn(|i| c.sample_us(10, i as u32, n));
        assert!(s[0] > c.tick_us(10) && s[31] < c.tick_us(11));
        for w in s.windows(2) {
            assert!((w[1] - w[0]).abs_diff(521) <= 1);
        }
        let mid = (s[0] + s[31]) / 2;
        assert!(mid.abs_diff((c.tick_us(10) + c.tick_us(11)) / 2) <= 1);
    }

    #[test]
    fn tick_at_finds_the_last_tick() {
        for hz in [50.0, 60.0, 59.94] {
            let c = CycleClock::new(1_234, hz);
            assert_eq!(c.tick_at(0), 0);
            for k in [0u64, 1, 2, 59, 60, 61, 1_000, 5_184_000, 4_294_967_296] {
                let t = c.tick_us(k);
                assert_eq!(c.tick_at(t), k, "{hz} Hz, tick {k}");
                assert_eq!(c.tick_at(t + 1), k);
                assert_eq!(c.tick_at(c.tick_us(k + 1) - 1), k);
            }
        }
    }

    #[test]
    fn activity_holds_across_pump_gaps() {
        let mut a = Activity::default();
        assert!(!a.update(0, EngineState::Ready, false, false));
        // a pump at partial duty: busy on the off cycles too
        assert!(a.update(1_000, EngineState::Steam, true, false));
        assert!(a.update(1_017, EngineState::Steam, false, false));
        assert!(a.update(5_999, EngineState::Steam, false, false));
        assert!(!a.update(6_000, EngineState::Steam, false, false));
        // a brew or hot-water draw is busy as a whole, pump or not
        assert!(a.update(10_000, EngineState::Brewing, false, false));
        assert!(a.update(60_000, EngineState::HotWater, false, false));
        assert!(!a.update(65_000, EngineState::BrewDone, false, false));
        assert!(a.update(65_001, EngineState::BrewDone, false, true));
    }

    #[test]
    fn oversample_mean_and_clamp() {
        let mut o = Oversample::default();
        assert_eq!(o.spread(), 0);
        for mv in [1000u16, 1001, 1001, 1002] {
            o.push(mv);
        }
        assert_eq!(o.spread(), 2);
        assert_eq!(o.take(0), 1001);
        assert_eq!(o.spread(), 0);
        assert_eq!(o.take(77), 77);
        o.push(3350);
        assert_eq!(o.take(0), 3300);
    }

    #[test]
    fn debounce_needs_stable_cycles() {
        let mut d = Debounce::new(3);
        // Contact bounce: never three in a row.
        for raw in [true, false, true, true, false, true, false] {
            assert!(!d.update(raw));
        }
        assert!(!d.update(true));
        assert!(!d.update(true));
        assert!(d.update(true), "three stable cycles close it");
        // A one-cycle glitch while closed is ignored.
        assert!(d.update(false));
        assert!(d.update(true));
        assert!(d.update(false) && d.update(false));
        assert!(!d.update(false), "and three open it again");
        // primed closed (a rocker on at power-up): closed from the first cycle, no edge to see
        let mut d = Debounce::primed(3, true);
        assert!(d.update(true) && d.update(true) && d.update(true));
    }

    #[test]
    fn led_patterns() {
        assert!(status_led(EngineState::Ready, 0, 12_345));
        let beats = (0..1000)
            .filter(|t| status_led(EngineState::Heating, 0, *t))
            .count();
        assert_eq!(beats, 120);
        let blink = (0..1000)
            .filter(|t| status_led(EngineState::Ready, 4, *t))
            .count();
        assert_eq!(blink, 500);
    }

    /// Commanded pump windows vs strokes delivered, for a pump pattern over
    /// `secs` of crystal time with the grid at `grid_mhz` and some phase.
    fn run(
        grid_mhz: i64,
        phase_ps: i64,
        secs: i64,
        pattern: impl Fn(i64) -> bool,
    ) -> (i64, i64, i64) {
        let t = grid::period_ps(60_000); // crystal window, nominal 60 Hz
        let tm = grid::period_ps(grid_mhz);
        let (mut commanded, mut delivered, mut odd) = (0, 0, 0);
        for k in 0..secs * 60 {
            if pattern(k) {
                let n = grid::crossings_in(k * t, (k + 1) * t, tm, phase_ps);
                commanded += 1;
                delivered += n;
                odd += (n != 1) as i64;
            }
        }
        (commanded, delivered, odd)
    }

    #[test]
    fn one_stroke_per_window_at_nominal_mains_any_phase() {
        let t = grid::period_ps(60_000);
        for phase in [0, 1, t / 7, t / 2, t - 1] {
            let (c, d, odd) = run(60_000, phase, 600, |k| k % 3 != 1);
            assert_eq!(c, d);
            assert_eq!(odd, 0);
        }
    }

    #[test]
    fn stroke_count_under_grid_drift() {
        // Grid at 59.95 and 60.05 Hz (well outside what a real grid does for
        // more than seconds), crystal at nominal. Ten minutes per case.
        let secs = 600;
        let t = grid::period_ps(60_000);
        for grid_mhz in [59_950, 60_050] {
            for phase in [0, t / 3, t - 7] {
                // Isolated strokes (duty 1/2, sigma-delta-like) and a mixed pattern.
                for pattern in [|k: i64| k % 2 == 0, |k: i64| k % 5 != 0] {
                    let (c, d, odd) = run(grid_mhz, phase, secs, pattern);
                    // Every window delivers one stroke except where a crossing
                    // slips across a window edge: at most one window per beat
                    // period (1 / 0.05 Hz = 20 s), i.e. <= 30 + 1 in 10 min.
                    let beats = secs * (grid_mhz - 60_000).abs() / 1000 + 1;
                    assert!(odd <= beats, "{grid_mhz} mHz: {odd} odd windows");
                    // So the count the engine assumes (one per window) is off
                    // by at most that many strokes: < 0.2 % of the volume.
                    assert!((d - c).abs() <= beats, "{c} commanded, {d} delivered");
                    assert!(((d - c).abs() as f64) < 0.002 * c as f64);
                }
                // Continuous running delivers exactly the grid's positive half
                // waves, as the pump would on its own switch.
                let (c, d, _) = run(grid_mhz, phase, secs, |_| true);
                let exact = grid::crossings_in(0, c * t, grid::period_ps(grid_mhz), phase);
                assert_eq!(d, exact);
            }
        }
    }

    #[test]
    fn ota_gate_needs_steam_then_brew_held_with_the_pump_idle() {
        use coffee_io::input::{BREW, STEAM};
        let mut g = OtaGate::default();
        // steam + brew in steam mode, pump and valve idle: armed only after the hold time
        assert!(!g.update(0, BREW | STEAM, EngineState::Steam, false, false));
        assert!(!g.update(2999, BREW | STEAM, EngineState::Steam, false, false));
        assert!(g.update(3000, BREW | STEAM, EngineState::Steam, false, false));
        // letting go of either rocker disarms at once, and the hold starts again
        assert!(!g.update(3100, STEAM, EngineState::Steam, false, false));
        assert!(!g.update(3200, BREW | STEAM, EngineState::Steam, false, false));
        assert!(!g.update(6000, BREW | STEAM, EngineState::Steam, false, false));
        assert!(g.update(6200, BREW | STEAM, EngineState::Steam, false, false));
        // brew first (a shot is running: Brewing, pump on) never arms, whatever the steam rocker does
        let mut g = OtaGate::default();
        for t in (0..10_000).step_by(100) {
            assert!(!g.update(t, BREW | STEAM, EngineState::Brewing, true, true));
        }
        // steam alone, brew alone, or the pump running in steam mode: never armed
        let mut g = OtaGate::default();
        for t in (0..10_000).step_by(100) {
            assert!(!g.update(t, STEAM, EngineState::Steam, false, false));
            assert!(!g.update(t, BREW, EngineState::Ready, false, false));
            assert!(!g.update(t, BREW | STEAM, EngineState::Steam, true, false));
        }
    }

    #[test]
    fn panel_leds_follow_state() {
        use super::panel_leds;
        assert_eq!(panel_leds(EngineState::Heating, 0, 20.0, 93.0, 0)[0], true); // power lamp: on whenever running
        assert_eq!(panel_leds(EngineState::Ready, coffee_io::fault::OVER_TEMP, 93.0, 93.0, 150), [false, false, false]); // fault: fast blink (off phase)
        assert_eq!(panel_leds(EngineState::Ready, coffee_io::fault::OVER_TEMP, 93.0, 93.0, 50), [true, false, false]); // fault: fast blink (on phase)
        assert_eq!(panel_leds(EngineState::Ready, 0, 93.0, 93.0, 700), [true, true, false]);
        assert_eq!(panel_leds(EngineState::Brewing, 0, 93.0, 93.0, 700), [true, true, false]);
        assert_eq!(panel_leds(EngineState::BrewDone, 0, 93.0, 93.0, 700), [true, false, false]); // shot done: coffee lamp out
        assert_eq!(panel_leds(EngineState::Heating, 0, 60.0, 93.0, 700)[1], false); // blinking: off half the time
        assert_eq!(panel_leds(EngineState::Heating, 0, 60.0, 93.0, 100)[1], true);
        assert_eq!(panel_leds(EngineState::Steam, 0, 139.0, 140.0, 700), [true, false, true]);
        assert_eq!(panel_leds(EngineState::Steam, 0, 120.0, 140.0, 700)[2], false);
        assert_eq!(panel_leds(EngineState::Ready, 1, 93.0, 93.0, 50), [true, false, false]); // fault: power blinks
    }
}

