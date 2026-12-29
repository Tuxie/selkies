/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a client plays or sings for a DAW, as a sound source of the session: PCM out of its packets
//! and straight into PipeWire's graph, beside the microphone and apart from it.
//!
//! The microphone is made for speech. It is coded, sent in packets of 20 ms, and played through a
//! PulseAudio stream and a virtual source that JACK programs do not connect to by themselves. A
//! musician who hears themselves through the session needs the way to be short instead, so here a
//! packet (`packet.rs`) is one block of the client's sound card, written into a buffer (`ring.rs`)
//! that the graph's own thread reads as it needs the sound (`pipewire.rs`). It holds back as little
//! as the packets' lateness allows (`arrivals.rs`), or as much as the client asks for, since a gap
//! in a recording is there for good; and it follows the client's clock. There is no coder, no
//! thread, and no stream to another server between them.

mod arrivals;
mod packet;
mod pipewire;
mod ring;

use std::time::Instant;

use packet::Packet;

/// A packet of the DAW input that was found to be whole.
pub struct DawPacket<'a>(Packet<'a>);

impl<'a> DawPacket<'a> {
    /// Read what a client sent, the transport's opcode taken off; `None` where it is malformed or
    /// out of bounds.
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        Packet::parse(data).map(DawPacket)
    }

    /// The channels of the capture it is of.
    pub fn channels(&self) -> usize {
        self.0.channels
    }

    /// Whether a capture begins with it.
    pub fn is_first(&self) -> bool {
        self.0.first
    }

    /// The frames it holds.
    pub fn frames(&self) -> usize {
        self.0.frames
    }
}

/// A client's DAW input in PipeWire's graph, there until it is dropped, which takes it out and
/// waits for the graph to be done with it. It is silent while nothing is written.
pub struct DawSource {
    channels: usize,
    writer: ring::Writer,
    node: pipewire::Node,
}

impl DawSource {
    /// Publish a source with a port for each of so many `channels`, whose packets hold as many
    /// `frames`, a length the graph is asked to run in while a program records from it. Waits for
    /// PipeWire, up to some seconds. Fails where the library is missing or cannot steer a stream's
    /// rate (older than 1.4), or no daemon answers.
    pub fn open(channels: usize, frames: usize) -> Result<Self, String> {
        let (writer, reader) = ring::ring(channels);
        let node = pipewire::Node::open(channels, frames, reader)?;
        Ok(DawSource {
            channels,
            writer,
            node,
        })
    }

    /// Whether the library can carry one at all, or why it cannot. It is looked for once.
    pub fn supported() -> Result<(), String> {
        pipewire::supported()
    }

    /// The channels it was opened for. Others need another source, since a node's ports are settled
    /// as it is made.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Whether the node has left the graph: the daemon went away, or refused it.
    pub fn failed(&self) -> bool {
        self.node.failed()
    }

    /// Hand a packet to the graph; it returns at once. One of other channels is dropped.
    pub fn write(&mut self, packet: &DawPacket<'_>) {
        if packet.channels() == self.channels {
            self.writer.push(&packet.0, Instant::now());
        }
    }
}
