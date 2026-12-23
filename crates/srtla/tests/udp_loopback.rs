//! End-to-end tests over real UDP loopback sockets.
//!
//! Each test drives a [`Driver`] in the test thread and talks to it from plain
//! [`std::net::UdpSocket`]s, so the event loop, the socket wiring and the
//! state machine are exercised together.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use srtla::Driver;
use srtla::packet::{self, ID_LEN, SrtlaPacket};
use srtla::receiver::Config;

const TIMEOUT: Duration = Duration::from_secs(2);
const SENDER_ID: [u8; ID_LEN] = [0x5A; ID_LEN];

struct Harness {
    driver: Driver,
    upstream: UdpSocket,
}

impl Harness {
    fn new(config: Config) -> Self {
        let upstream = bind();
        let driver = Driver::new(
            "127.0.0.1:0".parse().expect("listen address"),
            upstream.local_addr().expect("upstream address"),
            config,
        )
        .expect("driver");
        Self { driver, upstream }
    }

    fn listen(&self) -> SocketAddr {
        self.driver.local_addr().expect("local address")
    }

    fn link(&self) -> UdpSocket {
        bind()
    }
}

fn bind() -> UdpSocket {
    let socket = UdpSocket::bind("127.0.0.1:0").expect("bind loopback");
    socket.set_nonblocking(true).expect("nonblocking");
    socket
}

fn data_packet(sequence: u32) -> Vec<u8> {
    let mut datagram = vec![0u8; 16];
    datagram[0..4].copy_from_slice(&(sequence & 0x7FFF_FFFF).to_be_bytes());
    datagram
}

fn control_packet() -> Vec<u8> {
    let mut datagram = vec![0u8; SRT_CONTROL_LEN];
    datagram[0..2].copy_from_slice(&0x8002u16.to_be_bytes());
    datagram
}

const SRT_CONTROL_LEN: usize = 20;

/// Poll the driver until `socket` delivers something or the timeout passes.
fn recv(
    driver: &mut Driver,
    socket: &UdpSocket,
    timeout: Duration,
) -> Option<(Vec<u8>, SocketAddr)> {
    let deadline = Instant::now() + timeout;
    let mut buffer = [0u8; 4096];
    loop {
        driver
            .poll_once(Some(Duration::from_millis(5)))
            .expect("poll");
        match socket.recv_from(&mut buffer) {
            Ok((len, from)) => return Some((buffer[..len].to_vec(), from)),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => panic!("recv failed: {error}"),
        }
        if Instant::now() >= deadline {
            return None;
        }
    }
}

/// Send REG1 and return the receiver ID from the REG2 answer.
fn register(driver: &mut Driver, link: &UdpSocket, listen: SocketAddr) -> [u8; ID_LEN] {
    let request = packet::reg1(&SENDER_ID, &[0u8; ID_LEN]);
    link.send_to(&request, listen).expect("send REG1");
    let (answer, from) = recv(driver, link, TIMEOUT).expect("REG2 answer");
    assert_eq!(from, listen, "the answer comes from the SRTLA socket");
    assert_eq!(answer.len(), request.len(), "the answer is not longer");
    match SrtlaPacket::parse(&answer) {
        Ok(SrtlaPacket::Reg2 {
            sender_id,
            receiver_id,
        }) => {
            assert_eq!(sender_id, &SENDER_ID, "the sender ID is echoed");
            *receiver_id
        }
        other => panic!("expected REG2, got {other:?}"),
    }
}

/// Send REG2 to join a group and expect REG3.
fn join(driver: &mut Driver, link: &UdpSocket, listen: SocketAddr, receiver_id: &[u8; ID_LEN]) {
    let request = packet::reg2(&SENDER_ID, receiver_id);
    link.send_to(&request, listen).expect("send REG2");
    let (answer, _) = recv(driver, link, TIMEOUT).expect("REG3 answer");
    assert_eq!(answer, packet::REG3.to_vec());
}

