// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! A per-round staging buffer for one epoll batch.
//!
//! The worker reads up to 64 packets from a publisher and then sends them to every
//! player. Reading and sending cannot share a borrow on the pool, so the round
//! stages the payloads here, releases the pool buffers, and fans out from this
//! buffer afterwards.
//!
//! The buffer is fixed at `batch * MTU`, which is a few hundred kilobytes in the
//! worst case and is allocated once at worker start. A packet larger than the room
//! left simply ends the round; the next round continues with the same pool.

/// One fixed staging buffer.
#[derive(Debug)]
pub struct RoundBuffer {
    bytes: Box<[u8]>,
    capacity: usize,
    len: usize,
}

impl RoundBuffer {
    /// `slots * max_packet` bytes.
    #[must_use]
    pub fn new(slots: usize, max_packet: usize) -> Self {
        let capacity = slots.saturating_mul(max_packet).max(max_packet);
        Self {
            bytes: vec![0u8; capacity].into_boxed_slice(),
            capacity,
            len: 0,
        }
    }

    /// Writable room for the next packet.
    ///
    /// Returns a zero-length slice when the round is full, which the caller treats
    /// as "stop the round".
    #[must_use]
    pub fn buffer(&mut self) -> &mut [u8] {
        &mut self.bytes[self.len..self.capacity]
    }

    /// Room left for one packet.
    #[must_use]
    pub fn room(&self) -> usize {
        self.capacity - self.len
    }

    /// Record that `n` bytes were written at the current offset.
    pub fn push(&mut self, n: usize) -> usize {
        let offset = self.len;
        self.len = (self.len + n).min(self.capacity);
        offset
    }

    /// Bytes written so far.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Read back one staged packet.
    #[must_use]
    pub fn slice(&self, offset: usize, len: usize) -> &[u8] {
        let end = (offset + len).min(self.capacity);
        &self.bytes[offset.min(self.capacity)..end]
    }

    /// Reset for the next round.
    pub fn clear(&mut self) {
        self.len = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_can_be_staged_and_read_back() {
        let mut rb = RoundBuffer::new(4, 1500);
        let slot = rb.buffer();
        slot[..5].copy_from_slice(b"hello");
        let off = rb.push(5);
        let slot = rb.buffer();
        slot[..5].copy_from_slice(b"world");
        let off2 = rb.push(5);
        assert_eq!(rb.slice(off, 5), b"hello");
        assert_eq!(rb.slice(off2, 5), b"world");
        assert_eq!(rb.len(), 10);
    }

    #[test]
    fn a_full_round_reports_no_room() {
        let mut rb = RoundBuffer::new(1, 8);
        let slot = rb.buffer();
        slot[..8].fill(1);
        rb.push(8);
        assert_eq!(rb.room(), 0);
        assert!(rb.buffer().is_empty());
    }

    #[test]
    fn clear_resets_the_offset_not_the_capacity() {
        let mut rb = RoundBuffer::new(2, 4);
        rb.buffer()[..4].fill(2);
        rb.push(4);
        rb.clear();
        assert!(rb.is_empty());
        assert_eq!(rb.room(), 8);
    }

    #[test]
    fn slices_are_clamped_to_the_buffer() {
        let rb = RoundBuffer::new(1, 4);
        assert_eq!(rb.slice(100, 10).len(), 0);
    }
}
