/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The DAW input on Windows, where there is no PipeWire to publish one in: every packet is
//! refused, and the page is told so.

use std::sync::Arc;

use super::ClientId;

/// What became of one packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DawWrite {
    /// Played, or dropped for now.
    Taken,
    /// There is no DAW input in this session. The transport tells the page `DAW_INPUT_DISABLED`
    /// once.
    Refused,
}

/// The session's DAW input, of which there is none.
pub struct DawInput;

impl DawInput {
    /// The DAW input as the settings have it.
    pub fn from_settings() -> Arc<DawInput> {
        Arc::new(DawInput)
    }

    /// Refuse a packet.
    pub fn write(self: &Arc<Self>, _id: ClientId, _data: &[u8]) -> DawWrite {
        DawWrite::Refused
    }

    /// The connection `id` ended.
    pub fn leave(&self, _id: ClientId) {}
}
