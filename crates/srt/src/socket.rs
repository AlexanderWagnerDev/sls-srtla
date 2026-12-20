// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! `Socket`: an owned SRT handle with typed option access.
//!
//! `Socket` is `Send` but not `Sync`: libsrt serialises per socket internally,
//! yet sharing one handle for concurrent recv and send from several threads is
//! an error at the API level (the media path owns one socket per direction).

use crate::addr::{AddrStorage, AddrStorage as Storage};
use crate::error::{RejectReason, SrtError};
use std::ffi::CString;
use std::os::raw::{c_int, c_void};
use std::time::Duration;

/// An open SRT socket. Closing happens in `Drop`, exactly once.
#[derive(Debug)]
pub struct Socket {
    raw: srt_sys::SRTSOCKET,
}

// SAFETY: libsrt allows a socket handle to be used from a different thread than
// the one that created it, which is how the media workers receive handles from
// the listener thread. Sharing two threads on one handle is not exposed: every
// method takes &self but the media path moves ownership to one worker.
unsafe impl Send for Socket {}

impl Socket {
    /// Create an unbound socket.
    ///
    /// # Errors
    /// Fails when libsrt cannot initialise or the system runs out of handles.
    pub fn new() -> Result<Self, SrtError> {
        crate::init()?;
        // SAFETY: no arguments, returns a handle or SRT_INVALID_SOCK.
        let raw = unsafe { srt_sys::srt_create_socket() };
        if raw == srt_sys::SRT_INVALID_SOCK {
            return Err(SrtError::last());
        }
        Ok(Self { raw })
    }

    /// Adopt a raw handle. Only for use inside this crate and by `accept`.
    #[must_use]
    pub(crate) fn from_raw(raw: srt_sys::SRTSOCKET) -> Self {
        Self { raw }
    }

    /// Raw handle, for `epoll` and for logging. Never close it yourself.
    #[must_use]
    pub fn as_raw(&self) -> i32 {
        self.raw
    }

    pub fn bind(&self, addr: &Storage) -> Result<(), SrtError> {
        // SAFETY: addr owns a valid sockaddr of the length it reports.
        let rc = unsafe { srt_sys::srt_bind(self.raw, addr.as_ptr(), addr.len()) };
        if rc == -1 {
            Err(SrtError::last())
        } else {
            Ok(())
        }
    }

    pub fn listen(&self, backlog: i32) -> Result<(), SrtError> {
        // SAFETY: self.raw is a valid listener socket.
        let rc = unsafe { srt_sys::srt_listen(self.raw, backlog) };
        if rc == -1 {
            Err(SrtError::last())
        } else {
            Ok(())
        }
    }

    /// Accept a pending connection. The listener must be in non-blocking mode
    /// or the call blocks in the calling thread.
    ///
    /// # Errors
    /// Returns `SRT_EASYNCRCV` when nothing is pending in non-blocking mode.
    pub fn accept(&self) -> Result<(Socket, Option<std::net::SocketAddr>), SrtError> {
        // The caller must initialise the length for srt_accept; a fresh storage
        // already holds the max supported length (28 bytes).
        let mut addr = AddrStorage::default();
        addr.set_len(std::mem::size_of::<libc::sockaddr_in6>() as u32);
        // SAFETY: addr is a live buffer of at least 28 bytes with align 16 and
        // its length field describes that buffer.
        let raw = unsafe { srt_sys::srt_accept(self.raw, addr.as_mut_ptr(), addr.as_mut_len()) };
        if raw == srt_sys::SRT_INVALID_SOCK {
            return Err(SrtError::last());
        }
        let peer = addr.to_socket_addr().filter(|a| a.port() != 0);
        Ok((Socket::from_raw(raw), peer))
    }

