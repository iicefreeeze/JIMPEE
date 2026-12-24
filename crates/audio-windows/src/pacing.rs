//! Keeps the mixer and every WASAPI stream in step without dropping audio.
//!
//! The mixer runs on the system clock while each sound device runs on its own, so their speeds
//! always differ slightly. `BlockPacer` keeps the mixer at exactly one block per period, and
//! `ElasticReader` absorbs the remaining difference by stretching blocks by a few samples.

use rtrb::Consumer;
use std::time::{Duration, Instant};

/// 10 ms at 48 kHz.
const BLOCK: usize = 480;
/// Audio buffered before a stream starts, so one late packet is not audible.
const PRIME_FRAMES: usize = BLOCK * 2;
/// Allowed distance from the target fill before the reader starts correcting.
const DEADBAND_FRAMES: f32 = BLOCK as f32 / 2.0;
/// Largest correction per block (under 1 %, so the pitch change is not noticeable).
const MAX_STEP: isize = 4;
/// Backlog that only a frozen system produces: catch up at once instead of staying late.
const TRIM_FRAMES: usize = BLOCK * 7;
/// Time without new data after which a partial block is the end of a sound, not a late packet.
const END_OF_SOUND: Duration = Duration::from_millis(30);
/// Beyond this delay (sleep mode, frozen system) missed blocks are abandoned.
const MAX_CATCH_UP: Duration = Duration::from_millis(30);

/// Schedules one block per period, catching up on late wake-ups.
pub struct BlockPacer {
    period: Duration,
    next: Instant,
}

impl BlockPacer {
    pub fn new(period: Duration, now: Instant) -> Self {
        Self { period, next: now }
    }

    /// Returns how long to wait, or `None` when a block is due (and schedules the following one).
    pub fn wait_time(&mut self, now: Instant) -> Option<Duration> {
        if now < self.next {
            return Some(self.next - now);
        }
        if now - self.next > MAX_CATCH_UP {
            self.next = now;
        }
        self.next += self.period;
        None
    }
}

/// Reads interleaved audio from a ring buffer at the pace of the caller.
pub struct ElasticReader {
    consumer: Consumer<f32>,
    channels: usize,
    target_frames: f32,
    scratch: Vec<f32>,
    last_frame: Vec<f32>,
    primed: bool,
    average_fill: f32,
    waiting_frames: usize,
    idle_reads: u32,
    end_of_sound_reads: u32,
}

impl ElasticReader {
    /// `target_frames` is the buffered audio the reader steers towards, `read_interval` how often
    /// `read` is called while waiting for audio.
    pub fn new(
        consumer: Consumer<f32>,
        channels: usize,
        target_frames: usize,
        read_interval: Duration,
    ) -> Self {
        Self {
            consumer,
            channels,
            target_frames: target_frames as f32,
            scratch: vec![0.0; (BLOCK + MAX_STEP as usize) * channels],
            last_frame: vec![0.0; channels],
            primed: false,
            average_fill: 0.0,
            waiting_frames: 0,
            idle_reads: 0,
            end_of_sound_reads: END_OF_SOUND.as_millis().div_ceil(read_interval.as_millis().max(1))
                as u32,
        }
    }

    /// Fills `out` (at most one 10 ms block) and returns true, or returns false and leaves it
    /// untouched when no audio is ready.
    /// `downstream_frames` is audio already handed over but not played yet (0 when unknown).
    pub fn read(&mut self, out: &mut [f32], downstream_frames: usize) -> bool {
        let wanted = out.len() / self.channels;
        debug_assert!(wanted <= BLOCK);
        let mut avail = self.consumer.slots() / self.channels;

        if !self.primed {
            if avail < PRIME_FRAMES {
                return self.finish_short_sound(out, avail);
            }
            self.primed = true;
            self.average_fill = self.target_frames;
        }

        if avail > TRIM_FRAMES {
            self.discard(avail - PRIME_FRAMES);
            avail = PRIME_FRAMES;
            self.average_fill = self.target_frames;
        }

        let fill = (avail + downstream_frames) as f32;
        self.average_fill += (fill - self.average_fill) * 0.02;
        let step = ((self.average_fill - self.target_frames) / DEADBAND_FRAMES) as isize;
        let mut taken = wanted.saturating_add_signed(step.clamp(-MAX_STEP, MAX_STEP));

        if avail < taken {
            taken = wanted;
        }
        if avail < taken {
            if downstream_frames == 0 {
                self.primed = false;
                self.waiting_frames = avail;
                self.idle_reads = 0;
            }
            return false;
        }

        self.take(taken);
        self.stretch_into(out, taken, wanted);
        true
    }

