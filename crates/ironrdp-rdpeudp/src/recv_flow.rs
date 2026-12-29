//! Receive window an endpoint advertises in the MS-RDPEUDP framing.
//!
//! [MS-RDPEUDP] 3.1.1.7: "The receiver advertises the number of datagrams it can accommodate at any given time."
//! Every datagram carries the value, so it can follow the path instead of being fixed by the handshake.
//!
//! No fixed value suits every path.
//! A small window leaves a long path mostly idle.
//! A large one lets a sender that only slows down on loss overfill the queue of a slower link, which delays everything
//! the user types and ends in a burst of losses that can cost more time than the window saved.
//!
//! So the window grows in small steps, and only while all of it arrives within the shortest round trip seen: then
//! nothing is queueing, and the window is what holds the sender back.
//! Once less than that arrives, the path is full or the sender has nothing more to send, and the window settles just
//! above what arrives.
//!
//! [MS-RDPEUDP] 3.1.1.7: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeudp/a102f4ab-e411-4f9a-93d7-6d07b3b98e1b

use core::time::Duration;

use tracing::trace;

use crate::time::MonotonicInstant;

/// Largest window ever advertised, about 5 MB at the usual MTU.
const MAX_WINDOW: u16 = 4096;

/// The window grows no further than this many datagrams per [`FULL_SPEED_ROUND_TRIP`] of round-trip time, about
/// 125 Mbit/s.
/// With a configured window of this size, a path with a shorter round trip always keeps it.
const FULL_SPEED_WINDOW: u128 = 512;
const FULL_SPEED_ROUND_TRIP: Duration = Duration::from_millis(40);

/// Smallest window advertised because the application is behind.
///
/// Never zero: nothing would then arrive to be acknowledged, and the datagram announcing room again can be lost.
/// These few datagrams fit in the socket's own buffer while the caller has stopped reading it.
const MIN_BUSY_WINDOW: u16 = 64;

#[derive(Debug)]
pub(crate) struct ReceiveFlow {
    /// The window from the handshake, which is also the smallest the path is given.
    configured: u16,
    /// What the path is given while the application keeps up.
    window: u16,
    /// Largest `window` so far.
    largest_window: u16,
    /// Datagrams the application can still take.
    room: u16,
    /// Start of the round trip being counted.
    round_started_at: Option<MonotonicInstant>,
    /// Datagrams that arrived since `round_started_at`.
    arrived: u16,
    /// The window in the round before this one, which is what the sender of this round's datagrams knew.
    offered: u16,
    /// Whether a datagram was missing at any point in this round.
    has_gaps: bool,
}

impl ReceiveFlow {
    pub(crate) fn new(log_window_size: u8) -> Self {
        let configured = 1 << u16::from(log_window_size);
        Self {
            configured,
            window: configured,
            largest_window: configured,
            room: u16::MAX,
            round_started_at: None,
            arrived: 0,
            offered: configured,
            has_gaps: false,
        }
    }

    /// Count a new data datagram.
    ///
    /// `has_gaps` is whether an earlier one is still missing after it.
    pub(crate) fn on_datagram(&mut self, now: MonotonicInstant, min_rtt: Option<Duration>, has_gaps: bool) {
        let Some(min_rtt) = min_rtt else {
            return;
        };

        match self.round_started_at {
            Some(started_at) if now.duration_since(started_at) < min_rtt => {}
            started_at => {
                if started_at.is_some() {
                    self.finish_round();
                }
                // A round starts with a datagram, so time without traffic does not count against the window.
                self.round_started_at = Some(now);
                self.arrived = 0;
                self.has_gaps = false;
            }
        }
        self.arrived = self.arrived.saturating_add(1);
        self.has_gaps |= has_gaps;

        let limit = min_rtt.as_millis() * FULL_SPEED_WINDOW / FULL_SPEED_ROUND_TRIP.as_millis();
        let limit = u16::try_from(limit).unwrap_or(MAX_WINDOW).min(MAX_WINDOW);
        self.window = self.window.min(limit).max(self.configured);
        self.largest_window = self.largest_window.max(self.window);
    }

    fn finish_round(&mut self) {
        let window = u32::from(self.window);
        let arrived = u32::from(self.arrived);

        // Come down slowly: a round may be short of data only because the sender had none.
        let lowered = window - window / 8;
        let next = if self.has_gaps {
            // The sender cannot move past a missing datagram, and resending it takes a round trip.
            // The window has to cover that one as well for data to keep arriving meanwhile.
            lowered.max(arrived * 2)
        } else if u32::from(self.offered) * 15 / 16 <= arrived {
            // Practically all that was allowed arrived in time.
            // The step is small because a sender takes the whole of it at once, and the queue ahead may be short.
            window.max(arrived * 5 / 4)
        } else {
            lowered.max(arrived * 9 / 8)
        };

        self.offered = self.window;
        self.window = u16::try_from(next).unwrap_or(u16::MAX);
        if self.window != self.offered {
            trace!(
                from = self.offered,
                to = self.window,
                arrived,
                has_gaps = self.has_gaps,
                "Receive window follows the path"
            );
        }
    }

    /// Set how many more datagrams the application can take.
    pub(crate) fn set_room(&mut self, datagrams: u16) {
        self.room = datagrams;
    }

    /// What the path is given while the application keeps up.
    pub(crate) fn window(&self) -> u16 {
        self.window
    }

    /// Largest [`Self::window`] so far.
    pub(crate) fn largest_window(&self) -> u16 {
        self.largest_window
    }

