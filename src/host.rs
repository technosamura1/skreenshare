// Host side: capture -> NVENC -> paced UDP. Audio goes straight from the WASAPI callback.
use crate::capture::{self, Capturer, Event, MonitorInfo};
use crate::audiopkt::AudioTx;
use crate::net::{self, Code};
use crate::audiosel::{self, AudioPlan, AudioPrefs};
use crate::netq::{NetQuality, Sample, Side};
use crate::ratectl::{RateControl, ReportTracker};
use crate::retx::{self, pacer_rate, KeyGate, Poll};
use crate::ui::{self, Exchange};
use crate::video::{BgraScaler, Encoder, EncoderConfig};
use crate::wincap::WindowCapturer;
use crate::preview;
use anyhow::{bail, Result};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct HostOpts {
    pub monitor: Option<usize>,
    /// Stream only this window (HWND). The stream keeps the monitor's resolution; the window is letterboxed in it.
    pub window: Option<isize>,
    /// "Авто": start low and ramp up to `bitrate_mbps` (the ceiling) while the link is clean.
    pub auto_bitrate: bool,
    pub bitrate_mbps: u32,
    pub fps: u32,
    /// The streamer's ceiling for the stream's height (quality.rs): `AUTO` = follow the viewer.
    pub max_height: u16,
    pub preset: String,
    pub max_send_mbps: u32,
    pub audio: bool,
    pub audio_prefs: AudioPrefs,
    pub exchange: Exchange,
    /// What the viewer may control at the start (the window can change it while streaming). Nothing by default.
    pub control: crate::inputlogic::Perms,
}

pub fn pick_monitor(choice: Option<usize>, interactive: bool) -> Result<MonitorInfo> {
    let mut mons = capture::list_monitors()?;
    if mons.is_empty() {
        bail!("не найдено ни одного монитора");
    }
    if let Some(i) = choice {
        if i >= mons.len() {
            bail!("монитора {i} нет (есть 0..{})", mons.len() - 1);
        }
        return Ok(mons.swap_remove(i));
    }
    let default = mons.iter().position(|m| m.primary).unwrap_or(0);
    if mons.len() == 1 || !interactive {
        return Ok(mons.swap_remove(default));
    }
    println!("Какой монитор показывать?");
    for (i, m) in mons.iter().enumerate() {
        let star = if i == default { "  (основной)" } else { "" };
        println!("  [{}] {}x{} — {}{star}", i + 1, m.width, m.height, m.adapter);
    }
    let s = ui::ask(&format!("Номер (Enter = {}): ", default + 1));
    let i = s.parse::<usize>().ok().filter(|&n| n >= 1 && n <= mons.len()).map(|n| n - 1).unwrap_or(default);
    Ok(mons.swap_remove(i))
}

/// Frames waiting for the paced sender beyond which new screen updates are skipped (the channel holds 6).
const MAX_BACKLOG: usize = 3;

struct Shared {
    running: AtomicBool,
    keyreq: AtomicBool,
    start: Instant,
    last_seen_ms: AtomicU64,
    sent_bytes: AtomicU64,
    resent: AtomicU64,
    /// Raw packet loss in the last client reports, in 1/10000 (for the status line).
    loss_bp: AtomicU32,
    /// Pacer rate, bytes per second.
    send_rate: AtomicU64,
    /// The viewer announced (PT_CAPS) that it plays Opus audio.
    peer_opus: AtomicBool,
    peer_clock: AtomicBool,
    audio_tail: Mutex<Option<crate::media_clock::Anchor>>,
    /// Recent Opus frames, for answering the viewer's audio NACKs (set once the Opus sender exists).
    audio_hist: Mutex<Option<crate::opusaudio::History>>,
    /// Encoded video frames the paced sender has not finished sending yet (in the channel or being sent).
    backlog: AtomicUsize,
    /// Frames skipped because the sender was still busy (instead of encoding them and breaking the chain).
    skipped_busy: AtomicU64,
    /// What the viewer asked for (PT_QUALITY): wanted height << 16 | height of its window. 0 = nothing yet.
    viewer_quality: AtomicU32,
}

impl Shared {
    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }
}

