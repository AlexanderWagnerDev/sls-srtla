// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! The bridge between an SRTLA group and the internal SRT listener.
//!
//! Every SRTLA group forwards to the internal SRT listener over its own connected
//! UDP socket. libsrt therefore sees `127.0.0.1:<group port>` as the peer, and the
//! listen callback needs the real uplink addresses of that group. This module owns
//! that mapping.
//!
//! Two invariants make the design safe:
//!
//! 1. The internal listener binds loopback only, so a remote peer cannot reach it.
//! 2. The callback refuses any loopback peer whose port is not in the map, so a
//!    local process cannot impersonate a publisher.

use parking_lot::RwLock;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

/// Maps an internal loopback port to the uplink addresses of its SRTLA group.
#[derive(Debug, Default)]
pub struct RealPeer {
    groups: RwLock<HashMap<u16, Vec<IpAddr>>>,
}

impl RealPeer {
    /// An empty map.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Register the group that owns a local port.
    pub fn bind(&self, local_port: u16, uplinks: Vec<IpAddr>) {
        self.groups.write().insert(local_port, uplinks);
    }

    /// Replace the uplink list of a known group, keeping the port.
    pub fn update(&self, local_port: u16, uplinks: Vec<IpAddr>) {
        let mut map = self.groups.write();
        if let Some(slot) = map.get_mut(&local_port) {
            *slot = uplinks;
        }
    }

    /// Remove a group's mapping.
    pub fn unbind(&self, local_port: u16) {
        self.groups.write().remove(&local_port);
    }

    /// The primary uplink address for a loopback peer.
    ///
    /// The primary is the first registered link, which is what the ban list and
    /// the takeover check should see. `None` when the port is not a known group.
    #[must_use]
    pub fn primary(&self, local: SocketAddr) -> Option<IpAddr> {
        let port = local.port();
        self.groups
            .read()
            .get(&port)
            .and_then(|v| v.first().copied())
    }

    /// All uplinks of a loopback peer.
    #[must_use]
    pub fn all(&self, local: SocketAddr) -> Option<Vec<IpAddr>> {
        self.groups.read().get(&local.port()).cloned()
    }

    /// Whether a port belongs to a known group.
    #[must_use]
    pub fn knows(&self, local_port: u16) -> bool {
        self.groups.read().contains_key(&local_port)
    }

    /// Number of registered groups; for metrics.
    #[must_use]
    pub fn len(&self) -> usize {
        self.groups.read().len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.groups.read().is_empty()
    }
}

/// Live SRTLA state the API and `/metrics` read.
#[derive(Debug, Default)]
pub struct SrtlaStatus {
    counters: parking_lot::Mutex<srtla::receiver::Counters>,
    groups: std::sync::atomic::AtomicUsize,
    links: std::sync::atomic::AtomicUsize,
    throttled: std::sync::atomic::AtomicUsize,
    /// Per-stream link statistics, refreshed by the SRTLA thread. Swapped as a
    /// whole: that thread forwards the media of every bonded stream and must not
    /// wait for an API thread that is reading.
    per_stream: arc_swap::ArcSwap<LinksByStream>,
    /// Local port of a group's upstream socket to the stream it carries.
    stream_of_port: arc_swap::ArcSwap<HashMap<u16, i64>>,
    /// The receiver is not forwarding media; `/readyz` reports it.
    failed: std::sync::atomic::AtomicBool,
    /// Told about links that come and go; set once webhooks run.
    link_hook: std::sync::OnceLock<LinkHook>,
}

/// A link of a stream started or stopped delivering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct LinkChange {
    pub stream_id: i64,
    /// Same value as [`srtla::receiver::LinkStats::link_id`].
    pub link_id: u64,
    pub up: bool,
}

/// Who hears about links. Both run on the SRTLA thread and must not block.
pub struct LinkHook {
    /// Whether an SRTLA publisher is connected to a stream. Without one its
    /// links count as down, even if the sender keeps them alive.
    pub has_publisher: Box<dyn Fn(i64) -> bool + Send + Sync>,
    pub report: Box<dyn Fn(LinkChange) + Send + Sync>,
}

