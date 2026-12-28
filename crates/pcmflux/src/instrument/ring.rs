/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The buffer between the packets a client sends and the graph that plays them: one side writes,
//! the other reads on a real-time thread, and neither waits for the other or allocates.
//!
//! The writer never asks how far the reader is. It writes over what is oldest, and the reader sees
//! to it that it is near the newest sound: it holds a small reserve, starts with it, starts again
//! after it ran dry, and skips what has piled up behind a stalled network or while nobody
//! recorded. A sample is stored in an atomic, so that a reader that fell a whole buffer behind
//! reads the wrong sound at worst, which it then skips.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use super::packet::Packet;

/// What the reserve holds beside one packet, for packets that come late: this part of a second.
const SLACK: u32 = 500;
/// What may pile up beyond the reserve and one packet before it is skipped: this part of a second.
const EXCESS: u32 = 200;
/// What a gap in the positions may come to and be filled with silence: this part of a second.
/// Anything else is another capture.
const GAP: u32 = 10;
/// Frames over which sound fades in or out, or one stretch of it into another.
const FADE: usize = 64;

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
    /// Frames in the last packet.
    packet: AtomicUsize,
}

impl Ring {
    fn frame(&self, at: u64) -> &[AtomicU32] {
        let slot = (at % self.size as u64) as usize * self.channels;
        &self.samples[slot..slot + self.channels]
    }
}

/// The side packets go into.
pub(crate) struct Writer {
    ring: Arc<Ring>,
    /// The position the next packet has if none was lost.
    next: Option<u32>,
    gap: u32,
}

/// The side the graph reads.
pub(crate) struct Reader {
    ring: Arc<Ring>,
    read: u64,
    playing: bool,
    slack: u64,
    excess: u64,
}

/// A buffer for a capture of so many `channels` at `rate`, a quarter of a second long at least.
pub(crate) fn ring(channels: usize, rate: u32) -> (Writer, Reader) {
    let size = (rate as usize / 4).next_power_of_two();
    let ring = Arc::new(Ring {
        channels,
        samples: (0..size * channels).map(|_| AtomicU32::new(0)).collect(),
        size,
        written: AtomicU64::new(0),
        begins: AtomicU64::new(0),
        packet: AtomicUsize::new(0),
    });
    let writer = Writer {
        ring: Arc::clone(&ring),
        next: None,
        gap: rate / GAP,
    };
    let reader = Reader {
        ring,
        read: 0,
        playing: false,
        slack: u64::from(rate / SLACK),
        excess: u64::from(rate / EXCESS),
    };
    (writer, reader)
}

impl Writer {
    /// Write a packet of the ring's own channel count, after silence as long as what was lost
    /// ahead of it. One that follows on nothing begins a capture.
    pub fn push(&mut self, packet: &Packet<'_>) {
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
            _ => ring.begins.store(at, Ordering::Relaxed),
        }
        let mut samples = packet.samples();
        for _ in 0..packet.frames {
            for (slot, sample) in ring.frame(at).iter().zip(&mut samples) {
                slot.store(sample.to_bits(), Ordering::Relaxed);
            }
            at += 1;
        }
        self.next = Some(packet.position.wrapping_add(packet.frames as u32));
        ring.packet.store(packet.frames, Ordering::Relaxed);
        ring.written.store(at, Ordering::Release);
    }
}

