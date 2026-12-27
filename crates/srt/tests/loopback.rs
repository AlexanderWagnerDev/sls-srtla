//! Loopback tests against the real libsrt: these are the only tests that prove
//! the FFI layer works, because nothing here is mocked.

use srt::*;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Build a listener, configure it with live defaults, and listen.
///
/// `hook` is installed *before* `listen`: libsrt rejects `srt_listen_callback`
/// on a listening socket, and a handshake can arrive the moment listen starts.
fn listener_with(hook: Option<Hook>) -> Listener {
    let opts = LiveOptions {
        latency_ms: 120,
        peer_latency_ms: 120,
        ..LiveOptions::default()
    };
    let mut listener = Listener::builder().unwrap();
    opts.apply_listener(listener.socket()).unwrap();
    listener
        .bind_addr_deferred(&"127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .unwrap();
    if let Some(h) = hook {
        listener.set_hook(h).unwrap();
    }
    listener.listen(8).unwrap();
    listener
}

fn live_listener() -> Listener {
    listener_with(None)
}

/// Connect a caller to the listener and return the accepted socket plus the
/// caller. SRT handshakes need both ends to be pumping, so the accept happens in
/// a helper thread.
fn pair(listener: &Listener, stream_id: &str) -> (Socket, Socket, Option<SocketAddr>) {
    let addr = listener.local_addr().unwrap();
    let id = stream_id.to_string();
    let handle = std::thread::spawn(move || connect(addr, &id, None));
    let (accepted, peer) = accept_within(listener, Duration::from_secs(5));
    (accepted, handle.join().unwrap().0, peer)
}

fn connect(addr: SocketAddr, stream_id: &str, passphrase: Option<&str>) -> (Socket, SrtError) {
    let s = Socket::new().unwrap();
    s.set_int(srt::ffi::SRTO_TRANSTYPE, srt::ffi::SRTT_LIVE)
        .unwrap();
    s.set_int(srt::ffi::SRTO_RCVLATENCY, 120).unwrap();
    s.set_int(srt::ffi::SRTO_PEERLATENCY, 120).unwrap();
    s.set_string(srt::ffi::SRTO_STREAMID, stream_id).unwrap();
    if let Some(p) = passphrase {
        s.set_string(srt::ffi::SRTO_PASSPHRASE, p).unwrap();
    }
    let storage = AddrStorage::new(&addr);
    let rc = unsafe { srt::ffi::srt_connect(s.as_raw(), storage.as_ptr(), storage.len()) };
    let err = SrtError::last();
    (
        s,
        if rc == 0 {
            SrtError::from_code(srt::ffi::SRT_SUCCESS)
        } else {
            err
        },
    )
}

fn accept_within(listener: &Listener, timeout: Duration) -> (Socket, Option<SocketAddr>) {
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok(v) => return v,
            Err(e) if e.is(srt::ffi::SRT_EASYNCRCV) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("accept failed: {e}"),
        }
    }
}

#[test]
fn version_is_pinned_and_not_a_fork() {
    assert_eq!(version_string(check_compatible().unwrap()), "1.5.7");
    assert!(rejects_fork_option());
}

