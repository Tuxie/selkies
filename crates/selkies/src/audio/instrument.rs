/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The instrument a client plays into the session: its packets into a source of PipeWire's graph.
//!
//! One [`Instrument`] stands for the process, not for a connection. A page's packets
//! (`pcmflux::InstrumentPacket`) publish the source with the first of them, and it then stays, so
//! that what the user connected it to in a recording program survives a reload of the page. A
//! capture of other channels or another rate has it published anew, since those are settled as a
//! node is made. A source is opened and closed off the caller's thread, and what arrives meanwhile
//! is dropped: it would be late by the time there is a graph to play it.
//!
//! One connection plays at a time. The one that begins a capture last has the source, and the one
//! before it is not heard until it begins another.
//!
//! Who may play is the transport's to say, as it is for the microphone (`microphone.rs`), with
//! which this shares nothing else: neither its sound, nor its sink, nor its switch.

use std::sync::Arc;
use std::time::{Duration, Instant};

use log::{info, warn};
use parking_lot::Mutex;
use pcmflux::{InstrumentFormat, InstrumentPacket, InstrumentSource};

use super::ClientId;
use crate::settings::settings;

/// How long a source that could not be opened, or was lost, waits before a packet opens another.
const RETRY: Duration = Duration::from_secs(5);

/// What became of one instrument packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstrumentWrite {
    /// Played, or dropped for now.
    Taken,
    /// There is no instrument in this session: the settings lock it off, or the host has no
    /// PipeWire that can carry one. The transport tells the page `INSTRUMENT_DISABLED` once.
    Refused,
}

/// A source as this module uses it, which the tests stand in for.
trait Source: Send {
    fn format(&self) -> InstrumentFormat;
    fn failed(&self) -> bool;
    fn write(&mut self, packet: &InstrumentPacket<'_>);
}

impl Source for InstrumentSource {
    fn format(&self) -> InstrumentFormat {
        InstrumentSource::format(self)
    }

    fn failed(&self) -> bool {
        InstrumentSource::failed(self)
    }

    fn write(&mut self, packet: &InstrumentPacket<'_>) {
        InstrumentSource::write(self, packet);
    }
}

type Opener = Box<dyn Fn(InstrumentFormat, usize) -> Result<Box<dyn Source>, String> + Send + Sync>;

/// Where the source is at.
enum Slot {
    /// There is none, and none is opened before the time given.
    Empty(Option<Instant>),
    /// A thread is opening one.
    Opening,
    Open(Box<dyn Source>),
}

struct State {
    /// The connection that is heard.
    player: Option<ClientId>,
    slot: Slot,
}

/// The session's instrument.
pub struct Instrument {
    enabled: bool,
    open: Opener,
    state: Mutex<State>,
}

impl Instrument {
    /// The instrument as the settings have it. A source is published once somebody plays.
    pub fn from_settings() -> Arc<Instrument> {
        let s = settings();
        let instrument = s.instrument_enabled();
        let mut enabled = s.audio_enabled().on && (instrument.on || !instrument.locked);
        if enabled && let Err(reason) = InstrumentSource::supported() {
            enabled = false;
            if instrument.on {
                warn!(target: "audio", "No instrument input in this session: {reason}.");
            }
        }
        Self::with(
            enabled,
            Box::new(|format, frames| Ok(Box::new(InstrumentSource::open(format, frames)?))),
        )
    }

    fn with(enabled: bool, open: Opener) -> Arc<Instrument> {
        Arc::new(Instrument {
            enabled,
            open,
            state: Mutex::new(State {
                player: None,
                slot: Slot::Empty(None),
            }),
        })
    }

    /// Play one packet of the connection `id`, the opcode taken off. Must be called on the runtime,
    /// which a source is opened from. A malformed packet is dropped.
    pub fn write(self: &Arc<Self>, id: ClientId, data: &[u8]) -> InstrumentWrite {
        if !self.enabled {
            return InstrumentWrite::Refused;
        }
        let Some(packet) = InstrumentPacket::parse(data) else {
            return InstrumentWrite::Taken;
        };
        let mut state = self.state.lock();
        if state.player != Some(id) {
            if state.player.is_some() && !packet.is_first() {
                return InstrumentWrite::Taken;
            }
            state.player = Some(id);
        }
        match &mut state.slot {
            Slot::Open(source) if source.format() == packet.format() && !source.failed() => {
                source.write(&packet);
            }
            Slot::Opening => {}
            Slot::Empty(Some(retry)) if Instant::now() < *retry => {}
            slot => {
                let old = std::mem::replace(slot, Slot::Opening);
                let (instrument, format, frames) =
                    (Arc::clone(self), packet.format(), packet.frames());
                tokio::task::spawn_blocking(move || instrument.publish(old, format, frames));
            }
        }
        InstrumentWrite::Taken
    }

    /// Let go of what was there and open a source for `format`. Blocks until PipeWire answers.
    fn publish(&self, old: Slot, format: InstrumentFormat, frames: usize) {
        drop(old);
        let slot = match (self.open)(format, frames) {
            Ok(source) => {
                info!(target: "audio", "Instrument input published: {} channels at {} Hz.", format.channels, format.rate);
                Slot::Open(source)
            }
            Err(reason) => {
                warn!(target: "audio", "The instrument input could not be published: {reason}.");
                Slot::Empty(Some(Instant::now() + RETRY))
            }
        };
        self.state.lock().slot = slot;
    }

