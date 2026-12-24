// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! Publishers and players for `scripts/bench-stats.py`: many plain SRT and
//! bonded SRTLA streams at once, with what arrives at the players measured.
//!
//! Every message carries its sequence number and send time, so the players
//! report lost messages, order and the latency from publisher to player. Loss
//! and reordering are injected by a UDP relay in front of the server; a bonded
//! publisher sends through the same relay over two registered links.
//!
//! Usage: `media_load <ingest> <egress> <srtla> <seconds> <players per stream>
//! <loss %> <reorder %> <churn streams> <spec>...` with one spec per stream:
//! `srt:<publisher key>:<player key>:<kbit/s>` or `srtla:…`. The last `churn`
//! streams connect, run for a second, disconnect and start again.
//!
//! Prints `ready` once every steady stream is connected. Runs for `seconds`, or
//! until stdin is closed, then prints one JSON object.

use srt::{Epoll, Socket, Stats, ffi};
use srtla::packet;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

const PAYLOAD: usize = 1316;
const LATENCY_MS: i32 = 200;
const DRAIN: Duration = Duration::from_secs(1);

#[derive(Clone)]
struct Spec {
    bonded: bool,
    publisher: String,
    player: String,
    kbps: u64,
}

#[derive(Clone)]
struct Setup {
    ingest: SocketAddr,
    egress: SocketAddr,
    srtla: SocketAddr,
    seconds: u64,
    players: usize,
    loss: f64,
    reorder: f64,
}

fn parse_spec(text: &str) -> Option<Spec> {
    let mut parts = text.split(':');
    let bonded = match parts.next()? {
        "srt" => false,
        "srtla" => true,
        _ => return None,
    };
    Some(Spec {
        bonded,
        publisher: parts.next()?.to_string(),
        player: parts.next()?.to_string(),
        kbps: parts.next()?.parse().ok().filter(|k| *k > 0)?,
    })
}

fn connect(addr: SocketAddr, streamid: &str) -> Result<Socket, String> {
    let s = Socket::new().map_err(|e| e.to_string())?;
    let set = |opt, v: i32| s.set_int(opt, v).map_err(|e| e.to_string());
    set(ffi::SRTO_TRANSTYPE, ffi::SRTT_LIVE)?;
    set(ffi::SRTO_LATENCY, LATENCY_MS)?;
    s.set_string(ffi::SRTO_STREAMID, streamid)
        .map_err(|e| e.to_string())?;
    s.set_bool(ffi::SRTO_SNDSYN, false)
        .map_err(|e| e.to_string())?;
    s.set_bool(ffi::SRTO_RCVSYN, false)
        .map_err(|e| e.to_string())?;
    s.connect(&addr).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match s.state() {
            ffi::SRTS_CONNECTED => return Ok(s),
            ffi::SRTS_BROKEN | ffi::SRTS_CLOSED => return Err("rejected".into()),
            _ => std::thread::sleep(Duration::from_millis(1)),
        }
    }
    Err("connect timed out".into())
}

/// A small deterministic generator, so every run injects the same pattern.
struct Dice(u64);

impl Dice {
    fn hit(&mut self, percent: f64) -> bool {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % 100_000) as f64 / 1000.0 < percent
    }
}

async fn register(links: &[UdpSocket]) -> std::io::Result<()> {
    let mut reply = [0u8; 2048];
    let mut id = [0u8; packet::ID_LEN];
    id[..8].copy_from_slice(&links[0].local_addr()?.port().to_be_bytes().repeat(4));
    let wait = Duration::from_millis(700);
    // The server limits registrations per source address, so many streams at
    // once have to ask again.
    loop {
        links[0]
            .send(&packet::reg1(&id, &[7; packet::ID_LEN]))
            .await?;
        if let Ok(n) = tokio::time::timeout(wait, links[0].recv(&mut reply)).await
            && n? == packet::REG_LEN
        {
            break;
        }
    }
    for link in links {
        loop {
            link.send(&reply[..packet::REG_LEN]).await?;
            let mut answer = [0u8; 2048];
            if let Ok(n) = tokio::time::timeout(wait, link.recv(&mut answer)).await
                && answer[..n?] == packet::REG3
            {
                break;
            }
        }
    }
    Ok(())
}

