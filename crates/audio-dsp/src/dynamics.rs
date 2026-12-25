use crate::biquad::{flush_denormal, sanitize_finite, sanitize_sample_rate, StereoBiquad};
use serde::{Deserialize, Serialize};

#[inline(always)]
pub fn db_to_linear(db: f32) -> f32 {
    if !db.is_finite() {
        return 1.0;
    }
    10.0_f32.powf(db.clamp(-200.0, 120.0) * 0.05)
}

#[inline(always)]
pub fn linear_to_db(lin: f32) -> f32 {
    if !lin.is_finite() {
        return -120.0;
    }
    20.0 * lin.max(1e-6).log10()
}

#[inline(always)]
pub(crate) fn time_ms_to_coeff(ms: f32, sample_rate: f32) -> f32 {
    let sr = sanitize_sample_rate(sample_rate);
    let secs = (sanitize_finite(ms, 10.0) * 0.001).max(0.0001);
    (-1.0 / (secs * sr)).exp()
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
    initialized: bool,
    // Precomputed coefficients
    det_att: f32,
    det_rel: f32,
    att_coeff: f32,
    rel_coeff: f32,
    floor_down_coeff: f32,
    floor_up_coeff: f32,
    confirm_needed: u32,
    hold_samples: u32,
    threshold_db: f32,
    hysteresis_db: f32,
    // Runtime state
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
        let sr = sanitize_sample_rate(sample_rate);
        let cfg = NoiseGateConfig::default();
        let mut gate = Self {
            sample_rate: sr,
            effective_threshold_db: cfg.threshold_db,
            cfg,
            initialized: false,
            det_att: 0.0,
            det_rel: 0.0,
            att_coeff: 0.0,
            rel_coeff: 0.0,
            floor_down_coeff: 0.0,
            floor_up_coeff: 0.0,
            confirm_needed: 1,
            hold_samples: 0,
            threshold_db: cfg.threshold_db,
            hysteresis_db: cfg.hysteresis_db,
            env: 0.0,
            gain: 0.0,
            is_open: false,
            hold_counter: 0,
            confirm_counter: 0,
            noise_floor_db: -60.0,
        };
        gate.recompute_coeffs();
        gate.initialized = true;
        gate
    }

    fn recompute_coeffs(&mut self) {
        let sr = self.sample_rate;
        self.det_att = time_ms_to_coeff(6.0, sr);
        self.det_rel = time_ms_to_coeff(45.0, sr);
        self.att_coeff = time_ms_to_coeff(
            sanitize_finite(self.cfg.attack_ms, 4.0).clamp(0.1, 500.0),
            sr,
        );
        self.rel_coeff = time_ms_to_coeff(
            sanitize_finite(self.cfg.release_ms, 160.0).clamp(1.0, 5000.0),
            sr,
        );
        // Sample-rate invariant equivalents of 0.999 / 0.99995 @ 48 kHz
        self.floor_down_coeff = time_ms_to_coeff(20.8, sr);
        self.floor_up_coeff = time_ms_to_coeff(416.7, sr);
        self.confirm_needed = ((0.004 * sr).round() as u32).max(1);
        let hold_ms = sanitize_finite(self.cfg.hold_ms, 180.0).clamp(0.0, 5000.0);
        self.hold_samples = (hold_ms * 0.001 * sr).round() as u32;
        self.threshold_db = sanitize_finite(self.cfg.threshold_db, -42.0).clamp(-100.0, 0.0);
        self.hysteresis_db = sanitize_finite(self.cfg.hysteresis_db, 5.0)
            .abs()
            .clamp(0.0, 30.0);
        if !self.cfg.auto_threshold {
            self.effective_threshold_db = self.threshold_db;
        }
    }

    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        let sr = sanitize_sample_rate(sample_rate);
        if (sr - self.sample_rate).abs() < 1e-3 && self.initialized {
            return;
        }
        self.sample_rate = sr;
        self.recompute_coeffs();
        self.initialized = true;
    }

    pub fn reset(&mut self) {
        self.env = 0.0;
        self.gain = 0.0;
        self.is_open = false;
        self.hold_counter = 0;
        self.confirm_counter = 0;
        self.noise_floor_db = -60.0;
        if !self.cfg.auto_threshold {
            self.effective_threshold_db = self.threshold_db;
        }
    }

    pub fn update_config(&mut self, cfg: NoiseGateConfig) {
        if self.initialized && self.cfg == cfg {
            return;
        }
        let re_enabled = !self.cfg.enabled && cfg.enabled;
        self.cfg = cfg;
        self.recompute_coeffs();
        self.initialized = true;
        if re_enabled {
            self.reset();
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
        let x = if x.is_finite() { x } else { 0.0 };
        if !self.cfg.enabled {
            self.gain = 1.0;
            self.is_open = true;
            return x;
        }

        let abs_x = x.abs();
        let det_coeff = if abs_x > self.env {
            self.det_att
        } else {
            self.det_rel
        };
        self.env = flush_denormal(det_coeff * self.env + (1.0 - det_coeff) * abs_x);
        let level_db = linear_to_db(self.env);

        // Adaptive noise floor tracking (SR-invariant: tracks quiet troughs down faster, up slowly)
        if self.cfg.auto_threshold {
            if !self.noise_floor_db.is_finite() {
                self.noise_floor_db = -60.0;
            }
            if level_db < self.noise_floor_db {
                self.noise_floor_db = self.floor_down_coeff * self.noise_floor_db
                    + (1.0 - self.floor_down_coeff) * level_db;
            } else if level_db < self.noise_floor_db + 12.0 {
                self.noise_floor_db = self.floor_up_coeff * self.noise_floor_db
                    + (1.0 - self.floor_up_coeff) * level_db;
            }
            self.noise_floor_db = self.noise_floor_db.clamp(-85.0, -25.0);
            self.effective_threshold_db = (self.noise_floor_db + 10.0).clamp(-75.0, -18.0);
        } else {
            self.effective_threshold_db = self.threshold_db;
        }

        let open_thresh = self.effective_threshold_db;
        let close_thresh = open_thresh - self.hysteresis_db;

        if level_db >= open_thresh {
            if self.is_open {
                self.hold_counter = self.hold_samples;
            } else {
                self.confirm_counter = self.confirm_counter.saturating_add(1);
                if self.confirm_counter >= self.confirm_needed {
                    self.is_open = true;
                    self.confirm_counter = 0;
                    self.hold_counter = self.hold_samples;
                }
            }
        } else if self.is_open {
            self.confirm_counter = 0;
            if level_db >= close_thresh {
                // Remain open inside hysteresis band and keep full hold time armed
                self.hold_counter = self.hold_samples;
            } else if self.hold_counter > 0 {
                self.hold_counter -= 1;
            } else {
                self.is_open = false;
            }
        } else {
            self.confirm_counter = 0;
        }

        let target_gain = if self.is_open { 1.0 } else { 0.0 };
        let smooth = if target_gain > self.gain {
            self.att_coeff
        } else {
            self.rel_coeff
        };
        self.gain = flush_denormal(smooth * self.gain + (1.0 - smooth) * target_gain);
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
    initialized: bool,
    att_coeff: f32,
    rel_coeff: f32,
    threshold_db: f32,
    ratio: f32,
    knee_db: f32,
    makeup_gain_db: f32,
    env_db: f32,
    last_gr_db: f32,
}

impl Compressor {
    pub fn new(sample_rate: f32) -> Self {
        let sr = sanitize_sample_rate(sample_rate);
        let cfg = CompressorConfig::default();
        let mut comp = Self {
            sample_rate: sr,
            cfg,
            initialized: false,
            att_coeff: 0.0,
            rel_coeff: 0.0,
            threshold_db: cfg.threshold_db,
            ratio: cfg.ratio,
            knee_db: cfg.knee_db,
            makeup_gain_db: cfg.makeup_gain_db,
            env_db: -96.0,
            last_gr_db: 0.0,
        };
        comp.recompute_coeffs();
        comp.initialized = true;
        comp
    }

    fn recompute_coeffs(&mut self) {
        let sr = self.sample_rate;
        self.att_coeff = time_ms_to_coeff(
            sanitize_finite(self.cfg.attack_ms, 8.0).clamp(0.1, 500.0),
            sr,
        );
        self.rel_coeff = time_ms_to_coeff(
            sanitize_finite(self.cfg.release_ms, 120.0).clamp(1.0, 5000.0),
            sr,
        );
        self.threshold_db = sanitize_finite(self.cfg.threshold_db, -20.0).clamp(-80.0, 0.0);
        self.ratio = sanitize_finite(self.cfg.ratio, 3.5).clamp(1.0, 100.0);
        self.knee_db = sanitize_finite(self.cfg.knee_db, 6.0).clamp(0.0, 48.0);
        self.makeup_gain_db = sanitize_finite(self.cfg.makeup_gain_db, 3.0).clamp(-24.0, 36.0);
    }

    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        let sr = sanitize_sample_rate(sample_rate);
        if (sr - self.sample_rate).abs() < 1e-3 && self.initialized {
            return;
        }
        self.sample_rate = sr;
        self.recompute_coeffs();
        self.initialized = true;
    }

    pub fn reset(&mut self) {
        self.env_db = -96.0;
        self.last_gr_db = 0.0;
    }

    pub fn update_config(&mut self, cfg: CompressorConfig) {
        if self.initialized && self.cfg == cfg {
            return;
        }
        let re_enabled = !self.cfg.enabled && cfg.enabled;
        self.cfg = cfg;
        self.recompute_coeffs();
        self.initialized = true;
        if re_enabled {
            self.reset();
        }
    }

    pub fn gain_reduction_db(&self) -> f32 {
        self.last_gr_db
    }

    #[inline(always)]
    fn compute_gain(&mut self, detector_lin: f32) -> f32 {
        let input_db = linear_to_db(detector_lin).clamp(-120.0, 48.0);
        if !self.env_db.is_finite() {
            self.env_db = -96.0;
        }
        let coeff = if input_db > self.env_db {
            self.att_coeff
        } else {
            self.rel_coeff
        };
        self.env_db = (coeff * self.env_db + (1.0 - coeff) * input_db).clamp(-120.0, 48.0);

        let over = self.env_db - self.threshold_db;
        let knee = self.knee_db;
        let ratio = self.ratio;

        let gr_db = if knee < 1e-3 {
            if over > 0.0 {
                over * (1.0 / ratio - 1.0)
            } else {
                0.0
            }
        } else if over <= -knee * 0.5 {
            0.0
        } else if over >= knee * 0.5 {
            over * (1.0 / ratio - 1.0)
        } else {
            let x = over + knee * 0.5;
            (1.0 / ratio - 1.0) * x * x / (2.0 * knee)
        };

        self.last_gr_db = if gr_db.is_finite() { gr_db } else { 0.0 };
        db_to_linear(self.last_gr_db + self.makeup_gain_db)
    }

    #[inline(always)]
    pub fn process_mono(&mut self, x: f32) -> f32 {
        let x = if x.is_finite() { x } else { 0.0 };
        if !self.cfg.enabled {
            self.last_gr_db = 0.0;
            return x;
        }
        let g = self.compute_gain(x.abs());
        let y = x * g;
        if y.is_finite() {
            y
        } else {
            0.0
        }
    }

    #[inline(always)]
    pub fn process_stereo(&mut self, l: f32, r: f32) -> (f32, f32) {
        let l = if l.is_finite() { l } else { 0.0 };
        let r = if r.is_finite() { r } else { 0.0 };
        if !self.cfg.enabled {
            self.last_gr_db = 0.0;
            return (l, r);
        }
        let detector = l.abs().max(r.abs());
        let g = self.compute_gain(detector);
        let yl = l * g;
        let yr = r * g;
        (
            if yl.is_finite() { yl } else { 0.0 },
            if yr.is_finite() { yr } else { 0.0 },
        )
    }
}

