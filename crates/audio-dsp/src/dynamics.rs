use crate::biquad::{BiquadCoeffs, BiquadParams, FilterType, StereoBiquad};
use serde::{Deserialize, Serialize};

#[inline(always)]
pub fn db_to_linear(db: f32) -> f32 {
    10.0_f32.powf(db * 0.05)
}

#[inline(always)]
pub fn linear_to_db(lin: f32) -> f32 {
    20.0 * lin.max(1e-6).log10()
}

#[inline(always)]
fn time_ms_to_coeff(ms: f32, sample_rate: f32) -> f32 {
    let secs = (ms * 0.001).max(0.0001);
    (-1.0 / (secs * sample_rate)).exp()
}

// ============================================================================
// Noise Gate (with Auto-Threshold noise floor estimator)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NoiseGateConfig {
    pub enabled: bool,
    pub threshold_db: f32,
    pub auto_threshold: bool,
    pub hysteresis_db: f32,
    pub attack_ms: f32,
    pub hold_ms: f32,
    pub release_ms: f32,
}

impl Default for NoiseGateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold_db: -42.0,
            auto_threshold: false,
            hysteresis_db: 5.0,
            attack_ms: 4.0,
            hold_ms: 180.0,
            release_ms: 160.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct NoiseGate {
    sample_rate: f32,
    cfg: NoiseGateConfig,
    env: f32,
    gain: f32,
    is_open: bool,
    hold_counter: u32,
    confirm_counter: u32,
    /// Estimated ambient noise floor in dB for auto-threshold mode.
    noise_floor_db: f32,
    effective_threshold_db: f32,
}

impl NoiseGate {
    pub fn new(sample_rate: f32) -> Self {
        let cfg = NoiseGateConfig::default();
        Self {
            sample_rate,
            effective_threshold_db: cfg.threshold_db,
            cfg,
            env: 0.0,
            gain: 0.0,
            is_open: false,
            hold_counter: 0,
            confirm_counter: 0,
            noise_floor_db: -60.0,
        }
    }

    pub fn update_config(&mut self, cfg: NoiseGateConfig) {
        self.cfg = cfg;
        if !cfg.auto_threshold {
            self.effective_threshold_db = cfg.threshold_db;
        }
    }

    pub fn effective_threshold_db(&self) -> f32 {
        self.effective_threshold_db
    }

    pub fn is_open(&self) -> bool {
        self.is_open
    }

    #[inline(always)]
    pub fn process_mono(&mut self, x: f32) -> f32 {
        if !self.cfg.enabled {
            self.gain = 1.0;
            self.is_open = true;
            return x;
        }

        let abs_x = x.abs();
        // Slightly slower attack (6 ms) ignores razor-short <4 ms mouse-click spikes
        let det_att = time_ms_to_coeff(6.0, self.sample_rate);
        let det_rel = time_ms_to_coeff(45.0, self.sample_rate);
        if abs_x > self.env {
            self.env = det_att * self.env + (1.0 - det_att) * abs_x;
        } else {
            self.env = det_rel * self.env + (1.0 - det_rel) * abs_x;
        }
        let level_db = linear_to_db(self.env);

        // Adaptive noise floor tracking (tracks quiet troughs slowly upward, drops faster)
        if self.cfg.auto_threshold {
            if level_db < self.noise_floor_db {
                self.noise_floor_db = self.noise_floor_db * 0.999 + level_db * 0.001;
            } else if level_db < self.noise_floor_db + 12.0 {
                self.noise_floor_db = self.noise_floor_db * 0.99995 + level_db * 0.00005;
            }
            self.noise_floor_db = self.noise_floor_db.clamp(-85.0, -25.0);
            self.effective_threshold_db = (self.noise_floor_db + 10.0).clamp(-75.0, -18.0);
        } else {
            self.effective_threshold_db = self.cfg.threshold_db;
        }

        let open_thresh = self.effective_threshold_db;
        let close_thresh = open_thresh - self.cfg.hysteresis_db.abs();
        let confirm_needed = (0.004 * self.sample_rate) as u32; // 4 ms onset confirmation (smooth, no clipped syllables)

        if level_db >= open_thresh {
            if self.is_open {
                self.hold_counter = (self.cfg.hold_ms * 0.001 * self.sample_rate) as u32;
            } else {
                self.confirm_counter = self.confirm_counter.saturating_add(1);
                if self.confirm_counter >= confirm_needed {
                    self.is_open = true;
                    self.confirm_counter = 0;
                    self.hold_counter = (self.cfg.hold_ms * 0.001 * self.sample_rate) as u32;
                }
            }
        } else {
            self.confirm_counter = 0;
            if self.is_open {
                if self.hold_counter > 0 {
                    self.hold_counter -= 1;
                } else if level_db < close_thresh {
                    self.is_open = false;
                }
            }
        }

        let target_gain = if self.is_open { 1.0 } else { 0.0 };
        let smooth = if target_gain > self.gain {
            time_ms_to_coeff(self.cfg.attack_ms, self.sample_rate)
        } else {
            time_ms_to_coeff(self.cfg.release_ms, self.sample_rate)
        };
        self.gain = smooth * self.gain + (1.0 - smooth) * target_gain;
        x * self.gain
    }
}

