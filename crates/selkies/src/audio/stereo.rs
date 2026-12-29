/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The stereo input: music, or a voice as a good microphone has it, from a client's device into a
//! source of PipeWire's graph, "Selkies Stereo".
//!
//! One [`StereoInput`] stands for the process, not for a connection or a transport. A page's
//! packets (`pcmflux::StereoPacket`, or over WebRTC the Opus of a track) publish the source with
//! the first of them, which a page sends as soon as its input is on, silent or not. The source then
//! stays, so that a program that records from it goes on after a reload of the page. It is opened
//! and closed off the caller's thread, and what arrives meanwhile is dropped: it would be late by
//! the time there is a graph to play it.
//!
//! One connection is heard at a time. The one that begins a capture last has the source, and the
//! one before it is not heard until it begins another.
//!
//! Who may use it is the transport's to say, as it is for the microphone (`microphone.rs`), beside
//! which it runs: a session may have both on at once, each as a source of its own.

use std::sync::Arc;
use std::time::{Duration, Instant};

use log::{info, warn};
use parking_lot::Mutex;
use pcmflux::{StereoPacket, StereoSource};

use super::ClientId;
use crate::settings::settings;

/// How long a source that could not be opened, or was lost, waits before a packet opens another.
const RETRY_DELAY: Duration = Duration::from_secs(5);

/// The frames held back at the least of a transport whose packets do not say: 5 ms, half of a
/// packet.
const OPUS_MINIMUM_FRAMES: u32 = 240;

/// What became of one packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StereoWrite {
    /// Played, or dropped for now.
    Taken,
    /// There is no stereo input in this session: the settings turn it off, or the host has no
    /// PipeWire that can carry one. The transport tells the page `STEREO_INPUT_DISABLED` once.
    Refused,
}

/// A source as this module uses it, which the tests stand in for.
trait Source: Send {
    fn failed(&self) -> bool;
    fn write(&mut self, packet: &StereoPacket<'_>);
}

impl Source for StereoSource {
    fn failed(&self) -> bool {
        StereoSource::failed(self)
    }

    fn write(&mut self, packet: &StereoPacket<'_>) {
        StereoSource::write(self, packet);
    }
}

type Opener = Box<dyn Fn() -> Result<Box<dyn Source>, String> + Send + Sync>;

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

/// The session's stereo input.
pub struct StereoInput {
    enabled: bool,
    open: Opener,
    state: Mutex<State>,
}

impl StereoInput {
    /// The stereo input as the settings have it: a microphone locked off takes it along. A source
    /// is published once a page sends sound.
    pub fn from_settings() -> Arc<StereoInput> {
        let s = settings();
        let microphone = s.microphone_enabled();
        let mut enabled = s.audio_enabled().on
            && s.stereo_input_enabled().on
            && (microphone.on || !microphone.locked);
        if enabled && let Err(reason) = StereoSource::supported() {
            enabled = false;
            info!(target: "audio", "No stereo input in this session: {reason}.");
        }
        Self::with(enabled, Box::new(|| Ok(Box::new(StereoSource::open()?))))
    }

    fn with(enabled: bool, open: Opener) -> Arc<StereoInput> {
        Arc::new(StereoInput {
            enabled,
            open,
            state: Mutex::new(State {
                player: None,
                slot: Slot::Empty(None),
            }),
        })
    }

    /// One that refuses everything.
    #[cfg(test)]
    pub(crate) fn off() -> Arc<StereoInput> {
        Self::with(false, Box::new(|| Err(String::new())))
    }

    /// Whether a page may use it at all.
    pub fn offered(&self) -> bool {
        self.enabled
    }

    /// Play one packet of the connection `id`, the opcode taken off, as [`Self::play`]. A malformed
    /// packet is dropped.
    pub fn write(self: &Arc<Self>, id: ClientId, data: &[u8]) -> StereoWrite {
        self.play(id, StereoPacket::parse(data))
    }

    /// Play one Opus packet of the connection `id`, whose first frame is the stream's at
    /// `position`, as [`Self::play`]: `first` begins a capture.
    pub fn write_opus(
        self: &Arc<Self>,
        id: ClientId,
        opus: &[u8],
        position: u32,
        first: bool,
    ) -> StereoWrite {
        let packet = StereoPacket::opus(opus, position, first, OPUS_MINIMUM_FRAMES);
        self.play(id, packet)
    }

