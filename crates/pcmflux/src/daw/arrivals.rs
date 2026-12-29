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
pub(crate) const NANOS_PER_SECOND: i64 = 1_000_000_000;
/// What the latest packet leaves in hand at the least, for the threads at both ends.
pub(crate) const MIN_RESERVE_NS: i64 = NANOS_PER_SECOND / 2000;
/// How late a packet may be and still be made up for.
const MAX_LATENESS_NS: i64 = NANOS_PER_SECOND / 50;
/// The most that is kept in hand, whatever the network does, unless the client asks for more.
pub(crate) const MAX_RESERVE_NS: i64 = MAX_LATENESS_NS + NANOS_PER_SECOND / 1000;
/// The seconds among whose packets the earliest is looked for.
const EARLIEST_WINDOW_SECONDS: usize = 2;
/// The seconds for which a late packet is remembered.
const LATENESS_WINDOW_SECONDS: usize = 20;
/// How long packets may come too late before that is taken for how long the way is now.
const TRANSIT_CHANGE_NS: i64 = NANOS_PER_SECOND / 2;

/// What is known of the way the packets take. Times are in nanoseconds since one moment, and a
/// packet's is that of its arrival less the place its sound has in the stream.
pub(crate) struct Arrivals {
    /// The second the latest packet came in.
    second: i64,
    /// The earliest packet of each of the last seconds.
    earliest: [Option<i64>; EARLIEST_WINDOW_SECONDS],
    /// How late the latest packet of each of the last seconds was.
    late: [i64; LATENESS_WINDOW_SECONDS],
    /// Whether the way has stalled, and what was held up is still coming in.
    stalled: bool,
    /// Since when every packet has come too late to be made up for.
    too_late_since: Option<i64>,
}

impl Arrivals {
    pub fn new() -> Self {
        Arrivals {
            second: 0,
            earliest: [None; EARLIEST_WINDOW_SECONDS],
            late: [0; LATENESS_WINDOW_SECONDS],
            stalled: false,
            too_late_since: None,
        }
    }

    /// Another capture begins, whose places count from elsewhere. The network is the one it was.
    pub fn restart(&mut self) {
        self.earliest = [None; EARLIEST_WINDOW_SECONDS];
        self.stalled = false;
        self.too_late_since = None;
    }

    /// Take in a packet that arrived `now` with sound whose place in the stream is `place`, and
    /// say when the sound at the place 0 may be played for all of it to be there in time.
    /// No less than `minimum` is kept in hand, which also is what keeps a little lateness, as a
    /// machine with other work has now and then, from changing the sound or the delay.
    pub fn take(&mut self, now: i64, place: i64, minimum: i64) -> i64 {
        self.forget_old(now / NANOS_PER_SECOND);
        let transit = now - place;
        let mut floor = self.floor().map_or(transit, |floor| floor.min(transit));
        let mut late = transit - floor;
        if late > MAX_LATENESS_NS {
            self.stalled = true;
            if now - *self.too_late_since.get_or_insert(now) > TRANSIT_CHANGE_NS {
                self.restart();
                (floor, late) = (transit, 0);
            }
        } else {
            self.too_late_since = None;
        }
        let slot = &mut self.earliest[self.second as usize % EARLIEST_WINDOW_SECONDS];
        *slot = Some(slot.map_or(transit, |earliest| earliest.min(transit)));
        if !self.stalled {
            let slot = &mut self.late[self.second as usize % LATENESS_WINDOW_SECONDS];
            *slot = late.max(*slot);
        } else if late <= self.worst_lateness().max(minimum / 2).max(MIN_RESERVE_NS) {
            self.stalled = false;
        }
        floor + self.reserve().max(minimum)
    }

    /// What is kept in hand: what the packet that came latest needed, and a quarter more.
    fn reserve(&self) -> i64 {
        (self.worst_lateness() * 5 / 4 + MIN_RESERVE_NS).min(MAX_RESERVE_NS)
    }

    fn worst_lateness(&self) -> i64 {
        self.late.iter().copied().fold(0, i64::max)
    }

    fn floor(&self) -> Option<i64> {
        self.earliest.iter().copied().flatten().min()
    }

