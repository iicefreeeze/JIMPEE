use crate::biquad::{sanitize_sample_rate, BiquadParams, FilterType, StereoBiquad};
use crate::denoiser::{
    AdaptiveAiDenoiser, AiNoiseCancelConfig, AiNoiseModel, PreparedDeepFilter, RNNOISE_FRAME_SIZE,
};
use crate::dynamics::{
    Compressor, CompressorConfig, DeEsser, DeEsserConfig, Limiter, LimiterConfig, NoiseGate,
    NoiseGateConfig, SmartVolume, SmartVolumeConfig,
};
use crate::effects::{
    BassBoost, BassBoostConfig, NoiseReduction, NoiseReductionConfig, SpatialAudio,
    SpatialAudioConfig, VoiceClarity, VoiceClarityConfig,
};
use crate::eq::{ParametricEq10, ParametricEqConfig};
use serde::{Deserialize, Serialize};

// ============================================================================
// Playback Channel DSP Chain (Game, Chat, Media, Aux)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelDspConfig {
    pub eq: ParametricEqConfig,
    #[serde(default = "default_playback_ai_nc")]
    pub ai_noise_cancel: AiNoiseCancelConfig,
    pub bass_boost: BassBoostConfig,
    pub voice_clarity: VoiceClarityConfig,
    pub smart_volume: SmartVolumeConfig,
    pub spatial_audio: SpatialAudioConfig,
}

fn default_playback_ai_nc() -> AiNoiseCancelConfig {
    AiNoiseCancelConfig {
        enabled: false,
        strength: 0.85,
        model: AiNoiseModel::RnNoise,
    }
}

impl Default for ChannelDspConfig {
    fn default() -> Self {
        Self {
            eq: ParametricEqConfig::default(),
            ai_noise_cancel: default_playback_ai_nc(),
            bass_boost: BassBoostConfig::default(),
            voice_clarity: VoiceClarityConfig::default(),
            smart_volume: SmartVolumeConfig::default(),
            spatial_audio: SpatialAudioConfig::default(),
        }
    }
}

pub struct ChannelDspChain {
    sample_rate: f32,
    ai_nc_cfg: AiNoiseCancelConfig,
    denoiser_l: AdaptiveAiDenoiser,
    denoiser_r: AdaptiveAiDenoiser,
    last_vad: f32,
    eq: ParametricEq10,
    bass_boost: BassBoost,
    voice_clarity: VoiceClarity,
    smart_volume: SmartVolume,
    spatial_audio: SpatialAudio,
    limiter: Limiter,
}