/// Forward between the publisher and the server, impairing media on the way in.
async fn relay(
    public: UdpSocket,
    links: Vec<UdpSocket>,
    bonded: bool,
    setup: Setup,
) -> std::io::Result<()> {
    let mut dice = Dice(0x9e37_79b9_7f4a_7c15 ^ u64::from(public.local_addr()?.port()));
    let (mut inbound, mut back, mut other) = ([0u8; 2048], [0u8; 2048], [0u8; 2048]);
    let mut client = None;
    let mut held: Option<Vec<u8>> = None;
    let mut next_link = 0;
    let mut keepalive = tokio::time::interval(Duration::from_secs(1));
    let second = links.last().unwrap_or(&links[0]);
    loop {
        tokio::select! {
            r = public.recv_from(&mut inbound) => {
                let (n, from) = r?;
                client = Some(from);
                let data = &inbound[..n];
                if !matches!(packet::classify(data), packet::Datagram::SrtData(_)) {
                    let _ = links[0].send(data).await;
                    continue;
                }
                if dice.hit(setup.loss) {
                    continue;
                }
                if held.is_none() && dice.hit(setup.reorder) {
                    held = Some(data.to_vec());
                    continue;
                }
                next_link = (next_link + 1) % links.len();
                let _ = links[next_link].send(data).await;
                if let Some(late) = held.take() {
                    let _ = links[next_link].send(&late).await;
                }
            }
            // The receiver fans SRT control out to every link; one copy is enough.
            r = links[0].recv(&mut back) => {
                if let (Ok(n), Some(client)) = (r, client)
                    && matches!(packet::classify(&back[..n]),
                        packet::Datagram::SrtControl(_) | packet::Datagram::SrtData(_))
                {
                    let _ = public.send_to(&back[..n], client).await;
                }
            }
            _ = second.recv(&mut other), if links.len() > 1 => {}
            _ = keepalive.tick(), if bonded => {
                for link in &links {
                    let _ = link.send(&packet::keepalive_bare()).await;
                }
            }
        }
    }
}

/// The address the publisher of `spec` connects to: the server itself, or a
/// relay started on `rt`.
fn entry(rt: &tokio::runtime::Runtime, setup: &Setup, spec: &Spec) -> Result<SocketAddr, String> {
    if !spec.bonded && setup.loss == 0.0 && setup.reorder == 0.0 {
        return Ok(setup.ingest);
    }
    rt.block_on(async {
        let loopback = SocketAddr::from(([127, 0, 0, 1], 0));
        let public = UdpSocket::bind(loopback).await?;
        let addr = public.local_addr()?;
        let target = if spec.bonded {
            setup.srtla
        } else {
            setup.ingest
        };
        let mut links = Vec::new();
        for _ in 0..if spec.bonded { 2 } else { 1 } {
            let link = UdpSocket::bind(loopback).await?;
            link.connect(target).await?;
            links.push(link);
        }
        if spec.bonded {
            register(&links).await?;
        }
        tokio::spawn(relay(public, links, spec.bonded, setup.clone()));
        Ok(addr)
    })
    .map_err(|e: std::io::Error| e.to_string())
}

struct Publisher {
    socket: Socket,
    interval: Duration,
    next: Instant,
    sequence: u32,
    connected: bool,
}

/// Send what is due on every publisher until `stop`.
fn publish(mut publishers: Vec<Publisher>, epoch: Instant, stop: &AtomicBool) -> Vec<Publisher> {
    let mut message = [0x47u8; PAYLOAD];
    while !stop.load(Ordering::Relaxed) {
        for p in publishers.iter_mut().filter(|p| p.connected) {
            while p.next <= Instant::now() {
                message[..4].copy_from_slice(&p.sequence.to_be_bytes());
                let at = epoch.elapsed().as_micros() as u64;
                message[4..12].copy_from_slice(&at.to_be_bytes());
                match p.socket.send(&message) {
                    Ok(_) => {}
                    Err(e) if e.is(ffi::SRT_EASYNCSND) => break,
                    Err(_) => {
                        p.connected = false;
                        break;
                    }
                }
                p.sequence += 1;
                p.next += p.interval;
            }
        }
        std::thread::sleep(Duration::from_micros(300));
    }
    publishers
}

