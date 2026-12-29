// System audio: WASAPI loopback capture on the host, jitter-buffered playback on the client.
// Local PCM feeds Opus on the 48 kHz path. Older receivers use the legacy audio packetizer.
use anyhow::{bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream};
use crate::playout::{PlayStats, Playout};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Starts capturing what the default output device plays. `on_audio(stereo_i16, sample_rate)`.
pub fn start_capture(mut on_audio: impl FnMut(&[i16], u32) + Send + 'static) -> Result<Stream> {
    let host = cpal::default_host();
    let dev = host.default_output_device().context("нет устройства вывода звука")?;
    let cfg = dev.default_output_config()?;
    let ch = cfg.channels() as usize;
    let rate = cfg.sample_rate();
    let config = cfg.config();
    let err = |e| eprintln!("звук (захват): {e}");
    let mut stereo: Vec<i16> = Vec::new();
    let stream = match cfg.sample_format() {
        SampleFormat::F32 => dev.build_input_stream::<f32, _, _>(
            config,
            move |data, _| {
                stereo.clear();
                for f in data.chunks(ch) {
                    let l = f[0];
                    let r = if ch > 1 { f[1] } else { l };
                    stereo.push((l.clamp(-1.0, 1.0) * 32767.0).round() as i16);
                    stereo.push((r.clamp(-1.0, 1.0) * 32767.0).round() as i16);
                }
                on_audio(&stereo, rate);
            },
            err,
            None,
        )?,
        SampleFormat::I16 => dev.build_input_stream::<i16, _, _>(
            config,
            move |data, _| {
                stereo.clear();
                for f in data.chunks(ch) {
                    stereo.push(f[0]);
                    stereo.push(if ch > 1 { f[1] } else { f[0] });
                }
                on_audio(&stereo, rate);
            },
            err,
            None,
        )?,
        f => bail!("неподдерживаемый формат звука: {f:?}"),
    };
    stream.play()?;
    Ok(stream)
}

/// Capture-side glitches seen on this machine (WASAPI DATA_DISCONTINUITY: samples were lost before we read them).
pub static CAPTURE_GLITCHES: AtomicU64 = AtomicU64::new(0);

/// Puts the calling (audio) thread into the Windows "Pro Audio" MMCSS class, so a busy game or encoder
/// cannot starve it (starved audio threads are a classic source of crackle). Falls back to the highest
/// plain priority when MMCSS refuses.
pub fn boost_audio_thread() {
    use windows::core::w;
    use windows::Win32::System::Threading::{AvSetMmThreadCharacteristicsW, GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};
    unsafe {
        let mut task = 0u32;
        if AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task).is_err() {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        }
    }
}

#[derive(Default)]
struct Output {
    sound: Playout,
    tail_seq: Option<u32>,
    clock: Option<crate::media_clock::Anchor>,
    last_callback: Option<Instant>,
}

impl Output {
    fn render(&mut self, out: &mut [f32], ch: usize, dst_rate: f64, callback: Instant, device_us: i64) {
        if self.last_callback.is_some_and(|last| callback.saturating_duration_since(last) > Duration::from_millis(150)) {
            self.clock = None;
        }
        self.last_callback = Some(callback);
        self.sound.render(out, ch, dst_rate);
        // End of the most recent decoded packet as heard by the output
        // device, including callback lead and any trim in this render.
        self.clock = if self.sound.playing() {
            let queued = self.sound.level_sec() + (out.len() / ch) as f64 / dst_rate;
            let end = callback + Duration::from_micros(device_us.clamp(0, 500_000) as u64) + Duration::from_secs_f64(queued);
            self.tail_seq.map(|seq| crate::media_clock::Anchor::observe(self.clock, seq, end))
        } else {
            None
        };
    }
}

#[derive(Clone)]
pub struct AudioQueue {
    buf: Arc<Mutex<Output>>,
    /// How long a sample pushed now takes to reach the speakers (buffer + device), in µs.
    delay_us: Arc<AtomicI64>,
}

impl AudioQueue {
    pub fn push(&self, samples: &[i16], rate: u32) {
        let mut output = self.buf.lock().unwrap();
        output.tail_seq = None;
        output.clock = None;
        output.sound.push(samples, rate);
    }

    pub fn push_opus(&self, samples: &[i16], rate: u32, seq: u32) {
        let mut output = self.buf.lock().unwrap();
        output.sound.push(samples, rate);
        output.tail_seq = Some(seq);
    }

    pub fn presentation(&self, stamp: crate::media_clock::Stamp) -> Option<Instant> {
        let output = self.buf.lock().unwrap();
        // The anchor is at the *future* end of the buffered sound. Use callback age instead.
        if output.last_callback?.elapsed() > Duration::from_millis(150) { return None; }
        stamp.presentation(output.clock?)
    }

    /// Current audio delay on this side; the video waits this long so lips match the sound.
    pub fn delay(&self) -> Duration {
        let us = self.delay_us.load(Ordering::Relaxed);
        if us <= 0 || self.buf.lock().unwrap().last_callback.is_none_or(|t| t.elapsed() > Duration::from_millis(150)) {
            return Duration::ZERO;
        }
        Duration::from_micros(us as u64)
    }

    /// Playback health counters for viewer.log.
    pub fn stats(&self) -> PlayStats {
        self.buf.lock().unwrap().sound.stats
    }

    /// «Игра» (small sound cushion) or «Кино» (lip-sync cushion), switchable while playing.
    pub fn set_game(&self, game: bool) {
        self.buf.lock().unwrap().sound.set_profile(if game { crate::playout::GAME } else { crate::playout::MOVIE });
    }
}

