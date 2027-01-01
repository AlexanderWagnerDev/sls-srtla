// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 AlexanderWagnerDev

//! SRTLA wire format: classification, parsing and construction.
//!
//! Every parser validates a length before it indexes, so arbitrary UDP input
//! cannot panic. Parsed packets borrow from the input datagram; builders return
//! owned bytes.

/// Length of one SRTLA identifier (sender or receiver ID).
pub const ID_LEN: usize = 128;

/// Length of a REG1 or REG2 datagram: the type plus two identifiers.
pub const REG_LEN: usize = 2 + 2 * ID_LEN;

/// Length of an SRT header. Anything shorter is not an SRT datagram.
pub const SRT_HEADER_LEN: usize = 16;

/// Maximum number of sequence numbers in one SRTLA ACK.
pub const ACK_MAX_SEQS: usize = 10;

/// Length of the fixed part of an SRTLA ACK (type and reserved field).
pub const ACK_HEADER_LEN: usize = 4;

/// Length of the largest SRTLA ACK.
pub const ACK_MAX_LEN: usize = ACK_HEADER_LEN + 4 * ACK_MAX_SEQS;

/// Length of the timestamped KEEPALIVE.
pub const KEEPALIVE_TIMESTAMP_LEN: usize = 10;

/// Length of a KEEPALIVE padded to 32 bytes: it has a timestamp, but no
/// statistics that this receiver reads.
pub const KEEPALIVE_32_LEN: usize = 32;

/// Length of the extended KEEPALIVE.
pub const KEEPALIVE_EXTENDED_LEN: usize = 38;

/// Magic value that marks an extended KEEPALIVE.
pub const KEEPALIVE_EXTENDED_MAGIC: u16 = 0xC01F;

/// Version of the extended KEEPALIVE statistics.
pub const KEEPALIVE_EXTENDED_VERSION: u16 = 0x0001;

/// Every type in this range belongs to SRTLA, implemented or not.
pub const SRTLA_TYPE_RANGE: std::ops::RangeInclusive<u16> = 0x9000..=0x92FF;

/// KEEPALIVE: a bare type, an optional timestamp, or extended statistics.
pub const TYPE_KEEPALIVE: u16 = 0x9000;
/// ACK: the receiver acknowledges data packets of one link.
pub const TYPE_ACK: u16 = 0x9100;
/// REG1: a sender asks for a group.
pub const TYPE_REG1: u16 = 0x9200;
/// REG2: a receiver answers REG1, and a sender confirms or joins.
pub const TYPE_REG2: u16 = 0x9201;
/// REG3: the REG2 was accepted, the link is in the group.
pub const TYPE_REG3: u16 = 0x9202;
/// REG_ERR: the request conflicts with the receiver's state.
pub const TYPE_REG_ERR: u16 = 0x9210;
/// REG_NGP: no group pending for the named receiver ID.
pub const TYPE_REG_NGP: u16 = 0x9211;
/// REG_NAK: reserved. A receiver must never send it.
pub const TYPE_REG_NAK: u16 = 0x9212;

/// REG3, ready to send.
pub const REG3: [u8; 2] = [0x92, 0x02];
/// REG_ERR, ready to send.
pub const REG_ERR: [u8; 2] = [0x92, 0x10];
/// REG_NGP, ready to send.
pub const REG_NGP: [u8; 2] = [0x92, 0x11];

/// Why a datagram is not a valid SRTLA packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    /// The datagram ends before a field it must contain.
    #[error("datagram is {len} bytes, need at least {needed}")]
    Truncated {
        /// Bytes the field needs.
        needed: usize,
        /// Bytes present.
        len: usize,
    },
    /// The header names a type SRTLA does not define.
    #[error("0x{0:04X} is not an SRTLA type")]
    UnknownType(u16),
    /// A known type with a length it cannot have.
    #[error("SRTLA type 0x{ty:04X} cannot be {len} bytes")]
    BadLength {
        /// The type from the header.
        ty: u16,
        /// The length present.
        len: usize,
    },
    /// An ACK outside the allowed sequence count.
    #[error("ACK carries {0} sequence numbers, allowed is 1..=10")]
    BadAckCount(usize),
}

/// The SRTLA packet types of the protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SrtlaType {
    /// `0x9000`
    Keepalive,
    /// `0x9100`
    Ack,
    /// `0x9200`
    Reg1,
    /// `0x9201`
    Reg2,
    /// `0x9202`
    Reg3,
    /// `0x9210`
    RegErr,
    /// `0x9211`
    RegNgp,
    /// `0x9212`, reserved.
    RegNak,
}

impl SrtlaType {
    /// The type a wire header carries, or `None` for a type SRTLA does not
    /// define.
    pub fn from_u16(value: u16) -> Option<Self> {
        match value {
            TYPE_KEEPALIVE => Some(Self::Keepalive),
            TYPE_ACK => Some(Self::Ack),
            TYPE_REG1 => Some(Self::Reg1),
            TYPE_REG2 => Some(Self::Reg2),
            TYPE_REG3 => Some(Self::Reg3),
            TYPE_REG_ERR => Some(Self::RegErr),
            TYPE_REG_NGP => Some(Self::RegNgp),
            TYPE_REG_NAK => Some(Self::RegNak),
            _ => None,
        }
    }

