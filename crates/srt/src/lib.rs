// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! Library lifetime, version checks, and log bridging to `tracing`.
//!
//! libsrt keeps process-global state. It is initialised exactly once and the
//! cleanup runs only at process exit; individual sockets never call
//! `srt_startup`/`srt_cleanup` because a second `srt_cleanup` while any socket
//! is alive is undefined.

use std::ffi::CStr;
use std::os::raw::{c_char, c_int, c_void};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, Ordering};

pub mod addr;
pub mod epoll;
pub mod error;
pub mod listener;
pub mod socket;
pub mod stats;

pub use addr::AddrStorage;
pub use epoll::{Epoll, Event, Waker};
pub use error::{Major, RejectReason, SrtError};
pub use listener::{Decision, HandshakeInfo, Hook, Listener};
pub use socket::Socket;
pub use stats::{BufferPlan, LiveOptions, MsgCtrl, Stats};

pub use srt_sys as ffi;

static INIT: OnceLock<Result<u32, String>> = OnceLock::new();
static LOG_LEVEL: AtomicI32 = AtomicI32::new(0);

/// Initialise libsrt and return its version value (`0xMMmmpp`).
///
/// Idempotent and thread-safe. Called automatically on first use of a socket.
///
/// # Errors
/// Returns the startup failure message. Repeating the call returns the same
/// error, because libsrt cannot be re-initialised after a failed startup.
pub fn init() -> Result<u32, SrtError> {
    let out = INIT.get_or_init(|| {
        // SAFETY: srt_startup takes no arguments and is idempotent per libsrt docs.
        let rc = unsafe { srt_sys::srt_startup() };
        if rc == -1 {
            // SAFETY: reading the last error immediately after the failed call.
            return Err(SrtError::last().to_string());
        }
        // libsrt's global state is a function-local C++ static whose destructor
        // runs at exit and stops the garbage-collector thread, which then frees
        // the last closed sockets. libsrt's own `cleanup` warns that other
        // statics, such as its logger, may already be destroyed by then; the
        // result is a heap corruption at process exit. An `atexit` handler
        // registered after `srt_startup` constructed that static runs before its
        // destructor, while every static is still alive, so libsrt is shut
        // down in order. The destructor then finds the collector stopped.
        // SAFETY: `cleanup_at_exit` is a plain `extern "C" fn()` without
        // captured state; `atexit` only stores the pointer.
        if unsafe { libc::atexit(cleanup_at_exit) } != 0 {
            tracing::warn!("cannot register the libsrt cleanup at exit");
        }
        // SAFETY: srt_getversion takes no arguments and returns a plain integer.
        let v = unsafe { srt_sys::srt_getversion() };
        Ok(v)
    });
    out.clone().map_err(|message| SrtError {
        code: srt_sys::SRT_EUNKNOWN,
        major: crate::error::Major::Unknown,
        message,
    })
}

/// Shut libsrt down at process exit, see [`init`].
extern "C" fn cleanup_at_exit() {
    // SAFETY: called once by the C runtime after `srt_startup` succeeded. It
    // runs after `main` returned or `exit` was called, when the server has
    // closed its sockets and joined the threads that used them.
    unsafe {
        srt_sys::srt_cleanup();
    }
}

/// Version of the linked libsrt, if initialised.
#[must_use]
pub fn version() -> Option<u32> {
    match INIT.get() {
        Some(Ok(v)) => Some(*v),
        _ => None,
    }
}

/// Render a version value as `major.minor.patch`.
#[must_use]
pub fn version_string(v: u32) -> String {
    format!("{}.{}.{}", (v >> 16) & 0xff, (v >> 8) & 0xff, v & 0xff)
}

