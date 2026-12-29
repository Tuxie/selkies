/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What a client sends of its stereo input: blocks of sound, each saying all there is to know of
//! itself, so that nothing but the coder depends on a packet before it. Nothing here reaches
//! outside the module, so a fuzz build (`fuzz/`) compiles it on its own.
//!
//! A packet is, in little-endian order: the format (`u8`, 0 for 32-bit float samples, 1 for one
//! Opus packet), flags (`u8`, bit 0 on the first packet of a capture), the frames to hold back at
//! the least (`u32`), the position of its first frame since the capture began (`u32`, wrapping),
//! and the sound, two channels at 48 kHz, whose samples are interleaved. The opcode ahead of it is
//! the transport's.

/// Left and right.
pub(crate) const CHANNELS: usize = 2;
/// The most frames a packet holds, 43 ms.
pub(crate) const MAX_FRAMES: usize = 2048;
/// The most frames a client may ask to have held back: 85 ms.
pub(crate) const MAX_MINIMUM_FRAMES: u32 = 4096;
/// The longest Opus packet, of three frames at the highest rate a frame has.
pub(crate) const MAX_OPUS_BYTES: usize = 3 * 1275 + 7;
/// The bytes ahead of the sound.
const HEADER_BYTES: usize = 10;
/// The format of 32-bit float samples.
const FORMAT_F32: u8 = 0;
/// The format of an Opus packet.
const FORMAT_OPUS: u8 = 1;
/// The flag of a capture's first packet.
const FLAG_FIRST: u8 = 1;

/// The sound of a packet.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Sound<'a> {
    /// Samples as they came.
    Bytes(&'a [[u8; 4]]),
    /// An Opus packet, which is to be decoded first.
    Opus(&'a [u8]),
}

/// One packet.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Packet<'a> {
    /// Whether a capture begins with it.
    pub first: bool,
    /// How many frames are to be held back at the least, however even the packets come.
    pub minimum: u32,
    pub position: u32,
    pub sound: Sound<'a>,
}

impl<'a> Packet<'a> {
    /// Read a packet; `None` for one of another format, out of the bounds above, or whose samples
    /// are not whole frames.
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        let (header, body) = data.split_first_chunk::<HEADER_BYTES>()?;
        let [format, flags, m0, m1, m2, m3, p0, p1, p2, p3] = *header;
        let minimum = u32::from_le_bytes([m0, m1, m2, m3]);
        if minimum > MAX_MINIMUM_FRAMES {
            return None;
        }
        let sound = match format {
            FORMAT_F32 => {
                let (samples, rest) = body.as_chunks::<4>();
                let whole = rest.is_empty() && samples.len().is_multiple_of(CHANNELS);
                if !whole || !(1..=MAX_FRAMES).contains(&(samples.len() / CHANNELS)) {
                    return None;
                }
                Sound::Bytes(samples)
            }
            FORMAT_OPUS if (1..=MAX_OPUS_BYTES).contains(&body.len()) => Sound::Opus(body),
            _ => return None,
        };
        Some(Packet {
            first: flags & FLAG_FIRST != 0,
            minimum,
            position: u32::from_le_bytes([p0, p1, p2, p3]),
            sound,
        })
    }

    /// An Opus packet whose framing the transport read; `None` where it is out of the bounds above.
    pub fn opus(data: &'a [u8], position: u32, first: bool, minimum: u32) -> Option<Self> {
        let bounded = (1..=MAX_OPUS_BYTES).contains(&data.len()) && minimum <= MAX_MINIMUM_FRAMES;
        bounded.then_some(Packet {
            first,
            minimum,
            position,
            sound: Sound::Opus(data),
        })
    }

    /// The samples, interleaved, of which an Opus packet has none yet. One that is no number is
    /// silence, since a program that filters its input would carry it on for good.
    pub fn samples(&self) -> impl ExactSizeIterator<Item = f32> + 'a {
        let sound = self.sound;
        let count = match sound {
            Sound::Bytes(samples) => samples.len(),
            Sound::Opus(_) => 0,
        };
        (0..count).map(move |at| {
            let sample = match sound {
                Sound::Bytes(samples) => f32::from_le_bytes(samples[at]),
                Sound::Opus(_) => 0.0,
            };
            if sample.is_finite() { sample } else { 0.0 }
        })
    }
}

/// A packet of samples as a client writes it.
#[cfg(test)]
pub(crate) fn packet(first: bool, minimum: u32, position: u32, samples: &[f32]) -> Vec<u8> {
    let mut out = vec![FORMAT_F32, u8::from(first)];
    out.extend(minimum.to_le_bytes());
    out.extend(position.to_le_bytes());
    out.extend(samples.iter().flat_map(|sample| sample.to_le_bytes()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_packet_reads_back_as_it_was_written() {
        let data = packet(true, 384, 0xFFFF_FF80, &[0.5, -0.5, 1.5, 0.0]);
        let read = Packet::parse(&data).expect("well formed");
        assert_eq!((read.first, read.minimum), (true, 384));
        assert_eq!(read.position, 0xFFFF_FF80);
        assert_eq!(read.samples().collect::<Vec<_>>(), [0.5, -0.5, 1.5, 0.0]);
    }

    #[test]
    fn an_opus_packet_is_left_as_it_is() {
        let mut data = packet(false, 0, 480, &[]);
        data[0] = FORMAT_OPUS;
        assert!(Packet::parse(&data).is_none(), "it is empty");
        data.extend([0xFC, 1, 2]);
        let read = Packet::parse(&data).expect("well formed");
        assert_eq!(read.sound, Sound::Opus(&[0xFC, 1, 2]));
        assert_eq!(read.samples().len(), 0);
        data.resize(HEADER_BYTES + MAX_OPUS_BYTES + 1, 0);
        assert!(Packet::parse(&data).is_none(), "it is too long");
    }

    #[test]
    fn a_sample_that_is_no_number_is_silence() {
        let data = packet(false, 128, 0, &[f32::NAN, f32::INFINITY, 0.25, 0.5]);
        let read = Packet::parse(&data).expect("well formed");
        assert_eq!(read.samples().collect::<Vec<_>>(), [0.0, 0.0, 0.25, 0.5]);
    }

    #[test]
    fn what_is_out_of_bounds_is_refused() {
        let good = packet(true, 128, 0, &[0.0; 8]);
        assert!(Packet::parse(&good).is_some());
        let mut format = good.clone();
        format[0] = 2;
        let minimum = packet(true, MAX_MINIMUM_FRAMES + 1, 0, &[0.0; 8]);
        let long = packet(true, 0, 0, &vec![0.0; CHANNELS * (MAX_FRAMES + 1)]);
        let odd = packet(true, 0, 0, &[0.0; 3]);
        for (data, what) in [
            (&format[..], "another format"),
            (&minimum, "too much held back"),
            (&long, "too many frames"),
            (&odd, "a frame cut short"),
            (&good[..good.len() - 1], "a sample cut short"),
            (&good[..HEADER_BYTES], "no sound"),
            (&good[..HEADER_BYTES - 1], "no whole header"),
            (&[], "nothing"),
        ] {
            assert!(Packet::parse(data).is_none(), "{what}");
        }
        let most = packet(
            true,
            MAX_MINIMUM_FRAMES,
            0,
            &vec![0.0; CHANNELS * MAX_FRAMES],
        );
        assert!(Packet::parse(&most).is_some());
    }
}
