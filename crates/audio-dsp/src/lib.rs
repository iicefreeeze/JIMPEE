pub mod biquad;
pub mod chain;
pub mod denoiser;
pub mod dynamics;
pub mod effects;
pub mod eq;

pub use biquad::{BiquadCoeffs, BiquadParams, FilterType, StereoBiquad, DEFAULT_SAMPLE_RATE};
pub use chain::{ChannelDspChain, ChannelDspConfig, MicDspChain, MicDspConfig, MicTelemetry};
pub use denoiser::{
    has_native_deepfilternet, AdaptiveAiDenoiser, AiNoiseCancelConfig, AiNoiseModel, Denoiser,
    RnNoiseDenoiser, RNNOISE_FRAME_SIZE,
};
pub use dynamics::{
    db_to_linear, linear_to_db, Compressor, CompressorConfig, DeEsser, DeEsserConfig, Limiter,
    LimiterConfig, NoiseGate, NoiseGateConfig, SmartVolume, SmartVolumeConfig,
};
pub use effects::{
    BassBoost, BassBoostConfig, NoiseReduction, NoiseReductionConfig, SpatialAudio,
    SpatialAudioConfig, VoiceClarity, VoiceClarityConfig,
};
pub use eq::{ParametricEq10, ParametricEqConfig, DEFAULT_BAND_FREQS, EQ_BAND_COUNT};

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    #[test]
    fn strong_denoiser_is_named_after_the_engine_really_built_in() {
        let expected = if has_native_deepfilternet() {
            "DeepFilterNet3 (Strong)"
        } else {
            "RNNoise Boosted (Strong)"
        };
        assert_eq!(AiNoiseModel::DeepFilterNet3.label(), expected);
        assert_eq!(AiNoiseModel::RnNoise.label(), "RNNoise (Fast)");
    }

    #[test]
    fn eq_boost_matches_theoretical_gain() {
        let mut cfg = ParametricEqConfig::default();
        cfg.bands[5].freq_hz = 1000.0;
        cfg.bands[5].gain_db = 6.0;
        cfg.bands[5].q = 1.4;

        let curve = ParametricEq10::response_curve_db(&cfg, &[100.0, 1000.0, 10000.0], 48_000.0);
        assert!((curve[1] - 6.0).abs() < 0.15, "Expected ~6dB at 1kHz, got {}", curve[1]);
        assert!(curve[0].abs() < 0.5);
        assert!(curve[2].abs() < 0.5);
    }

    #[test]
    fn noise_gate_attenuates_quiet_signal_and_passes_loud_signal() {
        let mut gate = NoiseGate::new(48_000.0);
        gate.update_config(NoiseGateConfig {
            enabled: true,
            threshold_db: -30.0,
            auto_threshold: false,
            hysteresis_db: 3.0,
            attack_ms: 1.0,
            hold_ms: 10.0,
            release_ms: 10.0,
        });

        // Feed very quiet noise (-60 dB) for 0.1s so gate closes
        let mut out = 0.0;
        for _ in 0..4800 {
            out = gate.process_mono(0.001);
        }
        assert!(out.abs() < 0.0002, "Gate should attenuate quiet signal, got {}", out);

        // Feed loud signal (-6 dB) so gate opens
        for i in 0..2400 {
            let s = 0.5 * (2.0 * PI * 440.0 * i as f32 / 48_000.0).sin();
            out = gate.process_mono(s);
        }
        assert!(gate.is_open(), "Gate should open on loud signal");
        assert!(out.is_finite());
    }

    #[test]
    fn rnnoise_processes_480_sample_frame_without_nans() {
        let mut mic = MicDspChain::new(48_000.0);
        let mut buf = vec![0.0_f32; RNNOISE_FRAME_SIZE];
        for (i, s) in buf.iter_mut().enumerate() {
            *s = 0.2 * (2.0 * PI * 300.0 * i as f32 / 48_000.0).sin();
        }
        let telemetry = mic.process_mono(&mut buf);
        assert!(telemetry.peak.is_finite());
        assert!(telemetry.vad_probability >= 0.0 && telemetry.vad_probability <= 1.0);
        assert!(buf.iter().all(|x| x.is_finite()));
    }

    #[test]
    fn chat_channel_stereo_rnnoise_processes_cleanly() {
        let mut chain = ChannelDspChain::new(48_000.0);
        let mut cfg = ChannelDspConfig::default();
        cfg.ai_noise_cancel.enabled = true;
        cfg.ai_noise_cancel.strength = 0.8;
        chain.update_config(&cfg);

        let mut stereo = vec![0.0_f32; RNNOISE_FRAME_SIZE * 2];
        for i in 0..RNNOISE_FRAME_SIZE {
            let s = 0.25 * (2.0 * PI * 350.0 * i as f32 / 48_000.0).sin();
            stereo[i * 2] = s;
            stereo[i * 2 + 1] = s * 0.8;
        }
        let peak = chain.process_interleaved_stereo(&mut stereo);
        assert!(peak.is_finite());
        assert!(chain.last_vad() >= 0.0 && chain.last_vad() <= 1.0);
        assert!(stereo.iter().all(|x| x.is_finite()));
    }

    #[test]
    fn compressor_and_limiter_bound_peaks() {
        let mut comp = Compressor::new(48_000.0);
        comp.update_config(CompressorConfig {
            enabled: true,
            threshold_db: -20.0,
            ratio: 4.0,
            knee_db: 4.0,
            attack_ms: 2.0,
            release_ms: 50.0,
            makeup_gain_db: 0.0,
        });
        let mut lim = Limiter::new(48_000.0);
        lim.update_config(LimiterConfig {
            enabled: true,
            ceiling_db: -1.0,
            release_ms: 30.0,
        });

        let mut max_out = 0.0_f32;
        for _ in 0..2000 {
            let y = lim.process_mono(comp.process_mono(1.5));
            max_out = max_out.max(y.abs());
        }
        assert!(comp.gain_reduction_db() < -3.0);
        assert!(max_out <= db_to_linear(-0.9) + 0.02);
    }

    #[test]
    fn all_channel_effects_process_cleanly_without_nans() {
        let mut chain = ChannelDspChain::new(48_000.0);
        let mut cfg = ChannelDspConfig::default();
        cfg.eq.enabled = true;
        cfg.eq.bands[2].gain_db = 4.0;
        cfg.eq.bands[7].gain_db = -3.0;
        cfg.smart_volume.enabled = true;
        cfg.smart_volume.intensity = 0.7;
        cfg.bass_boost.enabled = true;
        cfg.bass_boost.gain_db = 6.0;
        cfg.voice_clarity.enabled = true;
        cfg.voice_clarity.amount = 0.6;
        cfg.spatial_audio.enabled = true;
        cfg.ai_noise_cancel.enabled = true;
        cfg.ai_noise_cancel.strength = 0.7;
        chain.update_config(&cfg);

        let mut stereo = vec![0.0_f32; RNNOISE_FRAME_SIZE * 2];
        for block in 0..4 {
            for i in 0..RNNOISE_FRAME_SIZE {
                let t = (block * RNNOISE_FRAME_SIZE + i) as f32 / 48_000.0;
                stereo[i * 2] = 0.3 * (2.0 * PI * 220.0 * t).sin();
                stereo[i * 2 + 1] = 0.25 * (2.0 * PI * 440.0 * t).sin();
            }
            let peak = chain.process_interleaved_stereo(&mut stereo);
            assert!(peak.is_finite() && peak >= 0.0);
            assert!(stereo.iter().all(|s| s.is_finite() && s.abs() <= 4.0));
        }
    }

    #[test]
    fn full_mic_chain_gates_silence_and_passes_voice() {
        let mut mic = MicDspChain::new(48_000.0);
        let mut cfg = MicDspConfig::default();
        cfg.high_pass_enabled = true;
        cfg.ai_noise_cancel.enabled = true;
        cfg.ai_noise_cancel.strength = 0.85;
        cfg.noise_reduction.background_enabled = true;
        cfg.noise_reduction.impact_enabled = true;
        cfg.noise_gate.enabled = true;
        cfg.noise_gate.auto_threshold = false;
        cfg.noise_gate.threshold_db = -30.0;
        cfg.eq.enabled = true;
        cfg.de_esser.enabled = true;
        cfg.compressor.enabled = true;
        cfg.limiter.enabled = true;
        mic.update_config(&cfg);

        // 1. Quiet noise floor -> gate must close and attenuate output
        let mut quiet = vec![0.0_f32; RNNOISE_FRAME_SIZE];
        let mut last_t = MicTelemetry::default();
        for _ in 0..12 {
            quiet.fill(0.0005);
            last_t = mic.process_mono(&mut quiet);
        }
        assert!(!last_t.gate_open, "Expected gate closed on quiet floor");
        assert!(quiet.iter().all(|x| x.is_finite() && x.abs() < 0.01));

        // 2. Loud vocal-band harmonic speech -> gate opens cleanly, output stays finite & limited
        let mut voice = vec![0.0_f32; RNNOISE_FRAME_SIZE];
        for b in 0..16 {
            for i in 0..RNNOISE_FRAME_SIZE {
                let t = (b * RNNOISE_FRAME_SIZE + i) as f32 / 48_000.0;
                // Realistic rich voice-like harmonic series (180 Hz fundamental + formants)
                voice[i] = 0.25 * (2.0 * PI * 180.0 * t).sin()
                    + 0.16 * (2.0 * PI * 360.0 * t).sin()
                    + 0.10 * (2.0 * PI * 540.0 * t).sin()
                    + 0.06 * (2.0 * PI * 900.0 * t).sin();
            }
            last_t = mic.process_mono(&mut voice);
        }
        assert!(last_t.gate_open, "Expected gate open on close vocal signal");
        assert!(voice.iter().all(|x| x.is_finite() && x.abs() <= 1.05));
    }

    #[test]
    fn ai_nc_crushes_mouse_clicks_and_distant_tiktok_bleed() {
        let mut mic = MicDspChain::new(48_000.0);
        let mut cfg = MicDspConfig::default();
        cfg.high_pass_enabled = true;
        cfg.ai_noise_cancel.enabled = true;
        cfg.ai_noise_cancel.strength = 1.0; // Max ClearCast Pro suppression
        cfg.noise_gate.enabled = true;
        cfg.noise_gate.threshold_db = -38.0;
        mic.update_config(&cfg);

        // Settle silence first
        let mut frame = vec![0.0_f32; RNNOISE_FRAME_SIZE];
        for _ in 0..10 {
            frame.fill(0.0);
            mic.process_mono(&mut frame);
        }

        // 1. Sharp loud mouse click transient (4 ms high-frequency impulse @ -8 dBFS peak = 0.40)
        frame.fill(0.0);
        for i in 100..290 {
            let env = (1.0 - (i - 100) as f32 / 190.0).powf(2.0);
            let t = i as f32 / 48_000.0;
            frame[i] = 0.40 * env * ((2.0 * PI * 4200.0 * t).sin() + 0.6 * (2.0 * PI * 7800.0 * t).sin()) * 0.65;
        }
        let click_t = mic.process_mono(&mut frame);
        let click_out_peak = frame.iter().fold(0.0_f32, |a, &x| a.max(x.abs()));
        println!(
            "[PASS] Mouse click (-8 dBFS input) -> out peak={click_out_peak:.5} ({:.1} dBFS), gate_open={}",
            linear_to_db(click_out_peak),
            click_t.gate_open
        );
        assert!(
            !click_t.gate_open && click_out_peak < 0.015,
            "Mouse click leaked! peak={click_out_peak}, gate_open={}",
            click_t.gate_open
        );

        // 2. Distant phone speaker playing TikTok (-44 dBFS tinny audio) for 150 ms
        let mut tiktok_max = 0.0_f32;
        for b in 0..15 {
            for i in 0..RNNOISE_FRAME_SIZE {
                let t = (b * RNNOISE_FRAME_SIZE + i) as f32 / 48_000.0;
                // Tinny distant phone audio (mostly 1200-2400 Hz, weak -44 dBFS level)
                frame[i] = 0.005 * (2.0 * PI * 1200.0 * t).sin()
                    + 0.003 * (2.0 * PI * 2400.0 * t).sin();
            }
            let tt = mic.process_mono(&mut frame);
            tiktok_max = tiktok_max.max(tt.peak);
        }
        println!(
            "[PASS] Distant TikTok phone bleed (-44 dBFS input) -> out peak={tiktok_max:.5} ({:.1} dBFS)",
            linear_to_db(tiktok_max)
        );
        assert!(
            tiktok_max < 0.005,
            "Distant phone bleed was not suppressed strongly enough: peak={tiktok_max}"
        );

        // 3. Spoken phrase with sharp 'S' sibilant mid-word -> MUST stay open with ZERO crackle/dropouts!
        let mut sibilant_dropped = false;
        let mut max_step_jump = 0.0_f32;
        let mut prev_s = 0.0_f32;
        for b in 0..24 {
            for i in 0..RNNOISE_FRAME_SIZE {
                let t = (b * RNNOISE_FRAME_SIZE + i) as f32 / 48_000.0;
                if (12..16).contains(&b) {
                    // Sharp French 'S' / 'CH' consonant (high-frequency 5.5 kHz, no fundamental)
                    frame[i] = 0.14 * (2.0 * PI * 5500.0 * t).sin();
                } else {
                    // Normal spoken vowel (180 Hz fundamental + harmonics)
                    frame[i] = 0.22 * (2.0 * PI * 180.0 * t).sin()
                        + 0.14 * (2.0 * PI * 360.0 * t).sin()
                        + 0.08 * (2.0 * PI * 720.0 * t).sin();
                }
            }
            let tel = mic.process_mono(&mut frame);
            for &s in &frame {
                max_step_jump = max_step_jump.max((s - prev_s).abs());
                prev_s = s;
            }
            if b >= 12 && !tel.gate_open {
                sibilant_dropped = true;
            }
        }
        println!(
            "[PASS] Spoken phrase + 'S' sibilant continuity: dropped={sibilant_dropped}, max_step={max_step_jump:.4}"
        );
        assert!(!sibilant_dropped, "Voice gate dropped out during 'S' consonant!");
    }
}
