//! Receive-side buffering.
//!
//! Packets arrive from the network at irregular times and are handed to the
//! audio device at a steady rate by a clock that doesn't quite match the
//! sender's. The [`JitterBuffer`] between them is a ring buffer written by
//! the network thread ([`Writer`]) and read by the audio thread ([`Reader`]).
//!
//! The writer places each packet at the position given by its RTP timestamp,
//! so a lost packet leaves a gap of silence the right length instead of
//! shortening the stream. The reader keeps the fill level centred on a
//! target by nudging its consumption rate.

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};

use crate::resample::{self, GROUP_DELAY, Resampler};
use crate::rtp::{self, MAX_FRAMES_PER_PACKET, RATE};

/// Ring capacity in frames: a power of two, about 1.4 seconds.
const CAPACITY: u64 = 1 << 16;
/// Extra fill required before playback (re)starts after a break.
const PRE_ROLL: u64 = 2 * MAX_FRAMES_PER_PACKET as u64;
/// Time the fill-level estimate is smoothed over, in seconds.
const LEVEL_SMOOTHING: f32 = 0.25;
/// Time the reader takes to drain an excess or refill a deficit, in seconds.
const CATCH_UP: f32 = 10.0;
/// Furthest the consumption rate may stray from 1.
const MAX_RATE_ERROR: f32 = 0.005;

struct Shared {
    /// First frame not yet written.
    write_pos: AtomicU64,
    /// First frame not yet consumed.
    read_pos: AtomicU64,
    /// Frames of buffering the reader aims for.
    target: AtomicU32,
    packets_rx: AtomicU64,
    lost: AtomicU64,
    dropped_late: AtomicU64,
    dropped_full: AtomicU64,
    underruns: AtomicU64,
    resyncs: AtomicU64,
    /// Fill level seen by the last audio callback, in frames.
    level: AtomicU32,
    /// Frames the audio device asked for at its last callback.
    block_frames: AtomicU32,
    rate_error_ppm: AtomicI32,
}

/// Counters shared between the network thread, the audio thread and the UI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Packets accepted into the buffer.
    pub packets_rx: u64,
    /// Packets that never arrived, by sequence-number gap.
    pub lost: u64,
    /// Packets that arrived after a later one. Their slot had already been
    /// skipped, so they were dropped.
    pub dropped_late: u64,
    /// Packets that arrived while the buffer was full.
    pub dropped_full: u64,
    /// Times the audio device asked for data that wasn't there yet.
    pub underruns: u64,
    /// Times playback (re)started, including the first.
    pub resyncs: u64,
    /// Fill level at the last audio callback, in frames.
    pub level: u32,
    /// Frames the audio device asked for at its last callback.
    pub block_frames: u32,
    /// How much faster (> 0) or slower (< 0) than nominal this machine is
    /// consuming audio, in parts per million.
    pub rate_error_ppm: i32,
}

pub struct JitterBuffer {
    /// Interleaved stereo samples as raw bits, `CAPACITY` frames. Atomics
    /// rather than plain floats because two threads share the ring: the
    /// position counters below decide who may touch which frame, so these
    /// only need relaxed orderings.
    samples: Box<[AtomicU32]>,
    shared: Shared,
}

impl JitterBuffer {
    pub fn new(target_frames: u32) -> Self {
        Self {
            samples: (0..(CAPACITY as usize) * rtp::CHANNELS).map(|_| AtomicU32::new(0)).collect(),
            shared: Shared {
                write_pos: AtomicU64::new(0),
                read_pos: AtomicU64::new(0),
                target: AtomicU32::new(target_frames),
                packets_rx: AtomicU64::new(0),
                lost: AtomicU64::new(0),
                dropped_late: AtomicU64::new(0),
                dropped_full: AtomicU64::new(0),
                underruns: AtomicU64::new(0),
                resyncs: AtomicU64::new(0),
                level: AtomicU32::new(0),
                block_frames: AtomicU32::new(0),
                rate_error_ppm: AtomicI32::new(0),
            },
        }
    }

    /// Aims for `frames` of buffering. Takes effect on the next callback.
    pub fn set_target(&self, frames: u32) {
        self.shared.target.store(frames, Ordering::Relaxed);
    }