/// Reject a libsrt that is not the pinned Haivision v1.5.x line.
///
/// The known SRTLA-enabled libsrt fork adds `SRTO_SRTLA = 120` at the same soname.
/// The version check catches a different release; the option probe catches a fork
/// that reports the upstream version.
///
/// # Errors
/// Returns an error naming both the found and expected version.
pub fn check_compatible() -> Result<u32, SrtError> {
    let v = init()?;
    if v != srt_sys::SRT_VERSION_VALUE {
        return Err(SrtError {
            code: srt_sys::SRT_EUNKNOWN,
            major: crate::error::Major::Unknown,
            message: format!(
                "incompatible libsrt {:#08x} ({}), expected {:#08x} (1.5.7): a fork or an unsupported release is linked",
                v,
                version_string(v),
                srt_sys::SRT_VERSION_VALUE
            ),
        });
    }
    Ok(v)
}

/// Verify that option 120 is unknown, i.e. this is not a patched SRTLA fork.
///
/// Must be called after [`init`]. Returns `true` when the socket is unmodified
/// upstream libsrt.
#[must_use]
pub fn rejects_fork_option() -> bool {
    // SAFETY: creation cannot fail in a way that breaks us; a -1 handle is
    // checked below and closed only when valid.
    let sock = unsafe { srt_sys::srt_create_socket() };
    if sock == srt_sys::SRT_INVALID_SOCK {
        return false;
    }
    let mut value: i32 = 0;
    let mut len = std::mem::size_of::<i32>() as c_int;
    // SAFETY: value is a live i32 and len describes its size.
    let rc = unsafe {
        srt_sys::srt_getsockflag(
            sock,
            srt_sys::SRTO_FORK_PROBE,
            (&raw mut value).cast::<c_void>(),
            &raw mut len,
        )
    };
    // SAFETY: sock is a valid handle from srt_create_socket.
    unsafe { srt_sys::srt_close(sock) };
    rc == -1
}

static LOG_HANDLER_ONCE: OnceLock<()> = OnceLock::new();

/// Forward libsrt log output to `tracing` at a mapped level.
///
/// The callback runs on libsrt-internal threads. It must not allocate more than
/// a log line and must never panic; `tracing` does neither.
pub fn install_log_bridge(level: tracing::Level) {
    LOG_HANDLER_ONCE.get_or_init(|| {
        LOG_LEVEL.store(equiv_log_level(level), Ordering::Relaxed);
        // SAFETY: the handler is an `extern "C"` fn with the exact signature
        // libsrt expects and it never unwinds.
        unsafe { srt_sys::srt_setloghandler(std::ptr::null_mut(), Some(log_handler)) };
        // SAFETY: plain integer setter.
        unsafe { srt_sys::srt_setloglevel(equiv_log_level(level)) };
    });
}

fn equiv_log_level(level: tracing::Level) -> i32 {
    match level {
        tracing::Level::ERROR => srt_sys::SRT_LOG_LEVEL_ERROR,
        tracing::Level::WARN => srt_sys::SRT_LOG_LEVEL_WARNING,
        tracing::Level::INFO => srt_sys::SRT_LOG_LEVEL_NOTE,
        tracing::Level::DEBUG => srt_sys::SRT_LOG_LEVEL_DEBUG,
        tracing::Level::TRACE => srt_sys::SRT_LOG_LEVEL_DEBUG,
    }
}

unsafe extern "C" fn log_handler(
    _opaque: *mut c_void,
    level: c_int,
    file: *const c_char,
    line: c_int,
    area: *const c_char,
    message: *const c_char,
) {
    // No allocation beyond the message copy, no panic, no libsrt call.
    debug_assert!(!message.is_null());
    if message.is_null() {
        return;
    }
    // SAFETY: libsrt passes NUL-terminated static strings for file, area and message.
    let msg = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    let level = effective_level(level, &msg);
    let area = if area.is_null() {
        String::new()
    } else {
        // SAFETY: same contract as `message`.
        unsafe { CStr::from_ptr(area) }
            .to_string_lossy()
            .into_owned()
    };
    let file = if file.is_null() {
        String::new()
    } else {
        // SAFETY: same contract as `message`.
        unsafe { CStr::from_ptr(file) }
            .to_string_lossy()
            .into_owned()
    };
    match level {
        srt_sys::SRT_LOG_LEVEL_FATAL | srt_sys::SRT_LOG_LEVEL_ERROR => {
            tracing::error!(target: "libsrt", area = %area, at = %format_args!("{file}:{line}"), "{msg}");
        }
        srt_sys::SRT_LOG_LEVEL_WARNING => {
            tracing::warn!(target: "libsrt", area = %area, at = %format_args!("{file}:{line}"), "{msg}");
        }
        srt_sys::SRT_LOG_LEVEL_NOTE => {
            tracing::info!(target: "libsrt", area = %area, at = %format_args!("{file}:{line}"), "{msg}");
        }
        _ => {
            tracing::debug!(target: "libsrt", area = %area, at = %format_args!("{file}:{line}"), "{msg}");
        }
    }
}

