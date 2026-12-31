// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! Webhook delivery: the thread that actually sends events.
//!
//! The signing and retry policy live in [`crate::webhooks`]; this module runs them.
//! One OS thread owns the queue so an unreachable endpoint can only delay webhooks,
//! never the media path or an API response. The queue is bounded: when it is full,
//! events are dropped and counted, because a stuck endpoint must not grow the
//! process.
//!
//! Delivery uses `hyper` with a hard timeout. TLS is deliberately absent: rustls
//! would add a large dependency tree for a diagnostic channel, and the deployment
//! guide says to point webhooks at a local relay when TLS is required. A webhook
//! URL must therefore be `http://` unless the build enables the `tls` feature,
//! which is not implemented â€” the API rejects `https://` with a clear message
//! rather than silently never delivering.

use crate::db::Store;
use crate::webhooks::{self, Delivery, Event};
use crossbeam_channel::{Receiver, Sender, TrySendError};
use http_body_util::Full;
use hyper::Request;
use hyper::body::Bytes;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Counters for `/metrics`.
#[derive(Debug, Default)]
pub struct WebhookCounters {
    pub queued: AtomicU64,
    pub delivered: AtomicU64,
    pub failed: AtomicU64,
    pub dropped: AtomicU64,
}

impl WebhookCounters {
    #[must_use]
    pub fn snapshot(&self) -> (u64, u64, u64, u64) {
        (
            self.queued.load(Ordering::Relaxed),
            self.delivered.load(Ordering::Relaxed),
            self.failed.load(Ordering::Relaxed),
            self.dropped.load(Ordering::Relaxed),
        )
    }
}

/// Handle the server keeps to publish events.
#[derive(Debug)]
pub struct WebhookHandle {
    tx: Sender<Delivery>,
    counters: Arc<WebhookCounters>,
    stop: Arc<AtomicBool>,
    /// Taken by the first `shutdown`; the handle is shared, so it may be
    /// called through any of its `Arc`s.
    thread: parking_lot::Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl WebhookHandle {
    /// Queue one event for every subscription that wants it.
    ///
    /// Never blocks and never fails the caller: a webhook is a notification, not a
    /// transaction.
    pub fn publish(&self, store: &crate::db::Store, event: Event) {
        let kind = webhooks::EventKind::parse(&event.event);
        let Some(kind) = kind else {
            return;
        };
        let subscriptions = store.webhooks_for(kind);
        if subscriptions.is_empty() {
            return;
        }
        let body = match serde_json::to_vec(&event) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(error = %e, "cannot serialise a webhook event");
                return;
            }
        };
        for (subscription_id, url, secret) in subscriptions {
            let delivery = Delivery {
                subscription_id,
                event: event.clone(),
                body: body.clone(),
                url,
                secret,
                attempts: 0,
            };
            self.counters.queued.fetch_add(1, Ordering::Relaxed);
            match self.tx.try_send(delivery) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    self.counters.dropped.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!("webhook queue full; dropping an event");
                }
                Err(TrySendError::Disconnected(_)) => return,
            }
        }
    }

    /// Counters for metrics.
    #[must_use]
    pub fn counters(&self) -> Arc<WebhookCounters> {
        Arc::clone(&self.counters)
    }

    /// Stop the delivery thread, draining what is already queued.
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
        // The worker delivers what is queued, for at most `SHUTDOWN_DRAIN`,
        // then returns.
        let thread = self.thread.lock().take();
        if let Some(thread) = thread {
            let _ = thread.join();
        }
    }
}