struct Player {
    /// Index of its publisher.
    publisher: usize,
    socket: Socket,
    next: Option<u32>,
    received: u64,
    missing: u64,
    disordered: u64,
    connected: bool,
    seconds: Vec<u32>,
}

impl Player {
    /// Count one message that arrived `now`, in the given second of the run, and
    /// return its latency.
    fn record(&mut self, message: &[u8], now: u64, second: Option<usize>) -> u32 {
        let mut head = [0u8; 12];
        head.copy_from_slice(&message[..12]);
        let [s0, s1, s2, s3, at @ ..] = head;
        let sequence = u32::from_be_bytes([s0, s1, s2, s3]);
        self.received += 1;
        match self.next {
            Some(next) if sequence < next => self.disordered += 1,
            Some(next) => self.missing += u64::from(sequence - next),
            // Every player is connected before the first message is sent.
            None => self.missing += u64::from(sequence),
        }
        self.next = Some(sequence.max(self.next.unwrap_or(0)) + 1);
        if let Some(second) = second {
            if self.seconds.len() <= second {
                self.seconds.resize(second + 1, 0);
            }
            self.seconds[second] += 1;
        }
        u32::try_from(now.saturating_sub(u64::from_be_bytes(at))).unwrap_or(u32::MAX)
    }
}

/// Read every player until `stop`; the latencies are in microseconds.
fn play(
    mut players: Vec<Player>,
    epoch: Instant,
    seconds: u64,
    stop: &AtomicBool,
) -> (Vec<Player>, Vec<u32>, i64) {
    let mut latencies = Vec::new();
    let mut buffered_max = 0;
    let Ok(epoll) = Epoll::new() else {
        return (players, latencies, 0);
    };
    let mut by_fd = HashMap::new();
    for (i, p) in players.iter().enumerate() {
        let _ = epoll.add(&p.socket, ffi::SRT_EPOLL_IN | ffi::SRT_EPOLL_ERR);
        by_fd.insert(p.socket.as_raw(), i);
    }
    let started = Instant::now();
    let mut events = Vec::with_capacity(256);
    let mut buf = [0u8; 2048];
    while !stop.load(Ordering::Relaxed) {
        if epoll.wait(100, &mut events).is_err() {
            continue;
        }
        for event in &events {
            let Some(p) = by_fd.get(&event.socket).and_then(|i| players.get_mut(*i)) else {
                continue;
            };
            loop {
                match p.socket.recv(&mut buf) {
                    Ok(n) if n == PAYLOAD => {
                        let now = epoch.elapsed().as_micros() as u64;
                        let second = started.elapsed().as_secs();
                        let second = (second < seconds).then_some(second as usize);
                        latencies.push(p.record(&buf, now, second));
                    }
                    Ok(_) => break,
                    Err(e) if e.is(ffi::SRT_EASYNCRCV) => {
                        if !p.socket.is_connected() {
                            p.connected = false;
                            let _ = epoll.remove(&p.socket);
                        }
                        break;
                    }
                    Err(_) => {
                        p.connected = false;
                        let _ = epoll.remove(&p.socket);
                        break;
                    }
                }
            }
        }
        if let Some(stats) = players.first().and_then(|p| p.socket.stats().ok()) {
            buffered_max = buffered_max.max(stats.ms_rcv_buf);
        }
    }
    (players, latencies, buffered_max)
}