impl Reader {
    /// Fill `out`, whole frames of the ring's channels, with what comes next, or with silence
    /// where there is none.
    pub fn fill(&mut self, out: &mut [f32]) {
        let ring = Arc::clone(&self.ring);
        let frames = out.len() / ring.channels;
        let wanted = frames as u64;
        let written = ring.written.load(Ordering::Acquire);
        let begins = ring.begins.load(Ordering::Relaxed);
        let packet = ring.packet.load(Ordering::Relaxed) as u64;
        let reserve = packet + self.slack;
        let ahead = written.saturating_sub(self.read);
        if self.read < begins || ahead > ring.size as u64 / 2 + wanted {
            self.playing = false;
        }
        if !self.playing {
            let unheard = written.saturating_sub(self.read.max(begins));
            if unheard < wanted + reserve {
                out.fill(0.0);
                return;
            }
            self.read = written - wanted - reserve;
            self.copy(out);
            fade(out, ring.channels, |t| t);
            self.playing = true;
            return;
        }
        if ahead < wanted {
            let (rest, silence) = out.split_at_mut(ahead as usize * ring.channels);
            self.copy(rest);
            let tail = rest.len().saturating_sub(FADE * ring.channels);
            fade(&mut rest[tail..], ring.channels, |t| 1.0 - t);
            silence.fill(0.0);
            self.playing = false;
            return;
        }
        if ahead - wanted > reserve + packet + self.excess {
            let from = self.read;
            self.read = written - wanted - reserve;
            self.copy(out);
            let faded = frames.min(FADE);
            for (n, frame) in out.chunks_exact_mut(ring.channels).take(faded).enumerate() {
                let t = (n + 1) as f32 / (faded + 1) as f32;
                for (new, old) in frame.iter_mut().zip(ring.frame(from + n as u64)) {
                    *new = *new * t + f32::from_bits(old.load(Ordering::Relaxed)) * (1.0 - t);
                }
            }
            return;
        }
        self.copy(out);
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

/// Scale the first [`FADE`] frames of `out` by `gain`, which is given how far through they are.
fn fade(out: &mut [f32], channels: usize, gain: impl Fn(f32) -> f32) {
    let faded = (out.len() / channels).min(FADE);
    for (n, frame) in out.chunks_exact_mut(channels).take(faded).enumerate() {
        let gain = gain((n + 1) as f32 / (faded + 1) as f32);
        frame.iter_mut().for_each(|sample| *sample *= gain);
    }
}

#[cfg(test)]
mod tests {
    use super::super::packet::packet;
    use super::*;

    const RATE: u32 = 48_000;
    /// The reserve with packets of 128 frames.
    const RESERVE: usize = 128 + 96;

    /// Sends 128-frame packets whose samples count up, so that a sample tells where it is from.
    struct Client {
        writer: Writer,
        position: u32,
        first: bool,
    }

    impl Client {
        fn send(&mut self, packets: usize) {
            for _ in 0..packets {
                let samples: Vec<f32> = (0..128).map(|n| (self.position + n) as f32).collect();
                let data = packet(self.first, RATE, self.position, 1, &samples);
                self.writer
                    .push(&Packet::parse(&data).expect("well formed"));
                self.first = false;
                self.position += 128;
            }
        }
    }

    fn pair() -> (Client, Reader) {
        let (writer, reader) = ring(1, RATE);
        let client = Client {
            writer,
            position: 1,
            first: true,
        };
        (client, reader)
    }

    fn read(reader: &mut Reader) -> Vec<f32> {
        let mut out = vec![-1.0; 128];
        reader.fill(&mut out);
        out
    }

    /// Whether the frames go on from `from` one by one.
    fn counts(frames: &[f32], from: f32) -> bool {
        frames
            .iter()
            .enumerate()
            .all(|(n, x)| *x == from + n as f32)
    }

    #[test]
    fn it_starts_with_its_reserve_and_goes_on_without_a_gap() {
        let (mut client, mut reader) = pair();
        client.send(2);
        assert_eq!(read(&mut reader), [0.0; 128], "not enough for the reserve");
        client.send(1);
        let out = read(&mut reader);
        let from = (3 * 128 - 128 - RESERVE) as f32 + 1.0;
        assert!(counts(&out[FADE..], from + FADE as f32), "{out:?}");
        assert!(out[0] < 1.0, "it fades in");
        for turn in 1..10_000 {
            client.send(1);
            let out = read(&mut reader);
            assert!(counts(&out, from + (turn * 128) as f32), "turn {turn}");
        }
    }

    #[test]
    fn channels_stay_apart_and_in_order() {
        let (mut writer, mut reader) = ring(3, RATE);
        for n in 0..4_u32 {
            let samples: Vec<f32> = (0..3 * 128).map(|s| (s % 3) as f32 + 1.0).collect();
            let data = packet(n == 0, RATE, n * 128, 3, &samples);
            writer.push(&Packet::parse(&data).expect("well formed"));
        }
        let mut out = vec![0.0; 3 * 128];
        reader.fill(&mut out);
        let (frames, _) = out.as_chunks::<3>();
        assert!(frames[FADE..].iter().all(|frame| *frame == [1.0, 2.0, 3.0]));
    }

    #[test]
    fn it_fades_out_as_it_runs_dry_and_waits_for_its_reserve() {
        let (mut client, mut reader) = pair();
        client.send(3);
        read(&mut reader);
        read(&mut reader);
        let out = read(&mut reader);
        let left = RESERVE - 128;
        assert!(counts(&out[..left - FADE], (3 * 128 - left) as f32 + 1.0));
        assert!(out[left - 1] < out[left - FADE] / 10.0, "it fades out");
        assert_eq!(out[left..], [0.0; 128 - 96], "and is silent then");
        client.send(1);
        assert_eq!(read(&mut reader), [0.0; 128]);
        client.send(2);
        assert!(read(&mut reader)[127] > 0.0);
    }

    #[test]
    fn what_piled_up_is_skipped_without_a_jump() {
        let (mut client, mut reader) = pair();
        client.send(3);
        read(&mut reader);
        client.send(40);
        let out = read(&mut reader);
        let newest = client.position as f32;
        assert_eq!(out[127], newest - RESERVE as f32 - 1.0);
        assert!(out[0] < newest / 10.0, "the old sound fades into the new");
        assert!(out.windows(2).all(|two| two[1] > two[0]));
    }

    #[test]
    fn a_listener_that_comes_late_hears_the_newest() {
        let (mut client, mut reader) = pair();
        client.send(100_000);
        let out = read(&mut reader);
        assert_eq!(out[127], (client.position as usize - RESERVE - 1) as f32);
    }

    #[test]
    fn lost_packets_are_silence_of_their_length() {
        let (mut client, mut reader) = pair();
        client.send(3);
        read(&mut reader);
        client.position += 128;
        client.send(1);
        let heard: Vec<f32> = (0..3).flat_map(|_| read(&mut reader)).collect();
        assert!(counts(&heard[..RESERVE], (3 * 128 - RESERVE) as f32 + 1.0));
        assert_eq!(heard[RESERVE..RESERVE + 128], [0.0; 128]);
        assert_eq!(heard[RESERVE + 128], (4 * 128 + 1) as f32);
    }

    #[test]
    fn another_capture_starts_afresh() {
        for (position, first) in [(1, true), (1, false), (9_000_000, false)] {
            let (mut client, mut reader) = pair();
            client.send(30);
            read(&mut reader);
            client.position = position;
            client.first = first;
            client.send(1);
            assert_eq!(read(&mut reader), [0.0; 128], "nothing of the one before");
            client.send(2);
            let end = read(&mut reader)[127];
            assert_eq!(end, (position as usize + 3 * 128 - RESERVE - 1) as f32);
        }
    }

    #[test]
    fn positions_wrap() {
        let (mut writer, mut reader) = ring(1, RATE);
        let mut position = u32::MAX - 200;
        for n in 0..6 {
            let data = packet(n == 0, RATE, position, 1, &[0.5; 128]);
            writer.push(&Packet::parse(&data).expect("well formed"));
            position = position.wrapping_add(128);
        }
        assert_eq!(read(&mut reader)[127], 0.5);
        assert_eq!(read(&mut reader), [0.5; 128]);
    }
}
