// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! Media buffers: a per-worker packet pool and the slow-player policy.
//!
//! The plan forbids a per-stream ring buffer and per-packet allocation
//! (`NFR-02`). A worker therefore owns one pool of fixed-size buffers, fills one
//! per received packet, and hands that same slice to every player of the stream.
//! libsrt copies into its send buffer, so the pool buffer is free again as soon as
//! the fan-out loop ends.
//!
//! The join cache is deliberately absent: it is an optional feature whose value
//! depends on a measurement (SRTLA-023), and adding it without that measurement
//! would be unverified complexity.

use std::time::{Duration, Instant};

/// Maximum payload of one SRT live packet: seven 188-byte MPEG-TS packets.
pub const MAX_PAYLOAD: usize = 1316;
/// Headroom above `MAX_PAYLOAD` so an oversized but legal packet is not truncated.
pub const BUFFER_SIZE: usize = 1500;
/// Buffers per worker. At 20 Mbit/s a full pool is a few milliseconds of stream,
/// which is what a single epoll round needs.
pub const POOL_SIZE: usize = 256;

/// A fixed pool of packet buffers owned by one worker thread.
///
/// Not `Sync`: it lives on the worker's stack, so there is no lock on the media
/// path at all.
pub struct PacketPool {
    buffers: Vec<[u8; BUFFER_SIZE]>,
    free: Vec<usize>,
    /// Index currently in use by the caller, if any.
    in_use: Option<usize>,
}

impl std::fmt::Debug for PacketPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PacketPool")
            .field("total", &self.buffers.len())
            .field("free", &self.free.len())
            .finish()
    }
}

impl PacketPool {
    /// Allocate the pool once, at worker start.
    #[must_use]
    pub fn new(size: usize) -> Self {
        // One allocation for the whole pool: a Vec of arrays, not of boxes.
        let buffers = vec![[0u8; BUFFER_SIZE]; size];
        Self {
            buffers,
            free: (0..size).rev().collect(),
            in_use: None,
        }
    }

    /// Borrow the next free buffer, or `None` when the pool is exhausted.
    ///
    /// Exhaustion means the worker is behind by more than the pool depth; the
    /// caller skips the packet and counts a drop rather than growing the pool.
    pub fn take(&mut self) -> Option<&mut [u8; BUFFER_SIZE]> {
        let idx = self.free.pop()?;
        self.in_use = Some(idx);
        Some(&mut self.buffers[idx])
    }

    /// Return the buffer taken by [`PacketPool::take`].
    pub fn release(&mut self) {
        if let Some(idx) = self.in_use.take() {
            self.free.push(idx);
        }
    }

    /// Number of buffers available.
    #[must_use]
    pub fn available(&self) -> usize {
        self.free.len()
    }
}

/// Tracks how often a player's send was refused and decides when to disconnect.
#[derive(Debug)]
pub struct SlowPlayer {
    drops: u64,
    sends: u64,
    window_start: Instant,
    window: Duration,
    threshold_pct: f64,
    /// Set once the player has been disconnected.
    evicted: bool,
}

impl SlowPlayer {
    /// `threshold_pct` is the drop ratio over `window` above which the player is
    /// disconnected (`SERVER-ARCHITECTURE` §4.2).
    #[must_use]
    pub fn new(window: Duration, threshold_pct: f64, now: Instant) -> Self {
        Self {
            drops: 0,
            sends: 0,
            window_start: now,
            window,
            threshold_pct: threshold_pct.clamp(0.0, 100.0),
            evicted: false,
        }
    }

    /// Record a successful send.
    pub fn sent(&mut self) {
        self.sends += 1;
    }

    /// Record a refused send (`SRT_EASYNCSND`).
    pub fn dropped(&mut self) {
        self.drops += 1;
    }

    /// Close the current window and decide.
    ///
    /// Returns `true` exactly once, on the call that decides to evict.
    pub fn evaluate(&mut self, now: Instant) -> bool {
        if self.evicted || now.saturating_duration_since(self.window_start) < self.window {
            return false;
        }
        let total = self.sends + self.drops;
        let ratio = if total == 0 {
            0.0
        } else {
            (self.drops as f64 / total as f64) * 100.0
        };
        self.sends = 0;
        self.drops = 0;
        self.window_start = now;
        if ratio > self.threshold_pct {
            self.evicted = true;
            return true;
        }
        false
    }

    #[must_use]
    pub fn is_evicted(&self) -> bool {
        self.evicted
    }
}

/// A stream's bitrate limiter.
#[derive(Debug)]
pub struct BitrateMeter {
    window: Duration,
    window_start: Instant,
    bytes: u64,
    limit_kbps: u32,
}

impl BitrateMeter {
    #[must_use]
    pub fn new(limit_kbps: u32, window: Duration, now: Instant) -> Self {
        Self {
            window,
            window_start: now,
            bytes: 0,
            limit_kbps,
        }
    }

