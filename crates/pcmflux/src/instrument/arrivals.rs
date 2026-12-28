/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! How long a client's packets take to come, and with it how early their sound may be played.
//!
//! The clocks of the client and the server have nothing in common, so what is known of a packet is
//! only how it compares with others. The earliest of the last seconds tell how fast the way is, and
//! since they are looked for again and again, they follow the client's clock where it runs faster
//! or slower than ours. How much later the others came is what a buffer has to make up for.
//!
//! A way that stalls is not made up for: what a buffer would need to cover that is longer than
//! anybody can play with, so such a packet, and what comes in a rush behind it, counts for
//! nothing.

/// Nanoseconds in a second.
pub(crate) const SECOND: i64 = 1_000_000_000;
/// What is kept in hand however even the packets come. The threads at both ends are as late as
/// that now and then on a machine that has other work, which is to change neither the sound nor
/// the delay.
pub(crate) const REST: i64 = SECOND / 400;
/// What a late packet leaves in hand at the least.
const SPARE: i64 = SECOND / 2000;
/// How late a packet may be and still be made up for.
const LIMIT: i64 = SECOND / 50;
/// The most that is kept in hand, whatever the network does.
pub(crate) const MOST: i64 = LIMIT + SECOND / 1000;
/// The seconds among whose packets the earliest is looked for.
const FLOOR: usize = 2;
/// The seconds for which a late packet is remembered.
const MEMORY: usize = 20;
/// How long packets may come too late before that is taken for how long the way is now.
const MOVED: i64 = SECOND / 2;

/// What is known of the way the packets take. Times are in nanoseconds since one moment, and a
/// packet's is that of its arrival less the place its sound has in the stream.
pub(crate) struct Arrivals {
    /// The second the latest packet came in.
    second: i64,
    /// The earliest packet of each of the last seconds.
    earliest: [Option<i64>; FLOOR],
    /// How late the latest packet of each of the last seconds was.
    late: [i64; MEMORY],
    /// Whether the way has stalled, and what was held up is still coming in.
    stalled: bool,
    /// Since when every packet has come too late to be made up for.
    since: Option<i64>,
}

impl Arrivals {
    pub fn new() -> Self {
        Arrivals {
            second: 0,
            earliest: [None; FLOOR],
            late: [0; MEMORY],
            stalled: false,
            since: None,
        }
    }

    /// Another capture begins, whose places count from elsewhere. The network is the one it was.
    pub fn restart(&mut self) {
        self.earliest = [None; FLOOR];
        self.stalled = false;
        self.since = None;
    }

    /// Take in a packet that arrived `now` with sound whose place in the stream is `place`, and
    /// say when the sound at the place 0 may be played for all of it to be there in time.
    pub fn take(&mut self, now: i64, place: i64) -> i64 {
        self.turn(now / SECOND);
        let way = now - place;
        let mut floor = self.floor().map_or(way, |floor| floor.min(way));
        let mut late = way - floor;
        if late > LIMIT {
            self.stalled = true;
            if now - *self.since.get_or_insert(now) > MOVED {
                self.restart();
                (floor, late) = (way, 0);
            }
        } else {
            self.since = None;
        }
        let slot = &mut self.earliest[self.second as usize % FLOOR];
        *slot = Some(slot.map_or(way, |earliest| earliest.min(way)));
        if !self.stalled {
            let slot = &mut self.late[self.second as usize % MEMORY];
            *slot = late.max(*slot);
        } else if late <= self.worst().max(REST) {
            self.stalled = false;
        }
        floor + self.reserve()
    }

    /// What is kept in hand: what the packet that came latest needed and a quarter more, unless
    /// that is little.
    fn reserve(&self) -> i64 {
        (self.worst() * 5 / 4 + SPARE).clamp(REST, MOST)
    }

    fn worst(&self) -> i64 {
        self.late.iter().copied().fold(0, i64::max)
    }

    fn floor(&self) -> Option<i64> {
        self.earliest.iter().copied().flatten().min()
    }

