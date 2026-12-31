// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! The HTTP listener: accepts connections and bounds how many stay open.
//!
//! An HTTP connection takes a file descriptor of the process, and so does every
//! SRTLA group. The number of connections is therefore limited, and a connection
//! that sends no request, or does not read its response, is closed after
//! `api.idle_timeout`.

use crate::runtime::Shared;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Sleep;
use tower::Service;

/// Connections when the file limit is unknown: half of the usual 1024.
const DEFAULT_CONNECTIONS: usize = 512;

/// Pause after a failed accept, for example when no descriptor is left.
const ACCEPT_RETRY: Duration = Duration::from_secs(1);

/// The least time between two log lines about refused connections.
const REFUSED_LOG_EVERY: Duration = Duration::from_secs(60);

/// `api.max_connections`, or half of the file limit when it is 0.
fn connection_limit(configured: usize) -> usize {
    if configured > 0 {
        return configured;
    }
    std::fs::read_to_string("/proc/self/limits")
        .ok()
        .and_then(|limits| open_files_limit(&limits))
        .map_or(DEFAULT_CONNECTIONS, |files| (files / 2).max(1))
}

/// The soft limit of open files in the text of `/proc/self/limits`.
fn open_files_limit(limits: &str) -> Option<usize> {
    limits
        .lines()
        .find_map(|line| line.strip_prefix("Max open files"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// Counts open connections, in total and by address.
#[derive(Debug)]
struct Connections {
    max: usize,
    open: Mutex<Open>,
}

#[derive(Debug, Default)]
struct Open {
    total: usize,
    by_source: HashMap<IpAddr, usize>,
}

impl Connections {
    fn new(max: usize) -> Arc<Self> {
        Arc::new(Self {
            max,
            open: Mutex::default(),
        })
    }

    /// Take a slot for `source`, or `None` when the limit is reached.
    ///
    /// One address gets a quarter of the slots, so it cannot lock out everyone
    /// else. `shared_source` lifts that for an address many clients share.
    fn admit(self: &Arc<Self>, source: IpAddr, shared_source: bool) -> Option<Slot> {
        let mut open = self.open.lock();
        let of_source = open.by_source.get(&source).copied().unwrap_or(0);
        if open.total >= self.max || (!shared_source && of_source >= self.max.div_ceil(4)) {
            return None;
        }
        open.total += 1;
        open.by_source.insert(source, of_source + 1);
        Some(Slot {
            connections: Arc::clone(self),
            source,
        })
    }
}

/// One open connection; dropping it frees the slot.
#[derive(Debug)]
struct Slot {
    connections: Arc<Connections>,
    source: IpAddr,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = self.connections.open.lock();
        open.total -= 1;
        if let Some(count) = open.by_source.get_mut(&self.source) {
            *count -= 1;
            if *count == 0 {
                open.by_source.remove(&self.source);
            }
        }
    }
}

/// A connection whose writes fail once the client has taken no data for `timeout`.
///
/// Hyper has no write timeout, so a client that never reads its response would
/// keep its slot for good.
struct WriteDeadline {
    stream: TcpStream,
    timeout: Duration,
    /// Runs while a write waits for the client.
    blocked: Option<Pin<Box<Sleep>>>,
}

impl WriteDeadline {
    /// Pass on the result of a write, or fail it when it waited too long.
    fn check(
        &mut self,
        cx: &mut Context<'_>,
        written: Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        if written.is_ready() {
            self.blocked = None;
            return written;
        }
        let timeout = self.timeout;
        self.blocked
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)))
            .as_mut()
            .poll(cx)
            .map(|()| Err(io::ErrorKind::TimedOut.into()))
    }
}

impl AsyncRead for WriteDeadline {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for WriteDeadline {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.check(cx, written)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.check(cx, written)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// Serve the API on `listener` until the task is dropped.
pub async fn serve(shared: Arc<Shared>, listener: TcpListener) {
    let idle_timeout = shared.config.api.idle_timeout;
    serve_with(shared, listener, idle_timeout).await;
}

async fn serve_with(shared: Arc<Shared>, listener: TcpListener, idle_timeout: Duration) {
    let max = connection_limit(shared.config.api.max_connections);
    if let Ok(addr) = listener.local_addr() {
        tracing::info!(%addr, max_connections = max, "HTTP API listening");
    }
    let connections = Connections::new(max);
    let api_runtime = Arc::clone(&shared.api_runtime);
    let registry = Arc::clone(&shared.registry);
    let mut services =
        crate::api::router(shared).into_make_service_with_connect_info::<SocketAddr>();
    let mut builder = hyper::server::conn::http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(idle_timeout);
    let mut refused_logged: Option<Instant> = None;

    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) if is_connection_error(&e) => continue,
            Err(e) => {
                tracing::error!(error = %e, "cannot accept an HTTP connection");
                tokio::time::sleep(ACCEPT_RETRY).await;
                continue;
            }
        };
        // Behind a proxy every client has the proxy's address.
        let shared_source = peer.ip().is_loopback() || api_runtime.load().trust_forwarded_for;
        let Some(slot) = connections.admit(peer.ip(), shared_source) else {
            if refused_logged.is_none_or(|at| at.elapsed() >= REFUSED_LOG_EVERY) {
                refused_logged = Some(Instant::now());
                tracing::warn!(
                    peer = %registry.shown_ip(peer.ip()),
                    max_connections = max,
                    "refusing HTTP connections: too many are open"
                );
            }
            continue;
        };
        let service = match services.call(peer).await {
            Ok(service) => service,
            Err(never) => match never {},
        };
        let stream = WriteDeadline {
            stream,
            timeout: idle_timeout,
            blocked: None,
        };
        let connection =
            builder.serve_connection(TokioIo::new(stream), TowerToHyperService::new(service));
        tokio::spawn(async move {
            let _slot = slot;
            if let Err(e) = connection.await {
                tracing::debug!(error = %e, "HTTP connection ended");
            }
        });
    }
}

