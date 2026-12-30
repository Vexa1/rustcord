// Adapted from Serein (https://github.com/ViceVerse-cz/Serein) at commit a0e72cc,
// file `crates/discord-voice/src/video.rs`.
// Copyright (c) 2026 Serein contributors. Licensed under MIT OR Apache-2.0; RustCord's
// modifications are under the same terms. See crates/voice/NOTICE.md.
//
// RustCord changes: a new stream works its way up to its full rate, growth also with a
// little loss, `KeyRequests`, and more retries of a lost packet, found without a search.
//! Small Annex-B H.264 packetizer for a single Go Live video stream.
use std::{collections::VecDeque, time::Duration};
use tokio::time::Instant;

const MTU: usize = 1200;
const RTP_HEADER: usize = 12;
// XChaCha20-Poly1305 tag plus the rtpsize nonce trailer.
const TRANSPORT_OVERHEAD: usize = 20;
// Reserve the original sequence number added by RFC 4588 retransmission.
const MAX_PAYLOAD: usize = MTU - RTP_HEADER - TRANSPORT_OVERHEAD - 2;
pub(crate) const MAX_FRAGMENTS: usize = 2048;
const MAX_DAVE_FRAME: usize = 2 * 1024 * 1024 + 64 * 1024;

pub(crate) struct Packet {
    pub header: [u8; RTP_HEADER],
    pub payload: Vec<u8>,
}

/// libwebrtc's default: the pacer drains at 2.5x the encoder target, so an average frame
/// leaves in well under its frame interval while keyframes still avoid a line-rate burst.
const PACING_FACTOR: f64 = 2.5;
/// Longest sleep the pacer accounts for. A coarse OS timer (Windows' 15.6 ms default tick)
/// or a delayed task sends proportionally more on its next wake instead of losing frames.
const MAX_CATCH_UP: Duration = Duration::from_millis(100);
/// Budget a fresh access unit may send before the first pacing sleep.
const INITIAL_BURST: f64 = (4 * MTU) as f64;

/// One bounded access unit, paced by elapsed time against the encoder target.
pub(crate) struct Pacer {
    packets: std::vec::IntoIter<Packet>,
    credit: f64,
    repair_credit: f64,
    updated: Instant,
    progress: Instant,
    pub deadline: Instant,
}
impl Pacer {
    pub fn new() -> Self {
        Self {
            packets: Vec::new().into_iter(),
            credit: INITIAL_BURST,
            repair_credit: 0.0,
            updated: Instant::now(),
            progress: Instant::now(),
            deadline: Instant::now(),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.packets.len() == 0
    }
    pub fn clear(&mut self) {
        self.packets = Vec::new().into_iter();
    }
    pub fn stale(&self, now: Instant) -> bool {
        !self.is_empty() && now.duration_since(self.progress) >= Duration::from_millis(500)
    }
    pub fn queue(&mut self, packets: Vec<Packet>, now: Instant) {
        // Idle time is not banked into a burst; only the small initial allowance carries over.
        self.credit = self.credit.min(INITIAL_BURST);
        self.updated = now;
        self.packets = packets.into_iter();
        self.deadline = now;
        self.progress = now;
    }
    fn refill(&mut self, now: Instant, bitrate: u32) {
        let elapsed = now
            .saturating_duration_since(self.updated)
            .min(MAX_CATCH_UP)
            .as_secs_f64();
        self.updated = now;
        let target = f64::from(bitrate) / 8.0;
        let added = elapsed * target * PACING_FACTOR;
        // Keep a 5 ms bucket on precise timers; a longer wake may spend what it accrued.
        let limit = (target * PACING_FACTOR * 0.005)
            .max(INITIAL_BURST)
            .max(added);
        self.credit = (self.credit + added).min(limit);
        self.repair_credit = (self.repair_credit + elapsed * target * 0.20).min((2 * MTU) as f64);
    }
    pub fn allow_repair(&mut self, now: Instant, bitrate: u32) -> bool {
        self.refill(now, bitrate);
        if self.credit < MTU as f64 || self.repair_credit < MTU as f64 {
            return false;
        }
        self.credit -= MTU as f64;
        self.repair_credit -= MTU as f64;
        true
    }
    pub fn next_batch(&mut self, now: Instant, bitrate: u32) -> impl Iterator<Item = Packet> + '_ {
        self.refill(now, bitrate);
        let mut count = 0;
        let mut shortfall = 0.0;
        for packet in self.packets.as_slice() {
            let bytes = (RTP_HEADER + packet.payload.len() + TRANSPORT_OVERHEAD) as f64;
            if bytes > self.credit {
                shortfall = bytes - self.credit;
                break;
            }
            self.credit -= bytes;
            count += 1;
        }
        // Sleep until the next media packet, or else a pending repair, is affordable.
        let target = f64::from(bitrate.max(1)) / 8.0;
        let wait = if count < self.packets.len() {
            shortfall / (target * PACING_FACTOR)
        } else {
            ((MTU as f64 - self.repair_credit) / (target * 0.20))
                .max((MTU as f64 - self.credit) / (target * PACING_FACTOR))
                .max(0.0)
        };
        self.deadline = now + Duration::from_secs_f64(wait.min(0.1)).max(Duration::from_millis(1));
        // A large IDR at a reduced bitrate needs time to drain. Only a lack of
        // progress expires it, otherwise every replacement IDR could be cut off too.
        if count > 0 {
            self.progress = now;
        }
        self.packets.by_ref().take(count)
    }
}

