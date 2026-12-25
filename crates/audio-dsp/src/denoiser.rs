use crate::biquad::{
    flush_denormal, sanitize_finite, sanitize_sample_rate, BiquadParams, FilterType, StereoBiquad,
    DEFAULT_SAMPLE_RATE,
};
use crate::dynamics::time_ms_to_coeff;
use nnnoiseless::DenoiseState;
use serde::{Deserialize, Serialize};
#[cfg(feature = "deepfilternet")]
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

/// RNNoise native frame size: 480 samples (10 ms @ 48 kHz).
pub const RNNOISE_FRAME_SIZE: usize = DenoiseState::FRAME_SIZE;

/// Scale factor between normalized f32 PCM (-1.0..1.0) and RNNoise's 16-bit float range.
const RNNOISE_SCALE: f32 = 32768.0;

/// Power-of-two circular FIFO size for resampled 48 kHz output staging.
const RESAMPLE_FIFO_CAP: usize = 4096;
const RESAMPLE_FIFO_MASK: usize = RESAMPLE_FIFO_CAP - 1;

/// Selectable AI Noise Cancellation engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiNoiseModel {
    /// Ultra-lightweight pure-Rust RNNoise (<1% CPU, 10 ms frame).
    #[default]
    RnNoise,
    /// Stronger full-band 48 kHz DeepFilterNet3 (or high-aggression ClearCast Pro fallback
    /// when built without the `deepfilternet` Cargo feature).
    DeepFilterNet3,
}

impl AiNoiseModel {
    pub fn label(&self) -> &'static str {
        match self {
            AiNoiseModel::RnNoise => "RNNoise (Fast)",
            AiNoiseModel::DeepFilterNet3 => "DeepFilterNet3 (Strong)",
        }
    }
}

/// Returns true when this binary was compiled with embedded DeepFilterNet3 (`deep_filter_rt`) weights.
pub const fn has_native_deepfilternet() -> bool {
    cfg!(feature = "deepfilternet")
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiNoiseCancelConfig {
    pub enabled: bool,
    /// Suppression strength 0.0 (Min) ..= 1.0 (Max)
    pub strength: f32,
    /// Active AI denoiser model (defaults to RNNoise for backwards compatibility)
    #[serde(default)]
    pub model: AiNoiseModel,
}

impl Default for AiNoiseCancelConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            strength: 0.80,
            model: AiNoiseModel::RnNoise,
        }
    }
}

/// Pluggable AI Denoiser trait (pure-Rust RNNoise + voice-safe smooth neural gate).
pub trait Denoiser: Send {
    /// Processes a block of mono f32 samples (-1.0..1.0) in-place and returns latest VAD probability (0..1).
    fn process_block(&mut self, samples: &mut [f32], strength: f32) -> f32;
    fn reset(&mut self);
}

#[inline(always)]
fn catmull_rom(h: [f32; 4], t: f32) -> f32 {
    let c0 = h[1];
    let c1 = 0.5 * (h[2] - h[0]);
    let c2 = h[0] - 2.5 * h[1] + 2.0 * h[2] - 0.5 * h[3];
    let c3 = 0.5 * (h[3] - h[0]) + 1.5 * (h[1] - h[2]);
    ((c3 * t + c2) * t + c1) * t + c0
}

/// Zero-allocation streaming mono resampler between an arbitrary device sample rate
/// and the neural denoiser's native 48 kHz rate. Bypassed cleanly when already at 48 kHz.
struct MonoResampler48k {
    sample_rate: f32,
    active: bool,
    needs_lpf: bool,
    ratio_in: f64,  // sr / 48_000.0
    ratio_out: f64, // 48_000.0 / sr
    aa_lp1: StereoBiquad,
    aa_lp2: StereoBiquad,
    ai_lp1: StereoBiquad,
    ai_lp2: StereoBiquad,
    in_hist: [f32; 4],
    phase_in: f64,
    out_fifo: [f32; RESAMPLE_FIFO_CAP],
    fifo_read: usize,
    fifo_write: usize,
    fifo_len: usize,
    out_hist: [f32; 4],
    phase_out: f64,
}

impl MonoResampler48k {
    fn new(sample_rate: f32) -> Self {
        let mut r = Self {
            sample_rate: DEFAULT_SAMPLE_RATE,
            active: false,
            needs_lpf: false,
            ratio_in: 1.0,
            ratio_out: 1.0,
            aa_lp1: StereoBiquad::default(),
            aa_lp2: StereoBiquad::default(),
            ai_lp1: StereoBiquad::default(),
            ai_lp2: StereoBiquad::default(),
            in_hist: [0.0; 4],
            phase_in: 0.0,
            out_fifo: [0.0; RESAMPLE_FIFO_CAP],
            fifo_read: 0,
            fifo_write: 0,
            fifo_len: 0,
            out_hist: [0.0; 4],
            phase_out: 0.0,
        };
        r.set_sample_rate(sample_rate);
        r
    }

    fn set_sample_rate(&mut self, sample_rate: f32) {
        let sr = sanitize_sample_rate(sample_rate);
        self.sample_rate = sr;
        self.active = (sr - DEFAULT_SAMPLE_RATE).abs() >= 1.0;
        self.needs_lpf = sr > DEFAULT_SAMPLE_RATE + 1.0;
        self.ratio_in = sr as f64 / DEFAULT_SAMPLE_RATE as f64;
        self.ratio_out = DEFAULT_SAMPLE_RATE as f64 / sr as f64;

        if self.needs_lpf {
            // 4th-order Butterworth anti-aliasing / anti-imaging filter at 21 kHz
            let p1 = BiquadParams {
                enabled: true,
                filter_type: FilterType::LowPass,
                freq_hz: 21_000.0,
                gain_db: 0.0,
                q: 0.541_196_1,
            };
            let p2 = BiquadParams {
                enabled: true,
                filter_type: FilterType::LowPass,
                freq_hz: 21_000.0,
                gain_db: 0.0,
                q: 1.306_563,
            };
            self.aa_lp1.set_from_params(p1, sr, 0);
            self.aa_lp2.set_from_params(p2, sr, 0);
            self.ai_lp1.set_from_params(p1, sr, 0);
            self.ai_lp2.set_from_params(p2, sr, 0);
        }
        self.reset();
    }

