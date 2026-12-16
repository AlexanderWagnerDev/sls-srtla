// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! Error types for the SRT layer.
//!
//! libsrt reports failure through a thread-local error code. Every wrapper in
//! this crate calls [`SrtError::last`] immediately after a failed call, because
//! any other libsrt call on the same thread would overwrite it.

use std::ffi::CStr;
use std::fmt;

/// Major category of an SRT error, mapped from `enum SRT_ERRNO`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Major {
    Setup,
    Connection,
    SystemResource,
    FileSystem,
    NotSupported,
    Again,
    PeerError,
    Unknown,
}

impl Major {
    fn from_code(code: i32) -> Self {
        match code / 1000 {
            1 => Major::Setup,
            2 => Major::Connection,
            3 => Major::SystemResource,
            4 => Major::FileSystem,
            5 => Major::NotSupported,
            6 => Major::Again,
            7 => Major::PeerError,
            _ => Major::Unknown,
        }
    }

    /// True when retrying the same call later can succeed.
    #[must_use]
    pub fn is_transient(self) -> bool {
        matches!(self, Major::Again)
    }
}

/// An SRT API error.
#[derive(Clone, PartialEq, Eq)]
pub struct SrtError {
    pub code: i32,
    pub major: Major,
    pub message: String,
}

impl SrtError {
    /// Capture the calling thread's last SRT error.
    #[must_use]
    pub fn last() -> Self {
        // SAFETY: srt_getlasterror takes a pointer to an int and writes to it.
        let mut errno = 0i32;
        let raw = unsafe { srt_sys::srt_getlasterror(&raw mut errno) };
        // SAFETY: srt_getlasterror_str returns a pointer to a static,
        // NUL-terminated string owned by libsrt.
        let message = unsafe { CStr::from_ptr(srt_sys::srt_getlasterror_str()) }
            .to_string_lossy()
            .into_owned();
        Self {
            code: raw,
            major: Major::from_code(raw),
            message,
        }
    }

    /// Build an error for a known code, for tests and for rejections.
    #[must_use]
    pub fn from_code(code: i32) -> Self {
        Self {
            code,
            major: Major::from_code(code),
            message: String::new(),
        }
    }

    #[must_use]
    pub fn is(&self, code: i32) -> bool {
        self.code == code
    }
}

impl fmt::Debug for SrtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SrtError({} {:?}: {})",
            self.code, self.major, self.message
        )
    }
}

impl fmt::Display for SrtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.message.is_empty() {
            write!(f, "SRT error {} ({:?})", self.code, self.major)
        } else {
            write!(
                f,
                "SRT error {} ({:?}): {}",
                self.code, self.major, self.message
            )
        }
    }
}

impl std::error::Error for SrtError {}

/// Why a listener refused a handshake. Values are what `srt_setrejectreason`
/// accepts: `SRT_REJC_PREDEFINED + <status>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    Unauthorized,
    Forbidden,
    NotFound,
    Conflict,
    TooManyRequests,
    Unavailable,
    Custom(i32),
}

impl RejectReason {
    #[must_use]
    pub fn code(self) -> i32 {
        let status = match self {
            RejectReason::Unauthorized => 401,
            RejectReason::Forbidden => 403,
            RejectReason::NotFound => 404,
            RejectReason::Conflict => 409,
            RejectReason::TooManyRequests => 429,
            RejectReason::Unavailable => 503,
            RejectReason::Custom(s) => s,
        };
        srt_sys::SRT_REJC_PREDEFINED + status
    }

    /// HTTP-ish status back out of a raw reject reason.
    #[must_use]
    pub fn status(self) -> i32 {
        self.code() - srt_sys::SRT_REJC_PREDEFINED
    }
}

impl fmt::Display for RejectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RejectReason::Custom(s) => write!(f, "custom {s}"),
            other => write!(f, "{}", other.status()),
        }
    }
}
