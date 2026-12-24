use crate::biquad::{BiquadCoeffs, BiquadParams, FilterType, StereoBiquad};
use serde::{Deserialize, Serialize};

// ============================================================================
// Bass Boost
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BassBoostConfig {
    pub enabled: bool,
    /// 0.0 ..= 12.0 dB
    pub gain_db: f32,
}

impl Default for BassBoostConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            gain_db: 4.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BassBoost {
    sample_rate: f32,
    enabled: bool,
    shelf: StereoBiquad,
}

impl BassBoost {
    pub fn new(sample_rate: f32) -> Self {
        let mut bb = Self {
            sample_rate,
            enabled: false,
            shelf: StereoBiquad::default(),
        };
        bb.update_config(BassBoostConfig::default());
        bb
    }

    pub fn update_config(&mut self, cfg: BassBoostConfig) {
        self.enabled = cfg.enabled;
        self.shelf.set_coeffs(BiquadCoeffs::from_params(
            BiquadParams {
                enabled: cfg.enabled,
                filter_type: FilterType::LowShelf,
                freq_hz: 90.0,
                gain_db: cfg.gain_db.clamp(0.0, 12.0),
                q: 0.8,
            },
            self.sample_rate,
        ));
    }

    #[inline(always)]
    pub fn process_stereo(&mut self, l: f32, r: f32) -> (f32, f32) {
        if !self.enabled {
            return (l, r);
        }
        self.shelf.process_stereo(l, r)
    }
}

// ============================================================================
// Voice Clarity (Presence boost + low-mid mud trim)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceClarityConfig {
    pub enabled: bool,
    /// 0.0 ..= 1.0
    pub amount: f32,
}

impl Default for VoiceClarityConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            amount: 0.4,
        }
    }
}

#[derive(Debug, Clone)]
pub struct VoiceClarity {
    sample_rate: f32,
    enabled: bool,
    mud_cut: StereoBiquad,
    presence: StereoBiquad,
}

impl VoiceClarity {
    pub fn new(sample_rate: f32) -> Self {
        let mut vc = Self {
            sample_rate,
            enabled: false,
            mud_cut: StereoBiquad::default(),
            presence: StereoBiquad::default(),
        };
        vc.update_config(VoiceClarityConfig::default());
        vc
    }

    pub fn update_config(&mut self, cfg: VoiceClarityConfig) {
        self.enabled = cfg.enabled;
        let amt = cfg.amount.clamp(0.0, 1.0);
        self.mud_cut.set_coeffs(BiquadCoeffs::from_params(
            BiquadParams {
                enabled: cfg.enabled,
                filter_type: FilterType::Peak,
                freq_hz: 260.0,
                gain_db: -3.5 * amt,
                q: 1.1,
            },
            self.sample_rate,
        ));
        self.presence.set_coeffs(BiquadCoeffs::from_params(
            BiquadParams {
                enabled: cfg.enabled,
                filter_type: FilterType::Peak,
                freq_hz: 2800.0,
                gain_db: 6.0 * amt,
                q: 0.9,
            },
            self.sample_rate,
        ));
    }

    #[inline(always)]
    pub fn process_stereo(&mut self, l: f32, r: f32) -> (f32, f32) {
        if !self.enabled {
            return (l, r);
        }
        let (l, r) = self.mud_cut.process_stereo(l, r);
        self.presence.process_stereo(l, r)
    }
}

// ============================================================================
// Non-AI Fallback Noise Reduction (Background + Impact)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NoiseReductionConfig {
    pub background_enabled: bool,
    /// 0.0 ..= 1.0
    pub background_amount: f32,
    pub impact_enabled: bool,
    /// 0.0 ..= 1.0
    pub impact_amount: f32,
}

