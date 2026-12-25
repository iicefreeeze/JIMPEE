use crate::biquad::{
    sanitize_sample_rate, BiquadCoeffsF64, BiquadParams, FilterType, StereoBiquad,
};
use serde::{Deserialize, Serialize};

pub const EQ_BAND_COUNT: usize = 10;

pub const DEFAULT_BAND_FREQS: [f32; EQ_BAND_COUNT] = [
    32.0, 64.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ParametricEqConfig {
    pub enabled: bool,
    pub bands: [BiquadParams; EQ_BAND_COUNT],
}

impl Default for ParametricEqConfig {
    fn default() -> Self {
        let mut bands = [BiquadParams::default(); EQ_BAND_COUNT];
        for (i, &freq) in DEFAULT_BAND_FREQS.iter().enumerate() {
            let (filter_type, q) = if i == 0 {
                (FilterType::LowShelf, 0.707)
            } else if i == EQ_BAND_COUNT - 1 {
                (FilterType::HighShelf, 0.707)
            } else {
                (FilterType::Peak, 1.0)
            };
            bands[i] = BiquadParams {
                enabled: true,
                filter_type,
                freq_hz: freq,
                gain_db: 0.0,
                q,
            };
        }
        Self {
            enabled: true,
            bands,
        }
    }
}

/// Real-time 10-band Parametric Equalizer (allocation-free in process loop).
#[derive(Debug, Clone)]
pub struct ParametricEq10 {
    sample_rate: f32,
    enabled: bool,
    filters: [StereoBiquad; EQ_BAND_COUNT],
    last_bands: [BiquadParams; EQ_BAND_COUNT],
    has_cfg: bool,
    active_mask: u16,
}

impl ParametricEq10 {
    pub fn new(sample_rate: f32) -> Self {
        let sr = sanitize_sample_rate(sample_rate);
        let default_cfg = ParametricEqConfig::default();
        let mut eq = Self {
            sample_rate: sr,
            enabled: default_cfg.enabled,
            filters: [StereoBiquad::default(); EQ_BAND_COUNT],
            last_bands: default_cfg.bands,
            has_cfg: false,
            active_mask: 0,
        };
        eq.update_config(&default_cfg);
        eq
    }

    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        let sr = sanitize_sample_rate(sample_rate);
        if (sr - self.sample_rate).abs() < 1e-3 && self.has_cfg {
            return;
        }
        self.sample_rate = sr;
        let mut mask = 0u16;
        for (i, (filter, &params)) in self
            .filters
            .iter_mut()
            .zip(self.last_bands.iter())
            .enumerate()
        {
            filter.set_from_params(params, self.sample_rate, 0);
            if !filter.is_bypass() {
                mask |= 1 << i;
            }
        }
        self.active_mask = mask;
    }

    pub fn update_config(&mut self, cfg: &ParametricEqConfig) {
        let was_enabled = self.enabled;
        if !was_enabled && cfg.enabled {
            self.reset();
        }
        self.enabled = cfg.enabled;

        let smooth_samples = if self.has_cfg && was_enabled && cfg.enabled {
            (0.002 * self.sample_rate).round().clamp(16.0, 256.0) as u32
        } else {
            0
        };

        let mut mask = self.active_mask;
        for (i, (filter, &params)) in self.filters.iter_mut().zip(cfg.bands.iter()).enumerate() {
            if !self.has_cfg || self.last_bands[i] != params {
                self.last_bands[i] = params;
                filter.set_from_params(params, self.sample_rate, smooth_samples);
            }
            if !filter.is_bypass() {
                mask |= 1 << i;
            } else {
                mask &= !(1 << i);
            }
        }
        self.active_mask = mask;
        self.has_cfg = true;
    }

    pub fn reset(&mut self) {
        for filter in &mut self.filters {
            filter.reset();
        }
        let mut mask = 0u16;
        for (i, filter) in self.filters.iter().enumerate() {
            if !filter.is_bypass() {
                mask |= 1 << i;
            }
        }
        self.active_mask = mask;
    }

    #[inline(always)]
    pub fn process_stereo(&mut self, mut l: f32, mut r: f32) -> (f32, f32) {
        if !l.is_finite() {
            l = 0.0;
        }
        if !r.is_finite() {
            r = 0.0;
        }
        if !self.enabled || self.active_mask == 0 {
            return (l, r);
        }
        let mut mask = self.active_mask;
        for (i, filter) in self.filters.iter_mut().enumerate() {
            let bit = 1u16 << i;
            if (mask & bit) != 0 {
                (l, r) = filter.process_stereo(l, r);
                if filter.is_bypass() {
                    mask &= !bit;
                }
            }
        }
        self.active_mask = mask;
        (l, r)
    }

    #[inline(always)]
    pub fn process_mono(&mut self, mut x: f32) -> f32 {
        if !x.is_finite() {
            x = 0.0;
        }
        if !self.enabled || self.active_mask == 0 {
            return x;
        }
        let mut mask = self.active_mask;
        for (i, filter) in self.filters.iter_mut().enumerate() {
            let bit = 1u16 << i;
            if (mask & bit) != 0 {
                x = filter.process_mono(x);
                if filter.is_bypass() {
                    mask &= !bit;
                }
            }
        }
        self.active_mask = mask;
        x
    }

    /// Computes combined EQ magnitude curve in dB for UI plotting.
    pub fn response_curve_db(
        cfg: &ParametricEqConfig,
        freqs_hz: &[f32],
        sample_rate: f32,
    ) -> Vec<f32> {
        if !cfg.enabled {
            return vec![0.0; freqs_hz.len()];
        }
        let sr = sanitize_sample_rate(sample_rate);
        let coeffs: [BiquadCoeffsF64; EQ_BAND_COUNT] =
            std::array::from_fn(|i| BiquadCoeffsF64::from_params(cfg.bands[i], sr));
        freqs_hz
            .iter()
            .map(|&f| coeffs.iter().map(|c| c.magnitude_db(f, sr)).sum::<f64>() as f32)
            .collect()
    }
}
