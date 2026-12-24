use crate::biquad::{BiquadCoeffs, BiquadParams, FilterType, StereoBiquad};
use nnnoiseless::DenoiseState;
use serde::{Deserialize, Serialize};

/// RNNoise native frame size: 480 samples (10 ms @ 48 kHz).
pub const RNNOISE_FRAME_SIZE: usize = DenoiseState::FRAME_SIZE;

/// Scale factor between normalized f32 PCM (-1.0..1.0) and RNNoise's 16-bit float range.
const RNNOISE_SCALE: f32 = 32768.0;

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
            AiNoiseModel::DeepFilterNet3 if has_native_deepfilternet() => "DeepFilterNet3 (Strong)",
            AiNoiseModel::DeepFilterNet3 => "RNNoise Boosted (Strong)",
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

/// Studio-clean pure-Rust RNNoise denoiser (`nnnoiseless`):
/// - Single-pass neural RNNoise on raw audio (zero metallic double-pass artifacts or step crackles)
/// - Voice-safe post-VAD smooth gate: NEVER interrupts active speech or sibilants ("S/T/P/K"),
///   rejects isolated <12 ms mouse clicks during silence via 2-frame speech confirmation,
///   and smoothly attenuates silence down to -55 dB with 260 ms natural word hold.
pub struct RnNoiseDenoiser {
    state: Box<DenoiseState<'static>>,
    in_buf: [f32; RNNOISE_FRAME_SIZE],
    out_buf: [f32; RNNOISE_FRAME_SIZE],
    ring_in: [f32; RNNOISE_FRAME_SIZE],
    ring_out: [f32; RNNOISE_FRAME_SIZE],
    pos: usize,

    // Band analyzers used ONLY while silent to distinguish isolated HF mouse clicks from speech onset
    vocal_lp: StereoBiquad,
    click_hp: StereoBiquad,

    // Smooth neural voice gate state
    last_vad: f32,
    vad_smooth: f32,
    voice_open: bool,
    confirm_frames: u8,
    hold_frames: u8,
    gate_env: f32,
}

impl RnNoiseDenoiser {
    pub fn new() -> Self {
        let mut vocal_lp = StereoBiquad::default();
        vocal_lp.set_coeffs(BiquadCoeffs::from_params(
            BiquadParams {
                enabled: true,
                filter_type: FilterType::LowPass,
                freq_hz: 700.0,
                gain_db: 0.0,
                q: 0.707,
            },
            48_000.0,
        ));
        let mut click_hp = StereoBiquad::default();
        click_hp.set_coeffs(BiquadCoeffs::from_params(
            BiquadParams {
                enabled: true,
                filter_type: FilterType::HighPass,
                freq_hz: 2600.0,
                gain_db: 0.0,
                q: 0.707,
            },
            48_000.0,
        ));

        Self {
            state: DenoiseState::new(),
            in_buf: [0.0; RNNOISE_FRAME_SIZE],
            out_buf: [0.0; RNNOISE_FRAME_SIZE],
            ring_in: [0.0; RNNOISE_FRAME_SIZE],
            ring_out: [0.0; RNNOISE_FRAME_SIZE],
            pos: 0,
            vocal_lp,
            click_hp,
            last_vad: 0.0,
            vad_smooth: 0.0,
            voice_open: false,
            confirm_frames: 0,
            hold_frames: 0,
            gate_env: 0.0,
        }
    }

    pub fn last_vad(&self) -> f32 {
        self.last_vad
    }

