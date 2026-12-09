use super::Packet;
use crate::codec::FrameBegin;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const READY_LIMIT: usize = 2;
const PENDING_LIMIT: usize = 2;
const HOLD: Duration = Duration::from_millis(16);

struct PendingPacket {
    packet: Packet,
    expires_at: Instant,
}

#[derive(Default)]
pub(super) struct ReceiveQueue {
    epoch: Option<u32>,
    last_ready: Option<FrameBegin>,
    // Ready packets form one ordered chain. An independent frame replaces it.
    ready: VecDeque<Packet>,
    pending: Vec<PendingPacket>,
    needs_keyframe: bool,
    recovery_due: bool,
}

impl ReceiveQueue {
    pub(super) fn push(&mut self, packet: Packet, now: Instant) {
        self.expire(now);
        if self.epoch != Some(packet.epoch) {
            if self.epoch.is_some_and(|epoch| !newer(packet.epoch, epoch)) {
                return;
            }
            self.epoch = Some(packet.epoch);
            self.last_ready = None;
            self.ready.clear();
            self.pending.clear();
            self.needs_keyframe = false;
            self.recovery_due = false;
        }

        let id = packet.begin.frame_id;
        if self
            .last_ready
            .as_ref()
            .is_some_and(|last| !newer(id, last.frame_id))
        {
            return;
        }

        if packet.begin.is_keyframe() {
            // The newer independent picture is already decodable. Skip work
            // on earlier ready pictures even when there is no sequence gap.
            self.ready.clear();
            self.pending
                .retain(|held| newer(held.packet.begin.frame_id, id));
            self.needs_keyframe = false;
            self.recovery_due = false;
            self.enqueue(packet);
            self.flush();
            return;
        }

        if self.needs_keyframe
            || self
                .pending
                .iter()
                .any(|held| held.packet.begin.frame_id == id)
        {
            return;
        }
        if self.ready.len() < READY_LIMIT && follows(self.last_ready.as_ref(), &packet.begin) {
            self.enqueue(packet);
            self.flush();
        } else if self.pending.len() < PENDING_LIMIT {
            self.pending.push(PendingPacket {
                packet,
                expires_at: now + HOLD,
            });
        } else {
            self.recover(|_| true);
        }
    }

    pub(super) fn pop(&mut self, now: Instant) -> Option<Packet> {
        self.expire(now);
        let packet = self.ready.pop_front()?;
        self.flush();
        Some(packet)
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        // A promoted or superseded frame no longer sets another frame's deadline.
        self.pending.iter().map(|held| held.expires_at).min()
    }

    pub(super) fn has_ready(&self) -> bool {
        !self.ready.is_empty()
    }

    pub(super) fn can_wake_reader(&self) -> bool {
        self.has_ready() || self.recovery_due
    }

    pub(super) fn take_recovery(&mut self) -> bool {
        // A control message may wake the reader before it drains the frames
        // retained ahead of a gap. Let those frames use the current decoder.
        self.ready.is_empty() && std::mem::take(&mut self.recovery_due)
    }

    pub(super) fn expire(&mut self, now: Instant) {
        if self.deadline().is_some_and(|at| at <= now) {
            self.recover(|held| held.expires_at <= now);
        }
    }

    pub(super) fn needs_keyframe(&self) -> bool {
        self.needs_keyframe
    }

    fn enqueue(&mut self, packet: Packet) {
        self.last_ready = Some(packet.begin.clone());
        self.ready.push_back(packet);
    }

    fn flush(&mut self) {
        while self.ready.len() < READY_LIMIT {
            let Some(index) = self
                .pending
                .iter()
                .position(|held| follows(self.last_ready.as_ref(), &held.packet.begin))
            else {
                break;
            };
            let packet = self.pending.swap_remove(index).packet;
            self.enqueue(packet);
        }
    }

    fn recover(&mut self, caused_recovery: impl Fn(&PendingPacket) -> bool) {
        // Trim the ready chain only when a decodable successor hit the limit.
        let decoder_backpressured = self.pending.iter().any(|held| {
            caused_recovery(held) && follows(self.last_ready.as_ref(), &held.packet.begin)
        });
        self.pending.clear();
        self.needs_keyframe = true;
        self.recovery_due = true;
        // A gap after the ready chain leaves all its frames decodable. Under
        // decoder backpressure, keep only the independent frame, if queued.
        if decoder_backpressured {
            self.ready.retain(|packet| packet.begin.is_keyframe());
        }
    }
}

