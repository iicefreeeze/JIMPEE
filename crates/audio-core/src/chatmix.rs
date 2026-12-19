/// Computes Sonar-style ChatMix linear gain multipliers for `(game_gain, chat_gain)`.
///
/// - `balance = 0.0` (center): `(1.0, 1.0)` — both channels full volume.
/// - `balance < 0.0` (toward Game): Game stays `1.0`, Chat smoothly attenuates to `0.0` at `-1.0`.
/// - `balance > 0.0` (toward Chat): Chat stays `1.0`, Game smoothly attenuates to `0.0` at `+1.0`.
pub fn compute_chatmix_gains(balance: f32) -> (f32, f32) {
    let b = balance.clamp(-1.0, 1.0);
    if b.abs() < 1e-4 {
        return (1.0, 1.0);
    }
    // Perceptually smooth power curve (approx logarithmic feel with clean mute at extremes)
    let curve = |x: f32| -> f32 {
        let remain = (1.0 - x.clamp(0.0, 1.0)).max(0.0);
        if remain <= 0.005 {
            0.0
        } else {
            remain.powf(1.8)
        }
    };

    if b < 0.0 {
        (1.0, curve(-b))
    } else {
        (curve(b), 1.0)
    }
}

/// Computes effective playback volume multiplier for a channel.
pub fn effective_channel_gain(
    master_vol: f32,
    master_muted: bool,
    channel_vol: f32,
    channel_muted: bool,
    chatmix_mult: f32,
) -> f32 {
    if master_muted || channel_muted {
        return 0.0;
    }
    (master_vol.clamp(0.0, 1.0) * channel_vol.clamp(0.0, 1.0) * chatmix_mult.clamp(0.0, 1.0))
        .clamp(0.0, 1.0)
}