/// Start the delivery thread.
///
/// # Errors
/// Fails when the thread cannot be created.
pub fn spawn(queue: usize, store: Arc<Store>, timeout: Duration) -> std::io::Result<WebhookHandle> {
    let (tx, rx) = crossbeam_channel::bounded(queue.max(16));
    let counters = Arc::new(WebhookCounters::default());
    let stop = Arc::new(AtomicBool::new(false));
    let worker_counters = Arc::clone(&counters);
    let worker_stop = Arc::clone(&stop);
    let thread = std::thread::Builder::new()
        .name("webhooks".into())
        .spawn(move || run(rx, store, worker_counters, worker_stop, timeout))?;
    Ok(WebhookHandle {
        tx,
        counters,
        stop,
        thread: parking_lot::Mutex::new(Some(thread)),
    })
}

/// How long a shutdown waits for queued webhooks, such as `server.shutdown`.
const SHUTDOWN_DRAIN: Duration = Duration::from_secs(5);

/// How often a request in flight looks for a shutdown.
const STOP_POLL: Duration = Duration::from_millis(50);

/// The shutdown drain: the time by which a stopping worker must be done.
///
/// The deadline starts the first time `stop` is seen, whether between
/// deliveries or while a request is in flight, and bounds both.
struct Drain {
    stop: Arc<AtomicBool>,
    until: Cell<Option<Instant>>,
}

impl Drain {
    /// The drain deadline, or `None` while the worker is not stopping.
    fn deadline(&self) -> Option<Instant> {
        if let Some(until) = self.until.get() {
            return Some(until);
        }
        if !self.stop.load(Ordering::Relaxed) {
            return None;
        }
        let until = Instant::now() + SHUTDOWN_DRAIN;
        self.until.set(Some(until));
        Some(until)
    }

    fn expired(&self) -> bool {
        self.deadline().is_some_and(|until| Instant::now() >= until)
    }
}

fn run(
    rx: Receiver<Delivery>,
    store: Arc<Store>,
    counters: Arc<WebhookCounters>,
    stop: Arc<AtomicBool>,
    timeout: Duration,
) {
    // One small runtime for the HTTP client. It never enters the media path.
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!(error = %e, "cannot build the webhook runtime");
            return;
        }
    };
    let client: Client<hyper_util::client::legacy::connect::HttpConnector, Full<Bytes>> =
        Client::builder(TokioExecutor::new()).build_http();

    // Retries are scheduled here rather than blocking the loop: each pending
    // delivery waits in this vector with its next attempt time.
    let mut pending: Vec<(Instant, Delivery)> = Vec::new();

    // Once `stop` is seen, what is queued or waiting for a retry by then is
    // still delivered, until the drain deadline.
    let drain = Drain {
        stop,
        until: Cell::new(None),
    };
    loop {
        let now = Instant::now();
        if drained(&drain, now, pending.len() + rx.len(), &counters) {
            break;
        }
        let mut due: Vec<Delivery> = Vec::new();
        pending.retain(|(at, d)| {
            if *at <= now {
                due.push(d.clone());
                false
            } else {
                true
            }
        });
        // Take one new delivery when nothing is due, so a slow endpoint cannot
        // starve the queue forever.
        if due.is_empty() {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(d) => due.push(d),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            }
        }

        for delivery in due {
            if drain.expired() {
                // Left for `drained` to count; no request starts after the deadline.
                pending.push((now, delivery));
                continue;
            }
            if !store.webhook_active(delivery.subscription_id) {
                counters.dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let result = rt.block_on(send_within(&client, &delivery, timeout, &drain));
            settle(result, delivery, &drain, &mut pending, &counters);
        }
        // Bound the pending set: an endpoint that never recovers must not grow it.
        if pending.len() > 10_000 {
            let excess = pending.len() - 10_000;
            pending.drain(..excess);
            counters.dropped.fetch_add(excess as u64, Ordering::Relaxed);
        }
    }
}