    /// Add received bytes.
    pub fn add(&mut self, bytes: usize) {
        self.bytes += bytes as u64;
    }

    /// The window's length.
    #[must_use]
    pub fn window(&self) -> Duration {
        self.window
    }

    /// Close the window once it is full and return its kbit/s.
    ///
    /// `None` while the window is still open.
    pub fn close(&mut self, now: Instant) -> Option<u64> {
        if now.saturating_duration_since(self.window_start) < self.window {
            return None;
        }
        let secs = now
            .saturating_duration_since(self.window_start)
            .as_secs_f64()
            .max(0.001);
        let kbps = ((self.bytes as f64 * 8.0) / secs / 1000.0) as u64;
        self.bytes = 0;
        self.window_start = now;
        Some(kbps)
    }

    /// Whether a closed window's rate breaks the limit (never with limit 0).
    #[must_use]
    pub fn over_limit(&self, kbps: u64) -> bool {
        self.limit_kbps != 0 && kbps > u64::from(self.limit_kbps)
    }

    /// Close the window and return the measured kbit/s when the limit is exceeded.
    ///
    /// `None` means "window still open", "inside the limit" or "limit disabled".
    pub fn exceeded(&mut self, now: Instant) -> Option<u64> {
        self.close(now).filter(|&kbps| self.over_limit(kbps))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pool_hands_out_and_takes_back_buffers() {
        let mut pool = PacketPool::new(2);
        assert_eq!(pool.available(), 2);
        {
            let buf = pool.take().unwrap();
            buf[0] = 0x47;
        }
        pool.release();
        assert_eq!(pool.available(), 2);
        assert_eq!(pool.take().unwrap()[0], 0x47, "the buffer content survives");
        pool.release();
    }

    #[test]
    fn an_exhausted_pool_returns_none_instead_of_growing() {
        let mut pool = PacketPool::new(1);
        assert!(pool.take().is_some());
        assert!(pool.take().is_none());
        pool.release();
        assert!(pool.take().is_some());
    }

    #[test]
    fn a_fast_player_is_never_evicted() {
        let t0 = Instant::now();
        let mut p = SlowPlayer::new(Duration::from_millis(10), 5.0, t0);
        for _ in 0..100 {
            p.sent();
        }
        assert!(!p.evaluate(t0 + Duration::from_millis(20)));
        assert!(!p.is_evicted());
    }

    #[test]
    fn a_player_above_the_drop_ratio_is_evicted_once() {
        let t0 = Instant::now();
        let mut p = SlowPlayer::new(Duration::from_millis(10), 5.0, t0);
        for _ in 0..10 {
            p.sent();
        }
        for _ in 0..10 {
            p.dropped();
        }
        assert!(p.evaluate(t0 + Duration::from_millis(20)));
        assert!(p.is_evicted());
        // A second evaluation must not report a second eviction.
        assert!(!p.evaluate(t0 + Duration::from_millis(40)));
    }

    #[test]
    fn the_window_resets_after_each_evaluation() {
        let t0 = Instant::now();
        let mut p = SlowPlayer::new(Duration::from_millis(10), 50.0, t0);
        for _ in 0..10 {
            p.dropped();
        }
        assert!(p.evaluate(t0 + Duration::from_millis(20)));
        assert!(p.is_evicted());
    }

    #[test]
    fn the_bitrate_meter_measures_a_window() {
        let t0 = Instant::now();
        // 1000 kbit/s limit; 2 seconds of 200 kB = 1600 kbit/s.
        let mut m = BitrateMeter::new(1000, Duration::from_secs(2), t0);
        m.add(400_000);
        assert_eq!(
            m.exceeded(t0 + Duration::from_secs(1)),
            None,
            "window not closed"
        );
        let over = m.exceeded(t0 + Duration::from_secs(2));
        assert!(over.is_some_and(|v| v > 1000), "{over:?}");
    }

    #[test]
    fn the_bitrate_meter_reports_every_closed_window_even_inside_the_limit() {
        let t0 = Instant::now();
        // 10 000 kbit/s limit; 1 second of 125 kB = 1000 kbit/s.
        let mut m = BitrateMeter::new(10_000, Duration::from_secs(1), t0);
        m.add(125_000);
        assert_eq!(m.close(t0 + Duration::from_millis(500)), None);
        let kbps = m.close(t0 + Duration::from_secs(1));
        assert_eq!(kbps, Some(1000));
        assert!(!m.over_limit(1000));
        assert_eq!(
            m.close(t0 + Duration::from_secs(2)),
            Some(0),
            "the next window starts empty"
        );
    }

    #[test]
    fn a_zero_limit_disables_the_check() {
        let t0 = Instant::now();
        let mut m = BitrateMeter::new(0, Duration::from_secs(1), t0);
        m.add(10_000_000);
        assert_eq!(m.exceeded(t0 + Duration::from_secs(2)), None);
    }
}