fn newer(id: u32, previous: u32) -> bool {
    matches!(id.wrapping_sub(previous), 1..=0x7fff_ffff)
}

fn follows(last: Option<&FrameBegin>, next: &FrameBegin) -> bool {
    last.is_some_and(|last| {
        next.frame_id == last.frame_id.wrapping_add(1)
            && next.width == last.width
            && next.height == last.height
            && next.fmt == last.fmt
            && next.monitor == last.monitor
            && next.is_h264() == last.is_h264()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::FrameMode::{self, Full, H264Delta, H264Key, Tiles};

    fn packet(epoch: u32, frame_id: u32, mode: FrameMode) -> Packet {
        Packet {
            epoch,
            begin: FrameBegin {
                frame_id,
                width: 64,
                height: 64,
                stride: 256,
                fmt: 0,
                chunks: 0,
                comp: 0,
                crc: 0,
                monitor: 0,
                ts_ms: 0,
                mode: mode as u8,
                tile: 64,
                tile_count: 0,
            },
            tiles: Vec::new(),
            assembled_in: Duration::ZERO,
            assembled_at: Instant::now(),
            bytes: Vec::new(),
            payload_offset: 0,
        }
    }

    fn pop_id(queue: &mut ReceiveQueue, now: Instant) -> Option<u32> {
        queue.pop(now).map(|packet| packet.begin.frame_id)
    }

    #[test]
    fn short_reorder_flushes_immediately_in_frame_order_across_wrap() {
        let mut queue = ReceiveQueue::default();
        let now = Instant::now();
        queue.push(packet(1, u32::MAX - 1, Full), now);
        assert_eq!(pop_id(&mut queue, now), Some(u32::MAX - 1));

        queue.push(packet(1, 0, Tiles), now);
        queue.push(packet(1, 1, Tiles), now);
        queue.push(packet(1, 0, Tiles), now);
        assert_eq!(pop_id(&mut queue, now), None);
        let before_deadline = now + HOLD / 2;
        queue.push(packet(1, u32::MAX, Tiles), before_deadline);
        for id in [u32::MAX, 0, 1] {
            assert_eq!(pop_id(&mut queue, before_deadline), Some(id));
        }
        assert_eq!(queue.deadline(), None);
        assert!(!queue.needs_keyframe());
    }

    #[test]
    fn filling_one_gap_leaves_the_next_gap_its_remaining_reorder_time() {
        let mut queue = ReceiveQueue::default();
        let now = Instant::now();
        queue.push(packet(1, 10, H264Key), now);
        assert_eq!(pop_id(&mut queue, now), Some(10));
        queue.push(packet(1, 12, H264Delta), now);
        let later = now + HOLD / 2;
        queue.push(packet(1, 14, H264Delta), later);
        assert_eq!(queue.deadline(), Some(now + HOLD));

        queue.push(packet(1, 11, H264Delta), later);
        assert_eq!(pop_id(&mut queue, later), Some(11));
        assert_eq!(pop_id(&mut queue, later), Some(12));
        queue.expire(now + HOLD);
        assert!(!queue.take_recovery());
        assert_eq!(queue.deadline(), Some(later + HOLD));

        let filled = now + HOLD + HOLD / 4;
        queue.push(packet(1, 13, H264Delta), filled);
        assert_eq!(pop_id(&mut queue, filled), Some(13));
        assert_eq!(pop_id(&mut queue, filled), Some(14));
        assert_eq!(queue.deadline(), None);
    }

    #[test]
    fn reorder_overflow_preserves_the_ready_h264_chain() {
        let mut queue = ReceiveQueue::default();
        let now = Instant::now();
        queue.push(packet(1, 1, H264Key), now);
        assert_eq!(pop_id(&mut queue, now), Some(1));
        for id in [2, 3, 5, 6, 7] {
            queue.push(packet(1, id, H264Delta), now);
        }

        assert!(queue.needs_keyframe());
        assert!(!queue.take_recovery());
        assert_eq!(pop_id(&mut queue, now), Some(2));
        assert!(!queue.take_recovery());
        assert_eq!(pop_id(&mut queue, now), Some(3));
        assert_eq!(pop_id(&mut queue, now), None);
        assert!(queue.take_recovery());
        assert!(!queue.take_recovery());
        queue.push(packet(1, 4, H264Delta), now);
        assert_eq!(pop_id(&mut queue, now), None);
        queue.push(packet(1, 8, H264Key), now);
        assert_eq!(pop_id(&mut queue, now), Some(8));
        assert!(!queue.needs_keyframe());
    }

    #[test]
    fn reorder_expiry_preserves_ready_deltas_when_a_successor_is_still_waiting() {
        let mut queue = ReceiveQueue::default();
        let now = Instant::now();
        queue.push(packet(1, 1, H264Key), now);
        assert_eq!(pop_id(&mut queue, now), Some(1));
        for id in [2, 3, 6] {
            queue.push(packet(1, id, H264Delta), now);
        }
        queue.push(packet(1, 4, H264Delta), now + HOLD / 2);

        let deadline = now + HOLD;
        queue.expire(deadline);
        assert!(queue.needs_keyframe());
        assert!(!queue.take_recovery());
        assert_eq!(pop_id(&mut queue, deadline), Some(2));
        assert_eq!(pop_id(&mut queue, deadline), Some(3));
        assert!(queue.take_recovery());
    }

    #[test]
    fn decoder_backpressure_promotes_in_order_and_overflow_keeps_only_a_keyframe() {
        let mut queue = ReceiveQueue::default();
        let now = Instant::now();
        for (id, mode) in [(10, Full), (11, Tiles), (12, Tiles)] {
            queue.push(packet(1, id, mode), now);
        }
        let next = now + HOLD / 2;
        assert_eq!(pop_id(&mut queue, next), Some(10));
        assert_eq!(pop_id(&mut queue, next), Some(11));
        assert_eq!(queue.deadline(), None);
        for (id, mode) in [
            (13, Full),
            (14, Tiles),
            (15, Tiles),
            (16, Tiles),
            (17, Tiles),
        ] {
            queue.push(packet(1, id, mode), next);
        }
        assert!(queue.needs_keyframe());
        assert_eq!(pop_id(&mut queue, next), Some(13));
        queue.push(packet(1, 14, Tiles), next);
        assert_eq!(pop_id(&mut queue, next), None);
        queue.push(packet(1, 18, Full), next);
        assert_eq!(pop_id(&mut queue, next), Some(18));
        assert!(!queue.needs_keyframe());
    }

    #[test]
    fn a_consecutive_keyframe_replaces_an_older_ready_picture() {
        let now = Instant::now();
        for (key, delta) in [(Full, Tiles), (H264Key, H264Delta)] {
            let mut queue = ReceiveQueue::default();
            queue.push(packet(1, 1, key), now);
            queue.push(packet(1, 3, delta), now);
            queue.push(packet(1, 2, key), now);
            assert_eq!(pop_id(&mut queue, now), Some(2));
            assert_eq!(pop_id(&mut queue, now), Some(3));
            assert!(!queue.needs_keyframe());
        }
    }

    #[test]
    fn a_gap_after_a_ready_delta_preserves_the_last_decodable_picture() {
        let mut queue = ReceiveQueue::default();
        let now = Instant::now();
        queue.push(packet(1, 1, Full), now);
        assert_eq!(pop_id(&mut queue, now), Some(1));
        queue.push(packet(1, 2, Tiles), now);
        queue.push(packet(1, 4, Tiles), now);
        let deadline = now + HOLD;
        queue.expire(deadline);
        assert!(queue.needs_keyframe());
        assert_eq!(pop_id(&mut queue, deadline), Some(2));
        queue.push(packet(1, 5, Tiles), deadline);
        assert_eq!(pop_id(&mut queue, deadline), None);
        queue.push(packet(1, 6, Full), deadline);
        assert_eq!(pop_id(&mut queue, deadline), Some(6));
        assert!(!queue.needs_keyframe());
    }

    #[test]
    fn h264_deltas_wait_for_a_keyframe_in_their_epoch_and_codec() {
        let mut queue = ReceiveQueue::default();
        let now = Instant::now();
        queue.push(packet(u32::MAX, 9, Full), now);
        queue.push(packet(1, 11, H264Delta), now);
        queue.push(packet(u32::MAX, 99, H264Key), now);
        assert_eq!(pop_id(&mut queue, now), None);
        queue.push(packet(1, 10, H264Key), now);
        assert_eq!(pop_id(&mut queue, now), Some(10));
        assert_eq!(pop_id(&mut queue, now), Some(11));

        queue.push(packet(1, 12, Tiles), now);
        assert_eq!(pop_id(&mut queue, now), None);
        queue.expire(now + HOLD);
        assert!(queue.needs_keyframe());
        queue.push(packet(1, 13, H264Delta), now + HOLD);
        assert_eq!(pop_id(&mut queue, now + HOLD), None);
    }
}