    fn reset(&mut self) {
        self.aa_lp1.reset();
        self.aa_lp2.reset();
        self.ai_lp1.reset();
        self.ai_lp2.reset();
        self.in_hist = [0.0; 4];
        self.phase_in = 0.0;
        self.out_fifo.fill(0.0);
        self.fifo_read = 0;
        self.fifo_write = 0;
        self.fifo_len = 0;
        self.out_hist = [0.0; 4];
        self.phase_out = 0.0;
        if self.active {
            // Pre-prime 1 frame (480 samples @ 48 kHz) so sub-10 ms device callbacks never underrun
            for _ in 0..RNNOISE_FRAME_SIZE {
                self.push_48k_out(0.0);
            }
        }
    }

    #[inline(always)]
    fn push_48k_out(&mut self, s: f32) {
        if self.fifo_len >= RESAMPLE_FIFO_CAP - 1 {
            // Drop oldest sample to prevent overflow
            self.fifo_read = (self.fifo_read + 1) & RESAMPLE_FIFO_MASK;
            self.fifo_len -= 1;
        }
        self.out_fifo[self.fifo_write] = s;
        self.fifo_write = (self.fifo_write + 1) & RESAMPLE_FIFO_MASK;
        self.fifo_len += 1;
    }

    #[inline(always)]
    fn pop_48k_out(&mut self) -> f32 {
        if self.fifo_len == 0 {
            return 0.0;
        }
        let s = self.out_fifo[self.fifo_read];
        self.fifo_read = (self.fifo_read + 1) & RESAMPLE_FIFO_MASK;
        self.fifo_len -= 1;
        s
    }

    /// Feeds one device-rate input sample and invokes `emit_48k` for each produced 48 kHz sample.
    #[inline(always)]
    fn push_device_sample<F: FnMut(f32)>(&mut self, raw: f32, mut emit_48k: F) {
        let mut x = if raw.is_finite() { raw } else { 0.0 };
        if self.needs_lpf {
            x = self.aa_lp2.process_mono(self.aa_lp1.process_mono(x));
        }
        self.in_hist[0] = self.in_hist[1];
        self.in_hist[1] = self.in_hist[2];
        self.in_hist[2] = self.in_hist[3];
        self.in_hist[3] = x;

        while self.phase_in < 1.0 {
            let s48 = catmull_rom(self.in_hist, self.phase_in as f32);
            emit_48k(if s48.is_finite() { s48 } else { 0.0 });
            self.phase_in += self.ratio_in;
        }
        self.phase_in -= 1.0;
    }

    /// Produces one device-rate output sample from the 48 kHz output FIFO.
    #[inline(always)]
    fn pull_device_sample(&mut self) -> f32 {
        while self.phase_out >= 1.0 {
            self.out_hist[0] = self.out_hist[1];
            self.out_hist[1] = self.out_hist[2];
            self.out_hist[2] = self.out_hist[3];
            self.out_hist[3] = self.pop_48k_out();
            self.phase_out -= 1.0;
        }
        let mut y = catmull_rom(self.out_hist, self.phase_out as f32);
        self.phase_out += self.ratio_out;
        if self.needs_lpf {
            y = self.ai_lp2.process_mono(self.ai_lp1.process_mono(y));
        }
        if y.is_finite() {
            y.clamp(-1.0, 1.0)
        } else {
            0.0
        }
    }
}

/// Voice-safe post-VAD smooth neural gate operating strictly in the 48 kHz / 10 ms frame domain.
#[derive(Debug, Clone, Copy)]
struct NeuralVoiceGate {
    vad_smooth: f32,
    voice_open: bool,
    confirm_frames: u8,
    hold_frames: u8,
    gate_env: f32,
    att_coeff: f32,
    rel_coeff: f32,
}

impl NeuralVoiceGate {
    fn new() -> Self {
        Self {
            vad_smooth: 0.0,
            voice_open: false,
            confirm_frames: 0,
            hold_frames: 0,
            gate_env: 0.0,
            att_coeff: time_ms_to_coeff(5.0, DEFAULT_SAMPLE_RATE),
            rel_coeff: time_ms_to_coeff(130.0, DEFAULT_SAMPLE_RATE),
        }
    }

    fn reset(&mut self) {
        self.vad_smooth = 0.0;
        self.voice_open = false;
        self.confirm_frames = 0;
        self.hold_frames = 0;
        self.gate_env = 0.0;
    }

