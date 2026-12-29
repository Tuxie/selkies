/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The buffer between the packets a client sends and the graph that plays them: one side writes,
//! the other reads on a real-time thread, and neither waits for the other or allocates.
//!
//! The writer never asks how far the reader is. It writes over what is oldest, and says when its
//! sound may be played (`arrivals.rs`). The reader keeps to that: it starts there, starts there
//! again after it ran dry, and skips what has piled up behind a stalled network or while nobody
//! recorded. What is left, as two clocks drift apart or packets begin or cease to come late, it
//! makes up for by a speed too little changed to be heard. It goes by the time and not by how much
//! is in the buffer, which is a whole packet more or less from one moment to the next.
//!
//! A sample is stored in an atomic, so that a reader that fell a whole buffer behind reads the
//! wrong sound at worst, which it then skips.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

use super::arrivals::{Arrivals, NANOS_PER_SECOND};
use super::packet::Packet;

/// The rate all sound is sent at, in Hz.
pub(crate) const SAMPLE_RATE: u32 = 48_000;
/// How far off the reader may be, in nanoseconds; less is made up for by speed. Behind by more it
/// skips, and ahead by more, as the client asks for much more to be held back, it waits.
const MAX_OFFSET_NS: i64 = 15 * NANOS_PER_SECOND / 1000;
/// The time over which it is smoothed how far behind the reader is, in nanoseconds.
const SMOOTHING_NS: f64 = 0.5 * NANOS_PER_SECOND as f64;
/// The change of speed for each nanosecond the reader is off: 500 ppm for a millisecond.
const RATE_CHANGE_PER_NS: f64 = 500e-12;
/// The most the speed is changed by. It is less than two cents, a pitch nobody tells from another.
const MAX_RATE_CHANGE: f64 = 1000e-6;
/// What a gap in the positions may come to and be filled with silence: this part of a second.
/// Anything else is another capture.
const MAX_GAP_DIVISOR: u32 = 10;
/// Frames over which sound fades in or out, or one stretch of it into another.
const FADE_FRAMES: usize = 64;

/// The frames, and how far they are written.
struct Ring {
    channels: usize,
    samples: Box<[AtomicU32]>,
    /// Frames kept, a power of two.
    size: usize,
    /// Frames written so far.
    written: AtomicU64,
    /// Where in those the present capture begins.
    begins: AtomicU64,
    /// When the first of them may be played, had it been of the present capture, in nanoseconds.
    due: AtomicI64,
    /// The moment times are counted from.
    epoch: Instant,
}

impl Ring {
    fn frame(&self, at: u64) -> &[AtomicU32] {
        let slot = (at % self.size as u64) as usize * self.channels;
        &self.samples[slot..slot + self.channels]
    }

    /// How long so many `frames` play, in nanoseconds.
    fn frames_to_nanos(&self, frames: u64) -> i64 {
        (i128::from(frames) * i128::from(NANOS_PER_SECOND) / i128::from(SAMPLE_RATE)) as i64
    }

    /// The frames played in so many nanoseconds.
    fn nanos_to_frames(&self, time: i64) -> u64 {
        (i128::from(time.max(0)) * i128::from(SAMPLE_RATE) / i128::from(NANOS_PER_SECOND)) as u64
    }

    fn nanos_since_epoch(&self, moment: Instant) -> i64 {
        moment.saturating_duration_since(self.epoch).as_nanos() as i64
    }
}

/// The side packets go into.
pub(crate) struct Writer {
    ring: Arc<Ring>,
    /// The position the next packet has if none was lost.
    next: Option<u32>,
    gap: u32,
    arrivals: Arrivals,
}

/// The side the graph reads.
pub(crate) struct Reader {
    ring: Arc<Ring>,
    read: u64,
    playing: bool,
    /// How far behind it has been lately, in nanoseconds; less than nothing is too far ahead.
    behind: f64,
}