/// Conservative loss-based control, with REMB as a ceiling and no growth without feedback.
pub(crate) struct Rate {
    pub target: u32,
    maximum: u32,
    at: Instant,
    last_congestion: Instant,
    clean_reports: u8,
    loss: Option<u8>,
    limit: Option<(u32, Instant)>,
    estimate: Option<u32>,
    /// On the way up from a new stream's start: nothing has spoken against more yet.
    ramping: bool,
    /// Viewers keep losing the picture.
    struggling: bool,
}
impl Rate {
    pub fn new(maximum: u32, now: Instant) -> Self {
        Self {
            target: maximum,
            maximum,
            at: now,
            last_congestion: now,
            clean_reports: 0,
            loss: None,
            limit: None,
            estimate: None,
            ramping: false,
            struggling: false,
        }
    }
    /// For a new stream. Its first second would fill a connection that can't carry the
    /// full rate, and every viewer's picture would stop until that queue is gone: it starts
    /// at a good half instead, and is at the full rate some five seconds later.
    pub fn starting(maximum: u32, now: Instant) -> Self {
        Self {
            target: (u64::from(maximum) * 3 / 5) as u32,
            ramping: true,
            ..Self::new(maximum, now)
        }
    }
    /// Viewers asked for a new key frame again and again: whatever the reports say, the
    /// pictures don't arrive whole at this rate.
    pub fn struggle(&mut self) {
        self.struggling = true;
    }
    pub fn observe(&mut self, loss: Option<u8>, estimate: Option<u32>) {
        if let Some(loss) = loss {
            self.loss = Some(self.loss.map_or(loss, |old| old.max(loss)));
        }
        if let Some(estimate) = estimate {
            // REMB describes the wire rate; leave room for RTP/AEAD and bounded repairs.
            self.estimate = Some(self.estimate.map_or(estimate, |old| old.min(estimate)));
        }
    }
    pub fn tick(&mut self, now: Instant) -> Option<u32> {
        self.update(now, false)
    }
    pub fn tick_stream(&mut self, now: Instant) -> Option<u32> {
        self.update(now, true)
    }
    fn update(&mut self, now: Instant, stream: bool) -> Option<u32> {
        if now.duration_since(self.at) < Duration::from_secs(1) {
            return None;
        }
        let timely = now.duration_since(self.at) < Duration::from_secs(2);
        self.at = now;
        let loss = self.loss.take();
        let estimate = self.estimate.take();
        // Keep raw REMB so a missing report can immediately restore repair headroom.
        let falling = matches!((estimate, self.limit), (Some(new), Some((old, _))) if new < old);
        let clean = stream && timely && !falling && loss == Some(0) && estimate.is_some();
        self.clean_reports = if clean { self.clean_reports.saturating_add(1) } else { 0 };
        if let Some(estimate) = estimate {
            self.limit = Some((estimate, now));
        }
        let ceiling = self
            .limit
            .filter(|(_, at)| now.duration_since(*at) < Duration::from_secs(5))
            .map_or(self.maximum, |(limit, _)| {
                let raw = u64::from(limit);
                let budget = if self.clean_reports >= 5 {
                    raw * 7 / 8
                } else {
                    raw * 4 / 5
                };
                (budget as u32).min(self.maximum)
            })
            .max(250_000.min(self.maximum));
        // A stray lost packet is no congestion: with none allowed, a phone's connection
        // would keep a stream at whatever one bad moment brought it down to.
        let fine = stream && timely && !falling && loss.is_some_and(|loss| loss <= 5);
        let struggling = std::mem::take(&mut self.struggling);
        let mut target = self.target.min(ceiling);
        // Fraction lost is /256. Reduce at >=5%, recover only below 2% for two seconds.
        if loss.is_some_and(|loss| loss >= 13) {
            target = target.saturating_mul(4) / 5;
            self.last_congestion = now;
            self.ramping = false;
        } else if target < self.target {
            self.last_congestion = now;
            self.ramping = false;
        } else if struggling {
            // (Not all the way down: people joining ask for key frames too.)
            let floor = (u64::from(self.maximum) * 2 / 5) as u32;
            target = ((u64::from(target) * 17 / 20) as u32).max(floor.min(target));
            self.last_congestion = now;
            self.ramping = false;
        } else if self.ramping && loss.is_none_or(|loss| loss <= 5) {
            target = target.saturating_add(target / 8).min(ceiling);
            self.ramping = target < self.maximum;
        } else if (fine || (!stream && (loss.is_some_and(|loss| loss <= 5)
            || (loss.is_none() && estimate.is_some()))))
            && now.duration_since(self.last_congestion) >= Duration::from_secs(2)
        {
            // Probe faster only with both a clean report and fresh bandwidth headroom.
            let divisor = if clean { 10 } else { 20 };
            target = target
                .saturating_add((target / divisor).max(25_000))
                .min(ceiling);
        }
        target = target.clamp(250_000.min(self.maximum), self.maximum);
        if stream && target != self.target {
            log::debug!(
                "go live rate: target {} -> {} kbps, ceiling {} kbps, REMB kbps {:?}, loss /256 {:?}",
                self.target / 1000,
                target / 1000,
                ceiling / 1000,
                estimate.map(|n| n / 1000),
                loss
            );
        }
        if target == self.target {
            return None;
        }
        self.target = target;
        Some(target)
    }
}

