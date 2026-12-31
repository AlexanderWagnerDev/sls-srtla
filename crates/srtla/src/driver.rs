// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev

//! The I/O layer: one public UDP socket, one upstream UDP socket per group.
//!
//! [`Driver`] owns the [`Receiver`] and performs the [`Action`]s it produces:
//! forwards SRT datagrams to the group's SRT endpoint, sends SRTLA answers back
//! to the links, opens and closes upstream sockets, and fans the endpoint's
//! control packets out to every link of a group.
//!
//! Every socket is non-blocking and registered with mio. Errors on individual
//! datagrams are logged and skipped; only failures of the event loop itself are
//! returned.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use mio::net::UdpSocket;
use mio::{Events, Interest, Poll, Token};
use socket2::{Domain, Protocol, Socket, Type};

use crate::packet;
use crate::receiver::{Action, Actions, Config, GroupKey, Receiver};

/// Token of the public SRTLA socket. Upstream sockets use `index + 1`.
const PUBLIC_TOKEN: Token = Token(0);

/// Largest UDP payload, used for the receive buffers.
const MAX_DATAGRAM: usize = 65536;

/// Datagrams read from the public socket before the loop turns to its timers
/// and upstream sockets again.
const PUBLIC_BATCH: usize = 256;

/// Requested UDP socket buffer, in bytes.
///
/// A 4 MiB receive buffer absorbs scheduling bursts at bonded-ingest rates.
/// The OS may cap the request (Linux: `net.core.rmem_max`); a capped value is
/// still better than the default and is not an error.
const UDP_BUFFER_BYTES: usize = 4 * 1024 * 1024;

/// How long an identical upstream NAK is suppressed.
///
/// Deliberately short: SRT repeats a NAK because the retransmission has not
/// arrived yet, and those repeats must get through. This only drops copies
/// within one burst.
const NAK_DEDUP_WINDOW: Duration = Duration::from_millis(10);

/// One upstream socket, connected to the SRT endpoint.
struct Upstream {
    group: GroupKey,
    socket: UdpSocket,
    /// Exact-duplicate filter for the NAKs this group sends upstream.
    nak: NakDedup,
}

impl fmt::Debug for Upstream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Upstream")
            .field("group", &self.group)
            .field("socket", &self.socket)
            .finish()
    }
}

/// Upper bound on remembered NAKs inside one window.
const NAK_DEDUP_MAX: usize = 64;

/// Largest NAK payload kept for exact comparison. Larger control packets are
/// forwarded untouched.
const NAK_DEDUP_MAX_LEN: usize = 512;

/// Drops exact NAK repeats that arrive within [`NAK_DEDUP_WINDOW`].
#[derive(Debug, Default)]
struct NakDedup {
    recent: VecDeque<(Vec<u8>, Instant)>,
}

impl NakDedup {
    /// Whether this datagram should be forwarded.
    fn allow(&mut self, datagram: &[u8], now: Instant) -> bool {
        if !packet::is_srt_nak(datagram) {
            return true;
        }
        while let Some((_, at)) = self.recent.front() {
            if now.saturating_duration_since(*at) >= NAK_DEDUP_WINDOW {
                self.recent.pop_front();
            } else {
                break;
            }
        }
        if self
            .recent
            .iter()
            .any(|(last, _)| last.as_slice() == datagram)
        {
            return false;
        }
        if datagram.len() <= NAK_DEDUP_MAX_LEN {
            if self.recent.len() == NAK_DEDUP_MAX {
                self.recent.pop_front();
            }
            self.recent.push_back((datagram.to_vec(), now));
        }
        true
    }
}

/// Called when an upstream socket opens or closes: local port and link addresses.
type BindingObserver = Box<dyn FnMut(u16, Option<Vec<SocketAddr>>) + Send>;

/// A mio event loop around the SRTLA [`Receiver`].
pub struct Driver {
    poll: Poll,
    public: UdpSocket,
    upstream_addr: SocketAddr,
    receiver: Receiver,
    upstreams: Vec<Option<Upstream>>,
    by_group: HashMap<GroupKey, usize>,
    free: Vec<usize>,
    pending_free: Vec<usize>,
    events: Events,
    tokens: Vec<Token>,
    /// The last `drain_public` stopped at its batch limit, not at an empty
    /// socket. The poll is edge-triggered and will not report the rest, so the
    /// next round reads on without waiting.
    public_backlog: bool,
    /// Upstream sockets opened and closed so far.
    upstream_changes: u64,
    /// Called when an upstream socket is opened or closed, with its local port
    /// and current link addresses, so the server can resolve the group before
    /// any same-batch handshake is forwarded.
    binding_observer: Option<BindingObserver>,
}

