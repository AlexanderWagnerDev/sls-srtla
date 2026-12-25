// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! Listener with an early-authentication callback.
//!
//! libsrt calls the hook *before* the connection is accepted, on an internal
//! thread. The hook must be fast and must never unwind: a panic across the FFI
//! boundary is undefined behaviour, so the trampoline catches it and rejects.

use crate::addr::AddrStorage;
use crate::error::{RejectReason, SrtError};
use crate::socket::Socket;
use std::ffi::CStr;
use std::net::SocketAddr;
use std::os::raw::{c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

/// Information libsrt hands to the pre-accept hook.
#[derive(Debug, Clone)]
pub struct HandshakeInfo {
    /// The socket id libsrt gave the new connection. `srt_accept` returns the
    /// same id, which is how a hook result is matched to its connection.
    pub socket: srt_sys::SRTSOCKET,
    /// The address libsrt sees. For a SRTLA publisher this is the loopback
    /// socket of the group, not the uplink address; the glue maps it back.
    pub peer: Option<SocketAddr>,
    /// The raw `SRTO_STREAMID` as sent by the peer, already UTF-8-lossy.
    pub stream_id: String,
    /// SRT handshake version (4 or 5).
    pub hs_version: i32,
}

impl HandshakeInfo {
    /// The stream id without the SRT access-control prefix, if present.
    ///
    /// SRT sends access control as `#!::r=<resource>,m=publish,h=...`. Everything
    /// after `#!::` is a comma-separated key/value list; the visible stream id
    /// is the value of `r=` (or the whole id when no prefix exists).
    #[must_use]
    pub fn resource(&self) -> &str {
        stream_id_resource(&self.stream_id)
    }

    /// The `m=` mode from the access-control prefix, if any.
    #[must_use]
    pub fn mode(&self) -> Option<&str> {
        stream_id_param(&self.stream_id, "m")
    }
}

/// Extract `r=` from a `#!::` prefixed stream id, or the whole id.
#[must_use]
pub fn stream_id_resource(stream_id: &str) -> &str {
    match stream_id.strip_prefix("#!::") {
        None => stream_id,
        Some(rest) => stream_id_param_from(rest, "r").unwrap_or(stream_id),
    }
}

fn stream_id_param<'a>(stream_id: &'a str, key: &str) -> Option<&'a str> {
    let rest = stream_id.strip_prefix("#!::")?;
    stream_id_param_from(rest, key)
}

fn stream_id_param_from<'a>(list: &'a str, key: &str) -> Option<&'a str> {
    list.split(',').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k.trim() == key).then(|| v.trim())
    })
}

/// The decision a hook returns.
#[derive(Clone)]
pub enum Decision {
    Accept,
    /// Accept, and use this passphrase for this connection's key exchange in
    /// place of the listener's. libsrt runs the key exchange after the hook,
    /// on the new socket, so a passphrase set here applies to it alone.
    AcceptWithPassphrase(String),
    /// Accept, and set this latency in milliseconds on the connection before
    /// the handshake completes. Changing it after accept is refused by libsrt,
    /// so the hook is the only place a per-player latency can be applied.
    AcceptWithLatency(u32),
    Reject(RejectReason),
}

impl std::fmt::Debug for Decision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Accept => f.write_str("Accept"),
            // The secret stays out of logs.
            Self::AcceptWithPassphrase(_) => f.write_str("AcceptWithPassphrase(..)"),
            Self::AcceptWithLatency(ms) => f.debug_tuple("AcceptWithLatency").field(ms).finish(),
            Self::Reject(reason) => f.debug_tuple("Reject").field(reason).finish(),
        }
    }
}

/// Boxed hook. `Fn` rather than `FnMut` so it can be called concurrently for
/// several handshakes on libsrt's threads.
pub type Hook = Arc<dyn Fn(&HandshakeInfo) -> Decision + Send + Sync + 'static>;

/// A bound, listening SRT socket.
pub struct Listener {
    socket: Socket,
    // The boxed hook must outlive every handshake libsrt may run. Keeping the
    // Arc here ties its lifetime to the listener, which is what the trampoline
    // relies on through the raw `hook_opaque` pointer.
    hook: Option<Arc<Hook>>,
}

