//! Model parameters. Loaded from a TOML file in `models/`; every numeric leaf is
//! addressable by its dotted path (e.g. `thermal.boiler_mass_kg`) for scenario
//! overrides and for `coffee-emu fit`.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelConfig {
    pub meta: Meta,
    pub mains: Mains,
    pub heater: Heater,
    pub thermal: Thermal,
    pub hydraulics: Hydraulics,
    pub pump: Pump,
    pub puck: Puck,
    pub cup: Cup,
    pub scale: Scale,
    pub thermocouple: Thermocouple,
    pub pressure_sensor: PressureSensor,
    pub reservoir: Reservoir,
    pub sim: Sim,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Meta {
    pub name: String,
    pub notes: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Mains {
    pub voltage_v: f64,
    pub frequency_hz: f64,
}
impl Default for Mains {
    fn default() -> Self {
        Self {
            voltage_v: 230.0,
            frequency_hz: 50.0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Heater {
    /// Element power at `rated_voltage_v`. Resistance is derived: R = V^2 / P.
    pub power_w: f64,
    pub rated_voltage_v: f64,
    /// The stock steam thermostat (bimetal, on the boiler body) left in series with the element:
    /// nominal opening and re-closing temperatures. Stock GCP part: 145 C.
    pub cutoff_open_c: f64,
    pub cutoff_close_c: f64,
    /// Part-to-part tolerance of that thermostat, added to both its opening and closing points
    /// (sweep it: KSD-type bimetal discs are typically +-5 C).
    pub cutoff_tolerance_c: f64,
    /// One-shot thermal fuse on the boiler body.
    pub thermal_fuse_c: f64,
}
impl Default for Heater {
    fn default() -> Self {
        Self {
            power_w: 1370.0,
            rated_voltage_v: 230.0,
            cutoff_open_c: 145.0,
            cutoff_close_c: 130.0,
            cutoff_tolerance_c: 0.0,
            thermal_fuse_c: 184.0,
        }
    }
}

/// Lumped thermal network: boiler body (incl. element) <-> water, body <->
/// portafilter/group, everything -> ambient. Brew water exchanges heat with the
/// portafilter on its way to the puck (effectiveness-NTU).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Thermal {
    pub ambient_c: f64,
    /// Air temperature inside the chassis (what a detached probe settles to).
    pub chassis_air_c: f64,
    pub boiler_mass_kg: f64,
    /// J/(kg K). Brass ~380, aluminium ~900.
    pub boiler_cp: f64,
    /// Water volume of a full boiler.
    pub boiler_capacity_ml: f64,
    /// Body <-> water conductance with the element fully submerged.
    pub h_boiler_water_w_k: f64,
    /// Extra body <-> water conductance per ml/s of throughflow (forced convection).
    pub h_flow_gain_w_k_per_ml_s: f64,
    pub loss_boiler_w_k: f64,
    pub portafilter_mass_kg: f64,
    pub portafilter_cp: f64,
    pub h_boiler_portafilter_w_k: f64,
    pub loss_portafilter_w_k: f64,
    /// UA between brew water and the group/screen/portafilter on the way out.
    pub screen_ua_w_k: f64,
}
impl Default for Thermal {
    fn default() -> Self {
        Self {
            ambient_c: 22.0,
            chassis_air_c: 35.0,
            boiler_mass_kg: 1.3,
            boiler_cp: 380.0,
            boiler_capacity_ml: 136.0,
            h_boiler_water_w_k: 45.0,
            h_flow_gain_w_k_per_ml_s: 4.0,
            loss_boiler_w_k: 0.55,
            portafilter_mass_kg: 0.5,
            portafilter_cp: 380.0,
            h_boiler_portafilter_w_k: 1.2,
            loss_portafilter_w_k: 0.25,
            screen_ua_w_k: 3.0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Hydraulics {
    /// Liquid-side compliance (hoses, boiler flex, trapped air), ml per bar.
    pub compliance_ml_per_bar: f64,
    /// Over-pressure valve: soft-knee relief back to the reservoir.
    pub opv_crack_bar: f64,
    pub opv_k_ml_s_per_bar: f64,
    pub opv_softness_bar: f64,
    /// Solenoid + shower screen resistance, bar per ml/s.
    pub valve_screen_r: f64,
    /// Steam wand: liquid resistance (hot water), bar per ml/s.
    pub wand_liquid_r: f64,
    /// Steam wand as a vapour orifice: choked mass flow per bar *absolute* boiler pressure
    /// (Napier: m = C * A * p_abs), with a subsonic roll-off below the critical ratio.
    pub wand_steam_g_s_per_bar_abs: f64,
    /// Headspace (ml) over which the wand's pickup at the top of the boiler goes from
    /// spitting water to dry steam.
    pub wand_pickup_ml: f64,
    /// Slow seepage out of the sealed boiler circuit (pump check valve, solenoid
    /// seat), ml/s per bar. Sets how far thermal expansion pressurises the idle
    /// boiler and how fast it bleeds off. Fit from an idle pressure log.
    pub seep_ml_s_per_bar: f64,
}
impl Default for Hydraulics {
    fn default() -> Self {
        Self {
            compliance_ml_per_bar: 0.8,
            opv_crack_bar: 10.0,
            opv_k_ml_s_per_bar: 4.0,
            opv_softness_bar: 0.4,
            valve_screen_r: 0.05,
            wand_liquid_r: 0.6,
            wand_steam_g_s_per_bar_abs: 0.14,
            wand_pickup_ml: 3.0,
            seep_ml_s_per_bar: 0.004,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Pump {
    /// (bar, cc/min) average flow at rated voltage and frequency, continuous running.
    /// Default: Ulka E5 datasheet.
    pub curve: Vec<(f64, f64)>,
    pub rated_voltage_v: f64,
    pub rated_hz: f64,
    /// 1.0 = new. Multiplies delivered volume per stroke.
    pub wear: f64,
}
impl Default for Pump {
    fn default() -> Self {
        Self {
            curve: vec![
                (0.0, 650.0),
                (2.0, 520.0),
                (4.0, 420.0),
                (6.0, 350.0),
                (7.0, 330.0),
                (8.0, 300.0),
                (10.0, 210.0),
                (12.0, 140.0),
                (14.0, 60.0),
                (15.0, 0.0),
            ],
            rated_voltage_v: 230.0,
            rated_hz: 50.0,
            wear: 1.0,
        }
    }
}

/// Puck: headspace fill -> wetting front (resistance grows with wetted depth, no
/// drips) -> Darcy flow whose resistance compacts with pressure, swells early and
/// erodes with throughput.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Puck {
    pub dose_g: f64,
    /// Multiplier on resistance: >1 finer, <1 coarser.
    pub grind: f64,
    /// Base resistance per gram of dose, bar per (ml/s).
    pub r_per_g: f64,
    /// Fractional resistance increase per bar across the puck (compaction).
    pub compression_per_bar: f64,
    pub swell_amp: f64,
    pub swell_tau_s: f64,
    /// Resistance divisor growth per ml through the puck.
    pub erosion_per_ml: f64,
    pub headspace_ml: f64,
    /// Water retained by the puck per gram of dose.
    pub absorb_g_per_g: f64,
    /// Dissolved solids: initial concentration (g/ml) and decay volume (ml).
    pub solids_c0: f64,
    pub solids_decay_ml: f64,
}
impl Default for Puck {
    fn default() -> Self {
        Self {
            dose_g: 18.0,
            grind: 1.0,
            r_per_g: 0.095,
            compression_per_bar: 0.15,
            swell_amp: 0.3,
            swell_tau_s: 5.0,
            erosion_per_ml: 0.008,
            headspace_ml: 12.0,
            absorb_g_per_g: 1.1,
            solids_c0: 0.12,
            solids_decay_ml: 25.0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Cup {
    /// First-order lag between leaving the basket and landing in the cup.
    pub drip_tau_s: f64,
}
impl Default for Cup {
    fn default() -> Self {
        Self { drip_tau_s: 0.4 }
    }
}

/// Bluetooth scale: sample-and-hold, transport latency, quantisation, noise.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Scale {
    pub connected: bool,
    pub period_s: f64,
    pub latency_s: f64,
    pub resolution_g: f64,
    pub noise_g: f64,
    /// Extra noise (g RMS) while the pump is stroking: vibration through the drip tray.
    pub vibration_noise_g: f64,
}
impl Default for Scale {
    fn default() -> Self {
        Self {
            connected: true,
            period_s: 0.1,
            latency_s: 0.25,
            resolution_g: 0.1,
            noise_g: 0.03,
            vibration_noise_g: 0.15,
        }
    }
}

/// Boiler thermocouple as wired on the controller: an ungrounded K-type M4 screw-in probe, its own
/// wires to the board's socket, the MCP3421 (PGA 8, 18 bit, 2 uV/LSB, 3.75 SPS) reading the EMF and a
/// TMP117 beside the socket reading the cold junction.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Thermocouple {
    /// Probe lag relative to the boiler body (M4 screw-in junction in the thermostat seat).
    pub tau_s: f64,
    /// Measured / true EMF: the 2 x 1k filter against the ADC's ~281k input at PGA 8. The engine's
    /// `thermocouple.input_gain` holds what it *believes*.
    pub input_gain: f64,
    /// Systematic error (probe placement / thermal contact), deg C.
    pub offset_c: f64,
    /// Noise on each conversion, uV RMS (the 1 uF / 2k filter and the ADC's sinc filter at 3.75 SPS
    /// leave a few uV of pickup from the heater wiring).
    pub noise_uv: f64,
    /// Mains cycles per conversion: 60 Hz / 3.75 SPS = 16.
    pub conv_cycles: u32,
    /// The board (cold junction) settles at ambient + this fraction of the boiler's rise above
    /// ambient, with time constant `board_tau_s` (it sits in the case beside the boiler).
    pub board_rise_frac: f64,
    pub board_tau_s: f64,
}
impl Default for Thermocouple {
    fn default() -> Self {
        Self {
            tau_s: 6.0,
            input_gain: 0.993,
            offset_c: 0.0,
            noise_uv: 3.0,
            conv_cycles: 16,
            board_rise_frac: 0.2,
            board_tau_s: 600.0,
        }
    }
}

/// 0.5-4.5 V ratiometric transducer on 5 V, through the 47k/100k divider.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PressureSensor {
    pub range_bar: f64,
    pub v_zero_mv: f64,
    pub v_full_mv: f64,
    pub divider: f64,
    /// Noise on the per-cycle oversampled average, in bar.
    pub noise_bar: f64,
    /// Noise on each single ADC sample, millivolts RMS at the pin (sets the peak-to-peak floor
    /// with the pump off; ESP32-C6 ADC1 with curve calibration, est).
    pub sample_noise_mv: f64,
    pub tau_s: f64,
    /// Zero drift of the real part (bar). The power-on self-zero removes it.
    pub offset_bar: f64,
}
impl Default for PressureSensor {
    fn default() -> Self {
        Self {
            range_bar: 12.0, // Gaggiuino's 0-1.2 MPa transducer (BUY.md 7)
            v_zero_mv: 500.0,
            v_full_mv: 4500.0,
            divider: 100.0 / 147.0,
            noise_bar: 0.02,
            sample_noise_mv: 3.0,
            tau_s: 0.003,
            offset_bar: 0.0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Reservoir {
    pub capacity_ml: f64,
    pub initial_ml: f64,
    pub temp_c: f64,
}
impl Default for Reservoir {
    fn default() -> Self {
        Self {
            capacity_ml: 2100.0,
            initial_ml: 1800.0,
            temp_c: 22.0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Sim {
    /// Physics substeps per mains half-cycle.
    pub substeps: u32,
    pub initial_temp_c: f64,
    /// Extra whole mains cycles between the engine's decision and the loads
    /// switching. The decision for cycle k always applies to cycle k+1 (lockstep
    /// models that already), so real hardware is 0.
    pub actuator_delay_cycles: u32,
}
impl Default for Sim {
    fn default() -> Self {
        Self {
            substeps: 20,
            initial_temp_c: 22.0,
            actuator_delay_cycles: 0,
        }
    }
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            meta: Meta {
                name: "default".into(),
                notes: String::new(),
            },
            mains: Default::default(),
            heater: Default::default(),
            thermal: Default::default(),
            hydraulics: Default::default(),
            pump: Default::default(),
            puck: Default::default(),
            cup: Default::default(),
            scale: Default::default(),
            thermocouple: Default::default(),
            pressure_sensor: Default::default(),
            reservoir: Default::default(),
            sim: Default::default(),
        }
    }
}

impl ModelConfig {
    pub fn from_toml_str(s: &str) -> Result<Self> {
        toml::from_str(s).context("parsing model TOML")
    }

    pub fn load(path: &std::path::Path) -> Result<Self> {
        let s =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::from_toml_str(&s).with_context(|| format!("in {}", path.display()))
    }

    pub fn to_toml_string(&self) -> String {
        toml::to_string_pretty(self).expect("model config always serialises")
    }

    /// Read a numeric leaf by dotted path.
    pub fn get_path(&self, path: &str) -> Result<f64> {
        let v = toml::Value::try_from(self)?;
        let mut cur = &v;
        for part in path.split('.') {
            cur = cur
                .get(part)
                .with_context(|| format!("no model parameter `{path}`"))?;
        }
        match cur {
            toml::Value::Float(f) => Ok(*f),
            toml::Value::Integer(i) => Ok(*i as f64),
            toml::Value::Boolean(b) => Ok(*b as u8 as f64),
            _ => bail!("model parameter `{path}` is not numeric"),
        }
    }

    /// Set a numeric (or boolean) leaf by dotted path.
    pub fn set_path(&mut self, path: &str, value: f64) -> Result<()> {
        let mut v = toml::Value::try_from(&*self)?;
        let mut cur = &mut v;
        for part in path.split('.') {
            cur = cur
                .get_mut(part)
                .with_context(|| format!("no model parameter `{path}`"))?;
        }
        *cur = match cur {
            toml::Value::Float(_) => toml::Value::Float(value),
            toml::Value::Integer(_) => toml::Value::Integer(value.round() as i64),
            toml::Value::Boolean(_) => toml::Value::Boolean(value != 0.0),
            _ => bail!("model parameter `{path}` is not numeric"),
        };
        *self = v.try_into().context("re-applying model config")?;
        Ok(())
    }

    /// All numeric leaf paths, for discovery in the UI.
    pub fn numeric_paths(&self) -> Vec<String> {
        fn walk(prefix: &str, v: &toml::Value, out: &mut Vec<String>) {
            match v {
                toml::Value::Table(t) => {
                    for (k, v) in t {
                        let p = if prefix.is_empty() {
                            k.clone()
                        } else {
                            format!("{prefix}.{k}")
                        };
                        walk(&p, v, out);
                    }
                }
                toml::Value::Float(_) | toml::Value::Integer(_) | toml::Value::Boolean(_) => {
                    out.push(prefix.to_string())
                }
                _ => {}
            }
        }
        let mut out = vec![];
        walk("", &toml::Value::try_from(self).unwrap(), &mut out);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn path_get_set() {
        let mut c = ModelConfig::default();
        c.set_path("thermal.boiler_mass_kg", 2.0).unwrap();
        assert_eq!(c.thermal.boiler_mass_kg, 2.0);
        assert_eq!(c.get_path("thermal.boiler_mass_kg").unwrap(), 2.0);
        c.set_path("scale.connected", 0.0).unwrap();
        assert!(!c.scale.connected);
        assert!(c.set_path("thermal.nope", 1.0).is_err());
        assert!(c.numeric_paths().contains(&"puck.grind".to_string()));
        // Round-trips through TOML.
        let s = c.to_toml_string();
        let back = ModelConfig::from_toml_str(&s).unwrap();
        assert_eq!(back.thermal.boiler_mass_kg, 2.0);
    }

    #[test]
    fn typos_in_any_section_are_rejected() {
        // Missing keys still take defaults...
        let c = ModelConfig::from_toml_str("[heater]\npower_w = 1000.0\n").unwrap();
        assert_eq!(c.heater.power_w, 1000.0);
        assert_eq!(c.heater.cutoff_open_c, 145.0);
        // ...but a misspelt one is an error in every section, not a silent default.
        for sec in [
            "meta", "mains", "heater", "thermal", "hydraulics", "pump", "puck", "cup", "scale",
            "thermocouple", "pressure_sensor", "reservoir", "sim",
        ] {
            let e = ModelConfig::from_toml_str(&format!("[{sec}]\nno_such_key = 1.0\n"));
            assert!(e.is_err(), "[{sec}] accepted an unknown key");
        }
        assert!(ModelConfig::default().set_path("heater.cutoff_opn_c", 1.0).is_err());
        assert!(ModelConfig::default().set_path("nosection.x", 1.0).is_err());
    }

    #[test]
    fn shipped_models_load() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../models");
        let mut n = 0;
        for e in std::fs::read_dir(&dir).unwrap().flatten() {
            if e.path().extension().is_some_and(|x| x == "toml") {
                ModelConfig::load(&e.path()).unwrap();
                n += 1;
            }
        }
        assert!(n > 0);
    }
}
