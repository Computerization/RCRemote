use super::{newer, Packet};
use crate::codec::FrameBegin;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

// Keep a bounded frame budget regardless of the QUIC stream window.
// The ordered chain can use every slot while there is no gap.
const BUFFER_LIMIT: usize = 4;
const REORDER_LIMIT: usize = 2;
const HOLD: Duration = Duration::from_millis(16);
// A new Media Foundation transform can take several frame intervals to open.
// Keep a bounded decodable prefix while the first picture is being submitted.
const ADVANCED_BUFFER_LIMIT: usize = 10;
const ADVANCED_REORDER_LIMIT: usize = 4;
const ADVANCED_HOLD: Duration = Duration::from_millis(50);
const ADVANCED_BUFFER_SLACK: usize = 4 * 1024 * 1024;

struct ReorderedPacket {
    packet: Packet,
    expires_at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum RecoveryReason {
    ReorderTimeout = 1,
    ReorderOverflow = 2,
    ConsumerBacklog = 3,
    IncompatibleDelta = 4,
}

pub(super) struct Recovery {
    pub(super) reason: RecoveryReason,
    pub(super) epoch: u32,
    pub(super) expected: Option<u32>,
    pub(super) frame_id: u32,
    pub(super) codec: u8,
    pub(super) ready: usize,
    pub(super) reordered: usize,
}

#[derive(Default)]
pub(super) struct ReceiveQueue {
    epoch: Option<u32>,
    last_ready: Option<FrameBegin>,
    advanced: bool,
    // Ready packets form one ordered chain. An independent frame replaces it.
    ready: VecDeque<Packet>,
    reordered: Vec<ReorderedPacket>,
    needs_keyframe: bool,
    recovery_due: Option<Recovery>,
}

impl ReceiveQueue {
    pub(super) fn push(&mut self, packet: Packet, now: Instant) {
        self.expire(now);
        if self.epoch != Some(packet.epoch) {
            if self.epoch.is_some_and(|epoch| !newer(packet.epoch, epoch)) {
                return;
            }
            self.epoch = Some(packet.epoch);
            self.advanced = packet.begin.is_av1() || packet.begin.is_hevc();
            self.last_ready = None;
            self.ready.clear();
            self.reordered.clear();
            self.needs_keyframe = false;
            self.recovery_due = None;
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
            self.advanced = packet.begin.is_av1() || packet.begin.is_hevc();
            // The newer independent picture is already decodable. Skip work
            // on earlier ready pictures even when there is no sequence gap.
            self.ready.clear();
            self.reordered
                .retain(|held| newer(held.packet.begin.frame_id, id));
            self.needs_keyframe = false;
            self.recovery_due = None;
            self.enqueue(packet);
            self.flush();
            return;
        }

        if self.needs_keyframe
            || self
                .reordered
                .iter()
                .any(|held| held.packet.begin.frame_id == id)
        {
            return;
        }
        if self.expected() == Some(id) {
            if self.enqueue_delta(packet) {
                self.flush();
            }
        } else if self.reordered.len() < self.reorder_limit() && self.has_room(&packet) {
            self.reordered.push(ReorderedPacket {
                packet,
                expires_at: now + if self.advanced { ADVANCED_HOLD } else { HOLD },
            });
        } else {
            self.recover(RecoveryReason::ReorderOverflow, id);
        }
    }

    pub(super) fn pop(&mut self, now: Instant) -> Option<Packet> {
        self.expire(now);
        self.ready.pop_front()
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        // A promoted or superseded frame no longer sets another frame's deadline.
        self.reordered.iter().map(|held| held.expires_at).min()
    }

    pub(super) fn can_wake_reader(&self) -> bool {
        !self.ready.is_empty() || self.recovery_due.is_some()
    }

    pub(super) fn take_recovery(&mut self) -> Option<Recovery> {
        // A control message may wake the reader before it drains the frames
        // retained ahead of a gap. Let those frames use the current decoder.
        if self.ready.is_empty() {
            self.recovery_due.take()
        } else {
            None
        }
    }

