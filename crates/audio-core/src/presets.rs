use crate::model::EqPreset;
use audio_dsp::{BiquadParams, FilterType, ParametricEqConfig, DEFAULT_BAND_FREQS, EQ_BAND_COUNT};

fn make_eq(gains: [f32; EQ_BAND_COUNT]) -> ParametricEqConfig {
    let mut cfg = ParametricEqConfig::default();
    for i in 0..EQ_BAND_COUNT {
        let (filter_type, q) = if i == 0 {
            (FilterType::LowShelf, 0.707)
        } else if i == EQ_BAND_COUNT - 1 {
            (FilterType::HighShelf, 0.707)
        } else {
            (FilterType::Peak, 1.05)
        };
        cfg.bands[i] = BiquadParams {
            enabled: true,
            filter_type,
            freq_hz: DEFAULT_BAND_FREQS[i],
            gain_db: gains[i],
            q,
        };
    }
    cfg
}

pub fn built_in_presets() -> Vec<EqPreset> {
    vec![
        EqPreset {
            id: "flat".into(),
            name: "Flat".into(),
            category: "all".into(),
            built_in: true,
            eq: make_eq([0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
        },
        EqPreset {
            id: "fps_footsteps".into(),
            name: "FPS Footsteps".into(),
            category: "game".into(),
            built_in: true,
            eq: make_eq([-3.0, -2.5, -1.5, -1.0, 0.5, 1.5, 4.0, 5.5, 4.5, 2.0]),
        },
        EqPreset {
            id: "competitive_tactical".into(),
            name: "Tactical Clarity".into(),
            category: "game".into(),
            built_in: true,
            eq: make_eq([-4.0, -3.0, -2.0, 0.0, 1.0, 2.5, 4.5, 5.0, 3.0, 1.0]),
        },
        EqPreset {
            id: "immersion".into(),
            name: "Immersion".into(),
            category: "game".into(),
            built_in: true,
            eq: make_eq([4.0, 3.5, 2.0, 0.0, -0.5, 0.5, 1.5, 2.5, 3.0, 2.0]),
        },
        EqPreset {
            id: "clear_voice".into(),
            name: "Clear Voice".into(),
            category: "chat".into(),
            built_in: true,
            eq: make_eq([-4.0, -3.0, -2.0, -1.5, 1.0, 2.5, 4.0, 3.5, 1.5, -1.0]),
        },
        EqPreset {
            id: "music_warmth".into(),
            name: "Music & Warmth".into(),
            category: "media".into(),
            built_in: true,
            eq: make_eq([3.0, 2.5, 1.5, 0.5, 0.0, 0.0, 1.0, 2.0, 2.5, 2.0]),
        },
        EqPreset {
            id: "movie_theater".into(),
            name: "Movie Theater".into(),
            category: "media".into(),
            built_in: true,
            eq: make_eq([5.0, 4.0, 2.0, -0.5, 0.5, 2.0, 2.5, 2.0, 1.5, 1.0]),
        },
        EqPreset {
            id: "broadcast_mic".into(),
            name: "Broadcast Studio".into(),
            category: "mic".into(),
            built_in: true,
            eq: make_eq([-6.0, -3.0, 2.5, -2.0, -1.5, 0.5, 2.5, 3.5, 2.0, 1.0]),
        },
        EqPreset {
            id: "deep_podcast".into(),
            name: "Deep Voice".into(),
            category: "mic".into(),
            built_in: true,
            eq: make_eq([-4.0, 2.0, 3.5, -1.5, -1.0, 0.5, 2.0, 2.5, 1.5, 0.5]),
        },
        EqPreset {
            id: "crisp_comms".into(),
            name: "Crisp Comms".into(),
            category: "mic".into(),
            built_in: true,
            eq: make_eq([-8.0, -5.0, -2.0, -1.5, 0.5, 2.0, 4.0, 4.5, 2.5, 0.0]),
        },
    ]
}
