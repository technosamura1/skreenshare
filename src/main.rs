// GUI app: no console window when started by double-click. CLI use attaches to the parent console.
#![windows_subsystem = "windows"]

mod keepawake;
mod captureexclude;
mod annot;
mod annotview;
mod audio;
mod audiolab;
mod audiopkt;
mod audiosel;
mod bar;
mod cues;
mod avsync;
mod media_clock;
mod bundle;
mod driverinst;
mod capture;
mod client;
mod gpuconv;
mod gpulogic;
mod hdr;
mod hdrcheck;
mod hdrmath;
mod guilogic;
mod glass;
mod gui;
mod profileui;
mod icon;
mod inputview;
mod overlay;
mod xinput;
mod host;
mod inputhost;
mod inputlogic;
mod inputproto;
mod loopback;
mod easy;
mod friends;
mod encsel;
mod net;
mod netq;
mod opus;
mod opusaudio;
mod playout;
mod plc;
mod crypto;
mod ntfy;
mod preview;
mod quality;
mod ratectl;
mod reassembly;
mod scale;
mod retx;
mod selftest;
mod source;
mod stickers;
mod taskbar;
mod tray;
mod thumbs;
mod ui;
mod video;
mod viewperf;
mod volume;
mod wincap;

use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use ui::Exchange;

const HELP: &str = "\
screenshare — показ экрана напрямую, без серверов.

Без параметров — окно программы. Параметры (для продвинутых):
  screenshare host   [--monitor N] [--window HWND] [--bitrate МБИТ] [--fps N] [--preset p1..p7]
                     [--max-send МБИТ] [--no-audio] [--audio-all] [--keep-voice] [--auto-bitrate] [--exchange-dir ПАПКА]
                     [--control] [--no-control-pad] [--no-control-kbm]
                     [--max-height 720|1080|1440|65535]
                     --max-height — потолок разрешения трансляции (65535 — как на экране); без него «Авто»: по окну зрителя,
                     до 1440p. При 120 к/с и выше «Авто» на обоих ПК даёт до 1080p и снижает до 720p при перегрузке.
                     --bitrate по умолчанию 30 (окно программы даёт «Авто», 30 «Стандарт» и 60 «Высокое качество»), --max-send 100.
                     --auto-bitrate — «Авто»: старт с 20 Мбит/с и подъём до --bitrate (по умолчанию 60), пока нет потерь.
                     Звук окна: при показе окна берётся звук только его процесса; --audio-all — всегда весь звук,
                     --keep-voice — не вырезать Discord. В stdin во время показа: «AUDIO window=0|1 voice=0|1».
                     Удалённое управление: --control разрешает зрителю геймпад и мышь с клавиатурой (по умолчанию выключено),
                     --no-control-pad / --no-control-kbm исключают одно из двух; строка «CONTROL on=0|1 pad=0|1 kbm=0|1» в stdin меняет
                     разрешения на лету. Аварийное отключение — Ctrl+Alt+Shift+F12 на компьютере показывающего.
                     Во время показа окно программы может сменить источник: строка «SOURCE monitor N» / «SOURCE window HWND» в stdin.
  screenshare client [--no-audio] [--no-control] [--cpu-decode] [--cpu-convert] [--windowed] [--exchange-dir ПАПКА]
                     [--game] [--frames N --screenshot ФАЙЛ.bmp]
  --game — режим «Игра»: короткая синхронизация, без ожидания при управлении (F3 переключает во время просмотра)
                     --cpu-convert (или переменная SS_CPU_CONVERT=1) — цвет и масштаб на процессоре, не на видеокарте
  screenshare gputest        проверка видеокарты для цвета и масштаба у зрителя (без сети)
  screenshare monitors
  screenshare windows        список окон (номер HWND для --window); --window показывает только это окно
  screenshare audiotest      проверка, что звук Discord не попадает в трансляцию
  screenshare selftest [--monitor N] [--bitrate МБИТ] [--preset pN] [--cpu-decode] [--out ФАЙЛ.bmp]
";

struct Args(Vec<String>);

impl Args {
    fn flag(&mut self, name: &str) -> bool {
        if let Some(i) = self.0.iter().position(|a| a == name) {
            self.0.remove(i);
            true
        } else {
            false
        }
    }
    fn value(&mut self, name: &str) -> Result<Option<String>> {
        let Some(i) = self.0.iter().position(|a| a == name) else { return Ok(None) };
        if i + 1 >= self.0.len() {
            bail!("после {name} нужно значение");
        }
        let v = self.0.remove(i + 1);
        self.0.remove(i);
        Ok(Some(v))
    }
    fn num<T: std::str::FromStr>(&mut self, name: &str, default: T) -> Result<T> {
        match self.value(name)? {
            Some(v) => v.parse().ok().with_context(|| format!("{name}: не число: {v}")),
            None => Ok(default),
        }
    }
    fn finish(&self) -> Result<()> {
        if let Some(a) = self.0.first() {
            bail!("непонятный параметр: {a}\n\n{HELP}");
        }
        Ok(())
    }
}

