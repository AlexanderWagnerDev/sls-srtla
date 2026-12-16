// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! Architecture-independent layout assertions.
//!
//! The ABI equivalence with the C header is proven in `build.rs`: the same
//! field lists that define these types also generate C mirror structs, and the
//! C compiler asserts every mirror field against the real `srt.h` declaration.
//! That check contains no size, offset or architecture and needs no target
//! binary, so it holds for 32- and 64-bit targets, either endianness, glibc and
//! musl alike.
//!
//! This file checks the part that can be expressed in Rust without knowing the
//! target: each `repr(C)` struct follows the canonical C layout algorithm over
//! its field list, and the fixed-width SRT types keep their representation.

use core::ffi::{c_int, c_void};
use core::mem::{align_of, offset_of, size_of};

use crate::*;

/// Assert the canonical C layout of one struct: every field starts at the next
/// multiple of its own alignment and the size is the end rounded up to the
/// struct alignment. A `#[repr(packed)]`, a reordered field or a wrong Rust type
/// in the shared field list fails here on every target.
macro_rules! check_canonical_layout {
    ($(#[$meta:meta])* $kind:ident $name:ident { $($field:ident: $ty:ty),* $(,)? }) => {
        const _: () = {
            let mut end = 0usize;
            $(
                let align = align_of::<$ty>();
                let offset = end.div_ceil(align) * align;
                assert!(offset_of!($name, $field) == offset);
                end = offset + size_of::<$ty>();
            )*
            let align = align_of::<$name>();
            assert!(size_of::<$name>() == end.div_ceil(align) * align);
        };
    };
}

cbyteperfmon_fields!(check_canonical_layout);
srt_msgctrl_fields!(check_canonical_layout);
srt_epoll_event_fields!(check_canonical_layout);

// SRT's public handle and enum types are 32-bit integers on every platform.
const _: () = assert!(size_of::<SRTSOCKET>() == size_of::<c_int>());
const _: () = assert!(size_of::<SRT_SOCKSTATUS>() == size_of::<c_int>());
const _: () = assert!(size_of::<SRT_SOCKOPT>() == size_of::<c_int>());

// Opaque address storage: `struct sockaddr` is 16 bytes on Linux, the BSDs,
// macOS and Windows.
const _: () = assert!(size_of::<sockaddr>() == 16);
const _: () = assert!(align_of::<sockaddr>() == align_of::<u16>());