#[test]
fn roundtrip_transfers_payload() {
    let listener = live_listener();
    let (accepted, caller, peer) = pair(&listener, "publish/live/feed1");
    assert_eq!(peer.unwrap().ip(), Ipv4Addr::LOCALHOST);

    // Sender side must be non-blocking too, or send() can block on a full buffer.
    caller.set_bool(srt::ffi::SRTO_SNDSYN, false).unwrap();
    accepted.set_bool(srt::ffi::SRTO_RCVSYN, false).unwrap();

    let payload = vec![0x47u8; 1316]; // one MPEG-TS packet
    let start = Instant::now();
    let mut sent = 0usize;
    let mut recv = 0usize;
    let mut buf = vec![0u8; 2048];
    while recv < 100 && start.elapsed() < Duration::from_secs(10) {
        if sent < 100 {
            match caller.send(&payload) {
                Ok(n) => {
                    assert_eq!(n, payload.len());
                    sent += 1;
                }
                Err(e) if e.is(srt::ffi::SRT_EASYNCSND) => {}
                Err(e) => panic!("send failed: {e}"),
            }
        }
        match accepted.recv(&mut buf) {
            Ok(n) => {
                assert_eq!(n, payload.len());
                assert_eq!(&buf[..n], &payload[..]);
                recv += 1;
            }
            Err(e) if e.is(srt::ffi::SRT_EASYNCRCV) => {}
            Err(e) => panic!("recv failed: {e}"),
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(recv, 100, "received {recv} of 100 messages");

    let stats = accepted.stats().unwrap();
    assert!(stats.byte_recv_unique_total >= 100 * 1316);
    assert!(stats.ms_rtt >= 0.0);
}

#[test]
fn hook_rejects_with_a_predefined_status() {
    let listener = listener_with(Some(Arc::new(|info: &HandshakeInfo| {
        if info.resource() == "denied" {
            Decision::Reject(RejectReason::Forbidden)
        } else {
            Decision::Accept
        }
    })));

    let addr = listener.local_addr().unwrap();
    let caller = std::thread::spawn(move || connect(addr, "denied", None).1);
    let err = caller.join().unwrap();
    assert!(
        err.is(srt::ffi::SRT_ECONNREJ) || err.major == Major::Setup,
        "unexpected error: {err:?}"
    );
}

#[test]
fn hook_accepts_and_sees_the_stream_id() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen2 = Arc::clone(&seen);
    let listener = listener_with(Some(Arc::new(move |info: &HandshakeInfo| {
        seen2.lock().unwrap().push(info.stream_id.clone());
        Decision::Accept
    })));
    let (_accepted, _caller, _) = pair(&listener, "#!::r=publish/live/x,m=publish");
    let ids = seen.lock().unwrap().clone();
    assert_eq!(ids.len(), 1);
    assert!(ids[0].contains("publish/live/x"));
}

#[test]
fn hook_panic_does_not_unwind_across_ffi() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls2 = Arc::clone(&calls);
    let listener = listener_with(Some(Arc::new(move |_| {
        calls2.fetch_add(1, Ordering::SeqCst);
        panic!("test panic inside hook");
    })));
    let addr = listener.local_addr().unwrap();
    let caller = std::thread::spawn(move || connect(addr, "x", None).1);
    let err = caller.join().unwrap();
    assert!(err.major == Major::Setup, "unexpected error: {err:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // The library is still usable afterwards: the panic was contained.
    assert_eq!(version_string(check_compatible().unwrap()), "1.5.7");
}

#[test]
fn epoll_reports_the_accepted_socket_and_wakes() {
    let listener = live_listener();
    let epoll = Epoll::new().unwrap();
    let waker = Waker::new().unwrap();

    // Register before the caller starts: libsrt reports a listener only when a
    // connection arrives, never one that was already waiting at registration.
    epoll
        .add(listener.socket(), srt::ffi::SRT_EPOLL_IN)
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let caller = std::thread::spawn(move || connect(addr, "publish/live/epoll", None).0);
    let mut events = Vec::new();
    let start = Instant::now();
    let mut got = false;
    while start.elapsed() < Duration::from_secs(5) {
        let n = epoll.wait(100, &mut events).unwrap();
        if n > 0
            && events
                .iter()
                .any(|e| e.socket == listener.socket().as_raw())
        {
            got = true;
            break;
        }
    }
    assert!(got, "epoll never reported the listener as readable");
    let _caller = caller.join().unwrap();
    // Drain the pending connection, otherwise the listener stays readable and
    // the next wait returns immediately without ever testing the wake path.
    let (accepted, _peer) = accept_within(&listener, Duration::from_secs(5));
    drop(accepted);
    epoll.remove(listener.socket()).ok();

    // Waking must interrupt a long wait, which needs the system-socket path.
    epoll
        .add_system(waker.read_fd(), srt::ffi::SRT_EPOLL_IN)
        .unwrap();
    // Drain whatever the listener polling above left in the pipe.
    waker.drain();
    let w = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        waker.wake();
        std::thread::sleep(Duration::from_millis(300));
    });
    let t0 = Instant::now();
    let mut sys = Vec::new();
    epoll.wait_with_system(3000, &mut events, &mut sys).unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "wake took {:?}",
        t0.elapsed()
    );
    assert_eq!(sys.len(), 1, "the wake pipe must be reported");
    w.join().unwrap();
}