    pub(super) fn expire(&mut self, now: Instant) {
        if let Some(held) = self
            .reordered
            .iter()
            .min_by_key(|held| held.expires_at)
            .filter(|held| held.expires_at <= now)
        {
            self.recover(RecoveryReason::ReorderTimeout, held.packet.begin.frame_id);
        }
    }

    pub(super) fn needs_keyframe(&self) -> bool {
        self.needs_keyframe
    }

    fn enqueue(&mut self, packet: Packet) {
        self.last_ready = Some(packet.begin.clone());
        self.ready.push_back(packet);
    }

    fn expected(&self) -> Option<u32> {
        self.last_ready
            .as_ref()
            .map(|last| last.frame_id.wrapping_add(1))
    }

    fn buffered(&self) -> usize {
        self.ready.len() + self.reordered.len()
    }

    fn reorder_limit(&self) -> usize {
        if self.advanced { ADVANCED_REORDER_LIMIT } else { REORDER_LIMIT }
    }

    fn has_room(&self, packet: &Packet) -> bool {
        let buffered = self.buffered();
        buffered < BUFFER_LIMIT
            || (self.advanced && buffered < ADVANCED_BUFFER_LIMIT
                && self.ready.iter().chain(self.reordered.iter().map(|held| &held.packet))
                    .map(|buffered| buffered.bytes.len()).sum::<usize>()
                    .saturating_add(packet.bytes.len()) <= ADVANCED_BUFFER_SLACK)
    }

    fn enqueue_delta(&mut self, packet: Packet) -> bool {
        let last = self
            .last_ready
            .as_ref()
            .expect("a delta follows an ordered frame");
        let next = &packet.begin;
        if next.width != last.width
            || next.height != last.height
            || next.fmt != last.fmt
            || next.monitor != last.monitor
            || next.video_codec() != last.video_codec()
        {
            self.recover(RecoveryReason::IncompatibleDelta, next.frame_id);
        } else if self.ready.len() >= BUFFER_LIMIT && !self.has_room(&packet) {
            self.recover(RecoveryReason::ConsumerBacklog, next.frame_id);
        } else {
            self.enqueue(packet);
            return true;
        }
        false
    }

    fn flush(&mut self) {
        while let Some(id) = self.expected() {
            let Some(index) = self
                .reordered
                .iter()
                .position(|held| held.packet.begin.frame_id == id)
            else {
                break;
            };
            let packet = self.reordered.swap_remove(index).packet;
            if !self.enqueue_delta(packet) {
                return;
            }
        }
        if !self.advanced && self.buffered() > BUFFER_LIMIT {
            // A newly arrived predecessor takes priority over packets still
            // beyond a different gap. Preserve the whole decodable prefix.
            let id = self.reordered[0].packet.begin.frame_id;
            self.recover(RecoveryReason::ReorderOverflow, id);
        }
    }