    /// The connection `id` ended; whoever plays next is heard. The source stays.
    pub fn leave(&self, id: ClientId) {
        let mut state = self.state.lock();
        if state.player == Some(id) {
            state.player = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the sources of a test were opened for, whether they are gone, and what they were sent.
    #[derive(Default)]
    struct Log {
        opened: Vec<InstrumentFormat>,
        closed: usize,
        frames: usize,
        failed: bool,
        refuse: bool,
    }

    struct Fake(InstrumentFormat, Arc<Mutex<Log>>);

    impl Source for Fake {
        fn format(&self) -> InstrumentFormat {
            self.0
        }
        fn failed(&self) -> bool {
            self.1.lock().failed
        }
        fn write(&mut self, packet: &InstrumentPacket<'_>) {
            self.1.lock().frames += packet.frames();
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            self.1.lock().closed += 1;
        }
    }

    fn instrument() -> (Arc<Instrument>, Arc<Mutex<Log>>) {
        let log = Arc::new(Mutex::new(Log::default()));
        let made = Arc::clone(&log);
        let open = move |format, _| {
            let mut log = made.lock();
            log.opened.push(format);
            if log.refuse {
                return Err("a test".to_string());
            }
            log.failed = false;
            Ok(Box::new(Fake(format, Arc::clone(&made))) as Box<dyn Source>)
        };
        (Instrument::with(true, Box::new(open)), log)
    }

    /// A packet of four frames.
    fn packet(first: bool, channels: u8, rate: u32) -> Vec<u8> {
        let mut data = vec![0, channels, u8::from(first)];
        data.extend(rate.to_le_bytes());
        data.extend([0; 4]);
        data.extend(vec![0; 4 * 4 * usize::from(channels)]);
        data
    }

    async fn opened(instrument: &Instrument) {
        while matches!(instrument.state.lock().slot, Slot::Opening) {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn the_source_outlives_the_connection_that_published_it() {
        let (instrument, log) = instrument();
        instrument.write(1, &packet(true, 2, 48_000));
        opened(&instrument).await;
        instrument.write(1, &packet(false, 2, 48_000));
        instrument.leave(1);
        instrument.write(2, &packet(true, 2, 48_000));
        let log = log.lock();
        assert_eq!((log.opened.len(), log.closed, log.frames), (1, 0, 8));
    }

    #[tokio::test]
    async fn another_format_publishes_it_anew() {
        let (instrument, log) = instrument();
        for (channels, rate) in [(2, 48_000), (8, 48_000), (8, 44_100)] {
            instrument.write(1, &packet(true, channels, rate));
            opened(&instrument).await;
            instrument.write(1, &packet(false, channels, rate));
        }
        let log = log.lock();
        let formats: Vec<_> = log.opened.iter().map(|f| (f.channels, f.rate)).collect();
        assert_eq!(formats, [(2, 48_000), (8, 48_000), (8, 44_100)]);
        assert_eq!((log.closed, log.frames), (2, 12));
    }

    #[tokio::test]
    async fn the_last_to_begin_is_the_one_that_is_heard() {
        let (instrument, log) = instrument();
        instrument.write(1, &packet(true, 1, 48_000));
        opened(&instrument).await;
        instrument.write(2, &packet(false, 1, 48_000));
        assert_eq!(log.lock().frames, 0, "it began nothing");
        instrument.write(2, &packet(true, 1, 48_000));
        assert_eq!(log.lock().frames, 4);
        instrument.write(1, &packet(false, 1, 48_000));
        instrument.leave(1);
        assert_eq!(log.lock().frames, 4, "the one before is not heard");
        instrument.write(2, &packet(false, 1, 48_000));
        assert_eq!(log.lock().frames, 8);
    }

    #[tokio::test]
    async fn a_lost_source_is_replaced_and_a_refused_one_waited_for() {
        let (instrument, log) = instrument();
        instrument.write(1, &packet(true, 1, 48_000));
        opened(&instrument).await;
        {
            let mut log = log.lock();
            log.failed = true;
            log.refuse = true;
        }
        for _ in 0..5 {
            instrument.write(1, &packet(false, 1, 48_000));
            opened(&instrument).await;
        }
        let log = log.lock();
        assert_eq!((log.opened.len(), log.closed, log.frames), (2, 1, 0));
    }

    #[tokio::test]
    async fn nothing_is_published_for_what_is_malformed_or_locked_off() {
        let (instrument, log) = instrument();
        assert_eq!(instrument.write(1, &[0; 9]), InstrumentWrite::Taken);
        assert!(matches!(instrument.state.lock().slot, Slot::Empty(None)));
        let off = Instrument::with(false, Box::new(|_, _| unreachable!()));
        let data = packet(true, 1, 48_000);
        assert_eq!(off.write(1, &data), InstrumentWrite::Refused);
        assert!(log.lock().opened.is_empty());
    }
}