/// When viewers' requests for a key frame are answered. One key frame is as big as many
/// pictures: sent for every request, they fill the connection, which loses more packets,
/// which brings more requests, and the picture stands still for as long as that goes on.
pub(crate) struct KeyRequests {
    asked: Option<Instant>,
    waiting: bool,
    /// The last few answered.
    answered: VecDeque<Instant>,
}
impl KeyRequests {
    const APART: Duration = Duration::from_secs(1);
    /// A request this soon after a key frame was made is from before it arrived.
    const ON_ITS_WAY: Duration = Duration::from_millis(400);
    const TROUBLE: (usize, Duration) = (4, Duration::from_secs(10));

    pub fn new() -> Self {
        Self { asked: None, waiting: false, answered: VecDeque::new() }
    }
    pub fn request(&mut self, now: Instant) {
        self.waiting |= self
            .asked
            .is_none_or(|asked| now.duration_since(asked) >= Self::ON_ITS_WAY);
    }
    /// Whether to make a key frame now.
    pub fn due(&mut self, now: Instant) -> bool {
        if !self.waiting || self.asked.is_some_and(|asked| now.duration_since(asked) < Self::APART) {
            return false;
        }
        self.waiting = false;
        self.asked = Some(now);
        self.answered.push_back(now);
        true
    }
    /// Whether requests come so often that the pictures must be too much for the connection.
    /// Says so once for each time that happens.
    pub fn trouble(&mut self, now: Instant) -> bool {
        let (many, within) = Self::TROUBLE;
        while self.answered.front().is_some_and(|at| now.duration_since(*at) >= within) {
            self.answered.pop_front();
        }
        let trouble = self.answered.len() >= many;
        if trouble {
            self.answered.clear();
        }
        trouble
    }
}

