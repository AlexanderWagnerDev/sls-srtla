// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Alexander Wagner
//! Compile-time layout assertions.
//!
//! `build.rs` compiles `abi/probe.c` against the headers actually in use and
//! refuses to build when `SRT_TRACEBSTATS` or `SRT_MSGCTRL` change size. These
//! assertions repeat the same claim at the Rust level so that a mismatch is a
//! compile error even if the probe step is skipped (`cargo check` of a
//! dependent crate, for example).
//!
//! Numbers measured on 2026-12-07 with the vendored v1.5.7 headers on
//! x86_64-linux-gnu (see `abi/expected/1.5.7-x86_64.toml`).

use crate::*;
use core::mem::{align_of, offset_of, size_of};

const _: () = assert!(size_of::<CBytePerfMon>() == 496);
const _: () = assert!(align_of::<CBytePerfMon>() == 8);
const _: () = assert!(size_of::<SRT_MSGCTRL>() == 48);
const _: () = assert!(size_of::<SRT_EPOLL_EVENT>() == 8);
const _: () = assert!(size_of::<SRTSOCKET>() == 4);
const _: () = assert!(size_of::<SRT_SOCKSTATUS>() == 4);
const _: () = assert!(size_of::<SRT_SOCKOPT>() == 4);
const _: () = assert!(size_of::<sockaddr>() == 16);

// Field offsets that the Rust code writes or reads. A change here means the
// struct layout moved and every offset in `stats` would be wrong.
const _: () = assert!(offset_of!(CBytePerfMon, msTimeStamp) == 0);
const _: () = assert!(offset_of!(CBytePerfMon, pktRecvTotal) == 16);
const _: () = assert!(offset_of!(CBytePerfMon, pktRcvLossTotal) == 28);
const _: () = assert!(offset_of!(CBytePerfMon, pktRcvDropTotal) == 68);
const _: () = assert!(offset_of!(CBytePerfMon, byteRecvTotal) == 88);
const _: () = assert!(offset_of!(CBytePerfMon, pktRcvRetrans) == 164);
const _: () = assert!(offset_of!(CBytePerfMon, mbpsRecvRate) == 192);
const _: () = assert!(offset_of!(CBytePerfMon, pktReorderDistance) == 208);
const _: () = assert!(offset_of!(CBytePerfMon, msRTT) == 328);
const _: () = assert!(offset_of!(CBytePerfMon, mbpsBandwidth) == 336);
const _: () = assert!(offset_of!(CBytePerfMon, msRcvBuf) == 388);
const _: () = assert!(offset_of!(CBytePerfMon, byteRecvUniqueTotal) == 456);