    /// The 16-bit value of this type.
    pub fn to_u16(self) -> u16 {
        match self {
            Self::Keepalive => TYPE_KEEPALIVE,
            Self::Ack => TYPE_ACK,
            Self::Reg1 => TYPE_REG1,
            Self::Reg2 => TYPE_REG2,
            Self::Reg3 => TYPE_REG3,
            Self::RegErr => TYPE_REG_ERR,
            Self::RegNgp => TYPE_REG_NGP,
            Self::RegNak => TYPE_REG_NAK,
        }
    }
}

/// What one UDP payload arriving at the SRTLA port is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Datagram<'a> {
    /// An SRT data packet (top bit clear), at least 16 bytes. Forward as-is.
    SrtData(&'a [u8]),
    /// An SRT control packet that is not SRTLA, at least 16 bytes. Forward.
    SrtControl(&'a [u8]),
    /// A valid SRTLA packet.
    Srtla(SrtlaPacket<'a>),
    /// Not usable: too short, or a malformed SRTLA packet.
    Drop,
}

/// Classify one UDP payload.
///
/// The first bit separates SRT data from SRT control, SRTLA types occupy the
/// control space, and anything that is neither a valid SRTLA packet nor at
/// least one SRT header is dropped.
pub fn classify(datagram: &[u8]) -> Datagram<'_> {
    let Some(&first) = datagram.first() else {
        return Datagram::Drop;
    };
    if first & 0x80 == 0 {
        return if datagram.len() >= SRT_HEADER_LEN {
            Datagram::SrtData(datagram)
        } else {
            Datagram::Drop
        };
    }
    if datagram.len() < 2 {
        return Datagram::Drop;
    }
    let ty = u16::from_be_bytes([datagram[0], datagram[1]]);
    match SrtlaType::from_u16(ty) {
        Some(_) => match SrtlaPacket::parse(datagram) {
            Ok(packet) => Datagram::Srtla(packet),
            Err(_) => Datagram::Drop,
        },
        // The rest of the SRTLA range: not implemented here, and not SRT either.
        None if SRTLA_TYPE_RANGE.contains(&ty) => Datagram::Drop,
        None => {
            if datagram.len() >= SRT_HEADER_LEN {
                Datagram::SrtControl(datagram)
            } else {
                Datagram::Drop
            }
        }
    }
}

/// A parsed SRTLA packet, borrowing the datagram it was parsed from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SrtlaPacket<'a> {
    /// `0x9000`, echoed byte for byte when it arrives on a registered link.
    Keepalive(Keepalive<'a>),
    /// `0x9100`.
    Ack(Ack<'a>),
    /// `0x9200`.
    Reg1 {
        /// The sender's group identifier.
        sender_id: &'a [u8; ID_LEN],
    },
    /// `0x9201`.
    Reg2 {
        /// The sender ID echoed from REG1.
        sender_id: &'a [u8; ID_LEN],
        /// The receiver's group identifier.
        receiver_id: &'a [u8; ID_LEN],
    },
    /// `0x9202`.
    Reg3,
    /// `0x9210`.
    RegErr,
    /// `0x9211`.
    RegNgp,
    /// `0x9212`, reserved.
    RegNak,
}

impl<'a> SrtlaPacket<'a> {
    /// Parse and validate one SRTLA packet.
    ///
    /// # Errors
    ///
    /// Returns a [`ParseError`] when the datagram is truncated, names an
    /// unknown type, or has a length the type cannot have.
    pub fn parse(datagram: &'a [u8]) -> Result<Self, ParseError> {
        let ty = u16_at(datagram, 0)?;
        let kind = SrtlaType::from_u16(ty).ok_or(ParseError::UnknownType(ty))?;
        match kind {
            SrtlaType::Keepalive => Keepalive::parse(datagram).map(Self::Keepalive),
            SrtlaType::Ack => Ack::parse(datagram).map(Self::Ack),
            SrtlaType::Reg1 => {
                expect_len(datagram, REG_LEN, ty)?;
                Ok(Self::Reg1 {
                    sender_id: array_at(datagram, 2)?,
                })
            }
            SrtlaType::Reg2 => {
                expect_len(datagram, REG_LEN, ty)?;
                Ok(Self::Reg2 {
                    sender_id: array_at(datagram, 2)?,
                    receiver_id: array_at(datagram, 2 + ID_LEN)?,
                })
            }
            SrtlaType::Reg3 => {
                expect_len(datagram, 2, ty)?;
                Ok(Self::Reg3)
            }
            SrtlaType::RegErr => {
                expect_len(datagram, 2, ty)?;
                Ok(Self::RegErr)
            }
            SrtlaType::RegNgp => {
                expect_len(datagram, 2, ty)?;
                Ok(Self::RegNgp)
            }
            SrtlaType::RegNak => {
                expect_len(datagram, 2, ty)?;
                Ok(Self::RegNak)
            }
        }
    }
}

/// A KEEPALIVE, kept as raw bytes so it can be echoed unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Keepalive<'a> {
    raw: &'a [u8],
}

impl<'a> Keepalive<'a> {
    fn parse(datagram: &'a [u8]) -> Result<Self, ParseError> {
        // The payload belongs to the sender and may have any length.
        if datagram.len() < 2 {
            return Err(ParseError::Truncated {
                needed: 2,
                len: datagram.len(),
            });
        }
        Ok(Self { raw: datagram })
    }

    /// The bytes as received. An answer is this slice repeated byte for byte.
    pub fn raw(self) -> &'a [u8] {
        self.raw
    }

    /// The sender's millisecond timestamp, if this form carries one. It is
    /// private to the sender and must not be compared with a local clock.
    ///
    /// Only the known lengths have one: the payload of any other KEEPALIVE is
    /// opaque, so its bytes are never read as a time.
    pub fn timestamp(self) -> Option<u64> {
        if !matches!(
            self.raw.len(),
            KEEPALIVE_TIMESTAMP_LEN | KEEPALIVE_32_LEN | KEEPALIVE_EXTENDED_LEN
        ) {
            return None;
        }
        let bytes = self.raw.get(2..KEEPALIVE_TIMESTAMP_LEN)?;
        let array: [u8; 8] = bytes.try_into().ok()?;
        Some(u64::from_be_bytes(array))
    }

    /// The extended statistics, if this is the extended form and its magic and
    /// version are correct.
    pub fn stats(self) -> Option<KeepaliveStats> {
        if self.raw.len() != KEEPALIVE_EXTENDED_LEN {
            return None;
        }
        if u16_at(self.raw, 10).ok()? != KEEPALIVE_EXTENDED_MAGIC {
            return None;
        }
        if u16_at(self.raw, 12).ok()? != KEEPALIVE_EXTENDED_VERSION {
            return None;
        }
        Some(KeepaliveStats {
            timestamp: self.timestamp()?,
            connection_id: u32_at(self.raw, 14).ok()?,
            window: u32_at(self.raw, 18).ok()?,
            in_flight: u32_at(self.raw, 22).ok()?,
            rtt: u32_at(self.raw, 26).ok()?,
            nak_count: u32_at(self.raw, 30).ok()?,
            bitrate: u32_at(self.raw, 34).ok()?,
        })
    }
}

