//! The HTTP side of friends and "Простое подключение (beta)": post/poll topics on public ntfy servers, no account.
//! Several servers at once (v0.16.0): a message is posted to every server that answers and read back from all of
//! them, so one server being blocked by a provider (ntfy-me.com was, by name) does not cut friends off, as long as
//! both sides reach at least one of the others. Everything on the servers is sealed (ChaCha20-Poly1305), so a
//! server only sees random topic names and opaque blobs. SCREENSHARE_RELAY=<url> uses that one server only
//! (e.g. a self-hosted ntfy).
//! Uses curl.exe, which ships with Windows 10 (1803+) / 11, so no HTTP/TLS stack has to be linked in.
//! NOT covered by the Linux simulation tests (needs the real network and Windows).
use anyhow::{bail, Context, Result};
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The public servers, in a fixed order (the read position of every topic is kept per server in this order).
/// ntfy-me.com stays first so that older versions, which use only it, still meet newer ones where it is reachable.
const DEFAULT_RELAYS: [&str; 4] = ["https://ntfy-me.com", "https://ntfy.sh", "https://ntfy.envs.net", "https://ntfy.hostux.net"];

/// What we know about one server in this process: rate-limit cooldown (HTTP 429) and "did not answer" backoff.
#[derive(Clone, Default)]
struct Health {
    cool_until: Option<Instant>,
    strikes: u32,
    down_until: Option<Instant>,
    fails: u32,
}

static HEALTH: Mutex<Vec<(String, Health)>> = Mutex::new(Vec::new());

fn health(base: &str) -> Health {
    HEALTH.lock().unwrap().iter().find(|(b, _)| b == base).map(|(_, h)| h.clone()).unwrap_or_default()
}

fn update_health(base: &str, f: impl FnOnce(&mut Health)) {
    let mut g = HEALTH.lock().unwrap();
    if let Some((_, h)) = g.iter_mut().find(|(b, _)| b == base) {
        f(h);
    } else {
        let mut h = Health::default();
        f(&mut h);
        g.push((base.to_string(), h));
    }
}

/// Seconds until the next request is allowed: non-zero only when every server is in a rate-limit pause.
pub fn retry_after_seconds() -> u64 {
    let now = Instant::now();
    relays().iter().map(|b| cooldown_seconds(health(b).cool_until, now)).min().unwrap_or(0)
}

fn cooldown_seconds(until: Option<Instant>, now: Instant) -> u64 {
    until.filter(|t| *t > now).map(|t| (t - now).as_secs().saturating_add(1)).unwrap_or(0)
}

/// How long a server that did not answer is left alone: 1, 2, 4, 8, then 15 minutes.
fn down_for(fails: u32) -> Duration {
    Duration::from_secs((60u64 << fails.saturating_sub(1).min(4)).min(900))
}

fn rate_error(seconds: u64) -> anyhow::Error {
    anyhow::anyhow!("Сервер подключения ограничил частоту запросов (429). Повторите через {seconds} с. Доставка не подтверждена.")
}

fn http_response(output: &str) -> Result<(u16, &str)> {
    let (body, code) = output.rsplit_once("\nSS_HTTP:").context("сервер не вернул HTTP-статус")?;
    Ok((code.trim().parse().context("неверный HTTP-статус")?, body))
}

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn relays() -> Vec<String> {
    match std::env::var("SCREENSHARE_RELAY").ok().filter(|s| s.starts_with("https://") || s.starts_with("http://")) {
        Some(one) => vec![one.trim_end_matches('/').to_string()],
        None => DEFAULT_RELAYS.iter().map(|s| s.to_string()).collect(),
    }
}

/// The servers worth asking now: not in a rate-limit pause, and not recently silent. When every one of them was
/// silent lately, all of them are tried again (a blocked network may have come back).
fn usable(now: Instant) -> Vec<String> {
    let not_cooling: Vec<String> = relays().into_iter().filter(|b| cooldown_seconds(health(b).cool_until, now) == 0).collect();
    let up: Vec<String> = not_cooling.iter().filter(|b| health(b).down_until.is_none_or(|t| t <= now)).cloned().collect();
    if up.is_empty() { not_cooling } else { up }
}