impl Default for NoiseReductionConfig {
    fn default() -> Self {
        Self {
            background_enabled: false,
            background_amount: 0.0,
            impact_enabled: false,
            impact_amount: 0.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct NoiseReduction {
    cfg: NoiseReductionConfig,
    fast_env: f32,
    slow_env: f32,
    noise_floor: f32,
}

impl NoiseReduction {
    pub fn new() -> Self {
        Self {
            cfg: NoiseReductionConfig::default(),
            fast_env: 0.0,
            slow_env: 0.0,
            noise_floor: 0.002,
        }
    }

    pub fn update_config(&mut self, cfg: NoiseReductionConfig) {
        self.cfg = cfg;
    }

    #[inline(always)]
    pub fn process_mono(&mut self, mut x: f32) -> f32 {
        let ax = x.abs();
        self.fast_env = self.fast_env * 0.92 + ax * 0.08;
        self.slow_env = self.slow_env * 0.996 + ax * 0.004;

        // Background downward expander
        if self.cfg.background_enabled && self.cfg.background_amount > 0.001 {
            if self.slow_env < self.noise_floor {
                self.noise_floor = self.noise_floor * 0.99 + self.slow_env * 0.01;
            } else {
                self.noise_floor = self.noise_floor * 0.9999 + self.slow_env * 0.0001;
            }
            let snr = self.fast_env / (self.noise_floor + 1e-5);
            if snr < 3.0 {
                let atten = (snr / 3.0).clamp(0.0, 1.0);
                let amt = self.cfg.background_amount.clamp(0.0, 1.0);
                x *= 1.0 - amt * (1.0 - atten);
            }
        }

        // Impact transient suppressor (keyboard clicks, desk bumps)
        if self.cfg.impact_enabled && self.cfg.impact_amount > 0.001 {
            let crest = self.fast_env / (self.slow_env + 0.005);
            if crest > 3.5 {
                let excess = ((crest - 3.5) / 6.0).clamp(0.0, 1.0);
                let amt = self.cfg.impact_amount.clamp(0.0, 1.0);
                x *= 1.0 - excess * amt * 0.75;
            }
        }

        x
    }
}

impl Default for NoiseReduction {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Spatial Audio (Lightweight Binaural HRTF Virtual Surround)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpatialAudioConfig {
    pub enabled: bool,
    /// 0.0 ..= 1.0 immersion / virtual room & surround width
    pub immersion: f32,
    /// 0.0 ..= 1.0 distance / externalization
    pub distance: f32,
}

impl Default for SpatialAudioConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            immersion: 0.5,
            distance: 0.35,
        }
    }
}

const DELAY_BUF_LEN: usize = 512;

/// Lightweight ITD/ILD + pinna-shelving crossfeed + early reflection virtual surround.
#[derive(Debug, Clone)]
pub struct SpatialAudio {
    sample_rate: f32,
    cfg: SpatialAudioConfig,
    delay_l: [f32; DELAY_BUF_LEN],
    delay_r: [f32; DELAY_BUF_LEN],
    write_idx: usize,
    head_shadow: StereoBiquad,
    pinna_notch: StereoBiquad,
}

impl SpatialAudio {
    pub fn new(sample_rate: f32) -> Self {
        let mut s = Self {
            sample_rate,
            cfg: SpatialAudioConfig::default(),
            delay_l: [0.0; DELAY_BUF_LEN],
            delay_r: [0.0; DELAY_BUF_LEN],
            write_idx: 0,
            head_shadow: StereoBiquad::default(),
            pinna_notch: StereoBiquad::default(),
        };
        s.update_config(SpatialAudioConfig::default());
        s
    }

    pub fn update_config(&mut self, cfg: SpatialAudioConfig) {
        self.cfg = cfg;
        // Head-shadow low-pass for contralateral crossfeed (~1.8 kHz)
        self.head_shadow.set_coeffs(BiquadCoeffs::from_params(
            BiquadParams {
                enabled: true,
                filter_type: FilterType::LowPass,
                freq_hz: 1850.0,
                gain_db: 0.0,
                q: 0.707,
            },
            self.sample_rate,
        ));
        // Subtle pinna externalization cue around 7.5 kHz
        self.pinna_notch.set_coeffs(BiquadCoeffs::from_params(
            BiquadParams {
                enabled: true,
                filter_type: FilterType::Peak,
                freq_hz: 7500.0,
                gain_db: -2.5 * cfg.distance.clamp(0.0, 1.0),
                q: 2.2,
            },
            self.sample_rate,
        ));
    }

    #[inline(always)]
    pub fn process_stereo(&mut self, l: f32, r: f32) -> (f32, f32) {
        if !self.cfg.enabled {
            return (l, r);
        }

        // Write input into short binaural delay line
        self.delay_l[self.write_idx] = l;
        self.delay_r[self.write_idx] = r;

        // Interaural Time Difference (ITD) ~0.42ms (~20 samples @ 48kHz)
        let itd_samples = ((0.00042 * self.sample_rate) as usize).min(DELAY_BUF_LEN - 1);
        let itd_idx = (self.write_idx + DELAY_BUF_LEN - itd_samples) % DELAY_BUF_LEN;

        // Subtle early reflection tap (~6.5ms = 312 samples @ 48kHz) for externalization
        let er_samples = ((0.0065 * self.sample_rate) as usize).min(DELAY_BUF_LEN - 1);
        let er_idx = (self.write_idx + DELAY_BUF_LEN - er_samples) % DELAY_BUF_LEN;

        self.write_idx = (self.write_idx + 1) % DELAY_BUF_LEN;

        let (shadow_l, shadow_r) = self
            .head_shadow
            .process_stereo(self.delay_l[itd_idx], self.delay_r[itd_idx]);

        let width = 1.0 + 0.55 * self.cfg.immersion.clamp(0.0, 1.0);
        let mid = 0.5 * (l + r);
        let side = 0.5 * (l - r) * width;

        let cross_amt = 0.16 * (0.4 + 0.6 * self.cfg.distance.clamp(0.0, 1.0));
        let er_amt = 0.08 * self.cfg.distance.clamp(0.0, 1.0);

        let out_l = (mid + side) + shadow_r * cross_amt + self.delay_r[er_idx] * er_amt;
        let out_r = (mid - side) + shadow_l * cross_amt + self.delay_l[er_idx] * er_amt;

        self.pinna_notch.process_stereo(out_l, out_r)
    }
}
