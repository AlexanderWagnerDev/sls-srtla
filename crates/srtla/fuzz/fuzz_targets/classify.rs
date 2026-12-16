// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
#![no_main]
//! Drives the classifier **and** the receiver state machine with arbitrary bytes.
//!
//! The classifier is the first code a hostile datagram reaches, but a panic in
//! registration, ACK batching or expiry is just as bad. Every input is therefore
//! also fed through a fresh receiver, from a fixed address, followed by a tick
//! far in the future so the timeout paths run too.
use libfuzzer_sys::fuzz_target;
use srtla::{Actions, Config, Receiver};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

fuzz_target!(|data: &[u8]| {
    let _ = srtla::packet::classify(data);

    let mut receiver = Receiver::new(Config::default());
    let mut actions = Actions::new();
    let now = Instant::now();
    let from: SocketAddr = "203.0.113.7:5000".parse().expect("static address");
    receiver.handle(from, data, now, &mut actions);
    // Run the expiry paths: a link or pending group must be removed cleanly.
    receiver.tick(now + Duration::from_secs(60), &mut actions);
    let _ = actions.take();
});
