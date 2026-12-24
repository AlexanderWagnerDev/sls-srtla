// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! HTTP load for the statistics endpoints, driven by `scripts/bench-stats.py`.
//!
//! Open loop: every connection sends on a fixed schedule, and a latency is
//! measured from the moment the request was *due*, not from the moment it went
//! out. A server that stalls therefore shows the stall in the percentiles
//! instead of silently slowing the generator down. With a rate of 0 the
//! connections send back to back, which measures the sustainable maximum.
//!
//! Usage: `stats_load <addr> <connections> <requests/s, 0 = max> <seconds>
//! <path> [<path> ...]`. The connections take the paths in turn. A bearer token
//! for `/api/v1` paths is read from `STATS_LOAD_TOKEN`.
//!
//! Prints one JSON object.

use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;

/// What one connection saw.
#[derive(Default)]
struct Seen {
    latencies_us: Vec<u32>,
    due: u64,
    ok: u64,
    limited: u64,
    other_status: u64,
    transport_errors: u64,
    /// Due, but not sent because the server was too far behind.
    unsent: u64,
    body_bytes: u64,
}

struct Plan {
    addr: SocketAddr,
    /// Time between two requests of one connection; zero sends back to back.
    interval: Duration,
    start: Instant,
    end: Instant,
}

/// Status and body length of the response at the start of `buf`, once complete:
/// `(status, body length)`.
fn parse(buf: &[u8]) -> Option<(u16, usize)> {
    let head = buf.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let text = std::str::from_utf8(&buf[..head]).ok()?;
    let status = text.get(9..12)?.parse().ok()?;
    let body: usize = text.split("\r\n").find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse().ok())?
    })?;
    (buf.len() >= head + body).then_some((status, body))
}

async fn exchange(
    stream: &TcpStream,
    request: &[u8],
    buf: &mut Vec<u8>,
) -> std::io::Result<(u16, usize)> {
    let mut sent = 0;
    while sent < request.len() {
        stream.writable().await?;
        match stream.try_write(&request[sent..]) {
            Ok(n) => sent += n,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
    }
    buf.clear();
    let mut chunk = [0u8; 8192];
    loop {
        stream.readable().await?;
        match stream.try_read(&mut chunk) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some((status, body)) = parse(buf) {
                    return Ok((status, body));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
    }
}

async fn connection(plan: Arc<Plan>, request: Vec<u8>, offset: Duration) -> Seen {
    let mut seen = Seen::default();
    let mut buf = Vec::with_capacity(16 * 1024);
    let mut stream = None;
    let mut due = plan.start + offset;
    while due < plan.end {
        if plan.interval.is_zero() {
            due = Instant::now();
            if due >= plan.end {
                break;
            }
        } else {
            tokio::time::sleep_until(due.into()).await;
        }
        // A server that is far behind must not keep the generator running.
        if Instant::now() > plan.end + Duration::from_secs(2) {
            let left = (plan.end - due).as_secs_f64() / plan.interval.as_secs_f64();
            seen.unsent = left.ceil() as u64;
            seen.due += seen.unsent;
            break;
        }
        seen.due += 1;
        if stream.is_none() {
            stream = TcpStream::connect(plan.addr).await.ok();
        }
        let result = match &stream {
            Some(s) => {
                let limit = plan.end + Duration::from_secs(10);
                tokio::time::timeout_at(limit.into(), exchange(s, &request, &mut buf))
                    .await
                    .unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
            }
            None => Err(std::io::ErrorKind::NotConnected.into()),
        };
        match result {
            Ok((status, body)) => match status {
                200 => {
                    seen.ok += 1;
                    seen.body_bytes += body as u64;
                    let us = due.elapsed().as_micros();
                    seen.latencies_us
                        .push(u32::try_from(us).unwrap_or(u32::MAX));
                }
                429 => seen.limited += 1,
                _ => seen.other_status += 1,
            },
            Err(_) => {
                seen.transport_errors += 1;
                stream = None;
                if plan.interval.is_zero() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        }
        due += plan.interval;
    }
    seen
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let parsed = (|| {
        let addr: SocketAddr = args.first()?.parse().ok()?;
        let connections: u32 = args.get(1)?.parse().ok().filter(|n| *n > 0)?;
        let rate: f64 = args.get(2)?.parse().ok().filter(|r| *r >= 0.0)?;
        let seconds: f64 = args.get(3)?.parse().ok().filter(|s| *s > 0.0)?;
        let paths = args.get(4..).filter(|p| !p.is_empty())?;
        Some((addr, connections, rate, seconds, paths))
    })();
    let Some((addr, connections, rate, seconds, paths)) = parsed else {
        eprintln!("usage: stats_load <addr> <connections> <requests/s> <seconds> <path>...");
        return ExitCode::from(2);
    };
    let auth = std::env::var("STATS_LOAD_TOKEN")
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("stats_load: {e}");
            return ExitCode::from(1);
        }
    };
    let interval = if rate > 0.0 {
        Duration::from_secs_f64(f64::from(connections) / rate)
    } else {
        Duration::ZERO
    };
    // The schedule starts late enough for every task to exist.
    let start = Instant::now() + Duration::from_millis(200);
    let plan = Arc::new(Plan {
        addr,
        interval,
        start,
        end: start + Duration::from_secs_f64(seconds),
    });
    let mut total = Seen::default();
    runtime.block_on(async {
        let mut tasks = Vec::new();
        for i in 0..connections {
            let path = &paths[i as usize % paths.len()];
            let request = format!("GET {path} HTTP/1.1\r\nHost: bench\r\n{auth}\r\n");
            let offset = interval.mul_f64(f64::from(i) / f64::from(connections));
            tasks.push(tokio::spawn(connection(
                Arc::clone(&plan),
                request.into_bytes(),
                offset,
            )));
        }
        for task in tasks {
            if let Ok(seen) = task.await {
                total.latencies_us.extend(seen.latencies_us);
                total.due += seen.due;
                total.ok += seen.ok;
                total.limited += seen.limited;
                total.other_status += seen.other_status;
                total.transport_errors += seen.transport_errors;
                total.unsent += seen.unsent;
                total.body_bytes += seen.body_bytes;
            }
        }
    });

    total.latencies_us.sort_unstable();
    let at = |q: f64| {
        let last = total.latencies_us.len().saturating_sub(1);
        let index = (last as f64 * q).round() as usize;
        total
            .latencies_us
            .get(index)
            .map(|us| f64::from(*us) / 1000.0)
    };
    // Requests that were answered late still count, over the time they took.
    let took = start.elapsed().as_secs_f64().max(seconds);
    println!(
        "{}",
        serde_json::json!({
            "connections": connections,
            "offered_rps": rate,
            "due": total.due,
            "ok": total.ok,
            "ok_rps": total.ok as f64 / took,
            "status_429": total.limited,
            "status_other": total.other_status,
            "transport_errors": total.transport_errors,
            "unsent": total.unsent,
            "body_bytes_avg": total.body_bytes.checked_div(total.ok),
            "min_ms": at(0.0), "p50_ms": at(0.5), "p95_ms": at(0.95),
            "p99_ms": at(0.99), "max_ms": at(1.0),
        })
    );
    ExitCode::SUCCESS
}