    fn recover(&mut self, reason: RecoveryReason, frame_id: u32) {
        // A gap after the ready chain leaves all its frames decodable. Under
        // decoder backpressure, keep only the independent frame, if queued.
        if reason == RecoveryReason::ConsumerBacklog && !self.advanced {
            self.ready.retain(|packet| packet.begin.is_keyframe());
        }
        let reordered = self.reordered.len();
        self.reordered.clear();
        self.needs_keyframe = true;
        self.recovery_due = Some(Recovery {
            reason,
            epoch: self.epoch.expect("recovery belongs to a screen epoch"),
            expected: self.expected(),
            frame_id,
            codec: self.last_ready.as_ref().and_then(FrameBegin::video_codec).unwrap_or(0),
            ready: self.ready.len(),
            reordered,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::FrameMode::{self, Av1Delta, Av1Key, Full, H264Delta, H264Key, HevcDelta, HevcKey, Tiles};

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
        assert!(queue.take_recovery().is_none());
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
        assert!(queue.take_recovery().is_none());
        assert_eq!(pop_id(&mut queue, now), Some(2));
        assert!(queue.take_recovery().is_none());
        assert_eq!(pop_id(&mut queue, now), Some(3));
        assert_eq!(pop_id(&mut queue, now), None);
        let recovery = queue.take_recovery().unwrap();
        assert_eq!(recovery.reason, RecoveryReason::ReorderOverflow);
        assert_eq!(recovery.expected, Some(4));
        assert_eq!(recovery.frame_id, 7);
        assert!(queue.take_recovery().is_none());
        queue.push(packet(1, 4, H264Delta), now);
        assert_eq!(pop_id(&mut queue, now), None);
        queue.push(packet(1, 8, H264Key), now);
        assert_eq!(pop_id(&mut queue, now), Some(8));
        assert!(!queue.needs_keyframe());
    }

    #[test]
    fn reorder_expiry_preserves_the_whole_contiguous_prefix() {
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
        assert!(queue.take_recovery().is_none());
        assert_eq!(pop_id(&mut queue, deadline), Some(2));
        assert_eq!(pop_id(&mut queue, deadline), Some(3));
        assert_eq!(pop_id(&mut queue, deadline), Some(4));
        let recovery = queue.take_recovery().unwrap();
        assert_eq!(recovery.reason, RecoveryReason::ReorderTimeout);
        assert_eq!(recovery.expected, Some(5));
        assert_eq!(recovery.frame_id, 6);
    }

    #[test]
    fn an_ordered_arrival_takes_capacity_from_a_remaining_gap() {
        let mut queue = ReceiveQueue::default();
        let now = Instant::now();
        queue.push(packet(1, 1, H264Key), now);
        for id in [2, 3, 6] {
            queue.push(packet(1, id, H264Delta), now);
        }
        assert_eq!(queue.buffered(), BUFFER_LIMIT);
        queue.push(packet(1, 4, H264Delta), now);
        assert_eq!(queue.buffered(), BUFFER_LIMIT);
        assert_eq!(queue.deadline(), None);
        for id in 1..=4 {
            assert_eq!(pop_id(&mut queue, now), Some(id));
        }
        let recovery = queue.take_recovery().unwrap();
        assert_eq!(recovery.reason, RecoveryReason::ReorderOverflow);
        assert_eq!(recovery.expected, Some(5));
        assert_eq!(recovery.frame_id, 6);
    }

    #[test]
    fn ordered_backlog_overflow_keeps_only_a_keyframe() {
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
        assert_eq!(queue.deadline(), None);
        assert_eq!(pop_id(&mut queue, next), Some(13));
        let recovery = queue.take_recovery().unwrap();
        assert_eq!(recovery.reason, RecoveryReason::ConsumerBacklog);
        assert_eq!(recovery.expected, Some(17));
        assert_eq!(recovery.frame_id, 17);
        queue.push(packet(1, 14, Tiles), next);
        assert_eq!(pop_id(&mut queue, next), None);
        queue.push(packet(1, 18, Full), next);
        assert_eq!(pop_id(&mut queue, next), Some(18));
        assert!(!queue.needs_keyframe());
    }

    #[test]
    fn four_contiguous_frames_stay_ordered_over_multiple_reorder_intervals() {
        let mut queue = ReceiveQueue::default();
        let start = Instant::now();
        let frame_interval = Duration::from_millis(17);
        queue.push(packet(1, 1, H264Key), start);
        for id in 2..=4 {
            queue.push(packet(1, id, H264Delta), start + frame_interval * (id - 1));
            assert_eq!(queue.deadline(), None);
        }
        let consume = start + 4 * frame_interval;
        for id in 1..=4 {
            assert_eq!(pop_id(&mut queue, consume), Some(id));
        }
        assert!(!queue.needs_keyframe());
        assert!(queue.take_recovery().is_none());
    }

    #[test]
    fn advanced_codec_preserves_the_prediction_chain_during_decoder_startup() {
        let start = Instant::now();
        for (key, delta) in [(HevcKey, HevcDelta), (Av1Key, Av1Delta)] {
            let mut queue = ReceiveQueue::default();
            queue.push(packet(1, 1, key), start);
            for id in [2, 4, 5] {
                queue.push(packet(1, id, delta), start);
            }
            let later = start + Duration::from_millis(34);
            queue.push(packet(1, 3, delta), later);
            for id in 6..=ADVANCED_BUFFER_LIMIT as u32 + 1 {
                queue.push(packet(1, id, delta), later);
            }
            assert!(queue.needs_keyframe());
            assert!(queue.take_recovery().is_none());
            for id in 1..=ADVANCED_BUFFER_LIMIT as u32 {
                assert_eq!(pop_id(&mut queue, later), Some(id));
            }
            let recovery = queue.take_recovery().unwrap();
            assert_eq!(recovery.reason, RecoveryReason::ConsumerBacklog);
            assert_eq!(recovery.expected, Some(ADVANCED_BUFFER_LIMIT as u32 + 1));
        }
    }

    #[test]
    fn genuine_reorder_at_15_ms_is_repaired_and_at_17_ms_requests_recovery() {
        let start = Instant::now();
        for delay in [15, 17] {
            let mut queue = ReceiveQueue::default();
            queue.push(packet(1, 1, H264Key), start);
            queue.push(packet(1, 2, H264Delta), start);
            queue.push(packet(1, 4, H264Delta), start);
            assert_eq!(queue.deadline(), Some(start + HOLD));

            let arrives = start + Duration::from_millis(delay);
            queue.push(packet(1, 3, H264Delta), arrives);
            for id in [1, 2] {
                assert_eq!(pop_id(&mut queue, arrives), Some(id));
            }
            if delay == 15 {
                for id in [3, 4] {
                    assert_eq!(pop_id(&mut queue, arrives), Some(id));
                }
                assert!(!queue.needs_keyframe());
                assert!(queue.take_recovery().is_none());
            } else {
                assert_eq!(pop_id(&mut queue, arrives), None);
                assert!(queue.needs_keyframe());
                let recovery = queue.take_recovery().unwrap();
                assert_eq!(recovery.reason, RecoveryReason::ReorderTimeout);
                assert_eq!(recovery.epoch, 1);
                assert_eq!(recovery.expected, Some(3));
                assert_eq!(recovery.frame_id, 4);
            }
            assert_eq!(queue.deadline(), None);
        }
    }

    #[test]
    fn a_consecutive_keyframe_replaces_an_older_ready_picture() {
        let now = Instant::now();
        for (key, delta) in [(Full, Tiles), (H264Key, H264Delta), (HevcKey, HevcDelta), (Av1Key, Av1Delta)] {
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
    fn video_deltas_wait_for_a_keyframe_in_their_epoch_and_codec() {
        let now = Instant::now();
        for (key, delta, incompatible) in [
            (H264Key, H264Delta, Tiles),
            (Av1Key, Av1Delta, HevcDelta),
        ] {
            let mut queue = ReceiveQueue::default();
            queue.push(packet(u32::MAX, 9, Full), now);
            queue.push(packet(1, 11, delta), now);
            queue.push(packet(u32::MAX, 99, key), now);
            assert_eq!(pop_id(&mut queue, now), None);
            queue.push(packet(1, 10, key), now);
            assert_eq!(pop_id(&mut queue, now), Some(10));
            assert_eq!(pop_id(&mut queue, now), Some(11));

            queue.push(packet(1, 12, incompatible), now);
            assert_eq!(pop_id(&mut queue, now), None);
            assert_eq!(queue.deadline(), None);
            assert!(queue.needs_keyframe());
            let recovery = queue.take_recovery().unwrap();
            assert_eq!(recovery.reason, RecoveryReason::IncompatibleDelta);
            assert_eq!(recovery.expected, Some(12));
            queue.push(packet(1, 13, delta), now + HOLD);
            assert_eq!(pop_id(&mut queue, now + HOLD), None);
            queue.push(packet(1, 14, key), now + HOLD);
            assert_eq!(pop_id(&mut queue, now + HOLD), Some(14));
        }
    }
}