// ============================================================================
// Brickwall Limiter (with 1.5 ms lookahead & non-finite safety)
// ============================================================================

/// Covers 1.5 ms lookahead up to 192 kHz (288 samples) with headroom.
const LIMITER_MAX_LOOKAHEAD: usize = 384;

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
    initialized: bool,
    ceiling_lin: f32,
    att_coeff: f32,
    rel_coeff: f32,
    lookahead_samples: usize,
    delay_l: [f32; LIMITER_MAX_LOOKAHEAD],
    delay_r: [f32; LIMITER_MAX_LOOKAHEAD],
    write_idx: usize,
    hold_gain: f32,
    hold_counter: usize,
    gain: f32,
}

impl Limiter {
    pub fn new(sample_rate: f32) -> Self {
        let sr = sanitize_sample_rate(sample_rate);
        let cfg = LimiterConfig::default();
        let mut lim = Self {
            sample_rate: sr,
            cfg,
            initialized: false,
            ceiling_lin: db_to_linear(cfg.ceiling_db),
            att_coeff: 0.0,
            rel_coeff: 0.0,
            lookahead_samples: 1,
            delay_l: [0.0; LIMITER_MAX_LOOKAHEAD],
            delay_r: [0.0; LIMITER_MAX_LOOKAHEAD],
            write_idx: 0,
            hold_gain: 1.0,
            hold_counter: 0,
            gain: 1.0,
        };
        lim.recompute_coeffs();
        lim.initialized = true;
        lim
    }

