# Models and calibration

Implementation: [`crates/coffee-physics/src/machine.rs`](../crates/coffee-physics/src/machine.rs). Parameters: `models/*.toml`. The machine steps once per mains cycle, as a positive and a negative half-cycle of 20 substeps each (~0.4 ms at 60 Hz).

## Components and coupling

| Component | Model | Source / status |
|---|---|---|
| Mains | RMS voltage and frequency. Heater power V²/R; pump strokes scale with V and V². | Physics |
| Pump | Ulka E5 average flow vs pressure. One sinusoidal stroke per commanded cycle, in its positive half only (the pump's diode). Wear and air-lock faults; an empty reservoir stops flow. | [Ulka E family datasheet](https://cdn.shopify.com/s/files/1/0632/3673/5225/files/Pump_E_Family_Data_Sheet.pdf): 650 cc/min at 0 bar … 0 at 15 bar |
| Over-pressure valve | Soft-knee relief, `k · w · softplus((P − P_crack)/w)`. | Estimate: fit from a blind-basket log |
| Pressure node | Two regimes that meet at p_sat, so the state moves continuously between them (no hysteresis needed). **Liquid-full**: compliance (ml/bar) plus thermal expansion of trapped water. When net outflow would take it below the water's saturation pressure, the shortfall boils off into a **headspace** (taken out of `water_ml`); with a headspace the pressure *is* p_sat(T_water), the compliance gives back c·Δp_sat, and the pump refills it until it is liquid-full again. Below 100 °C a headspace is a vacuum and pulls water from the tank through the idle pump. Vapour filling (or leaving) the headspace boils (condenses) ρ_v·ΔV·h_fg out of (into) the water. | Steam tables (Antoine; ideal-gas ρ_v within 4%), spot-checked in tests. Mass and energy conservation are unit-tested over a steaming session and a flush. |
| Thermal | Boiler body (with element) ↔ water ↔ portafilter, all losing heat to ambient. Cold inflow mixes into the water. Brew water exchanges heat with the portafilter on the way out (ε-NTU). Steam leaving removes latent heat. Exposed element (low water) cuts body-to-water heat transfer. | **Estimates**: boiler mass, heat transfer and losses need fitting. Public figures for the E24 brass boiler: 1349.8 g, 3.68 oz ≈ 109 ml (Whole Latte Love E24 review; the older aluminium boiler: 506.8 g). Defaults stay 1.3 kg / 136 ml because the engine's brew tuning is locked to them; fit both and re-tune together. |
| Puck | Headspace fill, then a wetting front (resistance grows with wetted depth, no drips), then Darcy flow. Resistance rises with pressure (compaction), swells early and erodes with throughput. Channelling multiplier. | Shape from Darcy/poroelastic literature ([Barista Hustle](https://www.baristahustle.com/?p=74659), [arXiv 2512.21528](https://arxiv.org/pdf/2512.21528)); numbers are estimates |
| Steam wand | Pickup at the top of the boiler: liquid (`wand_liquid_r`) while full, vapour once a headspace forms, blended over `wand_pickup_ml`. Vapour as a choked orifice, ṁ = k·p_abs (`wand_steam_g_s_per_bar_abs`, 0.14 → ~0.5 g/s ≈ 1.1 kW at 2.6 bar), rolling off below the critical ratio. Liquid leaving to air above 100 °C flashes a fraction x = c_p(T−100)/h_fg to vapour, and the two-phase mixture chokes the outlet (mass flow ÷ √(1 + x·v_fg/v_l)). | Napier's rule with a ~1.2 mm tip, Cd ~0.7; fit from a weighed 30 s steam test |
| Cup / scale | Drip lag, dissolved solids, Bluetooth scale latency, quantisation and noise, plus extra noise while the pump strokes (`scale.vibration_noise_g`, 0.15 g est). | Estimates |
| Sensors | Thermocouple (K, M4 screw-in, MCP3421 + TMP117 cold junction): probe lag (`thermocouple.tau_s`, 6 s est: 5–10 s is typical for a sheathed M4 probe; 10 s moves the 02/03 post-shot peaks ~0.005 °C past their limits), input gain, offset, noise. Faults: `probe.fault = ok, open, reversed, short, detached, stuck, adc_dead, cj_dead, partial` (`partial`: poor contact, `probe.partial_offset` / `probe.partial_tau`, default −7 °C / 30 s), plus EMI bursts. Pressure: transducer lag, noise and zero drift, the ×2/3 divider, cycle-averaged mV. Faults: disconnected, stuck. | Datasheets |
| Protection | The stock steam thermostat stays in series (HARDWARE.md rule 2): 145 °C open, 130 °C re-close (est), shifted by `heater.cutoff_tolerance_c` (sweep ±5 °C). One-shot 184 °C fuse. Signal `thermostat.open`. | 145 °C: stock part (BUY.md); differential est |
| Actuator faults | `heater_triac.fault` (stuck_on / stuck_off = SSR shorted / open), `heater.element = open`, `pump_triac.fault`, `pump.fault = airlock`, `valve.fault = stuck_closed / stuck_open` (`valve.open` is the command, `valve.flowing` the real position; `heater.commanded` vs `heater.on` likewise). | |

The model is deliberately simple where we lack data. **Full mixing** of cold inflow into the boiler water is pessimistic: real boilers stratify somewhat. That's the first thing to check against a real thermometer in the cup.

## Calibration workflow

`fit` and `replay` decode the logged millivolts with the *base* model's sensor curves, applied to the log and the simulation alike. So fitting `thermistor.*` or `pressure_sensor.*` moves only the simulated side.

Record logs with `coffee-emu capture --port /dev/ttyACM0 --out x.clog` from the firmware, or `coffee-engine --log x.clog` on the PC.

1. **Heat-up log**, cold start with the machine idle. Fit `thermal.boiler_mass_kg,thermal.loss_boiler_w_k,thermal.h_boiler_water_w_k,thermistor.tau_s` (add `thermistor.beta` if the part strays from its datasheet).
2. **Blind basket**, pump at full power. Fit `hydraulics.opv_crack_bar,hydraulics.opv_k_ml_s_per_bar,hydraulics.compliance_ml_per_bar,pump.wear`.
3. **Shots with a scale.** Fit `puck.r_per_g,puck.compression_per_bar,puck.erosion_per_ml,cup.drip_tau_s` with `--w-weight 1`.
4. **Water in the cup** (thermometer, or a Scace device if you can borrow one). Compare against `brew.water_temp` and adjust `thermal.screen_ua_w_k` and the mixing assumptions.

Example:

```sh
coffee-emu fit --log logs/heatup.clog --model models/gaggia_classic_pro_e24_120v.toml \
  --params thermal.boiler_mass_kg,thermal.loss_boiler_w_k,thermal.h_boiler_water_w_k --w-pressure 0 --out models/my_e24.toml
coffee-emu replay --log logs/heatup.clog --model models/my_e24.toml  # sim vs real export
```

After fitting, copy the fitted heat-transfer value into the engine's `brew_boost_h_w_k` so the body boost matches your machine, then re-run `coffee-emu test`.
