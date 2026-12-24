use crate::biquad::{BiquadCoeffs, BiquadParams, FilterType, StereoBiquad};
use crate::denoiser::{AdaptiveAiDenoiser, AiNoiseCancelConfig, AiNoiseModel};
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
    ai_nc_cfg: AiNoiseCancelConfig,
    denoiser_l: AdaptiveAiDenoiser,
    denoiser_r: AdaptiveAiDenoiser,
    scratch_l: Vec<f32>,
    scratch_r: Vec<f32>,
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
        Self {
            ai_nc_cfg: default_playback_ai_nc(),
            denoiser_l: AdaptiveAiDenoiser::new(),
            denoiser_r: AdaptiveAiDenoiser::new(),
            scratch_l: Vec::with_capacity(crate::denoiser::RNNOISE_FRAME_SIZE),
            scratch_r: Vec::with_capacity(crate::denoiser::RNNOISE_FRAME_SIZE),
            last_vad: 0.0,
            eq: ParametricEq10::new(sample_rate),
            bass_boost: BassBoost::new(sample_rate),
            voice_clarity: VoiceClarity::new(sample_rate),
            smart_volume: SmartVolume::new(sample_rate),
            spatial_audio: SpatialAudio::new(sample_rate),
            limiter: Limiter::new(sample_rate),
        }
    }

    pub fn update_config(&mut self, cfg: &ChannelDspConfig) {
        self.ai_nc_cfg = cfg.ai_noise_cancel;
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
    pub fn process_interleaved_stereo(&mut self, buffer: &mut [f32]) -> f32 {
        // Optional Stereo AI Noise Cancellation (e.g. Incoming Chat voice cleanup)
        if self.ai_nc_cfg.enabled {
            let frames = buffer.len() / 2;
            self.scratch_l.clear();
            self.scratch_r.clear();
            for frame in buffer.chunks_exact(2) {
                self.scratch_l.push(frame[0]);
                self.scratch_r.push(frame[1]);
            }
            let vad_l = self.denoiser_l.process_block_with_model(
                &mut self.scratch_l,
                self.ai_nc_cfg.strength,
                self.ai_nc_cfg.model,
            );
            let vad_r = self.denoiser_r.process_block_with_model(
                &mut self.scratch_r,
                self.ai_nc_cfg.strength,
                self.ai_nc_cfg.model,
            );
            self.last_vad = vad_l.max(vad_r);
            for i in 0..frames {
                buffer[i * 2] = self.scratch_l[i];
                buffer[i * 2 + 1] = self.scratch_r[i];
            }
        } else {
            self.last_vad = 0.0;
        }

        let mut peak = 0.0_f32;
        for frame in buffer.chunks_exact_mut(2) {
            let (mut l, mut r) = (frame[0], frame[1]);
            (l, r) = self.eq.process_stereo(l, r);
            (l, r) = self.bass_boost.process_stereo(l, r);
            (l, r) = self.voice_clarity.process_stereo(l, r);
            (l, r) = self.smart_volume.process_stereo(l, r);
            (l, r) = self.spatial_audio.process_stereo(l, r);
            (l, r) = self.limiter.process_stereo(l, r);
            frame[0] = l;
            frame[1] = r;
            peak = peak.max(l.abs()).max(r.abs());
        }
        peak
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
pub struct MicTelemetry {
    pub peak: f32,
    pub rms: f32,
    pub vad_probability: f32,
    pub gate_open: bool,
    pub effective_gate_threshold_db: f32,
    pub compressor_gr_db: f32,
}

pub struct MicDspChain {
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
        let mut hpf = StereoBiquad::default();
        hpf.set_coeffs(BiquadCoeffs::from_params(
            BiquadParams {
                enabled: true,
                filter_type: FilterType::HighPass,
                freq_hz: 80.0,
                gain_db: 0.0,
                q: 0.707,
            },
            sample_rate,
        ));

        let mut chain = Self {
            cfg: MicDspConfig::default(),
            hpf,
            denoiser: AdaptiveAiDenoiser::new(),
            noise_reduction: NoiseReduction::new(),
            gate: NoiseGate::new(sample_rate),
            eq: ParametricEq10::new(sample_rate),
            de_esser: DeEsser::new(sample_rate),
            compressor: Compressor::new(sample_rate),
            limiter: Limiter::new(sample_rate),
            telemetry: MicTelemetry::default(),
        };
        let default_cfg = MicDspConfig::default();
        chain.update_config(&default_cfg);
        chain
    }

    pub fn update_config(&mut self, cfg: &MicDspConfig) {
        self.cfg = cfg.clone();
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
            self.denoiser.process_block_with_model(
                samples,
                self.cfg.ai_noise_cancel.strength,
                self.cfg.ai_noise_cancel.model,
            )
        } else {
            0.0
        };

        // 3. Noise Gate -> 10-Band EQ -> De-Esser -> Compressor -> Brickwall Limiter
        let mut peak = 0.0_f32;
        let mut sum_sq = 0.0_f32;
        for s in samples.iter_mut() {
            let mut x = self.gate.process_mono(*s);
            x = self.eq.process_mono(x);
            x = self.de_esser.process_mono(x);
            x = self.compressor.process_mono(x);
            x = self.limiter.process_mono(x);
            *s = x;
            peak = peak.max(x.abs());
            sum_sq += x * x;
        }

        let rms = (sum_sq / samples.len() as f32).sqrt();
        self.telemetry = MicTelemetry {
            peak,
            rms,
            vad_probability: vad,
            gate_open: self.gate.is_open(),
            effective_gate_threshold_db: self.gate.effective_threshold_db(),
            compressor_gr_db: self.compressor.gain_reduction_db(),
        };
        self.telemetry
    }
}