    /// Peer address as reported by libsrt.
    ///
    /// # Errors
    /// Fails for an unconnected socket.
    pub fn peer_addr(&self) -> Result<std::net::SocketAddr, SrtError> {
        let mut addr = AddrStorage::default();
        // libsrt writes the full sockaddr for the socket's family, so the buffer
        // must be advertised at its maximum size (sockaddr_in6), not as a v4 one.
        addr.set_len(std::mem::size_of::<libc::sockaddr_in6>() as u32);
        // SAFETY: addr is a live aligned buffer and the length describes it.
        let rc =
            unsafe { srt_sys::srt_getpeername(self.raw, addr.as_mut_ptr(), addr.as_mut_len()) };
        if rc == -1 {
            return Err(SrtError::last());
        }
        addr.to_socket_addr()
            .ok_or_else(|| SrtError::from_code(srt_sys::SRT_EINVPARAM))
    }

    /// Local address the socket is bound to.
    ///
    /// # Errors
    /// Fails for an unbound socket.
    pub fn local_addr(&self) -> Result<std::net::SocketAddr, SrtError> {
        let mut addr = AddrStorage::default();
        addr.set_len(std::mem::size_of::<libc::sockaddr_in6>() as u32);
        // SAFETY: as in peer_addr.
        let rc =
            unsafe { srt_sys::srt_getsockname(self.raw, addr.as_mut_ptr(), addr.as_mut_len()) };
        if rc == -1 {
            return Err(SrtError::last());
        }
        addr.to_socket_addr()
            .ok_or_else(|| SrtError::from_code(srt_sys::SRT_EINVPARAM))
    }

