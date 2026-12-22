//! xtaci/kcp-go's systematic 10+3 Reed-Solomon framing for frp streams.
use sia_reed_solomon::ReedSolomon;
use std::collections::VecDeque;

const DATA: usize = 10;
const PARITY: usize = 3;
const TOTAL: usize = DATA + PARITY;
const DATA_TAG: u16 = 0xf1;
const PARITY_TAG: u16 = 0xf2;
const SEQUENCE_LIMIT: u32 = (u32::MAX / TOTAL as u32) * TOTAL as u32;
pub const MTU: usize = 1350;
pub const KCP_MTU: usize = MTU - 8;

pub(super) fn data_payload(packet: &[u8]) -> Option<&[u8]> {
    if !(8..=MTU).contains(&packet.len()) {
        return None;
    }
    let seq = u32::from_le_bytes(packet[..4].try_into().ok()?);
    if seq >= SEQUENCE_LIMIT
        || (seq % TOTAL as u32) as usize >= DATA
        || packet[4..6] != DATA_TAG.to_le_bytes()
    {
        return None;
    }
    let shard = &packet[6..];
    payload(shard).filter(|bytes| bytes.len() + 2 == shard.len())
}

pub struct Codec {
    rs: ReedSolomon,
    next: u32,
    outgoing: Vec<Vec<u8>>,
    incoming: VecDeque<(u32, Group)>,
}

#[derive(Default)]
struct Group {
    shards: [Option<Vec<u8>>; TOTAL],
    received: usize,
}

impl Default for Codec {
    fn default() -> Self {
        Self {
            rs: ReedSolomon::new(DATA, PARITY).expect("fixed FEC parameters"),
            next: 0,
            outgoing: Vec::with_capacity(TOTAL),
            incoming: VecDeque::new(),
        }
    }
}

impl Codec {
    fn packet(&mut self, tag: u16, shard: &[u8]) -> Vec<u8> {
        let mut packet = Vec::with_capacity(6 + shard.len());
        packet.extend_from_slice(&self.next.to_le_bytes());
        self.next = (self.next + 1) % SEQUENCE_LIMIT;
        packet.extend_from_slice(&tag.to_le_bytes());
        packet.extend_from_slice(shard);
        packet
    }

    pub fn encode(&mut self, payload: &[u8]) -> Vec<Vec<u8>> {
        let mut shard = Vec::with_capacity(payload.len() + 2);
        shard.extend_from_slice(&((payload.len() + 2) as u16).to_le_bytes());
        shard.extend_from_slice(payload);
        let mut packets = vec![self.packet(DATA_TAG, &shard)];
        self.outgoing.push(shard);
        if self.outgoing.len() == DATA {
            let size = self.outgoing.iter().map(Vec::len).max().unwrap();
            let mut shards = std::mem::take(&mut self.outgoing);
            shards.resize_with(TOTAL, Vec::new);
            for shard in &mut shards {
                shard.resize(size, 0);
            }
            self.rs
                .encode(&mut shards)
                .expect("equal sized 10+3 shards");
            for parity in &shards[DATA..] {
                packets.push(self.packet(PARITY_TAG, parity));
            }
        }
        packets
    }

    pub fn receive(&mut self, packet: &[u8], mut input: impl FnMut(&[u8])) {
        if !(8..=MTU).contains(&packet.len()) {
            return;
        }
        let seq = u32::from_le_bytes(packet[..4].try_into().unwrap());
        let tag = u16::from_le_bytes(packet[4..6].try_into().unwrap());
        let slot = (seq % TOTAL as u32) as usize;
        let group_id = seq / TOTAL as u32;
        if seq >= SEQUENCE_LIMIT || tag != if slot < DATA { DATA_TAG } else { PARITY_TAG } {
            return;
        }
        let shard = &packet[6..];
        if slot < DATA && payload(shard).is_none_or(|p| p.len() + 2 != shard.len()) {
            return;
        }

        let index = self.incoming.iter().position(|(id, _)| *id == group_id);
        let group = match index {
            Some(i) => &mut self.incoming[i].1,
            None => {
                if self.incoming.len() >= 32 {
                    self.incoming.pop_front();
                }
                self.incoming.push_back((group_id, Group::default()));
                &mut self.incoming.back_mut().unwrap().1
            }
        };
        if group.received >= DATA || group.shards[slot].is_some() {
            return;
        }
        if slot < DATA {
            input(&shard[2..]);
        }
        group.shards[slot] = Some(shard.to_vec());
        group.received += 1;
        if group.received != DATA {
            return;
        }
        let mut shards = std::mem::take(&mut group.shards);
        let missing: Vec<_> = (0..DATA).filter(|&i| shards[i].is_none()).collect();
        if !missing.is_empty() {
            let size = shards.iter().flatten().map(Vec::len).max().unwrap();
            for shard in shards.iter_mut().flatten() {
                shard.resize(size, 0);
            }
            if self.rs.reconstruct_data(&mut shards).is_ok() {
                for i in missing {
                    if let Some(data) = shards[i].as_deref().and_then(payload) {
                        input(data);
                    }
                }
            }
        }
    }
}

fn payload(shard: &[u8]) -> Option<&[u8]> {
    let size = u16::from_le_bytes(shard.get(..2)?.try_into().ok()?) as usize;
    shard.get(2..size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parity_matches_kcp_go_for_unequal_payloads() {
        // Reference: klauspost/reedsolomon v1.12.0, New(10, 3), Encode.
        // Each data shard starts with its little-endian size including the prefix.
        let mut codec = Codec::default();
        let mut frames = Vec::new();
        for i in 0..DATA {
            let payload: Vec<_> = (2..i + 3).map(|j| (i * 19 + j) as u8).collect();
            frames.extend(codec.encode(&payload));
        }
        let parity = [
            [142, 0, 62, 239, 62, 175, 67, 237, 9, 255, 140, 113],
            [61, 0, 230, 184, 203, 105, 18, 72, 217, 225, 155, 199],
            [249, 0, 226, 32, 90, 31, 198, 114, 162, 32, 254, 226],
        ];
        assert_eq!(frames.len(), TOTAL);
        for (frame, expected) in frames[DATA..].iter().zip(parity) {
            assert_eq!(&frame[6..], expected);
        }
    }

    #[test]
    fn three_erasures_reordering_and_sequence_rollover() {
        let mut sender = Codec {
            next: SEQUENCE_LIMIT - TOTAL as u32,
            ..Codec::default()
        };
        let mut receiver = Codec::default();
        for first_sequence in [SEQUENCE_LIMIT - TOTAL as u32, 0] {
            let original: Vec<_> = (0..DATA).map(|i| vec![i as u8; 30 + i * 17]).collect();
            let frames: Vec<_> = original.iter().flat_map(|p| sender.encode(p)).collect();
            assert_eq!(frames.len(), TOTAL);
            assert_eq!(&frames[0][..4], &first_sequence.to_le_bytes());
            let mut received = Vec::new();
            for (i, packet) in frames.iter().enumerate().rev() {
                if ![2, 6, 9].contains(&i) {
                    for _ in 0..2 {
                        receiver.receive(packet, |p| received.push(p.to_vec()));
                    }
                }
            }
            received.sort();
            assert_eq!(received, original);
        }
    }
}
