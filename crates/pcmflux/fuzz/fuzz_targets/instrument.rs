/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! An instrument's packet as a client may send it, through the parse that runs before anything is
//! kept of it (`src/instrument/packet.rs`): what it lets pass is within its bounds, holds exactly
//! the samples its channels and frames come to, each of them a number, and nothing panics.
#![no_main]

use libfuzzer_sys::fuzz_target;

#[path = "../../src/instrument/packet.rs"]
mod packet;

fuzz_target!(|data: &[u8]| {
    let Some(packet) = packet::Packet::parse(data) else {
        return;
    };
    assert!((1..=packet::MAX_CHANNELS).contains(&packet.channels));
    assert!((1..=packet::MAX_FRAMES).contains(&packet.frames));
    assert!((8_000..=192_000).contains(&packet.rate));
    let samples = packet.samples();
    assert_eq!(samples.len(), packet.channels * packet.frames);
    assert_eq!(data.len(), 11 + 4 * samples.len());
    assert!(samples.into_iter().all(f32::is_finite));
});
