// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Alexander Wagner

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

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use mio::net::UdpSocket;
use mio::{Events, Interest, Poll, Token};

use crate::receiver::{Action, Actions, Config, GroupKey, Receiver};

/// Token of the public SRTLA socket. Upstream sockets use `index + 1`.
const PUBLIC_TOKEN: Token = Token(0);

/// Largest UDP payload, used for the receive buffers.
const MAX_DATAGRAM: usize = 65536;

/// One upstream socket, connected to the SRT endpoint.
struct Upstream {
    group: GroupKey,
    socket: UdpSocket,
}

impl fmt::Debug for Upstream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Upstream")
            .field("group", &self.group)
            .field("socket", &self.socket)
            .finish()
    }
}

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
        let mut public = UdpSocket::bind(listen)?;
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
        })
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

        let timeout = match timeout {
            Some(timeout) => Some(timeout),
            None => self
                .receiver
                .next_deadline()
                .map(|deadline| deadline.saturating_duration_since(Instant::now())),
        };

        self.poll.poll(&mut self.events, timeout)?;
        self.tokens.clear();
        self.tokens
            .extend(self.events.iter().map(mio::event::Event::token));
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

    fn drain_public(&mut self) -> io::Result<()> {
        let mut buffer = [0u8; MAX_DATAGRAM];
        loop {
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
    }

    fn drain_upstream(&mut self, token: Token) -> io::Result<()> {
        let Some(index) = token.0.checked_sub(1) else {
            return Ok(());
        };
        let mut buffer = [0u8; MAX_DATAGRAM];
        loop {
            let received = match self.upstreams.get_mut(index) {
                Some(Some(upstream)) => upstream
                    .socket
                    .recv(&mut buffer)
                    .map(|len| (len, upstream.group)),
                _ => return Ok(()),
            };
            match received {
                Ok((len, group)) => {
                    let mut actions = Actions::new();
                    self.receiver
                        .handle_upstream(group, &buffer[..len], &mut actions);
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
                Action::Forward { group, datagram } => {
                    let index = self.ensure_upstream(group)?;
                    if let Some(Some(upstream)) = self.upstreams.get(index) {
                        send_best_effort(&upstream.socket, &datagram, |socket, bytes| {
                            socket.send(bytes)
                        });
                    }
                }
                Action::Send { to, datagram } => {
                    send_best_effort(&self.public, &datagram, |socket, bytes| {
                        socket.send_to(bytes, to)
                    });
                }
                Action::OpenGroup { group } => {
                    self.ensure_upstream(group)?;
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
        let mut socket = UdpSocket::bind(bind)?;
        socket.connect(self.upstream_addr)?;
        let index = match self.free.pop() {
            Some(index) => index,
            None => {
                self.upstreams.push(None);
                self.upstreams.len() - 1
            }
        };
        self.poll
            .registry()
            .register(&mut socket, Token(index + 1), Interest::READABLE)?;
        self.upstreams[index] = Some(Upstream { group, socket });
        self.by_group.insert(group, index);
        Ok(index)
    }

    fn close_upstream(&mut self, group: GroupKey) {
        let Some(index) = self.by_group.remove(&group) else {
            return;
        };
        let Some(upstream) = self.upstreams.get_mut(index).and_then(Option::take) else {
            return;
        };
        let Upstream { socket, .. } = upstream;
        let mut socket = socket;
        if let Err(error) = self.poll.registry().deregister(&mut socket) {
            tracing::debug!(%error, "deregistering an upstream socket failed");
        }
        drop(socket);
        // Slots are reused only after the current event batch, so a queued
        // event for the old socket can never be attributed to a new one.
        self.pending_free.push(index);
    }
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
