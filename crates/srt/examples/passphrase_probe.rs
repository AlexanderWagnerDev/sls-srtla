// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! Probe: can a listener without a passphrase accept a caller that sends one,
//! and does a listener-wide passphrase reject wrong/none? This decides whether
//! per-stream passphrases are implementable with vanilla libsrt.
use srt::{AddrStorage, Listener, LiveOptions};
use std::time::{Duration, Instant};

fn free_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn try_connect(addr: std::net::SocketAddr, pass: Option<&str>) -> Result<(), String> {
    let s = srt::Socket::new().map_err(|e| e.to_string())?;
    s.set_int(srt::ffi::SRTO_TRANSTYPE, srt::ffi::SRTT_LIVE)
        .map_err(|e| e.to_string())?;
    s.set_int(srt::ffi::SRTO_RCVLATENCY, 200)
        .map_err(|e| e.to_string())?;
    if let Some(p) = pass {
        s.set_string(srt::ffi::SRTO_PASSPHRASE, p)
            .map_err(|e| e.to_string())?;
        s.set_int(srt::ffi::SRTO_PBKEYLEN, 32)
            .map_err(|e| e.to_string())?;
    }
    s.set_string(srt::ffi::SRTO_STREAMID, "live_probe")
        .map_err(|e| e.to_string())?;
    s.set_bool(srt::ffi::SRTO_SNDSYN, false)
        .map_err(|e| e.to_string())?;
    s.set_bool(srt::ffi::SRTO_RCVSYN, false)
        .map_err(|e| e.to_string())?;
    let storage = AddrStorage::new(&addr);
    let rc = unsafe { srt::ffi::srt_connect(s.as_raw(), storage.as_ptr(), storage.len()) };
    if rc != 0 {
        return Err(format!("connect rc={rc}"));
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match s.state() {
            srt::ffi::SRTS_CONNECTED => return Ok(()),
            srt::ffi::SRTS_BROKEN | srt::ffi::SRTS_CLOSED => return Err("broken".into()),
            _ => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    Err(format!("timeout, state {}", s.state()))
}

fn run(label: &str, listener_pass: Option<&str>, caller_pass: Option<&str>) {
    let addr: std::net::SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let mut opts = LiveOptions::default();
    opts.latency_ms = 200;
    opts.peer_latency_ms = 200;
    opts.passphrase = listener_pass.map(str::to_string);
    let mut listener = Listener::builder().unwrap();
    opts.apply_listener(listener.socket()).unwrap();
    listener.bind_addr_deferred(&addr).unwrap();
    listener
        .set_hook(std::sync::Arc::new(|_| srt::Decision::Accept))
        .unwrap();
    listener.listen(16).unwrap();
    let result = try_connect(addr, caller_pass);
    println!(
        "{label}: listener_pass={:?} caller_pass={:?} -> {:?}",
        listener_pass, caller_pass, result
    );
    drop(listener);
}

fn main() {
    run("A no-pass listener, no-pass caller", None, None);
    run(
        "B no-pass listener, caller WITH pass",
        None,
        Some("secret123"),
    );
    run(
        "C pass listener, correct caller",
        Some("secret123"),
        Some("secret123"),
    );
    run(
        "D pass listener, wrong caller",
        Some("secret123"),
        Some("wrongpass1"),
    );
    run(
        "E pass listener, caller with NO pass",
        Some("secret123"),
        None,
    );
}