const HISTORY_PACKETS: usize = 2048;
const HISTORY_BYTES: usize = 2 * 1024 * 1024;
const HISTORY_AGE: Duration = Duration::from_secs(1);
/// A repair can be lost as well. (50 ms apart, so all within the packet's time here.)
const RETRIES: u8 = 5;
struct Sent {
    packet: Packet,
    at: Instant,
    retries: u8,
    last_retry: Option<Instant>,
}
impl Sent {
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.packet.payload.capacity()
    }
}

/// DAVE ciphertext only, cleared across every encryption transition.
#[derive(Default)]
pub(crate) struct History {
    packets: VecDeque<Sent>,
    bytes: usize,
    pending: VecDeque<u16>,
}
impl History {
    pub fn clear(&mut self) {
        self.packets.clear();
        self.pending.clear();
        self.bytes = 0;
    }
    pub fn expire(&mut self, now: Instant) {
        while self
            .packets
            .front()
            .is_some_and(|sent| now.duration_since(sent.at) >= HISTORY_AGE)
        {
            self.bytes -= self.packets.pop_front().unwrap().bytes();
        }
        if self.packets.is_empty() {
            self.pending.clear();
        }
    }
    pub fn remember(&mut self, packet: Packet, now: Instant) {
        self.expire(now);
        // Packets are looked up by their place, so there can't be a gap.
        let number = |packet: &Packet| u16::from_be_bytes([packet.header[2], packet.header[3]]);
        if self
            .packets
            .back()
            .is_some_and(|last| number(&last.packet).wrapping_add(1) != number(&packet))
        {
            self.clear();
        }
        let sent = Sent {
            packet,
            at: now,
            retries: 0,
            last_retry: None,
        };
        let bytes = sent.bytes();
        if bytes > HISTORY_BYTES {
            return;
        }
        while self.packets.len() >= HISTORY_PACKETS || self.bytes + bytes > HISTORY_BYTES {
            self.bytes -= self.packets.pop_front().unwrap().bytes();
        }
        self.bytes += bytes;
        self.packets.push_back(sent);
    }
    fn find(&mut self, sequence: u16) -> Option<&mut Sent> {
        let first = self.packets.front()?.packet.header;
        let place = sequence.wrapping_sub(u16::from_be_bytes([first[2], first[3]]));
        self.packets.get_mut(usize::from(place))
    }
    /// What is no longer here isn't sent again, and no key frame instead of it: a viewer
    /// that can't go on without it asks for one, others have long moved on.
    pub fn request(&mut self, sequences: &[u16], now: Instant) {
        self.expire(now);
        for &seq in sequences.iter().take(128) {
            let wanted = self.find(seq).is_some_and(|sent| {
                sent.retries < RETRIES
                    && sent
                        .last_retry
                        .is_none_or(|at| now.duration_since(at) >= Duration::from_millis(50))
            });
            if wanted && self.pending.len() < 128 && !self.pending.contains(&seq) {
                self.pending.push_back(seq);
            }
        }
    }
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }
    pub fn repair(&mut self, ssrc: u32, sequence: &mut u16, now: Instant) -> Option<Packet> {
        self.expire(now);
        if ssrc == 0 {
            return None;
        }
        // Drain stale requests in this bounded pass, rather than charging an MTU
        // of repair budget for each one and blocking newer useful retransmissions.
        while let Some(seq) = self.pending.pop_front() {
            let Some(sent) = self.find(seq) else {
                continue;
            };
            if sent.retries >= RETRIES {
                continue;
            }
            sent.retries += 1;
            sent.last_retry = Some(now);
            let mut header = sent.packet.header;
            header[1] = (header[1] & 0x80) | 102;
            header[2..4].copy_from_slice(&sequence.to_be_bytes());
            header[8..12].copy_from_slice(&ssrc.to_be_bytes());
            *sequence = sequence.wrapping_add(1);
            let mut payload = Vec::with_capacity(sent.packet.payload.len() + 2);
            payload.extend_from_slice(&seq.to_be_bytes());
            payload.extend_from_slice(&sent.packet.payload);
            return Some(Packet { header, payload });
        }
        None
    }
}

