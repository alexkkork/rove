//! Reassembly of fragmented unreliable (datagram) messages.
//!
//! The RUPP unreliable datagram header is `varint(wire_id) | varint(sequence) |
//! varint(total) | [varint(offset) if total != 0] | payload` (see
//! `rbx-transport`/`client-core` `channels::parse_datagram`). `total` is the
//! full message length in bytes; `total == 0` marks an unfragmented datagram.
//! When a message is larger than one QUIC datagram the server splits it into
//! several datagrams that share a `(wire_id, sequence)` and carry the same
//! `total` with ascending `offset`s. A single datagram is *complete* when
//! `total == 0` or `total == payload.len()`.
//!
//! The session loop previously dropped every incomplete datagram, discarding a
//! large fraction of the unreliable stream (≈30 % in a quiet place). This
//! buffers the fragments and yields the whole message once its `[0, total)`
//! byte range is covered.
//!
//! This is only correct while the channel transform is the identity (the raw
//! rbx-rtcio path sends unreliable payloads as plaintext — the EXPORTER-RBX
//! AEAD is not applied; see the transport notes). An AEAD that spans the whole
//! message would have to be opened after reassembly, not per fragment, which is
//! where the per-datagram `apply_open` runs today — so reassembly belongs here,
//! above that layer, feeding already-opened (plaintext) fragment bytes.

use std::collections::HashMap;

/// The largest message we will ever buffer (matches `parse_datagram`'s own
/// `total > 65_536` rejection, so a value that parsed is always in range).
const MAX_MESSAGE: usize = 65_536;

/// A single partially-received message.
struct Partial {
    total: usize,
    buf: Vec<u8>,
    /// Which bytes of `buf` have been written, so overlapping or duplicated
    /// fragments (unreliable delivery can reorder and duplicate) are counted
    /// once and `filled` reaches `total` exactly when every byte has arrived.
    covered: Vec<bool>,
    filled: usize,
}

/// Buffers fragments keyed by `(wire_id, sequence)` and returns a message when
/// it is fully covered. Bounded: at most `cap` in-flight messages are kept, and
/// the oldest (lowest `sequence`) is evicted when a new one would exceed `cap`,
/// so a permanently-missing fragment cannot leak memory.
pub(crate) struct DatagramReassembler {
    partial: HashMap<(u32, u64), Partial>,
    cap: usize,
}

impl DatagramReassembler {
    pub(crate) fn new() -> Self {
        // Fragments of one message arrive within a handful of datagrams, so a
        // modest cap covers normal interleaving; the worst case is bounded by
        // cap * MAX_MESSAGE for `buf` plus the same for `covered`.
        Self { partial: HashMap::new(), cap: 64 }
    }

    /// Offer one fragment. Returns the complete message payload once the last
    /// missing byte arrives, otherwise `None`. `total == 0` (an unfragmented
    /// datagram) is not this type's concern and returns `None` without
    /// buffering — the caller handles complete datagrams directly.
    pub(crate) fn push(
        &mut self,
        wire_id: u32,
        sequence: u64,
        total: u64,
        offset: u64,
        payload: &[u8],
    ) -> Option<Vec<u8>> {
        let total = usize::try_from(total).ok()?;
        let offset = usize::try_from(offset).ok()?;
        // Reject what `parse_datagram` would already have rejected, defensively:
        // no empty fragments, in-range total, and a fragment that stays inside
        // the message.
        if total == 0 || total > MAX_MESSAGE || payload.is_empty() {
            return None;
        }
        let end = offset.checked_add(payload.len())?;
        if end > total {
            return None;
        }

        let key = (wire_id, sequence);
        if !self.partial.contains_key(&key) && self.partial.len() >= self.cap {
            // Evict the lowest-sequence in-flight message (the least likely to
            // still complete) to stay within the cap.
            if let Some(oldest) = self.partial.keys().min_by_key(|(_, seq)| *seq).copied() {
                self.partial.remove(&oldest);
            }
        }

        let entry = self.partial.entry(key).or_insert_with(|| Partial {
            total,
            buf: vec![0u8; total],
            covered: vec![false; total],
            filled: 0,
        });
        // A mismatched `total` for the same (wire_id, sequence) means the
        // sequence was reused after wrap or a corrupt header; start over for
        // this key rather than index out of bounds.
        if entry.total != total {
            *entry = Partial {
                total,
                buf: vec![0u8; total],
                covered: vec![false; total],
                filled: 0,
            };
        }

        for (i, byte) in payload.iter().enumerate() {
            let at = offset + i;
            if !entry.covered[at] {
                entry.covered[at] = true;
                entry.filled += 1;
            }
            entry.buf[at] = *byte;
        }

        if entry.filled == entry.total {
            return self.partial.remove(&key).map(|p| p.buf);
        }
        None
    }

    #[cfg(test)]
    fn in_flight(&self) -> usize {
        self.partial.len()
    }
}

