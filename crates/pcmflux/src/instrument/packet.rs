/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a client sends of an instrument: PCM as its sound card captured it, one packet a captured
//! block, each saying all there is to know of itself, so that nothing depends on a packet before
//! it. Nothing here reaches outside the module, so a fuzz build (`fuzz/`) compiles it on its own.
//!
//! A packet is, in little-endian order: the format (`u8`, 0 for 32-bit float samples), the
//! channels (`u8`), flags (`u8`, bit 0 on the first packet of a capture), the capture's rate in Hz
//! (`u32`), the position of its first frame since the capture began (`u32`, wrapping), and the
//! frames, their channels interleaved. The opcode ahead of it is the transport's.

/// The most channels a capture has.
pub(crate) const MAX_CHANNELS: usize = 32;
/// The most frames a packet holds: many times what a browser captures at once, and 43 ms at
/// 48 kHz.
pub(crate) const MAX_FRAMES: usize = 2048;
/// The rates sound cards capture at, in Hz.
const RATES: std::ops::RangeInclusive<u32> = 8_000..=192_000;
/// The bytes ahead of the frames.
const HEADER: usize = 11;
/// The format of 32-bit float samples, the one there is.
const FLOAT: u8 = 0;
/// The flag of a capture's first packet.
const FIRST: u8 = 1;

/// One packet, its frames still as they came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Packet<'a> {
    pub channels: usize,
    /// Whether a capture begins with it.
    pub first: bool,
    pub rate: u32,
    pub position: u32,
    /// How many frames it holds, one at least.
    pub frames: usize,
    samples: &'a [[u8; 4]],
}

impl<'a> Packet<'a> {
    /// Read a packet; `None` for one of another format, out of the bounds above, or whose bytes
    /// are not whole frames.
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        let (header, body) = data.split_first_chunk::<HEADER>()?;
        let [format, channels, flags, r0, r1, r2, r3, p0, p1, p2, p3] = *header;
        let channels = usize::from(channels);
        let rate = u32::from_le_bytes([r0, r1, r2, r3]);
        if format != FLOAT || !(1..=MAX_CHANNELS).contains(&channels) || !RATES.contains(&rate) {
            return None;
        }
        let (samples, rest) = body.as_chunks::<4>();
        let frames = samples.len() / channels;
        if !rest.is_empty()
            || !samples.len().is_multiple_of(channels)
            || !(1..=MAX_FRAMES).contains(&frames)
        {
            return None;
        }
        Some(Packet {
            channels,
            first: flags & FIRST != 0,
            rate,
            position: u32::from_le_bytes([p0, p1, p2, p3]),
            frames,
            samples,
        })
    }

    /// The samples, interleaved. One that is no number is silence, since a program that filters
    /// its input would carry it on for good.
    pub fn samples(&self) -> impl ExactSizeIterator<Item = f32> + 'a {
        self.samples.iter().map(|bytes| {
            let sample = f32::from_le_bytes(*bytes);
            if sample.is_finite() { sample } else { 0.0 }
        })
    }
}

/// A packet as a client writes it.
#[cfg(test)]
pub(crate) fn packet(
    first: bool,
    rate: u32,
    position: u32,
    channels: u8,
    samples: &[f32],
) -> Vec<u8> {
    let mut out = vec![FLOAT, channels, u8::from(first)];
    out.extend(rate.to_le_bytes());
    out.extend(position.to_le_bytes());
    out.extend(samples.iter().flat_map(|sample| sample.to_le_bytes()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_packet_reads_back_as_it_was_written() {
        let data = packet(true, 44_100, 0xFFFF_FF80, 2, &[0.5, -0.5, 1.5, 0.0]);
        let read = Packet::parse(&data).expect("well formed");
        assert_eq!((read.channels, read.rate, read.frames), (2, 44_100, 2));
        assert_eq!((read.first, read.position), (true, 0xFFFF_FF80));
        assert_eq!(read.samples().collect::<Vec<_>>(), [0.5, -0.5, 1.5, 0.0]);
    }

    #[test]
    fn a_sample_that_is_no_number_is_silence() {
        let data = packet(false, 48_000, 0, 1, &[f32::NAN, f32::INFINITY, 0.25]);
        let read = Packet::parse(&data).expect("well formed");
        assert_eq!(read.samples().collect::<Vec<_>>(), [0.0, 0.0, 0.25]);
    }

    #[test]
    fn what_is_out_of_bounds_is_refused() {
        let good = packet(true, 48_000, 0, 2, &[0.0; 8]);
        assert!(Packet::parse(&good).is_some());
        for (at, value, what) in [
            (0, 1, "another format"),
            (1, 0, "no channels"),
            (1, 33, "too many channels"),
            (1, 3, "a frame cut short"),
        ] {
            let mut bad = good.clone();
            bad[at] = value;
            assert_eq!(Packet::parse(&bad), None, "{what}");
        }
        assert_eq!(
            Packet::parse(&good[..good.len() - 1]),
            None,
            "half a sample"
        );
        assert_eq!(Packet::parse(&good[..HEADER]), None, "no frames");
        assert_eq!(Packet::parse(&good[..HEADER - 1]), None, "half a header");
        for rate in [0, 7_999, 192_001, u32::MAX] {
            assert_eq!(
                Packet::parse(&packet(true, rate, 0, 1, &[0.0])),
                None,
                "{rate} Hz"
            );
        }
        let most = vec![0.0; MAX_FRAMES * MAX_CHANNELS];
        assert!(Packet::parse(&packet(true, 48_000, 0, 32, &most)).is_some());
        let more = vec![0.0; MAX_FRAMES + 1];
        assert_eq!(Packet::parse(&packet(true, 48_000, 0, 1, &more)), None);
    }
}