    pub fn stats(&self) -> Stats {
        let s = &self.shared;
        Stats {
            packets_rx: s.packets_rx.load(Ordering::Relaxed),
            lost: s.lost.load(Ordering::Relaxed),
            dropped_late: s.dropped_late.load(Ordering::Relaxed),
            dropped_full: s.dropped_full.load(Ordering::Relaxed),
            underruns: s.underruns.load(Ordering::Relaxed),
            resyncs: s.resyncs.load(Ordering::Relaxed),
            level: s.level.load(Ordering::Relaxed),
            block_frames: s.block_frames.load(Ordering::Relaxed),
            rate_error_ppm: s.rate_error_ppm.load(Ordering::Relaxed),
        }
    }

    pub fn writer(self: &Arc<Self>) -> Writer {
        Writer { jb: Arc::clone(self), stream: None }
    }

    /// `max_block` is the most frames the audio device will ask for at once.
    pub fn reader(self: &Arc<Self>, max_block: usize) -> Reader {
        Reader {
            jb: Arc::clone(self),
            resampler: Resampler::new(),
            // The rate never strays more than 1%, so this always holds the
            // window for `max_block` output frames.
            scratch: vec![
                0.0;
                (max_block + max_block / 50 + 4 * MAX_FRAMES_PER_PACKET) * rtp::CHANNELS
            ],
            read: 0,
            phase: 0,
            synced: false,
            level: 0.0,
            rate: 0.0,
        }
    }

    fn slot(&self, frame: u64, channel: usize) -> &AtomicU32 {
        &self.samples[((frame & (CAPACITY - 1)) as usize) * rtp::CHANNELS + channel]
    }

    /// Copies `frames` frames starting at `from` out of the ring.
    fn copy_out(&self, from: u64, frames: usize, out: &mut [f32]) {
        for (i, pair) in out[..frames * rtp::CHANNELS].as_chunks_mut::<{ rtp::CHANNELS }>().0.iter_mut().enumerate() {
            for (channel, s) in pair.iter_mut().enumerate() {
                *s = f32::from_bits(self.slot(from + i as u64, channel).load(Ordering::Relaxed));
            }
        }
    }

    /// Stores a packet's frames at `pos`, which must be at or after `write_pos`.
    fn write(&self, pos: u64, payload: &[u8]) {
        for i in 0..rtp::frame_count(payload) {
            for (channel, s) in rtp::frame(payload, i).iter().enumerate() {
                self.slot(pos + i as u64, channel).store(s.to_bits(), Ordering::Relaxed);
            }
        }
    }

    /// Zeros `frames` frames starting at `pos`. The ring wraps, so this
    /// range may hold stale audio from over a second ago.
    fn write_zeros(&self, pos: u64, frames: u64) {
        for i in 0..frames {
            for channel in 0..rtp::CHANNELS {
                self.slot(pos + i, channel).store(0, Ordering::Relaxed);
            }
        }
    }
}

/// The network thread's handle. Places packets on the audio timeline.
pub struct Writer {
    jb: Arc<JitterBuffer>,
    /// The stream being received, once its first packet has arrived.
    stream: Option<Stream>,
}

struct Stream {
    ssrc: u32,
    /// Timestamp of the frame at `origin_pos`.
    origin_ts: u32,
    origin_pos: u64,
    /// Sequence number of the next packet expected.
    expected_seq: u16,
}