impl Default for DatagramReassembler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_in_order_fragments_reassemble() {
        let mut r = DatagramReassembler::new();
        assert_eq!(r.push(8, 1, 6, 0, &[1, 2, 3]), None);
        assert_eq!(r.push(8, 1, 6, 3, &[4, 5, 6]), Some(vec![1, 2, 3, 4, 5, 6]));
        assert_eq!(r.in_flight(), 0, "completed message is dropped");
    }

    #[test]
    fn out_of_order_fragments_reassemble() {
        let mut r = DatagramReassembler::new();
        assert_eq!(r.push(8, 7, 6, 3, &[4, 5, 6]), None);
        assert_eq!(r.push(8, 7, 6, 0, &[1, 2, 3]), Some(vec![1, 2, 3, 4, 5, 6]));
    }

    #[test]
    fn three_fragments_reassemble() {
        let mut r = DatagramReassembler::new();
        assert_eq!(r.push(12, 2, 9, 0, &[1, 2, 3]), None);
        assert_eq!(r.push(12, 2, 9, 6, &[7, 8, 9]), None);
        assert_eq!(r.push(12, 2, 9, 3, &[4, 5, 6]), Some(vec![1, 2, 3, 4, 5, 6, 7, 8, 9]));
    }

    #[test]
    fn duplicate_fragment_is_counted_once() {
        let mut r = DatagramReassembler::new();
        assert_eq!(r.push(8, 1, 4, 0, &[1, 2]), None);
        // Duplicate of the first fragment must not spuriously complete.
        assert_eq!(r.push(8, 1, 4, 0, &[1, 2]), None);
        assert_eq!(r.push(8, 1, 4, 2, &[3, 4]), Some(vec![1, 2, 3, 4]));
    }

    #[test]
    fn overlapping_fragments_reassemble() {
        let mut r = DatagramReassembler::new();
        assert_eq!(r.push(8, 1, 5, 0, &[1, 2, 3]), None);
        // Overlaps the previous fragment at byte 2, extends to the end.
        assert_eq!(r.push(8, 1, 5, 2, &[3, 4, 5]), Some(vec![1, 2, 3, 4, 5]));
    }

    #[test]
    fn interleaved_messages_are_independent() {
        let mut r = DatagramReassembler::new();
        assert_eq!(r.push(8, 1, 4, 0, &[1, 2]), None);
        assert_eq!(r.push(8, 2, 4, 0, &[9, 9]), None);
        assert_eq!(r.push(8, 1, 4, 2, &[3, 4]), Some(vec![1, 2, 3, 4]));
        assert_eq!(r.push(8, 2, 4, 2, &[8, 8]), Some(vec![9, 9, 8, 8]));
        // Different wire_id with the same sequence is a different message.
        assert_eq!(r.push(9, 1, 4, 0, &[5, 5]), None);
        assert_eq!(r.push(9, 1, 4, 2, &[6, 6]), Some(vec![5, 5, 6, 6]));
    }

    #[test]
    fn unfragmented_total_is_ignored() {
        let mut r = DatagramReassembler::new();
        assert_eq!(r.push(8, 1, 0, 0, &[1, 2, 3]), None);
        assert_eq!(r.in_flight(), 0);
    }

    #[test]
    fn out_of_range_fragment_is_rejected() {
        let mut r = DatagramReassembler::new();
        // offset + len exceeds total.
        assert_eq!(r.push(8, 1, 4, 3, &[1, 2, 3]), None);
        assert_eq!(r.in_flight(), 0);
        // total beyond the cap.
        assert_eq!(r.push(8, 1, (MAX_MESSAGE + 1) as u64, 0, &[1]), None);
        assert_eq!(r.in_flight(), 0);
    }

    #[test]
    fn single_fragment_covering_whole_message_completes() {
        // A fragment whose payload equals `total` would already be `complete`
        // at the caller, but the reassembler must still behave if handed one.
        let mut r = DatagramReassembler::new();
        assert_eq!(r.push(8, 1, 3, 0, &[1, 2, 3]), Some(vec![1, 2, 3]));
    }

    #[test]
    fn cap_evicts_oldest_without_leaking() {
        let mut r = DatagramReassembler::new();
        // Open cap + 8 never-completing messages; in-flight stays at cap.
        for seq in 0..(r.cap as u64 + 8) {
            assert_eq!(r.push(8, seq, 4, 0, &[1, 2]), None);
        }
        assert_eq!(r.in_flight(), r.cap, "in-flight count stays bounded by cap");
    }

    #[test]
    fn conflicting_total_restarts_the_message() {
        let mut r = DatagramReassembler::new();
        assert_eq!(r.push(8, 1, 6, 0, &[1, 2, 3]), None);
        // Same key, different total: restart cleanly, then complete at the new size.
        assert_eq!(r.push(8, 1, 4, 0, &[1, 2]), None);
        assert_eq!(r.push(8, 1, 4, 2, &[3, 4]), Some(vec![1, 2, 3, 4]));
    }
}