impl ChannelDspChain {
    pub fn new(sample_rate: f32) -> Self {
        let sr = sanitize_sample_rate(sample_rate);
        Self {
            sample_rate: sr,
            ai_nc_cfg: default_playback_ai_nc(),
            denoiser_l: AdaptiveAiDenoiser::new_with_sample_rate(sr),
            denoiser_r: AdaptiveAiDenoiser::new_with_sample_rate(sr),
            last_vad: 0.0,
            eq: ParametricEq10::new(sr),
            bass_boost: BassBoost::new(sr),
            voice_clarity: VoiceClarity::new(sr),
            smart_volume: SmartVolume::new(sr),
            spatial_audio: SpatialAudio::new(sr),
            limiter: Limiter::new(sr),
        }
    }

    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        let sr = sanitize_sample_rate(sample_rate);
        if (sr - self.sample_rate).abs() < 1e-3 {
            return;
        }
        self.sample_rate = sr;
        self.denoiser_l.set_sample_rate(sr);
        self.denoiser_r.set_sample_rate(sr);
        self.eq.set_sample_rate(sr);
        self.bass_boost.set_sample_rate(sr);
        self.voice_clarity.set_sample_rate(sr);
        self.smart_volume.set_sample_rate(sr);
        self.spatial_audio.set_sample_rate(sr);
        self.limiter.set_sample_rate(sr);
    }

    pub fn reset_state(&mut self) {
        self.denoiser_l.reset_rt();
        self.denoiser_r.reset_rt();
        self.last_vad = 0.0;
        self.eq.reset();
        self.bass_boost.reset();
        self.voice_clarity.reset();
        self.smart_volume.reset();
        self.spatial_audio.reset();
        self.limiter.reset();
    }

    /// Pre-warms the selected AI denoiser model off the real-time audio thread.
    pub fn prepare_ai_model(&mut self, model: AiNoiseModel) {
        self.denoiser_l.prepare_model(model);
        self.denoiser_r.prepare_model(model);
    }

    /// Installs pre-built DeepFilterNet3 engines created off the real-time audio thread.
    pub fn install_prepared_deep_filter(
        &mut self,
        left: PreparedDeepFilter,
        right: PreparedDeepFilter,
    ) {
        self.denoiser_l.install_prepared_deep_filter(left);
        self.denoiser_r.install_prepared_deep_filter(right);
    }

    pub fn update_config(&mut self, cfg: &ChannelDspConfig) {
        let re_enabled_ai = !self.ai_nc_cfg.enabled && cfg.ai_noise_cancel.enabled;
        self.ai_nc_cfg = cfg.ai_noise_cancel;
        if re_enabled_ai {
            self.denoiser_l.reset_rt();
            self.denoiser_r.reset_rt();
        }
        self.eq.update_config(&cfg.eq);
        self.bass_boost.update_config(cfg.bass_boost);
        self.voice_clarity.update_config(cfg.voice_clarity);
        self.smart_volume.update_config(cfg.smart_volume);
        self.spatial_audio.update_config(cfg.spatial_audio);
    }

    pub fn last_vad(&self) -> f32 {
        self.last_vad
    }

    /// Processes interleaved stereo samples `[L0, R0, L1, R1, ...]` in place and returns peak level (0..1).
    /// Zero heap allocations regardless of buffer size.
    pub fn process_interleaved_stereo(&mut self, buffer: &mut [f32]) -> f32 {
        // Optional Linked Stereo AI Noise Cancellation (e.g. Incoming Chat voice cleanup)
        if self.ai_nc_cfg.enabled {
            let mut max_vad = 0.0_f32;
            let mut scratch_l = [0.0_f32; RNNOISE_FRAME_SIZE];
            let mut scratch_r = [0.0_f32; RNNOISE_FRAME_SIZE];

            for chunk in buffer.chunks_mut(RNNOISE_FRAME_SIZE * 2) {
                let frames = chunk.len() / 2;
                if frames == 0 {
                    continue;
                }
                for i in 0..frames {
                    let l = chunk[i * 2];
                    let r = chunk[i * 2 + 1];
                    scratch_l[i] = if l.is_finite() { l } else { 0.0 };
                    scratch_r[i] = if r.is_finite() { r } else { 0.0 };
                }
                let vad = AdaptiveAiDenoiser::process_stereo_pair_with_model(
                    &mut self.denoiser_l,
                    &mut self.denoiser_r,
                    &mut scratch_l[..frames],
                    &mut scratch_r[..frames],
                    self.ai_nc_cfg.strength,
                    self.ai_nc_cfg.model,
                );
                if vad.is_finite() {
                    max_vad = max_vad.max(vad);
                }
                for i in 0..frames {
                    chunk[i * 2] = scratch_l[i];
                    chunk[i * 2 + 1] = scratch_r[i];
                }
            }
            self.last_vad = max_vad.clamp(0.0, 1.0);
        } else {
            self.last_vad = 0.0;
        }

        let mut peak = 0.0_f32;
        for frame in buffer.as_chunks_mut::<2>().0 {
            let mut l = if frame[0].is_finite() { frame[0] } else { 0.0 };
            let mut r = if frame[1].is_finite() { frame[1] } else { 0.0 };
            (l, r) = self.eq.process_stereo(l, r);
            (l, r) = self.bass_boost.process_stereo(l, r);
            (l, r) = self.voice_clarity.process_stereo(l, r);
            (l, r) = self.smart_volume.process_stereo(l, r);
            (l, r) = self.spatial_audio.process_stereo(l, r);
            (l, r) = self.limiter.process_stereo(l, r);
            let safe_l = if l.is_finite() { l } else { 0.0 };
            let safe_r = if r.is_finite() { r } else { 0.0 };
            frame[0] = safe_l;
            frame[1] = safe_r;
            peak = peak.max(safe_l.abs()).max(safe_r.abs());
        }
        if peak.is_finite() {
            peak
        } else {
            0.0
        }
    }
}