enum AudioSource {
    Off,
    /// Process loopback: only one window's process, or everything except the voice app / ourselves.
    Process(#[allow(dead_code)] crate::loopback::Capture),
    /// Plain loopback of the whole system; only used when process loopback is unavailable and nothing must be excluded.
    Everything(#[allow(dead_code)] cpal::Stream),
}

type AudioSink = Box<dyn FnMut(&[i16], u32) + Send>;

fn audio_sender(sock: Arc<UdpSocket>, peer: SocketAddr, token: u32, sh: Arc<Shared>, seq: Arc<AtomicU32>) -> AudioSink {
    // Every datagram carries the previous one's samples too (see audiopkt.rs), so one lost packet is rebuilt.
    let mut tx = AudioTx::new(token, seq.clone());
    // Opus (v0.7.4+) for viewers that announced it; 48 kHz only (the usual rate of the process loopback capture),
    // anything else keeps the older mu-law format that every viewer understands.
    let mut opus_tx: Option<crate::opusaudio::Tx> = None;
    let mut opus_failed = false;
    let mut beep = crate::avsync::BeepEdge::new(48_000);
    *sh.audio_tail.lock().unwrap() = None;
    Box::new(move |samples, rate| {
        let callback = Instant::now();
        if crate::avsync::enabled() {
            let frames = samples.len() / 2;
            let now = crate::avsync::now_us();
            for (i, f) in samples.chunks_exact(2).enumerate() {
                if beep.feed(f[0] as f32 / 32768.0) {
                    crate::avsync::log("host_audio", now - ((frames - i) as i64 * 1_000_000 / rate as i64));
                }
            }
        }
        let mut send = |pkt: &[u8]| {
            net::send_media(&sock, pkt, peer);
            sh.sent_bytes.fetch_add(pkt.len() as u64, Ordering::Relaxed);
        };
        if rate == 48_000 && sh.peer_opus.load(Ordering::Relaxed) && !opus_failed {
            if opus_tx.is_none() {
                match crate::opusaudio::Tx::new(token, seq.clone(), 128) {
                    Ok(t) => {
                        *sh.audio_hist.lock().unwrap() = Some(t.history.clone());
                        opus_tx = Some(t);
                    }
                    Err(e) => {
                        eprintln!("Opus недоступен ({e:#}), звук идёт в старом формате");
                        opus_failed = true;
                    }
                }
            }
            if let Some(t) = opus_tx.as_mut() {
                let first = seq.load(Ordering::Relaxed);
                t.push(samples, &mut send);
                let after = seq.load(Ordering::Relaxed);
                if after != first {
                    // The callback can contain a fraction of a packet or several packets.
                    let end = callback - t.tail_delay();
                    let mut a = sh.audio_tail.lock().unwrap();
                    *a = Some(crate::media_clock::Anchor::observe(*a, after.wrapping_sub(1), end));
                }
                return;
            }
        }
        *sh.audio_tail.lock().unwrap() = None;
        tx.push(samples, rate, &mut send);
    })
}

/// What to capture for the current source, given the user's checkboxes: see `audiosel::choose`.
fn plan_audio(prefs: AudioPrefs, window: Option<isize>) -> AudioPlan {
    let window_pid = window.and_then(crate::wincap::audio_pid_of);
    audiosel::choose(prefs, window_pid, crate::loopback::find_voice_app().map(|v| v.0), std::process::id())
}

/// Starts the capture for `want`. Never streams the voice chat back to the friend: if a running voice app should be
/// excluded and can't be, no audio at all. `fallback` is what is used when "only this window" is not possible
/// (older Windows): the same choice with the window checkbox off. `shown` is the window title, for the status line.
fn start_audio(make_sink: &dyn Fn() -> AudioSink, want: AudioPlan, fallback: AudioPlan, shown: Option<&str>) -> AudioSource {
    use crate::loopback::{self, Mode};
    // Sync test: capture only the beacon, so the viewer's own playback on this PC isn't re-captured.
    if let Some(pid) = std::env::var("SS_AUDIO_ONLY_PID").ok().and_then(|v| v.parse().ok()) {
        return match loopback::start(pid, Mode::Include, make_sink()) {
            Ok(c) => AudioSource::Process(c),
            Err(e) => {
                ui::audio_status(&format!("Звук не захватывается: {e:#}"));
                AudioSource::Off
            }
        };
    }
    let mut window_note = String::new();
    if let AudioPlan::OnlyProcess(pid) = want {
        match loopback::start(pid, Mode::Include, make_sink()) {
            Ok(c) => {
                ui::audio_status(&format!(
                    "Звук: только из окна «{}» — другие программы и Discord не слышны",
                    crate::source::ellipsize(shown.unwrap_or("окно"), 40)
                ));
                return AudioSource::Process(c);
            }
            Err(e) => window_note = format!(" (звук только из окна здесь недоступен: {e:#})"),
        }
    }
    let target = if matches!(want, AudioPlan::OnlyProcess(_)) { fallback.pid() } else { want.pid() };
    let me = std::process::id();
    let voice = loopback::find_voice_app().filter(|v| v.0 == target);
    match loopback::start(target, Mode::Exclude, make_sink()) {
        Ok(c) => {
            ui::audio_status(&match (&voice, target == me) {
                (Some((_, name)), _) => format!("Звук: передаётся всё, кроме {name} — эха не будет{window_note}"),
                (None, true) if loopback::find_voice_app().is_some() => {
                    format!("Звук: передаётся весь звук компьютера, Discord тоже слышен{window_note}")
                }
                _ => format!("Звук: передаётся весь звук компьютера{window_note}"),
            });
            AudioSource::Process(c)
        }
        Err(e) if voice.is_some() => {
            ui::audio_status(&format!(
                "Звук выключен: эта Windows не умеет исключать {} из захвата, а иначе зритель слышал бы себя ({e:#})",
                voice.unwrap().1
            ));
            AudioSource::Off
        }
        Err(_) => match crate::audio::start_capture(make_sink()) {
            Ok(s) => {
                ui::audio_status(&format!("Звук: передаётся весь звук компьютера{window_note}"));
                AudioSource::Everything(s)
            }
            Err(e) => {
                ui::audio_status(&format!("Звук не захватывается: {e:#}"));
                AudioSource::Off
            }
        },
    }
}

/// Where the picture comes from: the whole monitor or one window.
enum Cap {
    Screen(Capturer),
    Window(Box<WindowCapturer>),
    /// Whole monitor through WGC on systems with border control. DDA uses its own exclusion flag.
    Monitor(Box<WindowCapturer>),
}

/// Prevent Desktop Duplication from seeing the host overlay, including the control-request banner.
/// Wait for the overlay thread's acknowledgement, not an arbitrary sleep: drawing can be delayed.
fn sync_annotation_capture(cap: &Cap, capture_safe: &AtomicBool, paused: &AtomicBool,
    exclusion: &Mutex<Option<crate::captureexclude::Exclusion>>) -> Result<()> {
    // Pause before EVERY backend transition; confirmation must match the actual backend.
    paused.store(false, Ordering::SeqCst);
    capture_safe.store(false, Ordering::SeqCst);
    let start = Instant::now();
    while !paused.load(Ordering::Acquire) {
        if start.elapsed() > Duration::from_secs(2) {
            bail!("не удалось дождаться скрытия указки и стикеров перед переключением захвата");
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let dda = matches!(cap, Cap::Screen(_));
    let safe = crate::captureexclude::allows(*exclusion.lock().unwrap(), dda);
    capture_safe.store(safe, Ordering::SeqCst);
    crate::net::conn_log(&format!("оверлей: backend={}, разрешён={safe}", if dda { "DDA" } else { "WGC" }));
    Ok(())
}

/// Prefer low-latency Desktop Duplication for a whole monitor. The overlay has
/// its own verified DDA exclusion; WGC remains an explicit override/fallback.
fn open_screen(monitor: &MonitorInfo) -> Result<Cap> {
    let forced = std::env::var("SS_CAPTURE").unwrap_or_default();
    if !crate::captureexclude::use_wgc_monitor(&forced) {
        match Capturer::new(monitor) {
            Ok(c) => {
                crate::net::conn_log("захват экрана: Desktop Duplication (быстрый путь без рамки; оверлей проверяется отдельно)");
                return Ok(Cap::Screen(c));
            }
            Err(e) if forced == "dd" => return Err(e),
            Err(e) => crate::net::conn_log(&format!("Desktop Duplication недоступен ({e:#}); пробую Windows Graphics Capture")),
        }
    }
    let w = WindowCapturer::new_monitor(monitor.left + monitor.width as i32 / 2, monitor.top + monitor.height as i32 / 2)?;
    crate::net::conn_log("захват экрана: Windows Graphics Capture (резервный путь)");
    Ok(Cap::Monitor(Box::new(w)))
}

/// Opens window capture, or says why it can't be done (the caller then shows the full screen).
fn open_window(h: isize) -> Result<Cap> {
    Ok(Cap::Window(Box::new(WindowCapturer::new(h)?)))
}

/// Switch to the full screen after the window was lost: a visible message and a fresh keyframe.
fn fall_back_to_screen(why: &str, monitor: &MonitorInfo) -> Result<Cap> {
    ui::source_status(&format!("{why} — транслирую весь экран"), true);
    ui::source_label(&crate::source::source_label(None));
    open_screen(monitor)
}

/// What a live source switch produced.
struct Switched {
    cap: Cap,
    /// Set when another monitor was chosen (its size is the new canvas).
    monitor: Option<MonitorInfo>,
    /// The window title when a window is shown now.
    title: Option<String>,
    status: String,
    label: String,
}

/// Opens the requested source *before* the running one is touched: on an error the caller just keeps streaming
/// what it had. `current` is the monitor being streamed (the canvas of every window).
fn open_requested(req: crate::source::SourceReq, current: &MonitorInfo, showing_screen: bool) -> Result<Option<Switched>> {
    use crate::source::SourceReq;
    match req {
        SourceReq::Window(h) => {
            let title = crate::wincap::title_of(h);
            let c = open_window(h)?;
            let note = match &c {
                Cap::Window(w) if w.border == crate::wincap::BorderState::Unavailable => crate::source::BORDER_NOTE,
                _ => "",
            };
            Ok(Some(Switched {
                status: format!(
                    "Транслирую окно «{}» (в кадре {}×{}){note}",
                    crate::source::ellipsize(&title, 50),
                    current.width & !1,
                    current.height & !1
                ),
                label: crate::source::source_label(Some(&title)),
                cap: c,
                monitor: None,
                title: Some(title),
            }))
        }
        SourceReq::Monitor(i) => {
            let mut mons = capture::list_monitors()?;
            if i >= mons.len() {
                bail!("монитора {} нет (есть {})", i + 1, mons.len());
            }
            let multi = mons.len() > 1;
            let m = mons.swap_remove(i);
            if showing_screen && m.same_output(current) {
                return Ok(None); // already showing exactly this
            }
            let c = open_screen(&m)?;
            let (status, label) = if m.primary || !multi {
                ("Транслирую весь экран".to_string(), crate::source::source_label(None))
            } else {
                (format!("Транслирую монитор {} ({}×{})", i + 1, m.width, m.height), format!("Монитор {}", i + 1))
            };
            Ok(Some(Switched { cap: c, monitor: Some(m), title: None, status, label }))
        }
    }
}

/// The micro self-preview for the GUI. Works from the frame the encoder was just given, so it shows exactly
/// what is sent. Cheap by design: nothing at all unless the GUI is looking (heartbeat), at most ~6.7 pictures a
/// second, area-downscale of the frame (~ms), RGB packing, and the heavy part (compression, base64, the pipe
/// write) on its own thread, with a one-slot queue that drops the picture when that thread is busy.
struct Preview {
    gate: preview::Gate,
    scaler: BgraScaler,
    small: Vec<u8>,
    rgb: Vec<u8>,
    tx: ui::PreviewTx,
    /// A frame was encoded since the last picture (a static screen is not re-sent).
    stale: bool,
    /// The encoder holds a real frame (not the blank buffer of a just-created encoder).
    has_frame: bool,
    was_on: bool,
    /// When the last picture was made (host clock, ms).
    last_ms: u64,
}

impl Preview {
    fn new() -> (Preview, std::thread::JoinHandle<()>) {
        let (tx, th) = ui::preview_worker();
        let p = Preview {
            gate: preview::Gate::new(),
            scaler: BgraScaler::for_preview(),
            small: Vec::new(),
            rgb: Vec::new(),
            tx,
            stale: false,
            has_frame: false,
            was_on: false,
            last_ms: 0,
        };
        (p, th)
    }

    /// The encoder was (re)created: its buffer holds nothing to show yet.
    fn reset(&mut self) {
        self.has_frame = false;
        self.stale = false;
    }

    /// A frame has just been encoded.
    fn note_frame(&mut self) {
        self.has_frame = true;
        self.stale = true;
    }

    /// `starved_after_ms`: 0 = called in an idle moment; otherwise called right after an encode and only works
    /// if no picture was made for that long. A busy stream (encoder running behind the capture rate, e.g. a
    /// game at 50 fps) has no idle moments at all, and the preview used to starve there.
    fn maybe(&mut self, enc: Option<&Encoder>, canvas: (u32, u32), now_ms: u64, starved_after_ms: u64) {
        if starved_after_ms > 0 && now_ms < self.last_ms + starved_after_ms {
            return;
        }
        let on = ui::preview_wanted();
        if on && !self.was_on {
            self.stale = self.has_frame; // window shown again: one fresh picture right away
        }
        self.was_on = on;
        if !on || !self.stale || !self.has_frame || !self.gate.due(now_ms) {
            return;
        }
        let Some(e) = enc else { return };
        let t0 = Instant::now();
        let (src, stride) = e.last_input();
        let (pw, ph) = preview::preview_size(canvas.0, canvas.1);
        self.small.resize(pw as usize * ph as usize * 4, 0);
        if self.scaler.scale(src, canvas.0, canvas.1, stride, &mut self.small, pw, ph, pw as usize * 4).is_err() {
            return;
        }
        preview::pack_rgb(&self.small, pw, ph, pw as usize * 4, &mut self.rgb);
        let _ = self.tx.try_send((pw, ph, std::mem::take(&mut self.rgb))); // busy thread: skip this one
        self.stale = false;
        self.last_ms = now_ms;
        self.gate.done(now_ms, t0.elapsed().as_micros() as u64);
    }
}

pub fn run(o: HostOpts) -> Result<()> {
    let interactive = matches!(o.exchange, Exchange::Console) && !ui::ipc();
    let monitor = pick_monitor(o.monitor, interactive)?;
    println!("Показываю монитор {}x{} ({})", monitor.width, monitor.height, monitor.adapter);

    println!("Определяю адрес в интернете...");
    let (sock, nat) = net::open_and_discover()?;
    let sock = Arc::new(sock);
    {
        let (r, s) = net::socket_buffers(&sock);
        println!("Буферы сокета: приём {} КБ, отправка {} КБ", r / 1024, s / 1024);
    }
    ui::report_nat(&nat);
    let token = net::random_token();
    let me = Code::for_socket(net::ROLE_HOST, token, &sock, &nat);
    if let Some(secret) = me.secret {
        net::install_session_key(&secret, token, net::ROLE_HOST);
    }
    ui::show_code(&o.exchange, &me.encode(), "host.code", "Ваш код — передайте его зрителю:")?;
    let peer_code = ui::read_code(
        &o.exchange,
        net::ROLE_CLIENT,
        Some(token),
        "client.code",
        "Вставьте сюда код ответа от зрителя и нажмите Enter:",
        &sock,
        nat.keepalive_server,
    )?;
    println!("Соединяюсь...");
    let peer = net::punch(&sock, net::ROLE_HOST, token, &peer_code.cands, Duration::from_secs(30), false)?;
    println!("Подключено! Идёт трансляция.");
    ui::connected();
    stream(sock, peer, token, monitor, &o)
}

/// Preserve cadence through short overruns. Allow at most one frame
/// of debt, never a burst after an idle desktop or a long stall.
pub(crate) fn frame_deadline(previous: Instant, started: Instant, period: Duration) -> Instant {
    if started.saturating_duration_since(previous) > 2 * period {
        started + period
    } else {
        (previous + period).max(started)
    }
}

#[test]
fn cadence_absorbs_jitter_but_does_not_bank_idle_time() {
    let t = Instant::now();
    let step = Duration::from_secs_f64(1.0 / 120.0);
    let mut due = t;
    for i in 0..1200 {
        let start = due + Duration::from_micros(i % 2500);
        due = frame_deadline(due, start, step);
    }
    assert_eq!(due, t + 1200 * step);
    let restart = due + Duration::from_secs(2);
    assert_eq!(frame_deadline(due, restart, step), restart + step);
}

fn stream(sock: Arc<UdpSocket>, peer: SocketAddr, token: u32, mut monitor: MonitorInfo, o: &HostOpts) -> Result<()> {
    let _awake = crate::keepawake::SessionAwake::acquire()?;
    let sh = Arc::new(Shared {
        running: AtomicBool::new(true),
        keyreq: AtomicBool::new(true),
        start: Instant::now(),
        last_seen_ms: AtomicU64::new(0),
        sent_bytes: AtomicU64::new(0),
        resent: AtomicU64::new(0),
        loss_bp: AtomicU32::new(0),
        send_rate: AtomicU64::new(pacer_rate(if o.auto_bitrate { crate::ratectl::auto_start(o.bitrate_mbps as f64) } else { o.bitrate_mbps as f64 }, o.max_send_mbps)),
        peer_opus: AtomicBool::new(false),
        peer_clock: AtomicBool::new(false),
        audio_tail: Mutex::new(None),
        audio_hist: Mutex::new(None),
        backlog: AtomicUsize::new(0),
        skipped_busy: AtomicU64::new(0),
        viewer_quality: AtomicU32::new(0),
    });
    {
        let sh = sh.clone();
        ui::on_stop(move || sh.running.store(false, Ordering::Relaxed));
    }
    // Remote control: its own thread (timeout, emergency hotkey, answers); packets are applied by the receiver below.
    let input = crate::inputhost::InputHost::new(o.control);
    {
        let sh = sh.clone();
        input.spawn(sock.clone(), peer, token, move || sh.running.load(Ordering::Relaxed));
    }
    // The viewer's laser pointer and reactions, drawn over the picture on this screen.
    let annot_view = crate::annotview::AnnotView::spawn(input.region_handle(), Some(input.clone()));
    // Control receiver owns annot_view; the capture loop needs the same safety/acknowledgement flags.
    let annot_capture_safe = annot_view.capture_safe.clone();
    let annot_paused = annot_view.paused.clone();
    let annot_exclusion = annot_view.exclusion.clone();
    let (nack_tx, nack_rx) = mpsc::channel::<(u32, Vec<u16>)>();
    let (rep_tx, rep_rx) = mpsc::channel::<crate::ratectl::ReportDelta>();

    // Control channel from the client.
    {
        let sock = sock.clone();
        let sh = sh.clone();
        let input = input.clone();
        std::thread::spawn(move || {
            let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));
            let mut buf = [0u8; 2048];
            let mut out = Vec::with_capacity(64);
            let mut tracker = ReportTracker::default();
            while sh.running.load(Ordering::Relaxed) {
                if sh.now_ms().saturating_sub(sh.last_seen_ms.load(Ordering::Relaxed)) > 10_000 {
                    println!("Соединение потеряно.");
                    sh.running.store(false, Ordering::Relaxed);
                    break;
                }
                let (n, from) = match sock.recv_from(&mut buf) {
                    Ok(x) => x,
                    Err(e) if net::is_benign(&e) => continue,
                    Err(e) => {
                        eprintln!("сеть: {e}");
                        continue;
                    }
                };
                if from != peer { continue; }
                if n >= net::HEADER_LEN {
                    let t = u32::from_le_bytes(buf[1..5].try_into().unwrap());
                    if t == token {
                        net::absorb_media_pair(token);
                    }
                }
                let raw = &buf[..n];
                let opened;
                let pkt: &[u8] = match net::open_incoming(raw) {
                    net::Incoming::Drop => continue,
                    net::Incoming::Plain => raw,
                    net::Incoming::Opened(p) => {
                        opened = p;
                        &opened
                    }
                };
                let Some((ty, body)) = net::parse_header(pkt, token) else { continue };
                sh.last_seen_ms.store(sh.now_ms(), Ordering::Relaxed);
                net::absorb_media_pair(token);
                match ty {
                    net::PT_KEYREQ => sh.keyreq.store(true, Ordering::Relaxed),
                    net::PT_PING => {
                        net::write_header(&mut out, net::PT_PONG, token);
                        out.extend_from_slice(body);
                        net::send_media(&sock, &out, from);
                    }
                    net::PT_PUNCH => net::answer_punch(&sock, token, net::ROLE_HOST, body, from),
                    net::PT_CAPS => {
                        let flags = body.first().copied().unwrap_or(0);
                        sh.peer_opus.store(flags & net::CAP_OPUS != 0, Ordering::Relaxed);
                        sh.peer_clock.store(flags & net::CAP_MEDIA_CLOCK != 0, Ordering::Relaxed);
                        if flags & net::CAP_ENC != 0 {
                            net::note_peer_enc(token);
                        }
                        input.set_peer_caps(flags);
                    }
                    // Remote control: only from the connected viewer's address, and only acted on if the owner allowed it.
                    net::PT_INPUT if from == peer => input.on_input(body),
                net::PT_ANNOT if from == peer => annot_view.on_packet(body),
                net::PT_CTLREQ if from == peer => input.on_ctl_request(body),
                    net::PT_QUALITY if from == peer => {
                        if let Some((want, win_h)) = crate::quality::decode(body) {
                            sh.viewer_quality.store((want as u32) << 16 | win_h as u32, Ordering::Relaxed);
                        }
                    }
                    net::PT_ANACK => {
                        // Resend audio the viewer is still missing (a few per request: it only asks for what it needs).
                        let hist = sh.audio_hist.lock().unwrap().clone();
                        if let Some(h) = hist {
                            for seq in crate::opusaudio::parse_anack(body).into_iter().take(8) {
                                if h.datagram(token, seq, &mut out) {
                                    net::send_media(&sock, &out, from);
                                    sh.sent_bytes.fetch_add(out.len() as u64, Ordering::Relaxed);
                                }
                            }
                        }
                    }
                    net::PT_NACK => {
                        if let Some(n) = retx::parse_nack(body) {
                            let _ = nack_tx.send(n);
                        }
                    }
                    net::PT_REPORT => {
                        if let Some(d) = tracker.on_report(body) {
                            sh.loss_bp.store((d.missed * 10_000 / d.total().max(1)) as u32, Ordering::Relaxed);
                            let _ = rep_tx.send(d);
                        }
                    }
                    net::PT_BYE => {
                        println!("Зритель отключился.");
                        ui::viewer_left();
                        sh.running.store(false, Ordering::Relaxed);
                    }
                    _ => {}
                }
            }
        });
    }

    // Paced sender. Keeps recent frames' datagrams so packets the client reports lost can be resent
    // (retransmissions go out before new frames, see retx.rs).
    let (tx, rx) = mpsc::sync_channel::<(Vec<u8>, bool, u32)>(6);
    let sender = {
        let sock = sock.clone();
        let sh = sh.clone();
        std::thread::spawn(move || {
            let mut s = retx::Sender::new(token, Instant::now());
            let mut closed = false;
            loop {
                let now = Instant::now();
                while let Ok((fid, idxs)) = nack_rx.try_recv() {
                    s.on_nack(now, fid, &idxs);
                }
                if !s.busy() && !closed {
                    match rx.try_recv() {
                        Ok((data, key, fid)) => {
                            sh.backlog.fetch_sub(1, Ordering::Relaxed);
                            s.push_frame(fid, key, &data)
                        }
                        Err(mpsc::TryRecvError::Empty) => {}
                        Err(mpsc::TryRecvError::Disconnected) => closed = true,
                    }
                }
                match s.poll(now, sh.send_rate.load(Ordering::Relaxed) as f64) {
                    Poll::Send(p) => {
                        net::send_media(&sock, &p, peer);
                        sh.sent_bytes.fetch_add(p.len() as u64, Ordering::Relaxed);
                        sh.resent.store(s.resent, Ordering::Relaxed);
                    }
                    Poll::Wait(d) if d > Duration::from_millis(2) => std::thread::sleep(Duration::from_millis(1)),
                    Poll::Wait(_) => std::thread::yield_now(),
                    Poll::Idle if closed => break,
                    Poll::Idle => match rx.recv_timeout(Duration::from_millis(2)) {
                        Ok((data, key, fid)) => {
                            sh.backlog.fetch_sub(1, Ordering::Relaxed);
                            s.push_frame(fid, key, &data)
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => closed = true,
                    },
                }
            }
        })
    };

    let seq = Arc::new(AtomicU32::new(0));
    let sender_for_audio = || audio_sender(sock.clone(), peer, token, sh.clone(), seq.clone());
    let mut prefs = o.audio_prefs;

    // The stream canvas is the monitor's size whatever is shown, so going from a window back to the full screen
    // (or the other way round) never changes the resolution the viewer gets.
    let mut canvas = (monitor.width & !1, monitor.height & !1);
    let mut window_title = None;
    let mut cap = match o.window {
        Some(h) => {
            let title = crate::wincap::title_of(h);
            match open_window(h) {
                Ok(c) => {
                    let note = match &c {
                        Cap::Window(w) if w.border == crate::wincap::BorderState::Unavailable => crate::source::BORDER_NOTE,
                        _ => "",
                    };
                    ui::source_status(
                        &format!(
                            "Транслирую окно «{}» (в кадре {}×{}){note}",
                            crate::source::ellipsize(&title, 50),
                            canvas.0,
                            canvas.1
                        ),
                        false,
                    );
                    ui::source_label(&crate::source::source_label(Some(&title)));
                    window_title = Some(title);
                    c
                }
                Err(e) => fall_back_to_screen(&format!("Окно «{}» не удалось захватить ({e:#})", crate::source::ellipsize(&title, 40)), &monitor)?,
            }
        }
        None => {
            ui::source_status("Транслирую весь экран", false);
            ui::source_label(&crate::source::source_label(None));
            open_screen(&monitor)?
        }
    };
    sync_annotation_capture(&cap, &annot_capture_safe, &annot_paused, &annot_exclusion)?;
    // The window whose process is the sound source (None while a whole screen is shown).
    let mut audio_window = match &cap {
        Cap::Window(_) => o.window,
        Cap::Screen(_) | Cap::Monitor(_) => None,
    };
    let mut audio_want = plan_audio(prefs, audio_window);
    let mut audio = if o.audio {
        start_audio(&sender_for_audio, audio_want, plan_audio(AudioPrefs { window_only: false, ..prefs }, None), window_title.as_deref())
    } else {
        AudioSource::Off
    };
    let mut audio_check = Instant::now();
    let mut audio_dirty = false;
    let (mut pv, pv_thread) = Preview::new();
    let mut scratch: Vec<u8> = Vec::new();
    let mut period = Duration::from_secs_f64(1.0 / o.fps as f64);
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let mut enc_short = String::new();
    let mut enc: Option<Encoder> = None;
    let mut cursor_scratch = Vec::new();
    let mut motion = crate::quality::MotionAuto::default();
    let mut limit = motion.limit(o.max_height, crate::quality::AUTO, 0, o.fps);
    let mut dirty = true;
    let mut force_key = true;
    let mut next_due = Instant::now();
    let mut captured = next_due;
    // A single repeated input releases the last frame on a static desktop.
    // Never feed a second repeat until a new real frame or a key request arrives.
    let mut tail_due = false;
    let mut gate = KeyGate::new(Instant::now());
    let mut fid = 0u32;
    let mut stat_t = Instant::now();
    let mut stat_frames = 0u32;
    let mut stat_inputs = 0u32;
    let mut stat_overruns = 0u32;
    // Measure the expensive host-side stages separately, to diagnose 60/144 FPS limits.
    let mut stat_prep = Duration::ZERO;
    let mut stat_encode = Duration::ZERO;
    let mut stat_prep_peak = Duration::ZERO;
    let mut stat_encode_peak = Duration::ZERO;
    let mut stat_bytes0 = 0u64;
    let mut flash = crate::avsync::FlashEdge::default();
    // "Авто": the cap follows the stream's resolution; a chosen number is the streamer's own cap and stays.
    // A software encoder may lower either (`enc_cap`).
    let mut enc_cap: Option<f64> = None;
    let rate_cap = |h: u32, enc_cap: Option<f64>| {
        let m = if o.auto_bitrate { (o.bitrate_mbps as f64).min(crate::quality::auto_mbps(h)) } else { o.bitrate_mbps as f64 };
        enc_cap.map_or(m, |c| m.min(c))
    };
    let mut rc = if o.auto_bitrate {
        RateControl::new_auto(rate_cap(crate::quality::fit(canvas.0, canvas.1, limit).1, None), Instant::now())
    } else {
        RateControl::new(o.bitrate_mbps as f64, Instant::now())
    };
    sh.send_rate.store(pacer_rate(rc.cur, o.max_send_mbps), Ordering::Relaxed);
    let mut stat_n = 0u32;
    let mut weak = false;
    let rate_mode = |rc: &RateControl| if rc.ramp.is_some() { "ramp" } else if o.auto_bitrate { "auto" } else { "fixed" };
    if o.auto_bitrate {
        ui::rate(rc.cur, rate_mode(&rc));
    }
    // Network lamp: judged from each viewer report (loss, round-trip time, retransmissions, did we cut quality).
    let mut nq = NetQuality::new(Side::Host);
    let mut nq_t = Instant::now();
    let mut nq_emit = Instant::now() - Duration::from_secs(10);
    let (mut nq_bytes, mut nq_resent) = (0u64, 0u64);
    ui::net(&nq);
    // One graph point per second for the launcher (what was actually sent, ping, loss).
    let (mut gr_t, mut gr_bytes) = (Instant::now(), sh.sent_bytes.load(Ordering::Relaxed));
    let mut stat_resent0 = 0u64;
    let mut stat_updates = 0u32;
    let mut stat_skipped0 = 0u64;

    while sh.running.load(Ordering::Relaxed) {
        let loss = sh.loss_bp.load(Ordering::Relaxed) as f64 / 10_000.0;
        while let Ok(d) = rep_rx.try_recv() {
            let t = Instant::now();
            if let Some(mbps) = rc.update(t, d) {
                if let Some(e) = enc.as_mut() {
                    e.set_bitrate((mbps * 1e6) as u64);
                }
                sh.send_rate.store(pacer_rate(mbps, o.max_send_mbps), Ordering::Relaxed);
                if o.auto_bitrate {
                    ui::rate(mbps, rate_mode(&rc));
                }
            }
            let (bytes, resent) = (sh.sent_bytes.load(Ordering::Relaxed), sh.resent.load(Ordering::Relaxed));
            let pkts = (bytes.saturating_sub(nq_bytes) / 1200).max(1) as f64;
            let total = d.total().max(1) as f64;
            let sample = Sample {
                dt_ms: (t.duration_since(nq_t).as_millis() as u32).clamp(100, 2000),
                loss: d.missed as f64 / total,
                residual: d.residual as f64 / total,
                rtt_ms: (d.rtt_us > 0).then(|| d.rtt_us as f64 / 1000.0),
                retx: (resent.saturating_sub(nq_resent) as f64 / pkts).min(1.0),
                cut: rc.recently_cut(t),
                bitrate: rc.cur,
                max_bitrate: rc.max(),
            };
            (nq_t, nq_bytes, nq_resent) = (t, bytes, resent);
            if nq.update(sample).is_some() || nq_emit.elapsed() > Duration::from_secs(2) {
                nq_emit = Instant::now();
                ui::net(&nq);
            }
            if gr_t.elapsed() >= Duration::from_millis(950) {
                let secs = gr_t.elapsed().as_secs_f64();
                gr_t = t;
                let sent = sh.sent_bytes.load(Ordering::Relaxed);
                ui::graph(sent.saturating_sub(gr_bytes) as f64 * 8.0 / 1e6 / secs, sample.rtt_ms, sample.loss);
                gr_bytes = sent;
            }
        }
        // The sound checkboxes changed in the GUI.
        if let Some(l) = ui::take_audio_request() {
            if let Some(p) = prefs.parse_line(&l) {
                if p != prefs {
                    prefs = p;
                    audio_dirty = true;
                }
            }
        }
        // Re-aim the audio capture when something changed: the shown window / screen, the checkboxes, or Discord
        // started, quit or restarted (its voices must never leak in).
        if o.audio && (audio_dirty || audio_check.elapsed() > Duration::from_secs(3)) {
            audio_check = Instant::now();
            audio_dirty = false;
            let want = plan_audio(prefs, audio_window);
            if want != audio_want {
                audio_want = want;
                drop(std::mem::replace(&mut audio, AudioSource::Off)); // release the old capture first
                // The packet sequence is shared, so the viewer's timeline simply continues after the short gap.
                audio = start_audio(
                    &sender_for_audio,
                    want,
                    plan_audio(AudioPrefs { window_only: false, ..prefs }, None),
                    window_title.as_deref(),
                );
            }
        }
        let now = Instant::now();
        // Give a 60 Hz source a chance to produce a real frame before feeding the
        // idle tail, including a small allowance for display/capture jitter.
        let tail_deadline = next_due + period + Duration::from_millis(2);
        let timeout = if dirty { next_due.saturating_duration_since(now).as_millis() as u32 }
            else if tail_due { tail_deadline.saturating_duration_since(now).as_millis() as u32 }
            else { 250 };
        let ev = match &mut cap {
            Cap::Screen(c) => c.next(timeout)?,
            Cap::Window(w) | Cap::Monitor(w) => match w.next(timeout) {
                Ok(ev) => ev,
                Err(e) => {
                    // Capture failure (device lost, ...): treated like a closed window.
                    println!("захват окна: {e:#}");
                    Event::Closed
                }
            },
        };
        match ev {
            Event::Updated => {
                dirty = true;
                captured = Instant::now();
                stat_updates += 1;
            }
            Event::Reset => {
                dirty = true;
                if let Cap::Screen(c) = &cap {
                    canvas = (c.width, c.height);
                    force_key = true;
                }
            }
            Event::Closed => {
                let title = window_title.take().unwrap_or_default();
                let why = if cap_window_gone(&cap) {
                    format!("Окно «{}» закрыто", crate::source::ellipsize(&title, 40))
                } else {
                    format!("Захват окна «{}» не удался", crate::source::ellipsize(&title, 40))
                };
                let next_cap = fall_back_to_screen(&why, &monitor)?;
                sync_annotation_capture(&next_cap, &annot_capture_safe, &annot_paused, &annot_exclusion)?;
                if enc.as_ref().is_some_and(|e| e.pipelined) {
                    enc = None;
                    enc_cap = None;
                    tail_due = false;
                }
                cap = next_cap;
                audio_window = None; // back to the system sound without Discord
                audio_dirty = true;
                canvas = match &cap {
                    Cap::Screen(c) => (c.width, c.height),
                    Cap::Window(_) | Cap::Monitor(_) => canvas,
                };
                motion = crate::quality::MotionAuto::default();
                captured = Instant::now();
                dirty = true;
                force_key = true;
                pv.reset(); // the next frame is the full screen
            }
            Event::Timeout => {}
        }
        // The GUI asked to show something else while streaming.
        if let Some(req) = ui::take_source_request() {
            let req_window = match &req {
                crate::source::SourceReq::Window(h) => Some(*h),
                _ => None,
            };
            match open_requested(req, &monitor, matches!(cap, Cap::Screen(_) | Cap::Monitor(_))) {
                Ok(Some(n)) => {
                    // Hide the overlay and wait for the paint thread before an unsafe capture takes over.
                    if let Err(e) = sync_annotation_capture(&n.cap, &annot_capture_safe, &annot_paused, &annot_exclusion) {
                        // The requested backend is not safe to activate. Keep the old capture,
                        // restoring its overlay policy rather than ending the running stream.
                        annot_capture_safe.store(crate::captureexclude::allows(*annot_exclusion.lock().unwrap(), matches!(cap, Cap::Screen(_))), Ordering::SeqCst);
                        ui::source_status(&format!("Переключение отменено: {e:#}"), true);
                        continue;
                    }
                    // The old capture is released only now, after the new one works.
                    // Do not emit an old, queued image after switching the source.
                    if enc.as_ref().is_some_and(|e| e.pipelined) {
                        enc = None;
                        enc_cap = None;
                        tail_due = false;
                    }
                    cap = n.cap;
                    window_title = n.title;
                    audio_window = req_window.filter(|_| matches!(cap, Cap::Window(_)));
                    audio_dirty = true;
                    if let Some(m) = n.monitor {
                        monitor = m;
                    }
                    canvas = match &cap {
                        // A different-size monitor changes the stream size: new encoder, the viewer follows the new SPS.
                        Cap::Screen(c) => (c.width & !1, c.height & !1),
                        Cap::Monitor(_) => (monitor.width & !1, monitor.height & !1),
                        // A window is letterboxed into the canvas of the monitor, so the size stays.
                        Cap::Window(_) => (monitor.width & !1, monitor.height & !1),
                    };
                    motion = crate::quality::MotionAuto::default();
                    captured = Instant::now();
                    ui::source_status(&n.status, false);
                    ui::source_label(&n.label);
                    dirty = true;
                    force_key = true; // the picture changes completely: a fresh reference for the viewer
                    pv.reset();
                }
                Ok(None) => ui::source_status("Этот экран уже транслируется", false),
                Err(e) => ui::source_status(&format!("Не удалось переключить ({e:#}) — продолжаю транслировать прежнее"), true),
            }
        }
        // The viewer picked another resolution (or its window changed under "auto"): a new encoder at the new size.
        // The stream goes on; the viewer follows the new size from the keyframe.
        {
            let q = sh.viewer_quality.load(Ordering::Relaxed);
            let now_limit = motion.limit(o.max_height, (q >> 16) as u16, q as u16, o.fps);
            if now_limit != limit {
                limit = now_limit;
                let (tw, th) = crate::quality::fit(canvas.0, canvas.1, limit);
                net::conn_log(&format!("разрешение трансляции: {tw}x{th} (экран {}x{}, выбор зрителя {}, окно зрителя {})", canvas.0, canvas.1, crate::quality::label((q >> 16) as u16), q as u16));
                dirty = true;
            }
        }
        // Weak link (see ratectl::weak_link): a smaller picture, at most 30 frames a second, an even trickle.
        if crate::ratectl::weak_link(weak, rc.cur) != weak {
            weak = !weak;
            // The encoder's VBV and bitrate per frame must match the actual
            // cadence, even when the picture was already 720p.
            if o.fps > 30 {
                enc = None;
                enc_cap = None;
                pv.reset();
            }
            net::conn_log(if weak {
                "слабый канал: поток срезан до минимума, а пакеты всё равно теряются — перехожу на 720p, до 30 кадров/с и ровную отправку"
            } else {
                "канал восстановился: возвращаю обычное разрешение и частоту кадров"
            });
            dirty = true;
        }
        let target = crate::quality::fit(canvas.0, canvas.1, if weak { limit.min(720) } else { limit });
        if enc.as_ref().is_some_and(|e| (e.width, e.height) != target) {
            enc = None;
            enc_cap = None;
            dirty = true;
            force_key = true;
        }
        let rate_max = rate_cap(target.1, enc_cap);
        if (rate_max - rc.max()).abs() > 1e-6 {
            rc.set_max(rate_max);
            if let Some(e) = enc.as_mut() {
                e.set_bitrate((rc.cur * 1e6) as u64);
            }
            sh.send_rate.store(pacer_rate(rc.cur, o.max_send_mbps), Ordering::Relaxed);
            if o.auto_bitrate {
                ui::rate(rc.cur, rate_mode(&rc));
            }
        }
        // Keyframe requests are a last resort on the client now; still served at most every 500 ms.
        if sh.keyreq.swap(false, Ordering::Relaxed) {
            gate.request();
        }
        if gate.take(Instant::now()) {
            force_key = true;
            dirty = true;
        }
        // Every pass, after whatever the reports did to the rate above: the pacer follows the mode.
        sh.send_rate.store(
            if weak { crate::retx::pacer_rate_weak(rc.cur, o.max_send_mbps) } else { pacer_rate(rc.cur, o.max_send_mbps) },
            Ordering::Relaxed,
        );
        let now = Instant::now();
        let flush_tail = tail_due && !dirty && enc.as_ref().is_some_and(|e| e.pipelined);
        let deadline = if flush_tail { tail_deadline } else { next_due };
        if (!dirty && !flush_tail) || now < deadline {
            // Do not loop through capture, network and UI polling at full
            // speed when the remaining timeout rounds down to zero.
            if (dirty || flush_tail) && deadline.duration_since(now) < Duration::from_millis(1) {
                std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                continue;
            }
            // Idle moment: the right time for a preview of the last sent frame (never delays an encode).
            pv.maybe(enc.as_ref(), enc.as_ref().map_or(canvas, |e| (e.width, e.height)), sh.now_ms(), 0);
            continue;
        }
        // The paced sender is still working through earlier frames (a big keyframe, retransmissions): don't pile more
        // on. Skipping *before* encoding keeps the reference chain intact; the old way (encode, then drop the
        // finished frame when the queue was full) forced a new keyframe, which is the biggest burst there is.
        if enc.is_some() && !force_key && sh.backlog.load(Ordering::Relaxed) >= MAX_BACKLOG {
            sh.skipped_busy.fetch_add(1, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }
        if enc.is_none() {
            let (e, note) = Encoder::open_best(
                &EncoderConfig {
                    width: target.0,
                    height: target.1,
                    fps: if weak { o.fps.min(30) } else { o.fps },
                    bitrate: (rc.cur * 1e6) as u64,
                    preset: o.preset.clone(),
                },
                cores,
            )?;
            ui::encoder(&e.label, note.as_deref());
            enc_short = match e.backend {
                crate::video::Backend::Nvenc => "NVENC".to_string(),
                crate::video::Backend::Mf => "видеоядро (Media Foundation)".to_string(),
                crate::video::Backend::X264 => "x264 (процессор)".to_string(),
            };
            // Software encoding: its own frame rate and a bitrate the CPU can really produce.
            period = Duration::from_secs_f64(1.0 / e.fps as f64);
            enc_cap = e.max_mbps;
            if let Some(cap) = e.max_mbps {
                if cap < rc.max() {
                    rc.clamp_max(cap);
                    sh.send_rate.store(pacer_rate(rc.cur, o.max_send_mbps), Ordering::Relaxed);
                }
            }
            enc = Some(e);
            force_key = true;
            pv.reset();
        }
        let e = enc.as_mut().unwrap();
        let t0 = Instant::now();
        if !flush_tail {
            let enc_size = (e.width as usize, e.height as usize);
            let scaled = enc_size != (canvas.0 as usize, canvas.1 as usize);
            let (enc_buf, enc_stride) = e.input()?;
            let (buf, stride, pic) = (enc_buf, enc_stride, (enc_size.0 as u32, enc_size.1 as u32));
            match &mut cap {
                Cap::Screen(c) => {
                    if scaled {
                        c.compose_scaled(buf, stride, enc_size, &mut cursor_scratch, cores.min(8));
                    } else {
                        c.compose(buf, stride);
                    }
                    let size = (c.width, c.height);
                    input.set_region(crate::inputhost::Region::Screen { canvas: size, rect: (monitor.left, monitor.top, size.0 as i32, size.1 as i32) });
                }
                Cap::Window(w) | Cap::Monitor(w) => {
                    let (src, size) = (w.pixels(), (w.width, w.height));
                    input.set_region(if w.hwnd() == 0 {
                        crate::inputhost::Region::Screen { canvas, rect: (monitor.left, monitor.top, monitor.width as i32, monitor.height as i32) }
                    } else {
                        crate::inputhost::Region::Window { canvas, content: size, hwnd: w.hwnd() }
                    });
                    crate::source::draw_letterboxed(src, size, buf, stride, pic, &mut scratch, |s, sw, sh, d, dw, dh| {
                        // Threaded: smooth average when shrinking, bilinear when a small window is enlarged.
                        crate::scale::shrink_bgra(s, sw as usize, sh as usize, sw as usize * 4, d, dw as usize, dh as usize, dw as usize * 4, cores.min(8));
                        Ok(())
                    })
                    .map_err(|e| anyhow::anyhow!(e))?;
                }
            }
            if crate::avsync::enabled()
                && flash.rising(crate::avsync::luma(buf, stride, pic.0 as usize, pic.1 as usize))
            {
                crate::avsync::log("host_video", crate::avsync::now_us());
            }
        }
        let prep_time = t0.elapsed();
        stat_prep += prep_time;
        stat_prep_peak = stat_prep_peak.max(prep_time);
        let encode_started = Instant::now();
        let key_now = force_key;
        let mut queued = 0;
        let stamp = if sh.peer_clock.load(Ordering::Relaxed) && captured.elapsed() < Duration::from_millis(100) {
            sh.audio_tail.lock().unwrap().and_then(|a| a.stamp(captured))
        } else {
            None
        };
        e.encode_timed(key_now, stamp, |data, key, stamp| {
            sh.backlog.fetch_add(1, Ordering::Relaxed);
            if tx.try_send((crate::media_clock::pack(data, stamp), key, fid)).is_ok() {
                fid = fid.wrapping_add(1);
                queued += 1;
            } else {
                // Still full (it is deeper than MAX_BACKLOG, so this is rare): drop the frame, restart the chain.
                sh.backlog.fetch_sub(1, Ordering::Relaxed);
                sh.keyreq.store(true, Ordering::Relaxed);
            }
        })?;
        let encode_time = encode_started.elapsed();
        stat_encode += encode_time;
        stat_encode_peak = stat_encode_peak.max(encode_time);
        if key_now {
            gate.note_key(Instant::now());
        }
        tail_due = e.pipelined && !flush_tail;
        force_key = false;
        dirty = false;
        pv.note_frame();
        pv.maybe(enc.as_ref(), enc.as_ref().map_or(canvas, |e| (e.width, e.height)), sh.now_ms(), 400); // busy stream: no idle moments, so make one here
        // A flush is housekeeping, not a new capture. Do not block a 60 Hz source at 120 Hz.
        next_due = if flush_tail { now } else { frame_deadline(next_due, now, period) };
        // An idle drain is not another update from the desktop.
        if !flush_tail { stat_frames += queued; }
        stat_inputs += 1;
        stat_overruns += u32::from(prep_time + encode_time > period);

        if stat_t.elapsed() >= Duration::from_secs(5) {
            let secs = stat_t.elapsed().as_secs_f64();
            let viewer = (sh.viewer_quality.load(Ordering::Relaxed) >> 16) as u16;
            let cost = (stat_prep + stat_encode).as_secs_f64() * o.fps as f64 / stat_inputs.max(1) as f64;
            let active = !weak && stat_inputs >= 60 && o.fps >= 120 && o.max_height == 0 && viewer == 0
                && enc.as_ref().is_some_and(|e| e.fps >= 120) && canvas.1 > 720;
            let overruns = stat_overruns as f64 / stat_inputs.max(1) as f64;
            motion.observe(cost, overruns, active && stat_updates >= 60);
            stat_overruns = 0;
            let bytes = sh.sent_bytes.load(Ordering::Relaxed);
            let resent = sh.resent.load(Ordering::Relaxed);
            let glitches = crate::audio::CAPTURE_GLITCHES.load(Ordering::Relaxed);
            let skipped = sh.skipped_busy.load(Ordering::Relaxed);
            let line = format!(
                "{enc_short} · {:.0} кадров/с (экран обновился {:.0}/с, отложено из-за сети {}) · {:.1} Мбит/с (качество {:.0}) · потери {:.1}% · дослано {} · подготовка {:.1}/{:.1} мс, кодирование {:.1}/{:.1} мс (ср/макс) · звук {}{}",
                stat_frames as f64 / secs,
                stat_updates as f64 / secs,
                skipped - stat_skipped0,
                (bytes - stat_bytes0) as f64 * 8.0 / secs / 1e6,
                rc.cur,
                loss * 100.0,
                resent - stat_resent0,
                if stat_inputs > 0 { stat_prep.as_secs_f64() * 1000.0 / stat_inputs as f64 } else { 0.0 },
                stat_prep_peak.as_secs_f64() * 1000.0,
                if stat_inputs > 0 { stat_encode.as_secs_f64() * 1000.0 / stat_inputs as f64 } else { 0.0 },
                stat_encode_peak.as_secs_f64() * 1000.0,
                if sh.peer_opus.load(Ordering::Relaxed) { "Opus" } else { "обычный" },
                if glitches > 0 { format!(" · пропуски в захвате звука: {glitches}") } else { String::new() },
            );
            ui::stat(&line);
            if ui::ipc() {
                if let Some(e) = enc.as_ref() {
                    println!("@STREAMINFO {}p · {:.0} FPS",e.out_h,stat_frames as f64 / secs);
                }
            }
            // Into the log too: every half a minute, and every time while packets are being lost. Without it a
            // stream that went wrong on someone else's computer could not be told apart afterwards.
            stat_n += 1;
            if stat_n % 6 == 1 || loss > 0.02 || overruns >= 0.25 {
                let size = enc.as_ref().map_or(canvas, |e| (e.out_w, e.out_h));
                net::conn_log(&format!("трансляция {}x{}: {line} · потолок {:.0} Мбит/с · вне бюджета {:.0}%", size.0, size.1, rc.max(), overruns*100.));
            }
            stat_resent0 = resent;
            stat_updates = 0;
            stat_skipped0 = skipped;
            stat_t = Instant::now();
            stat_frames = 0;
            stat_inputs = 0;
            stat_prep = Duration::ZERO;
            stat_encode = Duration::ZERO;
            stat_prep_peak = Duration::ZERO;
            stat_encode_peak = Duration::ZERO;
            stat_bytes0 = bytes;
        }
    }
    drop(audio);
    drop(pv);
    let _ = pv_thread.join();
    drop(tx);
    let _ = sender.join();
    let mut bye = Vec::new();
    net::write_header(&mut bye, net::PT_BYE, token);
    for _ in 0..3 {
        net::send_media(&sock, &bye, peer);
    }
    Ok(())
}

/// True when the window capture ended because the window is gone (not because the capture itself broke).
fn cap_window_gone(cap: &Cap) -> bool {
    match cap {
        Cap::Window(w) => !w.alive(),
        Cap::Screen(_) | Cap::Monitor(_) => false,
    }
}
