//! A UDP relay in front of the server that bonds links and injects
//! deterministic impairments. Shared by the tests that need a real sender path.
use srtla::packet::{self, Datagram};
use std::collections::{HashSet, VecDeque};
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const PAYLOAD: usize = 1316;
/// The message [`Impairment::PermanentLoss`] never lets through.
pub const LOST_ID: u32 = 250;

#[derive(Clone, Copy, Debug)]
pub enum Impairment {
    None,
    Reorder,
    PermanentLoss,
    #[allow(dead_code)] // Not every test binary that shares this file uses it.
    /// The second link delivers [`SKEW`] later than the first.
    Skew,
}

pub const SKEW: Duration = Duration::from_millis(50);

#[derive(Debug, Default)]
pub struct Injected {
    pub forwarded: [usize; 2],
    pub swaps: usize,
    pub discarded: usize,
}

pub fn loopback() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 0))
}

fn udp_link(target: SocketAddr) -> UdpSocket {
    let link = UdpSocket::bind(loopback()).unwrap();
    link.connect(target).unwrap();
    link.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    link
}

// The test sender only implements the registration and UDP relay needed here,
// not a production sender's congestion control. Return SRT control from the
// first link only (the receiver fans the same controls out to both links).
fn register_links(links: &[UdpSocket]) {
    let mut reply = [0; 2048];
    links[0]
        .send(&packet::reg1(&[0x42; packet::ID_LEN], &[0; packet::ID_LEN]))
        .unwrap();
    let n = links[0].recv(&mut reply).unwrap();
    assert_eq!(n, packet::REG_LEN);
    assert_eq!(&reply[..2], &packet::TYPE_REG2.to_be_bytes());
    for link in links {
        link.send(&reply[..n]).unwrap();
        let mut reg3 = [0; 2048];
        let n = link.recv(&mut reg3).unwrap();
        assert_eq!(&reg3[..n], &packet::REG3);
    }
}

pub struct Relay {
    pub addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Injected>>,
}

impl Relay {
    /// Relay to `target`: an SRT listener, or an SRTLA one if `bonded`.
    pub fn start(target: SocketAddr, bonded: bool, impairment: Impairment) -> Self {
        let mut relay = Self {
            addr: loopback(),
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
        };
        let link_count = if bonded { 2 } else { 1 };
        let links: Vec<_> = (0..link_count).map(|_| udp_link(target)).collect();
        if bonded {
            register_links(&links);
        }
        for link in &links {
            link.set_nonblocking(true).unwrap();
        }
        let public = UdpSocket::bind(loopback()).unwrap();
        public.set_nonblocking(true).unwrap();
        relay.addr = public.local_addr().unwrap();
        let stop = Arc::clone(&relay.stop);
        relay.thread = Some(thread::spawn(move || {
            forward(&public, &links, bonded, impairment, &stop)
        }));
        relay
    }

    pub fn finish(mut self) -> Injected {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap()
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn forward_return_path(
    public: &UdpSocket,
    links: &[UdpSocket],
    client: Option<SocketAddr>,
    buf: &mut [u8],
) {
    for (index, link) in links.iter().enumerate() {
        for _ in 0..64 {
            let n = match link.recv(buf) {
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => panic!("relay return path: {e}"),
            };
            if index == 0
                && matches!(packet::classify(&buf[..n]), Datagram::SrtControl(_))
                && let Some(client) = client
            {
                public.send_to(&buf[..n], client).unwrap();
            }
        }
    }
}

/// Send what [`Impairment::Skew`] held back for the second link.
fn send_due(delayed: &mut VecDeque<(Instant, Vec<u8>)>, links: &[UdpSocket]) {
    while let Some((due, data)) = delayed.pop_front() {
        if due > Instant::now() {
            delayed.push_front((due, data));
            return;
        }
        links[1].send(&data).unwrap();
    }
}

fn forward(
    public: &UdpSocket,
    links: &[UdpSocket],
    bonded: bool,
    impairment: Impairment,
    stop: &AtomicBool,
) -> Injected {
    let mut injected = Injected::default();
    let mut client = None;
    let mut buf = [0; 2048];
    let mut held: Option<(usize, Vec<u8>, Instant)> = None;
    let mut reordered = HashSet::new();
    let mut keepalive = Instant::now();
    let mut delayed: VecDeque<(Instant, Vec<u8>)> = VecDeque::new();

    while !stop.load(Ordering::Relaxed) {
        // Bound each drain so that return-path ACKs can't be starved.
        for _ in 0..64 {
            let (n, from) = match public.recv_from(&mut buf) {
                Ok(v) => v,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => panic!("relay ingress: {e}"),
            };
            client = Some(from);
            let data = &buf[..n];
            let Datagram::SrtData(_) = packet::classify(data) else {
                links[0].send(data).unwrap();
                continue;
            };
            // The test caller sends unencrypted, one-message/one-packet payloads
            // containing the application sequence number immediately after the
            // SRT header. Retransmissions carry the same ID.
            assert_eq!(n, PAYLOAD + packet::SRT_HEADER_LEN);
            let id = u32::from_be_bytes(data[16..20].try_into().unwrap());
            let link = (id as usize) % links.len();
            if matches!(impairment, Impairment::PermanentLoss) && id == LOST_ID {
                injected.discarded += 1;
                continue;
            }
            if matches!(impairment, Impairment::Reorder)
                && id % 97 == 15
                && held.is_none()
                && reordered.insert(id)
            {
                held = Some((link, data.to_vec(), Instant::now()));
                continue;
            }
            injected.forwarded[link] += 1;
            if matches!(impairment, Impairment::Skew) && link == 1 {
                delayed.push_back((Instant::now() + SKEW, data.to_vec()));
                continue;
            }
            links[link].send(data).unwrap();
            if let Some((link, held, _)) = held.take() {
                links[link].send(&held).unwrap();
                injected.forwarded[link] += 1;
                injected.swaps += 1;
            }
        }
        send_due(&mut delayed, links);
        // Never strand a selected packet if the sender stops or stalls.
        if held
            .as_ref()
            .is_some_and(|(_, _, start)| start.elapsed() >= Duration::from_millis(10))
            && let Some((link, held, _)) = held.take()
        {
            links[link].send(&held).unwrap();
            injected.forwarded[link] += 1;
        }
        forward_return_path(public, links, client, &mut buf);
        if bonded && keepalive.elapsed() >= Duration::from_secs(1) {
            for link in links {
                link.send(&packet::keepalive_bare()).unwrap();
            }
            keepalive = Instant::now();
        }
        thread::sleep(Duration::from_micros(100));
    }
    injected
}