fn setup_console() {
    unsafe {
        // Real pixel sizes in the monitor list instead of DPI-scaled ones.
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
        let _ = windows::Win32::System::Console::SetConsoleOutputCP(65001);
        let _ = windows::Win32::System::Console::SetConsoleCP(65001);
        // 1 ms timer resolution for frame pacing and the packet pacer.
        windows::Win32::Media::timeBeginPeriod(1);
    }
}

fn exchange(a: &mut Args) -> Result<Exchange> {
    let room = a.value("--room")?;
    Ok(match a.value("--exchange-dir")? {
        Some(d) => Exchange::Dir(PathBuf::from(d)),
        None if room.is_some() => {
            let r = easy::Room::from_code(room.as_deref().unwrap_or(""))
                .context("короткий код неправильный — это 8 символов вроде K7QM-X2PD")?;
            Exchange::Relay(std::sync::Arc::new(r))
        }
        None if ui::ipc() => Exchange::Ipc,
        None => Exchange::Console,
    })
}

fn host_opts(a: &mut Args) -> Result<host::HostOpts> {
    // Авто: --auto-bitrate; --bitrate is then the ceiling of the ramp (60 unless given).
    let auto_bitrate = a.flag("--auto-bitrate");
    let bitrate_mbps = a.num("--bitrate", if auto_bitrate { 60 } else { 30 })?;
    let max_send_mbps = a.num("--max-send", 100)?;
    if bitrate_mbps == 0 || max_send_mbps == 0 {
        anyhow::bail!("--bitrate и --max-send должны быть больше нуля");
    }
    let fps = a.num("--fps", 60)?;
    if !(1..=1000).contains(&fps) {
        anyhow::bail!("--fps: укажите число от 1 до 1000");
    }
    Ok(host::HostOpts {
        window: a.value("--window")?.map(|v| v.parse::<isize>()).transpose().context("--window")?,
        monitor: a.value("--monitor")?.map(|v| v.parse::<usize>()).transpose().context("--monitor")?,
        auto_bitrate,
        bitrate_mbps,
        fps,
        max_height: quality::sanitize(a.num::<u32>("--max-height", 0)?),
        preset: a.value("--preset")?.unwrap_or_else(|| if fps >= 120 { "p2" } else { "p4" }.into()),
        max_send_mbps,
        audio: !a.flag("--no-audio"),
        audio_prefs: audiosel::AudioPrefs { window_only: !a.flag("--audio-all"), exclude_voice: !a.flag("--keep-voice") },
        exchange: exchange(a)?,
        control: {
            let on = a.flag("--control");
            let (no_pad, no_kbm) = (a.flag("--no-control-pad"), a.flag("--no-control-kbm"));
            inputlogic::Perms { allowed: on, pad: !no_pad, kbm: !no_kbm }
        },
    })
}

#[test]
fn high_refresh_options_and_invalid_clock_rates() {
    let opts = |args: &[&str]| host_opts(&mut Args(args.iter().map(|s| s.to_string()).collect()));
    let fast = opts(&["--fps", "120"]).unwrap();
    assert_eq!((fast.fps, fast.preset.as_str()), (120, "p2"));
    assert_eq!(opts(&["--fps", "120", "--preset", "p4"]).unwrap().preset, "p4");
    assert_eq!(opts(&[]).unwrap().fps, 60);
    for name in ["--fps", "--max-send", "--bitrate"] {
        assert!(opts(&[name, "0"]).is_err());
    }
}

fn client_opts(a: &mut Args) -> Result<client::ClientOpts> {
    Ok(client::ClientOpts {
        control: !a.flag("--no-control"),
        audio: !a.flag("--no-audio"),
        hw_decode: !a.flag("--cpu-decode"),
        cpu_convert: a.flag("--cpu-convert"),
        windowed: a.flag("--windowed"),
        game: a.flag("--game"),
        on_top: a.flag("--on-top"),
        screenshot: a.value("--screenshot")?.map(PathBuf::from),
        frames: a.value("--frames")?.map(|v| v.parse()).transpose().context("--frames")?,
        media_pair: match a.value("--media-key")? {
            Some(s) => Some(crate::crypto::parse_key(&s).context("--media-key: нужен 64-значный hex")?),
            None => None,
        },
        exchange: exchange(a)?,
    })
}

