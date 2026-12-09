// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Alexander Wagner
//! Socket address conversion between `std::net` and the C `sockaddr` forms.
//!
//! libsrt needs `sockaddr_in`/`sockaddr_in6` with a correctly sized `socklen_t`.
//! This module is the only place in the crate that knows the byte layout.

use srt_sys::sockaddr;
use std::mem::size_of;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};

const AF_INET: u16 = 2;
const AF_INET6: u16 = 10;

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
                p.sin_family = AF_INET as _;
                p.sin_port = v4.port().to_be();
                p.sin_addr.s_addr = u32::from_ne_bytes(v4.ip().octets());
            }
            SocketAddr::V6(v6) => {
                s.len = size_of::<libc::sockaddr_in6>() as u32;
                // SAFETY: as above, with sizeof(sockaddr_in6) == 28 and align 16.
                let p = unsafe { &mut *s.bytes.as_mut_ptr().cast::<libc::sockaddr_in6>() };
                p.sin6_family = AF_INET6 as _;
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
        // SAFETY: reading the family requires only the first 2 bytes, which the
        // len check above guarantees; the buffer is at least 2 bytes.
        let family = unsafe { *self.bytes.as_ptr().cast::<u16>() };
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
    fn empty_storage_is_not_decodable() {
        assert!(AddrStorage::default().to_socket_addr().is_none());
    }
}