    fn recompute_coeffs(&mut self) {
        let sr = self.sample_rate;
        let ceiling_db = sanitize_finite(self.cfg.ceiling_db, -0.5).clamp(-12.0, 0.0);
        self.ceiling_lin = db_to_linear(ceiling_db);
        self.att_coeff = time_ms_to_coeff(0.5, sr);
        self.rel_coeff = time_ms_to_coeff(
            sanitize_finite(self.cfg.release_ms, 50.0).clamp(1.0, 2000.0),
            sr,
        );
        self.lookahead_samples =
            ((0.0015 * sr).round() as usize).clamp(1, LIMITER_MAX_LOOKAHEAD - 1);
    }

    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        let sr = sanitize_sample_rate(sample_rate);
        if (sr - self.sample_rate).abs() < 1e-3 && self.initialized {
            return;
        }
        self.sample_rate = sr;
        self.recompute_coeffs();
        self.reset();
        self.initialized = true;
    }

    pub fn reset(&mut self) {
        self.delay_l.fill(0.0);
        self.delay_r.fill(0.0);
        self.write_idx = 0;
        self.hold_gain = 1.0;
        self.hold_counter = 0;
        self.gain = 1.0;
    }

    pub fn update_config(&mut self, cfg: LimiterConfig) {
        if self.initialized && self.cfg == cfg {
            return;
        }
        let re_enabled = !self.cfg.enabled && cfg.enabled;
        self.cfg = cfg;
        self.recompute_coeffs();
        self.initialized = true;
        if re_enabled {
            self.reset();
        }
    }

    #[inline(always)]
    fn step_gain(&mut self, in_peak: f32, delayed_peak: f32) -> f32 {
        let ceiling = self.ceiling_lin;
        let in_desired = if in_peak > ceiling {
            ceiling / in_peak.max(1e-6)
        } else {
            1.0
        };

        if in_desired <= self.hold_gain {
            self.hold_gain = in_desired;
            self.hold_counter = self.lookahead_samples;
        } else if self.hold_counter > 0 {
            self.hold_counter -= 1;
        } else {
            self.hold_gain = in_desired;
        }

        if !self.gain.is_finite() {
            self.gain = 1.0;
        }
        if self.hold_gain < self.gain {
            self.gain = self.att_coeff * self.gain + (1.0 - self.att_coeff) * self.hold_gain;
        } else {
            self.gain = self.rel_coeff * self.gain + (1.0 - self.rel_coeff) * self.hold_gain;
        }

        let delayed_desired = if delayed_peak > ceiling {
            ceiling / delayed_peak.max(1e-6)
        } else {
            1.0
        };
        let eff = self.gain.min(delayed_desired);
        if eff.is_finite() {
            eff.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    #[inline(always)]
    pub fn process_mono(&mut self, x: f32) -> f32 {
        let x = if x.is_finite() { x } else { 0.0 };
        if !self.cfg.enabled {
            return x.clamp(-1.0, 1.0);
        }

        let read_idx = (self.write_idx + LIMITER_MAX_LOOKAHEAD - self.lookahead_samples)
            % LIMITER_MAX_LOOKAHEAD;
        let delayed = self.delay_l[read_idx];
        self.delay_l[self.write_idx] = x;
        self.write_idx = (self.write_idx + 1) % LIMITER_MAX_LOOKAHEAD;

        let g = self.step_gain(x.abs(), delayed.abs());
        let out = delayed * g;
        if out.is_finite() {
            out.clamp(-1.0, 1.0)
        } else {
            0.0
        }
    }

    #[inline(always)]
    pub fn process_stereo(&mut self, l: f32, r: f32) -> (f32, f32) {
        let l = if l.is_finite() { l } else { 0.0 };
        let r = if r.is_finite() { r } else { 0.0 };
        if !self.cfg.enabled {
            return (l.clamp(-1.0, 1.0), r.clamp(-1.0, 1.0));
        }

        let read_idx = (self.write_idx + LIMITER_MAX_LOOKAHEAD - self.lookahead_samples)
            % LIMITER_MAX_LOOKAHEAD;
        let dl = self.delay_l[read_idx];
        let dr = self.delay_r[read_idx];
        self.delay_l[self.write_idx] = l;
        self.delay_r[self.write_idx] = r;
        self.write_idx = (self.write_idx + 1) % LIMITER_MAX_LOOKAHEAD;

        let g = self.step_gain(l.abs().max(r.abs()), dl.abs().max(dr.abs()));
        let out_l = dl * g;
        let out_r = dr * g;
        (
            if out_l.is_finite() {
                out_l.clamp(-1.0, 1.0)
            } else {
                0.0
            },
            if out_r.is_finite() {
                out_r.clamp(-1.0, 1.0)
            } else {
                0.0
            },
        )
    }
}

// ============================================================================
// De-Esser (Phase-aligned constant-0dB-peak Band-Pass split-band sibilance suppressor)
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
    initialized: bool,
    sidechain_bp: StereoBiquad,
    att_coeff: f32,
    rel_coeff: f32,
    amount: f32,
    freq_hz: f32,
    sib_env: f32,
    full_env: f32,
    gain: f32,
}

