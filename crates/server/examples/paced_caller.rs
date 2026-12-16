// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! A paced SRT encoder for the interop matrix (`scripts/matrix-srtla-send.sh`).
//!
//! Connects to an SRT listener (normally the local port of `srtla_send`) with a
//! given latency and sends MPEG-TS-shaped 1316-byte packets at a given bitrate
//! for a given time. The rate is held against a deadline, not with a fixed
//! sleep, so 8 Mbit/s really is 8 Mbit/s.
//!
//! Usage: `paced_caller <port> <stream-id> <kbps> <latency-ms> <seconds>`
//!
//! Exit codes: 0 when the time ran out or the server closed the connection
//! (the matrix decides from the server's side whether that was expected),
//! 1 when the connection never came up, 2 for bad arguments.
use srt::Socket;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::time::{Duration, Instant};

const PAYLOAD: usize = 1316;

struct Args {
    port: u16,
    stream_id: String,
    kbps: u64,
    latency_ms: i32,
    seconds: u64,
}

fn parse() -> Result<Args, String> {
    let v: Vec<String> = std::env::args().skip(1).collect();
    if v.len() != 5 {
        return Err("usage: paced_caller <port> <stream-id> <kbps> <latency-ms> <seconds>".into());
    }
    let num = |i: usize, what: &str| -> Result<u64, String> {
        v[i].parse::<u64>().map_err(|e| format!("{what}: {e}"))
    };
    let kbps = num(2, "kbps")?;
    if kbps == 0 {
        return Err("kbps must be positive".into());
    }
    Ok(Args {
        port: u16::try_from(num(0, "port")?).map_err(|e| format!("port: {e}"))?,
        stream_id: v[1].clone(),
        kbps,
        latency_ms: i32::try_from(num(3, "latency")?).map_err(|e| format!("latency: {e}"))?,
        seconds: num(4, "seconds")?,
    })
}

fn connect(a: &Args) -> Result<Socket, String> {
    let socket = Socket::new().map_err(|e| format!("socket: {e}"))?;
    let set =
        |opt, val: i32, what: &str| socket.set_int(opt, val).map_err(|e| format!("{what}: {e}"));
    set(srt::ffi::SRTO_TRANSTYPE, srt::ffi::SRTT_LIVE, "transtype")?;
    set(srt::ffi::SRTO_LATENCY, a.latency_ms, "latency")?;
    socket
        .set_string(srt::ffi::SRTO_STREAMID, &a.stream_id)
        .map_err(|e| format!("streamid: {e}"))?;
    socket
        .set_bool(srt::ffi::SRTO_SNDSYN, false)
        .map_err(|e| format!("sndsyn: {e}"))?;
    socket
        .set_bool(srt::ffi::SRTO_RCVSYN, false)
        .map_err(|e| format!("rcvsyn: {e}"))?;
    let addr = SocketAddr::from(([127, 0, 0, 1], a.port));
    socket.connect(&addr).map_err(|e| format!("connect: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && socket.state() != srt::ffi::SRTS_CONNECTED {
        std::thread::sleep(Duration::from_millis(10));
    }
    if socket.state() != srt::ffi::SRTS_CONNECTED {
        return Err(format!("not connected, state {}", socket.state()));
    }
    Ok(socket)
}

fn main() -> ExitCode {
    let args = match parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let socket = match connect(&args) {
        Ok(s) => s,
        Err(e) => {
            println!("connect failed: {e}");
            return ExitCode::from(1);
        }
    };
    println!(
        "connected: {} kbit/s, latency {} ms, {} s",
        args.kbps, args.latency_ms, args.seconds
    );

    // One packet every `interval`; a late loop catches up instead of drifting.
    let interval = Duration::from_nanos(PAYLOAD as u64 * 8 * 1_000_000 / args.kbps);
    let mut packet = [0u8; PAYLOAD];
    for (i, chunk) in packet.chunks_mut(188).enumerate() {
        chunk[0] = 0x47;
        chunk[1] = (i as u8) & 0x1f;
        chunk[2] = 0x10;
    }
    let start = Instant::now();
    let end = start + Duration::from_secs(args.seconds);
    let mut next = start;
    let mut sent: u64 = 0;
    let mut outcome = "time ran out";
    while Instant::now() < end {
        let now = Instant::now();
        if now < next {
            std::thread::sleep(next - now);
            continue;
        }
        packet[3] = (sent & 0xff) as u8;
        match socket.send(&packet) {
            Ok(_) => {
                sent += 1;
                next += interval;
            }
            Err(e) if e.is(srt::ffi::SRT_EASYNCSND) => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => {
                println!("send stopped: {e}");
                outcome = "connection closed";
                break;
            }
        }
    }
    let secs = start.elapsed().as_secs_f64().max(0.001);
    println!(
        "sent {sent} packets in {secs:.1} s, {:.0} kbit/s ({outcome})",
        (sent * PAYLOAD as u64 * 8) as f64 / secs / 1000.0
    );
    let _ = socket.close();
    ExitCode::SUCCESS
}
