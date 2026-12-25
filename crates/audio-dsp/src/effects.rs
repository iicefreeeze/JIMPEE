use crate::biquad::{
    flush_denormal, sanitize_finite, sanitize_sample_rate, BiquadParams, FilterType, StereoBiquad,
    DEFAULT_SAMPLE_RATE,
};
use crate::dynamics::time_ms_to_coeff;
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
    cfg: BassBoostConfig,
    initialized: bool,
    shelf: StereoBiquad,
}

impl BassBoost {
    pub fn new(sample_rate: f32) -> Self {
        let sr = sanitize_sample_rate(sample_rate);
        let mut bb = Self {
            sample_rate: sr,
            cfg: BassBoostConfig::default(),
            initialized: false,
            shelf: StereoBiquad::default(),
        };
        bb.recompute(false);
        bb.initialized = true;
        bb
    }

    fn recompute(&mut self, smooth: bool) {
        let gain_db = sanitize_finite(self.cfg.gain_db, 4.0).clamp(0.0, 12.0);
        let ramp = if smooth {
            (0.002 * self.sample_rate).round().clamp(16.0, 256.0) as u32
        } else {
            0
        };
        self.shelf.set_from_params(
            BiquadParams {
                enabled: self.cfg.enabled,
                filter_type: FilterType::LowShelf,
                freq_hz: 90.0,
                gain_db,
                q: 0.707,
            },
            self.sample_rate,
            ramp,
        );
    }

    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        let sr = sanitize_sample_rate(sample_rate);
        if (sr - self.sample_rate).abs() < 1e-3 && self.initialized {
            return;
        }
        self.sample_rate = sr;
        self.recompute(false);
        self.initialized = true;
    }

    pub fn reset(&mut self) {
        self.shelf.reset();
    }

    pub fn update_config(&mut self, cfg: BassBoostConfig) {
        if self.initialized && self.cfg == cfg {
            return;
        }
        let was_enabled = self.cfg.enabled;
        let re_enabled = !was_enabled && cfg.enabled;
        self.cfg = cfg;
        self.recompute(self.initialized && was_enabled && cfg.enabled);
        self.initialized = true;
        if re_enabled {
            self.reset();
        }
    }

    #[inline(always)]
    pub fn process_stereo(&mut self, l: f32, r: f32) -> (f32, f32) {
        let l = if l.is_finite() { l } else { 0.0 };
        let r = if r.is_finite() { r } else { 0.0 };
        if !self.cfg.enabled {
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
    cfg: VoiceClarityConfig,
    initialized: bool,
    mud_cut: StereoBiquad,
    presence: StereoBiquad,
}

impl VoiceClarity {
    pub fn new(sample_rate: f32) -> Self {
        let sr = sanitize_sample_rate(sample_rate);
        let mut vc = Self {
            sample_rate: sr,
            cfg: VoiceClarityConfig::default(),
            initialized: false,
            mud_cut: StereoBiquad::default(),
            presence: StereoBiquad::default(),
        };
        vc.recompute(false);
        vc.initialized = true;
        vc
    }

    fn recompute(&mut self, smooth: bool) {
        let amt = sanitize_finite(self.cfg.amount, 0.4).clamp(0.0, 1.0);
        let ramp = if smooth {
            (0.002 * self.sample_rate).round().clamp(16.0, 256.0) as u32
        } else {
            0
        };
        self.mud_cut.set_from_params(
            BiquadParams {
                enabled: self.cfg.enabled,
                filter_type: FilterType::Peak,
                freq_hz: 260.0,
                gain_db: -3.5 * amt,
                q: 1.1,
            },
            self.sample_rate,
            ramp,
        );
        self.presence.set_from_params(
            BiquadParams {
                enabled: self.cfg.enabled,
                filter_type: FilterType::Peak,
                freq_hz: 2800.0,
                gain_db: 6.0 * amt,
                q: 0.9,
            },
            self.sample_rate,
            ramp,
        );
    }

    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        let sr = sanitize_sample_rate(sample_rate);
        if (sr - self.sample_rate).abs() < 1e-3 && self.initialized {
            return;
        }
        self.sample_rate = sr;
        self.recompute(false);
        self.initialized = true;
    }

    pub fn reset(&mut self) {
        self.mud_cut.reset();
        self.presence.reset();
    }

    pub fn update_config(&mut self, cfg: VoiceClarityConfig) {
        if self.initialized && self.cfg == cfg {
            return;
        }
        let was_enabled = self.cfg.enabled;
        let re_enabled = !was_enabled && cfg.enabled;
        self.cfg = cfg;
        self.recompute(self.initialized && was_enabled && cfg.enabled);
        self.initialized = true;
        if re_enabled {
            self.reset();
        }
    }

    #[inline(always)]
    pub fn process_stereo(&mut self, l: f32, r: f32) -> (f32, f32) {
        let l = if l.is_finite() { l } else { 0.0 };
        let r = if r.is_finite() { r } else { 0.0 };
        if !self.cfg.enabled {
            return (l, r);
        }
        let (l, r) = self.mud_cut.process_stereo(l, r);
        self.presence.process_stereo(l, r)
    }
}

