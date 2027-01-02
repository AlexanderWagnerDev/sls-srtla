// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 AlexanderWagnerDev
//! Statistics and socket configuration presets.
//!
//! `Stats` is a plain Rust struct with explicit fields: the C struct is not
//! exposed, so a libsrt update that appends fields cannot silently change the
//! meaning of a value the server publishes.

use std::time::Duration;

/// A snapshot of `srt_bistats` for one socket.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Stats {
    pub ms_timestamp: i64,
    pub pkt_sent_total: i64,
    pub pkt_recv_total: i64,
    pub pkt_sent_unique_total: i64,
    pub pkt_recv_unique_total: i64,
    pub byte_sent_total: u64,
    pub byte_recv_total: u64,
    pub byte_sent_unique_total: u64,
    pub byte_recv_unique_total: u64,
    pub pkt_rcv_loss_total: i64,
    pub byte_rcv_loss_total: u64,
    pub pkt_rcv_drop_total: i64,
    pub byte_rcv_drop_total: u64,
    pub pkt_retrans_total: i64,
    pub pkt_rcv_retrans: i64,
    /// Packet filter (FEC) control packets received
    /// (`pktRcvFilterExtraTotal`); `pkt_recv_total` includes them.
    pub pkt_rcv_filter_extra_total: i64,
    /// Packets the filter rebuilt (`pktRcvFilterSupplyTotal`);
    /// `pkt_recv_unique_total` includes them, `pkt_recv_total` does not.
    pub pkt_rcv_filter_supply_total: i64,
    pub pkt_reorder_distance: i64,
    pub pkt_reorder_tolerance: i64,
    /// Packets that arrived after their slot was already acknowledged or
    /// delivered and were discarded (`pktRcvBelated`).
    pub pkt_rcv_belated: i64,
    /// libsrt's smoothed lateness of those packets behind their delivery time,
    /// in milliseconds (`pktRcvAvgBelatedTime`).
    pub ms_rcv_avg_belated_time: f64,
    pub pkt_rcv_buf: i64,
    pub byte_rcv_buf: i64,
    pub ms_rcv_buf: i64,
    pub ms_rcv_tsbpd_delay: i64,
    pub pkt_snd_buf: i64,
    pub byte_snd_buf: i64,
    pub ms_snd_buf: i64,
    pub ms_snd_tsbpd_delay: i64,
    pub ms_rtt: f64,
    pub mbps_bandwidth: f64,
    pub mbps_recv_rate: f64,
    pub mbps_send_rate: f64,
    pub pkt_flow_window: i64,
    pub pkt_flight_size: i64,
    pub udp_snd_buffer_avail: i64,
    pub udp_rcv_buffer_avail: i64,
    pub byte_mss: i64,
}