impl std::fmt::Debug for LinkHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LinkHook")
    }
}

/// How often the links are compared with the last known ones. The receiver
/// thread carries the media, so this does not run after every poll.
const LINK_CHECK_EVERY: Duration = Duration::from_millis(250);

/// Remembers which links delivered, to report only changes.
#[derive(Debug, Default)]
struct LinkWatch {
    active: std::collections::BTreeSet<(i64, u64)>,
}

impl LinkWatch {
    /// Compare with the current links. A stale link counts as down, and so does
    /// every link of a stream without a publisher.
    fn changes(
        &mut self,
        links: &LinksByStream,
        has_publisher: impl Fn(i64) -> bool,
    ) -> Vec<LinkChange> {
        let active = links
            .iter()
            .filter(|(stream_id, _)| has_publisher(**stream_id))
            .flat_map(|(stream_id, links)| {
                links
                    .iter()
                    .filter(|link| link.state == srtla::receiver::LinkState::Active)
                    .map(|link| (*stream_id, link.link_id))
            })
            .collect();
        let previous = std::mem::replace(&mut self.active, active);
        let change = |up| {
            move |&(stream_id, link_id): &(i64, u64)| LinkChange {
                stream_id,
                link_id,
                up,
            }
        };
        previous
            .difference(&self.active)
            .map(change(false))
            .chain(self.active.difference(&previous).map(change(true)))
            .collect()
    }
}

/// The links of every bonded stream.
type LinksByStream = HashMap<i64, Arc<Vec<srtla::receiver::LinkStats>>>;

impl SrtlaStatus {
    /// Store a fresh counter snapshot.
    pub fn update(
        &self,
        counters: srtla::receiver::Counters,
        groups: usize,
        links: usize,
        throttled: usize,
    ) {
        *self.counters.lock() = counters;
        self.groups
            .store(groups, std::sync::atomic::Ordering::Relaxed);
        self.links
            .store(links, std::sync::atomic::Ordering::Relaxed);
        self.throttled
            .store(throttled, std::sync::atomic::Ordering::Relaxed);
    }