    /// Forget what is too long ago as another second begins.
    fn forget_old(&mut self, second: i64) {
        let passed = second
            .saturating_sub(self.second)
            .clamp(0, LATENESS_WINDOW_SECONDS as i64);
        for n in 0..passed {
            let slot = (second - n) as usize;
            self.earliest[slot % EARLIEST_WINDOW_SECONDS] = None;
            self.late[slot % LATENESS_WINDOW_SECONDS] = 0;
        }
        self.second = self.second.max(second);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MILLISECOND: i64 = NANOS_PER_SECOND / 1000;
    /// The time from one packet to the next.
    const PACKET_INTERVAL: i64 = 8 * MILLISECOND / 3;

    /// Take packets for so many `seconds` from `from` on, each as late as `late` says, and return
    /// what is kept in hand after each.
    fn run(
        arrivals: &mut Arrivals,
        from: i64,
        seconds: i64,
        late: impl Fn(i64) -> i64,
    ) -> Vec<i64> {
        (from * NANOS_PER_SECOND / PACKET_INTERVAL
            ..(from + seconds) * NANOS_PER_SECOND / PACKET_INTERVAL)
            .map(|n| {
                arrivals.take(
                    n * PACKET_INTERVAL + 5 * MILLISECOND + late(n),
                    n * PACKET_INTERVAL,
                    0,
                ) - 5 * MILLISECOND
            })
            .collect()
    }

    #[test]
    fn packets_that_come_evenly_need_the_least() {
        let kept = run(&mut Arrivals::new(), 0, 60, |_| 0);
        assert!(kept.iter().all(|kept| *kept == MIN_RESERVE_NS));
    }

    #[test]
    fn a_minimum_covers_a_little_lateness() {
        let mut arrivals = Arrivals::new();
        for n in 0..10_000 {
            let late = n * 7919 % 17 * MILLISECOND / 10;
            let due = arrivals.take(
                n * PACKET_INTERVAL + late,
                n * PACKET_INTERVAL,
                5 * MILLISECOND / 2,
            );
            assert!(n < 100 || due == 5 * MILLISECOND / 2);
        }
    }

    #[test]
    fn a_late_packet_is_made_up_for_until_it_is_forgotten() {
        let mut arrivals = Arrivals::new();
        run(&mut arrivals, 0, 5, |_| 0);
        let kept = run(&mut arrivals, 5, 30, |n| {
            4 * MILLISECOND * i64::from(n == 5 * NANOS_PER_SECOND / PACKET_INTERVAL + 9)
        });
        assert_eq!(kept[9], MIN_RESERVE_NS + 5 * MILLISECOND);
        assert_eq!(kept[18 * 375], MIN_RESERVE_NS + 5 * MILLISECOND);
        assert_eq!(kept[22 * 375], MIN_RESERVE_NS);
    }

    #[test]
    fn a_minimum_is_kept_and_more_where_that_is_not_enough() {
        let mut arrivals = Arrivals::new();
        let mut late = |minimum, late| {
            arrivals.take(5 * MILLISECOND + late, 0, minimum * MILLISECOND) - 5 * MILLISECOND
        };
        assert_eq!(late(0, 0), MIN_RESERVE_NS);
        assert_eq!(late(20, 0), 20 * MILLISECOND);
        assert_eq!(late(80, 8 * MILLISECOND), 80 * MILLISECOND);
        assert_eq!(late(5, 0), MIN_RESERVE_NS + 10 * MILLISECOND);
    }

    #[test]
    fn a_stall_and_the_rush_behind_it_count_for_nothing() {
        let mut arrivals = Arrivals::new();
        run(&mut arrivals, 0, 5, |_| 0);
        let first = 5 * NANOS_PER_SECOND / PACKET_INTERVAL + 100;
        let kept = run(&mut arrivals, 5, 5, |n| match n - first {
            n @ 0..75 => 200 * MILLISECOND - n * PACKET_INTERVAL,
            _ => 0,
        });
        assert!(kept.iter().all(|kept| *kept == MIN_RESERVE_NS));
    }

    #[test]
    fn the_end_of_a_rush_is_no_reason_to_keep_more_than_the_minimum() {
        for minimum in [
            2 * MILLISECOND,
            5 * MILLISECOND,
            10 * MILLISECOND,
            20 * MILLISECOND,
            80 * MILLISECOND,
        ] {
            let mut arrivals = Arrivals::new();
            for n in 0..2_000 {
                let late = (200 * MILLISECOND - (n - 500) * MILLISECOND)
                    .clamp(0, 200 * MILLISECOND)
                    * i64::from(n >= 500);
                let kept = arrivals.take(n * MILLISECOND + late, n * MILLISECOND, minimum);
                assert_eq!(kept, minimum, "packet {n}");
            }
        }
    }

    #[test]
    fn a_way_that_got_longer_is_taken_for_what_it_is() {
        let mut arrivals = Arrivals::new();
        run(&mut arrivals, 0, 5, |_| 0);
        let kept = run(&mut arrivals, 5, 5, |_| 60 * MILLISECOND);
        assert_eq!(kept[0], MIN_RESERVE_NS);
        assert_eq!(kept[375], 60 * MILLISECOND + MIN_RESERVE_NS);
    }

    #[test]
    fn packets_too_late_now_and_then_are_not_a_longer_way() {
        let mut arrivals = Arrivals::new();
        let kept = run(&mut arrivals, 0, 60, |n| match n % 50 {
            0 => 45 * MILLISECOND,
            1..20 => 15 * MILLISECOND,
            _ => 0,
        });
        assert!(kept[1..].iter().all(|kept| *kept <= MAX_RESERVE_NS));
    }

    #[test]
    fn it_keeps_no_more_than_the_limit() {
        let mut arrivals = Arrivals::new();
        let kept = run(&mut arrivals, 0, 60, |n| n * 7919 % 20 * MILLISECOND);
        assert!(kept.iter().all(|kept| *kept <= MAX_RESERVE_NS));
        assert_eq!(arrivals.reserve(), MAX_RESERVE_NS);
    }

    #[test]
    fn a_clock_of_another_speed_is_followed() {
        for ppm in [-300, 300] {
            let mut arrivals = Arrivals::new();
            for n in 0..100_000 {
                let place = n * PACKET_INTERVAL;
                let now = place + place / 1_000_000 * ppm;
                let kept = arrivals.take(now, place, 0) - (now - place);
                assert!(
                    (0..=4 * MILLISECOND).contains(&kept),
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
                arrivals.take(now, place, 0);
                assert!(arrivals.reserve() <= MAX_RESERVE_NS);
            }
        }
    }
}
