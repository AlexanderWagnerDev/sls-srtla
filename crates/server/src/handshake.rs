// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 AlexanderWagnerDev
//! What the listen hook decided, carried over to `accept`.
//!
//! libsrt runs the hook on its receive thread, before the connection exists, and
//! `srt_accept` returns the socket later on the accept thread. The hook's result
//! has to cross that gap, and it must reach the right socket.
//!
//! The order of hooks is not the order of accepts: libsrt can refuse a handshake
//! after the hook accepted it, for example when the key exchange fails on a wrong
//! passphrase. That handshake never reaches `accept`. A queue would then hand its
//! stream to the next connection. The hook is told the socket id of the new
//! connection, and `srt_accept` returns the same id, so results are kept by that
//! id instead.
//!
//! An entry whose handshake was refused is never taken. It expires after
//! [`PENDING_TTL`], and at most [`PENDING_MAX`] entries are kept.

use crate::registry::Registry;
use parking_lot::Mutex;
use srt::RejectReason;
use srt::listener::{Decision, HandshakeInfo, Listener};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long an accepted handshake may wait for `accept`. A connection that
/// libsrt finished is accepted within milliseconds; this only bounds the
/// entries of handshakes that libsrt refused after the hook.
pub const PENDING_TTL: Duration = Duration::from_secs(30);

/// The most entries kept at once. Beyond it the oldest entry is dropped; its
/// connection, if it still completes, is then closed at `accept`.
pub const PENDING_MAX: usize = 4096;

/// The most entries one source address may keep waiting at once.
pub const PENDING_PER_SOURCE: usize = PENDING_MAX / 4;

/// Hook results by the socket id of their handshake.
#[derive(Debug)]
pub struct Pending<T> {
    entries: Mutex<HashMap<i32, (Instant, Option<IpAddr>, T)>>,
}

impl<T> Default for Pending<T> {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl<T> Pending<T> {
    /// Record the hook's result for the handshake on `socket`.
    pub fn insert(&self, socket: i32, value: T) {
        self.insert_at(socket, None, value, Instant::now());
    }

    /// Record a hook result and its source address, refusing a source that
    /// already holds its share of the table. The rejected value is returned.
    ///
    /// # Errors
    /// Returns the value back when the table or the source quota is full.
    pub fn insert_from(&self, socket: i32, source: Option<IpAddr>, value: T) -> Result<(), T> {
        self.insert_from_at(socket, source, value, Instant::now())
    }

    fn insert_from_at(
        &self,
        socket: i32,
        source: Option<IpAddr>,
        value: T,
        now: Instant,
    ) -> Result<(), T> {
        let mut entries = self.entries.lock();
        entries.retain(|_, (at, _, _)| now.saturating_duration_since(*at) < PENDING_TTL);
        if let Some(source) = source {
            let owned = entries
                .iter()
                .filter(|(_, (_, entry_source, _))| *entry_source == Some(source))
                .count();
            if owned >= PENDING_PER_SOURCE {
                return Err(value);
            }
        }
        while entries.len() >= PENDING_MAX {
            let Some(oldest) = entries
                .iter()
                .filter(|(_, (_, entry_source, _))| *entry_source == source)
                .min_by_key(|(_, (at, _, _))| *at)
                .map(|(id, _)| *id)
            else {
                // Never evict another source's pending result to make room.
                return Err(value);
            };
            entries.remove(&oldest);
        }
        entries.insert(socket, (now, source, value));
        Ok(())
    }

    fn insert_at(&self, socket: i32, source: Option<IpAddr>, value: T, now: Instant) {
        let _ = self.insert_from_at(socket, source, value, now);
    }

    /// Take the result recorded for the accepted `socket`, if any.
    pub fn take(&self, socket: i32) -> Option<T> {
        self.entries
            .lock()
            .remove(&socket)
            .map(|(_, _, value)| value)
    }

    /// Entries waiting for `accept`.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.lock().len()
    }

    /// Whether no entry is waiting.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// What a hook accepted, and how its connection is to be set up.
pub trait Admitted {
    /// The passphrase for this connection's key exchange, in place of the
    /// listener's; `None` keeps the listener's.
    fn passphrase(&self) -> Option<&str> {
        None
    }

    /// Latency in milliseconds to apply to this connection before its
    /// handshake completes; `None` keeps the listener's.
    fn latency_ms(&self) -> Option<u32> {
        None
    }