pub struct Player {
    pub queue: AudioQueue,
    /// Level and mute (the viewer's right-click panel changes it; the callback below applies it).
    pub volume: Arc<crate::volume::VolumeCtl>,
    _stream: Stream,
}

pub fn start_playback() -> Result<Player> {
    let host = cpal::default_host();
    let dev = host.default_output_device().context("нет устройства вывода звука")?;
    let cfg = dev.default_output_config()?;
    if cfg.sample_format() != SampleFormat::F32 {
        bail!("неподдерживаемый формат вывода звука: {:?}", cfg.sample_format());
    }
    let ch = cfg.channels() as usize;
    let dst_rate = cfg.sample_rate() as f64;
    let queue = AudioQueue { buf: Arc::new(Mutex::new(Output::default())), delay_us: Arc::new(AtomicI64::new(0)) };
    let q2 = queue.clone();
    let (lvl, muted) = crate::volume::load(&crate::volume::read_settings());
    let volume = Arc::new(crate::volume::VolumeCtl::new(lvl, muted));
    let vol2 = volume.clone();
    let mut gain_now = volume.gain();
    let probe = crate::avsync::enabled();
    let mut beep = crate::avsync::BeepEdge::new(dst_rate as u32);
    let mut boosted = false;
    let stream = dev.build_output_stream::<f32, _, _>(
        cfg.config(),
        move |out: &mut [f32], info: &cpal::OutputCallbackInfo| {
            if !boosted {
                boosted = true;
                boost_audio_thread();
            }
            let ts = info.timestamp();
            let device_us = ts.playback.duration_since(ts.callback).as_micros() as i64;
            let t0 = if probe { crate::avsync::now_us() + device_us } else { 0 };
            {
                let callback = Instant::now();
                let mut b = q2.buf.lock().unwrap();
                let level = b.sound.level_sec();
                let fallback = if level > 0.001 { (level * 1e6) as i64 + device_us } else { 0 };
                q2.delay_us.store(fallback, Ordering::Relaxed);
                b.render(out, ch, dst_rate, callback, device_us);
            }
            // Sync probe before the volume: timing doesn't depend on how loud the viewer listens (or mute).
            if probe {
                for (k, f) in out.chunks(ch).enumerate() {
                    if beep.feed(f[0]) {
                        crate::avsync::log("client_audio", t0 + (k as f64 * 1e6 / dst_rate) as i64);
                    }
                }
            }
            crate::volume::apply_gain(out, ch, &mut gain_now, vol2.gain());
        },
        |e| eprintln!("звук (вывод): {e}"),
        None,
    )?;
    stream.play()?;
    Ok(Player { queue, volume, _stream: stream })
}

#[cfg(test)]
mod sync_tests {
    use super::*;
    use crate::{media_clock::Anchor, opusaudio, net};
    use std::sync::atomic::AtomicU32;

    // Actual Opus -> packet redundancy -> playout -> simulated device. The
    // first non-silent decoded sample must coincide with its video marker.
    #[test]
    fn opus_marker_tracks_sound_after_a_lost_packet() {
        let start = Instant::now();
        let mut tx = opusaudio::Tx::new(7, Arc::new(AtomicU32::new(0)), 128).unwrap();
        let mut rx = opusaudio::Rx::new().unwrap();
        let mut output = Output::default();
        let ms = Duration::from_millis;
        let mut estimate = None;
        let mut heard = None;
        for i in 0..60u64 {
            let tick = start + ms(i * 10);
            let mut samples = [0; opusaudio::FRAME_SAMPLES];
            if i == 31 {
                for (j, pair) in samples.chunks_exact_mut(2).enumerate() {
                    pair.fill(((j as f64 * 0.2).sin() * 20000.0) as i16);
                }
            }
            tx.push(&samples, |pkt| {
                if i != 31 {
                    rx.on_datagram(tick, &pkt[net::HEADER_LEN..], &mut |pcm, rate, seq| {
                        output.sound.push(pcm, rate);
                        output.tail_seq = Some(seq);
                    });
                }
            });
            let mut out = [0.0; 960];
            output.render(&mut out, 2, 48_000.0, tick, 12_000);
            if i == 34 {
                let src = Anchor { seq: i as u32, end: tick + ms(10) - tx.tail_delay() };
                estimate = src.stamp(start + ms(310)).unwrap().presentation(output.clock.unwrap());
            }
            if let Some(j) = out.chunks_exact(2).position(|v| v[0].abs() > 0.1) {
                heard.get_or_insert(tick + ms(12) + Duration::from_secs_f64(j as f64 / 48_000.0));
            }
        }
        assert_eq!(rx.stats.recovered, 1);
        let (a,b) = (estimate.unwrap(), heard.unwrap());
        let error = a.max(b) - a.min(b);
        println!("Opus marker error: {error:?}");
        assert!(error < ms(2));
        for i in 60..90 {
            output.render(&mut [0.0; 960], 2, 48_000.0, start + ms(i * 10), 12_000);
        }
        assert!(output.clock.is_none(), "starved sound must release video");
    }
}

#[test]
fn stopped_audio_device_does_not_hold_video_for_queued_sound() {
    let now = Instant::now();
    let anchor = crate::media_clock::Anchor { seq: 55, end: now + Duration::from_millis(180) };
    let stamp = anchor.stamp(anchor.end).unwrap();
    let output = Output { clock: Some(anchor), last_callback: Some(now - Duration::from_millis(190)), ..Default::default() };
    let q = AudioQueue { buf: Arc::new(Mutex::new(output)), delay_us: Arc::new(AtomicI64::new(0)) };
    assert!(q.presentation(stamp).is_none());
    q.buf.lock().unwrap().last_callback = Some(Instant::now());
    assert_eq!(q.presentation(stamp), Some(anchor.end));
}