    /// Drops everything buffered.
    pub fn discard_all(&mut self) {
        self.discard(self.consumer.slots() / self.channels);
        self.primed = false;
    }

    /// Plays what is left of a sound that ended before a whole block was buffered.
    fn finish_short_sound(&mut self, out: &mut [f32], avail: usize) -> bool {
        if avail == 0 || avail != self.waiting_frames {
            self.waiting_frames = avail;
            self.idle_reads = 0;
            return false;
        }
        self.idle_reads += 1;
        if self.idle_reads < self.end_of_sound_reads {
            return false;
        }
        let frames = avail.min(out.len() / self.channels);
        let samples = frames * self.channels;
        self.take(frames);
        out[..samples].copy_from_slice(&self.scratch[..samples]);
        out[samples..].fill(0.0);
        self.last_frame.fill(0.0);
        self.waiting_frames = avail - frames;
        true
    }

    fn take(&mut self, frames: usize) {
        let samples = frames * self.channels;
        if let Ok(chunk) = self.consumer.read_chunk(samples) {
            let (a, b) = chunk.as_slices();
            self.scratch[..a.len()].copy_from_slice(a);
            self.scratch[a.len()..samples].copy_from_slice(b);
            chunk.commit_all();
        }
    }

    fn discard(&mut self, frames: usize) {
        if let Ok(chunk) = self.consumer.read_chunk(frames * self.channels) {
            chunk.commit_all();
        }
    }

