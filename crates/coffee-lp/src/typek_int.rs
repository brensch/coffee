//! Integer-only type K maths for the LP core (no FPU, no soft-float code in its 16 KB).
//!
//! The supervisor never needs degrees: it compares EMFs. The hot junction's EMF against 0 °C is
//! the measured EMF plus the cold junction's own EMF, `E(cj)`, and a temperature ceiling becomes an
//! EMF ceiling (`E` is monotonic). `E(cj)` near room temperature is a quadratic fit to NIST ITS-90,
//! checked against the reference function in the tests (within 10 uV, about 0.25 °C, over -10..85 °C).

/// `E(t)` in microvolts for a cold junction at `cc` centi-degrees C, valid -10..85 °C (clamped).
/// Fit: E = 39.4309511 t + 0.0257845 t² - 0.000103144 t³ (uV, t in °C), computed in
/// nano-microvolts from centi-degrees with i64 (every term < 1e17).
pub const fn cold_junction_uv(cc: i32) -> i32 {
    let c = if cc < -1_000 { -1_000 } else if cc > 8_500 { 8_500 } else { cc } as i64;
    // 1e9 x (0.394309511 c + 2.57845e-6 c² - 1.03144e-10 c³), c in centi-°C
    let n = 394_309_511 * c + 257_845 * c * c / 100 - 103_144 * c * c * c / 1_000_000;
    // round half away from zero
    ((n + if n >= 0 { 500_000_000 } else { -500_000_000 }) / 1_000_000_000) as i32
}

/// The hot junction's EMF against 0 °C: what the ceiling is compared with.
pub const fn hot_junction_uv(measured_uv: i32, cj_cc: i32) -> i32 {
    measured_uv.saturating_add(cold_junction_uv(cj_cc))
}

/// `E(160 °C)` from NIST ITS-90 (6.540 mV): the hard ceiling no HP-side setting can raise.
/// 160 °C is above any steam setpoint and the stock steam thermostat (~145 °C) but well below
/// where the boiler, its seals or the probe are at risk.
pub const HARD_CEILING_UV: i32 = 6_540;

#[cfg(test)]
mod tests {
    use super::*;
    use coffee_io::typek;

    #[test]
    fn cold_junction_fit_matches_nist() {
        let mut cc = -1000;
        while cc <= 8500 {
            let nist_uv = typek::emf_mv(cc as f64 / 100.0) * 1000.0;
            let err = cold_junction_uv(cc) as f64 - nist_uv;
            assert!(err.abs() < 1.0, "at {} C: fit {} uV, NIST {nist_uv:.1} uV", cc / 100, cold_junction_uv(cc));
            cc += 50;
        }
    }

    #[test]
    fn hard_ceiling_is_160c() {
        let nist = typek::emf_mv(160.0) * 1000.0;
        assert!((HARD_CEILING_UV as f64 - nist).abs() < 1.0, "NIST E(160) = {nist}");
    }

    #[test]
    fn hot_junction_saturates() {
        assert_eq!(hot_junction_uv(i32::MAX, 2500), i32::MAX);
    }
}
