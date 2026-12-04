//! The LP core's over-temperature cutout: the `ARM` line the board ANDs with the heater, pump and
//! valve drives. Independent of the HP core: it uses only the LP core's own readings.
//!
//! `ARM` is high only while the LP core has a reading no older than `sensor_timeout_ms` and the
//! hot junction is below the ceiling. Once it drops for heat, it comes back only after the boiler
//! has cooled `hysteresis_uv` below the ceiling, so it can't chatter at the limit.
//!
//! Liveness needs no extra mechanism: the HP core already watches the readings this core publishes
//! (a stale thermocouple is an engine fault, heater off), and the RTC watchdog covers the HP core.
//!
//! Time is a wrapping millisecond counter; only differences are used and the reading's age
//! saturates, so nothing misbehaves after 49.7 days of uptime.

use crate::typek_int::{HARD_CEILING_UV, hot_junction_uv};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub ceiling_uv: i32,
    pub hysteresis_uv: i32,
    pub sensor_timeout_ms: u32,
}

impl Config {
    /// 160 °C; about 10 °C of hysteresis; the MCP3421 converts every ~267 ms, so 2 s is about
    /// seven missed conversions.
    pub const DEFAULT: Config =
        Config { ceiling_uv: HARD_CEILING_UV, hysteresis_uv: 400, sensor_timeout_ms: 2_000 };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Reason {
    /// `ARM` is high.
    None = 0,
    /// No reading yet, or none for `sensor_timeout_ms`.
    NoReading = 1,
    /// Above the ceiling, or not yet cooled past the hysteresis band.
    Hot = 2,
}

#[derive(Clone, Debug)]
pub struct Cutout {
    cfg: Config,
    started: bool,
    prev_ms: u32,
    hot_uv: Option<i32>,
    age_ms: u32,
    tripped_hot: bool,
    reason: Reason,
    trips: u32,
}

impl Cutout {
    pub const fn new(cfg: Config) -> Self {
        // the ceiling can only be lowered, never raised past the hard one
        let cfg = if cfg.ceiling_uv > HARD_CEILING_UV { Config { ceiling_uv: HARD_CEILING_UV, ..cfg } } else { cfg };
        Self { cfg, started: false, prev_ms: 0, hot_uv: None, age_ms: 0, tripped_hot: false, reason: Reason::NoReading, trips: 0 }
    }

    pub fn reason(&self) -> Reason {
        self.reason
    }
    /// Times `ARM` has dropped after being high.
    pub fn trips(&self) -> u32 {
        self.trips
    }
    pub fn armed(&self) -> bool {
        self.reason == Reason::None
    }

    /// Advance. `fresh` is a new reading this step: (MCP3421 uV, cold junction centi-°C).
    /// Returns the `ARM` level.
    pub fn step(&mut self, now_ms: u32, fresh: Option<(i32, i32)>) -> bool {
        let dt = if self.started { now_ms.wrapping_sub(self.prev_ms) } else { 0 };
        self.started = true;
        self.prev_ms = now_ms;

        match fresh {
            Some((tc_uv, cj_cc)) => {
                self.hot_uv = Some(hot_junction_uv(tc_uv, cj_cc));
                self.age_ms = 0;
            }
            None => self.age_ms = self.age_ms.saturating_add(dt),
        }

        let was = self.armed();
        self.reason = match self.hot_uv {
            Some(_) if self.age_ms > self.cfg.sensor_timeout_ms => Reason::NoReading,
            None => Reason::NoReading,
            Some(h) => {
                if h > self.cfg.ceiling_uv {
                    self.tripped_hot = true;
                } else if h <= self.cfg.ceiling_uv - self.cfg.hysteresis_uv {
                    self.tripped_hot = false;
                }
                if self.tripped_hot { Reason::Hot } else { Reason::None }
            }
        };
        if was && !self.armed() {
            self.trips = self.trips.saturating_add(1);
        }
        self.armed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 10 ms LP loop with a conversion every 27 loops (~270 ms).
    struct Sim {
        c: Cutout,
        t: u32,
        k: u32,
        sensor_alive: bool,
        tc_uv: i32,
    }

    impl Sim {
        fn at(t0: u32) -> Self {
            Self { c: Cutout::new(Config::DEFAULT), t: t0, k: 0, sensor_alive: true, tc_uv: 3_000 }
        }
        fn run(&mut self, ms: u32) -> bool {
            let mut armed = self.c.armed();
            for _ in 0..ms / 10 {
                self.t = self.t.wrapping_add(10);
                self.k += 1;
                // 25 C cold junction: ~990 uV, so tc_uv 3000 is ~98 C
                let fresh = (self.sensor_alive && self.k.is_multiple_of(27)).then_some((self.tc_uv, 2_500));
                armed = self.c.step(self.t, fresh);
            }
            armed
        }
    }

    #[test]
    fn arms_on_the_first_good_reading() {
        let mut w = Sim::at(0);
        assert!(!w.run(260));
        assert_eq!(w.c.reason(), Reason::NoReading);
        assert!(w.run(20));
    }

    #[test]
    fn over_the_ceiling_drops_arm_with_hysteresis() {
        let mut w = Sim::at(0);
        assert!(w.run(1_000));
        w.tc_uv = HARD_CEILING_UV; // plus the cold junction: over
        assert!(!w.run(300));
        assert_eq!((w.c.reason(), w.c.trips()), (Reason::Hot, 1));
        w.tc_uv = HARD_CEILING_UV - 990 - 200; // under the ceiling, inside the band
        assert!(!w.run(2_000));
        w.tc_uv = HARD_CEILING_UV - 990 - 500; // past the band
        assert!(w.run(300));
    }

    #[test]
    fn losing_the_sensor_drops_arm() {
        let mut w = Sim::at(0);
        assert!(w.run(1_000));
        w.sensor_alive = false;
        assert!(w.run(1_700));
        assert!(!w.run(600));
        assert_eq!(w.c.reason(), Reason::NoReading);
        w.sensor_alive = true;
        assert!(w.run(300), "comes back with the readings");
    }

    #[test]
    fn ceiling_cannot_be_raised() {
        let c = Cutout::new(Config { ceiling_uv: i32::MAX, ..Config::DEFAULT });
        assert_eq!(c.cfg.ceiling_uv, HARD_CEILING_UV);
    }

    #[test]
    fn survives_clock_wrap() {
        let mut w = Sim::at(u32::MAX - 1_995);
        assert!(w.run(4_000));
        w.sensor_alive = false;
        assert!(!w.run(2_500));
    }
}
