// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! A minimal SRTLA forwarder: listen for bonded SRT, forward to one SRT endpoint.
//!
//! Used by the interop test; it is the smallest thing that exercises the real
//! driver against a real sender.
//!
//! Usage: forward <srtla_listen_port> <upstream_host> <upstream_port>

use srtla::{Config, Driver};
use std::net::SocketAddr;

fn main() {
    let mut args = std::env::args().skip(1);
    let listen_port: u16 = args.next().expect("listen port").parse().expect("port");
    let upstream_host = args.next().expect("upstream host");
    let upstream_port: u16 = args.next().expect("upstream port").parse().expect("port");

    let listen = SocketAddr::from(([0, 0, 0, 0], listen_port));
    let upstream: SocketAddr = format!("{upstream_host}:{upstream_port}")
        .parse()
        .expect("upstream address");
    let mut driver = Driver::new(listen, upstream, Config::default()).expect("bind");
    println!(
        "forwarding {} -> {upstream}",
        driver.local_addr().expect("addr")
    );
    driver.run().expect("driver");
}
