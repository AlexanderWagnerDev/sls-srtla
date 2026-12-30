// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev

//! An independent SRTLA receiver.
//!
//! SRTLA aggregates several network links into one SRT stream. This crate
//! implements the receiver side:
//!
//! - [`packet`]: the wire format, with parsers that cannot panic.
//! - [`receiver`]: the sans-IO state machine (groups, links, registration,
//!   keepalive, ACK batching, timeouts, limits).
//! - `nak`: holds back loss reports for packets that are only late.
//! - [`driver`]: a mio-based event loop that wires the state machine to real
//!   UDP sockets.
//!
//! The crate is `#![forbid(unsafe_code)]`. All state machine logic is kept out
//! of the socket layer so it can be tested with plain function calls.

#![forbid(unsafe_code)]

pub mod driver;
mod nak;
pub mod packet;
pub mod receiver;

pub use driver::Driver;
pub use receiver::{Action, Actions, Config, GroupKey, Receiver};
