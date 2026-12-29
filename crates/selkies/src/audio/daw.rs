/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The DAW input: what a client plays or sings, its packets into a source of PipeWire's graph.
//!
//! One [`DawInput`] stands for the process, not for a connection. A page's packets
//! (`pcmflux::DawPacket`) publish the source with the first of them, and it then stays, so that
//! what the user connected it to in a recording program survives a reload of the page. A capture of
//! other channels has it published anew, since those are settled as a node is made. A source is
//! opened and closed off the caller's thread, and what arrives meanwhile is dropped: it would be
//! late by the time there is a graph to play it.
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
use pcmflux::{DawPacket, DawSource};

use super::ClientId;
use crate::settings::settings;

/// How long a source that could not be opened, or was lost, waits before a packet opens another.
const RETRY_DELAY: Duration = Duration::from_secs(5);

/// What became of one packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DawWrite {
    /// Played, or dropped for now.
    Taken,
    /// There is no DAW input in this session: the settings lock it off, or the host has no
    /// PipeWire that can carry one. The transport tells the page `DAW_INPUT_DISABLED` once.
    Refused,
}

/// A source as this module uses it, which the tests stand in for.
trait Source: Send {
    fn channels(&self) -> usize;
    fn failed(&self) -> bool;
    fn write(&mut self, packet: &DawPacket<'_>);
}

impl Source for DawSource {
    fn channels(&self) -> usize {
        DawSource::channels(self)
    }

    fn failed(&self) -> bool {
        DawSource::failed(self)
    }

    fn write(&mut self, packet: &DawPacket<'_>) {
        DawSource::write(self, packet);
    }
}

type Opener = Box<dyn Fn(usize, usize) -> Result<Box<dyn Source>, String> + Send + Sync>;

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

/// The session's DAW input.
pub struct DawInput {
    enabled: bool,
    open: Opener,
    state: Mutex<State>,
}

impl DawInput {
    /// The DAW input as the settings have it: where nobody turned it on, a microphone locked off
    /// takes it along. A source is published once somebody plays.
    pub fn from_settings() -> Arc<DawInput> {
        let s = settings();
        let input = s.daw_input_enabled();
        let microphone = s.microphone_enabled();
        let mut enabled = s.audio_enabled().on
            && (input.on || !(input.locked || (microphone.locked && !microphone.on)));
        if enabled && let Err(reason) = DawSource::supported() {
            enabled = false;
            if input.on {
                warn!(target: "audio", "No DAW input in this session: {reason}.");
            }
        }
        Self::with(
            enabled,
            Box::new(|channels, frames| Ok(Box::new(DawSource::open(channels, frames)?))),
        )
    }