    fn update_frame(
        &mut self,
        vad: f32,
        frame_rms: f32,
        is_isolated_click: bool,
        strength: f32,
        strong_mode: bool,
    ) -> f32 {
        let vad = if vad.is_finite() {
            vad.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.vad_smooth = flush_denormal(self.vad_smooth * 0.55 + vad * 0.45);

        let extra_vad = if strong_mode { 0.06 } else { 0.0 };
        let vad_open_thresh = (0.14 + strength * 0.24 + extra_vad).clamp(0.14, 0.55);
        let vad_keep_thresh = (vad_open_thresh * 0.45).max(0.08);
        let rms_scale = if strong_mode { 1.25 } else { 1.0 };
        let rms_floor = if strength > 0.50 {
            let t = (strength - 0.50) / 0.50;
            (0.002 + t * 0.006) * rms_scale
        } else {
            0.001 * rms_scale
        };

        let frame_is_speech =
            vad >= vad_open_thresh && frame_rms >= rms_floor && !is_isolated_click;
        let frame_keeps_speech = (vad >= vad_keep_thresh || self.vad_smooth >= vad_keep_thresh)
            && frame_rms >= rms_floor * 0.35;

        let required_confirm: u8 = if strength >= 0.60 { 2 } else { 1 };

        if !self.voice_open {
            if frame_is_speech {
                self.confirm_frames = self.confirm_frames.saturating_add(1);
                if self.confirm_frames >= required_confirm {
                    self.voice_open = true;
                    self.hold_frames = 26; // 260 ms natural speech hold @ 10 ms/frame
                }
            } else {
                self.confirm_frames = 0;
            }
        } else if frame_keeps_speech {
            self.hold_frames = 26;
        } else if self.hold_frames > 0 {
            self.hold_frames -= 1;
        } else {
            self.voice_open = false;
            self.confirm_frames = 0;
        }

        let min_floor = if strong_mode { 0.00056 } else { 0.0018 }; // -65 dB vs -55 dB
        let closed_floor = if strength <= 0.40 {
            1.0
        } else {
            let t = ((strength - 0.40) / 0.60).clamp(0.0, 1.0);
            (1.0 - t).powf(2.4).max(min_floor)
        };
        if self.voice_open {
            1.0
        } else {
            closed_floor
        }
    }

    #[inline(always)]
    fn step_sample(&mut self, target_gate: f32) -> f32 {
        let c = if target_gate > self.gate_env {
            self.att_coeff
        } else {
            self.rel_coeff
        };
        self.gate_env = flush_denormal(c * self.gate_env + (1.0 - c) * target_gate).clamp(0.0, 1.0);
        self.gate_env
    }
}

struct FrameAnalysis {
    vad: f32,
    frame_rms: f32,
    is_isolated_click: bool,
}

/// Studio-clean pure-Rust RNNoise denoiser (`nnnoiseless`):
/// - Native 48 kHz single-pass neural RNNoise with automatic zero-alloc resampling for non-48 kHz endpoints
/// - Exact 480-sample dry-path latency alignment (zero dry/wet comb filtering)
/// - `ring_out_pending`-tracked framing (never drops or duplicates frames across mixed block sizes)
/// - Voice-safe post-VAD smooth gate (supports linked stereo gating in `ChannelDspChain`)
pub struct RnNoiseDenoiser {
    sample_rate: f32,
    state: Box<DenoiseState<'static>>,
    in_buf: [f32; RNNOISE_FRAME_SIZE],
    out_buf: [f32; RNNOISE_FRAME_SIZE],
    ring_in: [f32; RNNOISE_FRAME_SIZE],
    ring_out: [f32; RNNOISE_FRAME_SIZE],
    /// Exact 1-frame (480-sample) dry delay line matching RNNoise's 50% overlap-add STFT latency.
    dry_delay: [f32; RNNOISE_FRAME_SIZE],
    pos: usize,
    ring_out_pending: bool,

    // Band analyzers operating at 48 kHz ONLY while silent to distinguish HF clicks from speech onset
    vocal_lp: StereoBiquad,
    click_hp: StereoBiquad,

    // Smooth neural voice gate state
    last_vad: f32,
    gate: NeuralVoiceGate,

    // Zero-alloc resampler for non-48 kHz sample rates
    resampler: MonoResampler48k,
}

impl RnNoiseDenoiser {
    pub fn new() -> Self {
        Self::new_with_sample_rate(DEFAULT_SAMPLE_RATE)
    }

    pub fn new_with_sample_rate(sample_rate: f32) -> Self {
        let sr = sanitize_sample_rate(sample_rate);
        let mut vocal_lp = StereoBiquad::default();
        vocal_lp.set_from_params(
            BiquadParams {
                enabled: true,
                filter_type: FilterType::LowPass,
                freq_hz: 700.0,
                gain_db: 0.0,
                q: 0.707,
            },
            DEFAULT_SAMPLE_RATE,
            0,
        );
        let mut click_hp = StereoBiquad::default();
        click_hp.set_from_params(
            BiquadParams {
                enabled: true,
                filter_type: FilterType::HighPass,
                freq_hz: 2600.0,
                gain_db: 0.0,
                q: 0.707,
            },
            DEFAULT_SAMPLE_RATE,
            0,
        );

        Self {
            sample_rate: sr,
            state: DenoiseState::new(),
            in_buf: [0.0; RNNOISE_FRAME_SIZE],
            out_buf: [0.0; RNNOISE_FRAME_SIZE],
            ring_in: [0.0; RNNOISE_FRAME_SIZE],
            ring_out: [0.0; RNNOISE_FRAME_SIZE],
            dry_delay: [0.0; RNNOISE_FRAME_SIZE],
            pos: 0,
            ring_out_pending: false,
            vocal_lp,
            click_hp,
            last_vad: 0.0,
            gate: NeuralVoiceGate::new(),
            resampler: MonoResampler48k::new(sr),
        }
    }

    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        let sr = sanitize_sample_rate(sample_rate);
        if (sr - self.sample_rate).abs() < 1e-3 {
            return;
        }
        self.sample_rate = sr;
        self.resampler.set_sample_rate(sr);
        self.reset_runtime_rt();
    }

    pub fn last_vad(&self) -> f32 {
        self.last_vad
    }

    /// Zero-allocation RT-safe state reset (clears rings/filters/gate and flushes RNN state in-place).
    pub(crate) fn reset_runtime_rt(&mut self) {
        self.in_buf.fill(0.0);
        self.out_buf.fill(0.0);
        // Flush internal RNNoise overlap-add & GRU memory without heap reallocation
        for _ in 0..3 {
            let _ = self.state.process_frame(&mut self.out_buf, &self.in_buf);
        }
        self.out_buf.fill(0.0);
        self.ring_in.fill(0.0);
        self.ring_out.fill(0.0);
        self.dry_delay.fill(0.0);
        self.pos = 0;
        self.ring_out_pending = false;
        self.vocal_lp.reset();
        self.click_hp.reset();
        self.last_vad = 0.0;
        self.gate.reset();
        self.resampler.reset();
    }