/// The informational fields of an extended KEEPALIVE.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeepaliveStats {
    /// The sender's millisecond timestamp.
    pub timestamp: u64,
    /// The sender's connection identifier.
    pub connection_id: u32,
    /// The sender's flow window.
    pub window: u32,
    /// Packets in flight.
    pub in_flight: u32,
    /// Round-trip time estimate.
    pub rtt: u32,
    /// NAKs sent.
    pub nak_count: u32,
    /// Estimated bitrate.
    pub bitrate: u32,
}

/// An ACK.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ack<'a> {
    raw: &'a [u8],
}

impl<'a> Ack<'a> {
    fn parse(datagram: &'a [u8]) -> Result<Self, ParseError> {
        if datagram.len() < ACK_HEADER_LEN {
            return Err(ParseError::Truncated {
                needed: ACK_HEADER_LEN,
                len: datagram.len(),
            });
        }
        let remainder = datagram.len() - ACK_HEADER_LEN;
        if !remainder.is_multiple_of(4) {
            return Err(ParseError::BadLength {
                ty: TYPE_ACK,
                len: datagram.len(),
            });
        }
        let count = remainder / 4;
        if !(1..=ACK_MAX_SEQS).contains(&count) {
            return Err(ParseError::BadAckCount(count));
        }
        Ok(Self { raw: datagram })
    }

    /// The reserved field. It is `0x0000` in a well-formed ACK.
    pub fn reserved(self) -> u16 {
        u16_at(self.raw, 2).unwrap_or(0)
    }

    /// How many sequence numbers the ACK carries.
    pub fn count(self) -> usize {
        self.raw
            .len()
            .saturating_sub(ACK_HEADER_LEN)
            .saturating_div(4)
    }

    /// The acknowledged sequence numbers, in the order they appear.
    pub fn sequence_numbers(self) -> impl Iterator<Item = u32> + 'a {
        self.raw
            .get(ACK_HEADER_LEN..)
            .unwrap_or(&[])
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| u32::from_be_bytes(*chunk))
    }
}

/// Build a REG1 datagram.
pub fn reg1(sender_id: &[u8; ID_LEN], filler: &[u8; ID_LEN]) -> [u8; REG_LEN] {
    let mut datagram = [0u8; REG_LEN];
    datagram[0..2].copy_from_slice(&TYPE_REG1.to_be_bytes());
    datagram[2..2 + ID_LEN].copy_from_slice(sender_id);
    datagram[2 + ID_LEN..].copy_from_slice(filler);
    datagram
}

/// Build a REG2 datagram.
pub fn reg2(sender_id: &[u8; ID_LEN], receiver_id: &[u8; ID_LEN]) -> [u8; REG_LEN] {
    let mut datagram = [0u8; REG_LEN];
    datagram[0..2].copy_from_slice(&TYPE_REG2.to_be_bytes());
    datagram[2..2 + ID_LEN].copy_from_slice(sender_id);
    datagram[2 + ID_LEN..].copy_from_slice(receiver_id);
    datagram
}

/// Build an ACK from 1 to 10 sequence numbers.
///
/// Returns `None` when the count is outside that range.
pub fn ack(sequence_numbers: &[u32]) -> Option<Vec<u8>> {
    if sequence_numbers.is_empty() || sequence_numbers.len() > ACK_MAX_SEQS {
        return None;
    }
    let mut datagram = Vec::with_capacity(ACK_HEADER_LEN + 4 * sequence_numbers.len());
    datagram.extend_from_slice(&TYPE_ACK.to_be_bytes());
    datagram.extend_from_slice(&0u16.to_be_bytes());
    for sequence in sequence_numbers {
        datagram.extend_from_slice(&sequence.to_be_bytes());
    }
    Some(datagram)
}

