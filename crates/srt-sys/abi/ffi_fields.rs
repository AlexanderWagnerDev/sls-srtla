// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
// The field lists of the ABI-critical C structs, in one place.
//
// Included by `src/lib.rs` (which expands each list into the Rust FFI type)
// and by `build.rs` (which expands the same list into a C mirror struct and
// static assertions against the real `srt.h`). A field can therefore never be
// in one declaration and missing from the other.
//
// Each list invokes the given macro with
//
// ```text
// <attributes>? <struct|typedef> <Name> { <field>: <rust type>, ... }
// ```
//
// `struct` means the C declaration is `struct <Name>`, `typedef` means the C
// declaration is a typedef of that name. The Rust type must map to a C type in
// `build.rs` (`c_type`); a new type is a build error, not a silent guess.

/// `struct CBytePerfMon` from `srtcore/srt.h` (also `SRT_TRACEBSTATS`).
///
/// All fields are listed, not only the ones the server reads: `srt_bistats`
/// writes the whole struct, so a partial definition would be a buffer overflow.
macro_rules! cbyteperfmon_fields {
    ($m:ident) => {
        $m! {
            #[doc = "`struct CBytePerfMon` / `SRT_TRACEBSTATS` from `srt.h`."]
            #[derive(Debug, Clone, Copy, Default)]
            struct CBytePerfMon {
                msTimeStamp: i64,
                pktSentTotal: i64,
                pktRecvTotal: i64,
                pktSndLossTotal: c_int,
                pktRcvLossTotal: c_int,
                pktRetransTotal: c_int,
                pktSentACKTotal: c_int,
                pktRecvACKTotal: c_int,
                pktSentNAKTotal: c_int,
                pktRecvNAKTotal: c_int,
                usSndDurationTotal: i64,
                pktSndDropTotal: c_int,
                pktRcvDropTotal: c_int,
                pktRcvUndecryptTotal: c_int,
                byteSentTotal: u64,
                byteRecvTotal: u64,
                byteRcvLossTotal: u64,
                byteRetransTotal: u64,
                byteSndDropTotal: u64,
                byteRcvDropTotal: u64,
                byteRcvUndecryptTotal: u64,
                pktSent: i64,
                pktRecv: i64,
                pktSndLoss: c_int,
                pktRcvLoss: c_int,
                pktRetrans: c_int,
                pktRcvRetrans: c_int,
                pktSentACK: c_int,
                pktRecvACK: c_int,
                pktSentNAK: c_int,
                pktRecvNAK: c_int,
                mbpsSendRate: f64,
                mbpsRecvRate: f64,
                usSndDuration: i64,
                pktReorderDistance: c_int,
                pktRcvAvgBelatedTime: f64,
                pktRcvBelated: i64,
                pktSndDrop: c_int,
                pktRcvDrop: c_int,
                pktRcvUndecrypt: c_int,
                byteSent: u64,
                byteRecv: u64,
                byteRcvLoss: u64,
                byteRetrans: u64,
                byteSndDrop: u64,
                byteRcvDrop: u64,
                byteRcvUndecrypt: u64,
                usPktSndPeriod: f64,
                pktFlowWindow: c_int,
                pktCongestionWindow: c_int,
                pktFlightSize: c_int,
                msRTT: f64,
                mbpsBandwidth: f64,
                byteAvailSndBuf: c_int,
                byteAvailRcvBuf: c_int,
                mbpsMaxBW: f64,
                byteMSS: c_int,
                pktSndBuf: c_int,
                byteSndBuf: c_int,
                msSndBuf: c_int,
                msSndTsbPdDelay: c_int,
                pktRcvBuf: c_int,
                byteRcvBuf: c_int,
                msRcvBuf: c_int,
                msRcvTsbPdDelay: c_int,
                pktSndFilterExtraTotal: c_int,
                pktRcvFilterExtraTotal: c_int,
                pktRcvFilterSupplyTotal: c_int,
                pktRcvFilterLossTotal: c_int,
                pktSndFilterExtra: c_int,
                pktRcvFilterExtra: c_int,
                pktRcvFilterSupply: c_int,
                pktRcvFilterLoss: c_int,
                pktReorderTolerance: c_int,
                pktSentUniqueTotal: i64,
                pktRecvUniqueTotal: i64,
                byteSentUniqueTotal: u64,
                byteRecvUniqueTotal: u64,
                pktSentUnique: i64,
                pktRecvUnique: i64,
                byteSentUnique: u64,
                byteRecvUnique: u64,
            }
        }
    };
}

/// `SRT_MSGCTRL` (`struct SRT_MsgCtrl_`) from `srtcore/srt.h`.
macro_rules! srt_msgctrl_fields {
    ($m:ident) => {
        $m! {
            #[doc = "`struct SRT_MSGCTRL` (`struct SRT_MsgCtrl_`) from `srt.h`."]
            #[derive(Debug, Clone, Copy)]
            typedef SRT_MSGCTRL {
                flags: c_int,
                msgttl: c_int,
                inorder: c_int,
                boundary: c_int,
                srctime: i64,
                pktseq: i32,
                msgno: i32,
                grpdata: *mut c_void,
                grpdata_size: usize,
            }
        }
    };
}

/// `SRT_EPOLL_EVENT` (`struct SRT_EPOLL_EVENT_STR`) from `srtcore/srt.h`.
macro_rules! srt_epoll_event_fields {
    ($m:ident) => {
        $m! {
            #[doc = "`struct SRT_EPOLL_EVENT` (`struct SRT_EPOLL_EVENT_STR`) from `srt.h`."]
            #[derive(Debug, Clone, Copy, Default)]
            typedef SRT_EPOLL_EVENT {
                fd: SRTSOCKET,
                events: c_int,
            }
        }
    };
}