impl std::fmt::Debug for Listener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Listener")
            .field("raw", &self.socket.as_raw())
            .field("addr", &self.socket.local_addr().ok())
            .finish()
    }
}

impl Listener {
    /// Create a socket configured for live transmission but not yet bound.
    ///
    /// Options must be set before `bind` (libsrt rejects most option changes on
    /// a bound socket), so callers get the socket first and bind afterwards with
    /// [`Listener::bind`].
    ///
    /// # Errors
    /// Fails when libsrt cannot initialise or reject the version.
    pub fn builder() -> Result<Self, SrtError> {
        crate::check_compatible()
            .inspect_err(|e| tracing::error!(error = %e, "libsrt compatibility check failed"))?;
        let socket = Socket::new()
            .inspect_err(|e| tracing::error!(error = %e, "srt_create_socket failed"))?;
        fn opt<T>(name: &'static str, result: Result<T, SrtError>) -> Result<T, SrtError> {
            result.inspect_err(
                |e| tracing::error!(option = name, error = %e, "SRT builder option failed"),
            )
        }
        opt(
            "SRTO_TRANSTYPE",
            socket.set_int(srt_sys::SRTO_TRANSTYPE, srt_sys::SRTT_LIVE),
        )?;
        opt("SRTO_RCVSYN", socket.set_bool(srt_sys::SRTO_RCVSYN, false))?;
        opt("SRTO_SNDSYN", socket.set_bool(srt_sys::SRTO_SNDSYN, false))?;
        Ok(Self { socket, hook: None })
    }

    /// Create, configure and bind a listener with default live options.
    ///
    /// Prefer [`Listener::builder`] when you need custom latency, passphrase or
    /// buffers: libsrt refuses many option changes after `bind`.
    ///
    /// # Errors
    /// Propagates bind/listen failures.
    pub fn bind(addr: &SocketAddr, backlog: i32) -> Result<Self, SrtError> {
        let this = Self::builder()?;
        this.bind_addr(addr, backlog)?;
        Ok(this)
    }

    /// Bind the (already configured) socket but do not call `listen` yet.
    ///
    /// The listen callback must be installed before `listen`, otherwise the first
    /// handshake can arrive before the hook exists.
    ///
    /// # Errors
    /// Propagates bind failures.
    pub fn bind_addr_deferred(&self, addr: &SocketAddr) -> Result<(), SrtError> {
        let storage = AddrStorage::new(addr);
        self.socket.bind(&storage)
    }

    /// Start listening after the hook has been installed.
    ///
    /// # Errors
    /// Propagates listen failures.
    pub fn listen(&self, backlog: i32) -> Result<(), SrtError> {
        self.socket.listen(backlog)
    }

    /// Bind the (already configured) socket and start listening.
    ///
    /// # Errors
    /// Propagates bind/listen failures.
    pub fn bind_addr(&self, addr: &SocketAddr, backlog: i32) -> Result<(), SrtError> {
        self.bind_addr_deferred(addr)
            .inspect_err(|e| tracing::error!(%addr, error = %e, "SRT bind failed"))?;
        self.socket
            .listen(backlog)
            .inspect_err(|e| tracing::error!(%addr, error = %e, "SRT listen failed"))
    }

    /// Build a listener from an existing socket (used by tests and by the
    /// internal SRTLA listener).
    ///
    /// # Errors
    /// Propagates listen failures.
    pub fn from_socket(socket: Socket, backlog: i32) -> Result<Self, SrtError> {
        socket.listen(backlog)?;
        Ok(Self { socket, hook: None })
    }

    /// Borrow the socket for option changes.
    #[must_use]
    pub fn socket(&self) -> &Socket {
        &self.socket
    }

    /// The bound address, with the real port when port 0 was requested.
    ///
    /// # Errors
    /// Fails when libsrt cannot report the local name.
    pub fn local_addr(&self) -> Result<SocketAddr, SrtError> {
        self.socket.local_addr()
    }