    /// Play a packet of the connection `id`, if there is one. Must be called on the runtime, which
    /// a source is opened from.
    fn play(self: &Arc<Self>, id: ClientId, packet: Option<StereoPacket<'_>>) -> StereoWrite {
        if !self.enabled {
            return StereoWrite::Refused;
        }
        let Some(packet) = packet else {
            return StereoWrite::Taken;
        };
        let mut state = self.state.lock();
        if state.player != Some(id) {
            if state.player.is_some() && !packet.is_first() {
                return StereoWrite::Taken;
            }
            state.player = Some(id);
        }
        match &mut state.slot {
            Slot::Open(source) if !source.failed() => {
                source.write(&packet);
            }
            Slot::Opening => {}
            Slot::Empty(Some(retry)) if Instant::now() < *retry => {}
            slot => {
                let old = std::mem::replace(slot, Slot::Opening);
                let input = Arc::clone(self);
                tokio::task::spawn_blocking(move || input.publish(old));
            }
        }
        StereoWrite::Taken
    }

    /// Let go of what was there and open a source. Blocks until PipeWire answers.
    fn publish(&self, old: Slot) {
        drop(old);
        let slot = match (self.open)() {
            Ok(source) => {
                info!(target: "audio", "Stereo input published.");
                Slot::Open(source)
            }
            Err(reason) => {
                warn!(target: "audio", "The stereo input could not be published: {reason}.");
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

    /// How many sources a test opened and closed, and the packets they were sent.
    #[derive(Default)]
    struct Log {
        opened: usize,
        closed: usize,
        packets: usize,
        failed: bool,
        refuse: bool,
    }

    struct Fake(Arc<Mutex<Log>>);

    impl Source for Fake {
        fn failed(&self) -> bool {
            self.0.lock().failed
        }
        fn write(&mut self, _packet: &StereoPacket<'_>) {
            self.0.lock().packets += 1;
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            self.0.lock().closed += 1;
        }
    }

    fn input() -> (Arc<StereoInput>, Arc<Mutex<Log>>) {
        let log = Arc::new(Mutex::new(Log::default()));
        let made = Arc::clone(&log);
        let open = move || {
            let mut log = made.lock();
            log.opened += 1;
            if log.refuse {
                return Err("a test".to_string());
            }
            log.failed = false;
            Ok(Box::new(Fake(Arc::clone(&made))) as Box<dyn Source>)
        };
        (StereoInput::with(true, Box::new(open)), log)
    }

    /// A packet of four frames.
    fn packet(first: bool) -> Vec<u8> {
        let mut data = vec![0, u8::from(first)];
        data.extend([0; 8 + 4 * 4 * 2]);
        data
    }

    async fn opened(input: &StereoInput) {
        while matches!(input.state.lock().slot, Slot::Opening) {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn the_source_outlives_the_connection_that_published_it() {
        let (input, log) = input();
        input.write(1, &packet(true));
        opened(&input).await;
        input.write(1, &packet(false));
        input.leave(1);
        input.write(2, &packet(true));
        let log = log.lock();
        assert_eq!((log.opened, log.closed, log.packets), (1, 0, 2));
    }

    #[tokio::test]
    async fn the_last_to_begin_is_the_one_that_is_heard() {
        let (input, log) = input();
        input.write(1, &packet(true));
        opened(&input).await;
        input.write(2, &packet(false));
        assert_eq!(log.lock().packets, 0, "it began nothing");
        input.write(2, &packet(true));
        assert_eq!(log.lock().packets, 1);
        input.write(1, &packet(false));
        input.leave(1);
        assert_eq!(log.lock().packets, 1, "the one before is not heard");
        input.write(2, &packet(false));
        assert_eq!(log.lock().packets, 2);
    }

    #[tokio::test]
    async fn a_lost_source_is_replaced_and_a_refused_one_waited_for() {
        let (input, log) = input();
        input.write(1, &packet(true));
        opened(&input).await;
        {
            let mut log = log.lock();
            log.failed = true;
            log.refuse = true;
        }
        for _ in 0..5 {
            input.write(1, &packet(false));
            opened(&input).await;
        }
        let log = log.lock();
        assert_eq!((log.opened, log.closed, log.packets), (2, 1, 0));
    }

    #[tokio::test]
    async fn an_opus_track_plays_like_the_packets_of_a_page() {
        let (input, log) = input();
        input.write_opus(1, &[0xfc; 40], 960, true);
        opened(&input).await;
        input.write_opus(1, &[0xfc; 40], 1440, false);
        assert_eq!(log.lock().packets, 1);
        input.write(2, &packet(true));
        input.write_opus(1, &[0xfc; 40], 1920, false);
        assert_eq!(log.lock().packets, 2, "another connection began since");
        input.write_opus(1, &[], 2400, true);
        assert_eq!(log.lock().packets, 2, "there is nothing in it");
    }

    #[tokio::test]
    async fn nothing_is_published_for_what_is_malformed_or_turned_off() {
        let (input, log) = input();
        assert_eq!(input.write(1, &[0; 9]), StereoWrite::Taken);
        assert!(matches!(input.state.lock().slot, Slot::Empty(None)));
        let off = StereoInput::with(false, Box::new(|| unreachable!()));
        assert_eq!(off.write(1, &packet(true)), StereoWrite::Refused);
        assert_eq!(log.lock().opened, 0);
    }
}