impl Stats {
    #[must_use]
    pub fn from_raw(r: &srt_sys::CBytePerfMon) -> Self {
        Self {
            ms_timestamp: r.msTimeStamp,
            pkt_sent_total: r.pktSentTotal,
            pkt_recv_total: r.pktRecvTotal,
            pkt_sent_unique_total: r.pktSentUniqueTotal,
            pkt_recv_unique_total: r.pktRecvUniqueTotal,
            byte_sent_total: r.byteSentTotal,
            byte_recv_total: r.byteRecvTotal,
            byte_sent_unique_total: r.byteSentUniqueTotal,
            byte_recv_unique_total: r.byteRecvUniqueTotal,
            pkt_rcv_loss_total: i64::from(r.pktRcvLossTotal),
            byte_rcv_loss_total: r.byteRcvLossTotal,
            pkt_rcv_drop_total: i64::from(r.pktRcvDropTotal),
            byte_rcv_drop_total: r.byteRcvDropTotal,
            pkt_retrans_total: i64::from(r.pktRetransTotal),
            pkt_rcv_retrans: i64::from(r.pktRcvRetrans),
            pkt_rcv_filter_extra_total: i64::from(r.pktRcvFilterExtraTotal),
            pkt_rcv_filter_supply_total: i64::from(r.pktRcvFilterSupplyTotal),
            pkt_reorder_distance: i64::from(r.pktReorderDistance),
            pkt_reorder_tolerance: i64::from(r.pktReorderTolerance),
            pkt_rcv_belated: r.pktRcvBelated,
            ms_rcv_avg_belated_time: r.pktRcvAvgBelatedTime,
            pkt_rcv_buf: i64::from(r.pktRcvBuf),
            byte_rcv_buf: i64::from(r.byteRcvBuf),
            ms_rcv_buf: i64::from(r.msRcvBuf),
            ms_rcv_tsbpd_delay: i64::from(r.msRcvTsbPdDelay),
            pkt_snd_buf: i64::from(r.pktSndBuf),
            byte_snd_buf: i64::from(r.byteSndBuf),
            ms_snd_buf: i64::from(r.msSndBuf),
            ms_snd_tsbpd_delay: i64::from(r.msSndTsbPdDelay),
            ms_rtt: r.msRTT,
            mbps_bandwidth: r.mbpsBandwidth,
            mbps_recv_rate: r.mbpsRecvRate,
            mbps_send_rate: r.mbpsSendRate,
            pkt_flow_window: i64::from(r.pktFlowWindow),
            pkt_flight_size: i64::from(r.pktFlightSize),
            udp_snd_buffer_avail: i64::from(r.byteAvailSndBuf),
            udp_rcv_buffer_avail: i64::from(r.byteAvailRcvBuf),
            byte_mss: i64::from(r.byteMSS),
        }
    }

    /// Loss rate as a percentage of the unique packets expected.
    #[must_use]
    pub fn loss_rate_pct(&self) -> f64 {
        let expected = self.pkt_recv_total + self.pkt_rcv_loss_total;
        if expected <= 0 {
            return 0.0;
        }
        (self.pkt_rcv_loss_total as f64 / expected as f64) * 100.0
    }

    /// Payload bitrate over the lifetime of the connection, in kbit/s.
    #[must_use]
    pub fn lifetime_kbps(&self) -> u64 {
        if self.ms_timestamp <= 0 {
            return 0;
        }
        let bits = self.byte_sent_unique_total.max(self.byte_recv_unique_total) * 8;
        bits / self.ms_timestamp.max(1) as u64
    }
}

/// Message control subset that the media path consumes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MsgCtrl {
    /// Sender timestamp in microseconds, if the sender set one.
    pub srctime_us: u64,
    /// Packet sequence number of the first packet in the message, or -1.
    pub pktseq: i32,
}

/// Buffers computed from bitrate and latency instead of libsrt's defaults.
///
/// libsrt's default flight-control window is 8192 packets per socket, which at
/// 1000 sockets would address more than 10 GiB. The plan requires computing the
/// size from the configured maximum bitrate (`SERVER-ARCHITECTURE` §4.1):
///
/// `pkts = ceil((latency + 2*rtt) / 1000 * bitrate_bps / 8 / 1316 * 1.25)`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferPlan {
    pub flight_window: i32,
    pub recv_buffer: i32,
    pub send_buffer: i32,
    /// The latency the plan was computed for. A connection that negotiates a
    /// higher latency holds more data than the buffers fit, and libsrt drops
    /// the excess ("No room to store incoming packet").
    pub sized_for_latency_ms: u32,
}

const MTU_PAYLOAD: u64 = 1316;
const HEADROOM_NUM: u64 = 125;
const HEADROOM_DEN: u64 = 100;

impl BufferPlan {
    /// Compute buffers for one socket.
    ///
    /// `bitrate_kbps` is the stream's maximum, `latency_ms` the negotiated
    /// latency, `rtt_ms` the expected round-trip time.
    #[must_use]
    pub fn compute(bitrate_kbps: u32, latency_ms: u32, rtt_ms: u32) -> Self {
        let bitrate_bps = u64::from(bitrate_kbps) * 1000 / 8;
        let window_ms = u64::from(latency_ms) + 2 * u64::from(rtt_ms);
        // pkts = window_ms/1000 * bps / 1316 * 1.25, computed without floats.
        let packets = window_ms
            .saturating_mul(bitrate_bps)
            .saturating_mul(HEADROOM_NUM)
            .saturating_div(1000 * MTU_PAYLOAD * HEADROOM_DEN);
        let packets = packets.max(64).min(u64::from(i32::MAX as u32 / 2)) as i32;
        Self {
            flight_window: packets,
            // libsrt documents the buffer in bytes; give each packet a full MTU
            // plus a little slack for retransmission bursts.
            recv_buffer: packets.saturating_mul(1500).clamp(1500 * 64, i32::MAX / 2),
            send_buffer: packets.saturating_mul(1500).clamp(1500 * 64, i32::MAX / 2),
            sized_for_latency_ms: latency_ms,
        }
    }

