use serde::{Deserialize, Serialize};
use std::f64::consts::PI as PI_F64;

pub const DEFAULT_SAMPLE_RATE: f32 = 48_000.0;

#[inline(always)]
pub(crate) fn sanitize_sample_rate(sample_rate: f32) -> f32 {
    if sample_rate.is_finite() && sample_rate > 0.0 {
        sample_rate.clamp(8_000.0, 384_000.0)
    } else {
        DEFAULT_SAMPLE_RATE
    }
}

#[inline(always)]
pub(crate) fn sanitize_finite(val: f32, default: f32) -> f32 {
    if val.is_finite() {
        val
    } else {
        default
    }
}

#[inline(always)]
pub(crate) fn flush_denormal(val: f32) -> f32 {
    if !val.is_finite() || val.abs() < 1e-20 {
        0.0
    } else {
        val
    }
}

#[inline(always)]
pub(crate) fn flush_denormal_f64(val: f64) -> f64 {
    if !val.is_finite() || val.abs() < 1e-20 {
        0.0
    } else {
        val
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterType {
    Peak,
    LowShelf,
    HighShelf,
    LowPass,
    HighPass,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BiquadParams {
    pub enabled: bool,
    pub filter_type: FilterType,
    pub freq_hz: f32,
    pub gain_db: f32,
    pub q: f32,
}

impl Default for BiquadParams {
    fn default() -> Self {
        Self {
            enabled: true,
            filter_type: FilterType::Peak,
            freq_hz: 1000.0,
            gain_db: 0.0,
            q: 1.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BiquadCoeffs {
    pub b0: f32,
    pub b1: f32,
    pub b2: f32,
    pub a1: f32,
    pub a2: f32,
}

impl Default for BiquadCoeffs {
    fn default() -> Self {
        Self::bypass()
    }
}

/// High-precision f64 internal biquad coefficients to prevent low-frequency
/// cancellation and pole drift at high sample rates (96/192 kHz).
#[derive(Debug, Clone, Copy)]
pub(crate) struct BiquadCoeffsF64 {
    pub b0: f64,
    pub b1: f64,
    pub b2: f64,
    pub a1: f64,
    pub a2: f64,
}

impl Default for BiquadCoeffsF64 {
    fn default() -> Self {
        Self::bypass()
    }
}

impl BiquadCoeffsF64 {
    #[inline(always)]
    pub const fn bypass() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
        }
    }

    #[inline(always)]
    pub fn is_bypass(self) -> bool {
        (self.b0 - 1.0).abs() < 1e-9
            && self.b1.abs() < 1e-9
            && self.b2.abs() < 1e-9
            && self.a1.abs() < 1e-9
            && self.a2.abs() < 1e-9
    }

    #[inline(always)]
    fn is_stable_and_finite(b0: f64, b1: f64, b2: f64, a1: f64, a2: f64) -> bool {
        b0.is_finite()
            && b1.is_finite()
            && b2.is_finite()
            && a1.is_finite()
            && a2.is_finite()
            && a2 < 1.0
            && (1.0 + a1 + a2) > 0.0
            && (1.0 - a1 + a2) > 0.0
    }

    pub fn from_f32(c: BiquadCoeffs) -> Self {
        let (b0, b1, b2, a1, a2) = (
            c.b0 as f64,
            c.b1 as f64,
            c.b2 as f64,
            c.a1 as f64,
            c.a2 as f64,
        );
        if Self::is_stable_and_finite(b0, b1, b2, a1, a2) {
            Self { b0, b1, b2, a1, a2 }
        } else {
            Self::bypass()
        }
    }

    pub fn to_f32(self) -> BiquadCoeffs {
        let b0 = self.b0 as f32;
        let b1 = self.b1 as f32;
        let b2 = self.b2 as f32;
        let mut a1 = self.a1 as f32;
        let mut a2 = self.a2 as f32;

        if !b0.is_finite()
            || !b1.is_finite()
            || !b2.is_finite()
            || !a1.is_finite()
            || !a2.is_finite()
        {
            return BiquadCoeffs::bypass();
        }

        // Guard against f32 rounding nudging poles onto the unit circle at extreme low freq / high SR,
        // and pick the closest adjacent f32 value of `a2` to preserve (1 + a1 + a2) DC gain accuracy.
        let exact_dc_den = 1.0 + self.a1 + self.a2;
        let candidates = [a2, a2.next_down(), a2.next_up()];
        let mut best_a2 = a2;
        let mut best_err = f64::INFINITY;
        for cand in candidates {
            if cand.is_finite()
                && cand < 1.0
                && (1.0 + a1 as f64 + cand as f64) > 0.0
                && (1.0 - a1 as f64 + cand as f64) > 0.0
            {
                let err = ((1.0 + a1 as f64 + cand as f64) - exact_dc_den).abs();
                if err < best_err {
                    best_err = err;
                    best_a2 = cand;
                }
            }
        }
        a2 = best_a2;

        if a2 >= 1.0 {
            a2 = 1.0 - 1e-6;
        }
        if 1.0 + a1 + a2 <= 0.0 {
            a1 = -(1.0 + a2) + 1e-6;
        }
        if 1.0 - a1 + a2 <= 0.0 {
            a1 = (1.0 + a2) - 1e-6;
        }

        BiquadCoeffs { b0, b1, b2, a1, a2 }
    }

    pub fn from_params(params: BiquadParams, sample_rate: f32) -> Self {
        if !params.enabled {
            return Self::bypass();
        }
        let sr = sanitize_sample_rate(sample_rate) as f64;
        let nyquist = (sr * 0.49).max(16.0);
        let freq = (sanitize_finite(params.freq_hz, 1000.0) as f64).clamp(16.0, nyquist);
        let q = (sanitize_finite(params.q, 1.0) as f64).clamp(0.1, 18.0);
        let gain_db = (sanitize_finite(params.gain_db, 0.0) as f64).clamp(-24.0, 24.0);

        if matches!(
            params.filter_type,
            FilterType::Peak | FilterType::LowShelf | FilterType::HighShelf
        ) && gain_db.abs() < 1e-4
        {
            return Self::bypass();
        }

        let half_w0 = PI_F64 * freq / sr;
        let w0 = 2.0 * half_w0;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        // Exact identities avoiding catastrophic cancellation in (1 - cos(w0)) at low freq / high SR
        let sin_half = half_w0.sin();
        let cos_half = half_w0.cos();
        let one_minus_cos = 2.0 * sin_half * sin_half;
        let one_plus_cos = 2.0 * cos_half * cos_half;

        let alpha = sin_w0 / (2.0 * q);
        let a_lin = 10.0_f64.powf(gain_db / 40.0);

        let (b0, b1, b2, a0, a1, a2) = match params.filter_type {
            FilterType::Peak => (
                1.0 + alpha * a_lin,
                -2.0 * cos_w0,
                1.0 - alpha * a_lin,
                1.0 + alpha / a_lin,
                -2.0 * cos_w0,
                1.0 - alpha / a_lin,
            ),
            FilterType::LowShelf => {
                let two_sqrt_a_alpha = 2.0 * a_lin.sqrt() * alpha;
                (
                    a_lin * ((a_lin + 1.0) - (a_lin - 1.0) * cos_w0 + two_sqrt_a_alpha),
                    2.0 * a_lin * ((a_lin - 1.0) - (a_lin + 1.0) * cos_w0),
                    a_lin * ((a_lin + 1.0) - (a_lin - 1.0) * cos_w0 - two_sqrt_a_alpha),
                    (a_lin + 1.0) + (a_lin - 1.0) * cos_w0 + two_sqrt_a_alpha,
                    -2.0 * ((a_lin - 1.0) + (a_lin + 1.0) * cos_w0),
                    (a_lin + 1.0) + (a_lin - 1.0) * cos_w0 - two_sqrt_a_alpha,
                )
            }
            FilterType::HighShelf => {
                let two_sqrt_a_alpha = 2.0 * a_lin.sqrt() * alpha;
                (
                    a_lin * ((a_lin + 1.0) + (a_lin - 1.0) * cos_w0 + two_sqrt_a_alpha),
                    -2.0 * a_lin * ((a_lin - 1.0) + (a_lin + 1.0) * cos_w0),
                    a_lin * ((a_lin + 1.0) + (a_lin - 1.0) * cos_w0 - two_sqrt_a_alpha),
                    (a_lin + 1.0) - (a_lin - 1.0) * cos_w0 + two_sqrt_a_alpha,
                    2.0 * ((a_lin - 1.0) - (a_lin + 1.0) * cos_w0),
                    (a_lin + 1.0) - (a_lin - 1.0) * cos_w0 - two_sqrt_a_alpha,
                )
            }
            FilterType::LowPass => (
                one_minus_cos * 0.5,
                one_minus_cos,
                one_minus_cos * 0.5,
                1.0 + alpha,
                -2.0 * cos_w0,
                1.0 - alpha,
            ),
            FilterType::HighPass => (
                one_plus_cos * 0.5,
                -one_plus_cos,
                one_plus_cos * 0.5,
                1.0 + alpha,
                -2.0 * cos_w0,
                1.0 - alpha,
            ),
        };

        if !a0.is_finite() || a0.abs() < 1e-12 {
            return Self::bypass();
        }
        let inv_a0 = 1.0 / a0;
        let (nb0, nb1, nb2, na1, na2) = (
            b0 * inv_a0,
            b1 * inv_a0,
            b2 * inv_a0,
            a1 * inv_a0,
            a2 * inv_a0,
        );
        if Self::is_stable_and_finite(nb0, nb1, nb2, na1, na2) {
            Self {
                b0: nb0,
                b1: nb1,
                b2: nb2,
                a1: na1,
                a2: na2,
            }
        } else {
            Self::bypass()
        }
    }

    /// Constant 0 dB peak gain RBJ Band-Pass filter:
    /// H(e^{j*w0}) == +1.0 (0° phase shift), guaranteeing |1 - (1 - g) * H(e^{j*w})| <= 1 for all w.
    pub fn band_pass_constant_peak(freq_hz: f32, q: f32, sample_rate: f32) -> Self {
        let sr = sanitize_sample_rate(sample_rate) as f64;
        let nyquist = (sr * 0.49).max(16.0);
        let freq = (sanitize_finite(freq_hz, 6200.0) as f64).clamp(16.0, nyquist);
        let q = (sanitize_finite(q, 1.2) as f64).clamp(0.1, 18.0);

        let w0 = 2.0 * PI_F64 * freq / sr;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * q);
        let a0 = 1.0 + alpha;
        if !a0.is_finite() || a0.abs() < 1e-12 {
            return Self::bypass();
        }
        let inv_a0 = 1.0 / a0;
        let (nb0, nb1, nb2, na1, na2) = (
            alpha * inv_a0,
            0.0,
            -alpha * inv_a0,
            -2.0 * cos_w0 * inv_a0,
            (1.0 - alpha) * inv_a0,
        );
        if Self::is_stable_and_finite(nb0, nb1, nb2, na1, na2) {
            Self {
                b0: nb0,
                b1: nb1,
                b2: nb2,
                a1: na1,
                a2: na2,
            }
        } else {
            Self::bypass()
        }
    }

    pub fn magnitude_db(self, freq_hz: f32, sample_rate: f32) -> f64 {
        let sr = sanitize_sample_rate(sample_rate) as f64;
        let freq = (sanitize_finite(freq_hz, 1000.0) as f64).clamp(0.0, sr * 0.5);
        let w = 2.0 * PI_F64 * freq / sr;
        let cos_w = w.cos();
        let cos_2w = (2.0 * w).cos();
        let sin_w = w.sin();
        let sin_2w = (2.0 * w).sin();

        let num_re = self.b0 + self.b1 * cos_w + self.b2 * cos_2w;
        let num_im = -(self.b1 * sin_w + self.b2 * sin_2w);
        let den_re = 1.0 + self.a1 * cos_w + self.a2 * cos_2w;
        let den_im = -(self.a1 * sin_w + self.a2 * sin_2w);

        let num_mag_sq = num_re * num_re + num_im * num_im;
        let den_mag_sq = (den_re * den_re + den_im * den_im).max(1e-24);

        10.0 * (num_mag_sq / den_mag_sq).max(1e-12).log10()
    }
}

impl BiquadCoeffs {
    pub const fn bypass() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
        }
    }

    pub fn is_bypass(&self) -> bool {
        (self.b0 - 1.0).abs() < 1e-7
            && self.b1.abs() < 1e-7
            && self.b2.abs() < 1e-7
            && self.a1.abs() < 1e-7
            && self.a2.abs() < 1e-7
    }

    /// Computes normalized biquad coefficients using RBJ Audio EQ Cookbook formulas in f64.
    pub fn from_params(params: BiquadParams, sample_rate: f32) -> Self {
        BiquadCoeffsF64::from_params(params, sample_rate).to_f32()
    }

    /// Computes constant-0dB-peak RBJ Band-Pass coefficients (0° phase at `freq_hz`).
    pub fn band_pass_constant_peak(freq_hz: f32, q: f32, sample_rate: f32) -> Self {
        BiquadCoeffsF64::band_pass_constant_peak(freq_hz, q, sample_rate).to_f32()
    }

    /// Evaluates the exact magnitude response in dB at `freq_hz`.
    pub fn magnitude_db(&self, freq_hz: f32, sample_rate: f32) -> f32 {
        BiquadCoeffsF64::from_f32(*self).magnitude_db(freq_hz, sample_rate) as f32
    }
}

/// Stereo Direct Form II Transposed Biquad Filter (f64 internal state & optional convex smoothing).
#[derive(Debug, Clone, Copy, Default)]
pub struct StereoBiquad {
    coeffs: BiquadCoeffs,
    cur: BiquadCoeffsF64,
    target: BiquadCoeffsF64,
    step: BiquadCoeffsF64,
    ramp_remaining: u32,
    z1_l: f64,
    z2_l: f64,
    z1_r: f64,
    z2_r: f64,
}

impl StereoBiquad {
    pub fn new(coeffs: BiquadCoeffs) -> Self {
        let f64_c = BiquadCoeffsF64::from_f32(coeffs);
        Self {
            coeffs: f64_c.to_f32(),
            cur: f64_c,
            target: f64_c,
            step: BiquadCoeffsF64 {
                b0: 0.0,
                b1: 0.0,
                b2: 0.0,
                a1: 0.0,
                a2: 0.0,
            },
            ramp_remaining: 0,
            z1_l: 0.0,
            z2_l: 0.0,
            z1_r: 0.0,
            z2_r: 0.0,
        }
    }

    pub fn set_coeffs(&mut self, coeffs: BiquadCoeffs) {
        let f64_c = BiquadCoeffsF64::from_f32(coeffs);
        self.set_coeffs_f64_internal(f64_c, 0);
    }

    pub fn set_coeffs_smooth(&mut self, coeffs: BiquadCoeffs, ramp_samples: u32) {
        let f64_c = BiquadCoeffsF64::from_f32(coeffs);
        self.set_coeffs_f64_internal(f64_c, ramp_samples);
    }

    pub(crate) fn set_from_params(
        &mut self,
        params: BiquadParams,
        sample_rate: f32,
        ramp_samples: u32,
    ) {
        let f64_c = BiquadCoeffsF64::from_params(params, sample_rate);
        self.set_coeffs_f64_internal(f64_c, ramp_samples);
    }

    pub(crate) fn set_band_pass_constant_peak(
        &mut self,
        freq_hz: f32,
        q: f32,
        sample_rate: f32,
        ramp_samples: u32,
    ) {
        let f64_c = BiquadCoeffsF64::band_pass_constant_peak(freq_hz, q, sample_rate);
        self.set_coeffs_f64_internal(f64_c, ramp_samples);
    }

    fn set_coeffs_f64_internal(&mut self, next: BiquadCoeffsF64, ramp_samples: u32) {
        self.coeffs = next.to_f32();
        self.target = next;
        if ramp_samples == 0 {
            self.cur = next;
            self.ramp_remaining = 0;
        } else {
            // Convex linear interpolation inside the Jury stability triangle is strictly stable.
            let inv = 1.0 / ramp_samples as f64;
            self.step = BiquadCoeffsF64 {
                b0: (next.b0 - self.cur.b0) * inv,
                b1: (next.b1 - self.cur.b1) * inv,
                b2: (next.b2 - self.cur.b2) * inv,
                a1: (next.a1 - self.cur.a1) * inv,
                a2: (next.a2 - self.cur.a2) * inv,
            };
            self.ramp_remaining = ramp_samples;
        }
    }

    pub fn coeffs(&self) -> BiquadCoeffs {
        self.coeffs
    }

    #[inline(always)]
    pub fn is_bypass(&self) -> bool {
        self.ramp_remaining == 0 && self.cur.is_bypass()
    }

    pub fn reset(&mut self) {
        self.z1_l = 0.0;
        self.z2_l = 0.0;
        self.z1_r = 0.0;
        self.z2_r = 0.0;
        self.cur = self.target;
        self.ramp_remaining = 0;
    }

    #[inline(always)]
    fn step_ramp(&mut self) {
        if self.ramp_remaining > 0 {
            self.ramp_remaining -= 1;
            if self.ramp_remaining == 0 {
                self.cur = self.target;
            } else {
                self.cur.b0 += self.step.b0;
                self.cur.b1 += self.step.b1;
                self.cur.b2 += self.step.b2;
                self.cur.a1 += self.step.a1;
                self.cur.a2 += self.step.a2;
            }
        }
    }

    #[inline(always)]
    pub fn process_mono(&mut self, x: f32) -> f32 {
        self.step_ramp();
        let x = if x.is_finite() { x as f64 } else { 0.0 };
        let c = self.cur;
        let y = c.b0 * x + self.z1_l;
        if !y.is_finite() {
            self.z1_l = 0.0;
            self.z2_l = 0.0;
            return 0.0;
        }
        self.z1_l = flush_denormal_f64(c.b1 * x - c.a1 * y + self.z2_l);
        self.z2_l = flush_denormal_f64(c.b2 * x - c.a2 * y);
        y as f32
    }

    #[inline(always)]
    pub fn process_stereo(&mut self, l: f32, r: f32) -> (f32, f32) {
        self.step_ramp();
        let l = if l.is_finite() { l as f64 } else { 0.0 };
        let r = if r.is_finite() { r as f64 } else { 0.0 };
        let c = self.cur;

        let yl = c.b0 * l + self.z1_l;
        let out_l = if yl.is_finite() {
            self.z1_l = flush_denormal_f64(c.b1 * l - c.a1 * yl + self.z2_l);
            self.z2_l = flush_denormal_f64(c.b2 * l - c.a2 * yl);
            yl as f32
        } else {
            self.z1_l = 0.0;
            self.z2_l = 0.0;
            0.0
        };

        let yr = c.b0 * r + self.z1_r;
        let out_r = if yr.is_finite() {
            self.z1_r = flush_denormal_f64(c.b1 * r - c.a1 * yr + self.z2_r);
            self.z2_r = flush_denormal_f64(c.b2 * r - c.a2 * yr);
            yr as f32
        } else {
            self.z1_r = 0.0;
            self.z2_r = 0.0;
            0.0
        };

        (out_l, out_r)
    }
}