/// Connect, stream for a second, disconnect, repeat. Returns the times in
/// microseconds until the publisher and the first media at the player.
fn churn(
    setup: &Setup,
    addr: SocketAddr,
    spec: &Spec,
    stop: &AtomicBool,
) -> (Vec<u32>, Vec<u32>, u64) {
    let (mut connects, mut medias, mut failures) = (Vec::new(), Vec::new(), 0);
    let interval = interval(spec.kbps);
    let mut buf = [0u8; 2048];
    while !stop.load(Ordering::Relaxed) {
        let begun = Instant::now();
        let Ok(publisher) = connect(addr, &spec.publisher) else {
            failures += 1;
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        connects.push(begun.elapsed().as_micros() as u32);
        let mut player = None;
        let mut first = None;
        let mut next = Instant::now();
        while begun.elapsed() < Duration::from_millis(1500) && !stop.load(Ordering::Relaxed) {
            if player.is_none() {
                player = connect(setup.egress, &spec.player).ok();
            }
            while next <= Instant::now() {
                let _ = publisher.send(&[0x47u8; PAYLOAD]);
                next += interval;
            }
            if let Some(p) = &player {
                while p.recv(&mut buf).is_ok_and(|n| n > 0) {
                    first.get_or_insert_with(|| begun.elapsed().as_micros() as u32);
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        match first {
            Some(us) => medias.push(us),
            None if stop.load(Ordering::Relaxed) => {}
            None => failures += 1,
        }
        publisher.close();
        if let Some(p) = player {
            p.close();
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    (connects, medias, failures)
}

fn interval(kbps: u64) -> Duration {
    Duration::from_nanos(PAYLOAD as u64 * 8 * 1_000_000 / kbps)
}

/// `q` of the sorted values, in milliseconds.
fn quantile(sorted: &[u32], q: f64) -> Option<f64> {
    let index = (sorted.len().saturating_sub(1) as f64 * q).round() as usize;
    sorted.get(index).map(|us| f64::from(*us) / 1000.0)
}

/// Mean over the players of how much the messages per second vary, in percent.
fn rate_variation(players: &[Player]) -> f64 {
    let mut sum = 0.0;
    let mut counted = 0u32;
    for p in players {
        // The first and the last second are partial.
        let inner = p.seconds.get(1..p.seconds.len().saturating_sub(1));
        let Some(inner) = inner.filter(|s| s.len() > 1) else {
            continue;
        };
        let mean = inner.iter().map(|v| f64::from(*v)).sum::<f64>() / inner.len() as f64;
        let var = inner
            .iter()
            .map(|v| (f64::from(*v) - mean).powi(2))
            .sum::<f64>()
            / inner.len() as f64;
        if mean > 0.0 {
            sum += var.sqrt() / mean * 100.0;
            counted += 1;
        }
    }
    sum / f64::from(counted.max(1))
}

fn run(setup: &Setup, specs: &[Spec], churned: usize) -> Result<serde_json::Value, String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let (steady, churning) = specs.split_at(specs.len() - churned);
    let epoch = Instant::now();
    let mut publishers = Vec::new();
    let mut players = Vec::new();
    for spec in steady {
        let addr = entry(&rt, setup, spec)?;
        let socket =
            connect(addr, &spec.publisher).map_err(|e| format!("{}: {e}", spec.publisher))?;
        publishers.push(Publisher {
            socket,
            interval: interval(spec.kbps),
            next: Instant::now(),
            sequence: 0,
            connected: true,
        });
        // The player is refused until the server has registered the publisher.
        let deadline = Instant::now() + Duration::from_secs(5);
        for _ in 0..setup.players {
            let socket = loop {
                match connect(setup.egress, &spec.player) {
                    Ok(s) => break s,
                    Err(e) if Instant::now() > deadline => {
                        return Err(format!("{}: {e}", spec.player));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            };
            players.push(Player {
                publisher: publishers.len() - 1,
                socket,
                next: None,
                received: 0,
                missing: 0,
                disordered: 0,
                connected: true,
                seconds: Vec::new(),
            });
        }
    }
    let mut churn_specs = Vec::new();
    for spec in churning {
        churn_specs.push((entry(&rt, setup, spec)?, spec.clone()));
    }

    println!("ready");
    let now = Instant::now();
    for p in &mut publishers {
        p.next = now;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let drained = Arc::new(AtomicBool::new(false));
    let seconds = setup.seconds;
    let publishing = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || publish(publishers, epoch, &stop))
    };
    let playing = {
        let drained = Arc::clone(&drained);
        std::thread::spawn(move || play(players, epoch, seconds, &drained))
    };
    let churners: Vec<_> = churn_specs
        .into_iter()
        .map(|(addr, spec)| {
            let (setup, stop) = (setup.clone(), Arc::clone(&stop));
            std::thread::spawn(move || churn(&setup, addr, &spec, &stop))
        })
        .collect();
    let (closed, wait) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        let _ = closed.send(());
    });
    let _ = wait.recv_timeout(Duration::from_secs(seconds));
    let ran = now.elapsed().as_secs_f64();
    stop.store(true, Ordering::Relaxed);

    let publishers = publishing.join().map_err(|_| "publisher thread died")?;
    // What is still in the buffers arrives within the two configured latencies.
    std::thread::sleep(DRAIN);
    drained.store(true, Ordering::Relaxed);
    let (mut players, mut latencies, buffered_max) =
        playing.join().map_err(|_| "player thread died")?;
    let (mut connects, mut medias, mut churn_failures) = (Vec::new(), Vec::new(), 0);
    for churner in churners {
        let (c, m, f) = churner.join().map_err(|_| "churn thread died")?;
        connects.extend(c);
        medias.extend(m);
        churn_failures += f;
    }
    // Nothing follows the last message, so a loss at the end leaves no gap.
    for p in &mut players {
        let sent = publishers.get(p.publisher).map_or(0, |p| p.sequence);
        p.missing += u64::from(sent.saturating_sub(p.next.unwrap_or(0)));
    }
    latencies.sort_unstable();
    connects.sort_unstable();
    medias.sort_unstable();

    let sum = |stats: &[Stats], pick: fn(&Stats) -> i64| stats.iter().map(pick).sum::<i64>();
    let sent: Vec<Stats> = publishers
        .iter()
        .filter_map(|p| p.socket.stats().ok())
        .collect();
    let got: Vec<Stats> = players
        .iter()
        .filter_map(|p| p.socket.stats().ok())
        .collect();
    let received: u64 = players.iter().map(|p| p.received).sum();
    Ok(serde_json::json!({
        "publishers": publishers.len(),
        "players": players.len(),
        "publisher_disconnects": publishers.iter().filter(|p| !p.connected).count(),
        "player_disconnects": players.iter().filter(|p| !p.connected).count(),
        "sent": publishers.iter().map(|p| u64::from(p.sequence)).sum::<u64>(),
        "received": received,
        "received_mbps": received as f64 * PAYLOAD as f64 * 8.0 / ran / 1e6,
        "missing": players.iter().map(|p| p.missing).sum::<u64>(),
        "disordered": players.iter().map(|p| p.disordered).sum::<u64>(),
        "publisher_retransmits": sum(&sent, |s| s.pkt_retrans_total),
        "player_loss": sum(&got, |s| s.pkt_rcv_loss_total),
        "player_drops": sum(&got, |s| s.pkt_rcv_drop_total),
        "player_buffer_max_ms": buffered_max,
        "rate_variation_pct": rate_variation(&players),
        "latency_p50_ms": quantile(&latencies, 0.5),
        "latency_p99_ms": quantile(&latencies, 0.99),
        "latency_p999_ms": quantile(&latencies, 0.999),
        "latency_max_ms": quantile(&latencies, 1.0),
        "churn_cycles": medias.len(),
        "churn_failures": churn_failures,
        "churn_connect_p50_ms": quantile(&connects, 0.5),
        "churn_connect_max_ms": quantile(&connects, 1.0),
        "churn_media_p50_ms": quantile(&medias, 0.5),
        "churn_media_max_ms": quantile(&medias, 1.0),
    }))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let parsed = (|| {
        let percent = |i: usize| {
            args.get(i)?
                .parse()
                .ok()
                .filter(|v| (0.0..100.0).contains(v))
        };
        let setup = Setup {
            ingest: args.first()?.parse().ok()?,
            egress: args.get(1)?.parse().ok()?,
            srtla: args.get(2)?.parse().ok()?,
            seconds: args.get(3)?.parse().ok().filter(|s| *s > 0)?,
            players: args.get(4)?.parse().ok()?,
            loss: percent(5)?,
            reorder: percent(6)?,
        };
        let churned: usize = args.get(7)?.parse().ok()?;
        let specs = args
            .get(8..)?
            .iter()
            .map(|s| parse_spec(s))
            .collect::<Option<Vec<_>>>()?;
        (churned <= specs.len()).then_some((setup, specs, churned))
    })();
    let Some((setup, specs, churned)) = parsed else {
        eprintln!(
            "usage: media_load <ingest> <egress> <srtla> <seconds> <players> <loss %> \
             <reorder %> <churn> <srt|srtla>:<publisher key>:<player key>:<kbit/s>..."
        );
        return ExitCode::from(2);
    };
    match run(&setup, &specs, churned) {
        Ok(report) => {
            println!("{report}");
            // libsrt's cleanup would wait for every lingering socket.
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("media_load: {e}");
            ExitCode::from(1)
        }
    }
}
