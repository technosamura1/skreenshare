//! Clock domain shared by video and 10 ms Opus packets. Neither machine needs
//! the other one's wall clock. A frame refers to a point relative to the end
//! of an Opus packet, even if video and audio suffer different network delays.
use std::time::{Duration, Instant};

const MAGIC: &[u8; 4] = b"SSM1";
const PACKET_US: i64 = 10_000;
const MAX_AGE: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, Debug)]
pub struct Anchor {
    pub seq: u32,
    pub end: Instant,
}

#[derive(Clone, Copy, Debug)]
pub struct Stamp {
    seq: u32,
    offset_us: i32,
}

fn shift(t: Instant, us: i64) -> Option<Instant> {
    let dt = Duration::from_micros(us.unsigned_abs());
    if us < 0 {
        t.checked_sub(dt)
    } else {
        t.checked_add(dt)
    }
}

fn diff(a: Instant, b: Instant) -> i64 {
    a.saturating_duration_since(b).as_micros() as i64 - b.saturating_duration_since(a).as_micros() as i64
}

impl Anchor {
    // Suppress callback jitter while following steady clock drift. A gap, trim
    // or device change must move the clock at once, not over many seconds.
    pub fn observe(previous: Option<Self>, seq: u32, end: Instant) -> Self {
        if let Some(old) = previous {
            let n = seq.wrapping_sub(old.seq);
            if n < 30 {
                let predicted = old.end + Duration::from_millis(n as u64 * 10);
                let error = diff(end, predicted);
                if error.abs() < 18_000 {
                    return Self {
                        seq,
                        end: shift(predicted, error / 8).unwrap_or(end),
                    };
                }
            }
        }
        Self { seq, end }
    }

    pub fn stamp(self, captured: Instant) -> Option<Stamp> {
        let offset = diff(captured, self.end);
        (offset.abs() <= 100_000).then_some(Stamp {
            seq: self.seq,
            offset_us: offset as i32,
        })
    }
}

impl Stamp {
    pub fn presentation(self, local: Anchor) -> Option<Instant> {
        let frames = self.seq.wrapping_sub(local.seq) as i32;
        let delta = frames as i64 * PACKET_US + self.offset_us as i64;
        if delta.unsigned_abs() > MAX_AGE.as_micros() as u64 {
            return None;
        }
        shift(local.end, delta)
    }
}

// Only sent after capability negotiation. This header travels inside the
// video payload so fragments, repairs and encryption stay unchanged.
pub fn pack(data: &[u8], stamp: Option<Stamp>) -> Vec<u8> {
    let Some(stamp) = stamp else { return data.to_vec() };
    let mut packet = Vec::with_capacity(12 + data.len());
    packet.extend_from_slice(MAGIC);
    packet.extend_from_slice(&stamp.seq.to_le_bytes());
    packet.extend_from_slice(&stamp.offset_us.to_le_bytes());
    packet.extend_from_slice(data);
    packet
}

pub fn unpack(data: &[u8]) -> (&[u8], Option<Stamp>) {
    if data.len() <= 12 || !data.starts_with(MAGIC) {
        return (data, None);
    }
    let seq = u32::from_le_bytes(data[4..8].try_into().unwrap());
    let offset_us = i32::from_le_bytes(data[8..12].try_into().unwrap());
    (
        &data[12..],
        (offset_us.unsigned_abs() <= 100_000).then_some(Stamp { seq, offset_us }),
    )
}