    /// Install the pre-accept hook.
    ///
    /// Replacing the hook is safe: libsrt holds the opaque pointer and calls it
    /// on its own threads; the old `Arc` is dropped only after the new one is in
    /// place, and both are kept alive by `self`.
    pub fn set_hook(&mut self, hook: Hook) -> Result<(), SrtError> {
        let boxed = Arc::new(hook);
        let opaque = Arc::as_ptr(&boxed) as *mut c_void;
        // SAFETY: trampoline has the exact `srt_listen_callback_fn` signature and
        // catches panics. `opaque` points at a `Hook` that `self.hook` keeps
        // alive for at least as long as the listener.
        let rc =
            unsafe { srt_sys::srt_listen_callback(self.socket.as_raw(), Some(trampoline), opaque) };
        if rc == -1 {
            return Err(SrtError::last());
        }
        self.hook = Some(boxed);
        Ok(())
    }

    /// Accept the next pending connection.
    ///
    /// # Errors
    /// `SRT_EASYNCRCV` when nothing is pending.
    pub fn accept(&self) -> Result<(Socket, Option<SocketAddr>), SrtError> {
        self.socket.accept()
    }
}

unsafe extern "C" fn trampoline(
    opaque: *mut c_void,
    ns: srt_sys::SRTSOCKET,
    hs_version: c_int,
    peeraddr: *const srt_sys::sockaddr,
    streamid: *const c_char,
) -> c_int {
    // Every early return is "reject": the default when we cannot decide is no.
    if opaque.is_null() || streamid.is_null() {
        return -1;
    }
    // SAFETY: opaque is a *const Hook kept alive by the Listener for as long as
    // libsrt can call this trampoline; the pointer comes from Arc::as_ptr.
    let hook = unsafe { &*(opaque as *const Hook) };

    let addr = if peeraddr.is_null() {
        None
    } else {
        // Copy through the generic sockaddr header; libsrt always passes the
        // real family and the buffer is at least 16 bytes.
        // SAFETY: peeraddr is non-null and points to a valid sockaddr whose
        // family decides the real size.
        let header = unsafe { &*peeraddr };
        let mut storage = AddrStorage::new(&SocketAddr::from(([0, 0, 0, 0], 0)));
        if !copy_sockaddr(header, &mut storage) {
            None
        } else {
            storage.to_socket_addr()
        }
    };
    // SAFETY: libsrt passes a NUL-terminated stream id.
    let stream_id = unsafe { CStr::from_ptr(streamid) }
        .to_string_lossy()
        .into_owned();

    let info = HandshakeInfo {
        socket: ns,
        peer: addr,
        stream_id,
        hs_version,
    };

    let outcome = catch_unwind(AssertUnwindSafe(|| hook(&info)));
    match outcome {
        Ok(Decision::Accept) => 0,
        Ok(Decision::AcceptWithPassphrase(passphrase)) => {
            if set_connection_passphrase(ns, &passphrase) {
                0
            } else {
                // A connection that should be encrypted with its own secret
                // must not fall back to the listener's: refuse it.
                tracing::error!("cannot set the connection passphrase; rejecting handshake");
                // SAFETY: as below, ns is the socket of an in-progress handshake.
                unsafe { srt_sys::srt_setrejectreason(ns, RejectReason::Unavailable.code()) };
                -1
            }
        }
        Ok(Decision::AcceptWithLatency(ms)) => {
            if set_connection_latency(ns, ms) {
                0
            } else {
                tracing::error!(
                    latency_ms = ms,
                    "cannot set the connection latency; rejecting handshake"
                );
                // SAFETY: as below, ns is the socket of an in-progress handshake.
                unsafe { srt_sys::srt_setrejectreason(ns, RejectReason::Unavailable.code()) };
                -1
            }
        }
        Ok(Decision::Reject(reason)) => {
            // libsrt's own echo of this is lowered to debug by the log bridge;
            // this is the record of the decision. The stream id carries a key,
            // so it stays out of the log.
            tracing::debug!(peer = ?info.peer, status = reason.status(), "handshake rejected");
            // SAFETY: ns is the socket of an in-progress handshake; setting the
            // reject reason here is what libsrt documents for this hook.
            unsafe { srt_sys::srt_setrejectreason(ns, reason.code()) };
            -1
        }
        Err(_) => {
            tracing::error!("listen callback panicked; rejecting handshake");
            -1
        }
    }
}