/// Packetize an already DAVE-encrypted Annex-B H.264 frame as RFC 6184 NAL/FU-A RTP.
pub(crate) fn packetize(
    frame: &[u8],
    sequence: &mut u16,
    timestamp: u32,
    ssrc: u32,
) -> Result<Vec<Packet>, &'static str> {
    if frame.len() > MAX_DAVE_FRAME {
        return Err("DAVE H264 frame exceeds the sharing limit");
    }
    let nalus = nalus(frame)?;
    let mut packets = Vec::new();
    for (index, nalu) in nalus.iter().enumerate() {
        if nalu.is_empty() {
            continue;
        }
        let last_nalu = index + 1 == nalus.len();
        if nalu.len() <= MAX_PAYLOAD {
            push(
                &mut packets,
                sequence,
                timestamp,
                ssrc,
                nalu.to_vec(),
                last_nalu,
            )?;
            continue;
        }
        if nalu.len() < 2 {
            return Err("Invalid H264 NAL unit");
        }
        let indicator = (nalu[0] & 0xe0) | 28;
        let kind = nalu[0] & 0x1f;
        let mut offset = 1;
        while offset < nalu.len() {
            let take = (nalu.len() - offset).min(MAX_PAYLOAD - 2);
            let mut payload = Vec::with_capacity(take + 2);
            payload.push(indicator);
            payload.push(
                kind | if offset == 1 { 0x80 } else { 0 }
                    | if offset + take == nalu.len() { 0x40 } else { 0 },
            );
            payload.extend_from_slice(&nalu[offset..offset + take]);
            let last = last_nalu && offset + take == nalu.len();
            push(&mut packets, sequence, timestamp, ssrc, payload, last)?;
            offset += take;
        }
    }
    if packets.is_empty() {
        return Err("H264 frame has no NAL units");
    }
    Ok(packets)
}

pub(crate) fn validate_source(frame: &[u8]) -> Result<(), &'static str> {
    if frame.len() > 2 * 1024 * 1024 {
        return Err("H264 frame exceeds the sharing limit");
    }
    nalus(frame).map(|_| ())
}

fn push(
    packets: &mut Vec<Packet>,
    sequence: &mut u16,
    timestamp: u32,
    ssrc: u32,
    payload: Vec<u8>,
    marker: bool,
) -> Result<(), &'static str> {
    if packets.len() == MAX_FRAGMENTS {
        return Err("H264 frame exceeds fragment limit");
    }
    let mut header = [0; RTP_HEADER];
    header[0] = 0x80;
    header[1] = 101 | u8::from(marker) << 7;
    header[2..4].copy_from_slice(&sequence.to_be_bytes());
    header[4..8].copy_from_slice(&timestamp.to_be_bytes());
    header[8..12].copy_from_slice(&ssrc.to_be_bytes());
    *sequence = sequence.wrapping_add(1);
    packets.push(Packet { header, payload });
    Ok(())
}

