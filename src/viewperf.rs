// Viewer-side performance bookkeeping, pure std (tested on Linux through tools/lossim): accumulators for the
// diagnostics line, an arrival jitter meter, the "hardware decoder isn't really working" detector, the
// convert-cost governor and the catch-up rule.

/// Microsecond samples -> (average ms, max ms, count) per reporting interval.
#[derive(Default, Clone, Copy)]
pub struct Acc {
    n: u64,
    sum: u64,
    max: u64,
}

impl Acc {
    pub fn add(&mut self, us: u64) {
        self.n += 1;
        self.sum += us;
        self.max = self.max.max(us);
    }

    /// Returns (avg ms, max ms, samples) and starts a new interval.
    pub fn take(&mut self) -> (f64, f64, u64) {
        let r = if self.n == 0 { (0.0, 0.0, 0) } else { (self.sum as f64 / self.n as f64 / 1000.0, self.max as f64 / 1000.0, self.n) };
        *self = Acc::default();
        r
    }
}

/// A frame that is later than this past its due time (arrival + the lip-sync hold) is "behind".
pub const LATE_LIMIT: std::time::Duration = std::time::Duration::from_millis(50);
/// Whatever the clocks say, a backlog this many frames deeper than normal is always caught up on.
pub const HARD_BACKLOG: usize = 12;

/// The backlog limit for `should_show`: the frames the lip-sync hold keeps queued anyway at the current frame
/// rate, plus `HARD_BACKLOG`. A fixed 12 was right for 60 fps (the hold keeps 5-7 queued) but at 144 fps the
/// hold alone keeps 12-17 queued, and every frame would have been skipped as "behind".
pub fn backlog_limit(hold: std::time::Duration, frame_interval: std::time::Duration) -> usize {
    let normal = if frame_interval.is_zero() { 0.0 } else { (hold.as_secs_f64() / frame_interval.as_secs_f64()).ceil() };
    (normal as usize).min(64) + HARD_BACKLOG
}

/// Whether a frame should be converted and shown. `waiting` frames are queued behind it, `late` is how long
/// past its due time it is. A frame is always decoded (P-frames depend on each other); only the expensive
/// part is skipped, and only when we are really late.
///
/// The old rule looked at the queue depth alone. But holding every frame back for lip sync (sound sits ~80-120 ms
/// in its jitter buffer) legitimately keeps 5-7 frames queued at 60 fps, so that rule dropped 2 of 3 frames in
/// steady state: "host sends 50, viewer shows 25-30" with a 2 ms decode.
pub fn should_show(waiting: usize, late: std::time::Duration, backlog_limit: usize) -> bool {
    waiting < 2 || (late <= LATE_LIMIT && waiting < backlog_limit)
}

/// Arrival jitter of completed frames: smoothed mean absolute deviation of the frame interval, the longest gap
/// and how many gaps over 100 ms followed a flowing stream (a static screen also makes such gaps: no frames are sent).
#[derive(Default)]
pub struct JitterMeter {
    last_us: Option<u64>,
    mean: f64,
    dev: f64,
    prev_dt: f64,
    max_gap: f64,
    stalls: u32,
}

impl JitterMeter {
    pub fn feed(&mut self, now_us: u64) {
        if let Some(l) = self.last_us {
            let dt = now_us.saturating_sub(l) as f64;
            if dt > 100_000.0 && self.prev_dt < 40_000.0 && self.prev_dt > 0.0 {
                self.stalls += 1;
            }
            self.max_gap = self.max_gap.max(dt);
            if dt < 100_000.0 {
                // gaps from an idle screen must not pollute the jitter estimate
                self.mean += (dt - self.mean) / 16.0;
                self.dev += ((dt - self.mean).abs() - self.dev) / 16.0;
            }
            self.prev_dt = dt;
        }
        self.last_us = Some(now_us);
    }

    /// (jitter ms, longest gap ms, stalls) since the last call.
    pub fn take(&mut self) -> (f64, f64, u32) {
        let r = (self.dev / 1000.0, self.max_gap / 1000.0, self.stalls);
        self.max_gap = 0.0;
        self.stalls = 0;
        r
    }
}

/// Notices a hardware decoder that was opened but doesn't deliver: several errors in a row, or a pile of
/// packets and no picture at all.
pub struct HwWatch {
    errors: u32,
    silent: u32,
}

impl HwWatch {
    pub const MAX_ERRORS: u32 = 5;
    pub const MAX_SILENT_PACKETS: u32 = 40;

    pub fn new() -> Self {
        HwWatch { errors: 0, silent: 0 }
    }

    /// Count consecutive access units without output, including after a
    /// successful start. An idle desktop sends no packets and does not count.
    pub fn on_packet(&mut self, ok: bool, pictures: u32) -> bool {
        self.silent = if pictures > 0 { 0 } else { self.silent.saturating_add(1) };
        self.errors = if ok { 0 } else { self.errors.saturating_add(1) };
        self.errors >= Self::MAX_ERRORS || self.silent >= Self::MAX_SILENT_PACKETS
    }

    pub fn request_key(&self) -> bool {
        self.silent == 12 || self.errors == 2
    }
}

/// Colour conversion + scaling runs on the CPU; when it gets slow (a 4K stream on a weak PC) the cheaper
/// bilinear filter takes over, and bicubic returns when there is plenty of time again.
pub struct CostGovernor {
    ema_ms: f64,
    pub fast: bool,
}