/// Set `SRTO_PASSPHRASE` on the socket `ns` of a handshake in progress.
fn set_connection_passphrase(ns: srt_sys::SRTSOCKET, passphrase: &str) -> bool {
    let Ok(len) = c_int::try_from(passphrase.len()) else {
        return false;
    };
    // SAFETY: ns is the new socket libsrt passed to the hook, still before its
    // key exchange; the pointer and length describe `passphrase`, which libsrt
    // copies before returning.
    let rc = unsafe {
        srt_sys::srt_setsockflag(
            ns,
            srt_sys::SRTO_PASSPHRASE,
            passphrase.as_ptr().cast(),
            len,
        )
    };
    if rc != 0 {
        return false;
    }
    // A caller without the passphrase must be refused even where the listener
    // allows unencrypted connections.
    let enforce: c_int = 1;
    // SAFETY: as above; the pointer and length describe `enforce`.
    let rc = unsafe {
        srt_sys::srt_setsockflag(
            ns,
            srt_sys::SRTO_ENFORCEDENCRYPTION,
            (&raw const enforce).cast(),
            c_int::try_from(std::mem::size_of::<c_int>()).unwrap_or(4),
        )
    };
    rc == 0
}

/// Set `SRTO_LATENCY` on the socket `ns` of a handshake in progress.
fn set_connection_latency(ns: srt_sys::SRTSOCKET, latency_ms: u32) -> bool {
    let Ok(value) = c_int::try_from(latency_ms) else {
        return false;
    };
    // SAFETY: ns is the new socket libsrt passed to the hook, before connection
    // establishment; the pointer and length describe the c_int option value.
    let rc = unsafe {
        srt_sys::srt_setsockflag(
            ns,
            srt_sys::SRTO_LATENCY,
            (&raw const value).cast(),
            c_int::try_from(std::mem::size_of::<c_int>()).unwrap_or(4),
        )
    };
    rc == 0
}

/// Copy a `sockaddr` from libsrt into `AddrStorage` without knowing its family.
fn copy_sockaddr(header: &srt_sys::sockaddr, out: &mut AddrStorage) -> bool {
    // SAFETY: header is the peer address libsrt passed to the hook.
    let Some(len) = (unsafe { crate::addr::sockaddr_len(header) }) else {
        return false;
    };
    // SAFETY: header points to at least `len` bytes for the family we matched,
    // and out is 28 bytes with align 16.
    unsafe {
        std::ptr::copy_nonoverlapping(
            (header as *const srt_sys::sockaddr).cast::<u8>(),
            out.as_mut_ptr().cast::<u8>(),
            len,
        );
    }
    out.set_len(len as u32);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_without_prefix_is_identity() {
        assert_eq!(
            stream_id_resource("publish/live/feed1"),
            "publish/live/feed1"
        );
    }

    #[test]
    fn resource_extracts_access_control() {
        let id = "#!::r=publish/live/feed1,m=publish,u=user1";
        assert_eq!(stream_id_resource(id), "publish/live/feed1");
    }

    #[test]
    fn mode_is_read_from_prefix() {
        let info = HandshakeInfo {
            socket: 0,
            peer: None,
            stream_id: "#!::r=abc,m=publish".into(),
            hs_version: 5,
        };
        assert_eq!(info.resource(), "abc");
        assert_eq!(info.mode(), Some("publish"));
    }

    #[test]
    fn mode_without_prefix_is_none() {
        let info = HandshakeInfo {
            socket: 0,
            peer: None,
            stream_id: "abc".into(),
            hs_version: 5,
        };
        assert_eq!(info.mode(), None);
    }

    #[test]
    fn access_control_without_r_keeps_full_id() {
        // No r= means we cannot recover the resource; keeping the whole string
        // makes the auth lookup fail closed instead of guessing.
        assert_eq!(stream_id_resource("#!::m=publish"), "#!::m=publish");
    }
}