/// An accept error that concerns one client, not the listener.
fn is_connection_error(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const WAIT: Duration = Duration::from_secs(10);

    #[test]
    fn the_default_limit_is_half_of_the_file_limit() {
        let limits = "Limit                     Soft Limit           Hard Limit           Units\n\
                      Max processes             127235               127235               processes\n\
                      Max open files            1024                 524288               files\n";
        assert_eq!(open_files_limit(limits), Some(1024));
        assert_eq!(open_files_limit("Max open files unlimited"), None);
        assert_eq!(connection_limit(7), 7);
        assert!(connection_limit(0) > 0);
    }

    #[test]
    fn one_address_cannot_take_every_connection() {
        let connections = Connections::new(8);
        let [attacker, client]: [IpAddr; 2] =
            ["203.0.113.9", "198.51.100.7"].map(|ip| ip.parse().unwrap());
        let mut held: Vec<Slot> = (0..2)
            .map(|_| connections.admit(attacker, false).unwrap())
            .collect();
        assert!(connections.admit(attacker, false).is_none());
        held.push(connections.admit(client, false).unwrap());
        // An address that many clients share is bounded by the total only.
        held.extend((0..5).map(|_| connections.admit(attacker, true).unwrap()));
        assert!(connections.admit(client, true).is_none(), "the total holds");
        drop(held);
        assert!(connections.open.lock().by_source.is_empty());
        assert!(connections.admit(attacker, false).is_some());
    }

    async fn start(max: usize, idle_timeout: Duration) -> (SocketAddr, tempfile::TempDir) {
        let (router, shared, _admin, dir) = crate::api::tests::app();
        drop(router);
        let mut shared = Arc::into_inner(shared).unwrap();
        shared.config.api.max_connections = max;
        let listener = crate::api::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve_with(Arc::new(shared), listener, idle_timeout));
        (addr, dir)
    }

    /// Send a request on an open connection and read its whole response.
    async fn healthz(client: &mut TcpStream) -> String {
        client
            .write_all(b"GET /healthz HTTP/1.1\r\nhost: test\r\n\r\n")
            .await
            .unwrap();
        let mut response = String::new();
        // One read may return only a part; the body is one flat JSON object.
        while !response.ends_with('}') {
            let mut buffer = [0u8; 1024];
            let read = client.read(&mut buffer).await.unwrap();
            assert!(read > 0, "closed after {response:?}");
            response.push_str(std::str::from_utf8(&buffer[..read]).unwrap());
        }
        response
    }

    /// Wait until the server closed the connection.
    async fn closed(client: &mut TcpStream) -> bool {
        let mut buffer = [0u8; 1024];
        let read = async {
            loop {
                match client.read(&mut buffer).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        };
        tokio::time::timeout(WAIT, read).await.is_ok()
    }

    #[tokio::test]
    async fn idle_connections_are_closed_before_and_after_a_request() {
        let (addr, _dir) = start(8, Duration::from_millis(300)).await;
        let mut silent = TcpStream::connect(addr).await.unwrap();
        let mut used = TcpStream::connect(addr).await.unwrap();
        for _ in 0..2 {
            assert!(healthz(&mut used).await.starts_with("HTTP/1.1 200"));
        }
        assert!(closed(&mut silent).await);
        assert!(closed(&mut used).await);
    }

    #[tokio::test]
    async fn a_connection_beyond_the_limit_is_closed_and_a_freed_slot_is_reused() {
        let (addr, _dir) = start(1, WAIT * 2).await;
        let mut first = TcpStream::connect(addr).await.unwrap();
        assert!(healthz(&mut first).await.starts_with("HTTP/1.1 200"));
        assert!(closed(&mut TcpStream::connect(addr).await.unwrap()).await);
        assert!(healthz(&mut first).await.starts_with("HTTP/1.1 200"));
        drop(first);
        let deadline = Instant::now() + WAIT;
        loop {
            let mut next = TcpStream::connect(addr).await.unwrap();
            let request = b"GET /healthz HTTP/1.1\r\nhost: test\r\n\r\n";
            let mut byte = [0u8; 1];
            if next.write_all(request).await.is_ok() && next.read_exact(&mut byte).await.is_ok() {
                break;
            }
            assert!(Instant::now() < deadline, "the slot was never freed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn a_client_that_never_reads_its_responses_loses_the_slot() {
        let (addr, _dir) = start(1, Duration::from_millis(300)).await;
        let mut stuck = TcpStream::connect(addr).await.unwrap();
        // Requests without reading, until neither side can write any more.
        let requests = b"GET /metrics HTTP/1.1\r\nhost: test\r\n\r\n".repeat(1000);
        let send = async { while stuck.write_all(&requests).await.is_ok() {} };
        let _ = tokio::time::timeout(Duration::from_secs(3), send).await;
        let deadline = Instant::now() + WAIT;
        loop {
            let mut next = TcpStream::connect(addr).await.unwrap();
            let request = b"GET /healthz HTTP/1.1\r\nhost: test\r\n\r\n";
            let mut byte = [0u8; 1];
            if next.write_all(request).await.is_ok() && next.read_exact(&mut byte).await.is_ok() {
                break;
            }
            assert!(Instant::now() < deadline, "the slot was never freed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        drop(stuck);
    }
}