/// Account the outcome of one attempt. A failure that the drain deadline cut
/// short is not an attempt: the delivery stays pending, and `drained` counts
/// it as dropped rather than failed.
fn settle(
    result: Result<(), String>,
    mut delivery: Delivery,
    drain: &Drain,
    pending: &mut Vec<(Instant, Delivery)>,
    counters: &WebhookCounters,
) {
    let error = match result {
        Ok(()) => {
            counters.delivered.fetch_add(1, Ordering::Relaxed);
            return;
        }
        Err(e) => e,
    };
    if drain.expired() {
        pending.push((Instant::now(), delivery));
        return;
    }
    delivery.attempts += 1;
    if delivery.attempts >= Delivery::MAX_ATTEMPTS {
        counters.failed.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(
            url = %delivery.url,
            attempts = delivery.attempts,
            error = %error,
            "webhook delivery gave up"
        );
    } else {
        let at = Instant::now() + delivery.backoff();
        pending.push((at, delivery));
    }
}

/// Whether a stopping worker is done: nothing is left, or the drain time is
/// up, in which case what is left is counted as dropped.
fn drained(drain: &Drain, now: Instant, left: usize, counters: &WebhookCounters) -> bool {
    let Some(until) = drain.deadline() else {
        return false;
    };
    if left == 0 {
        return true;
    }
    if now < until {
        return false;
    }
    counters.dropped.fetch_add(left as u64, Ordering::Relaxed);
    tracing::warn!(left, "webhooks not delivered before shutdown");
    true
}

/// Send one delivery, cut short at the drain deadline once the worker stops,
/// also when the stop comes while the request is in flight.
async fn send_within(
    client: &Client<hyper_util::client::legacy::connect::HttpConnector, Full<Bytes>>,
    delivery: &Delivery,
    timeout: Duration,
    drain: &Drain,
) -> Result<(), String> {
    let send = send_once(client, delivery, timeout);
    tokio::pin!(send);
    loop {
        if let Some(until) = drain.deadline() {
            return tokio::time::timeout_at(until.into(), send)
                .await
                .map_err(|_| "shutdown drain time is up".to_string())?;
        }
        if let Ok(result) = tokio::time::timeout(STOP_POLL, &mut send).await {
            return result;
        }
    }
}