    /// Apply the plan to a socket.
    ///
    /// # Errors
    /// Propagates option failures; a listener whose buffers cannot be sized must
    /// not start, because it would silently allocate libsrt defaults.
    pub fn apply(&self, socket: &crate::Socket) -> Result<(), crate::SrtError> {
        socket.set_int(srt_sys::SRTO_FC, self.flight_window)?;
        socket.set_int(srt_sys::SRTO_RCVBUF, self.recv_buffer)?;
        socket.set_int(srt_sys::SRTO_SNDBUF, self.send_buffer)?;
        Ok(())
    }
}

/// Everything the server configures on a live publisher listener.
#[derive(Debug, Clone)]
pub struct LiveOptions {
    pub latency_ms: u32,
    pub peer_latency_ms: u32,
    pub loss_max_ttl: i32,
    pub payload_size: i32,
    pub max_bitrate_kbps: u32,
    pub passphrase: Option<String>,
    pub pbkeylen: u8,
    pub enforced_encryption: bool,
    pub peer_idle_timeout_ms: Option<i32>,
    pub buffers: BufferPlan,
}

impl Default for LiveOptions {
    fn default() -> Self {
        Self {
            latency_ms: 2000,
            peer_latency_ms: 200,
            loss_max_ttl: 30,
            payload_size: 1316,
            max_bitrate_kbps: 6000,
            passphrase: None,
            pbkeylen: 32,
            enforced_encryption: true,
            peer_idle_timeout_ms: None,
            buffers: BufferPlan::compute(6000, 2000, 100),
        }
    }
}

impl LiveOptions {
    /// Configure a listener socket before binding.
    pub fn apply_listener(&self, socket: &crate::Socket) -> Result<(), crate::SrtError> {
        fn opt<T>(
            name: &'static str,
            result: Result<T, crate::SrtError>,
        ) -> Result<T, crate::SrtError> {
            result.inspect_err(|e| tracing::error!(option = name, error = %e, "SRT option failed"))
        }
        opt(
            "SRTO_TRANSTYPE",
            socket.set_int(srt_sys::SRTO_TRANSTYPE, srt_sys::SRTT_LIVE),
        )?;
        opt(
            "SRTO_RCVLATENCY",
            socket.set_int(srt_sys::SRTO_RCVLATENCY, self.latency_ms as i32),
        )?;
        opt(
            "SRTO_PEERLATENCY",
            socket.set_int(srt_sys::SRTO_PEERLATENCY, self.peer_latency_ms as i32),
        )?;
        opt(
            "SRTO_LOSSMAXTTL",
            socket.set_int(srt_sys::SRTO_LOSSMAXTTL, self.loss_max_ttl),
        )?;
        opt(
            "SRTO_PAYLOADSIZE",
            socket.set_int(srt_sys::SRTO_PAYLOADSIZE, self.payload_size),
        )?;
        // SRTO_MAXBW is an int64 option: passing an i32 makes libsrt reject the
        // length as bad parameters.
        opt("SRTO_MAXBW", socket.set_i64(srt_sys::SRTO_MAXBW, 0))?;
        opt("SRTO_RCVSYN", socket.set_bool(srt_sys::SRTO_RCVSYN, false))?;
        opt("SRTO_SNDSYN", socket.set_bool(srt_sys::SRTO_SNDSYN, false))?;
        opt(
            "SRTO_TLPKTDROP",
            socket.set_bool(srt_sys::SRTO_TLPKTDROP, true),
        )?;
        if let Some(ms) = self.peer_idle_timeout_ms {
            opt(
                "SRTO_PEERIDLETIMEO",
                socket.set_int(srt_sys::SRTO_PEERIDLETIMEO, ms),
            )?;
        }
        opt("buffers", self.buffers.apply(socket))?;
        if let Some(pass) = &self.passphrase {
            opt(
                "SRTO_PASSPHRASE",
                socket.set_string(srt_sys::SRTO_PASSPHRASE, pass),
            )?;
            opt(
                "SRTO_PBKEYLEN",
                socket.set_int(srt_sys::SRTO_PBKEYLEN, i32::from(self.pbkeylen)),
            )?;
            opt(
                "SRTO_ENFORCEDENCRYPTION",
                socket.set_bool(srt_sys::SRTO_ENFORCEDENCRYPTION, self.enforced_encryption),
            )?;
        }
        Ok(())
    }

