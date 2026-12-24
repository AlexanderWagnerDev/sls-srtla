// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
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

use parking_lot::Mutex;
use srt::RejectReason;
use srt::listener::{Decision, HandshakeInfo, Listener};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long an accepted handshake may wait for `accept`. A connection that
/// libsrt finished is accepted within milliseconds; this only bounds the
/// entries of handshakes that libsrt refused after the hook.
pub const PENDING_TTL: Duration = Duration::from_secs(30);

/// The most entries kept at once. Beyond it the oldest entry is dropped; its
/// connection, if it still completes, is then closed at `accept`.
pub const PENDING_MAX: usize = 4096;

/// Hook results by the socket id of their handshake.
#[derive(Debug)]
pub struct Pending<T> {
    entries: Mutex<HashMap<i32, (Instant, T)>>,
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
        self.insert_at(socket, value, Instant::now());
    }

    fn insert_at(&self, socket: i32, value: T, now: Instant) {
        let mut entries = self.entries.lock();
        entries.retain(|_, (at, _)| now.saturating_duration_since(*at) < PENDING_TTL);
        while entries.len() >= PENDING_MAX {
            let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(id, _)| *id)
            else {
                break;
            };
            entries.remove(&oldest);
        }
        entries.insert(socket, (now, value));
    }

    /// Take the result recorded for the accepted `socket`, if any.
    pub fn take(&self, socket: i32) -> Option<T> {
        self.entries.lock().remove(&socket).map(|(_, value)| value)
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
}

/// Install `authenticate` as the listener's hook and return where its results
/// wait for `accept`.
///
/// # Errors
/// Fails when libsrt refuses the listen callback.
pub fn install_hook<T, F>(
    listener: &mut Listener,
    authenticate: F,
) -> Result<Arc<Pending<T>>, srt::SrtError>
where
    T: Admitted + Send + 'static,
    F: Fn(&HandshakeInfo) -> Result<T, RejectReason> + Send + Sync + 'static,
{
    let pending = Arc::new(Pending::default());
    let hook_pending = Arc::clone(&pending);
    listener.set_hook(Arc::new(move |info: &HandshakeInfo| {
        match authenticate(info) {
            Ok(accepted) => {
                let decision = match (accepted.passphrase(), accepted.latency_ms()) {
                    (Some(passphrase), _) => Decision::AcceptWithPassphrase(passphrase.to_owned()),
                    (None, Some(latency_ms)) => Decision::AcceptWithLatency(latency_ms),
                    (None, None) => Decision::Accept,
                };
                hook_pending.insert(info.socket, accepted);
                decision
            }
            Err(reason) => Decision::Reject(reason),
        }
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
        pending.insert_at(1, (), start);
        pending.insert_at(2, (), start + PENDING_TTL + Duration::from_millis(1));
        assert_eq!(pending.take(1), None);
        assert_eq!(pending.take(2), Some(()));
    }

    #[test]
    fn the_oldest_entry_goes_when_the_cap_is_reached() {
        let pending = Pending::default();
        let start = Instant::now();
        for i in 0..PENDING_MAX {
            pending.insert_at(i as i32, (), start + Duration::from_micros(i as u64));
        }
        pending.insert_at(-1, (), start + Duration::from_secs(1));
        assert_eq!(pending.len(), PENDING_MAX);
        assert_eq!(pending.take(0), None, "the oldest entry was dropped");
        assert_eq!(pending.take(-1), Some(()));
    }
}