/// Message libsrt logs as an error on every non-blocking `srt_accept` that
/// finds an empty backlog. The accept loops poll, so this is the normal idle
/// state, not a fault.
const IDLE_ACCEPT_POLL: &str = "no pending connection available at the moment";

/// Markers of libsrt's two warnings that echo a rejection the listen hook chose
/// itself (`srt_setrejectreason` with a predefined or user status): every
/// refused handshake, such as a player retrying an offline stream, would log
/// them twice at warning level. The server logs its own decision instead.
/// Rejections that libsrt decides itself, such as a wrong passphrase, carry
/// other reason texts and keep their level.
const APPLICATION_REJECTION: [&str; 2] = [
    "INTERNAL REJECTION - ERROR:PREDEFINED:",
    "Application-defined rejection reason",
];

/// Level a libsrt message is forwarded at: idle accept polls and the echo of an
/// application-chosen rejection drop to debug.
fn effective_level(level: c_int, msg: &str) -> c_int {
    if msg.contains(IDLE_ACCEPT_POLL) || APPLICATION_REJECTION.iter().any(|m| msg.contains(m)) {
        srt_sys::SRT_LOG_LEVEL_DEBUG
    } else {
        level
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_accept_poll_is_logged_at_debug_not_error() {
        let msg = "srt_accept: no pending connection available at the moment";
        assert_eq!(
            effective_level(srt_sys::SRT_LOG_LEVEL_ERROR, msg),
            srt_sys::SRT_LOG_LEVEL_DEBUG
        );
    }

    #[test]
    fn the_echo_of_an_application_rejection_is_logged_at_debug() {
        for msg in [
            "@510346778:newConnection: connection rejected due to: INTERNAL REJECTION - ERROR:PREDEFINED:503",
            "processConnectRequest: rsp(REJECT): 2404 - Application-defined rejection reason",
        ] {
            assert_eq!(
                effective_level(srt_sys::SRT_LOG_LEVEL_WARNING, msg),
                srt_sys::SRT_LOG_LEVEL_DEBUG,
                "{msg}"
            );
        }
    }

    #[test]
    fn a_receive_buffer_overflow_keeps_its_level() {
        let msg = "@510346820: No room to store incoming packet seqno 11093, insert offset 1255.";
        assert_eq!(
            effective_level(srt_sys::SRT_LOG_LEVEL_WARNING, msg),
            srt_sys::SRT_LOG_LEVEL_WARNING
        );
    }

    #[test]
    fn other_libsrt_errors_keep_their_level() {
        assert_eq!(
            effective_level(srt_sys::SRT_LOG_LEVEL_ERROR, "Connection rejected"),
            srt_sys::SRT_LOG_LEVEL_ERROR
        );
    }

    #[test]
    fn version_string_formats() {
        assert_eq!(version_string(0x0105_07), "1.5.7");
        assert_eq!(version_string(0x0104_03), "1.4.3");
    }

    /// The linked library must be unmodified Haivision v1.5.7, not a fork.
    #[test]
    fn linked_libsrt_is_the_pinned_release() {
        let v = check_compatible().expect("libsrt 1.5.7 must be linked");
        assert_eq!(version_string(v), "1.5.7");
        assert!(
            rejects_fork_option(),
            "linked libsrt knows SRTO_SRTLA=120: link against unmodified Haivision libsrt"
        );
    }
}