impl DeEsser {
    pub fn new(sample_rate: f32) -> Self {
        let sr = sanitize_sample_rate(sample_rate);
        let cfg = DeEsserConfig::default();
        let mut d = Self {
            sample_rate: sr,
            cfg,
            initialized: false,
            sidechain_bp: StereoBiquad::default(),
            att_coeff: 0.0,
            rel_coeff: 0.0,
            amount: cfg.amount,
            freq_hz: cfg.freq_hz,
            sib_env: 0.0,
            full_env: 0.0,
            gain: 1.0,
        };
        d.recompute_coeffs(false);
        d.initialized = true;
        d
    }

    fn recompute_coeffs(&mut self, smooth: bool) {
        let sr = self.sample_rate;
        self.att_coeff = time_ms_to_coeff(1.5, sr);
        self.rel_coeff = time_ms_to_coeff(40.0, sr);
        self.amount = sanitize_finite(self.cfg.amount, 0.45).clamp(0.0, 1.0);
        self.freq_hz = sanitize_finite(self.cfg.freq_hz, 6200.0).clamp(3500.0, 10_000.0);
        let ramp = if smooth {
            (0.002 * sr).round().clamp(16.0, 256.0) as u32
        } else {
            0
        };
        // Constant-0dB-peak Band-Pass: H_BP(e^{j*w0}) == +1 (0° phase shift), so
        // low + g * sibilant = x - (1 - g) * sibilant strictly attenuates (<= 1.0 everywhere)
        // and equals exact gain `g` at `freq_hz`.
        self.sidechain_bp
            .set_band_pass_constant_peak(self.freq_hz, 1.2, sr, ramp);
    }

    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        let sr = sanitize_sample_rate(sample_rate);
        if (sr - self.sample_rate).abs() < 1e-3 && self.initialized {
            return;
        }
        self.sample_rate = sr;
        self.recompute_coeffs(false);
        self.initialized = true;
    }

    pub fn reset(&mut self) {
        self.sidechain_bp.reset();
        self.sib_env = 0.0;
        self.full_env = 0.0;
        self.gain = 1.0;
    }

    pub fn update_config(&mut self, cfg: DeEsserConfig) {
        if self.initialized && self.cfg == cfg {
            return;
        }
        let was_enabled = self.cfg.enabled;
        let re_enabled = !was_enabled && cfg.enabled;
        self.cfg = cfg;
        self.recompute_coeffs(self.initialized && was_enabled && cfg.enabled);
        self.initialized = true;
        if re_enabled {
            self.reset();
        }
    }

    #[inline(always)]
    pub fn process_mono(&mut self, x: f32) -> f32 {
        let x = if x.is_finite() { x } else { 0.0 };
        if !self.cfg.enabled || self.amount <= 0.001 {
            return x;
        }
        let sibilant = self.sidechain_bp.process_mono(x);

        let s_abs = sibilant.abs();
        let sc = if s_abs > self.sib_env {
            self.att_coeff
        } else {
            self.rel_coeff
        };
        self.sib_env = flush_denormal(sc * self.sib_env + (1.0 - sc) * s_abs);

        let f_abs = x.abs();
        let fc = if f_abs > self.full_env {
            self.att_coeff
        } else {
            self.rel_coeff
        };
        self.full_env = flush_denormal(fc * self.full_env + (1.0 - fc) * f_abs);

        let ratio = self.sib_env / (self.full_env + 1e-4);
        let excess = (ratio - 0.35).max(0.0);
        let target_gain = (1.0 - excess * self.amount * 1.8).clamp(0.25, 1.0);

        if !self.gain.is_finite() {
            self.gain = 1.0;
        }
        // Fast attack (1.5 ms) to catch sharp 'S'/'T' onset, smooth release (40 ms)
        let gc = if target_gain < self.gain {
            self.att_coeff
        } else {
            self.rel_coeff
        };
        self.gain = (gc * self.gain + (1.0 - gc) * target_gain).clamp(0.25, 1.0);

        // Attenuate the phase-aligned sibilant band while preserving body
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
    initialized: bool,
    rms_coeff: f32,
    att_coeff: f32,
    rel_coeff: f32,
    intensity: f32,
    target_db: f32,
    max_boost_db: f32,
    rms_sq: f32,
    current_gain_db: f32,
}