    fn with(enabled: bool, open: Opener) -> Arc<DawInput> {
        Arc::new(DawInput {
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
    pub fn write(self: &Arc<Self>, id: ClientId, data: &[u8]) -> DawWrite {
        if !self.enabled {
            return DawWrite::Refused;
        }
        let Some(packet) = DawPacket::parse(data) else {
            return DawWrite::Taken;
        };
        let mut state = self.state.lock();
        if state.player != Some(id) {
            if state.player.is_some() && !packet.is_first() {
                return DawWrite::Taken;
            }
            state.player = Some(id);
        }
        match &mut state.slot {
            Slot::Open(source) if source.channels() == packet.channels() && !source.failed() => {
                source.write(&packet);
            }
            Slot::Opening => {}
            Slot::Empty(Some(retry)) if Instant::now() < *retry => {}
            slot => {
                let old = std::mem::replace(slot, Slot::Opening);
                let (input, channels, frames) =
                    (Arc::clone(self), packet.channels(), packet.frames());
                tokio::task::spawn_blocking(move || input.publish(old, channels, frames));
            }
        }
        DawWrite::Taken
    }

    /// Let go of what was there and open a source for so many `channels`. Blocks until PipeWire
    /// answers.
    fn publish(&self, old: Slot, channels: usize, frames: usize) {
        drop(old);
        let slot = match (self.open)(channels, frames) {
            Ok(source) => {
                info!(target: "audio", "DAW input published, with {channels} channels.");
                Slot::Open(source)
            }
            Err(reason) => {
                warn!(target: "audio", "The DAW input could not be published: {reason}.");
                Slot::Empty(Some(Instant::now() + RETRY_DELAY))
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
        opened: Vec<usize>,
        closed: usize,
        frames: usize,
        failed: bool,
        refuse: bool,
    }

    struct Fake(usize, Arc<Mutex<Log>>);

    impl Source for Fake {
        fn channels(&self) -> usize {
            self.0
        }
        fn failed(&self) -> bool {
            self.1.lock().failed
        }
        fn write(&mut self, packet: &DawPacket<'_>) {
            self.1.lock().frames += packet.frames();
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            self.1.lock().closed += 1;
        }
    }

    fn input() -> (Arc<DawInput>, Arc<Mutex<Log>>) {
        let log = Arc::new(Mutex::new(Log::default()));
        let made = Arc::clone(&log);
        let open = move |channels, _| {
            let mut log = made.lock();
            log.opened.push(channels);
            if log.refuse {
                return Err("a test".to_string());
            }
            log.failed = false;
            Ok(Box::new(Fake(channels, Arc::clone(&made))) as Box<dyn Source>)
        };
        (DawInput::with(true, Box::new(open)), log)
    }

    /// A packet of four frames.
    fn packet(first: bool, channels: u8) -> Vec<u8> {
        let mut data = vec![0, channels, u8::from(first)];
        data.extend([0; 8]);
        data.extend(vec![0; 4 * 4 * usize::from(channels)]);
        data
    }

    async fn opened(input: &DawInput) {
        while matches!(input.state.lock().slot, Slot::Opening) {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn the_source_outlives_the_connection_that_published_it() {
        let (input, log) = input();
        input.write(1, &packet(true, 2));
        opened(&input).await;
        input.write(1, &packet(false, 2));
        input.leave(1);
        input.write(2, &packet(true, 2));
        let log = log.lock();
        assert_eq!((log.opened.len(), log.closed, log.frames), (1, 0, 8));
    }

    #[tokio::test]
    async fn other_channels_publish_it_anew() {
        let (input, log) = input();
        for channels in [2, 8, 8, 1] {
            input.write(1, &packet(true, channels));
            opened(&input).await;
            input.write(1, &packet(false, channels));
        }
        let log = log.lock();
        assert_eq!(log.opened, [2, 8, 1]);
        assert_eq!((log.closed, log.frames), (2, 20));
    }

    #[tokio::test]
    async fn the_last_to_begin_is_the_one_that_is_heard() {
        let (input, log) = input();
        input.write(1, &packet(true, 1));
        opened(&input).await;
        input.write(2, &packet(false, 1));
        assert_eq!(log.lock().frames, 0, "it began nothing");
        input.write(2, &packet(true, 1));
        assert_eq!(log.lock().frames, 4);
        input.write(1, &packet(false, 1));
        input.leave(1);
        assert_eq!(log.lock().frames, 4, "the one before is not heard");
        input.write(2, &packet(false, 1));
        assert_eq!(log.lock().frames, 8);
    }

    #[tokio::test]
    async fn a_lost_source_is_replaced_and_a_refused_one_waited_for() {
        let (input, log) = input();
        input.write(1, &packet(true, 1));
        opened(&input).await;
        {
            let mut log = log.lock();
            log.failed = true;
            log.refuse = true;
        }
        for _ in 0..5 {
            input.write(1, &packet(false, 1));
            opened(&input).await;
        }
        let log = log.lock();
        assert_eq!((log.opened.len(), log.closed, log.frames), (2, 1, 0));
    }

    #[tokio::test]
    async fn nothing_is_published_for_what_is_malformed_or_locked_off() {
        let (input, log) = input();
        assert_eq!(input.write(1, &[0; 9]), DawWrite::Taken);
        assert!(matches!(input.state.lock().slot, Slot::Empty(None)));
        let off = DawInput::with(false, Box::new(|_, _| unreachable!()));
        let data = packet(true, 1);
        assert_eq!(off.write(1, &data), DawWrite::Refused);
        assert!(log.lock().opened.is_empty());
    }
}