#[test]
fn wrong_passphrase_is_rejected() {
    let opts = LiveOptions {
        latency_ms: 120,
        peer_latency_ms: 120,
        passphrase: Some("correct horse battery".into()),
        ..LiveOptions::default()
    };
    let listener = Listener::builder().unwrap();
    opts.apply_listener(listener.socket()).unwrap();
    listener
        .bind_addr(&"127.0.0.1:0".parse::<SocketAddr>().unwrap(), 8)
        .unwrap();

    let addr = listener.local_addr().unwrap();
    let caller = std::thread::spawn(move || connect(addr, "x", Some("wrong horse battery")).1);
    let err = caller.join().unwrap();
    assert!(
        err.code != srt::ffi::SRT_SUCCESS,
        "wrong passphrase must fail"
    );
}

/// Set a passphrase the way a standard SRT peer does: exactly the bytes of the
/// text, no NUL terminator (`strlen`).
fn set_passphrase_exact(socket: &Socket, passphrase: &str) {
    let bytes = passphrase.as_bytes();
    // SAFETY: bytes is valid for its length and the socket is live.
    let rc = unsafe {
        srt::ffi::srt_setsockflag(
            socket.as_raw(),
            srt::ffi::SRTO_PASSPHRASE,
            bytes.as_ptr().cast(),
            i32::try_from(bytes.len()).unwrap(),
        )
    };
    assert_eq!(rc, 0);
}

#[test]
fn a_passphrase_set_with_its_exact_length_matches_the_listener() {
    // A standard sender passes strlen(passphrase); the listener carries the
    // same text through LiveOptions. A long passphrase is where a stored NUL
    // changes the derived key: HMAC zero-pads a key of at most one block (64
    // bytes), so only a passphrase that crosses 64 bytes with the NUL differs.
    let pass = "0123456789".repeat(7);
    assert_eq!(pass.len(), 70);
    let opts = LiveOptions {
        latency_ms: 120,
        peer_latency_ms: 120,
        passphrase: Some(pass.clone()),
        ..LiveOptions::default()
    };
    let listener = Listener::builder().unwrap();
    opts.apply_listener(listener.socket()).unwrap();
    listener
        .bind_addr(&"127.0.0.1:0".parse::<SocketAddr>().unwrap(), 8)
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let caller = std::thread::spawn(move || {
        let s = Socket::new().unwrap();
        s.set_int(srt::ffi::SRTO_TRANSTYPE, srt::ffi::SRTT_LIVE)
            .unwrap();
        s.set_int(srt::ffi::SRTO_RCVLATENCY, 120).unwrap();
        s.set_int(srt::ffi::SRTO_PEERLATENCY, 120).unwrap();
        s.set_string(srt::ffi::SRTO_STREAMID, "publish/live/exact")
            .unwrap();
        set_passphrase_exact(&s, &pass);
        let storage = AddrStorage::new(&addr);
        // SAFETY: storage owns a valid sockaddr of the length it reports.
        let rc = unsafe { srt::ffi::srt_connect(s.as_raw(), storage.as_ptr(), storage.len()) };
        (s, rc)
    });
    let (accepted, _peer) = accept_within(&listener, Duration::from_secs(5));
    let (_caller, rc) = caller.join().unwrap();
    assert_eq!(rc, 0, "a standard peer's handshake must be accepted");
    assert!(accepted.is_connected());
}

