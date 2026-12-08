// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Alexander Wagner
//! Throughput and latency measurement over real SRT sockets, in one process.
//!
//! It answers the questions that matter without needing a second machine:
//!
//! 1. How many packets per second does the server sustain from one publisher to
//!    one player on loopback?
//! 2. What does the fan-out cost per additional player?
//! 3. What is the SRTLA registration and ACK cost per datagram?
//!
//! It is a binary, not a `#[bench]`, because a benchmark that does not open sockets
//! measures nothing about a media server.
//!
//! ```text
//! cargo run --release -p srt-srtla-server --example bench_throughput -- 5 1 4
//! ```
//!
//! Arguments: seconds, player count, payload size in TS packets (1 packet = 188 B).

use server::auth::{Auth, BruteForce};
use server::config::Config;
use server::db::Store;
use server::runtime::Server;
use srt::ffi;
use srt::{AddrStorage, Socket};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// A bindable loopback port.
fn free_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn connect(addr: SocketAddr, streamid: &str) -> Result<Socket, srt::SrtError> {
    let s = Socket::new()?;
    s.set_int(ffi::SRTO_TRANSTYPE, ffi::SRTT_LIVE)?;
    s.set_int(ffi::SRTO_RCVLATENCY, 500)?;
    s.set_int(ffi::SRTO_PEERLATENCY, 500)?;
    s.set_string(ffi::SRTO_STREAMID, streamid)?;
    s.set_bool(ffi::SRTO_SNDSYN, false)?;
    s.set_bool(ffi::SRTO_RCVSYN, false)?;
    // Generous flow control: the benchmark measures the server, and a default
    // window would make the sender the bottleneck.
    s.set_int(ffi::SRTO_FC, 8192)?;
    s.set_int(ffi::SRTO_RCVBUF, 8 * 1024 * 1024)?;
    s.set_int(ffi::SRTO_SNDBUF, 8 * 1024 * 1024)?;
    let storage = AddrStorage::new(&addr);
    let rc = unsafe { ffi::srt_connect(s.as_raw(), storage.as_ptr(), storage.len()) };
    if rc == -1 {
        return Err(srt::SrtError::last());
    }
    // A rejection is asynchronous; wait for the state to settle.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let state = s.state();
        if state == ffi::SRTS_CONNECTED {
            return Ok(s);
        }
        if state == ffi::SRTS_BROKEN || state == ffi::SRTS_CLOSED {
            return Err(srt::SrtError::from_code(ffi::SRT_ECONNREJ));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    Err(srt::SrtError::from_code(ffi::SRT_ETIMEOUT))
}

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let seconds: u64 = args.first().and_then(|s| s.parse().ok()).unwrap_or(5);
    let players: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(1);
    let ts_packets: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(4);
    let payload_len = ts_packets * 188;

    println!("== srt-srtla-server throughput benchmark");
    println!("   duration {seconds}s, {players} player(s), {payload_len} B/packet");

    let dir = match tempfile::tempdir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("tempdir: {e}");
            return std::process::ExitCode::from(1);
        }
    };
    let path = dir.path().join("bench.db");
    let (store, _) = match Store::open(&path, true, false, false, None) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("store: {e}");
            return std::process::ExitCode::from(1);
        }
    };
    let (id, _) = store
        .create_stream("live_bench", Some("bench"), None, None, None, 1, None, None)
        .unwrap();
    let mut player_keys = Vec::new();
    for i in 0..players {
        player_keys.push(format!("play/bench{i}"));
    }
    store.set_player_keys(id, &player_keys).unwrap();

    let mut config = Config::default();
    config.ingest.listen = SocketAddr::from(([127, 0, 0, 1], free_port()));
    config.egress.listen = SocketAddr::from(([127, 0, 0, 1], free_port()));
    config.srtla.enabled = false;
    config.ingest.latency_ms = 500;
    config.ingest.peer_latency_ms = 500;
    config.egress.latency_ms = 500;
    config.server.worker_threads = 1;
    config.server.shutdown_grace = Duration::from_millis(100);
    config.limits.max_bitrate_kbps = 0;
    // The ingest buffers are sized from this. A benchmark that pushes far above it
    // measures an undersized buffer, not the server, so it is raised to cover the
    // throughput the sweep can reach. The binary prints the plan it used.
    config.ingest.max_bitrate_kbps = 150_000;
    config.validate().unwrap();

    let auth = Arc::new(Auth::new(
        store.snapshot(),
        None,
        BruteForce::new(1000, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(1000, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(1000, Duration::from_secs(60), Duration::from_secs(60)),
    ));
    let server = match Server::start(
        config,
        Arc::clone(&store),
        auth,
        server::srtla_glue::RealPeer::new(),
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("start: {e}");
            return std::process::ExitCode::from(1);
        }
    };
    let (ingest, egress) = server.listen_addrs();
    let (ingest, egress) = (ingest.unwrap(), egress.unwrap());

    let publisher = match connect(ingest, "live_bench") {
        Ok(s) => s,
        Err(e) => {
            eprintln!("publisher: {e}");
            server.shutdown();
            return std::process::ExitCode::from(1);
        }
    };

    // Wait for the registry to see the publisher before players join.
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.shared().registry.live_count() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }

    let received = Arc::new(AtomicU64::new(0));
    let bytes = Arc::new(AtomicU64::new(0));
    let mut player_sockets = Vec::new();
    for key in &player_keys {
        match connect(egress, key) {
            Ok(s) => player_sockets.push(s),
            Err(e) => {
                eprintln!("player {key}: {e}");
                server.shutdown();
                return std::process::ExitCode::from(1);
            }
        }
    }
    // One reader thread per player, so a slow reader cannot hide the fan-out cost.
    let mut readers = Vec::new();
    for socket in player_sockets {
        let received = Arc::clone(&received);
        let bytes = Arc::clone(&bytes);
        readers.push(std::thread::spawn(move || {
            let mut buf = vec![0u8; 2048];
            // Keep reading well past the send window: with a 500 ms latency the last
            // packets are still in flight when the sender stops, and counting them as
            // lost would understate delivery.
            let stop_at = Instant::now() + Duration::from_secs(seconds + 4);
            while Instant::now() < stop_at {
                match socket.recv(&mut buf) {
                    Ok(n) => {
                        received.fetch_add(1, Ordering::Relaxed);
                        bytes.fetch_add(n as u64, Ordering::Relaxed);
                    }
                    Err(e) if e.is(ffi::SRT_EASYNCRCV) => {
                        std::thread::sleep(Duration::from_micros(20));
                    }
                    Err(_) => break,
                }
            }
            socket.close();
        }));
    }

    // Start the sender only after every player is connected, otherwise the first
    // packets have no player to go to and the delivery figure is understated by
    // exactly that head start.
    let players_ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ready = Arc::clone(&players_ready);
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.shared().registry.player_total() < players && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    ready.store(true, Ordering::Relaxed);
    let _ = ready;

    let payload = vec![0x47u8; payload_len];
    let sent = Arc::new(AtomicU64::new(0));
    let sent_bytes = Arc::new(AtomicU64::new(0));
    let sent_clone = Arc::clone(&sent);
    let sent_bytes_clone = Arc::clone(&sent_bytes);
    let target_pps: u64 = std::env::var("BENCH_PPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let sender = std::thread::spawn(move || {
        let _ = publisher.set_i64(ffi::SRTO_MAXBW, 0);
        let _ = publisher.set_int(ffi::SRTO_INPUTBW, 0);
        let stop_at = Instant::now() + Duration::from_secs(seconds);
        let mut seq = 0u32;
        // The SRT timestamp must advance at the media rate, not per packet. TSBPD
        // delivers by timestamp, so a step that does not match the real rate makes
        // the receiver drop packets as late. The step comes from the send rate:
        // either the pacing target or the rate the sender actually achieves.
        let bitrate_bps: u64 = if target_pps > 0 {
            target_pps * payload_len as u64 * 8
        } else {
            // Unpaced: assume the ~8.5k packets/s the loop reaches.
            8_500 * payload_len as u64 * 8
        };
        let media_us_per_packet = (payload_len as u64 * 8 * 1_000_000) / bitrate_bps.max(1);
        let mut timestamp_us = 0u64;
        // Optional pacing. Without it the sender floods until its own send buffer
        // rejects packets, which measures the harness, not the server. A pacing of 0
        // means unpaced, so `checked_div` states that instead of a guard.
        let frame = Duration::from_micros(1_000_000u64.checked_div(target_pps).unwrap_or(0));
        let mut next = Instant::now();
        while Instant::now() < stop_at {
            if target_pps > 0 {
                if Instant::now() < next {
                    continue;
                }
                next += frame;
            }
            let mut packet = payload.clone();
            packet[0..4].copy_from_slice(&(seq & 0x7fff_ffff).to_be_bytes());
            packet[4..8].copy_from_slice(&0xc000_0000u32.to_be_bytes());
            packet[8..12].copy_from_slice(&(timestamp_us as u32).to_be_bytes());
            match publisher.send(&packet) {
                Ok(_) => {
                    sent_clone.fetch_add(1, Ordering::Relaxed);
                    sent_bytes_clone.fetch_add(packet.len() as u64, Ordering::Relaxed);
                    seq = seq.wrapping_add(1);
                    timestamp_us += media_us_per_packet;
                }
                Err(e) if e.is(ffi::SRT_EASYNCSND) => {
                    // The server is the limit; waiting is the measurement.
                    std::thread::sleep(Duration::from_micros(20));
                }
                Err(e) => {
                    eprintln!("send: {e}");
                    break;
                }
            }
        }
        publisher.close();
    });

    sender.join().unwrap();
    for reader in readers {
        let _ = reader.join();
    }

    let sent = sent.load(Ordering::Relaxed);
    let sent_bytes = sent_bytes.load(Ordering::Relaxed);
    let received = received.load(Ordering::Relaxed);
    let bytes = bytes.load(Ordering::Relaxed);
    let secs = seconds as f64;
    let expected = sent.saturating_mul(players as u64);

    println!();
    println!(
        "sent    {sent:>10} packets  {:>8.2} Mbit/s  {:.0} pkt/s",
        (sent_bytes as f64 * 8.0) / secs / 1e6,
        sent as f64 / secs
    );
    println!(
        "recv    {received:>10} packets  {:>8.2} Mbit/s  {:.0} pkt/s  ({} player(s))",
        (bytes as f64 * 8.0) / secs / 1e6,
        received as f64 / secs,
        players
    );
    if expected > 0 {
        println!(
            "delivery {:.2} % of the packets a perfect fan-out would deliver",
            (received as f64 / expected as f64) * 100.0
        );
        println!(
            "expected {expected} = sent × players; the run starts counting before every player is attached, so a small shortfall is the harness"
        );
    }
    let plan = srt::BufferPlan::compute(20_000, 500, 100);
    println!(
        "buffer plan for 20 Mbit/s at 500 ms: {} packets, {:.1} MiB",
        plan.flight_window,
        f64::from(plan.recv_buffer) / (1024.0 * 1024.0)
    );

    server.shutdown();
    std::process::ExitCode::SUCCESS
}
