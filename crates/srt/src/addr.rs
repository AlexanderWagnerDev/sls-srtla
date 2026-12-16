// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! Socket address conversion between `std::net` and the C `sockaddr` forms.
//!
//! libsrt needs `sockaddr_in`/`sockaddr_in6` with a correctly sized `socklen_t`.
//! This module is the only place in the crate that knows the byte layout.

use srt_sys::sockaddr;
use std::mem::size_of;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};

// The family constants and the `sockaddr` layout differ between platforms:
// Linux has a 16-bit `sa_family` and `AF_INET6 == 10`; macOS and the BSDs have an
// 8-bit `sa_len` followed by an 8-bit `sa_family` and `AF_INET6 == 30`. Reading
// the family as a raw `u16` at offset 0 is therefore wrong on macOS, so every
// read goes through `libc::sockaddr::sa_family` and the `libc` constants.
const AF_INET: libc::sa_family_t = libc::AF_INET as libc::sa_family_t;
const AF_INET6: libc::sa_family_t = libc::AF_INET6 as libc::sa_family_t;

/// The address family of a raw `sockaddr`, read with the platform's layout.
///
/// # Safety
/// `ptr` must point to at least `size_of::<libc::sockaddr>()` readable bytes.
unsafe fn family_at(ptr: *const u8) -> libc::sa_family_t {
    // SAFETY: the caller guarantees a readable `sockaddr` header; the read is
    // unaligned-safe because it uses `read_unaligned`.
    unsafe { std::ptr::addr_of!((*ptr.cast::<libc::sockaddr>()).sa_family).read_unaligned() }
}

/// The size of the concrete `sockaddr_in`/`sockaddr_in6` behind a header that
/// libsrt handed over, or `None` for any other family.
///
/// # Safety
/// `header` must point to a `sockaddr` libsrt filled in.
#[must_use]
pub(crate) unsafe fn sockaddr_len(header: *const srt_sys::sockaddr) -> Option<usize> {
    // SAFETY: forwarded from the caller.
    match unsafe { family_at(header.cast::<u8>()) } {
        AF_INET => Some(size_of::<libc::sockaddr_in>()),
        AF_INET6 => Some(size_of::<libc::sockaddr_in6>()),
        _ => None,
    }
}

/// Owned storage for a socket address, aligned for `sockaddr_in6`.
///
/// Using an aligned byte buffer instead of a union keeps the unsafe surface to
/// two pointer casts, both bounded by the buffer size.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct AddrStorage {
    bytes: [u8; 28],
    len: u32,
}

impl Default for AddrStorage {
    fn default() -> Self {
        Self {
            bytes: [0; 28],
            len: 0,
        }
    }
}

impl std::fmt::Debug for AddrStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let decoded = self
            .to_socket_addr()
            .map_or_else(|| "invalid".to_string(), |a| a.to_string());
        write!(f, "AddrStorage({decoded})")
    }
}