    /// Spreads `taken` frames of `scratch` over `wanted` output frames by linear interpolation,
    /// continuing from the last frame of the previous block so block edges stay seamless.
    fn stretch_into(&mut self, out: &mut [f32], taken: usize, wanted: usize) {
        let ch = self.channels;
        if taken == wanted {
            out.copy_from_slice(&self.scratch[..wanted * ch]);
        } else {
            let ratio = taken as f64 / wanted as f64;
            for (i, frame) in out.chunks_exact_mut(ch).enumerate() {
                // Position 0 is the previous block's last frame, position 1 is scratch frame 0.
                let pos = (i + 1) as f64 * ratio;
                let idx = (pos as usize).min(taken - 1);
                let frac = (pos - idx as f64) as f32;
                for (c, sample) in frame.iter_mut().enumerate() {
                    let before = match idx {
                        0 => self.last_frame[c],
                        _ => self.scratch[(idx - 1) * ch + c],
                    };
                    let after = self.scratch[idx * ch + c];
                    *sample = before + (after - before) * frac;
                }
            }
        }
        self.last_frame
            .copy_from_slice(&self.scratch[(taken - 1) * ch..taken * ch]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtrb::{Producer, RingBuffer};

    const PERIOD: Duration = Duration::from_millis(10);

    fn push(producer: &mut Producer<f32>, samples: impl Iterator<Item = f32>) {
        for s in samples {
            producer.push(s).expect("ring full: audio lost");
        }
    }

    fn sine(i: u64) -> f32 {
        (std::f64::consts::TAU * 440.0 * i as f64 / 48_000.0).sin() as f32
    }

    #[test]
    fn pacer_keeps_100_blocks_per_second_despite_late_wakeups() {
        let start = Instant::now();
        let mut now = start;
        let mut pacer = BlockPacer::new(PERIOD, now);
        let mut blocks = 0u32;
        let mut n = 0u64;
        while now - start < Duration::from_secs(60) {
            match pacer.wait_time(now) {
                Some(d) => {
                    n += 1;
                    // Every sleep overshoots by 0.2 to 6.2 ms.
                    now += d + Duration::from_micros(200 + (n * 7919) % 6000);
                }
                None => blocks += 1,
            }
        }
        assert!((5999..=6001).contains(&blocks), "got {blocks} blocks in 60 s");
    }

    #[test]
    fn pacer_resumes_after_sleep_without_a_burst() {
        let start = Instant::now();
        let mut pacer = BlockPacer::new(PERIOD, start);
        assert_eq!(pacer.wait_time(start), None);
        let woke = start + Duration::from_secs(3600);
        assert_eq!(pacer.wait_time(woke), None);
        assert_eq!(pacer.wait_time(woke), Some(PERIOD));
    }

    /// Streams a sine from a device running at `ppm` off the mixer clock.
    /// Returns (missed blocks, largest jump between samples, largest backlog in frames).
    fn stream(ppm: f64, seconds: u64) -> (u32, f32, usize) {
        let (mut producer, consumer) = RingBuffer::<f32>::new(BLOCK * 12);
        let mut reader = ElasticReader::new(consumer, 1, 1200, PERIOD);
        let mut out = [0.0_f32; BLOCK];
        let packet_us = 10_000.0 / (1.0 + ppm / 1e6);
        let (mut packets, mut written) = (0u64, 0u64);
        let (mut missed, mut jump, mut backlog) = (0u32, 0.0_f32, 0usize);
        let mut last: Option<f32> = None;

        for tick in 0..seconds * 100 {
            // Packets become visible up to 4 ms late (capture threads poll every 4 ms).
            let now = tick as f64 * 10_000.0 + 5_000.0;
            while (packets as f64 * packet_us) + ((packets * 7919) % 4000) as f64 <= now {
                push(&mut producer, (written..written + BLOCK as u64).map(sine));
                written += BLOCK as u64;
                packets += 1;
            }
            backlog = backlog.max(reader.consumer.slots());
            if reader.read(&mut out, 0) {
                for &s in &out {
                    if let Some(l) = last {
                        jump = jump.max((s - l).abs());
                    }
                    last = Some(s);
                }
            } else if last.is_some() {
                missed += 1;
            }
        }
        (missed, jump, backlog)
    }

    fn assert_seamless(ppm: f64, seconds: u64) {
        // Steepest step of a 440 Hz sine at 48 kHz.
        let slope = std::f32::consts::TAU * 440.0 / 48_000.0;
        let (missed, jump, backlog) = stream(ppm, seconds);
        assert_eq!(missed, 0, "silent gaps");
        assert!(jump < slope * 1.03, "click of {jump} (sine step is {slope})");
        assert!(backlog <= BLOCK * 5, "latency grew to {backlog} frames");
    }

    // 60 ppm is a normal gap between two sound devices and moves one block every 3 minutes.
    #[test]
    fn slightly_fast_device_is_seamless() {
        assert_seamless(60.0, 300);
    }

    #[test]
    fn slightly_slow_device_is_seamless() {
        assert_seamless(-60.0, 300);
    }

    #[test]
    fn very_fast_device_is_seamless() {
        assert_seamless(500.0, 90);
    }

    #[test]
    fn very_slow_device_is_seamless() {
        assert_seamless(-500.0, 90);
    }

    #[test]
    fn matching_clocks_pass_audio_through_untouched() {
        let (mut producer, consumer) = RingBuffer::<f32>::new(BLOCK * 2 * 12);
        let mut reader = ElasticReader::new(consumer, 2, 1200, PERIOD);
        let mut out = [0.0_f32; BLOCK * 2];
        let samples = |block: u64| (block * 960..(block + 1) * 960).map(|i| i as f32);
        push(&mut producer, samples(0));
        for block in 0..200u64 {
            push(&mut producer, samples(block + 1));
            assert!(reader.read(&mut out, 0));
            assert!(out.iter().copied().eq(samples(block)), "block {block} was altered");
        }
    }

    #[test]
    fn short_sound_is_played_entirely_then_stops() {
        for len in [1usize, 100, 480, 700, 959, 1000, 1500] {
            let (mut producer, consumer) = RingBuffer::<f32>::new(BLOCK * 12);
            let mut reader = ElasticReader::new(consumer, 1, 1200, PERIOD);
            let mut out = [0.0_f32; BLOCK];
            push(&mut producer, std::iter::repeat(1.0).take(len));
            let mut heard = 0.0;
            for _ in 0..20 {
                if reader.read(&mut out, 0) {
                    heard += out.iter().sum::<f32>();
                }
            }
            assert_eq!(heard, len as f32, "a {len}-sample sound was cut");
            assert!(!reader.read(&mut out, 0));
        }
    }

    #[test]
    fn long_freeze_is_caught_up_at_once() {
        let (mut producer, consumer) = RingBuffer::<f32>::new(BLOCK * 12);
        let mut reader = ElasticReader::new(consumer, 1, 1200, PERIOD);
        let mut out = [0.0_f32; BLOCK];
        push(&mut producer, (0..BLOCK as u64 * 11).map(sine));
        assert!(reader.read(&mut out, 0));
        assert!(reader.consumer.slots() <= PRIME_FRAMES);
    }

    #[test]
    fn output_stream_is_not_restarted_while_the_device_still_plays() {
        let (mut producer, consumer) = RingBuffer::<f32>::new(BLOCK * 12);
        let mut reader = ElasticReader::new(consumer, 1, 960, PERIOD);
        let mut out = [0.0_f32; BLOCK];
        push(&mut producer, (0..BLOCK as u64 * 2).map(sine));
        assert!(reader.read(&mut out, 0));
        assert!(reader.read(&mut out, BLOCK));
        assert!(!reader.read(&mut out, BLOCK), "nothing left to hand over");
        push(&mut producer, (0..BLOCK as u64).map(sine));
        assert!(reader.read(&mut out, BLOCK / 2), "one new block must be enough to continue");
    }
}
