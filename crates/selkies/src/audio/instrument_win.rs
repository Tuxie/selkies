/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The instrument input on Windows, where there is no PipeWire to publish one in: every packet is
//! refused, and the page is told so.

use std::sync::Arc;

use super::ClientId;

/// What became of one instrument packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstrumentWrite {
    /// Played, or dropped for now.
    Taken,
    /// There is no instrument in this session. The transport tells the page `INSTRUMENT_DISABLED`
    /// once.
    Refused,
}

/// The session's instrument, of which there is none.
pub struct Instrument;

impl Instrument {
    /// The instrument as the settings have it.
    pub fn from_settings() -> Arc<Instrument> {
        Arc::new(Instrument)
    }

    /// Refuse a packet.
    pub fn write(self: &Arc<Self>, _id: ClientId, _data: &[u8]) -> InstrumentWrite {
        InstrumentWrite::Refused
    }

    /// The connection `id` ended.
    pub fn leave(&self, _id: ClientId) {}
}