impl fmt::Debug for Driver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Driver")
            .field("public", &self.public)
            .field("upstream_addr", &self.upstream_addr)
            .field("receiver", &self.receiver)
            .field("upstreams", &self.upstreams)
            .finish_non_exhaustive()
    }
}

impl Driver {
    /// Bind the public SRTLA socket and prepare the event loop.
    ///
    /// `listen` is the SRTLA port the sender talks to, `upstream` is the SRT
    /// endpoint each group's socket is connected to.
    pub fn new(listen: SocketAddr, upstream: SocketAddr, config: Config) -> io::Result<Self> {
        let poll = Poll::new()?;
        let mut public = bind_udp(listen)?;
        poll.registry()
            .register(&mut public, PUBLIC_TOKEN, Interest::READABLE)?;
        Ok(Self {
            poll,
            public,
            upstream_addr: upstream,
            receiver: Receiver::new(config),
            upstreams: Vec::new(),
            by_group: HashMap::new(),
            free: Vec::new(),
            pending_free: Vec::new(),
            events: Events::with_capacity(1024),
            tokens: Vec::new(),
            public_backlog: false,
            upstream_changes: 0,
            binding_observer: None,
        })
    }

    /// Observe group upstream sockets as soon as they open or close.
    pub fn set_binding_observer(
        &mut self,
        observer: impl FnMut(u16, Option<Vec<SocketAddr>>) + Send + 'static,
    ) {
        self.binding_observer = Some(Box::new(observer));
    }