#[test]
fn matching_passphrase_connects() {
    let opts = LiveOptions {
        latency_ms: 120,
        peer_latency_ms: 120,
        passphrase: Some("correct horse battery".into()),
        ..LiveOptions::default()
    };
    let listener = Listener::builder().unwrap();
    opts.apply_listener(listener.socket()).unwrap();
    listener
        .bind_addr(&"127.0.0.1:0".parse::<SocketAddr>().unwrap(), 8)
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let caller = std::thread::spawn(move || connect(addr, "x", Some("correct horse battery")));
    let (accepted, _peer) = accept_within(&listener, Duration::from_secs(5));
    let (caller, err) = caller.join().unwrap();
    assert_eq!(err.code, srt::ffi::SRT_SUCCESS, "{err:?}");
    // KM state must reach "secured" on both sides.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let rx = accepted.get_int(srt::ffi::SRTO_RCVKMSTATE).unwrap_or(-1);
        let tx = caller.get_int(srt::ffi::SRTO_SNDKMSTATE).unwrap_or(-1);
        if rx == srt::ffi::SRT_KM_S_SECURED && tx == srt::ffi::SRT_KM_S_SECURED {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("encryption never became secured");
}

#[test]
fn v6_listener_accepts_a_v6_caller() {
    let Ok(listener) = Listener::bind(&"[::1]:0".parse::<SocketAddr>().unwrap(), 8) else {
        // No IPv6 loopback in this environment is a skip, not a failure.
        return;
    };
    let (accepted, _caller, peer) = pair(&listener, "publish/live/v6");
    assert!(peer.unwrap().is_ipv6());
    assert!(accepted.connection_time() < Duration::from_secs(60));
}

#[test]
fn closed_socket_reports_a_terminal_state() {
    let listener = live_listener();
    let (accepted, caller, _) = pair(&listener, "publish/live/close");
    caller.close();
    let deadline = Instant::now() + Duration::from_secs(5);
    while accepted.is_connected() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!accepted.is_connected());
}

#[test]
fn bind_on_used_port_fails_cleanly() {
    let first = Listener::bind(&"127.0.0.1:0".parse::<SocketAddr>().unwrap(), 4).unwrap();
    let addr = first.local_addr().unwrap();
    let second = Listener::bind(&addr, 4);
    assert!(second.is_err(), "binding the same port twice must fail");
}

#[test]
fn buffer_plan_is_accepted_by_libsrt() {
    // A plan computed for a 20 Mbit/s stream must be a legal socket option
    // combination. libsrt rounds the receive buffer up to whole packets, so only
    // the flight window is exact.
    let plan = BufferPlan::compute(20_000, 2000, 100);
    let s = Socket::new().unwrap();
    plan.apply(&s).unwrap();
    assert_eq!(s.get_int(srt::ffi::SRTO_FC).unwrap(), plan.flight_window);
    let rcv = s.get_int(srt::ffi::SRTO_RCVBUF).unwrap();
    assert!(
        rcv >= plan.recv_buffer / 2 && rcv <= plan.recv_buffer * 2,
        "RCVBUF {rcv} not near the requested {}",
        plan.recv_buffer
    );
}

#[test]
fn lossmaxttl_can_be_changed_on_a_connected_socket() {
    // The server adapts the loss-report wait of a live publisher socket, so
    // libsrt must accept SRTO_LOSSMAXTTL after the connection is up and apply
    // it as the new reorder tolerance.
    let listener = live_listener();
    let (accepted, _caller, _) = pair(&listener, "publish/live/ttl");
    accepted.set_int(srt::ffi::SRTO_LOSSMAXTTL, 7).unwrap();
    assert_eq!(accepted.get_int(srt::ffi::SRTO_LOSSMAXTTL).unwrap(), 7);
    assert_eq!(accepted.stats().unwrap().pkt_reorder_tolerance, 7);
}