    /// Forget what is too long ago as another second begins.
    fn turn(&mut self, second: i64) {
        let passed = second.saturating_sub(self.second).clamp(0, MEMORY as i64);
        for n in 0..passed {
            let slot = (second - n) as usize;
            self.earliest[slot % FLOOR] = None;
            self.late[slot % MEMORY] = 0;
        }
        self.second = self.second.max(second);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = SECOND / 1000;
    /// The time from one packet to the next.
    const STEP: i64 = 8 * MS / 3;

    /// Take packets for so many `seconds` from `from` on, each as late as `late` says, and return
    /// what is kept in hand after each.
    fn run(
        arrivals: &mut Arrivals,
        from: i64,
        seconds: i64,
        late: impl Fn(i64) -> i64,
    ) -> Vec<i64> {
        (from * SECOND / STEP..(from + seconds) * SECOND / STEP)
            .map(|n| arrivals.take(n * STEP + 5 * MS + late(n), n * STEP) - 5 * MS)
            .collect()
    }

    #[test]
    fn packets_that_come_evenly_need_the_least() {
        let kept = run(&mut Arrivals::new(), 0, 60, |_| 0);
        assert!(kept.iter().all(|kept| *kept == REST));
    }

    #[test]
    fn what_is_kept_in_hand_anyway_covers_a_little_lateness() {
        let kept = run(&mut Arrivals::new(), 0, 60, |n| n * 7919 % 17 * MS / 10);
        assert!(kept[1000..].iter().all(|kept| *kept == REST));
    }

    #[test]
    fn a_late_packet_is_made_up_for_until_it_is_forgotten() {
        let mut arrivals = Arrivals::new();
        run(&mut arrivals, 0, 5, |_| 0);
        let kept = run(&mut arrivals, 5, 30, |n| {
            4 * MS * i64::from(n == 5 * SECOND / STEP + 9)
        });
        assert_eq!(kept[9], SPARE + 5 * MS);
        assert_eq!(kept[18 * 375], SPARE + 5 * MS);
        assert_eq!(kept[22 * 375], REST);
    }

    #[test]
    fn a_stall_and_the_rush_behind_it_count_for_nothing() {
        let mut arrivals = Arrivals::new();
        run(&mut arrivals, 0, 5, |_| 0);
        let first = 5 * SECOND / STEP + 100;
        let kept = run(&mut arrivals, 5, 5, |n| match n - first {
            n @ 0..75 => 200 * MS - n * STEP,
            _ => 0,
        });
        assert!(kept.iter().all(|kept| *kept == REST));
    }

    #[test]
    fn a_way_that_got_longer_is_taken_for_what_it_is() {
        let mut arrivals = Arrivals::new();
        run(&mut arrivals, 0, 5, |_| 0);
        let kept = run(&mut arrivals, 5, 5, |_| 60 * MS);
        assert_eq!(kept[0], REST);
        assert_eq!(kept[375], 60 * MS + REST);
    }

    #[test]
    fn packets_too_late_now_and_then_are_not_a_longer_way() {
        let mut arrivals = Arrivals::new();
        let kept = run(&mut arrivals, 0, 60, |n| match n % 50 {
            0 => 45 * MS,
            1..20 => 15 * MS,
            _ => 0,
        });
        assert!(kept[1..].iter().all(|kept| *kept <= MOST));
    }

    #[test]
    fn it_keeps_no_more_than_the_limit() {
        let mut arrivals = Arrivals::new();
        let kept = run(&mut arrivals, 0, 60, |n| n * 7919 % 20 * MS);
        assert!(kept.iter().all(|kept| *kept <= MOST));
        assert_eq!(arrivals.reserve(), MOST);
    }

    #[test]
    fn a_clock_of_another_speed_is_followed() {
        for ppm in [-300, 300] {
            let mut arrivals = Arrivals::new();
            for n in 0..100_000 {
                let place = n * STEP;
                let now = place + place / 1_000_000 * ppm;
                let kept = arrivals.take(now, place) - (now - place);
                assert!(
                    (0..=4 * MS).contains(&kept),
                    "{ppm} ppm, packet {n}: {kept}"
                );
            }
        }
    }

    #[test]
    fn places_and_times_from_anywhere_are_borne() {
        let mut arrivals = Arrivals::new();
        for place in [0, 1 << 60, -(1 << 60), 7] {
            for now in [0, 1 << 60, 5, 1 << 61] {
                arrivals.take(now, place);
                assert!(arrivals.reserve() <= MOST);
            }
        }
    }
}