    /// The address the public socket is bound to.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.public.local_addr()
    }

    /// The receiver state machine, for inspection.
    pub fn receiver(&self) -> &Receiver {
        &self.receiver
    }

    /// A snapshot of the receiver's counters.
    pub fn counters(&self) -> crate::receiver::Counters {
        self.receiver.counters()
    }

    /// Changes whenever [`Self::group_bindings`] or [`Self::group_links`] could:
    /// a group, a link or an upstream socket was added or removed. Both make
    /// system calls and allocate, so a caller that polls keeps their result
    /// until this value moves.
    pub fn topology(&self) -> u64 {
        // Both only ever grow, so their sum moves with either.
        self.receiver.topology() + self.upstream_changes
    }

    /// Each group's upstream socket local port and its uplink addresses.
    ///
    /// The server maps this port back to the real client: libsrt sees the
    /// loopback socket, and only this table knows which uplinks it belongs to.
    pub fn group_bindings(&self) -> Vec<(u16, Vec<SocketAddr>)> {
        let mut out = Vec::new();
        for upstream in self.upstreams.iter().flatten() {
            let Ok(local) = upstream.socket.local_addr() else {
                continue;
            };
            let uplinks: Vec<SocketAddr> = self.receiver.link_addresses(upstream.group).collect();
            out.push((local.port(), uplinks));
        }
        out
    }

    /// Each group's upstream socket local port and its group.
    pub fn group_links(&self) -> Vec<(u16, GroupKey)> {
        let mut out = Vec::new();
        for upstream in self.upstreams.iter().flatten() {
            let Ok(local) = upstream.socket.local_addr() else {
                continue;
            };
            out.push((local.port(), upstream.group));
        }
        out
    }

    /// Wait for and process one batch of events.
    ///
    /// With `timeout` `None`, the wait is bounded by the next receiver deadline,
    /// or unbounded when there is none.
    pub fn poll_once(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        let now = Instant::now();
        let mut actions = Actions::new();
        self.receiver.tick(now, &mut actions);
        self.dispatch(&mut actions)?;

        let timeout = if self.public_backlog {
            Some(Duration::ZERO)
        } else {
            poll_timeout(timeout, self.receiver.next_deadline(), Instant::now())
        };

        // An interrupted wait reports no events. That is not a failure: stopping
        // and resuming the process interrupts it even without a signal handler.
        if let Err(error) = self.poll.poll(&mut self.events, timeout)
            && error.kind() != io::ErrorKind::Interrupted
        {
            return Err(error);
        }
        self.tokens.clear();
        self.tokens
            .extend(self.events.iter().map(mio::event::Event::token));
        if self.public_backlog && !self.tokens.contains(&PUBLIC_TOKEN) {
            self.tokens.push(PUBLIC_TOKEN);
        }
        for index in 0..self.tokens.len() {
            let token = self.tokens[index];
            if token == PUBLIC_TOKEN {
                self.drain_public()?;
            } else {
                self.drain_upstream(token)?;
            }
        }

        self.free.append(&mut self.pending_free);
        Ok(())
    }

    /// Run forever.
    ///
    /// # Errors
    ///
    /// Returns when the event loop itself fails; per-datagram errors are logged
    /// and skipped.
    pub fn run(&mut self) -> io::Result<()> {
        loop {
            self.poll_once(None)?;
        }
    }

    /// Read datagrams from the public socket, at most [`PUBLIC_BATCH`] per
    /// call, so a flood there cannot starve the timers and the return path.
    fn drain_public(&mut self) -> io::Result<()> {
        let mut buffer = [0u8; MAX_DATAGRAM];
        self.public_backlog = false;
        for _ in 0..PUBLIC_BATCH {
            match self.public.recv_from(&mut buffer) {
                Ok((len, from)) => {
                    let now = Instant::now();
                    let mut actions = Actions::new();
                    self.receiver
                        .handle(from, &buffer[..len], now, &mut actions);
                    self.dispatch(&mut actions)?;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    tracing::debug!(%error, "receiving on the public socket failed");
                    return Ok(());
                }
            }
        }
        self.public_backlog = true;
        Ok(())
    }

    fn drain_upstream(&mut self, token: Token) -> io::Result<()> {
        let Some(index) = token.0.checked_sub(1) else {
            return Ok(());
        };
        let mut buffer = [0u8; MAX_DATAGRAM];
        loop {
            let received = match self.upstreams.get_mut(index) {
                Some(Some(upstream)) => upstream.socket.recv(&mut buffer).map(|len| {
                    let allowed = upstream.nak.allow(&buffer[..len], Instant::now());
                    (len, upstream.group, allowed)
                }),
                _ => return Ok(()),
            };
            match received {
                Ok((len, group, allowed)) => {
                    if !allowed {
                        continue;
                    }
                    let mut actions = Actions::new();
                    self.receiver.handle_upstream(
                        group,
                        &buffer[..len],
                        Instant::now(),
                        &mut actions,
                    );
                    self.dispatch(&mut actions)?;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    tracing::debug!(%error, "receiving on an upstream socket failed");
                    return Ok(());
                }
            }
        }
    }

    fn dispatch(&mut self, actions: &mut Actions) -> io::Result<()> {
        for action in actions.take() {
            match action {
                Action::Forward { group, datagram } => match self.ensure_upstream(group) {
                    Ok(index) => {
                        if let Some(Some(upstream)) = self.upstreams.get(index) {
                            send_best_effort(&upstream.socket, &datagram, |socket, bytes| {
                                socket.send(bytes)
                            });
                        }
                    }
                    Err(error) => tracing::debug!(
                        group = group.as_u64(),
                        %error,
                        "cannot open a group upstream socket; dropping datagram"
                    ),
                },
                Action::Send { to, datagram } => {
                    send_best_effort(&self.public, &datagram, |socket, bytes| {
                        socket.send_to(bytes, to)
                    });
                }
                Action::OpenGroup { group } => {
                    if let Err(error) = self.ensure_upstream(group) {
                        tracing::debug!(
                            group = group.as_u64(),
                            %error,
                            "cannot open a group upstream socket"
                        );
                    }
                }
                Action::CloseGroup { group } => self.close_upstream(group),
                Action::Fanout { group, datagram } => {
                    let addresses: Vec<SocketAddr> = self.receiver.link_addresses(group).collect();
                    for address in addresses {
                        send_best_effort(&self.public, &datagram, |socket, bytes| {
                            socket.send_to(bytes, address)
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// Return the upstream slot of a group, opening a socket if needed.
    fn ensure_upstream(&mut self, group: GroupKey) -> io::Result<usize> {
        if let Some(&index) = self.by_group.get(&group) {
            return Ok(index);
        }
        let bind = match self.upstream_addr {
            SocketAddr::V4(_) => SocketAddr::from(([0, 0, 0, 0], 0)),
            SocketAddr::V6(_) => SocketAddr::from(([0u16; 8], 0)),
        };
        // Per-group sockets keep the OS default: the large buffer is for the
        // shared public socket, and 4 MiB times every group would be a
        // memory multiplier at the documented scale.
        let mut socket = UdpSocket::bind(bind)?;
        socket.connect(self.upstream_addr)?;
        let local_port = socket.local_addr()?.port();
        let index = match self.free.pop() {
            Some(index) => index,
            None => {
                self.upstreams.push(None);
                self.upstreams.len() - 1
            }
        };
        if let Err(error) =
            self.poll
                .registry()
                .register(&mut socket, Token(index + 1), Interest::READABLE)
        {
            self.free.push(index);
            return Err(error);
        }
        self.upstream_changes += 1;
        self.upstreams[index] = Some(Upstream {
            group,
            socket,
            nak: NakDedup::default(),
        });
        self.by_group.insert(group, index);
        let uplinks: Vec<SocketAddr> = self.receiver.link_addresses(group).collect();
        if let Some(observer) = self.binding_observer.as_mut() {
            observer(local_port, Some(uplinks));
        }
        Ok(index)
    }

    fn close_upstream(&mut self, group: GroupKey) {
        let Some(index) = self.by_group.remove(&group) else {
            return;
        };
        self.upstream_changes += 1;
        let Some(upstream) = self.upstreams.get_mut(index).and_then(Option::take) else {
            return;
        };
        let Upstream { socket, .. } = upstream;
        let mut socket = socket;
        let local_port = socket.local_addr().ok().map(|a| a.port());
        if let Err(error) = self.poll.registry().deregister(&mut socket) {
            tracing::debug!(%error, "deregistering an upstream socket failed");
        }
        // Drop the mapping before the socket releases its port, so a local
        // process cannot bind the freed port while it is still authorised.
        if let Some(port) = local_port
            && let Some(observer) = self.binding_observer.as_mut()
        {
            observer(port, None);
        }
        drop(socket);
        // Slots are reused only after the current event batch, so a queued
        // event for the old socket can never be attributed to a new one.
        self.pending_free.push(index);
    }
}

/// The poll timeout: the caller's bound, shortened by the receiver's next
/// deadline.
fn poll_timeout(
    requested: Option<Duration>,
    deadline: Option<Instant>,
    now: Instant,
) -> Option<Duration> {
    let next = deadline.map(|deadline| deadline.saturating_duration_since(now));
    match (requested, next) {
        (Some(requested), Some(next)) => Some(requested.min(next)),
        (Some(requested), None) => Some(requested),
        (None, next) => next,
    }
}

/// Bind a non-blocking UDP socket with buffers sized for bursty media.
///
/// The standard library has no buffer setter, so `socket2` creates the socket
/// and `mio` takes it over afterwards. Buffer requests are best effort: the OS
/// may cap or refuse them and the socket still works.
fn bind_udp(address: SocketAddr) -> io::Result<UdpSocket> {
    let socket = Socket::new(
        Domain::for_address(address),
        Type::DGRAM,
        Some(Protocol::UDP),
    )?;
    if let Err(error) = socket.set_recv_buffer_size(UDP_BUFFER_BYTES) {
        tracing::debug!(%error, "could not raise the UDP receive buffer");
    }
    if let Err(error) = socket.set_send_buffer_size(UDP_BUFFER_BYTES) {
        tracing::debug!(%error, "could not raise the UDP send buffer");
    }
    socket.bind(&address.into())?;
    socket.set_nonblocking(true)?;
    Ok(UdpSocket::from_std(socket.into()))
}

/// Send one datagram, tolerating a full socket buffer and logging other errors.
fn send_best_effort<F>(socket: &UdpSocket, datagram: &[u8], send: F)
where
    F: FnOnce(&UdpSocket, &[u8]) -> io::Result<usize>,
{
    match send(socket, datagram) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        Err(error) => tracing::debug!(%error, "sending a datagram failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nak(sequence: u32) -> Vec<u8> {
        let mut datagram = vec![0x80, 0x03];
        datagram.extend_from_slice(&[0u8; 14]);
        datagram.extend_from_slice(&sequence.to_be_bytes());
        datagram
    }

    #[test]
    fn identical_naks_within_the_window_are_suppressed() {
        let now = Instant::now();
        let mut dedup = NakDedup::default();
        let datagram = nak(7);
        assert!(dedup.allow(&datagram, now));
        assert!(!dedup.allow(&datagram, now + NAK_DEDUP_WINDOW / 2));
        assert!(dedup.allow(&datagram, now + NAK_DEDUP_WINDOW));
    }

    #[test]
    fn an_interleaved_repeat_is_still_suppressed() {
        let now = Instant::now();
        let mut dedup = NakDedup::default();
        assert!(dedup.allow(&nak(1), now));
        assert!(dedup.allow(&nak(2), now));
        assert!(!dedup.allow(&nak(1), now + NAK_DEDUP_WINDOW / 2));
    }

    #[test]
    fn every_live_nak_is_remembered() {
        let now = Instant::now();
        let mut dedup = NakDedup::default();
        for sequence in 0..8 {
            assert!(dedup.allow(&nak(sequence), now));
        }
        for sequence in 0..8 {
            assert!(!dedup.allow(&nak(sequence), now), "NAK {sequence} repeats");
        }
    }

    #[test]
    fn an_oversized_nak_is_forwarded_but_not_remembered() {
        let now = Instant::now();
        let mut dedup = NakDedup::default();
        let mut big = nak(1);
        big.resize(NAK_DEDUP_MAX_LEN + 1, 0);
        assert!(dedup.allow(&big, now));
        assert!(dedup.allow(&big, now), "not remembered, so forwarded again");
    }

    #[test]
    fn a_flood_on_the_public_socket_is_read_in_batches_and_then_finished() {
        let upstream = std::net::UdpSocket::bind("127.0.0.1:0").expect("upstream");
        let mut driver = Driver::new(
            "127.0.0.1:0".parse().expect("listen"),
            upstream.local_addr().expect("upstream address"),
            Config::default(),
        )
        .expect("driver");
        let target = driver.public.local_addr().expect("public address");
        let sender = std::net::UdpSocket::bind("127.0.0.1:0").expect("sender");
        // Not SRTLA: each is read and dropped.
        for _ in 0..PUBLIC_BATCH * 2 + 10 {
            sender.send_to(&[0u8; 4], target).expect("send");
        }
        std::thread::sleep(Duration::from_millis(50));

        driver
            .poll_once(Some(Duration::from_secs(1)))
            .expect("poll");
        assert!(driver.public_backlog, "one round stops at the batch limit");
        // No new datagram arrives, so the poll reports nothing new: the rest
        // must still be read.
        for _ in 0..3 {
            driver
                .poll_once(Some(Duration::from_secs(1)))
                .expect("poll");
        }
        assert!(!driver.public_backlog);
        let mut buffer = [0u8; 16];
        assert_eq!(
            driver
                .public
                .recv_from(&mut buffer)
                .map_err(|e| e.kind())
                .err(),
            Some(io::ErrorKind::WouldBlock),
            "every datagram was read"
        );
    }

    #[test]
    fn an_unreachable_upstream_socket_does_not_stop_the_driver() {
        let upstream: SocketAddr = "255.255.255.255:9".parse().expect("broadcast upstream");
        let mut driver = Driver::new(
            "127.0.0.1:0".parse().expect("listen"),
            upstream,
            Config::default(),
        )
        .expect("driver");
        let target = driver.public.local_addr().expect("public address");
        let sender = std::net::UdpSocket::bind("127.0.0.1:0").expect("sender");
        sender
            .set_read_timeout(Some(Duration::from_secs(1)))
            .expect("read timeout");
        let sender_id = [0x42; crate::packet::ID_LEN];
        let reg1 = crate::packet::reg1(&sender_id, &[0; crate::packet::ID_LEN]);
        sender.send_to(&reg1, target).expect("send REG1");
        driver
            .poll_once(Some(Duration::from_millis(100)))
            .expect("poll after REG1");
        let mut reply = [0u8; crate::packet::REG_LEN];
        let (n, _) = sender.recv_from(&mut reply).expect("REG2");
        assert_eq!(n, crate::packet::REG_LEN);
        let receiver_id: [u8; crate::packet::ID_LEN] = reply
            [2 + crate::packet::ID_LEN..crate::packet::REG_LEN]
            .try_into()
            .expect("receiver id");
        let reg2 = crate::packet::reg2(&sender_id, &receiver_id);
        sender.send_to(&reg2, target).expect("send REG2");
        // The group opens an upstream socket; connect to the broadcast address
        // fails, which must be logged and skipped, not returned as fatal.
        driver
            .poll_once(Some(Duration::from_millis(100)))
            .expect("a failed group upstream socket must not stop the driver");
        assert!(driver.by_group.is_empty());
        assert!(driver.upstreams.is_empty());
    }

    #[test]
    fn a_receiver_deadline_shortens_an_explicit_poll_timeout() {
        let now = Instant::now();
        let requested = Duration::from_millis(100);
        assert_eq!(
            poll_timeout(Some(requested), Some(now + Duration::from_millis(20)), now),
            Some(Duration::from_millis(20))
        );
        assert_eq!(poll_timeout(Some(requested), None, now), Some(requested));
        assert_eq!(poll_timeout(None, Some(now), now), Some(Duration::ZERO));
    }

    #[test]
    fn a_different_nak_or_other_control_is_never_suppressed() {
        let now = Instant::now();
        let mut dedup = NakDedup::default();
        assert!(dedup.allow(&nak(7), now));
        assert!(dedup.allow(&nak(8), now), "a different NAK is not a repeat");
        let mut ack = nak(8);
        ack[1] = 0x02;
        assert!(dedup.allow(&ack, now), "only NAKs are filtered");
    }
}
