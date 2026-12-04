//! Physical models for an emulated espresso machine.
//!
//! Start at [`machine::Machine`]. Parameters live in [`config::ModelConfig`] and are
//! loaded from `models/*.toml`. Each mains cycle the emulator asks the machine for
//! a [`coffee_io::SensorFrame`], gets actuator commands back from the engine, and
//! calls [`machine::Machine::step_cycle`].

pub mod config;
pub mod machine;
pub mod water;

pub use config::ModelConfig;
pub use machine::{Actuators, Machine, Value};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::water;

    fn run(m: &mut Machine, secs: f64, act: Actuators) {
        let n = (secs / m.period_s()).round() as usize;
        for _ in 0..n {
            m.sensor_frame();
            m.step_cycle(act);
        }
    }

    #[test]
    fn heat_up_is_plausible() {
        let mut m = Machine::new(ModelConfig::default(), 1);
        let on = Actuators {
            heater: true,
            ..Default::default()
        };
        let mut t93 = None;
        let dt = m.period_s();
        for i in 0..(600.0 / dt) as usize {
            m.sensor_frame();
            m.step_cycle(on);
            if t93.is_none() && m.t_body > 93.0 {
                t93 = Some(i as f64 * dt);
            }
        }
        let t93 = t93.expect("never reached 93 C");
        // A ~1.4 kW heater into ~1 kJ/K of brass+water: on the order of a minute or two.
        assert!(
            (40.0..240.0).contains(&t93),
            "body reached 93 C after {t93}s"
        );
        // Full power forever must eventually trip the steam thermostat (145 C).
        assert!(m.thermostat_open || m.t_body > 130.0);
    }

    #[test]
    fn blind_basket_hits_opv() {
        let mut cfg = ModelConfig::default();
        cfg.sim.initial_temp_c = 90.0;
        let mut m = Machine::new(cfg, 1);
        m.puck_present = true;
        m.cfg.puck.grind = 1000.0; // effectively blind
        let act = Actuators {
            pump: true,
            valve: true,
            heater: false,
        };
        run(&mut m, 8.0, act);
        let p = m.p;
        assert!((9.5..12.5).contains(&p), "dead-head pressure {p}");
        assert!(m.q_opv > 1.0);
    }

    #[test]
    fn shot_flows_at_nine_bar_ish() {
        let mut cfg = ModelConfig::default();
        cfg.sim.initial_temp_c = 93.0;
        cfg.hydraulics.opv_crack_bar = 9.0;
        let mut m = Machine::new(cfg, 1);
        let act = Actuators {
            pump: true,
            valve: true,
            heater: false,
        };
        run(&mut m, 30.0, act);
        assert!(m.cup_g > 20.0 && m.cup_g < 90.0, "cup {}", m.cup_g);
        assert!(m.p > 6.0, "pressure {}", m.p);
    }

    #[test]
    fn steam_pressure_follows_saturation() {
        let mut cfg = ModelConfig::default();
        cfg.sim.initial_temp_c = 140.0;
        let mut m = Machine::new(cfg, 1);
        m.water_ml = 100.0; // headspace present
        run(&mut m, 0.5, Actuators::default());
        assert!((m.p - 2.6).abs() < 0.3, "steam pressure {}", m.p);
    }

    fn warm(temp: f64) -> Machine {
        let mut cfg = ModelConfig::default();
        cfg.sim.initial_temp_c = temp;
        Machine::new(cfg, 7)
    }

    const BREW: Actuators = Actuators {
        pump: true,
        valve: true,
        heater: false,
    };

    #[test]
    fn idle_seepage_returns_to_the_reservoir() {
        // No heat flow at all (ambient = water temperature), so the only thing moving
        // water is the pump and then seepage back through the check valve.
        let mut cfg = ModelConfig::default();
        cfg.sim.initial_temp_c = 60.0;
        cfg.thermal.ambient_c = 60.0;
        cfg.reservoir.temp_c = 60.0;
        let mut m = Machine::new(cfg, 1);
        run(
            &mut m,
            0.6,
            Actuators {
                pump: true,
                ..Default::default()
            },
        );
        run(&mut m, 0.2, Actuators::default());
        let c = m.cfg.hydraulics.compliance_ml_per_bar;
        let before = m.reservoir_ml + c * m.p;
        assert!(m.p > 1.0, "should have pressurised: {}", m.p);
        run(&mut m, 300.0, Actuators::default());
        let after = m.reservoir_ml + c * m.p;
        assert!(
            (after - before).abs() < 0.05,
            "water not conserved while idle: {before} -> {after}"
        );
    }

    #[test]
    fn shot_water_is_accounted_for() {
        let mut m = warm(93.0);
        let r0 = m.reservoir_ml;
        run(&mut m, 25.0, BREW);
        run(&mut m, 3.0, Actuators::default()); // valve shuts, headspace vents to the tray
        let used = r0 - m.reservoir_ml;
        let c = m.cfg.hydraulics.compliance_ml_per_bar;
        let placed = m.absorbed_ml + m.through_ml + m.tray_ml + m.head_ml + c * m.p;
        // Boiler-water contraction while it cools a little is the only other term.
        assert!(
            (used - placed).abs() < 2.0,
            "pumped {used:.1} ml, found {placed:.1} ml"
        );
    }

    #[test]
    fn heater_energy_goes_into_the_metal_and_water() {
        let mut m = warm(22.0);
        let (b0, w0, f0) = (m.t_body, m.t_water, m.t_pf);
        run(
            &mut m,
            60.0,
            Actuators {
                heater: true,
                ..Default::default()
            },
        );
        let th = &m.cfg.thermal;
        let stored = (m.t_body - b0) * th.boiler_mass_kg * th.boiler_cp
            + (m.t_water - w0) * m.water_ml * 4.18
            + (m.t_pf - f0) * th.portafilter_mass_kg * th.portafilter_cp;
        let ratio = stored / m.energy_in_j;
        // A little leaks to ambient; none may appear from nowhere.
        assert!((0.9..=1.0).contains(&ratio), "stored/in = {ratio:.3}");
    }

    #[test]
    fn cools_monotonically_towards_ambient() {
        let mut m = warm(93.0);
        let mut last = m.t_body;
        for _ in 0..60 {
            run(&mut m, 60.0, Actuators::default());
            assert!(m.t_body <= last + 1e-9, "warmed up with the heater off");
            assert!(m.t_body > m.cfg.thermal.ambient_c - 0.01);
            last = m.t_body;
        }
        assert!(
            m.t_body < 60.0,
            "an hour off should cool a lot: {}",
            m.t_body
        );
    }

    #[test]
    fn finer_grind_means_less_coffee() {
        let cup = |g: f64| {
            let mut m = warm(93.0);
            m.cfg.puck.grind = g;
            run(&mut m, 25.0, BREW);
            m.cup_g
        };
        let (coarse, normal, fine) = (cup(0.6), cup(1.0), cup(1.6));
        assert!(coarse > normal && normal > fine, "{coarse} {normal} {fine}");
    }

    #[test]
    fn open_steam_wand_steals_the_shot() {
        let cup = |wand: bool| {
            let mut m = warm(93.0);
            m.wand_open = wand;
            run(&mut m, 25.0, BREW);
            (m.cup_g, m.tray_ml)
        };
        let (shut, open) = (cup(false), cup(true));
        assert!(
            open.0 < shut.0 * 0.6,
            "wand open: {open:?} vs shut {shut:?}"
        );
        assert!(open.1 > shut.1 + 20.0);
    }

    #[test]
    fn low_mains_weakens_the_pump() {
        let dead_head = |v: f64| {
            let mut m = warm(90.0);
            m.cfg.mains.voltage_v = v;
            m.cfg.puck.grind = 1000.0;
            run(&mut m, 8.0, BREW);
            (m.p, m.pump_curve_ml_s(0.0))
        };
        let (p_full, q_full) = dead_head(230.0);
        let (p_sag, q_sag) = dead_head(207.0);
        assert!(q_sag < q_full * 0.95, "free flow {q_sag} vs {q_full}");
        // The OPV still caps it if the pump can reach it; it must not exceed nominal.
        assert!(p_sag <= p_full + 0.05, "{p_sag} vs {p_full}");
    }

    #[test]
    fn one_pump_cycle_is_one_stroke() {
        // Open group, no puck: the pump works against ~0 bar. Each commanded cycle
        // must deliver one positive-half stroke, i.e. curve(0) / mains_hz ml, and
        // the reported flow over that cycle averages to the curve.
        let mut m = warm(60.0);
        m.portafilter_attached = false;
        let q0 = m.pump_curve_ml_s(0.0);
        let per = m.period_s();
        let r0 = m.reservoir_ml;
        let mut strokes = 0;
        for k in 0..120 {
            let pump = k % 3 == 0;
            strokes += pump as u32;
            m.step_cycle(Actuators {
                pump,
                valve: true,
                heater: false,
            });
            if pump {
                assert!(
                    (m.q_pump - q0).abs() / q0 < 0.05,
                    "cycle flow {} vs {q0}",
                    m.q_pump
                );
            } else {
                assert_eq!(m.q_pump, 0.0);
            }
        }
        let pumped = r0 - m.reservoir_ml;
        let expect = strokes as f64 * q0 * per;
        assert!(
            (pumped - expect).abs() / expect < 0.05,
            "pumped {pumped} vs {expect}"
        );
    }

    const HEAT: Actuators = Actuators {
        heater: true,
        pump: false,
        valve: false,
    };

    /// Water is neither made nor lost: a steaming session from a liquid-full boiler, then
    /// a flush with the portafilter off (the case that used to create ~360 ml from nothing).
    #[test]
    fn steaming_and_flush_conserve_water() {
        let mut m = warm(138.0);
        m.portafilter_attached = false;
        let w0 = m.water_inventory_ml();
        let r0 = m.reservoir_ml;
        m.wand_open = true;
        run(&mut m, 30.0, HEAT);
        let steamed = m.steam_out_g;
        assert!(steamed > 5.0, "only {steamed} g of steam in 30 s");
        assert!(m.water_ml < m.cfg.thermal.boiler_capacity_ml - 5.0, "no headspace formed");
        let w1 = m.water_inventory_ml();
        assert!((w1 - w0).abs() < 0.2, "steaming: {w0:.2} -> {w1:.2} ml");
        m.wand_open = false;
        run(&mut m, 30.0, BREW);
        run(&mut m, 30.0, Actuators::default());
        let w2 = m.water_inventory_ml();
        assert!((w2 - w0).abs() < 0.3, "flush: {w0:.2} -> {w2:.2} ml");
        // The pump refilled the boiler, and the tray holds about what the tank lost.
        assert!(m.water_ml > m.cfg.thermal.boiler_capacity_ml - 0.5, "not refilled: {}", m.water_ml);
        let lost = r0 - m.reservoir_ml;
        assert!(
            (m.tray_ml + m.steam_out_g + m.flash_out_g - lost).abs() < 3.0 + m.expansion_ml.abs(),
            "tray {:.1} + vapour {:.1} vs tank {lost:.1}",
            m.tray_ml,
            m.steam_out_g + m.flash_out_g
        );
    }

    /// Steam carries its latent heat: with no heater and no losses, the sensible heat the
    /// boiler gives up equals the latent plus sensible heat that left as vapour.
    #[test]
    fn steam_energy_balance() {
        let mut cfg = ModelConfig::default();
        cfg.sim.initial_temp_c = 140.0;
        cfg.thermal.loss_boiler_w_k = 0.0;
        let mut m = Machine::new(cfg, 3);
        m.portafilter_attached = false;
        m.water_ml = 120.0;
        m.p = water::p_sat_gauge(140.0);
        m.wand_open = true;
        let th = m.cfg.thermal.clone();
        let c_b = th.boiler_mass_kg * th.boiler_cp;
        let e = |m: &Machine| c_b * m.t_body + m.water_ml * water::CP * m.t_water;
        let (e0, tw0) = (e(&m), m.t_water);
        run(&mut m, 20.0, Actuators::default());
        let lost = e0 - e(&m);
        let t_avg = 0.5 * (tw0 + m.t_water);
        let out = m.latent_j + m.steam_out_g * water::CP * t_avg;
        assert!(m.t_water < tw0 - 3.0, "steaming without heat must cool the water");
        assert!(
            (lost - out).abs() / out < 0.03,
            "boiler lost {lost:.0} J, vapour carried {out:.0} J"
        );
    }

    /// The open wand at a typical steam pressure (~2.6 bar, 140 C) is a ~1 kW load: Napier's
    /// choked-flow rule (m = C A p_abs) with a ~1.2 mm tip and Cd ~0.7 gives ~0.5 g/s, and
    /// 0.5 g/s x 2.2 kJ/g = 1.1 kW, the same order as the 1.37 kW element (single-boiler
    /// machines steam at roughly their element's power and sag).
    #[test]
    fn steam_load_is_kilowatt_class() {
        let m = warm(140.0);
        let p = water::p_sat_gauge(140.0);
        let g_s = m.steam_orifice_g_s(p);
        let kw = g_s * water::H_FG / 1000.0;
        assert!((0.7..1.6).contains(&kw), "{g_s:.3} g/s = {kw:.2} kW at {p:.2} bar");
        assert_eq!(m.steam_orifice_g_s(0.0), 0.0);
        // And dynamically: the first seconds of steaming from a 140 C boiler with headspace.
        let mut m = warm(140.0);
        m.water_ml = 120.0;
        m.wand_open = true;
        run(&mut m, 2.0, Actuators::default());
        assert!((0.3..0.8).contains(&m.steam_g_s), "steam {} g/s", m.steam_g_s);
    }

    /// Liquid-full and two-phase meet at p_sat: crossing the boundary back and forth (slow
    /// heating against seepage, then cooling) must not make the pressure jump or chatter.
    #[test]
    fn full_and_headspace_boundary_is_smooth() {
        let mut m = warm(125.0);
        m.p = water::p_sat_gauge(125.0);
        let mut last = m.p;
        let mut max_step: f64 = 0.0;
        let mut crossings = 0;
        let mut was_full = true;
        let cap = m.cfg.thermal.boiler_capacity_ml;
        for k in 0..(240.0 / m.period_s()) as usize {
            // ~25% duty, heating then cooling.
            let heater = k < 6000 && k % 4 == 0;
            m.step_cycle(Actuators { heater, ..Default::default() });
            let full = m.water_ml >= cap - 1e-9;
            if full != was_full {
                crossings += 1;
                was_full = full;
            }
            max_step = max_step.max((m.p - last).abs());
            last = m.p;
        }
        assert!(max_step < 0.02, "pressure jumped {max_step:.4} bar in one cycle");
        assert!(crossings >= 1, "never crossed the boundary");
        assert!(crossings <= 6, "chattered across the boundary {crossings} times");
    }

    /// A headspace that cools below 100 C pulls water back in from the tank (no vacuum
    /// survives, no water appears from nowhere).
    #[test]
    fn cooled_headspace_refills_from_the_tank() {
        let mut m = warm(105.0);
        m.water_ml = 120.0;
        let w0 = m.water_inventory_ml();
        run(&mut m, 1800.0, Actuators::default());
        assert!(m.t_water < 100.0);
        assert!(m.water_ml > m.cfg.thermal.boiler_capacity_ml - 0.01, "{}", m.water_ml);
        let w1 = m.water_inventory_ml();
        assert!((w1 - w0).abs() < 0.2, "{w0} -> {w1}");
    }

    /// The thermostat's tolerance moves both its points.
    #[test]
    fn thermostat_tolerance_shifts_the_cutout() {
        for tol in [-5.0, 0.0, 5.0] {
            let mut m = warm(22.0);
            m.cfg.heater.cutoff_tolerance_c = tol;
            let mut opened_at = None;
            for _ in 0..(900.0 / m.period_s()) as usize {
                m.step_cycle(HEAT);
                if m.thermostat_open && opened_at.is_none() {
                    opened_at = Some(m.t_body);
                }
            }
            let at = opened_at.expect("never opened");
            assert!((at - (145.0 + tol)).abs() < 0.5, "tol {tol}: opened at {at}");
        }
    }
}
