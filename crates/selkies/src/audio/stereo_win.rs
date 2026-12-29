/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The stereo input on Windows, where there is no PipeWire to publish one in: every packet is
//! refused, and the page is told so.

use std::sync::Arc;

use super::ClientId;

/// What became of one packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StereoWrite {
    /// Played, or dropped for now.
    Taken,
    /// There is no stereo input in this session. The transport tells the page
    /// `STEREO_INPUT_DISABLED` once.
    Refused,
}

/// The session's stereo input, of which there is none.
pub struct StereoInput;

impl StereoInput {
    /// The stereo input as the settings have it.
    pub fn from_settings() -> Arc<StereoInput> {
        Arc::new(StereoInput)
    }

    /// Refuse a packet.
    pub fn write(self: &Arc<Self>, _id: ClientId, _data: &[u8]) -> StereoWrite {
        StereoWrite::Refused
    }

    /// Whether a page may use it at all: none may.
    pub fn offered(&self) -> bool {
        false
    }

    /// Refuse a packet.
    pub fn write_opus(
        self: &Arc<Self>,
        _id: ClientId,
        _opus: &[u8],
        _position: u32,
        _first: bool,
    ) -> StereoWrite {
        StereoWrite::Refused
    }

    /// The connection `id` ended.
    pub fn leave(&self, _id: ClientId) {}
}
