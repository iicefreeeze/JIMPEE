use crate::biquad::{BiquadCoeffs, BiquadParams, FilterType, StereoBiquad};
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
            let filter_type = if i == 0 {
                FilterType::LowShelf
            } else if i == EQ_BAND_COUNT - 1 {
                FilterType::HighShelf
            } else {
                FilterType::Peak
            };
            bands[i] = BiquadParams {
                enabled: true,
                filter_type,
                freq_hz: freq,
                gain_db: 0.0,
                q: 1.0,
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
}

impl ParametricEq10 {
    pub fn new(sample_rate: f32) -> Self {
        let mut eq = Self {
            sample_rate,
            enabled: true,
            filters: [StereoBiquad::default(); EQ_BAND_COUNT],
        };
        eq.update_config(&ParametricEqConfig::default());
        eq
    }

    pub fn update_config(&mut self, cfg: &ParametricEqConfig) {
        self.enabled = cfg.enabled;
        for (filter, &params) in self.filters.iter_mut().zip(cfg.bands.iter()) {
            filter.set_coeffs(BiquadCoeffs::from_params(params, self.sample_rate));
        }
    }

    pub fn reset(&mut self) {
        for filter in &mut self.filters {
            filter.reset();
        }
    }

    #[inline(always)]
    pub fn process_stereo(&mut self, mut l: f32, mut r: f32) -> (f32, f32) {
        if !self.enabled {
            return (l, r);
        }
        for filter in &mut self.filters {
            (l, r) = filter.process_stereo(l, r);
        }
        (l, r)
    }

    #[inline(always)]
    pub fn process_mono(&mut self, mut x: f32) -> f32 {
        if !self.enabled {
            return x;
        }
        for filter in &mut self.filters {
            x = filter.process_mono(x);
        }
        x
    }

    /// Computes combined EQ magnitude curve in dB for UI plotting.
    pub fn response_curve_db(cfg: &ParametricEqConfig, freqs_hz: &[f32], sample_rate: f32) -> Vec<f32> {
        if !cfg.enabled {
            return vec![0.0; freqs_hz.len()];
        }
        let coeffs: [BiquadCoeffs; EQ_BAND_COUNT] =
            std::array::from_fn(|i| BiquadCoeffs::from_params(cfg.bands[i], sample_rate));
        freqs_hz
            .iter()
            .map(|&f| coeffs.iter().map(|c| c.magnitude_db(f, sample_rate)).sum())
            .collect()
    }
}