    #[must_use]
    pub fn state(&self) -> i32 {
        // SAFETY: self.raw is a valid handle; srt_getsockstate has no failure mode.
        unsafe { srt_sys::srt_getsockstate(self.raw) }
    }

    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.state() == srt_sys::SRTS_CONNECTED
    }

    /// Connect to a listener address (caller mode).
    ///
    /// # Errors
    /// Propagates the libsrt setup error, including a rejection from the listener.
    pub fn connect(&self, addr: &std::net::SocketAddr) -> Result<(), SrtError> {
        let storage = crate::addr::AddrStorage::new(addr);
        // SAFETY: storage owns a valid sockaddr of the length it reports and the
        // socket is a live, unconnected handle.
        let rc = unsafe { srt_sys::srt_connect(self.raw, storage.as_ptr(), storage.len()) };
        if rc == -1 {
            Err(SrtError::last())
        } else {
            Ok(())
        }
    }

    /// Reject reason the peer reported for a broken connection.
    #[must_use]
    pub fn reject_reason(&self) -> i32 {
        // SAFETY: self.raw is a valid handle.
        unsafe { srt_sys::srt_getrejectreason(self.raw) }
    }

    /// Set a boolean option.
    pub fn set_bool(&self, opt: srt_sys::SRT_SOCKOPT, value: bool) -> Result<(), SrtError> {
        let v: c_int = i32::from(value);
        self.set_raw(opt, &v)
    }

    /// Set an integer option.
    pub fn set_int(&self, opt: srt_sys::SRT_SOCKOPT, value: i32) -> Result<(), SrtError> {
        self.set_raw(opt, &value)
    }

    /// Set a 64-bit integer option (`SRTO_MAXBW`, `SRTO_FC`, buffers).
    pub fn set_i64(&self, opt: srt_sys::SRT_SOCKOPT, value: i64) -> Result<(), SrtError> {
        self.set_raw(opt, &value)
    }

    fn set_raw<T>(&self, opt: srt_sys::SRT_SOCKOPT, value: &T) -> Result<(), SrtError> {
        let len = std::mem::size_of::<T>() as c_int;
        // SAFETY: value is a live T and len describes its size exactly.
        let rc = unsafe {
            srt_sys::srt_setsockflag(self.raw, opt, (value as *const T).cast::<c_void>(), len)
        };
        if rc == -1 {
            Err(SrtError::last())
        } else {
            Ok(())
        }
    }

    #[must_use]
    pub fn get_int(&self, opt: srt_sys::SRT_SOCKOPT) -> Result<i32, SrtError> {
        let mut value: i32 = 0;
        let mut len = std::mem::size_of::<i32>() as c_int;
        // SAFETY: value is a live i32 and len describes it exactly.
        let rc = unsafe {
            srt_sys::srt_getsockflag(
                self.raw,
                opt,
                (&raw mut value).cast::<c_void>(),
                &raw mut len,
            )
        };
        if rc == -1 {
            Err(SrtError::last())
        } else {
            Ok(value)
        }
    }

    #[must_use]
    pub fn get_i64(&self, opt: srt_sys::SRT_SOCKOPT) -> Result<i64, SrtError> {
        let mut value: i64 = 0;
        let mut len = std::mem::size_of::<i64>() as c_int;
        // SAFETY: as in get_int with i64.
        let rc = unsafe {
            srt_sys::srt_getsockflag(
                self.raw,
                opt,
                (&raw mut value).cast::<c_void>(),
                &raw mut len,
            )
        };
        if rc == -1 {
            Err(SrtError::last())
        } else {
            Ok(value)
        }
    }

    /// Set a string option such as `SRTO_STREAMID` or `SRTO_CONGESTION`.
    pub fn set_string(&self, opt: srt_sys::SRT_SOCKOPT, value: &str) -> Result<(), SrtError> {
        let c = CString::new(value).map_err(|_| SrtError::from_code(srt_sys::SRT_EINVPARAM))?;
        // libsrt copies exactly `optlen` bytes for a string option: the value,
        // without its NUL. Handing it the terminator makes a passphrase one
        // byte longer, which derives a different key once it crosses HMAC's
        // 64-byte block size (a 64..79 byte passphrase).
        let len = c_int::try_from(value.len())
            .map_err(|_| SrtError::from_code(srt_sys::SRT_EINVPARAM))?;
        // SAFETY: the CString lives for the duration of the call and len is the
        // length of its content, which is what libsrt copies.
        let rc =
            unsafe { srt_sys::srt_setsockflag(self.raw, opt, c.as_ptr().cast::<c_void>(), len) };
        if rc == -1 {
            Err(SrtError::last())
        } else {
            Ok(())
        }
    }

    /// Read a string option into a caller-provided buffer.
    #[must_use]
    pub fn get_string(
        &self,
        opt: srt_sys::SRT_SOCKOPT,
        buf: &mut [u8],
    ) -> Result<String, SrtError> {
        let mut len = buf.len() as c_int;
        // SAFETY: buf is a live slice of at least len bytes, and len matches.
        let rc = unsafe {
            srt_sys::srt_getsockflag(
                self.raw,
                opt,
                buf.as_mut_ptr().cast::<c_void>(),
                &raw mut len,
            )
        };
        if rc == -1 {
            return Err(SrtError::last());
        }
        let bytes = &buf[..len.max(0) as usize];
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        Ok(String::from_utf8_lossy(&bytes[..end]).into_owned())
    }

    /// Whether the socket accepts sending without blocking. Requires
    /// `SRTO_SNDSYN=false`.
    #[must_use]
    pub fn send_ready(&self) -> bool {
        match self.get_int(srt_sys::SRTO_SNDDATA) {
            Ok(queued) => queued < self.queued_limit(),
            Err(_) => false,
        }
    }

    fn queued_limit(&self) -> i32 {
        self.get_int(srt_sys::SRTO_FC).unwrap_or(8192)
    }

    /// Send one message without blocking.
    ///
    /// Returns the number of bytes accepted, or an `SRT_EASYNCSND` error when the
    /// peer is not keeping up. The caller treats that as "drop for this player".
    pub fn send(&self, data: &[u8]) -> Result<usize, SrtError> {
        let len =
            c_int::try_from(data.len()).map_err(|_| SrtError::from_code(srt_sys::SRT_EINVPARAM))?;
        // SAFETY: data.as_ptr() is valid for data.len() bytes and len matches.
        let rc =
            unsafe { srt_sys::srt_sendmsg2(self.raw, data.as_ptr().cast(), len, std::ptr::null()) };
        if rc < 0 {
            Err(SrtError::last())
        } else {
            Ok(rc as usize)
        }
    }

    /// Receive one message into `buf`.
    ///
    /// With `SRTO_RCVSYN=false` an empty queue returns `SRT_EASYNCRCV`.
    pub fn recv(&self, buf: &mut [u8]) -> Result<usize, SrtError> {
        let len =
            c_int::try_from(buf.len()).map_err(|_| SrtError::from_code(srt_sys::SRT_EINVPARAM))?;
        let mut ctrl = srt_sys::SRT_MSGCTRL::default();
        // SAFETY: buf is valid for len bytes; ctrl points to an initialised struct.
        let rc =
            unsafe { srt_sys::srt_recvmsg2(self.raw, buf.as_mut_ptr().cast(), len, &raw mut ctrl) };
        if rc < 0 {
            Err(SrtError::last())
        } else {
            Ok(rc as usize)
        }
    }

    /// Receive one message and return the libsrt message control block, which
    /// carries the sender timestamp and the packet sequence number.
    pub fn recv_with_ctrl(&self, buf: &mut [u8]) -> Result<(usize, crate::MsgCtrl), SrtError> {
        let len =
            c_int::try_from(buf.len()).map_err(|_| SrtError::from_code(srt_sys::SRT_EINVPARAM))?;
        let mut ctrl = srt_sys::SRT_MSGCTRL::default();
        // SAFETY: buf is valid for len bytes; ctrl is initialised.
        let rc =
            unsafe { srt_sys::srt_recvmsg2(self.raw, buf.as_mut_ptr().cast(), len, &raw mut ctrl) };
        if rc < 0 {
            return Err(SrtError::last());
        }
        Ok((
            rc as usize,
            crate::MsgCtrl {
                srctime_us: ctrl.srctime.max(0) as u64,
                pktseq: ctrl.pktseq,
            },
        ))
    }

    /// Performance counters, cumulative since the connection started.
    #[must_use]
    pub fn stats(&self) -> Result<crate::Stats, SrtError> {
        let mut raw = srt_sys::CBytePerfMon::default();
        // SAFETY: raw is a fully sized CBytePerfMon; clear=0 keeps the counters
        // cumulative, instantaneous=1 makes the buffer sizes current.
        let rc = unsafe { srt_sys::srt_bistats(self.raw, &raw mut raw, 0, 1) };
        if rc == -1 {
            return Err(SrtError::last());
        }
        Ok(crate::Stats::from_raw(&raw))
    }

    /// Time since the socket was created, as reported by libsrt.
    ///
    /// `srt_connection_time` returns an absolute microsecond timestamp on
    /// libsrt's monotonic clock, not a duration, so it is subtracted from the
    /// current clock value.
    #[must_use]
    pub fn connection_time(&self) -> Duration {
        // SAFETY: both calls take a valid handle / no argument and return an
        // int64 microsecond value, or a negative error code.
        let (start, now) = unsafe {
            (
                srt_sys::srt_connection_time(self.raw),
                srt_sys::srt_time_now(),
            )
        };
        if start < 0 || now < 0 {
            return Duration::ZERO;
        }
        Duration::from_micros(u64::try_from(now - start).unwrap_or(0))
    }

    /// Close explicitly. Returns whether this call closed the handle.
    ///
    /// Used by the shutdown path so that a worker can close a socket while a
    /// different thread still holds an `Arc` to it.
    pub fn close(&self) -> bool {
        // SAFETY: srt_close on a valid handle is idempotent from libsrt's
        // perspective for our use: the second call returns an error, not UB.
        unsafe { srt_sys::srt_close(self.raw) == 0 }
    }

    /// Set the rejection reason that the listener reports to the peer.
    ///
    /// Only meaningful inside a listen callback.
    pub fn set_reject_reason(&self, reason: RejectReason) {
        // SAFETY: valid handle; the setter never fails in a way that matters.
        unsafe {
            srt_sys::srt_setrejectreason(self.raw, reason.code());
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        // SAFETY: this is the only owner of the handle; closing once is required.
        unsafe {
            srt_sys::srt_close(self.raw);
        }
    }
}