impl AddrStorage {
    #[must_use]
    pub fn new(addr: &SocketAddr) -> Self {
        let mut s = Self::default();
        match addr {
            SocketAddr::V4(v4) => {
                s.len = size_of::<libc::sockaddr_in>() as u32;
                // SAFETY: len was just set to sizeof(sockaddr_in) and the buffer
                // is 28 bytes (== sizeof(sockaddr_in6) >= sizeof(sockaddr_in)),
                // and the buffer has align(16) >= align(sockaddr_in).
                let p = unsafe { &mut *s.bytes.as_mut_ptr().cast::<libc::sockaddr_in>() };
                #[cfg(any(
                    target_os = "macos",
                    target_os = "ios",
                    target_os = "freebsd",
                    target_os = "openbsd",
                    target_os = "netbsd",
                    target_os = "dragonfly"
                ))]
                {
                    p.sin_len = size_of::<libc::sockaddr_in>() as u8;
                }
                p.sin_family = AF_INET;
                p.sin_port = v4.port().to_be();
                p.sin_addr.s_addr = u32::from_ne_bytes(v4.ip().octets());
            }
            SocketAddr::V6(v6) => {
                s.len = size_of::<libc::sockaddr_in6>() as u32;
                // SAFETY: as above, with sizeof(sockaddr_in6) == 28 and align 16.
                let p = unsafe { &mut *s.bytes.as_mut_ptr().cast::<libc::sockaddr_in6>() };
                #[cfg(any(
                    target_os = "macos",
                    target_os = "ios",
                    target_os = "freebsd",
                    target_os = "openbsd",
                    target_os = "netbsd",
                    target_os = "dragonfly"
                ))]
                {
                    p.sin6_len = size_of::<libc::sockaddr_in6>() as u8;
                }
                p.sin6_family = AF_INET6;
                p.sin6_port = v6.port().to_be();
                p.sin6_addr.s6_addr = v6.ip().octets();
                p.sin6_flowinfo = v6.flowinfo();
                p.sin6_scope_id = v6.scope_id();
            }
        }
        s
    }

    /// Address with the unspecified host, for binding a listener.
    #[must_use]
    pub fn unspecified(v6: bool, port: u16) -> Self {
        if v6 {
            Self::new(&SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::UNSPECIFIED,
                port,
                0,
                0,
            )))
        } else {
            Self::new(&SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::UNSPECIFIED,
                port,
            )))
        }
    }

    /// Loopback address with the given port, used for the internal SRTLA listener.
    #[must_use]
    pub fn loopback(v6: bool, port: u16) -> Self {
        if v6 {
            Self::new(&SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::LOCALHOST,
                port,
                0,
                0,
            )))
        } else {
            Self::new(&SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::LOCALHOST,
                port,
            )))
        }
    }

    #[must_use]
    pub fn len(&self) -> i32 {
        self.len as i32
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    pub fn as_ptr(&self) -> *const sockaddr {
        self.bytes.as_ptr().cast()
    }

    #[must_use]
    pub fn as_mut_ptr(&mut self) -> *mut sockaddr {
        self.bytes.as_mut_ptr().cast()
    }

    #[must_use]
    pub fn as_mut_len(&mut self) -> *mut i32 {
        // u32 and i32 have identical layout on every target we support.
        (&raw mut self.len).cast::<i32>()
    }

    /// Override the reported length after writing raw bytes into the buffer.
    pub(crate) fn set_len(&mut self, len: u32) {
        self.len = len;
    }

    /// Decode what libsrt wrote back into the storage.
    ///
    /// # Errors
    /// Returns `None` for an unknown family or a truncated buffer.
    pub fn to_socket_addr(&self) -> Option<SocketAddr> {
        if (self.len as usize) < 2 {
            return None;
        }
        // SAFETY: the buffer is 28 bytes, larger than `sockaddr` (16 bytes).
        let family = unsafe { family_at(self.bytes.as_ptr()) };
        match family {
            AF_INET if (self.len as usize) >= size_of::<libc::sockaddr_in>() => {
                // SAFETY: length checked against sizeof(sockaddr_in), buffer is
                // 28 bytes and align(16).
                let p = unsafe { &*self.bytes.as_ptr().cast::<libc::sockaddr_in>() };
                Some(SocketAddr::V4(SocketAddrV4::new(
                    Ipv4Addr::from(p.sin_addr.s_addr.to_ne_bytes()),
                    u16::from_be(p.sin_port),
                )))
            }
            AF_INET6 if (self.len as usize) >= size_of::<libc::sockaddr_in6>() => {
                // SAFETY: length checked against sizeof(sockaddr_in6).
                let p = unsafe { &*self.bytes.as_ptr().cast::<libc::sockaddr_in6>() };
                Some(SocketAddr::V6(SocketAddrV6::new(
                    Ipv6Addr::from(p.sin6_addr.s6_addr),
                    u16::from_be(p.sin6_port),
                    p.sin6_flowinfo,
                    p.sin6_scope_id,
                )))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v4_roundtrip() {
        let a: SocketAddr = "203.0.113.7:5000".parse().unwrap();
        let s = AddrStorage::new(&a);
        assert_eq!(s.len(), 16);
        assert_eq!(s.to_socket_addr(), Some(a));
    }

    #[test]
    fn v6_roundtrip() {
        let a: SocketAddr = "[2001:db8::1]:4001".parse().unwrap();
        let s = AddrStorage::new(&a);
        assert_eq!(s.len(), 28);
        assert_eq!(s.to_socket_addr(), Some(a));
    }

    #[test]
    fn v6_port_is_big_endian_on_the_wire() {
        let a: SocketAddr = "[::1]:4660".parse().unwrap();
        assert_eq!(a.port(), 0x1234);
        let s = AddrStorage::new(&a);
        // Port sits right after the 2-byte family in sockaddr_in6.
        assert_eq!(&s.bytes[2..4], &[0x12, 0x34]);
    }

    #[test]
    fn family_uses_the_platform_constants() {
        let v4 = AddrStorage::new(&"127.0.0.1:1".parse().unwrap());
        let v6 = AddrStorage::new(&"[::1]:1".parse().unwrap());
        // SAFETY: both buffers are 28 bytes.
        unsafe {
            assert_eq!(
                family_at(v4.bytes.as_ptr()),
                libc::AF_INET as libc::sa_family_t
            );
            assert_eq!(
                family_at(v6.bytes.as_ptr()),
                libc::AF_INET6 as libc::sa_family_t
            );
            assert_eq!(sockaddr_len(v4.as_ptr()), Some(16));
            assert_eq!(sockaddr_len(v6.as_ptr()), Some(28));
        }
    }

    #[test]
    fn bound_listener_reports_its_address() {
        // Regression: on macOS the family was read as a Linux u16 and every
        // local_addr() failed with SRT_EINVPARAM (5003).
        let l = crate::Listener::bind(&"127.0.0.1:0".parse().unwrap(), 4).unwrap();
        let a = l.local_addr().unwrap();
        assert!(a.ip().is_loopback());
        assert_ne!(a.port(), 0);
    }

    #[test]
    fn empty_storage_is_not_decodable() {
        assert!(AddrStorage::default().to_socket_addr().is_none());
    }
}