/// A buffer for a capture of so many `channels`, half a second long at least.
pub(crate) fn ring(channels: usize) -> (Writer, Reader) {
    let size = (SAMPLE_RATE as usize / 2).next_power_of_two();
    let ring = Arc::new(Ring {
        channels,
        samples: (0..size * channels).map(|_| AtomicU32::new(0)).collect(),
        size,
        written: AtomicU64::new(0),
        begins: AtomicU64::new(0),
        due: AtomicI64::new(0),
        epoch: Instant::now(),
    });
    let writer = Writer {
        ring: Arc::clone(&ring),
        next: None,
        gap: SAMPLE_RATE / MAX_GAP_DIVISOR,
        arrivals: Arrivals::new(),
    };
    let reader = Reader {
        ring,
        read: 0,
        playing: false,
        behind: 0.0,
    };
    (writer, reader)
}

impl Writer {
    /// Write the `samples` of a packet that arrived `now`, interleaved in the ring's own channel
    /// count, after silence as long as what was lost ahead of it. One that follows on nothing
    /// begins a capture.
    pub fn push(&mut self, packet: &Packet<'_>, samples: &[f32], now: Instant) {
        let ring = &*self.ring;
        let mut at = ring.written.load(Ordering::Relaxed);
        let lost = self.next.map(|next| packet.position.wrapping_sub(next));
        match lost {
            Some(lost) if !packet.first && lost <= self.gap => {
                for _ in 0..lost {
                    ring.frame(at)
                        .iter()
                        .for_each(|s| s.store(0, Ordering::Relaxed));
                    at += 1;
                }
            }
            _ => {
                ring.begins.store(at, Ordering::Relaxed);
                self.arrivals.restart();
            }
        }
        let due = self.arrivals.take(
            ring.nanos_since_epoch(now),
            ring.frames_to_nanos(at),
            ring.frames_to_nanos(packet.minimum.into()),
        );
        let frames = samples.len() / ring.channels;
        for frame in samples.chunks_exact(ring.channels) {
            for (slot, sample) in ring.frame(at).iter().zip(frame) {
                slot.store(sample.to_bits(), Ordering::Relaxed);
            }
            at += 1;
        }
        self.next = Some(packet.position.wrapping_add(frames as u32));
        ring.due.store(due, Ordering::Relaxed);
        ring.written.store(at, Ordering::Release);
    }
}

impl Reader {
    /// Fill `out`, whole frames of the ring's channels, with what is to be played `now`, or with
    /// silence where there is nothing. Returns the time a frame is to last from now on, as a part
    /// of what it lasts at the ring's rate.
    pub fn fill(&mut self, out: &mut [f32], now: Instant) -> f64 {
        let ring = Arc::clone(&self.ring);
        let frames = out.len() / ring.channels;
        let wanted = frames as u64;
        let written = ring.written.load(Ordering::Acquire);
        let begins = ring.begins.load(Ordering::Relaxed);
        let played = ring.nanos_since_epoch(now) - ring.due.load(Ordering::Relaxed);
        let ahead = written.saturating_sub(self.read);
        if self.read < begins || ahead > ring.size as u64 / 2 + wanted {
            self.playing = false;
        }
        if !self.playing {
            self.behind = 0.0;
            let until = ring.nanos_to_frames(played);
            if until < self.read.max(begins) + wanted || until > written {
                out.fill(0.0);
                return 1.0;
            }
            self.read = until - wanted;
            self.copy(out);
            fade(out, ring.channels, |t| t);
            self.playing = true;
            return 1.0;
        }
        if ahead < wanted {
            let (rest, silence) = out.split_at_mut(ahead as usize * ring.channels);
            self.copy(rest);
            fade_out(rest, ring.channels);
            silence.fill(0.0);
            self.playing = false;
            return 1.0;
        }
        let behind = played - ring.frames_to_nanos(self.read + wanted);
        if behind > MAX_OFFSET_NS {
            let from = self.read;
            self.read = ring.nanos_to_frames(played).min(written) - wanted;
            self.behind = 0.0;
            self.copy(out);
            let faded = frames.min(FADE_FRAMES);
            for (n, frame) in out.chunks_exact_mut(ring.channels).take(faded).enumerate() {
                let t = (n + 1) as f32 / (faded + 1) as f32;
                for (new, old) in frame.iter_mut().zip(ring.frame(from + n as u64)) {
                    *new = *new * t + f32::from_bits(old.load(Ordering::Relaxed)) * (1.0 - t);
                }
            }
            return 1.0;
        }
        self.copy(out);
        if behind < -MAX_OFFSET_NS {
            fade_out(out, ring.channels);
            self.playing = false;
            return 1.0;
        }
        let share = (ring.frames_to_nanos(wanted) as f64 / SMOOTHING_NS).min(1.0);
        self.behind += (behind as f64 - self.behind) * share;
        1.0 - (self.behind * RATE_CHANGE_PER_NS).clamp(-MAX_RATE_CHANGE, MAX_RATE_CHANGE)
    }