/// Message IDs are local to a server and the read positions are kept per server: a different set of servers
/// gets its own folder.
pub fn cursor_dir() -> std::path::PathBuf {
    use sha2::Digest;
    let hash = sha2::Sha256::digest(relays().join(" ").as_bytes());
    let key: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    crate::friends::profile_dir().join("relay-state").join(key)
}

fn curl() -> String {
    let sys = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let p = format!(r"{sys}\System32\curl.exe");
    if std::path::Path::new(&p).exists() {
        p
    } else {
        "curl".into()
    }
}

/// One request to one server (`base` keys its health). Windows curl (Schannel) sometimes dies with
/// "curl: (35) Recv failure: Connection was reset": HTTP/2, a dead IPv6 route, a revocation check that never
/// answers — or a provider cutting the connection by the server's name. HTTP/1.1 + IPv4 + no revocation check
/// still verifies the certificate. A quick reset is retried once; a server that stays silent is left alone for a
/// while (`down_for`).
fn run_on(base: &str, args: &[&str]) -> Result<String> {
    let t0 = Instant::now();
    let remaining = cooldown_seconds(health(base).cool_until, t0);
    if remaining > 0 {
        return Err(rate_error(remaining));
    }
    let mut last = String::new();
    for attempt in 0..2 {
        let out = Command::new(curl())
            .args(["-sS", "-w", "\nSS_HTTP:%{http_code}", "--http1.1", "--ipv4", "--ssl-no-revoke", "--connect-timeout", "6", "-m", "12"])
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .context("не удалось запустить curl.exe")?;
        if out.status.success() {
            let output = String::from_utf8_lossy(&out.stdout);
            let (status, body) = http_response(&output)?;
            if status == 429 {
                let mut delay = 0;
                update_health(base, |h| {
                    h.strikes = h.strikes.saturating_add(1).min(5);
                    delay = (60u64 << (h.strikes - 1)).min(900);
                    h.cool_until = Some(Instant::now() + Duration::from_secs(delay));
                });
                return Err(rate_error(delay));
            }
            if !(200..300).contains(&status) {
                bail!("сервер подключения недоступен: {} HTTP {status}", host(base));
            }
            // A parallel successful request must not cancel an active cooldown.
            update_health(base, |h| {
                if h.cool_until.is_none_or(|t| t <= Instant::now()) {
                    h.cool_until = None;
                    h.strikes = 0;
                }
                h.down_until = None;
                h.fails = 0;
            });
            return Ok(body.to_owned());
        }
        last = String::from_utf8_lossy(&out.stderr).trim().to_string();
        // One more try only after a quick failure: a server that is cut off by name hangs until the timeout.
        if attempt == 1 || !transient(&last) || t0.elapsed() > Duration::from_secs(8) {
            break;
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    update_health(base, |h| {
        h.fails = h.fails.saturating_add(1);
        h.down_until = Some(Instant::now() + down_for(h.fails));
    });
    bail!("сервер подключения недоступен: {}: {last}", host(base));
}

fn host(base: &str) -> &str {
    base.split_once("://").map_or(base, |(_, h)| h)
}

fn transient(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    e.contains("(35)")
        || e.contains("(56)")
        || e.contains("(28)")
        || e.contains("(7)")
        || e.contains("connection was reset")
        || e.contains("schannel")
        || e.contains("timed out")
}

/// The same request on several servers at once; results in the order of `bases`.
fn on_all(bases: &[String], make: impl Fn(&str) -> Vec<String> + Sync) -> Vec<Result<String>> {
    std::thread::scope(|sc| {
        let jobs: Vec<_> = bases
            .iter()
            .map(|b| {
                let make = &make;
                sc.spawn(move || {
                    let args = make(b);
                    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                    run_on(b, &refs)
                })
            })
            .collect();
        jobs.into_iter().map(|j| j.join().unwrap_or_else(|_| Err(anyhow::anyhow!("сбой потока запроса")))).collect()
    })
}

/// Joins the errors of servers that all failed into one message (the GUI maps the prefix to a friendly text).
fn all_failed(errs: Vec<anyhow::Error>) -> anyhow::Error {
    if !errs.is_empty() && errs.iter().all(|e| e.to_string().contains("(429)")) {
        return errs.into_iter().next().unwrap();
    }
    let parts: Vec<String> =
        errs.iter().map(|e| e.to_string().trim_start_matches("сервер подключения недоступен: ").to_string()).collect();
    anyhow::anyhow!("сервер подключения недоступен: {}", parts.join("; "))
}

/// `since` for one server: `all`, or a message id. Nothing else, so it cannot rewrite the URL.
fn since_token(s: &str) -> String {
    let t: String = s.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_').take(40).collect();
    if t.is_empty() { "all".into() } else { t }
}

/// The read position of a topic on every server, one part per server in `relays()` order, joined with `-`.
/// Anything that does not have exactly that many parts (an older single-server cursor) reads from the start.
fn split_cursor(since: &str, n: usize) -> Vec<String> {
    let parts: Vec<&str> = since.split('-').collect();
    if parts.len() == n { parts.into_iter().map(since_token).collect() } else { vec!["all".to_string(); n] }
}

/// Publishes one sealed message (base64url text) to the topic on every server that answers.
/// Delivered when at least one of them took it.
pub fn post(topic: &str, message: &str) -> Result<()> {
    let bases = usable(Instant::now());
    if bases.is_empty() {
        return Err(rate_error(retry_after_seconds().max(1)));
    }
    let results = on_all(&bases, |b| vec!["--data-raw".to_string(), message.to_string(), format!("{b}/{topic}")]);
    let mut errs = Vec::new();
    let mut ok = false;
    for r in results {
        match r {
            Ok(_) => ok = true,
            Err(e) => errs.push(e),
        }
    }
    if ok { Ok(()) } else { Err(all_failed(errs)) }
}

/// All sealed messages currently cached on the topic (oldest first), from every server, each one once.
pub fn poll(topic: &str) -> Result<Vec<String>> {
    let body = poll_since(topic, "")?;
    Ok(crate::easy::parse_ntfy_lines(&body))
}

/// ntfy ndjson for `topic` from every usable server, each from its own read position in `since` (see
/// `split_cursor`; empty = from the start). A message that came through several servers is kept once. The last
/// line is `{"event":"ss_cursor","id":"<the new read positions>"}`: `cursor_after` reads it back.
/// Friends parse the rest with `friends::parse_relay`.
pub fn poll_since(topic: &str, since: &str) -> Result<String> {
    let all = relays();
    let mut cur = split_cursor(since, all.len());
    let bases = usable(Instant::now());
    if bases.is_empty() {
        return Err(rate_error(retry_after_seconds().max(1)));
    }
    let results = on_all(&bases, |b| {
        let i = all.iter().position(|x| x == b).unwrap_or(0);
        vec![format!("{b}/{topic}/json?poll=1&since={}", cur[i])]
    });
    let mut ok = false;
    let mut errs = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut out = String::new();
    for (b, r) in bases.iter().zip(results) {
        let i = all.iter().position(|x| x == b).unwrap_or(0);
        let body = match r {
            Ok(body) => body,
            Err(e) => {
                errs.push(e);
                continue;
            }
        };
        ok = true;
        for line in body.lines() {
            if let Some(id) = json_field(line, "id") {
                let id = since_token(id);
                if id != "all" {
                    cur[i] = id;
                }
            }
            if !line.contains("\"event\":\"message\"") {
                continue;
            }
            if json_field(line, "message").is_none_or(|m| seen.insert(m.to_string())) {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    if !ok {
        return Err(all_failed(errs));
    }
    out.push_str(&format!("{{\"event\":\"ss_cursor\",\"id\":\"{}\"}}\n", cur.join("-")));
    Ok(out)
}

/// The read positions after a `poll_since` body (what the next poll of the same topic should pass as `since`).
pub fn cursor_after(body: &str) -> Option<String> {
    body.lines().rev().find(|l| l.contains("\"event\":\"ss_cursor\"")).and_then(|l| json_field(l, "id")).map(str::to_string)
}

/// A plain string field of one ndjson line (ntfy ids and sealed messages have no escapes in them).
fn json_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("\"{key}\":\"");
    let i = line.find(&pat)? + pat.len();
    let rest = &line[i..];
    Some(&rest[..rest.find('"')?])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cooldown_expires() {
        let now = Instant::now();
        assert_eq!(cooldown_seconds(None, now), 0);
        assert_eq!(cooldown_seconds(Some(now), now), 0);
        assert_eq!(cooldown_seconds(Some(now - Duration::from_secs(1)), now), 0);
        assert!(cooldown_seconds(Some(now + Duration::from_secs(60)), now) >= 60);
    }
    #[test]
    fn rate_limit_stops_subsequent_network_calls_to_that_server() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let url = format!("{base}/test");
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut buf = [0; 4096]; let _ = socket.read(&mut buf).unwrap();
            socket.write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        });
        let err = run_on(&base, &[&url]).unwrap_err().to_string();
        server.join().unwrap();
        assert!(err.contains("429"));
        assert!(cooldown_seconds(health(&base).cool_until, Instant::now()) > 0);
        // The listener is gone: a request that reached the network would fail differently.
        assert!(run_on(&base, &[&url]).unwrap_err().to_string().contains("429"));
    }
    #[test]
    fn a_silent_server_is_left_alone_for_a_while() {
        let base = "http://127.0.0.1:1";
        let err = run_on(base, &["http://127.0.0.1:1/x"]).unwrap_err().to_string();
        assert!(err.starts_with("сервер подключения недоступен: 127.0.0.1:1"), "{err}");
        assert!(health(base).down_until.is_some_and(|t| t > Instant::now() + Duration::from_secs(50)));
        assert_eq!(down_for(1), Duration::from_secs(60));
        assert_eq!(down_for(3), Duration::from_secs(240));
        assert_eq!(down_for(9), Duration::from_secs(900));
    }
    #[test]
    fn http_status_is_separate_from_body() {
        assert_eq!(http_response("{\"error\":\"limited\"}\nSS_HTTP:429").unwrap(), (429, "{\"error\":\"limited\"}"));
        assert_eq!(http_response("line1\nline2\nSS_HTTP:200").unwrap(), (200, "line1\nline2"));
        assert!(http_response("missing status").is_err());
    }
    #[test]
    fn read_positions_are_kept_per_server() {
        assert_eq!(split_cursor("", 3), vec!["all", "all", "all"]);
        assert_eq!(split_cursor("abc", 3), vec!["all", "all", "all"], "an old single-server cursor starts over");
        assert_eq!(split_cursor("a1-all-c3", 3), vec!["a1", "all", "c3"]);
        assert_eq!(split_cursor("a1-x&since=0-c3", 3), vec!["a1", "xsince0", "c3"], "nothing can be smuggled into the URL");
        let body = "{\"id\":\"m1\",\"event\":\"message\",\"message\":\"AAA\"}\n{\"event\":\"ss_cursor\",\"id\":\"m1-all-z9\"}\n";
        assert_eq!(cursor_after(body).as_deref(), Some("m1-all-z9"));
        assert_eq!(cursor_after("{\"id\":\"m1\",\"event\":\"message\"}"), None);
        assert_eq!(json_field("{\"id\":\"Xy7\",\"time\":5}", "id"), Some("Xy7"));
        assert!(DEFAULT_RELAYS.len() * 13 <= 80, "the joined cursor fits the 80 characters friends.rs keeps");
    }
}