/// Build a bare KEEPALIVE.
pub fn keepalive_bare() -> [u8; 2] {
    TYPE_KEEPALIVE.to_be_bytes()
}

/// Build a timestamped KEEPALIVE.
pub fn keepalive_timestamp(timestamp: u64) -> [u8; KEEPALIVE_TIMESTAMP_LEN] {
    let mut datagram = [0u8; KEEPALIVE_TIMESTAMP_LEN];
    datagram[0..2].copy_from_slice(&TYPE_KEEPALIVE.to_be_bytes());
    datagram[2..].copy_from_slice(&timestamp.to_be_bytes());
    datagram
}

/// Build an extended KEEPALIVE carrying statistics.
pub fn keepalive_extended(stats: &KeepaliveStats) -> [u8; KEEPALIVE_EXTENDED_LEN] {
    let mut datagram = [0u8; KEEPALIVE_EXTENDED_LEN];
    datagram[0..2].copy_from_slice(&TYPE_KEEPALIVE.to_be_bytes());
    datagram[2..10].copy_from_slice(&stats.timestamp.to_be_bytes());
    datagram[10..12].copy_from_slice(&KEEPALIVE_EXTENDED_MAGIC.to_be_bytes());
    datagram[12..14].copy_from_slice(&KEEPALIVE_EXTENDED_VERSION.to_be_bytes());
    datagram[14..18].copy_from_slice(&stats.connection_id.to_be_bytes());
    datagram[18..22].copy_from_slice(&stats.window.to_be_bytes());
    datagram[22..26].copy_from_slice(&stats.in_flight.to_be_bytes());
    datagram[26..30].copy_from_slice(&stats.rtt.to_be_bytes());
    datagram[30..34].copy_from_slice(&stats.nak_count.to_be_bytes());
    datagram[34..38].copy_from_slice(&stats.bitrate.to_be_bytes());
    datagram
}

fn expect_len(datagram: &[u8], expected: usize, ty: u16) -> Result<(), ParseError> {
    if datagram.len() == expected {
        Ok(())
    } else {
        Err(ParseError::BadLength {
            ty,
            len: datagram.len(),
        })
    }
}

fn u16_at(datagram: &[u8], offset: usize) -> Result<u16, ParseError> {
    array_at(datagram, offset).map(|array| u16::from_be_bytes(*array))
}

fn u32_at(datagram: &[u8], offset: usize) -> Result<u32, ParseError> {
    array_at(datagram, offset).map(|array| u32::from_be_bytes(*array))
}

fn array_at<const N: usize>(datagram: &[u8], offset: usize) -> Result<&[u8; N], ParseError> {
    let end = offset.saturating_add(N);
    let slice = datagram.get(offset..end).ok_or(ParseError::Truncated {
        needed: end,
        len: datagram.len(),
    })?;
    slice.try_into().map_err(|_| ParseError::Truncated {
        needed: end,
        len: datagram.len(),
    })
}

/// SRT control types whose packets carry no control information field.
///
/// The SRT specification (draft-sharabayko-srt, section 3.2) defines no
/// payload for KEEPALIVE (`0x0001`), SHUTDOWN (`0x0005`) and ACKACK
/// (`0x0006`): everything they say is in the 16-byte header. libsrt, however,
/// discards any control packet whose payload is empty or not a multiple of
/// four bytes, because its own sender always adds four zero bytes. A sender
/// that follows the specification to the letter then loses its ACKACKs, and
/// with them the RTT measurement.
const SRT_CTRL_HEADER_ONLY: [u16; 3] = [0x8001, 0x8005, 0x8006];

/// Length of the zero filler that makes a header-only control packet
/// acceptable to libsrt: one 32-bit word, as libsrt sends it itself.
pub const SRT_CTRL_FILLER_LEN: usize = 4;

/// Whether a datagram is a header-only SRT KEEPALIVE, SHUTDOWN or ACKACK: an
/// SRT control packet of exactly one header with one of those types.
#[must_use]
pub fn is_header_only_control(datagram: &[u8]) -> bool {
    datagram.len() == SRT_HEADER_LEN
        && SRT_CTRL_HEADER_ONLY.contains(&u16::from_be_bytes([datagram[0], datagram[1]]))
}

/// Whether a datagram is an SRT NAK, the report of missing packets.
#[must_use]
pub fn is_srt_nak(datagram: &[u8]) -> bool {
    datagram.get(..2) == Some(&[0x80, 0x03])
}

/// Offset of the request type inside an SRT handshake datagram.
const SRT_HS_REQUEST_AT: usize = SRT_HEADER_LEN + 20;

/// Offset of the first extension: the 16-byte header and the 48-byte body.
const SRT_HS_EXTENSIONS_AT: usize = SRT_HEADER_LEN + 48;

/// The request type of a handshake that concludes a connection.
const SRT_HS_CONCLUSION: u32 = 0xFFFF_FFFF;