    /// Release resources claimed by a hook result that could not be queued.
    fn release_rejected_claim(&self) {}
}

/// Install `authenticate` as the listener's hook and return where its results
/// wait for `accept`.
///
/// # Errors
/// Fails when libsrt refuses the listen callback.
pub fn install_hook<T, F>(
    listener: &mut Listener,
    registry: Arc<Registry>,
    authenticate: F,
) -> Result<Arc<Pending<T>>, srt::SrtError>
where
    T: Admitted + Send + 'static,
    F: Fn(&HandshakeInfo) -> Result<T, RejectReason> + Send + Sync + 'static,
{
    let pending = Arc::new(Pending::default());
    let hook_pending = Arc::clone(&pending);
    listener.set_hook(Arc::new(move |info: &HandshakeInfo| {
        let source = info.peer.map(|a| a.ip());
        let decision = match authenticate(info) {
            Ok(accepted) => {
                let decision = match (accepted.passphrase(), accepted.latency_ms()) {
                    (Some(passphrase), _) => Decision::AcceptWithPassphrase(passphrase.to_owned()),
                    (None, Some(latency_ms)) => Decision::AcceptWithLatency(latency_ms),
                    (None, None) => Decision::Accept,
                };
                match hook_pending.insert_from(info.socket, source, accepted) {
                    Ok(()) => decision,
                    Err(accepted) => {
                        accepted.release_rejected_claim();
                        Decision::Reject(RejectReason::TooManyRequests)
                    }
                }
            }
            Err(reason) => Decision::Reject(reason),
        };
        if let Decision::Reject(reason) = &decision {
            // The record of the decision; libsrt's own echo of it is lowered to
            // debug by the log bridge. The stream id carries a key, so it stays
            // out of the log.
            tracing::debug!(
                peer = ?source.map(|ip| registry.shown_ip(ip)),
                status = reason.status(),
                "handshake rejected"
            );
        }
        decision
    }))?;
    Ok(pending)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_is_taken_by_its_socket_not_by_its_order() {
        let pending = Pending::default();
        pending.insert(10, "refused after the hook");
        pending.insert(11, "accepted");
        assert_eq!(pending.take(11), Some("accepted"));
        assert_eq!(pending.take(11), None, "a result is taken once");
        assert_eq!(pending.len(), 1);
    }

    #[test]
    fn an_entry_that_was_never_accepted_expires() {
        let pending = Pending::default();
        let start = Instant::now();
        pending.insert_at(1, None, (), start);
        pending.insert_at(2, None, (), start + PENDING_TTL + Duration::from_millis(1));
        assert_eq!(pending.take(1), None);
        assert_eq!(pending.take(2), Some(()));
    }

    #[test]
    fn the_oldest_entry_goes_when_the_cap_is_reached() {
        let pending = Pending::default();
        let start = Instant::now();
        for i in 0..PENDING_MAX {
            pending.insert_at(i as i32, None, (), start + Duration::from_micros(i as u64));
        }
        pending.insert_at(-1, None, (), start + Duration::from_secs(1));
        assert_eq!(pending.len(), PENDING_MAX);
        assert_eq!(pending.take(0), None, "the oldest entry was dropped");
        assert_eq!(pending.take(-1), Some(()));
    }

    #[test]
    fn one_source_cannot_evict_another_sources_pending_result() {
        let pending = Pending::default();
        let start = Instant::now();
        let victim: IpAddr = "198.51.100.7".parse().unwrap();
        let attacker: IpAddr = "203.0.113.9".parse().unwrap();
        assert!(
            pending
                .insert_from_at(1, Some(victim), "victim", start)
                .is_ok()
        );
        for i in 0..PENDING_PER_SOURCE {
            assert!(
                pending
                    .insert_from_at(
                        2 + i as i32,
                        Some(attacker),
                        "attacker",
                        start + Duration::from_micros(i as u64)
                    )
                    .is_ok()
            );
        }
        assert!(
            pending
                .insert_from_at(
                    -1,
                    Some(attacker),
                    "overflow",
                    start + Duration::from_secs(1)
                )
                .is_err(),
            "a source at its quota is refused instead of evicting an older result"
        );
        assert_eq!(pending.take(1), Some("victim"));
        assert_eq!(pending.len(), PENDING_PER_SOURCE);
    }

    #[test]
    fn a_rejected_result_is_returned_so_the_hook_can_release_its_claim() {
        let pending = Pending::default();
        let source: IpAddr = "203.0.113.9".parse().unwrap();
        for i in 0..PENDING_PER_SOURCE {
            assert!(pending.insert_from(i as i32, Some(source), i).is_ok());
        }
        assert_eq!(
            pending.insert_from(-1, Some(source), 99),
            Err(99),
            "a refused result comes back to the hook for cleanup"
        );
    }
}