/// Let the driver run (and tick) for a while.
fn pump(driver: &mut Driver, duration: Duration) {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        driver
            .poll_once(Some(Duration::from_millis(10)))
            .expect("poll");
    }
}

#[test]
fn udp_registration_works_over_ipv6() {
    // The protocol is family-agnostic and a group's links may even mix families.
    // The driver binds the upstream family, so this exercises a real ::1 socket.
    let upstream = UdpSocket::bind("[::1]:0").expect("ipv6 upstream");
    upstream.set_nonblocking(true).expect("nonblocking");
    let mut driver = Driver::new(
        "[::1]:0".parse().expect("listen"),
        upstream.local_addr().expect("upstream"),
        Config::default(),
    )
    .expect("ipv6 driver");
    let listen = driver.local_addr().expect("local address");
    assert!(listen.is_ipv6(), "bound {listen}");

    let link = UdpSocket::bind("[::1]:0").expect("ipv6 link");
    link.set_nonblocking(true).expect("nonblocking");
    let receiver_id = register(&mut driver, &link, listen);
    join(&mut driver, &link, listen, &receiver_id);
}

#[test]
fn udp_registration_handshake() {
    let mut harness = Harness::new(Config::default());
    let link = harness.link();
    let listen = harness.listen();
    let id = register(&mut harness.driver, &link, listen);
    join(&mut harness.driver, &link, listen, &id);
}

#[test]
fn udp_topology_moves_whenever_the_bindings_do() {
    let mut harness = Harness::new(Config::default());
    let link = harness.link();
    let listen = harness.listen();
    let mut topology = harness.driver.topology();
    let mut bindings = harness.driver.group_bindings();
    let id = register(&mut harness.driver, &link, listen);
    let steps: [&dyn Fn(&mut Driver); 2] = [
        &|driver| join(driver, &link, listen, &id),
        // The first data packet opens the upstream socket at the latest.
        &|driver| {
            link.send_to(&data_packet(1), listen).expect("send data");
            pump(driver, Duration::from_millis(50));
        },
    ];
    for step in steps {
        step(&mut harness.driver);
        let (now, bound) = (harness.driver.topology(), harness.driver.group_bindings());
        assert!(
            now != topology || bound == bindings,
            "{bindings:?} -> {bound:?}"
        );
        (topology, bindings) = (now, bound);
    }
    assert_eq!(bindings.len(), 1);
    pump(&mut harness.driver, Duration::from_millis(50));
    assert_eq!(harness.driver.topology(), topology, "nothing changed");
}

#[test]
fn udp_keepalive_is_echoed() {
    let mut harness = Harness::new(Config::default());
    let link = harness.link();
    let listen = harness.listen();
    let id = register(&mut harness.driver, &link, listen);
    join(&mut harness.driver, &link, listen, &id);
    let keepalive = packet::keepalive_timestamp(0xDEAD_BEEF);
    link.send_to(&keepalive, listen).expect("send KEEPALIVE");
    let (answer, _) = recv(&mut harness.driver, &link, TIMEOUT).expect("KEEPALIVE answer");
    assert_eq!(answer, keepalive.to_vec());
}

#[test]
fn udp_ack_batches_ten_packets() {
    let mut harness = Harness::new(Config::default());
    let link = harness.link();
    let listen = harness.listen();
    let id = register(&mut harness.driver, &link, listen);
    join(&mut harness.driver, &link, listen, &id);
    let sequences: Vec<u32> = (0x1000..0x100A).collect();
    for sequence in &sequences {
        link.send_to(&data_packet(*sequence), listen)
            .expect("send data");
    }
    let (answer, _) = recv(&mut harness.driver, &link, TIMEOUT).expect("ACK");
    match SrtlaPacket::parse(&answer) {
        Ok(SrtlaPacket::Ack(ack)) => {
            assert_eq!(ack.sequence_numbers().collect::<Vec<_>>(), sequences);
        }
        other => panic!("expected ACK, got {other:?}"),
    }
    assert!(
        recv(&mut harness.driver, &link, Duration::from_millis(100)).is_none(),
        "one batch produces exactly one ACK"
    );
}