fn run(mut a: Args) -> Result<()> {
    let cmd = a.0.remove(0);
    match cmd.as_str() {
        "host" => {
            let o = host_opts(&mut a)?;
            a.finish()?;
            host::run(o)?;
        }
        "client" => {
            let o = client_opts(&mut a)?;
            a.finish()?;
            client::run(o)?;
        }
        "monitors" => {
            a.finish()?;
            for (i, m) in capture::list_monitors()?.iter().enumerate() {
                println!("{i}: {}x{} {}{}", m.width, m.height, m.adapter, if m.primary { " (основной)" } else { "" });
            }
        }
        "windows" => {
            a.finish()?;
            for w in wincap::list_windows() {
                println!("{}: {}{}", w.hwnd, source::ellipsize(&w.title, 80), if w.minimized { " (свёрнуто)" } else { "" });
            }
        }
        "selftest" => {
            let mon = a.value("--monitor")?.map(|v| v.parse::<usize>()).transpose().context("--monitor")?;
            let bitrate = a.num::<u64>("--bitrate", 20)? * 1_000_000;
            let preset = a.value("--preset")?.unwrap_or_else(|| "p4".into());
            let hw = !a.flag("--cpu-decode");
            let out = PathBuf::from(a.value("--out")?.unwrap_or_else(|| "selftest.bmp".into()));
            a.finish()?;
            selftest::color_test(bitrate, &preset, hw)?;
            selftest::bitrate_switch_test(&preset)?;
            let m = host::pick_monitor(mon, false)?;
            selftest::capture_test(m, bitrate, &preset, hw, &out)?;
        }
        "convbench" => {
            let w = a.num::<i32>("--video-w", 1920)?;
            let h = a.num::<i32>("--video-h", 1080)?;
            let dw = a.num::<u32>("--window-w", 2560)?;
            let dh = a.num::<u32>("--window-h", 1440)?;
            a.finish()?;
            video::convert_bench(w, h, dw, dh)?;
        }
        "gputest" => {
            let w = a.num::<i32>("--video-w", 1920)?;
            let h = a.num::<i32>("--video-h", 1080)?;
            let dw = a.num::<u32>("--window-w", 1600)?;
            let dh = a.num::<u32>("--window-h", 900)?;
            a.finish()?;
            gpuconv::selftest(w, h, dw, dh)?;
        }
        "hdrtest" => {
            a.finish()?;
            hdr::selftest()?;
        }
        "overlaytest" => {
            let out = PathBuf::from(a.value("--out")?.unwrap_or_else(|| "overlay.bmp".into()));
            let (panel, on) = (a.flag("--panel"), a.flag("--on"));
            a.finish()?;
            client::overlay_preview(&out, panel, on)?;
        }
        // Hidden: download the official ViGEmBus setup (sha256-pinned) and run it the way the GUI button does.
        "drvinstall" => {
            a.finish()?;
            let end = driverinst::install(inputhost::vigem_installed)?;
            println!("{}", guilogic::driver_end_text(end));
        }
        "opustest" => {
            a.finish()?;
            opus::selftest()?;
        }
        "avbeacon" => {
            let secs = a.num::<u64>("--seconds", 20)?;
            a.finish()?;
            avsync::run_beacon(secs)?;
        }
        "annottest" => {
            // The laser pointer and reactions overlay on a monitor (to look at; nothing is sent).
            let mon = a.num::<usize>("--monitor", 0)?;
            a.finish()?;
            let m = host::pick_monitor(Some(mon), false)?;
            annotview::demo(inputhost::Region::Screen { canvas: (m.width, m.height), rect: (m.left, m.top, m.width as i32, m.height as i32) });
        }
        "badgetest" => {
            let secs = a.num::<u64>("--seconds", 8)?;
            a.finish()?;
            taskbar::demo(secs)?;
        }
        "hdrcheck" => {
            // Known colour stripes on the monitor, measured through the stream's capture path.
            let mon = a.num::<usize>("--monitor", 0)?;
            a.finish()?;
            let m = host::pick_monitor(Some(mon), false)?;
            let rows = hdrcheck::run(m)?;
            let mut worst = 0;
            for r in &rows {
                let err = (0..3).map(|k| (r.want[k] as i32 - r.got[k] as i32).abs()).max().unwrap();
                worst = worst.max(err);
                println!("  {:<10} было {:>3?} → в трансляции {:>3?}  ошибка {err}", r.name, r.want, r.got);
            }
            println!("Максимальная ошибка: {worst} из 255 {}", if worst <= 6 { "— OK" } else { "— ПЛОХО" });
        }
        "abstest" => {
            // Remote control by position: does the cursor land exactly where computed? (moves the cursor)
            let window = a.value("--window")?.map(|v| v.parse::<isize>()).transpose().context("--window")?;
            let mon = a.num::<usize>("--monitor", 0)?;
            a.finish()?;
            let m = host::pick_monitor(Some(mon), false)?;
            let canvas = (m.width, m.height);
            let mut regions = vec![("монитор", inputhost::Region::Screen { canvas, rect: (m.left, m.top, m.width as i32, m.height as i32) })];
            if let Some(h) = window {
                let w = wincap::WindowCapturer::new(h)?;
                regions.push(("окно", inputhost::Region::Window { canvas, content: (w.width, w.height), hwnd: h }));
            }
            let mut worst = 0;
            for (name, r) in regions {
                println!("{name}: {r:?}");
                for (spot, want, got) in inputhost::place_cursor_selftest(r) {
                    let err = (want.0 - got.0).abs().max((want.1 - got.1).abs());
                    worst = worst.max(err);
                    println!("  точка {spot:?}: ждали {want:?}, курсор {got:?}, ошибка {err} пикс.");
                }
            }
            println!("{}", if worst <= 1 { "OK: курсор встаёт точно" } else { "ОШИБКА: курсор встаёт не туда" });
        }
        "audiolab" => {
            // Test tooling: tone / record --pid / analyze FILE.wav (see audiolab.rs).
            let mode = if a.0.is_empty() { String::new() } else { a.0.remove(0) };
            let freq = a.num::<f64>("--freq", 440.0)?;
            match mode.as_str() {
                "tone" => {
                    let secs = a.num::<u64>("--seconds", 30)?;
                    let amp = a.num::<f32>("--amp", 0.05)?;
                    a.finish()?;
                    audiolab::tone(secs, freq, amp)?;
                }
                "record" => {
                    let pid = a.num::<u32>("--pid", 0)?;
                    let secs = a.num::<u64>("--seconds", 20)?;
                    let out = PathBuf::from(a.value("--out")?.unwrap_or_else(|| "audiolab.wav".into()));
                    a.finish()?;
                    audiolab::record(pid, secs, &out)?;
                }
                "analyze" => {
                    let skip = a.num::<f64>("--skip", 2.0)?;
                    let file = if a.0.is_empty() { bail!("нужен файл .wav") } else { a.0.remove(0) };
                    a.finish()?;
                    let r = audiolab::analyze(std::path::Path::new(&file), freq, skip)?;
                    audiolab::print_report(&file, &r);
                }
                _ => bail!("audiolab tone | record --pid N | analyze ФАЙЛ.wav"),
            }
        }
        "audiotest" => {
            a.finish()?;
            match loopback::find_voice_app() {
                Some((pid, name)) => println!("Голосовой чат: {name} (PID {pid}) — будет исключён из звука"),
                None => println!("Голосовой чат не запущен"),
            }
            println!("Проверяю исключение программы из захвата (тихий тон 440 Гц ~3 секунды)...");
            let (excluded, included) = loopback::self_check()?;
            println!("тон, когда программа исключена: {excluded:.5}");
            println!("тон, когда программа включена:  {included:.5}");
            if included > 0.002 && excluded < included / 20.0 {
                println!("OK: исключённая программа в трансляцию не попадает");
            } else {
                bail!("исключение не сработало");
            }
        }
        "-h" | "--help" | "help" => print!("{HELP}"),
        other => bail!("непонятная команда: {other}\n\n{HELP}"),
    }
    Ok(())
}