impl SmartVolume {
    pub fn new(sample_rate: f32) -> Self {
        let sr = sanitize_sample_rate(sample_rate);
        let cfg = SmartVolumeConfig::default();
        let mut sv = Self {
            sample_rate: sr,
            cfg,
            initialized: false,
            rms_coeff: 0.0,
            att_coeff: 0.0,
            rel_coeff: 0.0,
            intensity: cfg.intensity,
            target_db: cfg.target_db,
            max_boost_db: cfg.max_boost_db,
            rms_sq: 0.0,
            current_gain_db: 0.0,
        };
        sv.recompute_coeffs();
        sv.initialized = true;
        sv
    }

    fn recompute_coeffs(&mut self) {
        let sr = self.sample_rate;
        self.rms_coeff = time_ms_to_coeff(60.0, sr);
        self.att_coeff = time_ms_to_coeff(15.0, sr);
        self.rel_coeff = time_ms_to_coeff(250.0, sr);
        self.intensity = sanitize_finite(self.cfg.intensity, 0.5).clamp(0.0, 1.0);
        self.target_db = sanitize_finite(self.cfg.target_db, -18.0).clamp(-48.0, -3.0);
        self.max_boost_db = sanitize_finite(self.cfg.max_boost_db, 10.0).clamp(0.0, 18.0);
    }

    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        let sr = sanitize_sample_rate(sample_rate);
        if (sr - self.sample_rate).abs() < 1e-3 && self.initialized {
            return;
        }
        self.sample_rate = sr;
        self.recompute_coeffs();
        self.initialized = true;
    }

    pub fn reset(&mut self) {
        self.rms_sq = 0.0;
        self.current_gain_db = 0.0;
    }

    pub fn update_config(&mut self, cfg: SmartVolumeConfig) {
        if self.initialized && self.cfg == cfg {
            return;
        }
        let re_enabled = !self.cfg.enabled && cfg.enabled;
        self.cfg = cfg;
        self.recompute_coeffs();
        self.initialized = true;
        if re_enabled {
            self.reset();
        }
    }

    #[inline(always)]
    pub fn process_stereo(&mut self, l: f32, r: f32) -> (f32, f32) {
        let l = if l.is_finite() { l } else { 0.0 };
        let r = if r.is_finite() { r } else { 0.0 };
        if !self.cfg.enabled || self.intensity <= 0.001 {
            return (l, r);
        }
        let energy = 0.5 * (l * l + r * r);
        self.rms_sq =
            flush_denormal(self.rms_coeff * self.rms_sq + (1.0 - self.rms_coeff) * energy);
        let rms = self.rms_sq.max(0.0).sqrt();
        let rms_db = linear_to_db(rms);

        // Smoothstep ramp over [-65 dB, -45 dB] avoids pumping surges at the silence threshold
        let desired_gain_db = if rms_db <= -65.0 {
            0.0
        } else {
            let delta = (self.target_db - rms_db) * self.intensity;
            let clamped = delta.clamp(-14.0, self.max_boost_db);
            if clamped > 0.0 && rms_db < -45.0 {
                let t = ((rms_db + 65.0) / 20.0).clamp(0.0, 1.0);
                let smooth_t = t * t * (3.0 - 2.0 * t);
                clamped * smooth_t
            } else {
                clamped
            }
        };

        if !self.current_gain_db.is_finite() {
            self.current_gain_db = 0.0;
        }
        let smooth = if desired_gain_db < self.current_gain_db {
            self.att_coeff
        } else {
            self.rel_coeff
        };
        self.current_gain_db =
            flush_denormal(smooth * self.current_gain_db + (1.0 - smooth) * desired_gain_db);
        let g = db_to_linear(self.current_gain_db);
        (l * g, r * g)
    }
}
