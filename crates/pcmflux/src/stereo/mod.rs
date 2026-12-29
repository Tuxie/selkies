/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The stereo input: music, or a voice as a good microphone has it, as a sound source of the
//! session of its own, beside the microphone.
//!
//! The microphone is made for calls, and mono. This one takes what the client's device captured, in
//! Opus or as plain samples (`packet.rs`), and writes it into a buffer (`ring.rs`) that PipeWire's
//! own thread reads as it needs the sound (`pipewire.rs`). The buffer follows the client's clock
//! and holds back what the packets' lateness asks for (`arrivals.rs`), and at the least what each
//! packet does.

mod arrivals;
mod packet;
mod pipewire;
mod ring;

use std::time::Instant;

use packet::{CHANNELS, MAX_FRAMES, Packet, Sound};

use crate::OpusDec;

/// A packet of the stereo input that was found to be whole.
pub struct StereoPacket<'a>(Packet<'a>);

impl<'a> StereoPacket<'a> {
    /// Read what a client sent, the transport's opcode taken off; `None` where it is malformed or
    /// out of bounds.
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        Packet::parse(data).map(StereoPacket)
    }

    /// One Opus packet of a transport that has a framing of its own: `position` is that of its
    /// first frame, `first` whether a capture begins with it, and `minimum` the frames to hold back
    /// at the least. `None` where the packet or what is to be held back is out of bounds.
    pub fn opus(data: &'a [u8], position: u32, first: bool, minimum: u32) -> Option<Self> {
        Packet::opus(data, position, first, minimum).map(StereoPacket)
    }

    /// Whether a capture begins with it.
    pub fn is_first(&self) -> bool {
        self.0.first
    }
}

/// A client's stereo input in PipeWire's graph, there until it is dropped, which takes it out and
/// waits for the graph to be done with it. It is silent while nothing is written.
pub struct StereoSource {
    writer: ring::Writer,
    node: pipewire::Node,
    decoder: OpusDec,
    decoded: Vec<f32>,
}

impl StereoSource {
    /// Publish the source. Waits for PipeWire, up to some seconds. Fails where the library is
    /// missing or cannot steer a stream's rate (older than 1.4), or no daemon answers.
    pub fn open() -> Result<Self, String> {
        let decoder = OpusDec::new(ring::SAMPLE_RATE, CHANNELS as i32)
            .ok_or("the Opus decoder could not be made")?;
        let (writer, reader) = ring::ring(CHANNELS);
        let node = pipewire::Node::open(reader)?;
        Ok(StereoSource {
            writer,
            node,
            decoder,
            decoded: vec![0.0; CHANNELS * MAX_FRAMES],
        })
    }

    /// Whether the library can carry one at all, or why it cannot. It is looked for once.
    pub fn supported() -> Result<(), String> {
        pipewire::supported()
    }

    /// Whether the node has left the graph: the daemon went away, or refused it.
    pub fn failed(&self) -> bool {
        self.node.failed()
    }

    /// Hand a packet to the graph; it returns at once. An Opus packet that cannot be decoded is
    /// dropped, and is silence of its length once the next one came.
    pub fn write(&mut self, packet: &StereoPacket<'_>) {
        let packet = &packet.0;
        if packet.first {
            self.decoder.reset();
        }
        let samples = match packet.sound {
            Sound::Opus(data) => {
                let decoded = self.decoder.decode_float(data, &mut self.decoded, CHANNELS);
                let Some(frames) = decoded else {
                    return;
                };
                frames * CHANNELS
            }
            Sound::Bytes(_) => {
                let samples = packet.samples();
                let count = samples.len();
                for (slot, sample) in self.decoded.iter_mut().zip(samples) {
                    *slot = sample;
                }
                count
            }
        };
        let samples = &self.decoded[..samples];
        self.writer.push(packet, samples, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_is_decoded_to_as_many_frames_as_it_holds() {
        let mut decoder = OpusDec::new(48_000, 2).expect("a decoder");
        let mut out = vec![1.0; CHANNELS * MAX_FRAMES];
        let silence_of_20_ms = [0xFC, 0xFF, 0xFE];
        let frames = decoder.decode_float(&silence_of_20_ms, &mut out, CHANNELS);
        assert_eq!(frames, Some(960));
        assert!(out[..1920].iter().all(|sample| sample.abs() < 1e-3));
        let of_60_ms = [0xFF, 0x03, 0xFF, 0xFE, 0xFF, 0xFE, 0xFF, 0xFE];
        assert_eq!(decoder.decode_float(&of_60_ms, &mut out, CHANNELS), None);
    }
}