/// Start decoding early enough for conversion and presentation. With no
/// clock (legacy audio), keep the old movie buffer and immediate game mode.
pub fn due(arrived: Instant, presentation: Option<Instant>, delay: Duration, game: bool, control: bool, lead: Duration) -> Instant {
    if control {
        return arrived;
    }
    let cap = if game { Duration::from_millis(45) } else { MAX_AGE };
    let hold = match presentation {
        Some(t) => t.saturating_duration_since(arrived),
        None if game => Duration::ZERO,
        None => delay,
    };
    arrived + hold.saturating_sub(lead).min(cap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_streams_and_bad_prefixes() {
        let data = &[0, 0, 0, 1, 0x67, 0x12];
        assert_eq!(pack(data, None), data);
        assert!(unpack(data).1.is_none());
        assert!(unpack(b"SSM1").1.is_none());
        let now = Instant::now();
        let a = Anchor { seq: 45, end: now };
        assert!(a.stamp(now + Duration::from_secs(1)).is_none());
        let mut pkt = pack(data, a.stamp(now));
        pkt[8..12].copy_from_slice(&i32::MIN.to_le_bytes());
        assert!(unpack(&pkt).1.is_none());
        assert_eq!(unpack(&pkt).0, data);
    }

    #[test]
    fn ten_minutes_at_120_with_drift_and_independent_packet_jitter() {
        let host = Instant::now();
        let viewer = host + Duration::from_secs(987);
        let mut clock = None;
        let mut max_error = 0;
        for i in 0..72_000u64 {
            let us = i * 1_000_000 / 120;
            let seq = us / 10_000;
            let src = Anchor {
                seq: seq as u32,
                end: host + Duration::from_micros(seq * 10_000),
            };
            let pkt = pack(&[0, 0, 1, 0x42], src.stamp(host + Duration::from_micros(us)));
            let (nal, stamp) = unpack(&pkt);
            assert_eq!(nal, [0, 0, 1, 0x42]);
            // Playback hardware is 500 ppm slower. A callback reports the
            // queue tail several packets past the video, with +/-1 ms noise.
            let tail = seq + 7;
            let noise = (i * 179 % 2001) as i64 - 1000;
            let end = viewer + Duration::from_micros(tail * 10_005 + 110_000);
            clock = Some(Anchor::observe(clock, tail as u32, shift(end, noise).unwrap()));
            let at = stamp.unwrap().presentation(clock.unwrap());
            let expected = viewer + Duration::from_micros(us + us / 2000 + 110_000);
            let arrived = expected - Duration::from_millis(40 + i * 13 % 60);
            let when = due(arrived, at, Duration::ZERO, false, false, Duration::from_millis(5));
            max_error = max_error.max(diff(when + Duration::from_millis(5), expected).abs());
        }
        assert!(max_error < 1200, "worst scheduling error {max_error} us");
    }

    #[test]
    fn first_fragment_repair_preserves_video_time_and_codec() {
        use crate::{
            encsel, net,
            reassembly::Reassembler,
            retx::{Poll, Sender},
        };
        let t = Instant::now();
        let audio = Anchor { seq: 1234, end: t };
        let mut nal = vec![0; 2 * net::MAX_PAYLOAD];
        nal[..6].copy_from_slice(&[0, 0, 0, 1, 0x40, 1]);
        let frame = pack(&nal, audio.stamp(t + Duration::from_micros(8333)));
        let mut sender = Sender::new(42, t);
        let mut receiver = Reassembler::new();
        let mut complete = Vec::new();
        let mut feed = |pkt: Vec<u8>, now: Instant| {
            let (ty, b) = net::parse_header(&pkt, 42).unwrap();
            assert_eq!(ty, net::PT_VIDEO);
            receiver.on_fragment(
                now,
                u32::from_le_bytes(b[..4].try_into().unwrap()),
                u16::from_le_bytes(b[4..6].try_into().unwrap()),
                u16::from_le_bytes(b[6..8].try_into().unwrap()),
                b[8] == 1,
                &b[9..],
                &mut complete,
            );
        };
        sender.push_frame(0, true, &frame);
        let mut n = 0;
        while let Poll::Send(pkt) = sender.poll(t, 1e6) {
            if n != 0 {
                feed(pkt, t);
            }
            n += 1;
        }
        assert_eq!(n, 3);
        let repaired = t + Duration::from_millis(40);
        sender.on_nack(repaired, 0, &[0]);
        let Poll::Send(pkt) = sender.poll(repaired, 1e6) else {
            panic!("missing repair")
        };
        feed(pkt, repaired);
        assert_eq!(complete.len(), 1);
        let (data, stamp) = unpack(&complete[0].0);
        assert_eq!(data, nal);
        assert_eq!(encsel::detect_codec(data), Some(encsel::Codec::Hevc));
        let local = Anchor {
            seq: 1238,
            end: t + Duration::from_millis(140),
        };
        assert_eq!(stamp.unwrap().presentation(local), Some(t + Duration::from_micros(108333)));
    }

    #[test]
    fn bounded_after_stall_and_immediate_on_control() {
        let t = Instant::now();
        let late = Some(t + Duration::from_secs(9));
        let zero = Duration::ZERO;
        assert_eq!(due(t, late, zero, false, false, zero), t + MAX_AGE);
        assert_eq!(due(t, late, zero, true, false, zero), t + Duration::from_millis(45));
        assert_eq!(due(t, late, zero, false, true, zero), t);
        assert_eq!(
            due(t, None, Duration::from_millis(90), false, false, Duration::from_millis(5)),
            t + Duration::from_millis(85)
        );
        let a = Anchor { seq: 4, end: t };
        assert!(a.stamp(t).unwrap().presentation(Anchor { seq: 600, end: t }).is_none());
        assert_eq!(
            Anchor::observe(Some(a), 5, t + Duration::from_secs(1)).end,
            t + Duration::from_secs(1)
        );
    }
}