    /// Record whether the receiver works.
    pub fn set_failed(&self, failed: bool) {
        self.failed
            .store(failed, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether the receiver stopped working.
    #[must_use]
    pub fn failed(&self) -> bool {
        self.failed.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[must_use]
    pub fn counters(&self) -> srtla::receiver::Counters {
        *self.counters.lock()
    }

    #[must_use]
    pub fn groups(&self) -> usize {
        self.groups.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[must_use]
    pub fn links(&self) -> usize {
        self.links.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Install the callbacks for links that come and go. Only the first ones
    /// count.
    pub fn set_link_hook(&self, hook: LinkHook) {
        let _ = self.link_hook.set(hook);
    }

    /// Remember that the group behind `local_port` carries `stream_id`.
    ///
    /// The internal gate calls this after it resolved the uplink, so the statistics
    /// aggregator can attribute a group's links to a stream.
    pub fn bind_stream(&self, local_port: u16, stream_id: i64) {
        self.stream_of_port.rcu(|bindings| {
            let mut bindings = HashMap::clone(bindings);
            bindings.insert(local_port, stream_id);
            bindings
        });
    }

    /// Drop a group's stream binding when the group disappears.
    pub fn unbind_port(&self, local_port: u16) {
        let before = self.stream_of_port.rcu(|bindings| {
            let mut bindings = HashMap::clone(bindings);
            bindings.remove(&local_port);
            bindings
        });
        if let Some(stream_id) = before.get(&local_port) {
            self.per_stream.rcu(|links| {
                let mut links = LinksByStream::clone(links);
                links.remove(stream_id);
                links
            });
        }
    }

    /// Replace the per-stream statistics.
    pub fn set_per_stream(&self, stats: LinksByStream) {
        self.per_stream.store(Arc::new(stats));
    }

    /// Link statistics for one stream, if the SRTLA receiver knows it.
    #[must_use]
    pub fn links_for(&self, stream_id: i64) -> Option<Arc<Vec<srtla::receiver::LinkStats>>> {
        self.per_stream.load().get(&stream_id).cloned()
    }

    /// Port-to-stream bindings, for the aggregator.
    #[must_use]
    pub fn bindings(&self) -> Arc<HashMap<u16, i64>> {
        self.stream_of_port.load_full()
    }

    /// Links currently demoted by the ACK throttle, for `/metrics`.
    #[must_use]
    pub fn throttled_links(&self) -> usize {
        self.throttled.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Handle the runtime keeps to stop the SRTLA thread.
#[derive(Debug)]
pub struct SrtlaHandle {
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    pub status: Arc<SrtlaStatus>,
    pub upstream_addr: SocketAddr,
}

impl SrtlaHandle {
    /// Signal the SRTLA thread and wait for it.
    pub fn shutdown(mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Marks the receiver as failed when its thread panics.
struct FailOnPanic(Arc<SrtlaStatus>);

impl Drop for FailOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.set_failed(true);
        }
    }
}

/// Pause between two attempts while the receiver cannot poll its sockets.
const POLL_RETRY: Duration = Duration::from_millis(100);

/// Start the SRTLA receiver on its own thread.
///
/// The upstream target is the internal loopback SRT listener. After every poll the
/// driver publishes its group→uplink bindings into `real_peer`, which is what lets
/// the listen callback resolve the real client address of an SRTLA publisher.
///
/// # Errors
/// Fails when the socket cannot be bound.
pub fn spawn(
    listen: SocketAddr,
    upstream: SocketAddr,
    receiver_cfg: srtla::Config,
    status: Arc<SrtlaStatus>,
    real_peer: Arc<RealPeer>,
) -> Result<SrtlaHandle, String> {
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let status_thread = Arc::clone(&status);
    let mut driver =
        srtla::Driver::new(listen, upstream, receiver_cfg).map_err(|e| e.to_string())?;
    let bound = driver.local_addr().map_err(|e| e.to_string())?;
    let observer_peer = Arc::clone(&real_peer);
    let observer_status = Arc::clone(&status);
    driver.set_binding_observer(move |port, uplinks| {
        observe_binding(&observer_peer, &observer_status, port, uplinks);
    });

    let thread = std::thread::Builder::new()
        .name("srtla-rx".into())
        .spawn(move || {
            let _fail_on_panic = FailOnPanic(Arc::clone(&status_thread));
            // Ports currently bound to a group.
            let mut known: std::collections::HashSet<u16> = std::collections::HashSet::new();
            let mut groups = Vec::new();
            let mut links = 0;
            let mut topology = None;
            let mut link_watch = LinkWatch::default();
            let mut links_checked: Option<std::time::Instant> = None;
            while !stop_thread.load(std::sync::atomic::Ordering::Relaxed) {
                if let Err(e) = driver.poll_once(Some(Duration::from_millis(100))) {
                    // Ending the thread would end SRTLA until a restart.
                    if !status_thread.failed() {
                        tracing::error!(error = %e, "srtla poll failed; retrying");
                        status_thread.set_failed(true);
                    }
                    std::thread::sleep(POLL_RETRY);
                    continue;
                }
                if status_thread.failed() {
                    tracing::info!("srtla receiver works again");
                    status_thread.set_failed(false);
                }
                // This runs after every poll, in the path of the media, so what
                // only changes with a group or a link is not rebuilt until then.
                let current = Some(driver.topology());
                if topology != current {
                    topology = current;
                    known = publish_bindings(&driver, known, &real_peer, &status_thread);
                    groups = driver.group_links();
                    links = groups
                        .iter()
                        .map(|(_, g)| driver.receiver().link_count(*g))
                        .sum();
                }
                status_thread.update(
                    driver.counters(),
                    driver.receiver().group_count(),
                    links,
                    driver.receiver().throttled_links(),
                );

                // Publish per-link statistics for every group a stream is bound to,
                // so `stats.v1` reports real links instead of `null`.
                let port_to_stream = status_thread.bindings();
                if !port_to_stream.is_empty() {
                    status_thread.set_per_stream(links_by_stream(
                        driver.receiver(),
                        &groups,
                        &port_to_stream,
                    ));
                }
                if let Some(hook) = status_thread.link_hook.get()
                    && links_checked.is_none_or(|at| at.elapsed() >= LINK_CHECK_EVERY)
                {
                    links_checked = Some(std::time::Instant::now());
                    let links = status_thread.per_stream.load();
                    for change in link_watch.changes(&links, &hook.has_publisher) {
                        (hook.report)(change);
                    }
                }
            }
            // Drop every mapping before the driver closes its sockets.
            for port in known {
                real_peer.unbind(port);
                status_thread.unbind_port(port);
            }
        })
        .map_err(|e| e.to_string())?;

    tracing::info!(addr = %bound, upstream = %upstream, "SRTLA receiver started");
    Ok(SrtlaHandle {
        stop,
        thread: Some(thread),
        status,
        upstream_addr: bound,
    })
}

/// Keep the real-peer map and stream status bindings in line with one group.
fn observe_binding(
    real_peer: &RealPeer,
    status: &SrtlaStatus,
    port: u16,
    uplinks: Option<Vec<SocketAddr>>,
) {
    match uplinks {
        Some(addresses) => {
            let ips: Vec<IpAddr> = addresses.into_iter().map(|a| a.ip()).collect();
            if real_peer.knows(port) {
                real_peer.update(port, ips);
            } else {
                real_peer.bind(port, ips);
            }
        }
        None => {
            real_peer.unbind(port);
            status.unbind_port(port);
        }
    }
}

/// Bring the uplink map in line with the driver's groups; returns their ports.
///
/// A port that disappears from the driver must disappear from the map, otherwise
/// a stale entry could authorise a new publisher against an old uplink.
fn publish_bindings(
    driver: &srtla::Driver,
    known: std::collections::HashSet<u16>,
    real_peer: &RealPeer,
    status: &SrtlaStatus,
) -> std::collections::HashSet<u16> {
    let bindings = driver.group_bindings();
    let mut current = std::collections::HashSet::with_capacity(bindings.len());
    for (port, uplinks) in bindings {
        current.insert(port);
        let ips: Vec<IpAddr> = uplinks.into_iter().map(|a| a.ip()).collect();
        if known.contains(&port) {
            real_peer.update(port, ips);
        } else {
            real_peer.bind(port, ips);
        }
    }
    for stale in known.difference(&current) {
        real_peer.unbind(*stale);
        status.unbind_port(*stale);
    }
    current
}

/// The current link statistics of every group that carries a stream.
fn links_by_stream(
    receiver: &srtla::receiver::Receiver,
    groups: &[(u16, srtla::receiver::GroupKey)],
    port_to_stream: &HashMap<u16, i64>,
) -> LinksByStream {
    let now = std::time::Instant::now();
    let mut by_stream = LinksByStream::with_capacity(port_to_stream.len());
    for (port, group) in groups {
        if let Some(stream_id) = port_to_stream.get(port) {
            // Two groups can carry one stream while a sender reconnects.
            let links = by_stream.entry(*stream_id).or_default();
            Arc::make_mut(links).extend(receiver.link_stats(*group, now));
        }
    }
    by_stream
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn link_changes_are_reported_once_and_a_stale_link_is_down() {
        use srtla::receiver::{LinkState, LinkStats};
        let link = |link_id, state| LinkStats {
            link_id,
            state,
            age_ms: 0,
            uptime_ms: 0,
            retrans_pkts: 0,
            rtt_ms: None,
            duplicate_pkts: 0,
            throughput_kbit_s: None,
            unique_kbit_s: None,
            share_pct: None,
            jitter_ms: None,
            owd_rel_ms: None,
            ack_stride: 10,
        };
        let change = |link_id, up| LinkChange {
            stream_id: 1,
            link_id,
            up,
        };
        let links = |list: Vec<LinkStats>| LinksByStream::from([(1, Arc::new(list))]);
        let live = |_| true;
        let mut watch = LinkWatch::default();
        let both = links(vec![link(7, LinkState::Active), link(8, LinkState::Active)]);
        assert_eq!(
            watch.changes(&both, live),
            [change(7, true), change(8, true)]
        );
        assert!(watch.changes(&both, live).is_empty());
        let one_stale = links(vec![link(7, LinkState::Active), link(8, LinkState::Stale)]);
        assert_eq!(watch.changes(&one_stale, live), [change(8, false)]);
        assert_eq!(watch.changes(&both, live), [change(8, true)]);
        assert_eq!(
            watch.changes(&LinksByStream::new(), live),
            [change(7, false), change(8, false)],
            "a closed group takes its links down"
        );
        assert!(
            watch.changes(&both, |_| false).is_empty(),
            "links without a publisher are not up"
        );
        assert_eq!(watch.changes(&both, live).len(), 2);
        assert_eq!(
            watch.changes(&both, |_| false),
            [change(7, false), change(8, false)],
            "links that outlive their publisher are down"
        );
    }

    #[test]
    fn a_closed_group_takes_its_links_out_of_the_stats() {
        let status = SrtlaStatus::default();
        status.bind_stream(4000, 1);
        status.bind_stream(4001, 2);
        let links = || Arc::new(Vec::new());
        status.set_per_stream(HashMap::from([(1, links()), (2, links())]));
        status.unbind_port(4000);
        assert!(status.links_for(1).is_none());
        assert!(
            status.links_for(2).is_some(),
            "the other stream keeps its own"
        );
        assert_eq!(*status.bindings(), HashMap::from([(4001, 2)]));
        // A port nobody bound changes nothing.
        status.unbind_port(9);
        assert!(status.links_for(2).is_some());
    }

    #[test]
    fn a_bound_port_resolves_to_its_primary_uplink() {
        let map = RealPeer::new();
        map.bind(40001, vec![ip("203.0.113.7"), ip("198.51.100.9")]);
        let local: SocketAddr = "127.0.0.1:40001".parse().unwrap();
        assert_eq!(map.primary(local), Some(ip("203.0.113.7")));
        assert_eq!(map.all(local).unwrap().len(), 2);
    }

    #[test]
    fn an_unknown_port_has_no_uplink_and_is_refused() {
        let map = RealPeer::new();
        let local: SocketAddr = "127.0.0.1:65000".parse().unwrap();
        assert_eq!(map.primary(local), None);
        assert!(!map.knows(65000));
    }

    #[test]
    fn unbinding_removes_the_mapping() {
        let map = RealPeer::new();
        map.bind(1, vec![ip("203.0.113.1")]);
        assert!(map.knows(1));
        map.unbind(1);
        assert!(!map.knows(1));
    }

    #[test]
    fn updating_replaces_the_uplinks_of_a_known_port() {
        let map = RealPeer::new();
        map.bind(7, vec![ip("203.0.113.1")]);
        map.update(7, vec![ip("203.0.113.2"), ip("203.0.113.3")]);
        let local: SocketAddr = "127.0.0.1:7".parse().unwrap();
        assert_eq!(map.primary(local), Some(ip("203.0.113.2")));
    }

    #[test]
    fn an_empty_uplink_list_yields_no_primary() {
        let map = RealPeer::new();
        map.bind(9, Vec::new());
        let local: SocketAddr = "127.0.0.1:9".parse().unwrap();
        assert_eq!(map.primary(local), None);
        assert!(map.knows(9));
    }

    #[test]
    fn a_closed_group_unbinds_its_stream_status_binding() {
        let peer = RealPeer::new();
        let status = SrtlaStatus::default();
        status.bind_stream(4000, 1);
        status.set_per_stream(HashMap::from([(1, Arc::new(Vec::new()))]));
        observe_binding(
            &peer,
            &status,
            4000,
            Some(vec!["127.0.0.1:4000".parse().unwrap()]),
        );
        assert!(peer.knows(4000));
        observe_binding(&peer, &status, 4000, None);
        assert!(!peer.knows(4000));
        assert!(
            status.links_for(1).is_none(),
            "a closed group must not leave its port attributed to the old stream"
        );
        assert!(!status.bindings().contains_key(&4000));
    }
}