/// Extension types: the accepting side's answer and the packet filter.
const SRT_HS_EXT_RESPONSE: u16 = 2;
const SRT_HS_EXT_FILTER: u16 = 7;

/// Flag in the answer: the endpoint repeats its NAKs periodically.
const SRT_HS_FLAG_NAKREPORT: u32 = 0x10;

/// What an accepting SRT endpoint told the sender about the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SrtSession {
    /// The endpoint's receive latency in ms.
    pub latency_ms: u16,
    /// The endpoint repeats its NAKs until a gap is closed.
    pub periodic_nak: bool,
    /// A packet filter (FEC) is active; it changes when NAKs are sent.
    pub packet_filter: bool,
}

/// Read the session settings from the handshake an SRT endpoint concludes a
/// connection with. `None` for every other datagram.
///
/// A conclusion without a readable answer gives the default: latency 0 and no
/// periodic NAK.
#[must_use]
pub fn srt_accepted_session(datagram: &[u8]) -> Option<SrtSession> {
    if !is_srt_handshake(datagram) || read_u32(datagram, SRT_HS_REQUEST_AT)? != SRT_HS_CONCLUSION {
        return None;
    }
    let mut session = SrtSession::default();
    let mut rest = datagram.get(SRT_HS_EXTENSIONS_AT..).unwrap_or_default();
    // Each extension: type and length in 32-bit words, then the content.
    while let Some(head) = read_u32(rest, 0) {
        let length = usize::from(head as u16) * 4;
        let Some(content) = rest.get(4..4 + length) else {
            break;
        };
        match (head >> 16) as u16 {
            SRT_HS_EXT_RESPONSE => {
                if let (Some(flags), Some(latency)) = (read_u32(content, 4), read_u32(content, 8)) {
                    session.periodic_nak = flags & SRT_HS_FLAG_NAKREPORT != 0;
                    session.latency_ms = (latency >> 16) as u16;
                }
            }
            SRT_HS_EXT_FILTER => session.packet_filter = true,
            _ => {}
        }
        rest = &rest[4 + length..];
    }
    Some(session)
}

fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
    let word = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(word.try_into().ok()?))
}

/// SRT control type HANDSHAKE (`0x0000`) with the control bit set.
const SRT_CTRL_HANDSHAKE: u16 = 0x8000;

/// Whether a datagram is an SRT HANDSHAKE: a caller starts, or restarts, an
/// SRT session with it, and with a new session come new sequence numbers.
#[must_use]
pub fn is_srt_handshake(datagram: &[u8]) -> bool {
    datagram.len() >= SRT_HEADER_LEN
        && u16::from_be_bytes([datagram[0], datagram[1]]) == SRT_CTRL_HANDSHAKE
}