fn nalus(frame: &[u8]) -> Result<Vec<&[u8]>, &'static str> {
    let mut starts = Vec::new();
    let mut at = 0;
    while at + 3 <= frame.len() {
        let size = if frame[at..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if frame[at..].starts_with(&[0, 0, 1]) {
            3
        } else {
            at += 1;
            continue;
        };
        if starts.len() == MAX_FRAGMENTS {
            return Err("H264 frame exceeds fragment limit");
        }
        starts.push((at, size));
        at += size;
    }
    if starts.is_empty() || starts[0].0 != 0 {
        return Err("H264 frame is not Annex-B");
    }
    let mut out = Vec::with_capacity(starts.len());
    for (index, (start, size)) in starts.iter().enumerate() {
        let end = starts.get(index + 1).map_or(frame.len(), |next| next.0);
        if start + size >= end {
            return Err("H264 frame contains an empty NAL unit");
        }
        out.push(&frame[start + size..end]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn stream_headroom_requires_consistent_clean_reports() {
        let start = Instant::now();
        let mut rate = Rate::new(20_000_000, start);
        let mut step = |sec, loss, estimate, stream| {
            rate.observe(loss, estimate);
            let now = start + Duration::from_secs(sec);
            if stream {
                rate.tick_stream(now);
            } else {
                rate.tick(now);
            }
            rate.target
        };
        let cap = Some(4_200_000);
        for sec in 1..5 {
            assert_eq!(step(sec, Some(0), cap, true), 3_360_000);
        }
        assert_eq!(step(5, Some(0), cap, true), 3_675_000);
        assert_eq!(step(6, None, None, true), 3_360_000);
        for sec in 7..=11 {
            step(sec, Some(0), cap, true);
        }
        assert_eq!(step(12, Some(1), cap, true), 3_360_000);
        for sec in 13..=17 {
            step(sec, Some(0), cap, true);
        }
        assert_eq!(step(18, Some(0), Some(3_000_000), true), 2_400_000);
        for sec in 19..=25 {
            assert_eq!(step(sec, Some(0), Some(3_000_000), false), 2_400_000);
        }
    }

    #[test]
    fn poor_stream_feedback_cannot_raise_a_reduced_target() {
        for (second, loss, estimate) in [
            (4, Some(0), 9_000_000),
            (3, Some(0), 8_000_000),
            (3, Some(6), 9_000_000),
            (3, None, 9_000_000),
        ] {
            let start = Instant::now();
            let mut rate = Rate::new(10_000_000, start);
            for (sec, cap) in [(1, 4_000_000), (2, 9_000_000)] {
                rate.observe(Some(0), Some(cap));
                rate.tick_stream(start + Duration::from_secs(sec));
            }
            rate.observe(loss, Some(estimate));
            assert_eq!(rate.tick_stream(start + Duration::from_secs(second)), None);
            assert_eq!(rate.target, 3_200_000);
            assert_eq!(rate.clean_reports, 0);
        }
    }

    #[test]
    fn stream_recovers_with_clean_feedback_only() {
        let start = Instant::now();
        let mut rate = Rate::new(10_000_000, start);
        let mut step = |sec, loss, estimate| {
            rate.observe(loss, estimate);
            rate.tick_stream(start + Duration::from_secs(sec));
            rate.target
        };
        assert_eq!(step(1, Some(0), Some(4_000_000)), 3_200_000);
        assert_eq!(step(2, Some(0), Some(9_000_000)), 3_200_000);
        assert_eq!(step(3, Some(0), Some(9_000_000)), 3_520_000);
        assert_eq!(step(4, None, None), 3_520_000);
        assert_eq!(step(5, Some(13), None), 2_816_000);
        assert_eq!(step(6, Some(0), Some(2_000_000)), 1_600_000);
    }

    #[test]
    fn a_new_stream_works_its_way_up_until_something_speaks_against_it() {
        let start = Instant::now();
        let after = |sec| start + Duration::from_secs(sec);
        let mut rate = Rate::starting(10_000_000, start);
        assert_eq!(rate.target, 6_000_000);
        for sec in 1..=5 {
            rate.tick_stream(after(sec));
        }
        assert_eq!(rate.target, 10_000_000);

        let mut rate = Rate::starting(10_000_000, start);
        rate.observe(Some(26), None);
        rate.tick_stream(after(1));
        rate.tick_stream(after(2));
        assert_eq!(rate.target, 4_800_000);
        // Up again with a stray packet lost, and without an estimate of the connection.
        for sec in 3..=30 {
            rate.observe(Some(2), None);
            rate.tick_stream(after(sec));
        }
        assert_eq!(rate.target, 10_000_000);
    }

    #[test]
    fn viewers_losing_the_picture_lower_the_rate_to_a_floor() {
        let start = Instant::now();
        let mut rate = Rate::new(10_000_000, start);
        for sec in 1..=20 {
            rate.struggle();
            rate.observe(Some(0), None);
            rate.tick_stream(start + Duration::from_secs(sec));
            if sec == 1 {
                assert_eq!(rate.target, 8_500_000);
            }
        }
        assert_eq!(rate.target, 4_000_000);
    }

    #[test]
    fn many_requests_make_few_key_frames_and_none_is_forgotten() {
        let start = Instant::now();
        let mut requests = KeyRequests::new();
        assert!(!requests.due(start));
        let (mut made, mut trouble) = (Vec::new(), 0);
        for ms in (0..10_000).step_by(20) {
            let now = start + Duration::from_millis(ms);
            // One viewer asks all the time for five seconds, another once later.
            if ms < 5000 || ms == 5300 {
                requests.request(now);
            }
            if requests.due(now) {
                made.push(ms);
            }
            trouble += u32::from(requests.trouble(now));
        }
        assert_eq!(made, [0, 1000, 2000, 3000, 4000, 5000]);
        assert_eq!(trouble, 1);
        // Too soon after a key frame to be about anything later.
        let mut requests = KeyRequests::new();
        requests.request(start);
        assert!(requests.due(start));
        requests.request(start + Duration::from_millis(300));
        assert!(!requests.due(start + Duration::from_secs(3)));
        requests.request(start + Duration::from_millis(3500));
        assert!(requests.due(start + Duration::from_millis(3500)));
    }

    #[test]
    fn lost_packets_are_sent_again_a_few_times() {
        let start = Instant::now();
        let mut history = History::default();
        for number in 0..10u16 {
            let mut header = [0; RTP_HEADER];
            header[2..4].copy_from_slice(&number.wrapping_add(65_530).to_be_bytes());
            history.remember(Packet { header, payload: vec![number as u8] }, start);
        }
        let mut sequence = 0;
        // (Across the counter's end; one that was never sent is nobody's.)
        history.request(&[65_531, 2, 900], start);
        let sent: Vec<_> = std::iter::from_fn(|| history.repair(9, &mut sequence, start)).map(|p| p.payload[2]).collect();
        assert_eq!(sent, [1, 8]);
        let mut again = 0;
        for ms in (10..900).step_by(10) {
            let now = start + Duration::from_millis(ms);
            history.request(&[2], now);
            again += usize::from(history.repair(9, &mut sequence, now).is_some());
        }
        assert_eq!(again, usize::from(RETRIES) - 1);
    }

    use super::*;
    use crate::{crypto::Dave, test_mls::Delivery};

    fn depacketize(packets: &[Packet]) -> Vec<u8> {
        let mut frame = Vec::new();
        let mut fragmented = false;
        for packet in packets {
            if packet.payload[0] & 0x1f == 28 {
                if packet.payload[1] & 0x80 != 0 {
                    assert!(!fragmented);
                    frame.extend([0, 0, 0, 1]);
                    frame.push((packet.payload[0] & 0xe0) | (packet.payload[1] & 0x1f));
                    fragmented = true;
                } else {
                    assert!(fragmented);
                }
                frame.extend_from_slice(&packet.payload[2..]);
                if packet.payload[1] & 0x40 != 0 {
                    fragmented = false;
                }
            } else {
                assert!(!fragmented);
                frame.extend([0, 0, 0, 1]);
                frame.extend_from_slice(&packet.payload);
            }
        }
        assert!(!fragmented);
        frame
    }
    #[test]
    fn fragments_annex_b_h264_with_a_final_marker() {
        assert!(validate_source(&[0, 0, 0, 1, 0x65, 1, 0, 0, 1]).is_err());
        let mut frame = vec![0, 0, 0, 1, 0x65];
        frame.resize(frame.len() + MAX_PAYLOAD * 2, 7);
        frame.extend([0, 0, 1, 0x41, 9]);
        let mut sequence = 7;
        let packets = packetize(&frame, &mut sequence, 90_000, 11).unwrap();
        assert!(packets.len() > 2 && packets.len() <= MAX_FRAGMENTS);
        assert!(
            packets[..packets.len() - 1]
                .iter()
                .all(|packet| packet.header[1] & 0x80 == 0)
        );
        assert_eq!(packets.last().unwrap().header[1], 101 | 0x80);
        assert!(
            packets
                .iter()
                .all(
                    |packet| packet.header.len() + packet.payload.len() + TRANSPORT_OVERHEAD <= MTU
                )
        );
        assert_eq!(packets[0].payload[0] & 0x1f, 28);
        assert_ne!(packets[0].payload[1] & 0x80, 0);
        let mut rebuilt = Vec::new();
        for packet in packets
            .iter()
            .take_while(|packet| packet.payload[0] & 0x1f == 28)
        {
            if packet.payload[1] & 0x80 != 0 {
                rebuilt.push((packet.payload[0] & 0xe0) | (packet.payload[1] & 0x1f));
            }
            rebuilt.extend_from_slice(&packet.payload[2..]);
        }
        assert_eq!(rebuilt, frame[4..5 + MAX_PAYLOAD * 2]);
    }
    #[test]
    fn dave_h264_ciphertext_packetizes_without_extra_start_codes() {
        let server = Delivery::new();
        let mut alice = Dave::new(1, Some(2), 3).unwrap();
        let mut bob = Dave::new(2, Some(1), 3).unwrap();
        alice.session.set_external_sender(&server.external).unwrap();
        bob.session.set_external_sender(&server.external).unwrap();
        let (commit, welcome) = server.add(&mut alice, &bob.key_package().unwrap());
        let mut committed = vec![0, 5];
        committed.extend(commit);
        let mut welcomed = vec![0, 5];
        welcomed.extend(welcome);
        assert_eq!(alice.group_changed(29, &committed).unwrap(), 5);
        assert_eq!(bob.group_changed(30, &welcomed).unwrap(), 5);
        alice.execute(5).unwrap();
        bob.execute(5).unwrap();

        let mut original = vec![0, 0, 0, 1, 0x67, 0x64, 0, 0x1f, 0xac, 0xd9, 0x40];
        original.extend([0, 0, 0, 1, 0x65, 0x88]);
        original.resize(original.len() + MAX_PAYLOAD * 2, 7);
        let encrypted = alice
            .session
            .encrypt(davey::MediaType::VIDEO, davey::Codec::H264, &original)
            .unwrap()
            .into_owned();
        assert_eq!(nalus(&encrypted).unwrap().len(), 2);
        let mut sequence = 0;
        let packets = packetize(&encrypted, &mut sequence, 90_000, 11).unwrap();
        let restored = depacketize(&packets);
        assert_eq!(restored, encrypted);
        assert_eq!(
            bob.session
                .decrypt(1, davey::MediaType::VIDEO, &restored)
                .unwrap(),
            original
        );
    }
}