    /// Copy the next frames into `out` and move past them.
    fn copy(&mut self, out: &mut [f32]) {
        for frame in out.chunks_exact_mut(self.ring.channels) {
            for (sample, slot) in frame.iter_mut().zip(self.ring.frame(self.read)) {
                *sample = f32::from_bits(slot.load(Ordering::Relaxed));
            }
            self.read += 1;
        }
    }
}

/// Scale the first [`FADE_FRAMES`] frames of `out` by `gain`, which is given how far through they
/// are.
fn fade(out: &mut [f32], channels: usize, gain: impl Fn(f32) -> f32) {
    let faded = (out.len() / channels).min(FADE_FRAMES);
    for (n, frame) in out.chunks_exact_mut(channels).take(faded).enumerate() {
        let gain = gain((n + 1) as f32 / (faded + 1) as f32);
        frame.iter_mut().for_each(|sample| *sample *= gain);
    }
}

/// Fade the last [`FADE_FRAMES`] frames of `out` into silence.
fn fade_out(out: &mut [f32], channels: usize) {
    let tail = out.len().saturating_sub(FADE_FRAMES * channels);
    fade(&mut out[tail..], channels, |t| 1.0 - t);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::super::arrivals::{MAX_RESERVE_NS, MIN_RESERVE_NS};
    use super::super::packet::packet;
    use super::*;

    impl Writer {
        /// Write a packet of samples as a client sends it.
        fn receive(&mut self, data: &[u8], now: Instant) {
            let packet = Packet::parse(data).expect("well formed");
            self.push(&packet, &packet.samples().collect::<Vec<_>>(), now);
        }
    }

    const MILLISECOND: f64 = 1e-3;
    /// The time every packet takes at least.
    const TRANSIT_TIME: f64 = 7.0 * MILLISECOND;

    /// A client whose packets take their time to come, and a graph at 48 kHz that plays them, each
    /// by a clock of its own and in blocks of its own. Times are in seconds.
    struct Session {
        writer: Writer,
        reader: Reader,
        /// The frames the client has held back.
        minimum: u32,
        block: u32,
        quantum: u32,
        /// How much faster the client's clock is.
        ppm: f64,
        /// Frames sent, whose number a sample is.
        sent: u32,
        arrived: f64,
        cycle: u32,
        /// What a frame lasts, as the reader has it, and the part of one that is left over.
        lasts: f64,
        rest: f64,
    }

    /// What came of a while.
    #[derive(Debug, Default)]
    struct Heard {
        /// Times the sound broke off.
        gaps: usize,
        /// The delays of the first frames of its cycles, at first, at last, and between, without
        /// the way's own time.
        delays: Vec<f64>,
    }

    impl Heard {
        fn last(&self) -> f64 {
            *self.delays.last().expect("it was heard")
        }

        /// How far apart the shortest and the longest delay are.
        fn spread(&self) -> f64 {
            let least = self.delays.iter().copied().fold(f64::MAX, f64::min);
            self.delays.iter().copied().fold(0.0, f64::max) - least
        }
    }

    impl Session {
        fn new(block: u32, quantum: u32, ppm: f64) -> Session {
            let (writer, reader) = ring(1);
            Session {
                writer,
                reader,
                minimum: 0,
                block,
                quantum,
                ppm,
                sent: 0,
                arrived: 0.0,
                cycle: 0,
                lasts: 1.0,
                rest: 0.0,
            }
        }

        /// When a frame was captured.
        fn captured(&self, frame: u64) -> f64 {
            frame as f64 / (f64::from(SAMPLE_RATE) * (1.0 + self.ppm * 1e-6))
        }

        fn moment(&self, time: f64) -> Instant {
            self.reader.ring.epoch + Duration::from_secs_f64(time)
        }

        /// Go on for so many `seconds`, with every packet as late as `late` has it for when it was
        /// captured. None overtakes another.
        fn run(&mut self, seconds: f64, late: impl Fn(f64) -> f64) -> Heard {
            let mut heard = Heard::default();
            let mut out = Vec::new();
            let samples: Vec<f32> = vec![0.25; self.block as usize];
            let mut data = packet(true, self.minimum, 0, &samples);
            let cycles = (seconds * 48_000.0 / f64::from(self.quantum)) as u32;
            for _ in 0..cycles {
                self.cycle += 1;
                let now =
                    f64::from(self.cycle) * f64::from(self.quantum) / 48_000.0 + 0.4 * MILLISECOND;
                loop {
                    let whole = self.captured(u64::from(self.sent + self.block));
                    let arrives = self.arrived.max(whole + TRANSIT_TIME + late(whole));
                    if arrives > now {
                        break;
                    }
                    data[1] = u8::from(self.sent == 0);
                    data[6..10].copy_from_slice(&self.sent.to_le_bytes());
                    let moment = self.moment(arrives);
                    self.writer.receive(&data, moment);
                    self.arrived = arrives;
                    self.sent += self.block;
                }
                self.rest += f64::from(self.quantum) / self.lasts;
                out.resize(self.rest as usize, 0.0);
                self.rest -= out.len() as f64;
                let played = self.reader.playing;
                self.lasts = self.reader.fill(&mut out, self.moment(now));
                assert!((self.lasts - 1.0).abs() < MAX_RATE_CHANGE + 1e-9);
                heard.gaps += usize::from(played && !self.reader.playing);
                if self.reader.playing {
                    let first = self.reader.read - out.len() as u64;
                    heard.delays.push(now - self.captured(first) - TRANSIT_TIME);
                }
            }
            heard
        }

        /// What the blocks at both ends take, which no buffer can do without.
        fn blocks(&self) -> f64 {
            f64::from(self.block) / f64::from(SAMPLE_RATE) + f64::from(self.quantum) / 48_000.0
        }
    }

    /// The blocks a session may have: the packet and the graph's.
    const BLOCK_SIZES: [(u32, u32); 5] = [(128, 128), (64, 64), (64, 128), (128, 64), (128, 1024)];

    /// Numbers from 0 to 1 as if by chance, the same for the same `seed`.
    fn chance(seed: f64) -> f64 {
        let bits = seed.to_bits().wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let bits = (bits ^ bits >> 32).wrapping_mul(0xd6e8_feb8_6659_fd93);
        (bits >> 11) as f64 / (1_u64 << 53) as f64
    }

    /// Lateness around a `mean`, of which most is less and some is many times as much.
    fn jitter(mean: f64) -> impl Fn(f64) -> f64 {
        move |time| -mean * (1.0 - chance(time)).ln()
    }

    #[test]
    fn an_even_way_has_the_least_delay_there_can_be() {
        for (block, quantum) in BLOCK_SIZES {
            let mut session = Session::new(block, quantum, 0.0);
            let heard = session.run(60.0, |_| 0.0);
            let spare = heard.last() - session.blocks();
            assert_eq!(heard.gaps, 0, "{block} {quantum}");
            assert!(
                (0.4 * MILLISECOND..0.6 * MILLISECOND).contains(&spare),
                "{spare}"
            );
            assert!(heard.spread() < 0.1 * MILLISECOND, "{block} {quantum}");
        }
    }

    #[test]
    fn clocks_that_drift_apart_change_the_delay_by_less_than_half_a_millisecond() {
        for ppm in [-100.0, 100.0] {
            let mut session = Session::new(128, 128, ppm);
            let heard = session.run(600.0, |_| 0.0);
            assert_eq!(heard.gaps, 0, "{ppm}");
            assert!(
                heard.spread() < 0.5 * MILLISECOND,
                "{ppm}: {}",
                heard.spread()
            );
        }
        for (block, quantum) in BLOCK_SIZES {
            for ppm in [-300.0, -100.0, 100.0, 300.0] {
                let mut session = Session::new(block, quantum, ppm);
                let heard = session.run(40.0, |_| 0.0);
                assert_eq!(heard.gaps, 0, "{block} {quantum} {ppm}");
                let most = if ppm.abs() > 100.0 { 1.5 } else { 0.5 };
                assert!(
                    heard.spread() < most * MILLISECOND,
                    "{block} {quantum} {ppm}"
                );
            }
        }
    }

    #[test]
    fn jitter_is_made_up_for_and_then_given_back() {
        for (block, quantum) in BLOCK_SIZES {
            let mut session = Session::new(block, quantum, 50.0);
            let before = session.run(10.0, |_| 0.0).last();
            session.run(10.0, jitter(0.5 * MILLISECOND));
            let during = session.run(60.0, jitter(0.5 * MILLISECOND));
            assert!(during.gaps <= 1, "{block} {quantum}: {}", during.gaps);
            assert!(during.last() > before + 2.0 * MILLISECOND);
            assert!(during.last() < before + 10.0 * MILLISECOND);
            let after = session.run(45.0, |_| 0.0);
            assert_eq!(after.gaps, 0);
            assert!((after.last() - before).abs() < 0.5 * MILLISECOND);
        }
    }

    #[test]
    fn a_stall_is_one_gap_and_no_delay() {
        for (block, quantum) in BLOCK_SIZES {
            let mut session = Session::new(block, quantum, 0.0);
            let before = session.run(5.3, |_| 0.0).last();
            let stalled = move |time: f64| (5.5 - time).max(0.0);
            let during = session.run(1.2, stalled);
            assert_eq!(during.gaps, 1, "{block} {quantum}");
            let after = session.run(20.0, |_| 0.0);
            assert_eq!(after.gaps, 0);
            assert!((after.delays[0] - before).abs() < 0.5 * MILLISECOND);
            assert!(after.spread() < 0.5 * MILLISECOND);
        }
    }

    #[test]
    fn a_minimum_spares_the_first_late_packet_its_gap() {
        for minimum in [32, 64, 96, 128, 192, 256, 384, 512, 1024, 2048, 3072, 4096] {
            let mut session = Session::new(128, 128, 0.0);
            session.minimum = minimum;
            let held = f64::from(minimum) / f64::from(SAMPLE_RATE);
            let heard = session.run(3.0, |_| 0.0);
            assert!((heard.last() - session.blocks() - held).abs() < 0.1 * MILLISECOND);
            let shaken = session.run(3.0, |time| {
                let into = time - 4.0;
                if into > 0.0 {
                    (held - 0.5 * MILLISECOND - into).max(0.0)
                } else {
                    0.0
                }
            });
            assert_eq!(shaken.gaps, 0, "{minimum}");
        }
    }

    #[test]
    fn another_minimum_is_there_soon() {
        for (from, to, gaps) in [(0, 4096, 1), (4096, 0, 0), (512, 1024, 0), (1024, 512, 0)] {
            let mut session = Session::new(128, 128, 0.0);
            session.minimum = from;
            session.run(3.0, |_| 0.0);
            session.minimum = to;
            assert_eq!(session.run(15.0, |_| 0.0).gaps, gaps, "{from} to {to}");
            let least = (f64::from(to) / f64::from(SAMPLE_RATE)).max(0.5 * MILLISECOND);
            let off = session.run(1.0, |_| 0.0).last() - session.blocks() - least;
            assert!(off.abs() < 0.2 * MILLISECOND, "{from} to {to}: {off}");
        }
    }

    #[test]
    fn a_network_past_the_limit_costs_sound_and_not_delay() {
        let mut session = Session::new(128, 128, 0.0);
        let shaken = jitter(25.0 * MILLISECOND);
        let calm_for_a_while = |time: f64| if time % 1.0 < 0.4 { 0.0 } else { shaken(time) };
        let heard = session.run(60.0, calm_for_a_while);
        assert!(heard.gaps > 10);
        let most = heard.delays.iter().copied().fold(0.0, f64::max);
        assert!(
            most < session.blocks()
                + MAX_RESERVE_NS as f64 / NANOS_PER_SECOND as f64
                + 2.0 * MILLISECOND,
            "{most}"
        );
    }

    #[test]
    fn a_reader_that_is_behind_plays_faster() {
        let mut session = Session::new(128, 128, 0.0);
        session.run(1.0, |_| 0.0);
        session.reader.read -= 240;
        session.run(0.5, |_| 0.0);
        assert!(session.lasts < 1.0);
        session.reader.read += 260;
        session.run(1.0, |_| 0.0);
        assert!(session.lasts > 1.0);
    }

    /// A client and a graph of the same clock whose samples count up, one packet and one cycle of
    /// 128 frames a turn, so that a sample tells where it is from.
    struct Turns {
        writer: Writer,
        reader: Reader,
        position: u32,
        first: bool,
        turn: u32,
    }

    impl Turns {
        fn new() -> Turns {
            let (writer, reader) = ring(1);
            Turns {
                writer,
                reader,
                position: 1,
                first: true,
                turn: 0,
            }
        }

        /// The present turn's moment, and a little after it for a cycle.
        fn now(&self, later: f64) -> Instant {
            let time = f64::from(self.turn) * 128.0 / 48_000.0 + later;
            self.reader.ring.epoch + Duration::from_secs_f64(time)
        }

        fn send(&mut self) {
            let samples: Vec<f32> = (0..128).map(|n| (self.position + n) as f32).collect();
            let data = packet(self.first, 0, self.position, &samples);
            let now = self.now(0.0);
            self.writer.receive(&data, now);
            self.first = false;
            self.position += 128;
        }

        fn read(&mut self) -> Vec<f32> {
            let mut out = vec![-1.0; 128];
            let now = self.now(MIN_RESERVE_NS as f64 / NANOS_PER_SECOND as f64 + 1e-6);
            self.reader.fill(&mut out, now);
            self.turn += 1;
            out
        }

        fn turn(&mut self) -> Vec<f32> {
            self.send();
            self.read()
        }
    }

    /// Whether the frames go on from `from` one by one.
    fn counts(frames: &[f32], from: f32) -> bool {
        frames
            .iter()
            .enumerate()
            .all(|(n, x)| *x == from + n as f32)
    }

    #[test]
    fn it_fades_in_and_goes_on_without_a_gap() {
        let mut turns = Turns::new();
        assert_eq!(turns.turn(), [0.0; 128], "it is not time yet");
        let out = turns.turn();
        assert!(
            counts(&out[FADE_FRAMES..], 1.0 + FADE_FRAMES as f32),
            "{out:?}"
        );
        assert!(out[0] < 1.0, "it fades in");
        for turn in 1..10_000 {
            let out = turns.turn();
            assert!(counts(&out, (turn * 128) as f32 + 1.0), "turn {turn}");
        }
    }

    #[test]
    fn channels_stay_apart_and_in_order() {
        let (mut writer, mut reader) = ring(3);
        let epoch = reader.ring.epoch;
        for n in 0..4_u32 {
            let samples: Vec<f32> = (0..3 * 128).map(|s| (s % 3) as f32 + 1.0).collect();
            let data = packet(n == 0, 0, n * 128, &samples);
            writer.receive(&data, epoch);
        }
        let mut out = vec![0.0; 3 * 128];
        reader.fill(
            &mut out,
            epoch + Duration::from_nanos(MIN_RESERVE_NS as u64),
        );
        let (frames, _) = out.as_chunks::<3>();
        assert!(
            frames[FADE_FRAMES..]
                .iter()
                .all(|frame| *frame == [1.0, 2.0, 3.0])
        );
    }

    #[test]
    fn it_fades_out_as_it_runs_dry_and_goes_on_where_it_should() {
        let mut turns = Turns::new();
        for _ in 0..10 {
            turns.turn();
        }
        turns.reader.read += 28;
        let out = turns.read();
        assert!(
            counts(&out[..100 - FADE_FRAMES], (9 * 128 + 29) as f32),
            "{out:?}"
        );
        assert!(out[99] < out[100 - FADE_FRAMES] / 10.0, "it fades out");
        assert_eq!(out[100..], [0.0; 28], "and is silent then");
        turns.position += 128;
        let out = turns.turn();
        assert_eq!(out, [0.0; 128], "what it plays now was lost");
        assert_eq!(turns.turn()[127], (12 * 128) as f32);
    }

    #[test]
    fn what_piled_up_is_skipped_without_a_jump() {
        let mut turns = Turns::new();
        for _ in 0..30 {
            turns.turn();
        }
        turns.reader.read -= 1000;
        let out = turns.turn();
        assert_eq!(out[127], (30 * 128) as f32);
        assert!(out[0] < 29.0 * 128.0 - 900.0, "the old fades into the new");
        assert!(out.windows(2).all(|two| two[1] > two[0]));
    }

    #[test]
    fn a_listener_that_comes_late_hears_the_newest() {
        let mut turns = Turns::new();
        for _ in 0..10_000 {
            turns.send();
            turns.turn += 1;
        }
        assert_eq!(turns.turn()[127], (10_000 * 128) as f32);
    }

    #[test]
    fn lost_packets_are_silence_of_their_length() {
        let mut turns = Turns::new();
        for _ in 0..10 {
            turns.turn();
        }
        turns.position += 128;
        turns.turn += 1;
        turns.send();
        let ring = &turns.reader.ring;
        let kept = |at: u64| f32::from_bits(ring.frame(at)[0].load(Ordering::Relaxed));
        assert_eq!(kept(10 * 128 - 1), (10 * 128) as f32);
        assert!((10 * 128..11 * 128).all(|at| kept(at) == 0.0));
        assert_eq!(kept(11 * 128), (11 * 128 + 1) as f32);
    }

    #[test]
    fn another_capture_starts_afresh() {
        for (position, first) in [(1, true), (1, false), (9_000_000, false)] {
            let mut turns = Turns::new();
            for _ in 0..30 {
                turns.turn();
            }
            turns.position = position;
            turns.first = first;
            assert_eq!(turns.turn(), [0.0; 128], "nothing of the one before");
            let end = turns.turn()[127];
            assert_eq!(end, (position + 127) as f32);
        }
    }

    #[test]
    fn positions_wrap() {
        let mut turns = Turns::new();
        turns.position = u32::MAX - 300;
        let mut data = Vec::new();
        for n in 0..6 {
            data = packet(n == 0, 0, turns.position, &[0.5; 128]);
            let now = turns.now(0.0);
            turns.writer.receive(&data, now);
            turns.position = turns.position.wrapping_add(128);
            let out = turns.read();
            assert!(n < 2 || out == [0.5; 128]);
        }
        assert!(!data.is_empty());
    }

    #[test]
    fn a_client_that_sends_what_it_likes_is_borne() {
        let (mut writer, mut reader) = ring(1);
        let epoch = reader.ring.epoch;
        for n in 0..200_000_u32 {
            let roll = chance(f64::from(n));
            let position = match roll {
                ..0.01 => u32::MAX,
                ..0.02 => n.wrapping_mul(977),
                _ => n * 128,
            };
            let now = epoch + Duration::from_micros(u64::from(n) * 300);
            let data = packet(roll > 0.999, 0, position, &[0.5; 128]);
            writer.receive(&data, now);
            if n.is_multiple_of(9) {
                let mut out = [-1.0; 128];
                let lasts = reader.fill(&mut out, now);
                assert!((lasts - 1.0).abs() < MAX_RATE_CHANGE + 1e-9);
                assert!(out.iter().all(|x| (0.0..=0.5).contains(x)));
            }
        }
    }
}