    /// The `uReceiveWindowSize` to send now.
    pub(crate) fn advertised(&self) -> u16 {
        self.window.min(self.room.max(MIN_BUSY_WINDOW))
    }
}

#[cfg(test)]
mod tests {
    use alloc::collections::VecDeque;

    use super::*;

    // oracle: [MS-RDPEUDP] 3.1.1.7 lets a sender have at most the advertised number of datagrams outstanding.
    /// Run a sender that always fills the window over a path that carries `per_ms` datagrams each millisecond.
    /// Returns the window after `ms` milliseconds.
    fn saturate(flow: &mut ReceiveFlow, start_ms: u64, ms: u64, rtt_ms: u64, per_ms: u64) -> u16 {
        let min_rtt = Some(Duration::from_millis(rtt_ms));
        let mut outstanding = 0;
        let mut allowed = u64::from(flow.advertised());
        let mut acknowledgments = VecDeque::new();
        for now in start_ms..start_ms + ms {
            // An acknowledgment takes one round trip to turn into new arrivals.
            while let Some(&(sent_at, window, acknowledged)) = acknowledgments.front()
                && sent_at + rtt_ms <= now
            {
                acknowledgments.pop_front();
                outstanding -= acknowledged;
                allowed = window;
            }
            let arriving = per_ms.min(allowed.saturating_sub(outstanding));
            for _ in 0..arriving {
                flow.on_datagram(MonotonicInstant::from_millis(now), min_rtt, false);
            }
            outstanding += arriving;
            acknowledgments.push_back((now, u64::from(flow.advertised()), arriving));
        }
        flow.advertised()
    }

    #[test]
    fn a_short_path_keeps_the_configured_window() {
        for rtt_ms in [0, 1, 5, 20, 40] {
            let mut flow = ReceiveFlow::new(9);
            assert_eq!(saturate(&mut flow, 0, 2_000, rtt_ms, 100), 512, "{rtt_ms} ms");
            assert_eq!(flow.largest_window(), 512, "{rtt_ms} ms");
        }
    }

    #[test]
    fn a_long_path_grows_to_carry_what_a_short_one_does() {
        for (rtt_ms, expected) in [(100, 1280), (180, 2304), (300, 3840), (600, 4096)] {
            let mut flow = ReceiveFlow::new(9);
            assert_eq!(
                saturate(&mut flow, 0, 30 * rtt_ms, rtt_ms, 100),
                expected,
                "{rtt_ms} ms"
            );
        }
    }

    #[test]
    fn a_link_the_configured_window_fills_gets_no_more() {
        // 2 datagrams per ms is about 20 Mbit/s; 180 ms of it is 360 datagrams.
        let mut flow = ReceiveFlow::new(9);
        saturate(&mut flow, 0, 10_000, 180, 2);
        assert_eq!(flow.largest_window(), 512);
    }

    #[test]
    fn the_window_settles_just_above_what_a_link_carries() {
        let mut flow = ReceiveFlow::new(9);
        let carried = 180 * 5;
        let settled = saturate(&mut flow, 0, 20_000, 180, 5);
        assert!((carried..carried * 5 / 4).contains(&settled), "{flow:?}");
        assert!(flow.largest_window() <= carried * 3 / 2, "{flow:?}");
    }

    #[test]
    fn a_link_that_slows_down_loses_its_large_window() {
        let mut flow = ReceiveFlow::new(9);
        assert_eq!(saturate(&mut flow, 0, 6_000, 180, 20), 2304);
        assert_eq!(saturate(&mut flow, 6_000, 10_000, 180, 2), 512, "{flow:?}");
    }

    #[test]
    fn a_quiet_minute_does_not_cost_the_window() {
        let mut flow = ReceiveFlow::new(9);
        assert_eq!(saturate(&mut flow, 0, 6_000, 180, 20), 2304);
        flow.on_datagram(
            MonotonicInstant::from_millis(66_000),
            Some(Duration::from_millis(180)),
            false,
        );
        assert!(1152 < flow.advertised(), "{flow:?}");
    }

    #[test]
    fn a_lossy_path_keeps_room_for_resending() {
        // Half of the window arrives in each round trip, because the sender waits for a missing datagram in the other.
        let mut flow = ReceiveFlow::new(9);
        assert_eq!(saturate(&mut flow, 0, 6_000, 180, 20), 2304);
        for round in 0..50 {
            for _ in 0..1152 {
                flow.on_datagram(
                    MonotonicInstant::from_millis(7_000 + round * 180),
                    Some(Duration::from_millis(180)),
                    true,
                );
            }
        }
        assert_eq!(flow.advertised(), 2304);
    }

    #[test]
    fn an_application_that_falls_behind_never_closes_the_window() {
        let mut flow = ReceiveFlow::new(9);
        flow.set_room(300);
        assert_eq!(flow.advertised(), 300);
        flow.set_room(0);
        assert!(0 < flow.advertised());
        flow.set_room(u16::MAX);
        assert_eq!(flow.advertised(), 512);
    }

    #[test]
    fn a_window_configured_below_the_busy_minimum_is_not_exceeded() {
        let mut flow = ReceiveFlow::new(3);
        flow.set_room(0);
        assert_eq!(flow.advertised(), 8);
    }

    #[test]
    fn nothing_grows_before_a_round_trip_was_measured() {
        let mut flow = ReceiveFlow::new(9);
        for now in 0..2_000 {
            flow.on_datagram(MonotonicInstant::from_millis(now), None, false);
        }
        assert_eq!(flow.advertised(), 512);
    }
}
