/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A packet of the stereo input as a client may send it, through the parse that runs before
//! anything is kept of it (`src/stereo/packet.rs`), and as the Opus of a transport with a framing
//! of its own: what it lets pass is within its bounds, holds whole frames, each sample of them a
//! number, and nothing panics.
#![no_main]

use libfuzzer_sys::fuzz_target;

#[path = "../../src/stereo/packet.rs"]
mod packet;

fuzz_target!(|data: &[u8]| {
    let minimum = data
        .first_chunk()
        .map_or(0, |held| u32::from_be_bytes(*held));
    if let Some(packet) = packet::Packet::opus(data, 0, true, minimum) {
        assert!((1..=packet::MAX_OPUS_BYTES).contains(&data.len()));
        assert!(packet.minimum <= packet::MAX_MINIMUM_FRAMES);
    }
    let Some(packet) = packet::Packet::parse(data) else {
        return;
    };
    assert!(packet.minimum <= packet::MAX_MINIMUM_FRAMES);
    if let packet::Sound::Opus(opus) = packet.sound {
        assert!((1..=packet::MAX_OPUS_BYTES).contains(&opus.len()));
        return;
    }
    let samples = packet.samples();
    assert!(samples.len().is_multiple_of(packet::CHANNELS));
    assert!((1..=packet::MAX_FRAMES).contains(&(samples.len() / packet::CHANNELS)));
    assert_eq!(data.len(), 10 + 4 * samples.len());
    assert!(samples.into_iter().all(f32::is_finite));
});