    /// Runs RNNoise neural inference + spectral click analysis on `self.ring_in` without applying gate yet.
    fn analyze_and_denoise_frame(&mut self, strength: f32, gate_is_open: bool) -> FrameAnalysis {
        let mut sum_sq = 0.0_f32;
        let mut lf_sq = 0.0_f32;
        let mut hf_sq = 0.0_f32;

        for i in 0..RNNOISE_FRAME_SIZE {
            let raw = self.ring_in[i];
            let s = if raw.is_finite() { raw } else { 0.0 };
            self.ring_in[i] = s;
            sum_sq += s * s;
            let lf = self.vocal_lp.process_mono(s);
            let hf = self.click_hp.process_mono(s);
            lf_sq += lf * lf;
            hf_sq += hf * hf;
            self.in_buf[i] = (s * RNNOISE_SCALE).clamp(-32768.0, 32767.0);
        }

        let vad_raw = self.state.process_frame(&mut self.out_buf, &self.in_buf);
        let vad = if vad_raw.is_finite() {
            vad_raw.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.last_vad = vad;

        let n = RNNOISE_FRAME_SIZE as f32;
        let frame_rms = (sum_sq / n).max(0.0).sqrt();
        let lf_rms = (lf_sq / n).max(0.0).sqrt();
        let hf_rms = (hf_sq / n).max(0.0).sqrt();

        let is_isolated_click =
            !gate_is_open && strength > 0.40 && (hf_rms / (lf_rms + 1e-5)) > 2.4 && lf_rms < 0.018;

        FrameAnalysis {
            vad,
            frame_rms,
            is_isolated_click,
        }
    }

    fn blend_frame_with_gate(&mut self, strength: f32, target_gate: f32) {
        let wet_mix = (strength * 1.15).clamp(0.0, 1.0);
        for i in 0..RNNOISE_FRAME_SIZE {
            let g = self.gate.step_sample(target_gate);
            let clean = self.out_buf[i] / RNNOISE_SCALE;
            let denoised = if clean.is_finite() { clean * g } else { 0.0 };
            let dry = self.dry_delay[i];
            let mixed = dry * (1.0 - wet_mix) + denoised * wet_mix;
            self.ring_out[i] = if mixed.is_finite() {
                mixed.clamp(-1.0, 1.0)
            } else {
                0.0
            };
        }
        self.dry_delay.copy_from_slice(&self.ring_in);
    }

    fn run_frame(&mut self, strength: f32, strong_mode: bool) {
        let strength = sanitize_finite(strength, 0.8).clamp(0.0, 1.0);
        let analysis = self.analyze_and_denoise_frame(strength, self.gate.voice_open);
        let target_gate = self.gate.update_frame(
            analysis.vad,
            analysis.frame_rms,
            analysis.is_isolated_click,
            strength,
            strong_mode,
        );
        self.blend_frame_with_gate(strength, target_gate);
    }

    fn process_block_48k(&mut self, samples: &mut [f32], strength: f32, strong_mode: bool) -> f32 {
        let strength = sanitize_finite(strength, 0.8).clamp(0.0, 1.0);
        let mut offset = 0;

        // Zero-extra-latency fast path ONLY when ring is aligned and has no pending buffered output.
        if self.pos == 0 && !self.ring_out_pending && samples.len() >= RNNOISE_FRAME_SIZE {
            while offset + RNNOISE_FRAME_SIZE <= samples.len() {
                let chunk = &mut samples[offset..offset + RNNOISE_FRAME_SIZE];
                self.ring_in.copy_from_slice(chunk);
                self.run_frame(strength, strong_mode);
                chunk.copy_from_slice(&self.ring_out);
                offset += RNNOISE_FRAME_SIZE;
            }
            if offset == samples.len() {
                return self.last_vad;
            }
            // Entering streaming mode for the trailing partial chunk: never replay consumed ring_out!
            self.ring_out.fill(0.0);
        }

        // General streaming path: strictly preserves sample order with zero drops or duplicates.
        for sample in &mut samples[offset..] {
            let out_sample = if self.ring_out_pending {
                self.ring_out[self.pos]
            } else {
                0.0
            };
            self.ring_in[self.pos] = if sample.is_finite() { *sample } else { 0.0 };
            *sample = out_sample;
            self.pos += 1;
            if self.pos >= RNNOISE_FRAME_SIZE {
                self.pos = 0;
                self.run_frame(strength, strong_mode);
                self.ring_out_pending = true;
            }
        }
        self.last_vad
    }

    fn process_block_internal(
        &mut self,
        samples: &mut [f32],
        strength: f32,
        strong_mode: bool,
    ) -> f32 {
        let strength = sanitize_finite(strength, 0.8).clamp(0.0, 1.0);
        if !self.resampler.active {
            return self.process_block_48k(samples, strength, strong_mode);
        }

        // Non-48 kHz streaming path: resample -> 48 kHz RNNoise -> resample back to device rate.
        for s in samples.iter_mut() {
            let in_s = *s;
            let mut staged = [0.0_f32; 8];
            let mut n = 0usize;
            self.resampler.push_device_sample(in_s, |s48| {
                if n < staged.len() {
                    staged[n] = s48;
                    n += 1;
                }
            });
            for &s48 in &staged[..n] {
                self.ring_in[self.pos] = s48;
                self.pos += 1;
                if self.pos >= RNNOISE_FRAME_SIZE {
                    self.pos = 0;
                    self.run_frame(strength, strong_mode);
                    for &out48 in &self.ring_out {
                        self.resampler.push_48k_out(out48);
                    }
                }
            }
            *s = self.resampler.pull_device_sample();
        }

        self.last_vad
    }

    /// Processes a linked stereo pair so both channels share one post-VAD neural gate envelope,
    /// eliminating asymmetric left/right stereo pumping on panned Chat audio.
    fn process_stereo_pair_48k(
        left: &mut Self,
        right: &mut Self,
        samples_l: &mut [f32],
        samples_r: &mut [f32],
        strength: f32,
        strong_mode: bool,
    ) -> f32 {
        let len = samples_l.len().min(samples_r.len());
        let strength = sanitize_finite(strength, 0.8).clamp(0.0, 1.0);
        let wet_mix = (strength * 1.15).clamp(0.0, 1.0);

        let run_linked_frame = |l: &mut Self, r: &mut Self| {
            let open = l.gate.voice_open;
            let al = l.analyze_and_denoise_frame(strength, open);
            let ar = r.analyze_and_denoise_frame(strength, open);
            let vad = al.vad.max(ar.vad);
            let rms = al.frame_rms.max(ar.frame_rms);
            let is_click = al.is_isolated_click && ar.is_isolated_click;
            let target_gate = l
                .gate
                .update_frame(vad, rms, is_click, strength, strong_mode);

            for i in 0..RNNOISE_FRAME_SIZE {
                let g = l.gate.step_sample(target_gate);

                let clean_l = l.out_buf[i] / RNNOISE_SCALE;
                let den_l = if clean_l.is_finite() {
                    clean_l * g
                } else {
                    0.0
                };
                let mix_l = l.dry_delay[i] * (1.0 - wet_mix) + den_l * wet_mix;
                l.ring_out[i] = if mix_l.is_finite() {
                    mix_l.clamp(-1.0, 1.0)
                } else {
                    0.0
                };

                let clean_r = r.out_buf[i] / RNNOISE_SCALE;
                let den_r = if clean_r.is_finite() {
                    clean_r * g
                } else {
                    0.0
                };
                let mix_r = r.dry_delay[i] * (1.0 - wet_mix) + den_r * wet_mix;
                r.ring_out[i] = if mix_r.is_finite() {
                    mix_r.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
            }
            l.dry_delay.copy_from_slice(&l.ring_in);
            r.dry_delay.copy_from_slice(&r.ring_in);
            r.gate = l.gate;
        };

        let mut offset = 0;
        if left.pos == 0
            && right.pos == 0
            && !left.ring_out_pending
            && !right.ring_out_pending
            && len >= RNNOISE_FRAME_SIZE
        {
            while offset + RNNOISE_FRAME_SIZE <= len {
                left.ring_in
                    .copy_from_slice(&samples_l[offset..offset + RNNOISE_FRAME_SIZE]);
                right
                    .ring_in
                    .copy_from_slice(&samples_r[offset..offset + RNNOISE_FRAME_SIZE]);
                run_linked_frame(left, right);
                samples_l[offset..offset + RNNOISE_FRAME_SIZE].copy_from_slice(&left.ring_out);
                samples_r[offset..offset + RNNOISE_FRAME_SIZE].copy_from_slice(&right.ring_out);
                offset += RNNOISE_FRAME_SIZE;
            }
            if offset == len {
                return left.last_vad.max(right.last_vad);
            }
            left.ring_out.fill(0.0);
            right.ring_out.fill(0.0);
        }

        // Keep positions aligned for linked stereo streaming
        if left.pos != right.pos {
            right.pos = left.pos;
            right.ring_out_pending = left.ring_out_pending;
        }
        for i in offset..len {
            let out_l = if left.ring_out_pending {
                left.ring_out[left.pos]
            } else {
                0.0
            };
            let out_r = if right.ring_out_pending {
                right.ring_out[right.pos]
            } else {
                0.0
            };
            left.ring_in[left.pos] = if samples_l[i].is_finite() {
                samples_l[i]
            } else {
                0.0
            };
            right.ring_in[right.pos] = if samples_r[i].is_finite() {
                samples_r[i]
            } else {
                0.0
            };
            samples_l[i] = out_l;
            samples_r[i] = out_r;
            left.pos += 1;
            right.pos += 1;
            if left.pos >= RNNOISE_FRAME_SIZE {
                left.pos = 0;
                right.pos = 0;
                run_linked_frame(left, right);
                left.ring_out_pending = true;
                right.ring_out_pending = true;
            }
        }

        left.last_vad.max(right.last_vad)
    }

    fn process_stereo_pair(
        left: &mut Self,
        right: &mut Self,
        samples_l: &mut [f32],
        samples_r: &mut [f32],
        strength: f32,
        strong_mode: bool,
    ) -> f32 {
        if !left.resampler.active && !right.resampler.active {
            return Self::process_stereo_pair_48k(
                left,
                right,
                samples_l,
                samples_r,
                strength,
                strong_mode,
            );
        }
        // Non-48 kHz linked stereo: resample L and R identically into 48 kHz frames and share gate
        let len = samples_l.len().min(samples_r.len());
        let strength = sanitize_finite(strength, 0.8).clamp(0.0, 1.0);
        let wet_mix = (strength * 1.15).clamp(0.0, 1.0);
        if left.pos != right.pos {
            right.pos = left.pos;
        }
        for i in 0..len {
            let in_l = samples_l[i];
            let in_r = samples_r[i];
            let mut l_buf = [0.0_f32; 8];
            let mut r_buf = [0.0_f32; 8];
            let mut nl = 0usize;
            let mut nr = 0usize;
            left.resampler.push_device_sample(in_l, |s48| {
                if nl < l_buf.len() {
                    l_buf[nl] = s48;
                    nl += 1;
                }
            });
            right.resampler.push_device_sample(in_r, |s48| {
                if nr < r_buf.len() {
                    r_buf[nr] = s48;
                    nr += 1;
                }
            });
            let count = nl.min(nr);
            for k in 0..count {
                left.ring_in[left.pos] = l_buf[k];
                right.ring_in[right.pos] = r_buf[k];
                left.pos += 1;
                right.pos += 1;
                if left.pos >= RNNOISE_FRAME_SIZE {
                    left.pos = 0;
                    right.pos = 0;
                    let open = left.gate.voice_open;
                    let al = left.analyze_and_denoise_frame(strength, open);
                    let ar = right.analyze_and_denoise_frame(strength, open);
                    let target_gate = left.gate.update_frame(
                        al.vad.max(ar.vad),
                        al.frame_rms.max(ar.frame_rms),
                        al.is_isolated_click && ar.is_isolated_click,
                        strength,
                        strong_mode,
                    );
                    for j in 0..RNNOISE_FRAME_SIZE {
                        let g = left.gate.step_sample(target_gate);
                        let cl = left.out_buf[j] / RNNOISE_SCALE;
                        let dl = if cl.is_finite() { cl * g } else { 0.0 };
                        let ml = left.dry_delay[j] * (1.0 - wet_mix) + dl * wet_mix;
                        left.resampler.push_48k_out(if ml.is_finite() {
                            ml.clamp(-1.0, 1.0)
                        } else {
                            0.0
                        });

                        let cr = right.out_buf[j] / RNNOISE_SCALE;
                        let dr = if cr.is_finite() { cr * g } else { 0.0 };
                        let mr = right.dry_delay[j] * (1.0 - wet_mix) + dr * wet_mix;
                        right.resampler.push_48k_out(if mr.is_finite() {
                            mr.clamp(-1.0, 1.0)
                        } else {
                            0.0
                        });
                    }
                    left.dry_delay.copy_from_slice(&left.ring_in);
                    right.dry_delay.copy_from_slice(&right.ring_in);
                    right.gate = left.gate;
                }
            }
            samples_l[i] = left.resampler.pull_device_sample();
            samples_r[i] = right.resampler.pull_device_sample();
        }
        left.last_vad.max(right.last_vad)
    }
}

impl Default for RnNoiseDenoiser {
    fn default() -> Self {
        Self::new()
    }
}

impl Denoiser for RnNoiseDenoiser {
    fn process_block(&mut self, samples: &mut [f32], strength: f32) -> f32 {
        self.process_block_internal(samples, strength, false)
    }

    fn reset(&mut self) {
        self.state = DenoiseState::new();
        self.in_buf.fill(0.0);
        self.out_buf.fill(0.0);
        self.ring_in.fill(0.0);
        self.ring_out.fill(0.0);
        self.dry_delay.fill(0.0);
        self.pos = 0;
        self.ring_out_pending = false;
        self.vocal_lp.reset();
        self.click_hp.reset();
        self.last_vad = 0.0;
        self.gate.reset();
        self.resampler.reset();
    }
}

/// Optional embedded DeepFilterNet3 engine (`deep_filter_rt` via pure-Rust `tract`),
/// sized dynamically to `df.hop_size` with 3-hop latency-aligned dry delay and in-place reset.
#[cfg(feature = "deepfilternet")]
struct DeepFilterEngine {
    df: deep_filter_rt::tract::DfTract,
    hop_size: usize,
    in_arr: ndarray::Array2<f32>,
    out_arr: ndarray::Array2<f32>,
    ring_in: Vec<f32>,
    ring_out: Vec<f32>,
    dry_delay: Vec<f32>,
    dry_pos: usize,
    pos: usize,
    ring_out_pending: bool,
    last_vad: f32,
    resampler: MonoResampler48k,
}

#[cfg(feature = "deepfilternet")]
impl DeepFilterEngine {
    fn new(sample_rate: f32) -> Self {
        let df = deep_filter_rt::tract::DfTract::default();
        let ch = df.ch.max(1);
        let hop = df.hop_size.max(1);
        // DeepFilterNet3 standard STFT overlap-add (1 hop) + lookahead (2 hops) = 3 hops delay
        let dry_len = hop * 3;
        Self {
            in_arr: ndarray::Array2::<f32>::zeros((ch, hop)),
            out_arr: ndarray::Array2::<f32>::zeros((ch, hop)),
            ring_in: vec![0.0; hop],
            ring_out: vec![0.0; hop],
            dry_delay: vec![0.0; dry_len],
            dry_pos: 0,
            hop_size: hop,
            df,
            pos: 0,
            ring_out_pending: false,
            last_vad: 0.0,
            resampler: MonoResampler48k::new(sample_rate),
        }
    }

    fn set_sample_rate(&mut self, sample_rate: f32) {
        self.resampler.set_sample_rate(sample_rate);
        self.reset();
    }

    fn reset(&mut self) {
        self.in_arr.fill(0.0);
        self.out_arr.fill(0.0);
        // Flush internal neural & STFT state in-place without dropping/reallocating the model
        for _ in 0..4 {
            let _ = self.df.process(self.in_arr.view(), self.out_arr.view_mut());
        }
        self.out_arr.fill(0.0);
        self.ring_in.fill(0.0);
        self.ring_out.fill(0.0);
        self.dry_delay.fill(0.0);
        self.dry_pos = 0;
        self.pos = 0;
        self.ring_out_pending = false;
        self.last_vad = 0.0;
        self.resampler.reset();
    }

    fn run_frame(&mut self, strength: f32) {
        let hop = self.hop_size;
        let dry_len = self.dry_delay.len();
        for i in 0..hop {
            let s = self.ring_in[i];
            let safe = if s.is_finite() { s } else { 0.0 };
            self.ring_in[i] = safe;
            self.in_arr[[0, i]] = safe;
        }

        let wet = sanitize_finite(strength, 0.8).clamp(0.0, 1.0);
        match self.df.process(self.in_arr.view(), self.out_arr.view_mut()) {
            Ok(lsnr_db) => {
                let lsnr = if lsnr_db.is_finite() { lsnr_db } else { -15.0 };
                self.last_vad = ((lsnr + 12.0) / 22.0).clamp(0.0, 1.0);
                for i in 0..hop {
                    let dry = self.dry_delay[self.dry_pos];
                    self.dry_delay[self.dry_pos] = self.ring_in[i];
                    self.dry_pos = (self.dry_pos + 1) % dry_len;

                    let clean = self.out_arr[[0, i]];
                    let safe_clean = if clean.is_finite() { clean } else { dry };
                    let mixed = dry * (1.0 - wet) + safe_clean * wet;
                    self.ring_out[i] = if mixed.is_finite() {
                        mixed.clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                }
            }
            Err(_) => {
                // Fall back to latency-aligned dry input rather than replaying stale out_arr
                self.last_vad = 0.0;
                for i in 0..hop {
                    let dry = self.dry_delay[self.dry_pos];
                    self.dry_delay[self.dry_pos] = self.ring_in[i];
                    self.dry_pos = (self.dry_pos + 1) % dry_len;
                    self.ring_out[i] = dry.clamp(-1.0, 1.0);
                }
            }
        }
    }

    fn process_block_48k(&mut self, samples: &mut [f32], strength: f32) -> f32 {
        let hop = self.hop_size;
        let mut offset = 0;

        if self.pos == 0 && !self.ring_out_pending && samples.len() >= hop {
            while offset + hop <= samples.len() {
                let chunk = &mut samples[offset..offset + hop];
                self.ring_in.copy_from_slice(chunk);
                self.run_frame(strength);
                chunk.copy_from_slice(&self.ring_out);
                offset += hop;
            }
            if offset == samples.len() {
                return self.last_vad;
            }
            self.ring_out.fill(0.0);
        }

        for sample in &mut samples[offset..] {
            let out_sample = if self.ring_out_pending {
                self.ring_out[self.pos]
            } else {
                0.0
            };
            self.ring_in[self.pos] = if sample.is_finite() { *sample } else { 0.0 };
            *sample = out_sample;
            self.pos += 1;
            if self.pos >= hop {
                self.pos = 0;
                self.run_frame(strength);
                self.ring_out_pending = true;
            }
        }
        self.last_vad
    }

    fn process_block(&mut self, samples: &mut [f32], strength: f32) -> f32 {
        if !self.resampler.active {
            return self.process_block_48k(samples, strength);
        }
        let hop = self.hop_size;
        for s in samples.iter_mut() {
            let in_s = *s;
            let mut staged = [0.0_f32; 8];
            let mut n = 0usize;
            self.resampler.push_device_sample(in_s, |s48| {
                if n < staged.len() {
                    staged[n] = s48;
                    n += 1;
                }
            });
            for &s48 in &staged[..n] {
                self.ring_in[self.pos] = s48;
                self.pos += 1;
                if self.pos >= hop {
                    self.pos = 0;
                    self.run_frame(strength);
                    for &out48 in &self.ring_out {
                        self.resampler.push_48k_out(out48);
                    }
                }
            }
            *s = self.resampler.pull_device_sample();
        }
        self.last_vad
    }
}

/// Pre-built DeepFilterNet3 engine handle constructed off the real-time audio thread.
pub struct PreparedDeepFilter {
    #[cfg(feature = "deepfilternet")]
    engine: Box<DeepFilterEngine>,
    #[cfg(not(feature = "deepfilternet"))]
    _private: (),
}

impl PreparedDeepFilter {
    /// Builds a DeepFilterNet3 engine synchronously on the calling (non-RT) thread.
    pub fn build(sample_rate: f32) -> Self {
        let _sr = sanitize_sample_rate(sample_rate);
        Self {
            #[cfg(feature = "deepfilternet")]
            engine: Box::new(DeepFilterEngine::new(_sr)),
            #[cfg(not(feature = "deepfilternet"))]
            _private: (),
        }
    }
}

/// Adaptive multi-model AI denoiser that switches cleanly between ultra-fast RNNoise
/// and stronger DeepFilterNet3 without blocking the real-time audio thread.
pub struct AdaptiveAiDenoiser {
    sample_rate: f32,
    rnnoise: RnNoiseDenoiser,
    last_model: AiNoiseModel,
    #[cfg(feature = "deepfilternet")]
    deep_filter: Option<Box<DeepFilterEngine>>,
    #[cfg(feature = "deepfilternet")]
    df_slot: Arc<Mutex<Option<Box<DeepFilterEngine>>>>,
    #[cfg(feature = "deepfilternet")]
    df_loading: Arc<AtomicBool>,
}

impl AdaptiveAiDenoiser {
    pub fn new() -> Self {
        Self::new_with_sample_rate(DEFAULT_SAMPLE_RATE)
    }

    pub fn new_with_sample_rate(sample_rate: f32) -> Self {
        let sr = sanitize_sample_rate(sample_rate);
        Self {
            sample_rate: sr,
            rnnoise: RnNoiseDenoiser::new_with_sample_rate(sr),
            last_model: AiNoiseModel::RnNoise,
            #[cfg(feature = "deepfilternet")]
            deep_filter: None,
            #[cfg(feature = "deepfilternet")]
            df_slot: Arc::new(Mutex::new(None)),
            #[cfg(feature = "deepfilternet")]
            df_loading: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        let sr = sanitize_sample_rate(sample_rate);
        if (sr - self.sample_rate).abs() < 1e-3 {
            return;
        }
        self.sample_rate = sr;
        self.rnnoise.set_sample_rate(sr);
        #[cfg(feature = "deepfilternet")]
        if let Some(df) = &mut self.deep_filter {
            df.set_sample_rate(sr);
        }
    }

    /// Pre-warms `model` synchronously on a non-RT thread so switching models on the RT thread
    /// incurs zero allocation or latency spikes.
    pub fn prepare_model(&mut self, model: AiNoiseModel) {
        #[cfg(feature = "deepfilternet")]
        if model == AiNoiseModel::DeepFilterNet3 && self.deep_filter.is_none() {
            self.deep_filter = Some(Box::new(DeepFilterEngine::new(self.sample_rate)));
            self.df_loading.store(true, Ordering::Release);
        }
        #[cfg(not(feature = "deepfilternet"))]
        let _ = model;
    }

    /// Installs a `PreparedDeepFilter` built on a background thread.
    pub fn install_prepared_deep_filter(&mut self, prepared: PreparedDeepFilter) {
        #[cfg(feature = "deepfilternet")]
        {
            let mut eng = prepared.engine;
            eng.set_sample_rate(self.sample_rate);
            self.deep_filter = Some(eng);
            self.df_loading.store(true, Ordering::Release);
        }
        #[cfg(not(feature = "deepfilternet"))]
        let _ = prepared;
    }

    /// Zero-allocation RT-safe reset (flushes state in-place without dropping/reallocating models).
    pub fn reset_rt(&mut self) {
        self.rnnoise.reset_runtime_rt();
        #[cfg(feature = "deepfilternet")]
        if let Some(df) = &mut self.deep_filter {
            df.reset();
        }
    }

    #[cfg(feature = "deepfilternet")]
    fn poll_or_spawn_deep_filter(&mut self) {
        if self.deep_filter.is_some() {
            return;
        }
        if let Ok(mut guard) = self.df_slot.try_lock() {
            if let Some(mut df) = guard.take() {
                df.set_sample_rate(self.sample_rate);
                self.deep_filter = Some(df);
                return;
            }
        }
        if !self.df_loading.swap(true, Ordering::AcqRel) {
            let slot = Arc::clone(&self.df_slot);
            let sr = self.sample_rate;
            let _ = std::thread::Builder::new()
                .name("jimpee-df3-init".to_string())
                .spawn(move || {
                    let df = Box::new(DeepFilterEngine::new(sr));
                    if let Ok(mut guard) = slot.lock() {
                        *guard = Some(df);
                    }
                });
        }
    }

    pub fn process_block_with_model(
        &mut self,
        samples: &mut [f32],
        strength: f32,
        model: AiNoiseModel,
    ) -> f32 {
        if model != self.last_model {
            self.last_model = model;
            self.reset_rt();
        }

        match model {
            AiNoiseModel::RnNoise => self
                .rnnoise
                .process_block_internal(samples, strength, false),
            AiNoiseModel::DeepFilterNet3 => {
                #[cfg(feature = "deepfilternet")]
                {
                    self.poll_or_spawn_deep_filter();
                    if let Some(df) = &mut self.deep_filter {
                        df.process_block(samples, strength)
                    } else {
                        // Seamless RT-safe single-pass RNNoise while DF3 finishes loading off-RT
                        self.rnnoise.process_block_internal(samples, strength, true)
                    }
                }
                #[cfg(not(feature = "deepfilternet"))]
                {
                    // Single-pass ClearCast Pro strong tuning (zero double-pass metallic artifacts
                    // and zero extra 10-30 ms latency).
                    self.rnnoise.process_block_internal(samples, strength, true)
                }
            }
        }
    }

    /// Processes a stereo pair with linked post-VAD gating to prevent left/right stereo pumping.
    pub(crate) fn process_stereo_pair_with_model(
        left: &mut Self,
        right: &mut Self,
        samples_l: &mut [f32],
        samples_r: &mut [f32],
        strength: f32,
        model: AiNoiseModel,
    ) -> f32 {
        if model != left.last_model || model != right.last_model {
            left.last_model = model;
            right.last_model = model;
            left.reset_rt();
            right.reset_rt();
        }

        match model {
            AiNoiseModel::RnNoise => RnNoiseDenoiser::process_stereo_pair(
                &mut left.rnnoise,
                &mut right.rnnoise,
                samples_l,
                samples_r,
                strength,
                false,
            ),
            AiNoiseModel::DeepFilterNet3 => {
                #[cfg(feature = "deepfilternet")]
                {
                    left.poll_or_spawn_deep_filter();
                    right.poll_or_spawn_deep_filter();
                    if let (Some(df_l), Some(df_r)) =
                        (&mut left.deep_filter, &mut right.deep_filter)
                    {
                        let vl = df_l.process_block(samples_l, strength);
                        let vr = df_r.process_block(samples_r, strength);
                        vl.max(vr)
                    } else {
                        RnNoiseDenoiser::process_stereo_pair(
                            &mut left.rnnoise,
                            &mut right.rnnoise,
                            samples_l,
                            samples_r,
                            strength,
                            true,
                        )
                    }
                }
                #[cfg(not(feature = "deepfilternet"))]
                {
                    RnNoiseDenoiser::process_stereo_pair(
                        &mut left.rnnoise,
                        &mut right.rnnoise,
                        samples_l,
                        samples_r,
                        strength,
                        true,
                    )
                }
            }
        }
    }
}

impl Default for AdaptiveAiDenoiser {
    fn default() -> Self {
        Self::new()
    }
}

impl Denoiser for AdaptiveAiDenoiser {
    fn process_block(&mut self, samples: &mut [f32], strength: f32) -> f32 {
        self.process_block_with_model(samples, strength, AiNoiseModel::RnNoise)
    }

    fn reset(&mut self) {
        self.rnnoise.reset();
        #[cfg(feature = "deepfilternet")]
        if let Some(df) = &mut self.deep_filter {
            // Reset state in-place rather than dropping the loaded model (avoids RT re-init stall)
            df.reset();
        }
    }
}