// ============================================================================
// Soft-Knee Compressor
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompressorConfig {
    pub enabled: bool,
    pub threshold_db: f32,
    pub ratio: f32,
    pub knee_db: f32,
    pub attack_ms: f32,
    pub release_ms: f32,
    pub makeup_gain_db: f32,
}

impl Default for CompressorConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            threshold_db: -20.0,
            ratio: 3.5,
            knee_db: 6.0,
            attack_ms: 8.0,
            release_ms: 120.0,
            makeup_gain_db: 3.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Compressor {
    sample_rate: f32,
    cfg: CompressorConfig,
    env_db: f32,
    last_gr_db: f32,
}

impl Compressor {
    pub fn new(sample_rate: f32) -> Self {
        Self {
            sample_rate,
            cfg: CompressorConfig::default(),
            env_db: -96.0,
            last_gr_db: 0.0,
        }
    }

    pub fn update_config(&mut self, cfg: CompressorConfig) {
        self.cfg = cfg;
    }

    pub fn gain_reduction_db(&self) -> f32 {
        self.last_gr_db
    }

    #[inline(always)]
    fn compute_gain(&mut self, detector_lin: f32) -> f32 {
        let input_db = linear_to_db(detector_lin);
        let att = time_ms_to_coeff(self.cfg.attack_ms, self.sample_rate);
        let rel = time_ms_to_coeff(self.cfg.release_ms, self.sample_rate);
        let coeff = if input_db > self.env_db { att } else { rel };
        self.env_db = coeff * self.env_db + (1.0 - coeff) * input_db;

        let thresh = self.cfg.threshold_db;
        let ratio = self.cfg.ratio.max(1.0);
        let knee = self.cfg.knee_db.max(0.0);
        let over = self.env_db - thresh;

        let gr_db = if over <= -knee * 0.5 {
            0.0
        } else if over >= knee * 0.5 || knee < 1e-3 {
            over * (1.0 / ratio - 1.0)
        } else {
            let x = over + knee * 0.5;
            (1.0 / ratio - 1.0) * x * x / (2.0 * knee)
        };

        self.last_gr_db = gr_db;
        db_to_linear(gr_db + self.cfg.makeup_gain_db)
    }

    #[inline(always)]
    pub fn process_mono(&mut self, x: f32) -> f32 {
        if !self.cfg.enabled {
            self.last_gr_db = 0.0;
            return x;
        }
        let g = self.compute_gain(x.abs());
        x * g
    }

    #[inline(always)]
    pub fn process_stereo(&mut self, l: f32, r: f32) -> (f32, f32) {
        if !self.cfg.enabled {
            self.last_gr_db = 0.0;
            return (l, r);
        }
        let detector = l.abs().max(r.abs());
        let g = self.compute_gain(detector);
        (l * g, r * g)
    }
}

// ============================================================================
// Brickwall Limiter
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LimiterConfig {
    pub enabled: bool,
    pub ceiling_db: f32,
    pub release_ms: f32,
}

impl Default for LimiterConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            ceiling_db: -0.5,
            release_ms: 50.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Limiter {
    sample_rate: f32,
    cfg: LimiterConfig,
    gain: f32,
}

impl Limiter {
    pub fn new(sample_rate: f32) -> Self {
        Self {
            sample_rate,
            cfg: LimiterConfig::default(),
            gain: 1.0,
        }
    }

    pub fn update_config(&mut self, cfg: LimiterConfig) {
        self.cfg = cfg;
    }

    #[inline(always)]
    fn step_gain(&mut self, peak: f32) -> f32 {
        let ceiling = db_to_linear(self.cfg.ceiling_db.clamp(-12.0, 0.0));
        let desired = if peak > ceiling {
            ceiling / peak.max(1e-6)
        } else {
            1.0
        };
        if desired < self.gain {
            // Instant attack
            self.gain = desired;
        } else {
            let rel = time_ms_to_coeff(self.cfg.release_ms, self.sample_rate);
            self.gain = rel * self.gain + (1.0 - rel) * desired;
        }
        self.gain
    }

    #[inline(always)]
    pub fn process_mono(&mut self, x: f32) -> f32 {
        if !self.cfg.enabled {
            return x.clamp(-1.0, 1.0);
        }
        let g = self.step_gain(x.abs());
        (x * g).clamp(-1.0, 1.0)
    }

    #[inline(always)]
    pub fn process_stereo(&mut self, l: f32, r: f32) -> (f32, f32) {
        if !self.cfg.enabled {
            return (l.clamp(-1.0, 1.0), r.clamp(-1.0, 1.0));
        }
        let g = self.step_gain(l.abs().max(r.abs()));
        ((l * g).clamp(-1.0, 1.0), (r * g).clamp(-1.0, 1.0))
    }
}