impl CostGovernor {
    pub const ENTER_MS: f64 = 14.0;
    pub const LEAVE_MS: f64 = 5.0;

    pub fn new() -> Self {
        CostGovernor { ema_ms: 0.0, fast: false }
    }

    pub fn feed(&mut self, ms: f64) -> bool {
        self.ema_ms = if self.ema_ms == 0.0 { ms } else { self.ema_ms + (ms - self.ema_ms) / 8.0 };
        if !self.fast && self.ema_ms > Self::ENTER_MS {
            self.fast = true;
        } else if self.fast && self.ema_ms < Self::LEAVE_MS {
            self.fast = false;
        }
        self.fast
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acc_reports_and_resets() {
        let mut a = Acc::default();
        for us in [1000, 3000, 8000] {
            a.add(us);
        }
        let (avg, max, n) = a.take();
        assert!((avg - 4.0).abs() < 1e-9 && (max - 8.0).abs() < 1e-9 && n == 3);
        assert_eq!(a.take().2, 0);
    }

    #[test]
    fn catch_up_skips_only_when_really_late() {
        use std::time::Duration as D;
        let lim = backlog_limit(D::from_millis(100), D::from_micros(16_667)); // 60 fps
        assert_eq!(lim, 6 + HARD_BACKLOG);
        // lip-sync hold keeps a deep queue, but every frame is on time: show all of them
        assert!(should_show(6, D::ZERO, lim) && should_show(11, D::from_millis(10), lim));
        // late and with a backlog: skip the expensive part
        assert!(!should_show(3, D::from_millis(80), lim) && !should_show(2, D::from_millis(51), lim));
        // late but alone in the queue: show it (nothing newer to jump to)
        assert!(should_show(0, D::from_millis(200), lim) && should_show(1, D::from_millis(200), lim));
        assert!(!should_show(lim, D::ZERO, lim));
    }

    #[test]
    fn at_144_fps_the_lip_sync_queue_is_not_a_backlog() {
        use std::time::Duration as D;
        // 120 ms of hold at 144 fps keeps ~17 frames queued: all on time, all shown.
        let lim = backlog_limit(D::from_millis(120), D::from_micros(6_944));
        assert!(should_show(17, D::ZERO, lim), "limit {lim}");
        assert!(!should_show(lim, D::ZERO, lim));
        // A static screen (no frames for a while) must not make the limit silly.
        assert_eq!(backlog_limit(D::from_millis(120), D::ZERO), HARD_BACKLOG);
    }

    #[test]
    fn steady_stream_has_low_jitter_and_no_stalls() {
        let mut j = JitterMeter::default();
        for i in 0..200u64 {
            j.feed(i * 16_667);
        }
        let (jit, gap, stalls) = j.take();
        assert!(jit < 0.5, "{jit}");
        assert!((gap - 16.667).abs() < 0.01 && stalls == 0);
    }

    #[test]
    fn uneven_arrival_raises_jitter_and_a_stall_is_counted_once() {
        let mut j = JitterMeter::default();
        let mut t = 0u64;
        for i in 0..100u64 {
            t += if i % 2 == 0 { 5_000 } else { 28_000 };
            j.feed(t);
        }
        let (jit, _, _) = j.take();
        assert!(jit > 5.0, "{jit}");
        t += 400_000;
        j.feed(t);
        let (_, gap, stalls) = j.take();
        assert!(gap > 399.0 && stalls == 1);
        // a pause right after another pause (idle screen) is not a new stall
        t += 400_000;
        j.feed(t);
        assert_eq!(j.take().2, 0);
    }

    #[test]
    fn hw_watch_gives_up_on_errors_or_silence_but_not_on_one_glitch() {
        let mut w = HwWatch::new();
        assert!(!w.on_packet(false, 0));
        assert!(!w.on_packet(true, 1)); // recovered: counter reset
        for _ in 0..HwWatch::MAX_ERRORS - 1 {
            assert!(!w.on_packet(false, 0));
        }
        assert!(w.on_packet(false, 0));
        let mut w = HwWatch::new();
        for i in 1..=HwWatch::MAX_SILENT_PACKETS {
            assert_eq!(w.on_packet(true, 0), i == HwWatch::MAX_SILENT_PACKETS);
        }
        // Initial success must not hide a mid-stream stall. Recoverable
        // gaps ask for a keyframe before abandoning hardware.
        let mut w = HwWatch::new();
        for _ in 0..500 {
            assert!(!w.on_packet(true, 1));
            assert!(!w.request_key());
        }
        for i in 1..=18 {
            assert!(!w.on_packet(true, 0));
            assert_eq!(w.request_key(), i == 12);
        }
        assert!(!w.on_packet(true, 1));
        for i in 1..=HwWatch::MAX_SILENT_PACKETS {
            assert_eq!(w.on_packet(true, 0), i == HwWatch::MAX_SILENT_PACKETS);
        }
    }

    #[test]
    fn governor_switches_with_hysteresis() {
        let mut g = CostGovernor::new();
        for _ in 0..30 {
            g.feed(2.0);
        }
        assert!(!g.fast);
        for _ in 0..30 {
            g.feed(20.0);
        }
        assert!(g.fast);
        for _ in 0..10 {
            g.feed(8.0); // between the thresholds: stays fast
        }
        assert!(g.fast);
        for _ in 0..60 {
            g.feed(1.0);
        }
        assert!(!g.fast);
    }
}