    /// Configure an accepted publisher socket: the same receive behaviour.
    ///
    /// The buffers are applied again for completeness only. libsrt allocates
    /// them during the handshake from the listener's options, so they cannot
    /// grow for the negotiated latency here; the listener's plan has to cover
    /// the highest latency a publisher may negotiate.
    pub fn apply_accepted(&self, socket: &crate::Socket) -> Result<(), crate::SrtError> {
        socket.set_bool(srt_sys::SRTO_RCVSYN, false)?;
        socket.set_bool(srt_sys::SRTO_SNDSYN, false)?;
        socket.set_bool(srt_sys::SRTO_TLPKTDROP, true)?;
        self.buffers.apply(socket)?;
        Ok(())
    }

    /// Configure a player listener socket.
    ///
    /// `SRTO_LATENCY` sets both the receive and peer latency, which is what a
    /// player needs: its own buffer and the delay the sender applies must agree, or
    /// the receiver drops packets as too late.
    pub fn apply_player(
        &self,
        player_latency_ms: u32,
    ) -> impl Fn(&crate::Socket) -> Result<(), crate::SrtError> + '_ {
        move |socket: &crate::Socket| {
            socket.set_bool(srt_sys::SRTO_RCVSYN, false)?;
            socket.set_bool(srt_sys::SRTO_SNDSYN, false)?;
            socket.set_int(srt_sys::SRTO_LATENCY, player_latency_ms as i32)?;
            socket.set_int(srt_sys::SRTO_LOSSMAXTTL, self.loss_max_ttl)?;
            socket.set_bool(srt_sys::SRTO_TLPKTDROP, true)?;
            socket.set_i64(srt_sys::SRTO_MAXBW, 0)?;
            self.buffers.apply(socket)
        }
    }
}

/// Suggested defaults for a connection timeout.
#[must_use]
pub fn default_connect_timeout() -> Duration {
    Duration::from_millis(3000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_plan_matches_the_documented_example() {
        // 6 Mbit/s, 2000 ms latency, 100 ms RTT -> ~1567 packets, ~2.3 MiB.
        let plan = BufferPlan::compute(6000, 2000, 100);
        assert!((1560..=1575).contains(&plan.flight_window), "{plan:?}");
        let mib = plan.recv_buffer as f64 / (1024.0 * 1024.0);
        assert!((2.2..=2.4).contains(&mib), "{mib}");
    }

    #[test]
    fn buffer_plan_never_goes_below_a_floor() {
        let plan = BufferPlan::compute(0, 0, 0);
        assert_eq!(plan.flight_window, 64);
    }

    #[test]
    fn buffer_plan_does_not_overflow_on_absurd_input() {
        let plan = BufferPlan::compute(u32::MAX, u32::MAX, u32::MAX);
        assert!(plan.flight_window > 0);
        assert!(plan.recv_buffer > 0);
    }

    #[test]
    fn loss_rate_is_zero_without_expected_packets() {
        assert_eq!(Stats::default().loss_rate_pct(), 0.0);
    }

    #[test]
    fn loss_rate_uses_loss_plus_received() {
        let s = Stats {
            pkt_recv_total: 90,
            pkt_rcv_loss_total: 10,
            ..Stats::default()
        };
        assert!((s.loss_rate_pct() - 10.0).abs() < 1e-9);
    }
}