// ============================================================================
// Microphone DSP Chain
// ============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MicDspConfig {
    pub high_pass_enabled: bool,
    pub ai_noise_cancel: AiNoiseCancelConfig,
    pub noise_reduction: NoiseReductionConfig,
    pub noise_gate: NoiseGateConfig,
    pub eq: ParametricEqConfig,
    pub de_esser: DeEsserConfig,
    pub compressor: CompressorConfig,
    pub limiter: LimiterConfig,
    pub sidetone_enabled: bool,
    /// 0.0 ..= 1.0
    pub sidetone_volume: f32,
}

impl Default for MicDspConfig {
    fn default() -> Self {
        Self {
            high_pass_enabled: true,
            ai_noise_cancel: AiNoiseCancelConfig::default(),
            noise_reduction: NoiseReductionConfig::default(),
            noise_gate: NoiseGateConfig::default(),
            eq: ParametricEqConfig::default(),
            de_esser: DeEsserConfig::default(),
            compressor: CompressorConfig::default(),
            limiter: LimiterConfig::default(),
            sidetone_enabled: false,
            sidetone_volume: 0.35,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MicTelemetry {
    pub peak: f32,
    pub rms: f32,
    pub vad_probability: f32,
    pub gate_open: bool,
    pub effective_gate_threshold_db: f32,
    pub compressor_gr_db: f32,
}

pub struct MicDspChain {
    sample_rate: f32,
    cfg: MicDspConfig,
    hpf: StereoBiquad,
    denoiser: AdaptiveAiDenoiser,
    noise_reduction: NoiseReduction,
    gate: NoiseGate,
    eq: ParametricEq10,
    de_esser: DeEsser,
    compressor: Compressor,
    limiter: Limiter,
    telemetry: MicTelemetry,
}

impl MicDspChain {
    pub fn new(sample_rate: f32) -> Self {
        let sr = sanitize_sample_rate(sample_rate);
        let mut hpf = StereoBiquad::default();
        hpf.set_from_params(
            BiquadParams {
                enabled: true,
                filter_type: FilterType::HighPass,
                freq_hz: 80.0,
                gain_db: 0.0,
                q: 0.707,
            },
            sr,
            0,
        );

        let mut chain = Self {
            sample_rate: sr,
            cfg: MicDspConfig::default(),
            hpf,
            denoiser: AdaptiveAiDenoiser::new_with_sample_rate(sr),
            noise_reduction: NoiseReduction::new_with_sample_rate(sr),
            gate: NoiseGate::new(sr),
            eq: ParametricEq10::new(sr),
            de_esser: DeEsser::new(sr),
            compressor: Compressor::new(sr),
            limiter: Limiter::new(sr),
            telemetry: MicTelemetry::default(),
        };
        let default_cfg = MicDspConfig::default();
        chain.update_config(&default_cfg);
        chain
    }

    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        let sr = sanitize_sample_rate(sample_rate);
        if (sr - self.sample_rate).abs() < 1e-3 {
            return;
        }
        self.sample_rate = sr;
        self.hpf.set_from_params(
            BiquadParams {
                enabled: true,
                filter_type: FilterType::HighPass,
                freq_hz: 80.0,
                gain_db: 0.0,
                q: 0.707,
            },
            sr,
            0,
        );
        self.hpf.reset();
        self.denoiser.set_sample_rate(sr);
        self.noise_reduction.set_sample_rate(sr);
        self.gate.set_sample_rate(sr);
        self.eq.set_sample_rate(sr);
        self.de_esser.set_sample_rate(sr);
        self.compressor.set_sample_rate(sr);
        self.limiter.set_sample_rate(sr);
    }

    pub fn reset_state(&mut self) {
        self.hpf.reset();
        self.denoiser.reset_rt();
        self.noise_reduction.reset();
        self.gate.reset();
        self.eq.reset();
        self.de_esser.reset();
        self.compressor.reset();
        self.limiter.reset();
        self.telemetry = MicTelemetry::default();
    }

    /// Pre-warms the selected AI denoiser model off the real-time audio thread.
    pub fn prepare_ai_model(&mut self, model: AiNoiseModel) {
        self.denoiser.prepare_model(model);
    }

    /// Installs a pre-built DeepFilterNet3 engine created off the real-time audio thread.
    pub fn install_prepared_deep_filter(&mut self, engine: PreparedDeepFilter) {
        self.denoiser.install_prepared_deep_filter(engine);
    }

    pub fn update_config(&mut self, cfg: &MicDspConfig) {
        let re_enabled_hpf = !self.cfg.high_pass_enabled && cfg.high_pass_enabled;
        let re_enabled_ai = !self.cfg.ai_noise_cancel.enabled && cfg.ai_noise_cancel.enabled;
        self.cfg = cfg.clone();
        if re_enabled_hpf {
            self.hpf.reset();
        }
        if re_enabled_ai {
            self.denoiser.reset_rt();
        }
        self.noise_reduction.update_config(cfg.noise_reduction);
        self.gate.update_config(cfg.noise_gate);
        self.eq.update_config(&cfg.eq);
        self.de_esser.update_config(cfg.de_esser);
        self.compressor.update_config(cfg.compressor);
        self.limiter.update_config(cfg.limiter);
    }

    pub fn telemetry(&self) -> MicTelemetry {
        self.telemetry
    }

    /// Processes a mono mic buffer in-place (`-1.0..1.0`).
    /// Returns telemetry (peak, RMS, VAD probability, gate open, GR dB).
    pub fn process_mono(&mut self, samples: &mut [f32]) -> MicTelemetry {
        if samples.is_empty() {
            return self.telemetry;
        }

        // 0. Sanitize non-finite inputs at chain entry
        for s in samples.iter_mut() {
            if !s.is_finite() {
                *s = 0.0;
            }
        }

        // 1. 80 Hz High-Pass Filter (rumble/desk bump removal)
        if self.cfg.high_pass_enabled {
            for s in samples.iter_mut() {
                *s = self.hpf.process_mono(*s);
            }
        }

        // 2. Optional Pre-AI / Additive Noise Reduction (Background + Impact Click Suppressor)
        if self.cfg.noise_reduction.background_enabled || self.cfg.noise_reduction.impact_enabled {
            for s in samples.iter_mut() {
                *s = self.noise_reduction.process_mono(*s);
            }
        }

        // 3. AI Noise Cancellation (RNNoise Fast or DeepFilterNet3 Strong) + Neural Click/VAD Gate
        let vad = if self.cfg.ai_noise_cancel.enabled {
            let v = self.denoiser.process_block_with_model(
                samples,
                self.cfg.ai_noise_cancel.strength,
                self.cfg.ai_noise_cancel.model,
            );
            if v.is_finite() {
                v.clamp(0.0, 1.0)
            } else {
                0.0
            }
        } else {
            0.0
        };

        // 4. Noise Gate -> 10-Band EQ -> De-Esser -> Compressor -> Lookahead Brickwall Limiter
        let mut peak = 0.0_f32;
        let mut sum_sq = 0.0_f64;
        for s in samples.iter_mut() {
            let mut x = self.gate.process_mono(*s);
            x = self.eq.process_mono(x);
            x = self.de_esser.process_mono(x);
            x = self.compressor.process_mono(x);
            x = self.limiter.process_mono(x);
            let safe = if x.is_finite() { x } else { 0.0 };
            *s = safe;
            peak = peak.max(safe.abs());
            sum_sq += (safe as f64) * (safe as f64);
        }

        let rms = (sum_sq / samples.len() as f64).max(0.0).sqrt() as f32;
        let eff_thresh = self.gate.effective_threshold_db();
        let comp_gr = self.compressor.gain_reduction_db();
        self.telemetry = MicTelemetry {
            peak: if peak.is_finite() { peak } else { 0.0 },
            rms: if rms.is_finite() { rms } else { 0.0 },
            vad_probability: vad,
            gate_open: self.gate.is_open(),
            effective_gate_threshold_db: if eff_thresh.is_finite() {
                eff_thresh
            } else {
                -42.0
            },
            compressor_gr_db: if comp_gr.is_finite() { comp_gr } else { 0.0 },
        };
        self.telemetry
    }
}