// ============================================================================
// De-Esser (Split-band sibilance suppressor 4.5-9 kHz)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeEsserConfig {
    pub enabled: bool,
    /// 0.0 ..= 1.0 suppression amount
    pub amount: f32,
    pub freq_hz: f32,
}

impl Default for DeEsserConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            amount: 0.45,
            freq_hz: 6200.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DeEsser {
    sample_rate: f32,
    cfg: DeEsserConfig,
    sidechain_hp: StereoBiquad,
    sib_env: f32,
    full_env: f32,
    gain: f32,
}

impl DeEsser {
    pub fn new(sample_rate: f32) -> Self {
        let mut d = Self {
            sample_rate,
            cfg: DeEsserConfig::default(),
            sidechain_hp: StereoBiquad::default(),
            sib_env: 0.0,
            full_env: 0.0,
            gain: 1.0,
        };
        d.update_config(DeEsserConfig::default());
        d
    }

    pub fn update_config(&mut self, cfg: DeEsserConfig) {
        self.cfg = cfg;
        self.sidechain_hp.set_coeffs(BiquadCoeffs::from_params(
            BiquadParams {
                enabled: true,
                filter_type: FilterType::HighPass,
                freq_hz: cfg.freq_hz.clamp(3500.0, 10_000.0),
                gain_db: 0.0,
                q: 1.2,
            },
            self.sample_rate,
        ));
    }

    #[inline(always)]
    pub fn process_mono(&mut self, x: f32) -> f32 {
        if !self.cfg.enabled || self.cfg.amount <= 0.001 {
            return x;
        }
        let sibilant = self.sidechain_hp.process_mono(x);
        let att = time_ms_to_coeff(1.5, self.sample_rate);
        let rel = time_ms_to_coeff(40.0, self.sample_rate);

        let s_abs = sibilant.abs();
        self.sib_env = if s_abs > self.sib_env {
            att * self.sib_env + (1.0 - att) * s_abs
        } else {
            rel * self.sib_env + (1.0 - rel) * s_abs
        };

        let f_abs = x.abs();
        self.full_env = if f_abs > self.full_env {
            att * self.full_env + (1.0 - att) * f_abs
        } else {
            rel * self.full_env + (1.0 - rel) * f_abs
        };

        let ratio = self.sib_env / (self.full_env + 1e-4);
        let excess = (ratio - 0.35).max(0.0);
        let target_gain = (1.0 - excess * self.cfg.amount.clamp(0.0, 1.0) * 1.8).clamp(0.25, 1.0);
        self.gain = rel * self.gain + (1.0 - rel) * target_gain;

        // Attenuate mostly the high sibilant band while preserving body
        let low = x - sibilant;
        low + sibilant * self.gain
    }
}

// ============================================================================
// Smart Volume (AGC / Loudness Normalizer)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SmartVolumeConfig {
    pub enabled: bool,
    /// 0.0 ..= 1.0 intensity (0 = transparent, 1 = heavy loudness leveling)
    pub intensity: f32,
    /// Target RMS level in dBFS (e.g., -18.0 dB)
    pub target_db: f32,
    /// Maximum boost in dB
    pub max_boost_db: f32,
}

impl Default for SmartVolumeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            intensity: 0.5,
            target_db: -18.0,
            max_boost_db: 10.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SmartVolume {
    sample_rate: f32,
    cfg: SmartVolumeConfig,
    rms_sq: f32,
    current_gain_db: f32,
}

impl SmartVolume {
    pub fn new(sample_rate: f32) -> Self {
        Self {
            sample_rate,
            cfg: SmartVolumeConfig::default(),
            rms_sq: 0.0,
            current_gain_db: 0.0,
        }
    }

    pub fn update_config(&mut self, cfg: SmartVolumeConfig) {
        self.cfg = cfg;
    }

    #[inline(always)]
    pub fn process_stereo(&mut self, l: f32, r: f32) -> (f32, f32) {
        if !self.cfg.enabled || self.cfg.intensity <= 0.001 {
            return (l, r);
        }
        let energy = 0.5 * (l * l + r * r);
        let rms_coeff = time_ms_to_coeff(60.0, self.sample_rate);
        self.rms_sq = rms_coeff * self.rms_sq + (1.0 - rms_coeff) * energy;
        let rms = self.rms_sq.sqrt();
        let rms_db = linear_to_db(rms);

        // Don't boost pure silence / noise floor
        let desired_gain_db = if rms_db < -55.0 {
            0.0
        } else {
            let delta = (self.cfg.target_db - rms_db) * self.cfg.intensity.clamp(0.0, 1.0);
            delta.clamp(-14.0, self.cfg.max_boost_db.clamp(0.0, 18.0))
        };

        let smooth = if desired_gain_db < self.current_gain_db {
            time_ms_to_coeff(15.0, self.sample_rate)
        } else {
            time_ms_to_coeff(250.0, self.sample_rate)
        };
        self.current_gain_db = smooth * self.current_gain_db + (1.0 - smooth) * desired_gain_db;
        let g = db_to_linear(self.current_gain_db);
        (l * g, r * g)
    }
}
