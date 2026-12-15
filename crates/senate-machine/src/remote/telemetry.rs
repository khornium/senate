//! The link's own measurements, for the `senate::link` log target and
//! [`super::AppSession::metrics`].
//!
//! Nothing here goes on the wire: a round trip is measured from the calls
//! a session already makes (and the TCP connect of a dial), so a machine
//! of any version is measured the same.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// The `tracing` target of every link event: `dial`, `rpc`,
/// `sessions_fanout`, `stream_open`, budget refusals and downgrades.
pub(crate) const TARGET: &str = "senate::link";
/// A call or dial slower than this is logged as a warning.
pub(crate) const SLOW: Duration = Duration::from_millis(500);
/// A call that waited longer than this for its turn on a session is
/// logged as a warning.
pub(crate) const SLOW_TURN: Duration = Duration::from_millis(100);
/// A node's listing that took longer than this to build is logged as a
/// warning.
pub(crate) const SLOW_FANOUT: Duration = Duration::from_millis(150);

/// What [`super::AppSession::metrics`] says of a machine's link now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkMetricsSnapshot {
    /// Where the machine is reached: its paired address, or the one it was
    /// last reached at.
    pub addr: SocketAddr,
    /// A session connection is open now.
    pub connected: bool,
    /// `v9` (packed session), `v6` (session), `v5` (single calls, a
    /// machine from before sessions) or `idle` (no connection now).
    pub mode: &'static str,
    /// The smoothed round trip (TCP connects and completed calls), in
    /// milliseconds; `None` before the first.
    pub rtt_ewma_ms: Option<u32>,
    /// How long the last dial took, TCP and TLS, in milliseconds.
    pub last_dial_ms: Option<u32>,
    /// Calls on the session now.
    pub in_flight: usize,
    /// Connections dropped as dead and made again.
    pub reconnects: u64,
    /// Calls slower than half a second, or that waited for their turn.
    pub slow_calls: u64,
}

/// A machine's link counters, shared by a client's clones.
#[derive(Debug)]
pub(crate) struct LinkStats {
    /// Smoothed round trip in microseconds; `u64::MAX` before the first.
    rtt_us: AtomicU64,
    /// The last dial in milliseconds; `u64::MAX` before the first.
    last_dial_ms: AtomicU64,
    reconnects: AtomicU64,
    slow_calls: AtomicU64,
}

impl Default for LinkStats {
    fn default() -> Self {
        Self {
            rtt_us: AtomicU64::new(u64::MAX),
            last_dial_ms: AtomicU64::new(u64::MAX),
            reconnects: AtomicU64::new(0),
            slow_calls: AtomicU64::new(0),
        }
    }
}

impl LinkStats {
    /// Fold a round trip into the average, as TCP smooths its own (an
    /// eighth of the new sample).
    pub(crate) fn rtt_sample(&self, sample: Duration) {
        let sample = u64::try_from(sample.as_micros()).unwrap_or(u64::MAX - 1);
        let mut old = self.rtt_us.load(Ordering::Acquire);
        loop {
            let new = if old == u64::MAX {
                sample
            } else {
                old - old / 8 + sample / 8
            };
            match self
                .rtt_us
                .compare_exchange_weak(old, new, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return,
                Err(now) => old = now,
            }
        }
    }

    pub(crate) fn dialed(&self, took: Duration) {
        self.last_dial_ms.store(ms(took), Ordering::Release);
    }

    pub(crate) fn reconnected(&self) {
        self.reconnects.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn slow_call(&self) {
        self.slow_calls.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn rtt_ms(&self) -> Option<u32> {
        let us = self.rtt_us.load(Ordering::Acquire);
        (us != u64::MAX).then(|| u32::try_from(us.div_ceil(1000)).unwrap_or(u32::MAX))
    }

    pub(crate) fn last_dial_ms(&self) -> Option<u32> {
        let at = self.last_dial_ms.load(Ordering::Acquire);
        (at != u64::MAX).then(|| u32::try_from(at).unwrap_or(u32::MAX))
    }

    pub(crate) fn reconnects(&self) -> u64 {
        self.reconnects.load(Ordering::Acquire)
    }

    pub(crate) fn slow_calls(&self) -> u64 {
        self.slow_calls.load(Ordering::Acquire)
    }
}

/// `took` in whole milliseconds.
pub(crate) fn ms(took: Duration) -> u64 {
    u64::try_from(took.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_round_trip_is_smoothed_and_absent_before_the_first() {
        let stats = LinkStats::default();
        assert_eq!(stats.rtt_ms(), None);
        assert_eq!(stats.last_dial_ms(), None);
        stats.rtt_sample(Duration::from_millis(80));
        assert_eq!(stats.rtt_ms(), Some(80));
        stats.rtt_sample(Duration::from_millis(160));
        // 80 + (160 - 80) / 8
        assert_eq!(stats.rtt_ms(), Some(90));
        stats.dialed(Duration::from_millis(42));
        assert_eq!(stats.last_dial_ms(), Some(42));
    }
}
