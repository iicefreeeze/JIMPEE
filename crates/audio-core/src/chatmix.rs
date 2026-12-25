/// Computes Sonar-style ChatMix linear gain multipliers for `(game_gain, chat_gain)`.
///
/// - `balance = 0.0` (center) or non-finite: `(1.0, 1.0)` — both channels full volume.
/// - `balance < 0.0` (toward Game): Game stays `1.0`, Chat smoothly attenuates to `0.0` at `-1.0`.
/// - `balance > 0.0` (toward Chat): Chat stays `1.0`, Game smoothly attenuates to `0.0` at `+1.0`.
pub fn compute_chatmix_gains(balance: f32) -> (f32, f32) {
    if !balance.is_finite() {
        return (1.0, 1.0);
    }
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
/// Non-finite inputs are safely treated as `0.0` so `NaN` / `Inf` never propagate downstream.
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
    let mv = if master_vol.is_finite() {
        master_vol.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let cv = if channel_vol.is_finite() {
        channel_vol.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let cm = if chatmix_mult.is_finite() {
        chatmix_mult.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let prod = mv * cv * cm;
    if prod.is_finite() {
        prod.clamp(0.0, 1.0)
    } else {
        0.0
    }
}