// ============================================================================
// Non-AI Fallback Noise Reduction (Background + Impact, SR-aware & gain-smoothed)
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
    sample_rate: f32,
    cfg: NoiseReductionConfig,
    fast_att: f32,
    fast_rel: f32,
    slow_coeff: f32,
    floor_down: f32,
    floor_up: f32,
    gain_att: f32,
    gain_rel: f32,
    bg_amount: f32,
    impact_amount: f32,
    fast_env: f32,
    slow_env: f32,
    noise_floor: f32,
    gain: f32,
}

impl NoiseReduction {
    pub fn new() -> Self {
        Self::new_with_sample_rate(DEFAULT_SAMPLE_RATE)
    }

    pub fn new_with_sample_rate(sample_rate: f32) -> Self {
        let sr = sanitize_sample_rate(sample_rate);
        let mut nr = Self {
            sample_rate: sr,
            cfg: NoiseReductionConfig::default(),
            fast_att: 0.0,
            fast_rel: 0.0,
            slow_coeff: 0.0,
            floor_down: 0.0,
            floor_up: 0.0,
            gain_att: 0.0,
            gain_rel: 0.0,
            bg_amount: 0.0,
            impact_amount: 0.0,
            fast_env: 0.0,
            slow_env: 0.0,
            noise_floor: 0.002,
            gain: 1.0,
        };
        nr.recompute_coeffs();
        nr
    }

