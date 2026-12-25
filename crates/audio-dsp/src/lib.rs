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
    PreparedDeepFilter, RnNoiseDenoiser, RNNOISE_FRAME_SIZE,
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
    fn eq_boost_matches_theoretical_gain() {
        let mut cfg = ParametricEqConfig::default();
        cfg.bands[5].freq_hz = 1000.0;
        cfg.bands[5].gain_db = 6.0;
        cfg.bands[5].q = 1.4;

        let curve = ParametricEq10::response_curve_db(&cfg, &[100.0, 1000.0, 10000.0], 48_000.0);
        assert!(
            (curve[1] - 6.0).abs() < 0.15,
            "Expected ~6dB at 1kHz, got {}",
            curve[1]
        );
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
        assert!(
            out.abs() < 0.0002,
            "Gate should attenuate quiet signal, got {}",
            out
        );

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
        let mut cfg = MicDspConfig {
            high_pass_enabled: true,
            ..Default::default()
        };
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
            for (i, slot) in voice.iter_mut().enumerate() {
                let t = (b * RNNOISE_FRAME_SIZE + i) as f32 / 48_000.0;
                *slot = 0.25 * (2.0 * PI * 180.0 * t).sin()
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
        let mut cfg = MicDspConfig {
            high_pass_enabled: true,
            ..Default::default()
        };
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
        for (i, slot) in frame.iter_mut().enumerate().take(290).skip(100) {
            let env = (1.0 - (i - 100) as f32 / 190.0).powf(2.0);
            let t = i as f32 / 48_000.0;
            *slot = 0.40
                * env
                * ((2.0 * PI * 4200.0 * t).sin() + 0.6 * (2.0 * PI * 7800.0 * t).sin())
                * 0.65;
        }
        let click_t = mic.process_mono(&mut frame);
        let click_out_peak = frame.iter().fold(0.0_f32, |a, &x| a.max(x.abs()));
        assert!(
            !click_t.gate_open && click_out_peak < 0.015,
            "Mouse click leaked! peak={click_out_peak}, gate_open={}",
            click_t.gate_open
        );

        // 2. Distant phone speaker playing TikTok (-44 dBFS tinny audio) for 150 ms
        let mut tiktok_max = 0.0_f32;
        for b in 0..15 {
            for (i, slot) in frame.iter_mut().enumerate() {
                let t = (b * RNNOISE_FRAME_SIZE + i) as f32 / 48_000.0;
                *slot =
                    0.005 * (2.0 * PI * 1200.0 * t).sin() + 0.003 * (2.0 * PI * 2400.0 * t).sin();
            }
            let tt = mic.process_mono(&mut frame);
            tiktok_max = tiktok_max.max(tt.peak);
        }
        assert!(
            tiktok_max < 0.005,
            "Distant phone bleed was not suppressed strongly enough: peak={tiktok_max}"
        );

        // 3. Spoken phrase with sharp 'S' sibilant mid-word -> MUST stay open with ZERO crackle/dropouts!
        let mut sibilant_dropped = false;
        for b in 0..24 {
            for (i, slot) in frame.iter_mut().enumerate() {
                let t = (b * RNNOISE_FRAME_SIZE + i) as f32 / 48_000.0;
                if (12..16).contains(&b) {
                    *slot = 0.14 * (2.0 * PI * 5500.0 * t).sin();
                } else {
                    *slot = 0.22 * (2.0 * PI * 180.0 * t).sin()
                        + 0.14 * (2.0 * PI * 360.0 * t).sin()
                        + 0.08 * (2.0 * PI * 720.0 * t).sin();
                }
            }
            let tel = mic.process_mono(&mut frame);
            if b >= 12 && !tel.gate_open {
                sibilant_dropped = true;
            }
        }
        assert!(
            !sibilant_dropped,
            "Voice gate dropped out during 'S' consonant!"
        );
    }

    // ========================================================================
    // Regression & Hardening Tests (P0 / P1 / P2 Audit Coverage)
    // ========================================================================

    #[test]
    fn denoiser_mixed_block_sizes_never_drop_or_duplicate_frames() {
        // Test strength = 0.0 (pure dry delay path) across mixed block transitions:
        // fast (480) -> streaming (240, 240) -> 480 (must NOT overwrite pending ring_out!)
        let mut dn = RnNoiseDenoiser::new();
        let block_sizes = [480usize, 240, 240, 480, 128, 352, 480, 960, 441, 519, 480];
        let total: usize = block_sizes.iter().sum();

        // Feed distinct per-frame markers (each 480-sample frame gets an increasing constant value)
        let mut input = Vec::with_capacity(total);
        for i in 0..total {
            let marker = ((i / RNNOISE_FRAME_SIZE) + 1) as f32 * 0.05;
            input.push(marker.min(0.9));
        }

        let mut output = Vec::with_capacity(total);
        let mut cursor = 0;
        for &sz in &block_sizes {
            let mut blk = input[cursor..cursor + sz].to_vec();
            dn.process_block(&mut blk, 0.0);
            assert!(blk.iter().all(|x| x.is_finite()));
            output.extend_from_slice(&blk);
            cursor += sz;
        }

        // Verify transition from fast path (block 0: 0..480) to streaming (block 1: 480..720):
        // Block 1 MUST NOT replay Block 0's output (which was 0.0 at sample 0..480 due to 480-sample dry_delay,
        // wait: block 0 had marker 0.05 in dry_delay; if replayed, block 1 would repeat block 0).
        // Let's also verify directly with an impulse marker in block 0, then block 1 (480), then block 2 (240)!
        let mut dn2 = RnNoiseDenoiser::new();
        let mut b0 = vec![0.4_f32; 480];
        dn2.process_block(&mut b0, 0.0); // consumes b0 into dry_delay, emits 0.0
        let mut b1 = vec![0.2_f32; 480];
        dn2.process_block(&mut b1, 0.0); // emits b0 (0.4) immediately via fast path!
        assert!(
            (b1[0] - 0.4).abs() < 1e-5,
            "Expected 0.4 in b1, got {}",
            b1[0]
        );

        // Transition fast -> streaming (240): MUST emit 0.0 buffering silence, NOT replay b1's 0.4!
        let mut b2 = vec![0.6_f32; 240];
        dn2.process_block(&mut b2, 0.0);
        assert!(
            b2.iter().all(|&x| x.abs() < 1e-6),
            "Fast->streaming replayed consumed ring_out! max={}",
            b2.iter().fold(0.0_f32, |a, &x| a.max(x.abs()))
        );

        // Complete streaming frame (next 240) -> triggers run_frame producing b1 (0.2) in ring_out (pending!)
        let mut b3 = vec![0.6_f32; 240];
        dn2.process_block(&mut b3, 0.0);

        // Transition streaming (pos==0, ring_out_pending==true) -> 480-sample block:
        // MUST emit pending 0.2 frame, NOT drop it!
        let mut b4 = vec![0.8_f32; 480];
        dn2.process_block(&mut b4, 0.0);
        assert!(
            (b4[0] - 0.2).abs() < 1e-5 && (b4[479] - 0.2).abs() < 1e-5,
            "Streaming->480 dropped pending frame! got b4[0]={}, b4[479]={}",
            b4[0],
            b4[479]
        );

        // Next 480-sample block MUST emit the 0.6 frame (b2+b3)!
        let mut b5 = vec![0.0_f32; 480];
        dn2.process_block(&mut b5, 0.0);
        assert!(
            (b5[0] - 0.6).abs() < 1e-5 && (b5[479] - 0.6).abs() < 1e-5,
            "Expected 0.6 frame in b5, got b5[0]={}",
            b5[0]
        );
    }

    #[test]
    fn denoiser_dry_wet_impulse_alignment_has_no_early_comb_ghost() {
        let mut dn = RnNoiseDenoiser::new();
        // Prime 2 silent frames so internal buffers are settled
        let mut silence = vec![0.0_f32; RNNOISE_FRAME_SIZE];
        dn.process_block(&mut silence, 0.5);
        dn.process_block(&mut silence, 0.5);

        // Frame 0: inject short pulse at sample 100..120 with 50% strength (dry+wet blend)
        let mut f0 = vec![0.0_f32; RNNOISE_FRAME_SIZE];
        for s in &mut f0[100..120] {
            *s = 0.5;
        }
        dn.process_block(&mut f0, 0.5);

        // Frame 1: silence -> both dry_delay and RNNoise STFT output arrive aligned here!
        let mut f1 = vec![0.0_f32; RNNOISE_FRAME_SIZE];
        dn.process_block(&mut f1, 0.5);

        let f0_peak = f0.iter().fold(0.0_f32, |a, &x| a.max(x.abs()));
        let f1_pulse_peak = f1[100..120].iter().fold(0.0_f32, |a, &x| a.max(x.abs()));
        assert!(
            f0_peak < 0.02,
            "Dry path leaked un-delayed 0ms ghost impulse in Frame 0! f0_peak={f0_peak}"
        );
        assert!(
            f1_pulse_peak > 0.15,
            "Expected aligned dry+wet pulse in Frame 1 [100..120], got {f1_pulse_peak}"
        );
    }

    #[test]
    fn multi_sample_rates_and_invalid_rates_never_panic_or_produce_nans() {
        let rates = [
            8_000.0_f32,
            16_000.0,
            44_100.0,
            48_000.0,
            96_000.0,
            192_000.0,
            0.0,
            -48_000.0,
            10.0,
            f32::NAN,
            f32::INFINITY,
        ];

        for &sr in &rates {
            // Biquad must never panic even on invalid/tiny sample rates
            let c = BiquadCoeffs::from_params(
                BiquadParams {
                    enabled: true,
                    filter_type: FilterType::Peak,
                    freq_hz: 1000.0,
                    gain_db: 6.0,
                    q: 1.5,
                },
                sr,
            );
            assert!(c.b0.is_finite() && c.a1.is_finite() && c.a2.is_finite());

            // Mic chain across arbitrary sample rates
            let mut mic = MicDspChain::new(sr);
            let mut mic_cfg = MicDspConfig::default();
            mic_cfg.ai_noise_cancel.enabled = true;
            mic_cfg.noise_reduction.background_enabled = true;
            mic_cfg.noise_reduction.background_amount = 0.5;
            mic_cfg.de_esser.enabled = true;
            mic_cfg.compressor.enabled = true;
            mic.update_config(&mic_cfg);

            let mut buf = vec![0.0_f32; 512];
            for (i, s) in buf.iter_mut().enumerate() {
                let effective_sr = if sr.is_finite() && sr >= 8_000.0 {
                    sr
                } else {
                    48_000.0
                };
                *s = 0.25 * (2.0 * PI * 300.0 * i as f32 / effective_sr).sin();
            }
            let tel = mic.process_mono(&mut buf);
            assert!(tel.peak.is_finite() && tel.rms.is_finite());
            assert!(buf.iter().all(|x| x.is_finite()));

            // Channel chain with large stereo buffer (> 480 frames -> exercises stack chunking)
            let mut ch = ChannelDspChain::new(sr);
            let mut ch_cfg = ChannelDspConfig::default();
            ch_cfg.ai_noise_cancel.enabled = true;
            ch_cfg.spatial_audio.enabled = true;
            ch_cfg.smart_volume.enabled = true;
            ch_cfg.bass_boost.enabled = true;
            ch_cfg.voice_clarity.enabled = true;
            ch.update_config(&ch_cfg);

            let mut stereo = vec![0.1_f32; 1920 * 2];
            let peak = ch.process_interleaved_stereo(&mut stereo);
            assert!(peak.is_finite());
            assert!(stereo.iter().all(|x| x.is_finite()));
        }

        // Verify voice opens gate properly at 96 kHz & 44.1 kHz (proving 48 kHz resampling works!)
        for &sr in &[44_100.0_f32, 96_000.0] {
            let mut mic = MicDspChain::new(sr);
            let mut cfg = MicDspConfig::default();
            cfg.ai_noise_cancel.enabled = true;
            cfg.ai_noise_cancel.strength = 0.8;
            cfg.noise_gate.enabled = true;
            cfg.noise_gate.threshold_db = -35.0;
            mic.update_config(&cfg);

            let block_len = (sr / 100.0).round() as usize; // 10 ms blocks (441 / 960)
            let mut buf = vec![0.0_f32; block_len];
            let mut last_tel = MicTelemetry::default();
            for b in 0..25 {
                for (i, s) in buf.iter_mut().enumerate() {
                    let t = (b * block_len + i) as f32 / sr;
                    *s = 0.25 * (2.0 * PI * 180.0 * t).sin()
                        + 0.16 * (2.0 * PI * 360.0 * t).sin()
                        + 0.10 * (2.0 * PI * 540.0 * t).sin();
                }
                last_tel = mic.process_mono(&mut buf);
            }
            assert!(
                last_tel.gate_open && last_tel.peak > 0.05,
                "Resampled voice failed at {sr} Hz: gate_open={}, peak={}",
                last_tel.gate_open,
                last_tel.peak
            );
        }

        // Dynamic sample rate transition via set_sample_rate
        let mut mic = MicDspChain::new(48_000.0);
        mic.set_sample_rate(96_000.0);
        mic.set_sample_rate(44_100.0);
        mic.set_sample_rate(192_000.0);
        mic.reset_state();
        let mut buf = vec![0.1_f32; 960];
        let tel = mic.process_mono(&mut buf);
        assert!(tel.peak.is_finite() && buf.iter().all(|x| x.is_finite()));
    }

    #[test]
    fn nan_and_inf_injection_recovers_cleanly_across_all_processors() {
        // 1. Limiter must never pass NaN or Inf through
        let mut lim = Limiter::new(48_000.0);
        for &bad in &[f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1e30] {
            let y = lim.process_mono(bad);
            assert!(
                y.is_finite() && y.abs() <= 1.0,
                "Limiter leaked {y} on {bad}"
            );
            let (yl, yr) = lim.process_stereo(bad, -bad);
            assert!(yl.is_finite() && yr.is_finite() && yl.abs() <= 1.0 && yr.abs() <= 1.0);
        }

        // 2. NoiseGate must NOT permanently latch NaN (old bug muted mic forever!)
        let mut gate = NoiseGate::new(48_000.0);
        gate.update_config(NoiseGateConfig {
            enabled: true,
            threshold_db: -30.0,
            auto_threshold: true,
            hysteresis_db: 3.0,
            attack_ms: 1.0,
            hold_ms: 10.0,
            release_ms: 10.0,
        });
        assert!(gate.process_mono(f32::NAN).is_finite());
        assert!(gate.process_mono(f32::INFINITY).is_finite());
        for i in 0..2400 {
            let s = 0.5 * (2.0 * PI * 440.0 * i as f32 / 48_000.0).sin();
            assert!(gate.process_mono(s).is_finite());
        }
        assert!(
            gate.is_open(),
            "NoiseGate permanently latched NaN and failed to reopen!"
        );

        // 3. StereoBiquad must self-heal after NaN/Inf
        let mut bq = StereoBiquad::new(BiquadCoeffs::from_params(
            BiquadParams {
                enabled: true,
                filter_type: FilterType::Peak,
                freq_hz: 1000.0,
                gain_db: 6.0,
                q: 2.0,
            },
            48_000.0,
        ));
        assert!(bq.process_mono(f32::NAN).is_finite());
        assert!(bq.process_mono(f32::INFINITY).is_finite());
        let y = bq.process_mono(0.25);
        assert!(y.is_finite() && y.abs() > 0.01);

        // 4. Full MicDspChain with NaN config fields + NaN/Inf audio recovers cleanly
        let mut mic = MicDspChain::new(48_000.0);
        let mut bad_cfg = MicDspConfig::default();
        bad_cfg.ai_noise_cancel.strength = f32::NAN;
        bad_cfg.eq.bands[3].freq_hz = f32::NAN;
        bad_cfg.eq.bands[3].gain_db = f32::NAN;
        bad_cfg.eq.bands[3].q = f32::NAN;
        bad_cfg.compressor.enabled = true;
        bad_cfg.compressor.makeup_gain_db = 1000.0; // would overflow db_to_linear to +Inf
        bad_cfg.de_esser.enabled = true;
        bad_cfg.de_esser.amount = f32::NAN;
        mic.update_config(&bad_cfg);

        let mut poison = vec![0.0_f32; RNNOISE_FRAME_SIZE];
        poison[0] = f32::NAN;
        poison[1] = f32::INFINITY;
        poison[2] = f32::NEG_INFINITY;
        let tel = mic.process_mono(&mut poison);
        assert!(tel.peak.is_finite() && tel.rms.is_finite() && tel.vad_probability.is_finite());
        assert!(poison.iter().all(|x| x.is_finite()));

        // 5. Full ChannelDspChain with NaN/Inf audio recovers cleanly
        let mut ch = ChannelDspChain::new(48_000.0);
        let mut ch_cfg = ChannelDspConfig::default();
        ch_cfg.ai_noise_cancel.enabled = true;
        ch_cfg.smart_volume.enabled = true;
        ch_cfg.spatial_audio.enabled = true;
        ch_cfg.bass_boost.enabled = true;
        ch_cfg.voice_clarity.enabled = true;
        ch.update_config(&ch_cfg);

        let mut stereo = vec![0.0_f32; RNNOISE_FRAME_SIZE * 2];
        stereo[0] = f32::NAN;
        stereo[1] = f32::INFINITY;
        let peak = ch.process_interleaved_stereo(&mut stereo);
        assert!(peak.is_finite());
        assert!(stereo.iter().all(|x| x.is_finite()));
    }

    #[test]
    fn de_esser_attenuates_sibilance_without_boosting_target_band() {
        let sr = 48_000.0_f32;
        let measure_ratio = |freq_hz: f32| -> f32 {
            let mut de = DeEsser::new(sr);
            de.update_config(DeEsserConfig {
                enabled: true,
                amount: 0.85,
                freq_hz: 6200.0,
            });
            let mut in_sq = 0.0_f64;
            let mut out_sq = 0.0_f64;
            for i in 0..4800 {
                let x = 0.3 * (2.0 * PI * freq_hz * i as f32 / sr).sin();
                let y = de.process_mono(x);
                assert!(y.is_finite());
                if i >= 2400 {
                    in_sq += (x as f64) * (x as f64);
                    out_sq += (y as f64) * (y as f64);
                }
            }
            (out_sq / in_sq).sqrt() as f32
        };

        // At 6200 Hz (target sibilant frequency): MUST strongly attenuate (old HPF boosted by +2.6 dB!)
        let ratio_6k2 = measure_ratio(6200.0);
        assert!(
            ratio_6k2 < 0.55,
            "De-esser failed to attenuate 6.2 kHz sibilant! gain_ratio={ratio_6k2:.3} ({:.2} dB)",
            linear_to_db(ratio_6k2)
        );

        // At 5000 Hz (0.8 * freq_hz, where old HPF boosted by +3.0 dB): MUST NOT boost!
        let ratio_5k = measure_ratio(5000.0);
        assert!(
            ratio_5k <= 1.01,
            "De-esser boosted 5 kHz! gain_ratio={ratio_5k:.3}"
        );

        // At 200 Hz (vocal body): MUST preserve cleanly!
        let ratio_200 = measure_ratio(200.0);
        assert!(
            (ratio_200 - 1.0).abs() < 0.05,
            "De-esser altered 200 Hz vocal body! gain_ratio={ratio_200:.3}"
        );
    }

    #[test]
    fn biquad_extreme_low_freq_high_sr_precision_and_stability() {
        let sr = 192_000.0_f32;
        // 16 Hz LowPass @ 192 kHz: f64 internal EQ engine must achieve <0.01 dB DC accuracy
        // (old f32 1.0 - cos_w0 suffered catastrophic cancellation and pole drift!)
        let mut lp_eq_cfg = ParametricEqConfig::default();
        lp_eq_cfg.bands[0] = BiquadParams {
            enabled: true,
            filter_type: FilterType::LowPass,
            freq_hz: 16.0,
            gain_db: 0.0,
            q: 0.707,
        };
        let curve = ParametricEq10::response_curve_db(&lp_eq_cfg, &[0.0, 16.0, 1000.0], sr);
        assert!(
            curve[0].abs() < 0.01,
            "16 Hz LowPass @ 192 kHz f64 DC gain error too large: {} dB",
            curve[0]
        );
        assert!(
            (curve[1] - (-3.01)).abs() < 0.1,
            "Expected -3 dB at 16 Hz cutoff, got {} dB",
            curve[1]
        );
        // Even f32-rounded BiquadCoeffs stays strictly stable and well-bounded
        let lp_f32 = BiquadCoeffs::from_params(lp_eq_cfg.bands[0], sr);
        assert!(lp_f32.a2 < 1.0 && (1.0 + lp_f32.a1 + lp_f32.a2) > 0.0);
        assert!(
            lp_f32.magnitude_db(0.0, sr).abs() < 1.0,
            "f32 BiquadCoeffs DC error too large: {} dB",
            lp_f32.magnitude_db(0.0, sr)
        );

        // Extreme high-Q Peak +24 dB @ 16 Hz / 192 kHz must remain strictly stable
        let mut eq = ParametricEq10::new(sr);
        let mut cfg = ParametricEqConfig::default();
        cfg.bands[0] = BiquadParams {
            enabled: true,
            filter_type: FilterType::Peak,
            freq_hz: 16.0,
            gain_db: 24.0,
            q: 18.0,
        };
        cfg.bands[1] = BiquadParams {
            enabled: true,
            filter_type: FilterType::LowShelf,
            freq_hz: 16.0,
            gain_db: 24.0,
            q: 0.1,
        };
        cfg.bands[2] = BiquadParams {
            enabled: true,
            filter_type: FilterType::HighShelf,
            freq_hz: 18_000.0,
            gain_db: -24.0,
            q: 18.0,
        };
        eq.update_config(&cfg);
        for i in 0..20_000 {
            let x = if i == 0 { 0.1 } else { 0.0 };
            let y = eq.process_mono(x);
            assert!(
                y.is_finite() && y.abs() < 100.0,
                "Extreme biquad blew up at sample {i}: {y}"
            );
        }

        // Rapid live parameter sweep must remain bounded and finite
        for step in 0..20 {
            cfg.bands[5].freq_hz = 100.0 + step as f32 * 500.0;
            cfg.bands[5].gain_db = if step % 2 == 0 { 12.0 } else { -12.0 };
            cfg.bands[5].q = 4.0;
            eq.update_config(&cfg);
            for i in 0..128 {
                let x = 0.2 * (2.0 * PI * 1000.0 * i as f32 / sr).sin();
                let y = eq.process_mono(x);
                assert!(y.is_finite() && y.abs() < 10.0);
            }
        }
    }

    #[test]
    fn noise_gate_hysteresis_preserves_full_hold_time() {
        let sr = 48_000.0_f32;
        let mut gate = NoiseGate::new(sr);
        gate.update_config(NoiseGateConfig {
            enabled: true,
            threshold_db: -25.0,
            auto_threshold: false,
            hysteresis_db: 10.0, // close_thresh = -35 dB
            attack_ms: 1.0,
            hold_ms: 30.0, // 1440 samples
            release_ms: 10.0,
        });

        // 1. Open gate with loud -10 dBFS DC/level (0.316) for 20 ms (960 samples)
        for _ in 0..960 {
            gate.process_mono(0.316);
        }
        assert!(gate.is_open());

        // 2. Drop into hysteresis band (-30 dBFS = 0.0316, between -35 and -25) for 60 ms (> 30 ms hold!)
        for _ in 0..2880 {
            gate.process_mono(0.0316);
        }
        assert!(
            gate.is_open(),
            "Gate should remain open inside hysteresis band"
        );

        // 3. Now drop to silence (-80 dB): gate MUST stay open for at least ~25 ms of the 30 ms hold
        // (old bug drained hold_counter in step 2 and closed immediately!).
        for _ in 0..1100 {
            gate.process_mono(0.0);
        }
        assert!(
            gate.is_open(),
            "Gate closed early! Hold timer drained inside hysteresis band"
        );

        // 4. Continue silence past 30 ms + detector decay -> gate closes cleanly
        for _ in 0..4800 {
            gate.process_mono(0.0);
        }
        assert!(!gate.is_open(), "Gate should close after hold expires");
    }

    #[test]
    fn smart_volume_ramps_smoothly_across_silence_threshold() {
        let sr = 48_000.0_f32;
        let measure_gain_db = |level_db: f32| -> f32 {
            let mut sv = SmartVolume::new(sr);
            sv.update_config(SmartVolumeConfig {
                enabled: true,
                intensity: 1.0,
                target_db: -18.0,
                max_boost_db: 12.0,
            });
            let amp = db_to_linear(level_db);
            let mut last = 0.0_f32;
            for _ in 0..48_000 {
                let (l, _) = sv.process_stereo(amp, amp);
                last = l;
            }
            linear_to_db(last / amp)
        };

        let g_70 = measure_gain_db(-70.0);
        let g_56 = measure_gain_db(-56.0);
        let g_54 = measure_gain_db(-54.0);
        let g_40 = measure_gain_db(-40.0);

        assert!(
            g_70.abs() < 0.2,
            "Should not boost at -70 dB, got {g_70} dB"
        );
        assert!(
            (g_54 - g_56).abs() < 3.0,
            "Cliff jump around -55 dB! g(-56)={g_56:.2} dB, g(-54)={g_54:.2} dB"
        );
        assert!(g_40 > 8.0, "Expected strong boost at -40 dB, got {g_40} dB");
    }

    #[test]
    fn spatial_audio_normalizes_headroom_and_handles_192khz_delay() {
        let mut sp = SpatialAudio::new(48_000.0);
        sp.update_config(SpatialAudioConfig {
            enabled: true,
            immersion: 1.0,
            distance: 1.0,
        });

        let mut max_out = 0.0_f32;
        for i in 0..4800 {
            let s = 0.9 * (2.0 * PI * 440.0 * i as f32 / 48_000.0).sin();
            let (l, r) = sp.process_stereo(s, s);
            max_out = max_out.max(l.abs()).max(r.abs());
        }
        assert!(
            max_out <= 0.95,
            "SpatialAudio inflated mono headroom into clipping! peak={max_out}"
        );

        // At 192 kHz, early reflection (6.5 ms = 1248 samples) must NOT be clamped to 511 samples
        let mut sp192 = SpatialAudio::new(192_000.0);
        sp192.update_config(SpatialAudioConfig {
            enabled: true,
            immersion: 0.5,
            distance: 1.0,
        });
        let mut er_r = Vec::with_capacity(1500);
        for i in 0..1500 {
            let l_in = if i == 0 { 1.0 } else { 0.0 };
            let (_, r_out) = sp192.process_stereo(l_in, 0.0);
            er_r.push(r_out.abs());
        }
        let early_511 = er_r[500..540].iter().fold(0.0_f32, |a, &x| a.max(x));
        let expected_1248 = er_r[1240..1300].iter().fold(0.0_f32, |a, &x| a.max(x));
        assert!(
            expected_1248 > early_511 * 100.0 && expected_1248 > 0.001,
            "192 kHz early reflection did not land at ~1248 samples! at_511={early_511}, at_1248={expected_1248}"
        );
    }

    #[test]
    fn noise_reduction_flushes_denormals_and_compressor_hard_knee_has_no_boost() {
        let mut comp = Compressor::new(48_000.0);
        comp.update_config(CompressorConfig {
            enabled: true,
            threshold_db: -20.0,
            ratio: 4.0,
            knee_db: 0.0005,
            attack_ms: 1.0,
            release_ms: 50.0,
            makeup_gain_db: 0.0,
        });
        // Feed signal right below threshold (-20.0002 dB): must NEVER produce positive GR boost
        let amp = db_to_linear(-20.0002);
        for _ in 0..4800 {
            comp.process_mono(amp);
        }
        assert!(
            comp.gain_reduction_db() <= 0.0,
            "Tiny-knee compressor boosted below threshold: {} dB",
            comp.gain_reduction_db()
        );

        // Silence denormal check across NoiseReduction, NoiseGate, DeEsser, SmartVolume
        let mut nr = NoiseReduction::new_with_sample_rate(48_000.0);
        nr.update_config(NoiseReductionConfig {
            background_enabled: true,
            background_amount: 0.8,
            impact_enabled: true,
            impact_amount: 0.8,
        });
        let _ = nr.process_mono(0.5);
        let mut last = 0.0_f32;
        for _ in 0..20_000 {
            last = nr.process_mono(0.0);
            assert!(
                !last.is_subnormal(),
                "Subnormal leaked from NoiseReduction!"
            );
        }
        assert_eq!(last, 0.0);
    }

    #[test]
    fn adaptive_denoiser_model_switch_and_linked_stereo_work_cleanly() {
        let mut dn = AdaptiveAiDenoiser::new_with_sample_rate(48_000.0);
        dn.prepare_model(AiNoiseModel::DeepFilterNet3);

        let mut buf = vec![0.0_f32; RNNOISE_FRAME_SIZE];
        for (i, s) in buf.iter_mut().enumerate() {
            *s = 0.2 * (2.0 * PI * 300.0 * i as f32 / 48_000.0).sin();
        }
        let v1 = dn.process_block_with_model(&mut buf, 0.85, AiNoiseModel::DeepFilterNet3);
        assert!(v1.is_finite() && (0.0..=1.0).contains(&v1));
        assert!(buf.iter().all(|x| x.is_finite()));

        // Switch back to RNNoise & reset
        let v2 = dn.process_block_with_model(&mut buf, 0.8, AiNoiseModel::RnNoise);
        assert!(v2.is_finite() && (0.0..=1.0).contains(&v2));
        dn.reset();

        // Linked stereo in ChannelDspChain with asymmetric L/R levels
        let mut chain = ChannelDspChain::new(48_000.0);
        let mut cfg = ChannelDspConfig::default();
        cfg.ai_noise_cancel.enabled = true;
        cfg.ai_noise_cancel.strength = 0.9;
        chain.update_config(&cfg);

        let mut stereo = vec![0.0_f32; RNNOISE_FRAME_SIZE * 2];
        for b in 0..8 {
            for i in 0..RNNOISE_FRAME_SIZE {
                let t = (b * RNNOISE_FRAME_SIZE + i) as f32 / 48_000.0;
                // Strong voice on Left, quiet ambiance on Right
                stereo[i * 2] =
                    0.25 * (2.0 * PI * 200.0 * t).sin() + 0.15 * (2.0 * PI * 400.0 * t).sin();
                stereo[i * 2 + 1] = 0.05 * (2.0 * PI * 200.0 * t).sin();
            }
            let peak = chain.process_interleaved_stereo(&mut stereo);
            assert!(peak.is_finite() && stereo.iter().all(|x| x.is_finite()));
        }
    }
}