fn main() {
    if let Err(e) = bundle::secure_search() {
        eprintln!("Безопасная загрузка библиотек недоступна: {e:#}");
        std::process::exit(1);
    }
    let mut a = Args(std::env::args().skip(1).collect());
    if a.0.is_empty() {
        unsafe {
            let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
                windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            );
        }
        // Unpack FFmpeg now, so the stream processes we start later find it ready.
        std::thread::spawn(|| {
            let _ = bundle::ensure_ffmpeg();
        });
        if let Err(e) = gui::run() {
            eprintln!("{e}");
        }
        return;
    }
    if a.flag("--ipc") {
        ui::set_ipc();
    } else {
        unsafe {
            let _ = windows::Win32::System::Console::AttachConsole(windows::Win32::System::Console::ATTACH_PARENT_PROCESS);
        }
    }
    setup_console();
    if let Err(e) = bundle::ensure_ffmpeg() {
        let msg = format!("не удалось подготовить FFmpeg: {e:#}");
        if ui::ipc() {
            println!("@ERROR {msg}");
        } else {
            println!("Ошибка: {msg}");
        }
        std::process::exit(1);
    }
    if let Err(e) = ffmpeg_next::init() {
        eprintln!("FFmpeg не загрузился: {e}");
    }
    video::set_log_quiet();
    if let Err(e) = run(a) {
        if ui::ipc() {
            println!("@ERROR {}", format!("{e:#}").replace('\n', " "));
        } else {
            println!("Ошибка: {e:#}");
        }
        std::process::exit(1);
    }
}