/// The datagram as libsrt accepts it: a header-only KEEPALIVE, SHUTDOWN or
/// ACKACK gets [`SRT_CTRL_FILLER_LEN`] zero bytes appended, anything else is
/// copied unchanged. The header, and with it every value libsrt reads from
/// these packets, stays as the sender wrote it.
#[must_use]
pub fn srt_for_libsrt(datagram: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(datagram.len() + SRT_CTRL_FILLER_LEN);
    out.extend_from_slice(datagram);
    if is_header_only_control(datagram) {
        out.extend_from_slice(&[0; SRT_CTRL_FILLER_LEN]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const SENDER_ID: [u8; ID_LEN] = [0x11; ID_LEN];
    const RECEIVER_ID: [u8; ID_LEN] = [0x22; ID_LEN];

    fn stats() -> KeepaliveStats {
        KeepaliveStats {
            timestamp: 0x0102_0304_0506_0708,
            connection_id: 1,
            window: 2,
            in_flight: 3,
            rtt: 4,
            nak_count: 5,
            bitrate: 6,
        }
    }

    #[test]
    fn reg_fmt_01_reg1_roundtrip() {
        let filler = [0x33; ID_LEN];
        let datagram = reg1(&SENDER_ID, &filler);
        assert_eq!(datagram.len(), REG_LEN);
        match SrtlaPacket::parse(&datagram) {
            Ok(SrtlaPacket::Reg1 { sender_id }) => assert_eq!(sender_id, &SENDER_ID),
            other => panic!("expected REG1, got {other:?}"),
        }
    }

    #[test]
    fn reg_fmt_01_reg1_wrong_length_is_rejected() {
        let valid = reg1(&SENDER_ID, &[0; ID_LEN]);
        for len in [0, 1, 2, 130, 257, 259, 300] {
            let mut datagram = valid.to_vec();
            datagram.resize(len, 0);
            assert!(
                SrtlaPacket::parse(&datagram).is_err(),
                "REG1 of {len} bytes must not parse"
            );
        }
    }

    #[test]
    fn reg_fmt_02_reg2_roundtrip() {
        let datagram = reg2(&SENDER_ID, &RECEIVER_ID);
        assert_eq!(datagram.len(), REG_LEN);
        match SrtlaPacket::parse(&datagram) {
            Ok(SrtlaPacket::Reg2 {
                sender_id,
                receiver_id,
            }) => {
                assert_eq!(sender_id, &SENDER_ID);
                assert_eq!(receiver_id, &RECEIVER_ID);
            }
            other => panic!("expected REG2, got {other:?}"),
        }
    }

    #[test]
    fn reg_fmt_02_reg2_wrong_length_is_rejected() {
        let valid = reg2(&SENDER_ID, &RECEIVER_ID);
        for len in [0, 1, 2, 130, 257, 259, 258 + 4] {
            let mut datagram = valid.to_vec();
            datagram.resize(len, 0);
            assert!(
                SrtlaPacket::parse(&datagram).is_err(),
                "REG2 of {len} bytes must not parse"
            );
        }
    }

    #[test]
    fn reg_fmt_03_keepalive_forms_roundtrip() {
        let forms = [
            keepalive_bare().to_vec(),
            keepalive_timestamp(42).to_vec(),
            keepalive_extended(&stats()).to_vec(),
        ];
        for form in forms {
            match SrtlaPacket::parse(&form) {
                Ok(SrtlaPacket::Keepalive(keepalive)) => {
                    assert_eq!(keepalive.raw(), &form[..], "the raw bytes are preserved");
                }
                other => panic!("expected KEEPALIVE, got {other:?}"),
            }
        }
    }

    #[test]
    fn reg_ka_02_keepalive_of_unknown_length_is_accepted_but_opaque() {
        for len in [3, 4, 9, 11, 31, 33, 37, 39, 100] {
            let mut datagram = vec![0xA5u8; len];
            datagram[0..2].copy_from_slice(&TYPE_KEEPALIVE.to_be_bytes());
            match SrtlaPacket::parse(&datagram) {
                Ok(SrtlaPacket::Keepalive(keepalive)) => {
                    assert_eq!(keepalive.raw(), &datagram[..]);
                    assert_eq!(keepalive.timestamp(), None, "{len} bytes");
                    assert_eq!(keepalive.stats(), None, "{len} bytes");
                }
                other => panic!("KEEPALIVE of {len} bytes must parse, got {other:?}"),
            }
        }
        for datagram in [&[][..], &[0x90][..]] {
            assert!(SrtlaPacket::parse(datagram).is_err());
        }
    }

    #[test]
    fn reg_fmt_03_keepalive_32_is_echoed_like_the_other_forms() {
        // A receiver may pad a KEEPALIVE to 32 bytes; the timestamp stays.
        let mut datagram = [0u8; 32];
        datagram[0..2].copy_from_slice(&TYPE_KEEPALIVE.to_be_bytes());
        datagram[2..10].copy_from_slice(&7u64.to_be_bytes());
        match classify(&datagram) {
            Datagram::Srtla(SrtlaPacket::Keepalive(keepalive)) => {
                assert_eq!(keepalive.raw(), &datagram[..], "echoed byte for byte");
                assert_eq!(keepalive.timestamp(), Some(7));
                assert_eq!(keepalive.stats(), None, "only the 38-byte form has stats");
            }
            other => panic!("a 32-byte KEEPALIVE must be accepted, got {other:?}"),
        }
    }

    #[test]
    fn an_unknown_type_in_the_srtla_range_is_dropped_not_forwarded() {
        // `0x9000..=0x92FF` belongs to SRTLA; a type there that the receiver does
        // not implement is not an SRT control packet.
        for ty in [0x9001u16, 0x9101, 0x91FF, 0x9203, 0x920F, 0x9213, 0x92FF] {
            let mut datagram = [0u8; SRT_HEADER_LEN];
            datagram[0..2].copy_from_slice(&ty.to_be_bytes());
            assert!(
                matches!(classify(&datagram), Datagram::Drop),
                "type {ty:#06x} must be dropped"
            );
        }
        // Real SRT control types around the range still pass.
        for ty in [0x8002u16, 0x8FFF, 0x9300, 0xFFFF] {
            let mut datagram = [0u8; SRT_HEADER_LEN];
            datagram[0..2].copy_from_slice(&ty.to_be_bytes());
            assert!(
                matches!(classify(&datagram), Datagram::SrtControl(_)),
                "type {ty:#06x} must be forwarded"
            );
        }
    }

    #[test]
    fn reg_fmt_04_reg_nak_is_recognised() {
        match SrtlaPacket::parse(&[0x92, 0x12]) {
            Ok(SrtlaPacket::RegNak) => {}
            other => panic!("expected REG_NAK, got {other:?}"),
        }
        assert!(
            matches!(classify(&[0x92, 0x12]), Datagram::Srtla(_)),
            "REG_NAK belongs to the SRTLA type space"
        );
        // There is deliberately no builder for it: a receiver must never send it.
    }

    #[test]
    fn reg_fmt_05_ack_reserved_field_is_zero() {
        let datagram = ack(&[1, 2, 3]).expect("valid ACK");
        assert_eq!(&datagram[2..4], &[0, 0]);
        match SrtlaPacket::parse(&datagram) {
            Ok(SrtlaPacket::Ack(ack)) => assert_eq!(ack.reserved(), 0),
            other => panic!("expected ACK, got {other:?}"),
        }
    }

    #[test]
    fn reg_fmt_06_ack_length_is_4_plus_4n() {
        for count in 1..=ACK_MAX_SEQS {
            let sequences: Vec<u32> = (0..count as u32).collect();
            let datagram = ack(&sequences).expect("valid ACK");
            assert_eq!(datagram.len(), 4 + 4 * count);
            assert!(datagram.len() <= ACK_MAX_LEN);
            match SrtlaPacket::parse(&datagram) {
                Ok(SrtlaPacket::Ack(parsed)) => {
                    assert_eq!(parsed.count(), count);
                    assert_eq!(parsed.sequence_numbers().collect::<Vec<_>>(), sequences);
                }
                other => panic!("expected ACK, got {other:?}"),
            }
        }
    }

    #[test]
    fn reg_fmt_06_ack_with_zero_or_eleven_sequences_is_rejected() {
        assert!(ack(&[]).is_none());
        let eleven: Vec<u32> = (0..11).collect();
        assert!(ack(&eleven).is_none());
        let mut datagram = ack(&[0]).expect("one sequence");
        datagram.extend_from_slice(&[0; 40]);
        assert!(matches!(
            SrtlaPacket::parse(&datagram),
            Err(ParseError::BadAckCount(11))
        ));
    }

    #[test]
    fn reg_fmt_06_ack_with_misaligned_length_is_rejected() {
        for len in [0, 1, 2, 3, 5, 6, 7, 9] {
            let mut datagram = vec![0u8; len];
            if len >= 2 {
                datagram[0..2].copy_from_slice(&TYPE_ACK.to_be_bytes());
            }
            assert!(
                SrtlaPacket::parse(&datagram).is_err(),
                "ACK of {len} bytes must not parse"
            );
        }
    }

    #[test]
    fn reg_ext_01_stats_require_magic_and_version() {
        let datagram = keepalive_extended(&stats());
        match SrtlaPacket::parse(&datagram) {
            Ok(SrtlaPacket::Keepalive(keepalive)) => {
                assert_eq!(keepalive.stats(), Some(stats()));
            }
            other => panic!("expected KEEPALIVE, got {other:?}"),
        }

        let mut wrong_magic = datagram;
        wrong_magic[10..12].copy_from_slice(&0x0000u16.to_be_bytes());
        let mut wrong_version = datagram;
        wrong_version[12..14].copy_from_slice(&0x0002u16.to_be_bytes());
        for bytes in [wrong_magic, wrong_version] {
            match SrtlaPacket::parse(&bytes) {
                Ok(SrtlaPacket::Keepalive(keepalive)) => {
                    assert_eq!(keepalive.stats(), None, "stats are read only after checks");
                }
                other => panic!("expected KEEPALIVE, got {other:?}"),
            }
        }
    }

    #[test]
    fn reg_fmt_07_keepalive_timestamp_is_opaque() {
        let datagram = keepalive_timestamp(u64::MAX);
        match SrtlaPacket::parse(&datagram) {
            Ok(SrtlaPacket::Keepalive(keepalive)) => {
                assert_eq!(keepalive.timestamp(), Some(u64::MAX));
            }
            other => panic!("expected KEEPALIVE, got {other:?}"),
        }
        match SrtlaPacket::parse(&keepalive_bare()) {
            Ok(SrtlaPacket::Keepalive(keepalive)) => assert_eq!(keepalive.timestamp(), None),
            other => panic!("expected KEEPALIVE, got {other:?}"),
        }
    }

    #[test]
    fn srtla_type_codes_roundtrip() {
        for value in [
            TYPE_KEEPALIVE,
            TYPE_ACK,
            TYPE_REG1,
            TYPE_REG2,
            TYPE_REG3,
            TYPE_REG_ERR,
            TYPE_REG_NGP,
            TYPE_REG_NAK,
        ] {
            let ty = SrtlaType::from_u16(value).expect("known type");
            assert_eq!(ty.to_u16(), value);
        }
        assert_eq!(SrtlaType::from_u16(0x1234), None);
        assert_eq!(REG3, TYPE_REG3.to_be_bytes());
        assert_eq!(REG_ERR, TYPE_REG_ERR.to_be_bytes());
        assert_eq!(REG_NGP, TYPE_REG_NGP.to_be_bytes());
    }

    #[test]
    fn classification_follows_the_first_bit() {
        let data = [0u8; SRT_HEADER_LEN];
        assert!(matches!(classify(&data), Datagram::SrtData(_)));
        let mut control = [0u8; SRT_HEADER_LEN];
        control[0] = 0x80;
        control[1] = 0x02;
        assert!(matches!(classify(&control), Datagram::SrtControl(_)));
        assert!(matches!(classify(&[]), Datagram::Drop));
        assert!(matches!(classify(&[0x00]), Datagram::Drop));
        assert!(matches!(classify(&[0x90]), Datagram::Drop));
        assert!(matches!(classify(&[0x92, 0x00]), Datagram::Drop));
    }

    #[test]
    fn every_prefix_of_a_valid_packet_is_handled_without_panic() {
        let packets = [
            reg1(&SENDER_ID, &[0; ID_LEN]).to_vec(),
            reg2(&SENDER_ID, &RECEIVER_ID).to_vec(),
            keepalive_bare().to_vec(),
            keepalive_timestamp(1).to_vec(),
            keepalive_extended(&stats()).to_vec(),
            ack(&[1, 2]).expect("ack"),
            REG3.to_vec(),
            REG_ERR.to_vec(),
            REG_NGP.to_vec(),
            [0x92, 0x12].to_vec(),
            vec![0x80, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        ];
        for packet in packets {
            for len in 0..=packet.len() {
                let _ = classify(&packet[..len]);
                let _ = SrtlaPacket::parse(&packet[..len]);
            }
        }
    }

    proptest! {
        #[test]
        fn arbitrary_datagrams_never_panic(datagram in proptest::collection::vec(any::<u8>(), 0..2048)) {
            let _ = classify(&datagram);
            let _ = SrtlaPacket::parse(&datagram);
        }

        #[test]
        fn parsed_reg2_rebuilds_identically(datagram in proptest::collection::vec(any::<u8>(), 0..600)) {
            if let Ok(SrtlaPacket::Reg2 { sender_id, receiver_id }) = SrtlaPacket::parse(&datagram) {
                prop_assert_eq!(reg2(sender_id, receiver_id).to_vec(), datagram);
            }
        }

        #[test]
        fn parsed_ack_rebuilds_identically(datagram in proptest::collection::vec(any::<u8>(), 0..60)) {
            if let Ok(SrtlaPacket::Ack(parsed)) = SrtlaPacket::parse(&datagram)
                && parsed.reserved() == 0
            {
                let sequences: Vec<u32> = parsed.sequence_numbers().collect();
                prop_assert_eq!(ack(&sequences), Some(datagram));
            }
        }
    }

    fn srt_control(ty: u16, len: usize) -> Vec<u8> {
        let mut datagram = vec![0u8; len];
        datagram[0..2].copy_from_slice(&ty.to_be_bytes());
        datagram[4..8].copy_from_slice(&0x0102_0304u32.to_be_bytes());
        datagram
    }

    #[test]
    fn ctrl_01_header_only_keepalive_shutdown_and_ackack_get_one_zero_word() {
        for ty in [0x8001u16, 0x8005, 0x8006] {
            let datagram = srt_control(ty, SRT_HEADER_LEN);
            let fixed = srt_for_libsrt(&datagram);
            assert_eq!(fixed.len(), SRT_HEADER_LEN + SRT_CTRL_FILLER_LEN);
            assert_eq!(&fixed[..SRT_HEADER_LEN], datagram.as_slice(), "header kept");
            assert_eq!(&fixed[SRT_HEADER_LEN..], &[0, 0, 0, 0]);
        }
    }

    #[test]
    fn ctrl_02_control_packets_that_already_carry_a_payload_are_unchanged() {
        for ty in [0x8001u16, 0x8005, 0x8006] {
            let datagram = srt_control(ty, SRT_HEADER_LEN + 4);
            assert_eq!(srt_for_libsrt(&datagram), datagram);
        }
    }

    #[test]
    fn ctrl_03_other_header_only_types_and_data_are_unchanged() {
        // ACK, NAK, handshake and DROPREQ need their payload; an empty one is
        // a broken packet and libsrt should keep rejecting it.
        for ty in [0x8000u16, 0x8002, 0x8003, 0x8007, 0x7FFF] {
            let datagram = srt_control(ty, SRT_HEADER_LEN);
            assert!(!is_header_only_control(&datagram));
            assert_eq!(srt_for_libsrt(&datagram), datagram);
        }
    }

    /// A handshake with the given request type and extensions (type, words).
    fn handshake(request: u32, extensions: &[(u16, &[u32])]) -> Vec<u8> {
        let mut datagram = vec![0u8; SRT_HS_EXTENSIONS_AT];
        datagram[0] = 0x80;
        datagram[SRT_HS_REQUEST_AT..SRT_HS_REQUEST_AT + 4].copy_from_slice(&request.to_be_bytes());
        for (kind, words) in extensions {
            datagram.extend_from_slice(&kind.to_be_bytes());
            datagram.extend_from_slice(&(words.len() as u16).to_be_bytes());
            for word in *words {
                datagram.extend_from_slice(&word.to_be_bytes());
            }
        }
        datagram
    }

    #[test]
    fn an_accepted_session_gives_latency_nak_report_and_filter() {
        // Latency: 2000 ms receive in the upper half, 120 ms send in the lower.
        let answer: &[u32] = &[0x0001_0507, 0xBF, 2000 << 16 | 120];
        let session = SrtSession {
            latency_ms: 2000,
            periodic_nak: true,
            packet_filter: false,
        };
        let plain = handshake(SRT_HS_CONCLUSION, &[(2, answer)]);
        assert_eq!(srt_accepted_session(&plain), Some(session));
        let filtered = handshake(SRT_HS_CONCLUSION, &[(2, answer), (7, &[0x6665_6300])]);
        assert_eq!(
            srt_accepted_session(&filtered),
            Some(SrtSession {
                packet_filter: true,
                ..session
            })
        );
        let no_report = handshake(SRT_HS_CONCLUSION, &[(2, &[0, 0xAF, 2000 << 16])]);
        assert!(!srt_accepted_session(&no_report).unwrap().periodic_nak);
    }

    #[test]
    fn a_handshake_without_an_answer_is_no_session_to_rely_on() {
        assert_eq!(srt_accepted_session(&handshake(1, &[])), None, "induction");
        assert_eq!(srt_accepted_session(&handshake(1002, &[])), None, "refusal");
        assert_eq!(srt_accepted_session(&[0x80, 0x00]), None);
        let mut cut = handshake(SRT_HS_CONCLUSION, &[(2, &[0, 0xBF, 2000 << 16])]);
        cut.truncate(cut.len() - 1);
        assert_eq!(srt_accepted_session(&cut), Some(SrtSession::default()));
    }
}