#[test]
fn udp_upstream_control_reaches_every_link() {
    let mut harness = Harness::new(Config::default());
    let first = harness.link();
    let second = harness.link();
    let listen = harness.listen();
    let id = register(&mut harness.driver, &first, listen);
    join(&mut harness.driver, &first, listen, &id);
    join(&mut harness.driver, &second, listen, &id);

    // A forwarded packet teaches us the upstream socket's address.
    first.send_to(&data_packet(1), listen).expect("send data");
    let (_, upstream_addr) =
        recv(&mut harness.driver, &harness.upstream, TIMEOUT).expect("forwarded packet");

    let control = control_packet();
    harness
        .upstream
        .send_to(&control, upstream_addr)
        .expect("send upstream control");
    let (first_answer, _) = recv(&mut harness.driver, &first, TIMEOUT).expect("fanout to first");
    let (second_answer, _) = recv(&mut harness.driver, &second, TIMEOUT).expect("fanout to second");
    assert_eq!(first_answer, control);
    assert_eq!(second_answer, control);
}

#[test]
fn udp_link_timeout_removes_the_group() {
    let config = Config {
        link_timeout: Duration::from_millis(150),
        ..Config::default()
    };
    let mut harness = Harness::new(config);
    let link = harness.link();
    let listen = harness.listen();
    let id = register(&mut harness.driver, &link, listen);
    join(&mut harness.driver, &link, listen, &id);

    pump(&mut harness.driver, Duration::from_millis(400));

    let request = packet::reg2(&SENDER_ID, &id);
    link.send_to(&request, listen).expect("send REG2");
    let (answer, _) = recv(&mut harness.driver, &link, TIMEOUT).expect("an answer");
    assert_eq!(
        answer,
        packet::REG_NGP.to_vec(),
        "the group is gone after the last link timed out"
    );
}

#[test]
fn udp_pending_group_timeout_expires() {
    let config = Config {
        pending_group_timeout: Duration::from_millis(150),
        ..Config::default()
    };
    let mut harness = Harness::new(config);
    let link = harness.link();
    let listen = harness.listen();
    let id = register(&mut harness.driver, &link, listen);

    pump(&mut harness.driver, Duration::from_millis(400));

    let request = packet::reg2(&SENDER_ID, &id);
    link.send_to(&request, listen).expect("send REG2");
    let (answer, _) = recv(&mut harness.driver, &link, TIMEOUT).expect("an answer");
    assert_eq!(answer, packet::REG_NGP.to_vec());
}

#[test]
fn udp_links_per_group_are_limited() {
    let config = Config {
        max_links_per_group: 2,
        ..Config::default()
    };
    let mut harness = Harness::new(config);
    let first = harness.link();
    let second = harness.link();
    let third = harness.link();
    let listen = harness.listen();
    let id = register(&mut harness.driver, &first, listen);
    join(&mut harness.driver, &first, listen, &id);
    join(&mut harness.driver, &second, listen, &id);

    let request = packet::reg2(&SENDER_ID, &id);
    third.send_to(&request, listen).expect("send REG2");
    let (answer, _) = recv(&mut harness.driver, &third, TIMEOUT).expect("an answer");
    assert_eq!(answer, packet::REG_ERR.to_vec());
}

#[test]
fn udp_registration_is_rate_limited_per_source_ip() {
    let config = Config {
        registration_burst: 1,
        registration_per_second: 0,
        ..Config::default()
    };
    let mut harness = Harness::new(config);
    let first = harness.link();
    let second = harness.link();
    let listen = harness.listen();
    let _ = register(&mut harness.driver, &first, listen);

    let request = packet::reg1(&SENDER_ID, &[0u8; ID_LEN]);
    second.send_to(&request, listen).expect("send REG1");
    assert!(
        recv(&mut harness.driver, &second, Duration::from_millis(200)).is_none(),
        "the second registration from the same IP is limited"
    );
}