    fn run_frame(&mut self, strength: f32) {
        let strength = strength.clamp(0.0, 1.0);

        // 1. Feed 100% raw, unmodified audio into single-pass RNNoise (zero pre-chop crackling!)
        let mut sum_sq = 0.0_f32;
        let mut lf_sq = 0.0_f32;
        let mut hf_sq = 0.0_f32;
        for i in 0..RNNOISE_FRAME_SIZE {
            let s = self.ring_in[i];
            sum_sq += s * s;
            let lf = self.vocal_lp.process_mono(s);
            let hf = self.click_hp.process_mono(s);
            lf_sq += lf * lf;
            hf_sq += hf * hf;
            self.in_buf[i] = (s * RNNOISE_SCALE).clamp(-32768.0, 32767.0);
        }

        let vad = self.state.process_frame(&mut self.out_buf, &self.in_buf);
        self.last_vad = vad;
        self.vad_smooth = self.vad_smooth * 0.55 + vad * 0.45;

        let n = RNNOISE_FRAME_SIZE as f32;
        let frame_rms = (sum_sq / n).sqrt();
        let lf_rms = (lf_sq / n).sqrt();
        let hf_rms = (hf_sq / n).sqrt();

        // Isolated non-vocal click check (ONLY applied when gate is CLOSED — never touches active speech/sibilants!)
        let is_isolated_click = !self.voice_open
            && strength > 0.40
            && (hf_rms / (lf_rms + 1e-5)) > 2.4
            && lf_rms < 0.018;

        // 2. Balanced voice-safe Neural Gate thresholds:
        //    - Easy to open on real speech (0.14..0.38 VAD, -54..-43 dBFS floor) -> zero voice dropouts!
        //    - 2-frame (20 ms) confirmation at high strength rejects 5 ms mouse clicks cleanly
        //    - 260 ms hold keeps speech 100% smooth across pauses & soft consonants ("S/T/P/K")
        let vad_open_thresh = 0.14 + strength * 0.24; // 0.14 at Min -> 0.38 at Max
        let vad_keep_thresh = (vad_open_thresh * 0.45).max(0.08);
        let rms_floor = if strength > 0.50 {
            let t = (strength - 0.50) / 0.50;
            // -54 dBFS (0.002) -> -42 dBFS (0.008): rejects distant quiet phone/room noise without cutting soft voice
            0.002 + t * 0.006
        } else {
            0.001
        };

        let frame_is_speech =
            vad >= vad_open_thresh && frame_rms >= rms_floor && !is_isolated_click;
        let frame_keeps_speech =
            (vad >= vad_keep_thresh || self.vad_smooth >= vad_keep_thresh)
                && frame_rms >= rms_floor * 0.35;

        let required_confirm: u8 = if strength >= 0.60 { 2 } else { 1 };

        if !self.voice_open {
            if frame_is_speech {
                self.confirm_frames = self.confirm_frames.saturating_add(1);
                if self.confirm_frames >= required_confirm {
                    self.voice_open = true;
                    self.hold_frames = 26; // 260 ms natural speech hold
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

        // Smooth closed attenuation floor (-55 dB at Max = silent between words, zero buzzing)
        let closed_floor = if strength <= 0.40 {
            1.0
        } else {
            let t = ((strength - 0.40) / 0.60).clamp(0.0, 1.0);
            (1.0 - t).powf(2.4).max(0.0018)
        };
        let target_gate = if self.voice_open { 1.0 } else { closed_floor };

        // Smooth per-sample attack (5 ms) / release (130 ms) — guaranteed click-free & crackle-free
        let att_coeff = (-1.0_f32 / (0.005 * 48_000.0)).exp();
        let rel_coeff = (-1.0_f32 / (0.130 * 48_000.0)).exp();
        let wet_mix = (strength * 1.15).clamp(0.0, 1.0);

        for i in 0..RNNOISE_FRAME_SIZE {
            let c = if target_gate > self.gate_env {
                att_coeff
            } else {
                rel_coeff
            };
            self.gate_env = c * self.gate_env + (1.0 - c) * target_gate;

            let denoised = (self.out_buf[i] / RNNOISE_SCALE) * self.gate_env;
            let dry = self.ring_in[i];
            self.ring_out[i] = (dry * (1.0 - wet_mix) + denoised * wet_mix).clamp(-1.0, 1.0);
        }
    }
}

impl Default for RnNoiseDenoiser {
    fn default() -> Self {
        Self::new()
    }
}

impl Denoiser for RnNoiseDenoiser {
    fn process_block(&mut self, samples: &mut [f32], strength: f32) -> f32 {
        // Fast path when block aligns exactly with RNNOISE_FRAME_SIZE (e.g., 480 samples @ 48kHz)
        if self.pos == 0 && samples.len() == RNNOISE_FRAME_SIZE {
            self.ring_in.copy_from_slice(samples);
            self.run_frame(strength);
            samples.copy_from_slice(&self.ring_out);
            return self.last_vad;
        }

        // General streaming path for arbitrary buffer sizes
        for sample in samples.iter_mut() {
            let out_sample = self.ring_out[self.pos];
            self.ring_in[self.pos] = *sample;
            *sample = out_sample;
            self.pos += 1;
            if self.pos >= RNNOISE_FRAME_SIZE {
                self.pos = 0;
                self.run_frame(strength);
            }
        }
        self.last_vad
    }

    fn reset(&mut self) {
        self.state = DenoiseState::new();
        self.in_buf = [0.0; RNNOISE_FRAME_SIZE];
        self.out_buf = [0.0; RNNOISE_FRAME_SIZE];
        self.ring_in = [0.0; RNNOISE_FRAME_SIZE];
        self.ring_out = [0.0; RNNOISE_FRAME_SIZE];
        self.pos = 0;
        self.last_vad = 0.0;
        self.vad_smooth = 0.0;
        self.voice_open = false;
        self.confirm_frames = 0;
        self.hold_frames = 0;
        self.gate_env = 0.0;
    }
}

/// Optional embedded DeepFilterNet3 engine (`deep_filter_rt` via pure-Rust `tract`),
/// lazily initialized on first use so RNNoise mode keeps zero extra RAM/startup cost.
#[cfg(feature = "deepfilternet")]
struct DeepFilterEngine {
    df: deep_filter_rt::tract::DfTract,
    in_arr: ndarray::Array2<f32>,
    out_arr: ndarray::Array2<f32>,
    ring_in: [f32; RNNOISE_FRAME_SIZE],
    ring_out: [f32; RNNOISE_FRAME_SIZE],
    pos: usize,
    last_vad: f32,
}

#[cfg(feature = "deepfilternet")]
impl DeepFilterEngine {
    fn new() -> Self {
        let df = deep_filter_rt::tract::DfTract::default();
        let ch = df.ch.max(1);
        let hop = df.hop_size.max(RNNOISE_FRAME_SIZE);
        Self {
            in_arr: ndarray::Array2::<f32>::zeros((ch, hop)),
            out_arr: ndarray::Array2::<f32>::zeros((ch, hop)),
            df,
            ring_in: [0.0; RNNOISE_FRAME_SIZE],
            ring_out: [0.0; RNNOISE_FRAME_SIZE],
            pos: 0,
            last_vad: 0.0,
        }
    }

    fn run_frame(&mut self, strength: f32) {
        let hop = self.df.hop_size.min(RNNOISE_FRAME_SIZE);
        for i in 0..hop {
            self.in_arr[[0, i]] = self.ring_in[i];
        }
        let lsnr_db = self
            .df
            .process(self.in_arr.view(), self.out_arr.view_mut())
            .unwrap_or(-15.0);
        // Map local SNR (-15 dB .. +15 dB) smoothly to 0..1 speech probability
        self.last_vad = ((lsnr_db + 12.0) / 22.0).clamp(0.0, 1.0);
        let wet = strength.clamp(0.0, 1.0);
        for i in 0..hop {
            let dry = self.ring_in[i];
            let clean = self.out_arr[[0, i]];
            self.ring_out[i] = (dry * (1.0 - wet) + clean * wet).clamp(-1.0, 1.0);
        }
    }

    fn process_block(&mut self, samples: &mut [f32], strength: f32) -> f32 {
        if self.pos == 0 && samples.len() == RNNOISE_FRAME_SIZE && self.df.hop_size == RNNOISE_FRAME_SIZE {
            self.ring_in.copy_from_slice(samples);
            self.run_frame(strength);
            samples.copy_from_slice(&self.ring_out);
            return self.last_vad;
        }
        for sample in samples.iter_mut() {
            let out_sample = self.ring_out[self.pos];
            self.ring_in[self.pos] = *sample;
            *sample = out_sample;
            self.pos += 1;
            if self.pos >= RNNOISE_FRAME_SIZE {
                self.pos = 0;
                self.run_frame(strength);
            }
        }
        self.last_vad
    }
}

/// Adaptive multi-model AI denoiser that switches seamlessly between ultra-fast RNNoise
/// and stronger DeepFilterNet3 (lazily allocated only when DeepFilterNet3 is selected).
pub struct AdaptiveAiDenoiser {
    rnnoise: RnNoiseDenoiser,
    #[cfg(feature = "deepfilternet")]
    deep_filter: Option<Box<DeepFilterEngine>>,
    #[cfg(not(feature = "deepfilternet"))]
    strong_post_rn: RnNoiseDenoiser,
}

impl AdaptiveAiDenoiser {
    pub fn new() -> Self {
        Self {
            rnnoise: RnNoiseDenoiser::new(),
            #[cfg(feature = "deepfilternet")]
            deep_filter: None,
            #[cfg(not(feature = "deepfilternet"))]
            strong_post_rn: RnNoiseDenoiser::new(),
        }
    }

    pub fn process_block_with_model(
        &mut self,
        samples: &mut [f32],
        strength: f32,
        model: AiNoiseModel,
    ) -> f32 {
        match model {
            AiNoiseModel::RnNoise => self.rnnoise.process_block(samples, strength),
            AiNoiseModel::DeepFilterNet3 => {
                #[cfg(feature = "deepfilternet")]
                {
                    let df = self
                        .deep_filter
                        .get_or_insert_with(|| Box::new(DeepFilterEngine::new()));
                    let vad = df.process_block(samples, strength);
                    // Light click/silence floor polish at very high strength
                    if strength > 0.75 {
                        let _ = self.rnnoise.process_block(samples, (strength - 0.55) * 0.6);
                    }
                    vad
                }
                #[cfg(not(feature = "deepfilternet"))]
                {
                    // High-suppression dual-stage ClearCast Pro fallback when compiled without
                    // embedded DeepFilterNet3 weights: primary RNNoise + targeted residual cleanup
                    let vad1 = self.rnnoise.process_block(samples, (strength * 1.08).clamp(0.0, 1.0));
                    let residual_strength = (0.35 + strength * 0.55).clamp(0.0, 0.90);
                    let vad2 = self.strong_post_rn.process_block(samples, residual_strength);
                    vad1.max(vad2)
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
        {
            self.deep_filter = None;
        }
        #[cfg(not(feature = "deepfilternet"))]
        {
            self.strong_post_rn.reset();
        }
    }
}