impl Writer {
    /// Adds a decoded packet to the buffer. Returns whether it was accepted.
    pub fn push(&mut self, header: rtp::Header, payload: &[u8]) -> bool {
        let s = &self.jb.shared;
        if self.stream.as_ref().is_none_or(|st| st.ssrc != header.ssrc) {
            // A new sender, or the same one restarted. Anchor the new stream
            // at wherever the ring has got to.
            self.stream = Some(Stream {
                ssrc: header.ssrc,
                origin_ts: header.timestamp,
                origin_pos: s.write_pos.load(Ordering::Acquire),
                expected_seq: header.seq,
            });
        }
        let Some(st) = self.stream.as_mut() else {
            return false;
        };
        let len = rtp::frame_count(payload) as i64;

        let ahead = header.seq.wrapping_sub(st.expected_seq) as i16;
        if ahead > 0 {
            s.lost.fetch_add(ahead as u64, Ordering::Relaxed);
        }
        st.expected_seq = header.seq.wrapping_add(1);

        // Two's complement makes the 32-bit timestamp difference come out
        // right across wrap-around.
        let rel = header.timestamp.wrapping_sub(st.origin_ts) as i32 as i64;
        let mut pos = st.origin_pos as i64 + rel;
        let write = s.write_pos.load(Ordering::Acquire) as i64;
        let read = s.read_pos.load(Ordering::Acquire) as i64;
        if pos < write {
            s.dropped_late.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let gap = pos - write;
        if gap + len > CAPACITY as i64 - (write - read) {
            if gap <= CAPACITY as i64 / 2 {
                // The reader is behind; leave the packet for the next one.
                s.dropped_full.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            // The sender skipped far ahead (it was paused or suspended).
            // Re-anchor so the gap doesn't overflow the ring.
            st.origin_ts = header.timestamp;
            st.origin_pos = write as u64;
            pos = write;
        }
        let gap = pos - write;
        if gap + len > CAPACITY as i64 - (write - read) {
            s.dropped_full.fetch_add(1, Ordering::Relaxed);
            return false;
        }

        self.jb.write_zeros(write as u64, gap as u64);
        self.jb.write(pos as u64, payload);
        s.write_pos.store((pos + len) as u64, Ordering::Release);
        s.packets_rx.fetch_add(1, Ordering::Relaxed);
        true
    }
}

/// The audio thread's handle. Turns buffered packets into a steady stream.
pub struct Reader {
    jb: Arc<JitterBuffer>,
    resampler: Resampler,
    /// Linear copy of the ring segment the resampler is about to read.
    scratch: Vec<f32>,
    read: u64,
    /// Fractional part of the next output's position, in 32.32 fixed point.
    phase: u64,
    synced: bool,
    level: f32,
    /// Current consumption rate error, as a fraction.
    rate: f32,
}

impl Reader {
    /// Frames of input consumed so far. The first output frame of the next
    /// [`read`](Self::read) represents input frame `consumed + GROUP_DELAY`.
    #[cfg(test)]
    pub fn frames_consumed(&self) -> u64 {
        self.read
    }

    /// Fills `out` (interleaved stereo) for the audio device. Whatever isn't
    /// available yet comes out as silence.
    pub fn read(&mut self, out: &mut [f32]) {
        let s = &self.jb.shared;
        let wanted = out.len() / rtp::CHANNELS;
        s.block_frames.store(wanted as u32, Ordering::Relaxed);
        let write = s.write_pos.load(Ordering::Acquire);
        // A device block plus the filter window has to be in hand to play
        // anything, and a lost packet shouldn't cost the listener a dropout:
        // so the target is never set below one packet's worth of headroom.
        let minimum = wanted as u64 + resample::WINDOW as u64 + 2 * MAX_FRAMES_PER_PACKET as u64;
        let target = (s.target.load(Ordering::Relaxed) as u64).max(minimum);
        let level = (write - self.read).saturating_sub(GROUP_DELAY as u64);

        if !self.synced || level > 4 * target + 4 * MAX_FRAMES_PER_PACKET as u64 {
            // Either waiting to start, or so far behind that catching up
            // would take seconds: skip to the right distance behind live.
            let buffered = write.saturating_sub(self.read);
            if buffered >= target + GROUP_DELAY as u64 + PRE_ROLL {
                self.read = write - target - GROUP_DELAY as u64;
                self.phase = 0;
                self.level = target as f32;
                self.rate = 0.0;
                self.synced = true;
                s.resyncs.fetch_add(1, Ordering::Relaxed);
            } else {
                if self.synced {
                    s.underruns.fetch_add(1, Ordering::Relaxed);
                }
                self.synced = false;
                out.fill(0.0);
            }
        }

        if self.synced {
            let step = resample::ratio_to_step(f64::from(1.0 + self.rate));
            let available = write - self.read;
            // Largest block whose last filter window still fits in the ring.
            let fitting = if available > resample::WINDOW as u64 {
                1 + ((available - resample::WINDOW as u64 - 1) << 32) / step
            } else {
                0
            };
            let produced = wanted.min(fitting as usize);
            if produced > 0 {
                let input = resample::input_frames(step, self.phase, produced);
                self.jb.copy_out(self.read, input, &mut self.scratch);
                let consumed = self.resampler.process(&self.scratch, out, produced, step, &mut self.phase);
                self.read += consumed;
            }
            out[produced * rtp::CHANNELS..].fill(0.0);

            if produced < wanted {
                s.underruns.fetch_add(1, Ordering::Relaxed);
                self.synced = false;
            }

            // Steer the fill level towards the target by easing the rate.
            let smoothing = (wanted as f32 / (LEVEL_SMOOTHING * RATE as f32)).min(1.0);
            self.level += (level as f32 - self.level) * smoothing;
            self.rate = ((self.level - target as f32) / (CATCH_UP * RATE as f32)).clamp(-MAX_RATE_ERROR, MAX_RATE_ERROR);
            s.level.store(level as u32, Ordering::Relaxed);
            s.rate_error_ppm.store((self.rate * 1e6) as i32, Ordering::Relaxed);
        }

        s.read_pos.store(self.read, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::panic, clippy::unwrap_used)]

    use super::*;

    /// Frames the fake audio device asks for at a time.
    const BLOCK: usize = 256;
    /// Target as the UI would set it: 5 ms.
    const SET_TARGET: u32 = 240;
    /// The target actually in force: see the minimum in `Reader::read`.
    const EFFECTIVE_TARGET: u32 = BLOCK as u32 + resample::WINDOW as u32 + 2 * MAX_FRAMES_PER_PACKET as u32;

    type Signal<'a> = &'a dyn Fn(u32) -> [f32; 2];
    type Drop<'a> = &'a dyn Fn(u64) -> bool;

    /// A fake sender feeding the buffer and a fake audio device draining it.
    /// Each `step` produces `frames * (1 + drift)` frames of a signal, sends
    /// them in one packet like a real capture callback would, and plays back
    /// `BLOCK` frames.
    struct Sim {
        jb: Arc<JitterBuffer>,
        writer: Writer,
        reader: Reader,
        ssrc: u32,
        seq: u16,
        ts_base: u32,
        /// Frames produced so far. Also indexes the signal.
        produced: u32,
        carry: f64,
        packets_made: u64,
        /// Everything the audio device has been given.
        out: Vec<f32>,
    }

    impl Sim {
        fn new() -> Self {
            let jb = Arc::new(JitterBuffer::new(SET_TARGET));
            Self {
                writer: jb.writer(),
                reader: jb.reader(BLOCK),
                jb,
                ssrc: 0x1111_1111,
                seq: 4000,
                ts_base: 900_000,
                produced: 0,
                carry: 0.0,
                packets_made: 0,
                out: Vec::new(),
            }
        }

        fn step(&mut self, frames: u32, drift: f64, signal: Signal, drop: Drop) {
            self.carry += f64::from(frames) * (1.0 + drift);
            let fresh = self.carry as u32;
            self.carry -= f64::from(fresh);
            let frames: Vec<f32> = (self.produced..self.produced + fresh).flat_map(signal).collect();
            self.produced += fresh;
            let mut packet = [0u8; rtp::MAX_PACKET_LEN];
            for (n, chunk) in frames.chunks(rtp::MAX_FRAMES_PER_PACKET * rtp::CHANNELS).enumerate() {
                let header = rtp::Header {
                    seq: self.seq,
                    timestamp: self.ts_base.wrapping_add(self.produced - fresh + n as u32 * MAX_FRAMES_PER_PACKET as u32),
                    ssrc: self.ssrc,
                };
                let len = rtp::encode(&mut packet, header, chunk).unwrap();
                self.seq = self.seq.wrapping_add(1);
                let index = self.packets_made;
                self.packets_made += 1;
                if !drop(index) {
                    let (header, payload) = rtp::decode(&packet[..len]).unwrap();
                    self.writer.push(header, payload);
                }
            }
            let mut out = [0.0; BLOCK * rtp::CHANNELS];
            self.reader.read(&mut out);
            self.out.extend_from_slice(&out);
        }

        /// Sends an impulse at frame `k` and returns how far from its slot it
        /// was played back, in frames.
        fn impulse_offset(&mut self, k: u32, drop: Drop) -> i64 {
            let signal = |f: u32| if f == k { [1.0, -1.0] } else { [0.0, 0.0] };
            for _ in 0..400 {
                self.step(BLOCK as u32, 0.0, &signal, drop);
                let recent = &self.out[self.out.len() - BLOCK * rtp::CHANNELS..];
                if let Some(j) = recent.chunks(2).position(|c| c[0] > 0.5) {
                    // Output frame `j` of this block is input frame
                    // (read position at the start of the block) + j + GROUP_DELAY.
                    return i64::from(k) - (self.reader.frames_consumed() as i64 - BLOCK as i64 + j as i64 + GROUP_DELAY as i64);
                }
            }
            panic!("impulse never arrived");
        }
    }

    fn sine(f: u32) -> [f32; 2] {
        [0.25 * (f as f32 * 0.01).sin(); 2]
    }

    #[test]
    fn plays_a_fixed_delay_behind_the_sender() {
        let mut sim = Sim::new();
        let offset = sim.impulse_offset(20_000, &|_| false);
        assert!(offset.abs() <= 3, "impulse landed {offset} frames off");
        let stats = sim.jb.stats();
        assert_eq!((stats.underruns, stats.lost, stats.resyncs), (0, 0, 1));
        // The fill level moves by up to a packet either side of the target.
        assert!((i64::from(stats.level) - i64::from(EFFECTIVE_TARGET)).abs() <= MAX_FRAMES_PER_PACKET as i64);
    }

    #[test]
    fn absorbs_clock_drift() {
        for drift in [200e-6, -300e-6] {
            let mut sim = Sim::new();
            for _ in 0..30 * RATE / BLOCK as u32 {
                sim.step(BLOCK as u32, drift, &sine, &|_| false);
            }
            let stats = sim.jb.stats();
            assert_eq!((stats.underruns, stats.resyncs), (0, 1), "drift {drift}: {stats:?}");
            // The reader's rate settles where it cancels the sender's drift.
            assert!((f64::from(stats.rate_error_ppm) - drift * 1e6).abs() < 40.0, "drift {drift}: tracking at {} ppm", stats.rate_error_ppm);
            // Which it does by holding the fill a little off target: the
            // offset that produces exactly this rate error.
            let expected = f64::from(EFFECTIVE_TARGET) + drift * f64::from(CATCH_UP * RATE as f32);
            assert!((f64::from(stats.level) - expected).abs() <= 64.0, "drift {drift}: level {} vs {expected}", stats.level);
        }
    }

    #[test]
    fn lost_packets_become_silence_without_losing_time() {
        let mut sim = Sim::new();
        let offset = sim.impulse_offset(30_000, &|i| i == 40);
        assert!(offset.abs() <= 3, "impulse landed {offset} frames off");
        assert_eq!(sim.jb.stats().lost, 1);
        assert_eq!(sim.jb.stats().underruns, 0);
    }

    #[test]
    fn a_lost_packet_leaves_a_silent_gap() {
        let mut sim = Sim::new();
        let dc = |_| [0.5; 2];
        for _ in 0..100 {
            sim.step(BLOCK as u32, 0.0, &dc, &|p| p == 100);
        }
        let mut longest = 0;
        let mut run = 0;
        // Skip the start-up silence: packet 100 plays back around block 47.
        for c in sim.out[40 * BLOCK * rtp::CHANNELS..].chunks(2) {
            run = if c[0].abs() < 0.01 { run + 1 } else { 0 };
            longest = longest.max(run);
        }
        // 128 frames are missing; the filter softens both edges.
        assert!((96..=MAX_FRAMES_PER_PACKET).contains(&longest), "silent run of {longest} frames");
        assert_eq!(sim.jb.stats().underruns, 0, "a lost packet must not cost a dropout");
    }

    #[test]
    fn a_restarted_sender_picks_up_cleanly() {
        let mut sim = Sim::new();
        for _ in 0..200 {
            sim.step(BLOCK as u32, 0.0, &sine, &|_| false);
        }
        // The sender restarts: new stream id, new sequence and timestamps.
        sim.ssrc = 0x2222_2222;
        sim.seq = 60000;
        sim.ts_base = 3_000_000_000;
        let k = sim.produced + 10_000;
        let offset = sim.impulse_offset(k, &|_| false);
        assert!(offset.abs() <= 3, "impulse landed {offset} frames off");
        assert_eq!(sim.jb.stats().underruns, 0);
    }

    #[test]
    fn a_stalled_sender_costs_one_underrun_and_then_recovers() {
        let mut sim = Sim::new();
        for _ in 0..200 {
            sim.step(BLOCK as u32, 0.0, &sine, &|_| false);
        }
        for _ in 0..RATE / 2 / BLOCK as u32 {
            sim.step(0, 0.0, &sine, &|_| false);
        }
        assert_eq!(sim.jb.stats().underruns, 1);
        let k = sim.produced + 10_000;
        let offset = sim.impulse_offset(k, &|_| false);
        assert!(offset.abs() <= 3, "impulse landed {offset} frames off");
        assert_eq!(sim.jb.stats().resyncs, 2);
    }

    #[test]
    fn waits_for_a_reserve_before_starting() {
        let jb = Arc::new(JitterBuffer::new(SET_TARGET));
        let mut writer = jb.writer();
        let mut reader = jb.reader(BLOCK);
        let frames = [0.5; 2 * MAX_FRAMES_PER_PACKET];
        let mut packet = [0u8; rtp::MAX_PACKET_LEN];
        let (header, payload) = {
            let header = rtp::Header { seq: 0, timestamp: 0, ssrc: 1 };
            let len = rtp::encode(&mut packet, header, &frames).unwrap();
            rtp::decode(&packet[..len]).unwrap()
        };
        let mut out = [0.0; BLOCK * rtp::CHANNELS];
        for _ in 0..3 {
            writer.push(header, payload);
            reader.read(&mut out);
            assert!(out.iter().all(|s| *s == 0.0), "played before the reserve was in place");
        }
        assert_eq!(jb.stats().underruns, 0, "not playing yet is not an underrun");
    }

    #[test]
    fn a_larger_target_takes_effect() {
        let mut sim = Sim::new();
        for _ in 0..200 {
            sim.step(BLOCK as u32, 0.0, &sine, &|_| false);
        }
        sim.jb.set_target(4800);
        for _ in 0..40 * RATE / BLOCK as u32 {
            sim.step(BLOCK as u32, 0.0, &sine, &|_| false);
        }
        let stats = sim.jb.stats();
        assert!((i64::from(stats.level) - 4800).abs() <= MAX_FRAMES_PER_PACKET as i64, "{stats:?}");
        assert_eq!((stats.underruns, stats.resyncs), (0, 1), "{stats:?}");
    }

    #[test]
    fn packets_arriving_out_of_order_are_dropped() {
        let jb = Arc::new(JitterBuffer::new(SET_TARGET));
        let mut writer = jb.writer();
        let frames = [0.5; 2 * MAX_FRAMES_PER_PACKET];
        let mut packet = [0u8; rtp::MAX_PACKET_LEN];
        let mut send = |seq: u16, ts: u32| {
            let header = rtp::Header { seq, timestamp: ts, ssrc: 1 };
            let len = rtp::encode(&mut packet, header, &frames).unwrap();
            let (header, payload) = rtp::decode(&packet[..len]).unwrap();
            writer.push(header, payload)
        };
        assert!(send(10, 10 * 128));
        assert!(send(12, 12 * 128), "skips a slot for the missing packet");
        assert!(!send(11, 11 * 128), "too late: its slot was played or skipped");
        assert!(!send(12, 12 * 128), "duplicate");
        let stats = jb.stats();
        assert_eq!((stats.packets_rx, stats.dropped_late, stats.lost), (2, 2, 1));
    }
}