    fn recompute_coeffs(&mut self) {
        let sr = self.sample_rate;
        // 3 ms attack / 12 ms release prevents tracking individual voice half-cycles
        self.fast_att = time_ms_to_coeff(3.0, sr);
        self.fast_rel = time_ms_to_coeff(12.0, sr);
        self.slow_coeff = time_ms_to_coeff(80.0, sr);
        self.floor_down = time_ms_to_coeff(25.0, sr);
        self.floor_up = time_ms_to_coeff(400.0, sr);
        self.gain_att = time_ms_to_coeff(2.0, sr);
        self.gain_rel = time_ms_to_coeff(35.0, sr);
        self.bg_amount = sanitize_finite(self.cfg.background_amount, 0.0).clamp(0.0, 1.0);
        self.impact_amount = sanitize_finite(self.cfg.impact_amount, 0.0).clamp(0.0, 1.0);
    }

    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        let sr = sanitize_sample_rate(sample_rate);
        if (sr - self.sample_rate).abs() < 1e-3 {
            return;
        }
        self.sample_rate = sr;
        self.recompute_coeffs();
    }

    pub fn reset(&mut self) {
        self.fast_env = 0.0;
        self.slow_env = 0.0;
        self.noise_floor = 0.002;
        self.gain = 1.0;
    }

    pub fn update_config(&mut self, cfg: NoiseReductionConfig) {
        let was_active = self.cfg.background_enabled || self.cfg.impact_enabled;
        let now_active = cfg.background_enabled || cfg.impact_enabled;
        self.cfg = cfg;
        self.bg_amount = sanitize_finite(self.cfg.background_amount, 0.0).clamp(0.0, 1.0);
        self.impact_amount = sanitize_finite(self.cfg.impact_amount, 0.0).clamp(0.0, 1.0);
        if !was_active && now_active {
            self.reset();
        }
    }

    #[inline(always)]
    pub fn process_mono(&mut self, x: f32) -> f32 {
        let x = if x.is_finite() { x } else { 0.0 };
        let bg_active = self.cfg.background_enabled && self.bg_amount > 0.001;
        let impact_active = self.cfg.impact_enabled && self.impact_amount > 0.001;
        if !bg_active && !impact_active {
            return x;
        }

        let ax = x.abs();
        let fc = if ax > self.fast_env {
            self.fast_att
        } else {
            self.fast_rel
        };
        self.fast_env = flush_denormal(fc * self.fast_env + (1.0 - fc) * ax);
        self.slow_env =
            flush_denormal(self.slow_coeff * self.slow_env + (1.0 - self.slow_coeff) * ax);

        let mut target_gain = 1.0_f32;

        // Background downward expander
        if bg_active {
            if !self.noise_floor.is_finite() {
                self.noise_floor = 0.002;
            }
            let nf_coeff = if self.slow_env < self.noise_floor {
                self.floor_down
            } else {
                self.floor_up
            };
            self.noise_floor =
                flush_denormal(nf_coeff * self.noise_floor + (1.0 - nf_coeff) * self.slow_env);
            let snr = self.fast_env / (self.noise_floor + 1e-5);
            if snr < 3.0 {
                let atten = (snr / 3.0).clamp(0.0, 1.0);
                target_gain *= 1.0 - self.bg_amount * (1.0 - atten);
            }
        }

        // Impact transient suppressor (keyboard clicks, desk bumps)
        if impact_active {
            let crest = self.fast_env / (self.slow_env + 0.005);
            if crest > 3.5 {
                let excess = ((crest - 3.5) / 6.0).clamp(0.0, 1.0);
                target_gain *= 1.0 - excess * self.impact_amount * 0.75;
            }
        }

        target_gain = target_gain.clamp(0.0, 1.0);
        if !self.gain.is_finite() {
            self.gain = 1.0;
        }
        let gc = if target_gain < self.gain {
            self.gain_att
        } else {
            self.gain_rel
        };
        self.gain = flush_denormal(gc * self.gain + (1.0 - gc) * target_gain).clamp(0.0, 1.0);
        x * self.gain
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

/// Covers 6.5 ms early reflection up to 192 kHz (1248 samples) with ample headroom.
const DELAY_BUF_LEN: usize = 2048;

/// Lightweight ITD/ILD + pinna-shelving crossfeed + damped early reflection virtual surround.
#[derive(Debug, Clone)]
pub struct SpatialAudio {
    sample_rate: f32,
    cfg: SpatialAudioConfig,
    initialized: bool,
    itd_samples: usize,
    er_samples: usize,
    width: f32,
    cross_amt: f32,
    er_amt: f32,
    out_norm: f32,
    delay_l: [f32; DELAY_BUF_LEN],
    delay_r: [f32; DELAY_BUF_LEN],
    write_idx: usize,
    head_shadow: StereoBiquad,
    er_lp: StereoBiquad,
    pinna_notch: StereoBiquad,
}

impl SpatialAudio {
    pub fn new(sample_rate: f32) -> Self {
        let sr = sanitize_sample_rate(sample_rate);
        let mut s = Self {
            sample_rate: sr,
            cfg: SpatialAudioConfig::default(),
            initialized: false,
            itd_samples: 20,
            er_samples: 312,
            width: 1.0,
            cross_amt: 0.0,
            er_amt: 0.0,
            out_norm: 1.0,
            delay_l: [0.0; DELAY_BUF_LEN],
            delay_r: [0.0; DELAY_BUF_LEN],
            write_idx: 0,
            head_shadow: StereoBiquad::default(),
            er_lp: StereoBiquad::default(),
            pinna_notch: StereoBiquad::default(),
        };
        s.recompute(false);
        s.initialized = true;
        s
    }

    fn recompute(&mut self, smooth: bool) {
        let sr = self.sample_rate;
        let imm = sanitize_finite(self.cfg.immersion, 0.5).clamp(0.0, 1.0);
        let dist = sanitize_finite(self.cfg.distance, 0.35).clamp(0.0, 1.0);
        let ramp = if smooth {
            (0.002 * sr).round().clamp(16.0, 256.0) as u32
        } else {
            0
        };

        self.itd_samples = ((0.00042 * sr).round() as usize).clamp(1, DELAY_BUF_LEN - 1);
        self.er_samples = ((0.0065 * sr).round() as usize).clamp(1, DELAY_BUF_LEN - 1);

        self.width = 1.0 + 0.35 * imm;
        self.cross_amt = 0.16 * (0.4 + 0.6 * dist);
        self.er_amt = 0.08 * dist;
        // Normalize wet+dry sum to prevent +1.9..+5.1 dB headroom inflation into the limiter
        self.out_norm = 1.0 / (1.0 + self.cross_amt + self.er_amt);

        // Head-shadow low-pass for contralateral crossfeed (~1.85 kHz)
        self.head_shadow.set_from_params(
            BiquadParams {
                enabled: true,
                filter_type: FilterType::LowPass,
                freq_hz: 1850.0,
                gain_db: 0.0,
                q: 0.707,
            },
            sr,
            ramp,
        );
        // Natural room damping low-pass for early reflection tap (~3.5 kHz)
        self.er_lp.set_from_params(
            BiquadParams {
                enabled: true,
                filter_type: FilterType::LowPass,
                freq_hz: 3500.0,
                gain_db: 0.0,
                q: 0.707,
            },
            sr,
            ramp,
        );
        // Subtle pinna externalization cue around 7.5 kHz
        self.pinna_notch.set_from_params(
            BiquadParams {
                enabled: true,
                filter_type: FilterType::Peak,
                freq_hz: 7500.0,
                gain_db: -2.5 * dist,
                q: 2.2,
            },
            sr,
            ramp,
        );
    }

    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        let sr = sanitize_sample_rate(sample_rate);
        if (sr - self.sample_rate).abs() < 1e-3 && self.initialized {
            return;
        }
        self.sample_rate = sr;
        self.recompute(false);
        self.reset();
        self.initialized = true;
    }

    pub fn reset(&mut self) {
        self.delay_l.fill(0.0);
        self.delay_r.fill(0.0);
        self.write_idx = 0;
        self.head_shadow.reset();
        self.er_lp.reset();
        self.pinna_notch.reset();
    }

    pub fn update_config(&mut self, cfg: SpatialAudioConfig) {
        if self.initialized && self.cfg == cfg {
            return;
        }
        let was_enabled = self.cfg.enabled;
        let re_enabled = !was_enabled && cfg.enabled;
        self.cfg = cfg;
        self.recompute(self.initialized && was_enabled && cfg.enabled);
        self.initialized = true;
        if re_enabled {
            self.reset();
        }
    }

    #[inline(always)]
    pub fn process_stereo(&mut self, l: f32, r: f32) -> (f32, f32) {
        let l = if l.is_finite() { l } else { 0.0 };
        let r = if r.is_finite() { r } else { 0.0 };
        if !self.cfg.enabled {
            return (l, r);
        }

        // Write input into binaural delay line
        self.delay_l[self.write_idx] = l;
        self.delay_r[self.write_idx] = r;

        let itd_idx = (self.write_idx + DELAY_BUF_LEN - self.itd_samples) % DELAY_BUF_LEN;
        let er_idx = (self.write_idx + DELAY_BUF_LEN - self.er_samples) % DELAY_BUF_LEN;
        self.write_idx = (self.write_idx + 1) % DELAY_BUF_LEN;

        let (shadow_l, shadow_r) = self
            .head_shadow
            .process_stereo(self.delay_l[itd_idx], self.delay_r[itd_idx]);
        let (er_l, er_r) = self
            .er_lp
            .process_stereo(self.delay_l[er_idx], self.delay_r[er_idx]);

        let mid = 0.5 * (l + r);
        let side = 0.5 * (l - r) * self.width;

        let out_l = ((mid + side) + shadow_r * self.cross_amt + er_r * self.er_amt) * self.out_norm;
        let out_r = ((mid - side) + shadow_l * self.cross_amt + er_l * self.er_amt) * self.out_norm;

        self.pinna_notch.process_stereo(out_l, out_r)
    }
}