async fn send_once(
    client: &Client<hyper_util::client::legacy::connect::HttpConnector, Full<Bytes>>,
    delivery: &Delivery,
    timeout: Duration,
) -> Result<(), String> {
    let timestamp = delivery.event.timestamp;
    let signature = delivery
        .secret
        .as_deref()
        .and_then(|s| webhooks::sign(s, timestamp, &delivery.body));
    let mut builder = Request::builder()
        .method("POST")
        .uri(&delivery.url)
        .header("content-type", "application/json")
        .header(
            "user-agent",
            concat!("sls-srtla/", env!("CARGO_PKG_VERSION")),
        )
        .header("x-timestamp", timestamp.to_string());
    if let Some(sig) = signature {
        builder = builder.header("x-signature", sig);
    }
    let request = builder
        .body(Full::new(Bytes::from(delivery.body.clone())))
        .map_err(|e| format!("request: {e}"))?;
    let response = tokio::time::timeout(timeout, client.request(request))
        .await
        .map_err(|_| "timed out".to_string())?
        .map_err(|e| format!("transport: {e}"))?;
    let status = response.status();
    if status.is_success() {
        Ok(())
    } else {
        Err(format!("HTTP {status}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn store() -> (tempfile::TempDir, Arc<crate::db::Store>) {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) =
            crate::db::Store::open(&dir.path().join("w.db"), true, false, false, None).unwrap();
        (dir, store)
    }

    #[test]
    fn an_event_without_subscribers_queues_nothing() {
        let (_dir, store) = store();
        let handle = spawn(16, Arc::clone(&store), Duration::from_secs(1)).unwrap();
        handle.publish(
            &store,
            Event::new(
                webhooks::EventKind::StreamLive,
                Some("x".into()),
                Some(1),
                false,
            ),
        );
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(handle.counters().snapshot().0, 0);
        handle.shutdown();
    }

    #[test]
    fn an_event_is_delivered_with_a_signature() {
        // A one-shot HTTP server on a real socket proves the transport, the
        // headers and the signature, not just the queue.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                .unwrap();
            request
        });

        let (_dir, store) = store();
        store
            .create_webhook(
                &format!("http://{addr}/hook"),
                &["stream.live".to_string()],
                Some("topsecret"),
            )
            .unwrap();
        let handle = spawn(16, Arc::clone(&store), Duration::from_secs(5)).unwrap();
        handle.publish(
            &store,
            Event::new(
                webhooks::EventKind::StreamLive,
                Some("live_test_a".into()),
                Some(1),
                false,
            ),
        );

        let request = server.join().unwrap();
        let lower = request.to_ascii_lowercase();
        assert!(lower.starts_with("post /hook http/1.1"), "{request}");
        assert!(lower.contains("x-signature: sha256="), "{request}");
        assert!(lower.contains("x-timestamp:"), "{request}");
        assert!(
            lower.contains("content-type: application/json"),
            "{request}"
        );

        // Wait for the counter, not the clock: the response must have been read.
        let mut delivered = 0;
        for _ in 0..50 {
            delivered = handle.counters().snapshot().1;
            if delivered == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(delivered, 1);
        handle.shutdown();
    }

    #[test]
    fn an_event_queued_right_before_shutdown_is_still_delivered() {
        // `server.shutdown` is published just before the queue shuts down, and
        // the handle is shared: shutting down through one `Arc` must deliver it.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                .unwrap();
            String::from_utf8_lossy(&buf[..n]).to_string()
        });
        let (_dir, store) = store();
        store
            .create_webhook(
                &format!("http://{addr}/hook"),
                &["server.shutdown".to_string()],
                None,
            )
            .unwrap();
        let handle = Arc::new(spawn(16, Arc::clone(&store), Duration::from_secs(5)).unwrap());
        let other_owner = Arc::clone(&handle);
        handle.publish(
            &store,
            Event::new(webhooks::EventKind::ServerShutdown, None, None, false),
        );
        handle.shutdown();
        assert_eq!(
            handle.counters().snapshot().1,
            1,
            "delivered before shutdown returned"
        );
        assert!(server.join().unwrap().contains("server.shutdown"));
        drop(other_owner);
    }

    #[test]
    fn a_last_attempt_cut_short_by_the_drain_counts_as_dropped_not_failed() {
        let counters = WebhookCounters::default();
        let drain = Drain {
            stop: Arc::new(AtomicBool::new(true)),
            until: Cell::new(Some(Instant::now())),
        };
        let event = Event::new(webhooks::EventKind::ServerShutdown, None, None, false);
        let delivery = Delivery {
            subscription_id: 1,
            body: Vec::new(),
            event,
            url: "http://127.0.0.1:1/hook".into(),
            secret: None,
            attempts: Delivery::MAX_ATTEMPTS - 1,
        };
        let mut pending = Vec::new();
        settle(
            Err("shutdown drain time is up".into()),
            delivery,
            &drain,
            &mut pending,
            &counters,
        );
        assert_eq!(counters.snapshot().2, 0, "not failed");
        assert_eq!(pending.len(), 1);
        assert!(drained(&drain, Instant::now(), pending.len(), &counters));
        assert_eq!(counters.snapshot().3, 1, "dropped");
    }

    #[test]
    fn a_stalled_endpoint_cannot_hold_shutdown_past_the_drain_time() {
        // The endpoint accepts and never answers; the request timeout is far
        // longer than the drain, and shutdown comes while it is in flight.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = std::thread::spawn(move || {
            let held: Vec<_> = listener.incoming().take(4).collect();
            std::thread::sleep(Duration::from_secs(60));
            drop(held);
        });
        let (_dir, store) = store();
        store
            .create_webhook(&format!("http://{addr}/hook"), &["*".to_string()], None)
            .unwrap();
        let handle = spawn(16, Arc::clone(&store), Duration::from_secs(60)).unwrap();
        for _ in 0..3 {
            handle.publish(
                &store,
                Event::new(webhooks::EventKind::StreamLive, None, None, false),
            );
        }
        std::thread::sleep(Duration::from_millis(200));
        let started = Instant::now();
        handle.shutdown();
        let took = started.elapsed();
        assert!(
            took < SHUTDOWN_DRAIN + Duration::from_secs(2),
            "shutdown took {took:?}"
        );
        let (_queued, delivered, _failed, dropped) = handle.counters().snapshot();
        assert_eq!(delivered, 0);
        assert_eq!(dropped, 3, "what the drain could not deliver is counted");
    }

    #[test]
    fn an_unreachable_endpoint_is_retried_then_dropped() {
        let (_dir, store) = store();
        // Port 1 on loopback has nothing listening; the connection is refused.
        store
            .create_webhook("http://127.0.0.1:1/hook", &["*".to_string()], None)
            .unwrap();
        let handle = spawn(16, Arc::clone(&store), Duration::from_millis(200)).unwrap();
        handle.publish(
            &store,
            Event::new(webhooks::EventKind::StreamOffline, None, None, false),
        );
        // Retries back off 1, 2, 4, 8 s; wait long enough for the first two and
        // assert the loop is still alive rather than hanging.
        std::thread::sleep(Duration::from_millis(1500));
        let (queued, delivered, failed, _dropped) = handle.counters().snapshot();
        assert_eq!(queued, 1);
        assert_eq!(delivered, 0);
        assert_eq!(
            failed, 0,
            "the retry budget must not be exhausted after one attempt"
        );
        handle.shutdown();
    }

    #[test]
    fn a_full_queue_drops_and_counts_instead_of_blocking() {
        let (_dir, store) = store();
        store
            .create_webhook("http://127.0.0.1:1/hook", &["*".to_string()], None)
            .unwrap();
        let handle = spawn(16, Arc::clone(&store), Duration::from_millis(50)).unwrap();
        for _ in 0..10_000 {
            handle.publish(
                &store,
                Event::new(webhooks::EventKind::StreamLive, None, None, false),
            );
        }
        let (queued, _delivered, _failed, dropped) = handle.counters().snapshot();
        assert_eq!(queued, 10_000);
        assert!(dropped > 0, "a full queue must drop and count");
        handle.shutdown();
    }

    #[test]
    fn a_deleted_subscription_receives_no_retry() {
        use std::sync::atomic::AtomicUsize;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&requests);
        let running = Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            while !running.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut buf = [0u8; 4096];
                        let _ = stream.read(&mut buf);
                        let _ = stream.write_all(
                            b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\n\r\n",
                        );
                        seen.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        let (_dir, store) = store();
        let id = store
            .create_webhook(
                &format!("http://{addr}/hook"),
                &["stream.live".to_string()],
                None,
            )
            .unwrap();
        let handle = spawn(16, Arc::clone(&store), Duration::from_millis(200)).unwrap();
        handle.publish(
            &store,
            Event::new(webhooks::EventKind::StreamLive, None, None, false),
        );
        // Wait for the first attempt, which answers 500 and would retry in 2 s.
        for _ in 0..100 {
            if requests.load(Ordering::Relaxed) >= 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        store.delete_webhook(id).unwrap();
        std::thread::sleep(Duration::from_millis(2500));
        assert_eq!(
            requests.load(Ordering::Relaxed),
            1,
            "a deleted webhook must not receive a retry"
        );
        let (queued, delivered, failed, dropped) = handle.counters().snapshot();
        assert_eq!(queued, 1);
        assert_eq!(delivered, 0);
        assert_eq!(failed, 0);
        assert_eq!(dropped, 1);
        handle.shutdown();
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
    }
}
