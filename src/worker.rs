use crate::model::*;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant};
use std::thread;

pub enum Work {
    Chats(Settings),
    Browse { settings: Settings, target: Destination, tab: u64 },
    Job(Job),
    Tools(Settings),
}
pub enum Outcome {
    Chats(Vec<Chat>),
    Files { tab: u64, target: Destination, export: Export },
    Job { id: u64, detail: String },
    Tools(String),
    TopicCreated { id: u64, target: Destination, topic: i64 },
}
pub enum Event {
    Log(String),
    Batch { total: u64 },
    Progress { name: String, current: u64, total: u64 },
    Confirmed { name: String },
    Encoding { name: String, current: u64, total: u64 },
    EncodingDone,
    CatalogProgress { processed: usize, total: usize, detail: String },
    ReadWaiting(bool),
    MusicReport(MusicReport),
    MusicConfirmed(String),
    Done(Result<Outcome, String>),
}

pub fn start(work: Work, tx: Sender<Event>, ctx: eframe::egui::Context) -> Arc<AtomicBool> {
    let cancel = Arc::new(AtomicBool::new(false));
    let token = cancel.clone();
    thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute(work, &tx, &ctx, &token)))
            .unwrap_or_else(|_| Err("Worker stopped unexpectedly. Check results before retrying.".into()));
        let _ = tx.send(Event::Done(result));
        crate::perf::completion_notification(&ctx);
    });
    cancel
}

pub(crate) fn exe(program: &str) -> Result<Command, String> {
    let program = program.trim();
    if program.is_empty() { return Err("Executable is not configured".into()); }
    let ext = Path::new(program).extension().and_then(|e| e.to_str()).unwrap_or("");
    if ["bat", "cmd", "ps1"].iter().any(|e| ext.eq_ignore_ascii_case(e)) {
        return Err("Configure the actual executable (.exe), not a shell script".into());
    }
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    Ok(cmd)
}

pub(crate) fn tdl(s: &Settings) -> Result<Command, String> {
    let mut c = exe(&s.tdl)?;
    c.args(["-n", &s.namespace, "--reconnect-timeout"]).arg(format!("{}s", s.reconnect_secs));
    if !s.ntp.is_empty() { c.args(["--ntp", &s.ntp]); }
    if s.tdl_debug { c.arg("--debug"); }
    Ok(c)
}
pub(crate) fn target_args(c: &mut Command, target: &Destination) {
    c.arg("-c").arg(target.chat.to_string());
    if let Some(t) = target.topic { c.arg("--topic").arg(t.to_string()); }
}
pub(crate) fn transfer_args(c: &mut Command, s: &Settings) {
    c.arg("-t").arg(s.threads.to_string()).arg("-l").arg(s.parallel.to_string());
}

fn output(cmd: &mut Command) -> Result<Output, String> {
    let p = format!("{:?}", cmd.get_program());
    cmd.output().map_err(|e| format!("Cannot start {p}: {e}"))
}
fn checked(cmd: &mut Command) -> Result<Vec<u8>, String> {
    let out = output(cmd)?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(format!("{} exited with {}: {}\n{}", cmd.get_program().to_string_lossy(),
            out.status, tail(&msg, 4000), tail(&stdout, 4000)));
    }
    Ok(out.stdout)
}
fn tail(s: &str, max_chars: usize) -> String {
    let mut start = s.len().saturating_sub(max_chars);
    while !s.is_char_boundary(start) { start += 1; }
    s[start..].to_owned()
}

pub(crate) fn log(tx: &Sender<Event>, ctx: &eframe::egui::Context, message: impl Into<String>) {
    let _ = tx.send(Event::Log(message.into()));
    crate::perf::background_notification(ctx);
}

pub(crate) fn streamed(c: &mut Command, tx: &Sender<Event>, ctx: &eframe::egui::Context) -> Result<(), String> {
    streamed_inner(c, tx, ctx, None, &mut |_| Ok(()), None)
}

// FLAME's LAME-style progress table produces thousands of carriage-return rows.
// CR and LF are both record delimiters: LAME frequently updates a single
// console line with CR only, so BufRead::read_until(LF) would stall the UI.
fn read_flame_line<R: BufRead>(reader: &mut R, out: &mut Vec<u8>) -> std::io::Result<usize> {
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() { return Ok(out.len()); }
        let end = buf.iter().position(|b| *b == b'\r' || *b == b'\n');
        let n = end.map_or(buf.len(), |i| i + 1);
        out.extend_from_slice(&buf[..n]);
        reader.consume(n);
        if end.is_some() { return Ok(out.len()); }
    }
}
fn strip_console_escapes(line: &str) -> String {
    let mut chars = line.chars().peekable();
    let mut clean = String::new();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() { if ('@'..='~').contains(&c) { break; } }
        } else if c != '\u{8}' { clean.push(c); }
    }
    clean
}
fn flame_frame(line: &str) -> Option<(u64, u64)> {
    let (left, _) = line.split_once('|')?;
    let (current, rest) = left.trim().split_once('/')?;
    let current = current.trim().parse::<u64>().ok()?;
    let total = rest.split('(').next()?.trim().parse::<u64>().ok()?;
    (total > 0 && current <= total).then_some((current, total))
}
fn flame_table_line(line: &str) -> bool {
    let t = line.trim();
    t.is_empty() || t.starts_with("Frame") || t.starts_with("kbps")
        || (t.chars().any(|c| c.is_ascii_digit()) && t.chars().all(|c| c.is_ascii_digit() || c.is_whitespace() || ".:%[]*#-+|()".contains(c)))
}
pub(crate) fn streamed_flame(c: &mut Command, name: &str, tx: &Sender<Event>, ctx: &eframe::egui::Context) -> Result<(), String> {
    let started = Instant::now();
    let _ = tx.send(Event::Encoding { name: name.into(), current: 0, total: 0 });
    let result = streamed_inner(c, tx, ctx, None, &mut |_| Ok(()), Some(name));
    let _ = tx.send(Event::EncodingDone);
    log(tx, ctx, format!("FLAME: {name} · {} · {:.2}s\n", if result.is_ok() { "completed" } else { "failed" }, started.elapsed().as_secs_f64()));
    result
}

pub(crate) fn transfer(s: &Settings, c: &mut Command, tx: &Sender<Event>, ctx: &eframe::egui::Context,
    stop: &AtomicBool, ack: &mut dyn FnMut(&str) -> Result<(), String>) -> Result<(), String> {
    let _permit = crate::session::acquire(&s.namespace, false, stop, || log(tx, ctx, "Waiting for Telegram query to finish…\n"))?;
    if stop.load(Ordering::Relaxed) { return Err("Transfer paused before sending".into()); }
    let hosts = clock_hosts(s);
    for (attempt, host) in hosts.iter().enumerate() {
        let mut command = with_clock(c, host)?;
        log(tx, ctx, format!("Transfer clock: {} (attempt {})\n", clock_label(host), attempt + 1));
        match streamed_inner(&mut command, tx, ctx, Some(stop), ack, None) {
            Err(e) if e.starts_with(CLOCK_INIT_ERROR) && attempt + 1 < hosts.len() => {
                log(tx, ctx, "Clock setup failed before any confirmed transfer; switching clock source.\n");
                retry_delay(stop, attempt)?;
            }
            result => {
                if result.is_ok() { remember_clock(s, host); }
                return result;
            }
        }
    }
    unreachable!()
}

// Catalog downloads are read-only and use a separate supervisor. Uploads and
// their server acknowledgement/checkpoint path are deliberately unchanged.
const CATALOG_IDLE: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub(crate) struct CatalogDownloadError {
    pub detail: String,
    pub fatal: bool,
    clock_init: bool,
}
impl CatalogDownloadError {
    pub(crate) fn fatal(detail: impl Into<String>) -> Self {
        Self { detail: detail.into(), fatal: true, clock_init: false }
    }
    pub(crate) fn retryable(detail: impl Into<String>) -> Self {
        Self { detail: detail.into(), fatal: false, clock_init: false }
    }
}

// TDL's binary-byte renderer prints e.g. "[0 B in 14m50s; 0 B/s]"
// or "[2.35 MiB in 2s; 1.17 MiB/s]". Only increasing transferred
// bytes count as progress; elapsed time, speed, CPU and animation do not.
fn tdl_download_bytes(line: &str) -> Option<u64> {
    let (left, right) = line.rsplit_once(" in ")?;
    if !right.contains(';') || !right.contains(']') { return None; }
    let (_, value) = left.rsplit_once('[')?;
    let value = value.trim();
    let unit_start = value.find(|c: char| c.is_ascii_alphabetic())?;
    let amount = value[..unit_start].trim().parse::<f64>().ok()?;
    let factor = match value[unit_start..].trim().to_ascii_uppercase().as_str() {
        "B" => 1.0,
        "KIB" => 1024.0, "MIB" => 1048576.0, "GIB" => 1073741824.0,
        "TIB" => 1099511627776.0,
        "KB" => 1000.0, "MB" => 1000000.0, "GB" => 1000000000.0,
        "TB" => 1000000000000.0,
        _ => return None,
    };
    let bytes = amount * factor;
    (bytes.is_finite() && bytes >= 0.0 && bytes <= u64::MAX as f64)
        .then_some(bytes.round() as u64)
}

fn tdl_download_animation(line: &str) -> bool {
    if line.is_empty() || line.starts_with("CPU:") { return true; }
    // Overall progress bar without a per-file byte counter.
    line.strip_prefix('[').and_then(|s| s.split_once(']'))
        .is_some_and(|(bar, _)| !bar.is_empty() && bar.chars().all(|c|
            matches!(c, '.' | '#' | '<' | '>' | '=' | '-' | ' ' | '█' | '░' | '▒' | '▓')))
}

fn tdl_download_fatal(line: &str) -> bool {
    let upper = line.to_ascii_uppercase();
    ["FLOOD_WAIT", "FLOOD_PREMIUM_WAIT", "FLOOD WAIT", "AUTH_KEY_UNREGISTERED",
        "AUTH_KEY_INVALID", "AUTH_KEY_DUPLICATED", "SESSION_REVOKED", "SESSION_EXPIRED",
        "USER_DEACTIVATED", "CHANNEL_PRIVATE", "USER_BANNED_IN_CHANNEL"]
        .iter().any(|token| upper.contains(*token))
}

struct DownloadWatch {
    bytes: u64,
    last_advance: Instant,
    last_message: String,
    fatal: Option<String>,
    clock_init: bool,
}
impl DownloadWatch {
    fn new(now: Instant) -> Self {
        Self { bytes: 0, last_advance: now, last_message: String::new(), fatal: None, clock_init: false }
    }
    fn observe(&mut self, current: u64, total: u64, now: Instant) {
        let current = current.min(total);
        if current > self.bytes {
            self.bytes = current;
            self.last_advance = now;
        }
    }
    fn timed_out(&self, now: Instant, timeout: Duration) -> Option<String> {
        (now.saturating_duration_since(self.last_advance) >= timeout).then(|| {
            if self.bytes == 0 { format!("No first byte after {}s", timeout.as_secs()) }
            else { format!("No download progress for {}s ({} received)", timeout.as_secs(), bytes(self.bytes)) }
        })
    }
}

fn catalog_download_once(c: &mut Command, total: u64, name: &str, tx: &Sender<Event>,
    ctx: &eframe::egui::Context, stop: &AtomicBool, timeout: Duration) -> Result<(), CatalogDownloadError>
{
    log(tx, ctx, format!("Running {} (catalog download)\n", c.get_program().to_string_lossy()));
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    let (mut child, tree) = crate::process::Tree::spawn(c)
        .map_err(|e| CatalogDownloadError::fatal(format!("Cannot start TDL download: {e}")))?;
    let mut tree = Some(tree);
    let started = Instant::now();
    let watch = Arc::new(Mutex::new(DownloadWatch::new(started)));
    fn pump<R: Read + Send + 'static>(r: R, watch: Arc<Mutex<DownloadWatch>>, total: u64,
        tx: Sender<Event>, ctx: eframe::egui::Context) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            let mut reader = std::io::BufReader::new(r);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match read_flame_line(&mut reader, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let decoded = String::from_utf8_lossy(&buf).replace("\\u001b[", "\x1b[");
                let clean = strip_console_escapes(&decoded);
                let line = clean.trim();
                if let Some(current) = tdl_download_bytes(line) {
                    if let Ok(mut state) = watch.lock() { state.observe(current, total, Instant::now()); }
                    continue;
                }
                if tdl_download_animation(line) { continue; }
                if let Ok(mut state) = watch.lock() {
                    state.last_message = tail(line, 1000);
                    if line.contains("build client: create network clock:") { state.clock_init = true; }
                    if tdl_download_fatal(line) { state.fatal = Some(tail(line, 1000)); }
                }
                log(&tx, &ctx, format!("{line}\n"));
            }
        })
    }

    let stdout = child.stdout.take().ok_or_else(|| CatalogDownloadError::fatal("Missing TDL stdout"))?;
    let stderr = child.stderr.take().ok_or_else(|| CatalogDownloadError::fatal("Missing TDL stderr"))?;
    let a = pump(stdout, watch.clone(), total, tx.clone(), ctx.clone());
    let b = pump(stderr, watch.clone(), total, tx.clone(), ctx.clone());
    let mut last_report = started;
    let mut last_bytes = 0;
    let mut interrupted = None;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {}
            Err(e) => {
                if let Some(tree) = tree.take() {
                    let _ = tree.stop(&mut child);
                    drop(tree);
                }
                let _ = child.kill();
                return Err(CatalogDownloadError::fatal(format!("Cannot monitor TDL: {e}")));
            }
        }
        let now = Instant::now();
        let state = watch.lock().unwrap_or_else(|e| e.into_inner());
        let idle = now.saturating_duration_since(state.last_advance);
        let reason = if stop.load(Ordering::Relaxed) {
            Some(CatalogDownloadError::fatal("Catalog download paused"))
        } else if let Some(detail) = &state.fatal {
            Some(CatalogDownloadError::fatal(format!("Telegram requires attention; scan paused: {detail}")))
        } else {
            state.timed_out(now, timeout).map(CatalogDownloadError::retryable)
        };
        // At most one progress line per second, and only one heartbeat every
        // 15s when stalled. Do not retain hundreds of unchanged spinner rows.
        let report_after = if state.bytes > last_bytes { Duration::from_secs(1) } else { Duration::from_secs(15) };
        if now.duration_since(last_report) >= report_after {
            log(tx, ctx, format!("Catalog download {name}: {} / {} · {}s elapsed · {}s without progress\n",
                bytes(state.bytes), bytes(total), started.elapsed().as_secs(), idle.as_secs()));
            last_bytes = state.bytes;
            last_report = now;
        }
        drop(state);
        if let Some(reason) = reason {
            log(tx, ctx, format!("Catalog download: {}; stopping this TDL process\n", reason.detail));
            // Only stop the job-owned TDL process tree; never kill unrelated
            // TDL sessions or jobs. Do not launch another download if stopping fails.
            if let Some(tree) = tree.take() {
                if let Err(e) = tree.stop(&mut child) {
                    // Closing a Windows job is another containment safeguard.
                    // If termination still cannot be verified, abort this scan
                    // without starting another process or joining blocked pipes.
                    drop(tree);
                    if let Err(kill_error) = child.kill() {
                        if !matches!(child.try_wait(), Ok(Some(_))) {
                            return Err(CatalogDownloadError::fatal(format!("Cannot stop catalog TDL process tree: {e}; {kill_error}")));
                        }
                    }
                    interrupted = Some(CatalogDownloadError::fatal(format!("Cannot stop catalog TDL process tree cleanly: {e}")));
                } else {
                    drop(tree);
                    interrupted = Some(reason);
                }
            }
            break child.wait().map_err(|e| CatalogDownloadError::fatal(format!("Cannot reap TDL: {e}")));
        }
        thread::sleep(Duration::from_millis(100));
    };
    drop(tree);
    let _ = a.join();
    let _ = b.join();
    if let Some(error) = interrupted { return Err(error); }
    let status = status?;
    let state = watch.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(detail) = &state.fatal {
        return Err(CatalogDownloadError::fatal(format!("Telegram requires attention; scan paused: {detail}")));
    }
    if status.success() {
        log(tx, ctx, format!("Catalog TDL process finished in {:.2}s; validating output\n", started.elapsed().as_secs_f64()));
        Ok(())
    } else {
        let mut error = CatalogDownloadError::retryable(format!("TDL exited with {status}: {}", state.last_message));
        error.clock_init = state.clock_init && state.bytes == 0;
        Err(error)
    }
}

pub(crate) fn catalog_download(s: &Settings, c: &Command, total: u64, name: &str, tx: &Sender<Event>,
    ctx: &eframe::egui::Context, stop: &AtomicBool) -> Result<(), CatalogDownloadError>
{
    let _permit = crate::session::acquire(&s.namespace, false, stop,
        || log(tx, ctx, "Catalog download waiting for Telegram query to finish…\n"))
        .map_err(CatalogDownloadError::fatal)?;
    let hosts = clock_hosts(s);
    for (attempt, host) in hosts.iter().enumerate() {
        if stop.load(Ordering::Relaxed) { return Err(CatalogDownloadError::fatal("Catalog download paused")); }
        let mut command = with_clock(c, host).map_err(CatalogDownloadError::fatal)?;
        log(tx, ctx, format!("Catalog download clock: {} (attempt {})\n", clock_label(host), attempt + 1));
        match catalog_download_once(&mut command, total, name, tx, ctx, stop, CATALOG_IDLE) {
            Err(e) if e.clock_init && !e.fatal && attempt + 1 < hosts.len() => {
                log(tx, ctx, "Clock setup failed before any catalog bytes; switching clock source.\n");
                retry_delay(stop, attempt).map_err(CatalogDownloadError::fatal)?;
            }
            result => {
                if result.is_ok() { remember_clock(s, host); }
                return result;
            }
        }
    }
    unreachable!()
}

fn streamed_inner(c: &mut Command, tx: &Sender<Event>, ctx: &eframe::egui::Context,
    stop: Option<&AtomicBool>, ack: &mut dyn FnMut(&str) -> Result<(), String>, flame: Option<&str>) -> Result<(), String> {
    let program = c.get_program().to_string_lossy().into_owned();
    log(tx, ctx, format!("\nRunning {program}\n"));
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    let (mut child, tree) = if stop.is_some() {
        let (child, tree) = crate::process::Tree::spawn(c).map_err(|e| format!("Cannot start controlled transfer {program}: {e}"))?;
        (child, Some(tree))
    } else { (c.spawn().map_err(|e| format!("Cannot start {program}: {e}"))?, None) };
    let (confirmed, confirmations) = mpsc::channel::<String>();
    let clock_failed = Arc::new(AtomicBool::new(false));
    let activity = Arc::new(AtomicBool::new(false));
    fn pump<R: Read + Send + 'static>(r: R, tx: Sender<Event>, ctx: eframe::egui::Context, confirmed: Sender<String>, clock_failed: Arc<AtomicBool>, activity: Arc<AtomicBool>, flame: Option<String>)
        -> thread::JoinHandle<()> {
        thread::spawn(move || {
            let mut reader = std::io::BufReader::new(r);
            let mut bytes = Vec::new();
            let mut last_percent = None;
            loop {
                bytes.clear();
                let read = if flame.is_some() { read_flame_line(&mut reader, &mut bytes) } else { reader.read_until(b'\n', &mut bytes) };
                match read {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let decoded = String::from_utf8_lossy(&bytes).replace('\r', "\n");
                        for line in decoded.lines() {
                            if let Some(name) = &flame {
                                let clean = strip_console_escapes(line);
                                let line = clean.as_str();
                                if let Some((current, total)) = flame_frame(line) {
                                    let percent = current.saturating_mul(100) / total;
                                    if last_percent != Some(percent) {
                                        last_percent = Some(percent);
                                        let _ = tx.send(Event::Encoding { name: name.clone(), current, total });
                                        crate::perf::background_notification(&ctx);
                                    }
                                    continue;
                                }
                                if flame_table_line(line) { continue; }
                                log(&tx, &ctx, format!("{line}\n"));
                                continue;
                            }
                            if line.contains("build client: create network clock:") {
                                clock_failed.store(true, Ordering::Relaxed);
                            }
                            if line.trim_start().starts_with("Uploading ") || line.trim_start().starts_with("Forwarding ")
                                || line.contains("Plan:") || line.trim_start().starts_with("Destination:") {
                                activity.store(true, Ordering::Relaxed);
                            }
                            if line.trim_start().starts_with("ReplayReceiptV1 ") {
                                activity.store(true, Ordering::Relaxed);
                                let _ = confirmed.send(format!("\u{2}{}", line.trim()));
                            }
                            if parse_topic_confirmation(line).is_some() {
                                activity.store(true, Ordering::Relaxed);
                                let _ = confirmed.send(format!("\u{1}{}", line.trim()));
                            }
                            if let Some((name, current, total)) = parse_progress(line) {
                                activity.store(true, Ordering::Relaxed);
                                let _ = tx.send(Event::Progress { name, current, total });
                            }
                            if let Some(name) = parse_confirmation(line) {
                                activity.store(true, Ordering::Relaxed);
                                let _ = tx.send(Event::Confirmed { name: name.clone() });
                                let _ = confirmed.send(name);
                            }
                        }
                        if flame.is_none() { log(&tx, &ctx, decoded); }
                    }
                }
            }
        })
    }
    let a = pump(child.stdout.take().ok_or("Missing stdout")?, tx.clone(), ctx.clone(), confirmed.clone(), clock_failed.clone(), activity.clone(), flame.map(str::to_owned));
    let b = pump(child.stderr.take().ok_or("Missing stderr")?, tx.clone(), ctx.clone(), confirmed.clone(), clock_failed.clone(), activity.clone(), flame.map(str::to_owned));
    drop(confirmed);
    let mut ack_error = None;
    let mut interrupted = false;
    let mut stop_failed = false;
    let mut drain = || {
        for name in confirmations.try_iter() {
            if ack_error.is_none() {
                if let Err(e) = ack(&name) { ack_error = Some(e); }
            }
        }
    };
    let status = if stop.is_none() {
        child.wait().map_err(|e| e.to_string())
    } else { loop {
        drain();
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {},
            Err(e) => { if let Some(tree) = &tree { let _ = tree.stop(&mut child); } break Err(e.to_string()); }
        }
        if !interrupted && !stop_failed && stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
            if let Some(tree) = &tree {
                match tree.stop(&mut child) {
                    Ok(()) => { interrupted = true; log(tx, ctx, "Transfer stopped; collecting remaining confirmations…\n"); },
                    Err(e) => { stop_failed = true; log(tx, ctx, format!("Cannot stop process tree: {e}; waiting for it to exit safely.\n")); }
                }
            }
        }
        thread::sleep(Duration::from_millis(60));
    } };
    // The Windows Job Object owns descendants. Close it before joining pipe readers
    // only after the root has exited; on interruption this also closes any descendant pipes.
    drop(tree);
    let _ = a.join(); let _ = b.join();
    drain(); drop(drain);
    if let Some(e) = ack_error { return Err(format!("Cannot save transfer checkpoint: {e}. Inspect destination before retrying.")); }
    let status = status?;
    if interrupted { return Err("Transfer paused; any unconfirmed in-flight send must be checked before resuming.".into()); }
    if status.success() { Ok(()) }
    else if clock_failed.load(Ordering::Relaxed) && !activity.load(Ordering::Relaxed) {
        Err(format!("{CLOCK_INIT_ERROR} {program} exited with {status}."))
    } else { Err(format!("{program} exited with {status}. See the activity log.")) }
}

pub(crate) fn probe(s: &Settings, file: &Path) -> Result<serde_json::Value, String> {
    let mut c = exe(&s.ffprobe)?;
    c.args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams"]).arg(file);
    serde_json::from_slice(&checked(&mut c)?).map_err(|e| format!("Invalid FFprobe JSON: {e}"))
}
fn ensure_file(p: &Path) -> Result<(), String> {
    if p.is_file() { Ok(()) } else { Err(format!("Missing file: {}", p.display())) }
}

// TDL's -p uses CSV string slices; quote an individual value containing commas.
// ForumClone uses a repeated path argument and receives its raw path directly.
pub(crate) fn csv_path(path: &Path) -> OsString {
    let x = path.to_string_lossy();
    if x.contains(',') || x.contains('"') || x.contains('\n') {
        format!("\"{}\"", x.replace('"', "\"\"")).into()
    } else { path.as_os_str().to_owned() }
}

fn convert(s: &Settings, file: &Path, folder: &Path, tx: &Sender<Event>, ctx: &eframe::egui::Context) -> Result<String, String> {
    crate::music::export_mp3(s, file, folder, tx, ctx)
}

fn execute(work: Work, tx: &Sender<Event>, ctx: &eframe::egui::Context, cancel: &AtomicBool) -> Result<Outcome, String> {
    match work {
        Work::Chats(s) => {
            let mut c = tdl(&s)?;
            c.args(["chat", "ls", "-o", "json"]);
            let stdout = query(&mut c, &s, tx, ctx, cancel, true)?;
            let mut chats: Vec<Chat> = serde_json::from_slice(&stdout).map_err(|e| format!("TDL chat JSON: {e}; check TDL version and session. Output: {}", tail(&String::from_utf8_lossy(&stdout), 1500)))?;
            chats.retain(|c| c.kind == "channel" || c.kind == "group");
            chats.sort_by_key(|chat| chat.name().to_lowercase());
            Ok(Outcome::Chats(chats))
        }
        Work::Browse { settings, target, tab } => {
            let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
            let path = dir.path().join("export.json");
            let mut c = tdl(&settings)?;
            c.args(["chat", "export", "-T", "last", "-i", &settings.recent_limit.to_string(), "-o"]).arg(&path);
            target_args(&mut c, &target);
            query(&mut c, &settings, tx, ctx, cancel, false)?;
            let mut export: Export = serde_json::from_reader(std::io::BufReader::new(fs::File::open(path).map_err(|e| e.to_string())?))
                .map_err(|e| format!("TDL export JSON: {e}"))?;
            export.messages.retain(|m| !m.file.is_empty() && m.id > 0);
            if export.id != target.chat { return Err("Export chat ID does not match the selected chat".into()); }
            Ok(Outcome::Files { tab, target, export })
        }
        Work::Tools(s) => {
            let mut report = String::new();
            for (name, path, args) in [
                ("TDL", s.tdl.as_str(), vec!["version"]),
                ("FFmpeg", s.ffmpeg.as_str(), vec!["-version"]),
                ("FFprobe", s.ffprobe.as_str(), vec!["-version"]),
                ("FLAME", s.flame.as_str(), vec!["--version"]),
            ] {
                let verdict = (|| {
                    let mut c = exe(path)?;
                    let out = output(c.args(args))?;
                    let first = String::from_utf8_lossy(&out.stdout);
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    Ok::<_, String>(format!("{} · {}", out.status, first.lines().next().or_else(|| stderr.lines().next()).unwrap_or("")))
                })();
                report.push_str(&format!("{name}: {}\n", verdict.unwrap_or_else(|e| e)));
            }
            let extension = (|| {
                let mut c = tdl(&s)?;
                let out = checked(c.args(["forumclone", "version"]))?;
                Ok::<_, String>(String::from_utf8_lossy(&out).trim().to_owned())
            })();
            report.push_str(&format!("ForumClone: {}\n", extension.unwrap_or_else(|e| e)));
            Ok(Outcome::Tools(report))
        }
        Work::Job(j) => {
            let s = &j.settings;
            if !matches!(&j.action, Action::CreateTopic { .. }) &&
                j.action.destination().is_some_and(|d| d.pending_title.is_some()) {
                return Err("Destination topic has not been confirmed. Create it before sending anything.".into());
            }
            let detail = match &j.action {
                Action::Upload { .. } | Action::MusicUpload { .. } | Action::ConvertUpload { .. } | Action::FolderUpload { .. } => {
                    crate::upload::run(&j, tx, ctx, cancel)?
                }
                Action::FolderTopics { root, to, recursive } => {
                    if !root.is_dir() { return Err("Folder no longer exists".into()); }
                    let mut c = tdl(s)?;
                    c.args(["forumclone", "upload", "-c"]).arg(to.chat.to_string()).arg("-p").arg(root)
                        .args(["--folders-as-topics", "--split-size"]).arg(s.split_size.to_string());
                    if !recursive { c.arg("--no-recursive"); }
                    transfer_args(&mut c, s);
                    c.arg("--apply");
                    transfer(s, &mut c, tx, ctx, cancel, &mut |_| Ok(()))?;
                    "Folder-to-topic upload completed (original files)".into()
                }
                Action::Enrich { file, folder } => crate::music::export(s, file, folder, tx, ctx)?,
                Action::EnrichInPlace { file } => crate::music::enrich_in_place(s, file, tx, ctx)?,
                Action::CatalogScan { from, selected, full } => crate::catalog::scan(s, from, selected, *full, tx, ctx, cancel)?,
                Action::CatalogPublish { to } => crate::catalog::publish(s, to, tx, ctx, cancel)?,

                Action::Download { export, folder, .. } => {
                    if export.messages.is_empty() { return Err("Empty download".into()); }
                    fs::create_dir_all(folder).map_err(|e| e.to_string())?;
                    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
                    let path = dir.path().join("selection.json");
                    fs::write(&path, serde_json::to_vec(export).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
                    let mut c = tdl(s)?;
                    c.arg("dl").arg("-f").arg(&path).arg("-d").arg(folder);
                    transfer_args(&mut c, s);
                    transfer(s, &mut c, tx, ctx, cancel, &mut |_| Ok(()))?;
                    format!("Download completed: {}", folder.display())
                }
                Action::Probe { file } => {
                    ensure_file(file)?;
                    let value = probe(s, file)?;
                    let json = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?;
                    // Save exact report per job in the app workspace, not beside every audio file.
                    let root = data_root().join("probes");
                    fs::create_dir_all(&root).map_err(|e| e.to_string())?;
                    let path = root.join(format!("probe-{}.json", j.id));
                    let mut temp = tempfile::NamedTempFile::new_in(&root).map_err(|e| e.to_string())?;
                    temp.write_all(json.as_bytes()).map_err(|e| e.to_string())?;
                    temp.persist(&path).map_err(|e| e.error.to_string())?;
                    log(tx, ctx, format!("{json}\n"));
                    format!("Report: {}", path.display())
                }
                Action::Convert { file, folder } => convert(s, file, folder, tx, ctx)?,
                Action::CreateTopic { to } => {
                    let title = to.pending_title.as_deref().ok_or("Missing pending topic title")?;
                    let mut c = tdl(s)?;
                    c.args(["forumclone", "create", "-c"]).arg(to.chat.to_string()).args(["--title", title, "--apply"]);
                    let mut confirmed = None;
                    transfer(s, &mut c, tx, ctx, cancel, &mut |line| {
                        if let Some((id, name)) = line.strip_prefix('\u{1}').and_then(parse_topic_confirmation) {
                            if name == title { confirmed = Some(id); }
                        }
                        Ok(())
                    })?;
                    let topic = confirmed.ok_or("ForumClone did not confirm the topic ID. Inspect destination before retrying.")?;
                    return Ok(Outcome::TopicCreated { id: j.id, target: to.clone(), topic });
                }
                Action::CopyRemote { export, from, to } => {
                    if export.messages.is_empty() || (from.chat == to.chat && from.topic == to.topic) {
                        return Err("Invalid remote copy source or destination".into());
                    }
                    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
                    let path = dir.path().join("selection.json");
                    fs::write(&path, serde_json::to_vec(export).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
                    let dest = if let Some(topic) = to.topic {
                        format!(r#"{{"Peer": "{}", "Thread": {}}}"#, to.chat, topic)
                    } else { to.chat.to_string() };
                    let mut c = tdl(s)?;
                    c.args(["forward", "--from"]).arg(path).args(["--to", &dest, "--mode", "clone", "--single", "--continue"]);
                    transfer_args(&mut c, s);
                    transfer(s, &mut c, tx, ctx, cancel, &mut |_| Ok(()))?;
                    format!("Copied {} selected messages", export.messages.len())
                }
                Action::CopyLocal { files, folder } => {
                    for source in files {
                        if !source.is_file() { return Err("Local copy supports files only".into()); }
                        let target = folder.join(source.file_name().ok_or("File has no name")?);
                        let mut input = fs::File::open(source).map_err(|e| e.to_string())?;
                        let mut staged = tempfile::NamedTempFile::new_in(folder).map_err(|e| e.to_string())?;
                        std::io::copy(&mut input, &mut staged).map_err(|e| e.to_string())?;
                        staged.persist_noclobber(&target).map_err(|e| format!("Cannot copy to {}: {}", target.display(), e.error))?;
                    }
                    format!("Copied {} local files", files.len())
                }
                Action::Forward { from, to } => {
                    let topic = to.topic.ok_or("Choose a destination topic")?;
                    if from.chat == to.chat && from.topic == to.topic { return Err("Source equals destination".into()); }
                    let mut c = tdl(s)?;
                    c.args(["forumclone", "forward", "--from"]).arg(from.chat.to_string())
                        .arg("--to").arg(to.chat.to_string()).arg("--topic").arg(topic.to_string());
                    if let Some(t) = from.topic { c.arg("--from-topic").arg(t.to_string()); }
                    let checkpoint_dir = data_root().join("forumclone");
                    fs::create_dir_all(&checkpoint_dir).map_err(|e| e.to_string())?;
                    // Each namespace and source/destination pair gets its own incremental checkpoint.
                    let mut namespace_hex = String::new();
                    for byte in s.namespace.as_bytes() { namespace_hex.push_str(&format!("{byte:02x}")); }
                    if namespace_hex.len() > 100 { return Err("Namespace too long for checkpoint name".into()); }
                    let checkpoint = checkpoint_dir.join(format!("{}-{}-{}-{}-{}.json", namespace_hex, from.chat, from.topic.unwrap_or(0), to.chat, topic));
                    c.arg("--state").arg(checkpoint).arg("--apply");
                    transfer(s, &mut c, tx, ctx, cancel, &mut |_| Ok(()))?;
                    "ForumClone forward completed".into()
                }
            };
            Ok(Outcome::Job { id: j.id, detail })
        }
    }
}

fn is_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() { return true; }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Do not traverse junctions/reparse points in a recursive directory upload.
        if meta.file_attributes() & 0x400 != 0 { return true; }
    }
    false
}

pub(crate) fn collect_files(roots: &[PathBuf], recursive: bool) -> Result<Vec<PathBuf>, String> {
    let mut files = std::collections::BTreeSet::new();
    let mut stack: Vec<(PathBuf, usize)> = roots.iter().cloned().map(|p| (p, 0)).collect();
    while let Some((path, depth)) = stack.pop() {
        let meta = fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if is_reparse(&meta) { continue; }
        if meta.is_file() {
            if meta.len() == 0 { return Err(format!("Empty file: {}", path.display())); }
            files.insert(path);
        } else if meta.is_dir() && (depth == 0 || recursive) {
            if depth >= 64 { return Err("Folder depth exceeds 64".into()); }
            for item in fs::read_dir(&path).map_err(|e| format!("{}: {e}", path.display()))? {
                let item = item.map_err(|e| e.to_string())?;
                stack.push((item.path(), depth + 1));
            }
        }
        if files.len() > 100_000 || stack.len() > 100_000 { return Err("Directory selection exceeds 100,000 items".into()); }
    }
    Ok(files.into_iter().collect())
}

fn parse_progress(line: &str) -> Option<(String, u64, u64)> {
    let line = line.trim();
    let (left, range) = line.rsplit_once(" (")?;
    let range = range.strip_suffix(" bytes)")?;
    let (current, total) = range.split_once('/')?;
    let (name, percent) = left.rsplit_once(": ")?;
    let _ = percent.strip_suffix('%')?.parse::<f64>().ok()?;
    let total: u64 = total.parse().ok()?;
    let current: u64 = current.parse().ok()?;
    if total == 0 || current > total || name.is_empty() { return None; }
    Some((name.to_owned(), current, total))
}
fn parse_confirmation(line: &str) -> Option<String> {
    let rest = line.trim().strip_prefix("Sent ")?;
    let (quoted, _) = rest.rsplit_once(" -> ")?;
    serde_json::from_str::<String>(quoted).ok()
}

const CLOCK_INIT_ERROR: &str = "TDL clock initialization failed before transfer.";
fn parse_topic_confirmation(line: &str) -> Option<(i64, String)> {
    let line = line.trim();
    let rest = line.strip_prefix("Created topic ").or_else(|| line.strip_prefix("Existing topic "))?;
    let (id, title) = rest.split_once(' ')?;
    let id: i64 = id.parse().ok()?;
    if id <= 0 { return None; }
    Some((id, serde_json::from_str(title).ok()?))
}
fn clock_label(host: &str) -> &str { if host.is_empty() { "system clock" } else { host } }
type ClockKey = (String, String);
type ClockHistory = std::collections::HashMap<ClockKey, (String, Instant)>;
static CLOCK_HISTORY: OnceLock<Mutex<ClockHistory>> = OnceLock::new();
fn remember_clock(s: &Settings, host: &str) {
    if !s.clock_fallback { return; }
    if let Ok(mut map) = CLOCK_HISTORY.get_or_init(|| Mutex::new(ClockHistory::new())).lock() {
        map.retain(|_, (_, at)| at.elapsed() < Duration::from_secs(600));
        let key = (s.namespace.clone(), s.ntp.clone());
        // Do not renew a fallback's cooldown on every batch indefinitely.
        if host.eq_ignore_ascii_case(&s.ntp) { map.remove(&key); }
        else { map.entry(key).or_insert_with(|| (host.to_owned(), Instant::now())); }
    }
}
fn clock_hosts(s: &Settings) -> Vec<String> {
    let mut hosts = vec![s.ntp.clone()];
    if s.clock_fallback {
        // If a remote clock fails, prefer the OS clock; reads with a bad OS clock
        // can also try alternative NTP hosts.
        for host in ["", "time.cloudflare.com", "pool.ntp.org"] {
            if !hosts.iter().any(|h| h.eq_ignore_ascii_case(host)) { hosts.push(host.to_owned()); }
        }
        if let Ok(map) = CLOCK_HISTORY.get_or_init(|| Mutex::new(ClockHistory::new())).lock() {
            if let Some((host, at)) = map.get(&(s.namespace.clone(), s.ntp.clone())) {
                if at.elapsed() < Duration::from_secs(600) {
                    if let Some(i) = hosts.iter().position(|h| h.eq_ignore_ascii_case(host)) {
                        let host = hosts.remove(i); hosts.insert(0, host);
                    }
                }
            }
        }
    }
    hosts
}
fn with_clock(c: &Command, host: &str) -> Result<Command, String> {
    let mut result = exe(&c.get_program().to_string_lossy())?;
    if !host.is_empty() { result.args(["--ntp", host]); }
    let args: Vec<_> = c.get_args().collect();
    // tdl() always emits -n SESSION --reconnect-timeout DURATION first.
    // Replace only the optional global clock flag, never a user title or path.
    for (i, arg) in args.iter().enumerate() {
        if args.get(4).is_some_and(|a| a.to_string_lossy() == "--ntp") && (i == 4 || i == 5) { continue; }
        result.arg(arg);
    }
    Ok(result)
}
fn retry_delay(stop: &AtomicBool, attempt: usize) -> Result<(), String> {
    for _ in 0..(10 * (attempt + 1)) {
        if stop.load(Ordering::Relaxed) { return Err("Operation cancelled during reconnect delay".into()); }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}
fn retryable_read(error: &str) -> bool {
    if ["AUTH_KEY_UNREGISTERED", "AUTH_KEY_INVALID", "SESSION_REVOKED", "SESSION_EXPIRED", "FLOOD_WAIT", "USER_DEACTIVATED"].iter().any(|s| error.contains(*s)) {
        return false;
    }
    ["build client: create network clock:", "retry limit reached", "initConnection", "i/o timeout",
        "connection reset", "connection refused", "temporarily unavailable"].iter().any(|s| error.contains(*s))
}
fn connection_error(error: &str) -> String {
    if error.contains("retry limit reached") || error.contains("initConnection") {
        format!("Telegram MTProto connection failed. Check Windows date/time, NTP, connectivity and namespace.\n{error}")
    } else { error.to_owned() }
}

// Read-only queries wait for the namespace, not the entire queue. A second authenticated
// namespace can use a separate Bolt database and query concurrently.
pub(crate) fn query(c: &mut Command, s: &Settings, tx: &Sender<Event>, ctx: &eframe::egui::Context,
    cancel: &AtomicBool, capture_json: bool) -> Result<Vec<u8>, String>
{
    let _permit = crate::session::acquire(&s.namespace, true, cancel, || {
        let _ = tx.send(Event::ReadWaiting(true));
        log(tx, ctx, "Query queued: waiting for current TDL batch (same session)…\n");
    })?;
    let _ = tx.send(Event::ReadWaiting(false));
    crate::perf::background_notification(ctx);
    let hosts = clock_hosts(s);
    for (attempt, host) in hosts.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) { return Err("Read-only query cancelled".into()); }
        let mut command = with_clock(c, host)?;
        log(tx, ctx, format!("Reading Telegram · session {} · NTP {} · timeout {}s · attempt {}\n",
            s.namespace, clock_label(host), s.query_secs, attempt + 1));
        match query_once(&mut command, s, tx, ctx, cancel, capture_json) {
            Err(e) if retryable_read(&e) && attempt + 1 < hosts.len() => {
                log(tx, ctx, format!("Read failed; retrying safely with another clock source: {}\n", e.lines().next().unwrap_or(&e)));
                retry_delay(cancel, attempt)?;
            }
            result => {
                if result.is_ok() { remember_clock(s, host); }
                return result;
            }
        }
    }
    unreachable!()
}

fn query_once(c: &mut Command, s: &Settings, tx: &Sender<Event>, ctx: &eframe::egui::Context,
    cancel: &AtomicBool, capture_json: bool) -> Result<Vec<u8>, String> {

    let mut child = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
        .map_err(|e| format!("Cannot start TDL: {e}"))?;
    let stdout = child.stdout.take().ok_or("Missing TDL stdout")?;
    let stderr = child.stderr.take().ok_or("Missing TDL stderr")?;
    fn drain<R: Read + Send + 'static>(r: R, tx: Sender<Event>, ctx: eframe::egui::Context, show: bool)
        -> thread::JoinHandle<Result<Vec<u8>, String>> {
        thread::spawn(move || {
            let mut reader = std::io::BufReader::new(r);
            let mut all = Vec::new();
            let mut line = Vec::new();
            let mut too_large = false;
            loop {
                line.clear();
                let n = reader.read_until(b'\n', &mut line).map_err(|e| e.to_string())?;
                if n == 0 { break; }
                if all.len() + n <= 64 * 1024 * 1024 { all.extend_from_slice(&line); } else { too_large = true; }
                if show { log(&tx, &ctx, String::from_utf8_lossy(&line).replace('\r', "\n")); }
            }
            if too_large { Err("TDL output exceeded 64 MiB limit".into()) } else { Ok(all) }
        })
    }
    let a = drain(stdout, tx.clone(), ctx.clone(), !capture_json);
    let b = drain(stderr, tx.clone(), ctx.clone(), true);
    let started = Instant::now();
    let mut reason = None;
    let mut last_heartbeat = 0;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {}
            Err(e) => { let _ = child.kill(); let _ = child.wait(); break Err(e.to_string()); }
        }
        let elapsed = started.elapsed().as_secs();
        if cancel.load(Ordering::Relaxed) || elapsed >= s.query_secs as u64 {
            reason = Some(if cancel.load(Ordering::Relaxed) { "Read-only query cancelled" } else { "Read-only query timed out" });
            let _ = child.kill();
            break child.wait().map_err(|e| e.to_string());
        }
        if elapsed >= last_heartbeat + 5 {
            last_heartbeat = elapsed;
            log(tx, ctx, format!("Still querying Telegram ({elapsed}s)\n"));
        }
        thread::sleep(Duration::from_millis(100));
    };
    let stdout = a.join().map_err(|_| "TDL stdout reader failed")??;
    let stderr = b.join().map_err(|_| "TDL stderr reader failed")??;
    if let Some(reason) = reason { return Err(reason.into()); }
    let status = status?;
    if !status.success() {
        let detail = if stderr.is_empty() { &stdout } else { &stderr };
        return Err(connection_error(&format!("TDL exited with {status}\n{}", tail(&String::from_utf8_lossy(detail), 4000))));
    }
    log(tx, ctx, format!("TDL response: {} bytes in {:.2}s\n", stdout.len(), started.elapsed().as_secs_f64()));
    Ok(stdout)
}

pub(crate) fn upload_batches(files: &[PathBuf]) -> Vec<&[PathBuf]> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut size = 0;
    for (i, path) in files.iter().enumerate() {
        let estimate = path.to_string_lossy().encode_utf16().count() * 2 + 16;
        if i > start && size + estimate > 24000 {
            result.push(&files[start..i]);
            start = i;
            size = 0;
        }
        size += estimate;
    }
    if start < files.len() { result.push(&files[start..]); }
    result
}

#[cfg(test)]
mod flame_progress_tests {
    use super::*;
    #[test]
    fn carriage_return_and_ansi_progress() {
        let mut input = std::io::BufReader::new(&b"  100/500 (20%)| 0:00\r\x1b[A  500/500(100%)| done\nwarning: encoder message"[..]);
        let mut bytes = vec![];
        read_flame_line(&mut input, &mut bytes).unwrap();
        assert_eq!(flame_frame(&String::from_utf8_lossy(&bytes)), Some((100, 500)));
        bytes.clear();
        read_flame_line(&mut input, &mut bytes).unwrap();
        assert_eq!(flame_frame(&strip_console_escapes(&String::from_utf8_lossy(&bytes))), Some((500, 500)));
        bytes.clear();
        read_flame_line(&mut input, &mut bytes).unwrap();
        assert!(!flame_table_line(&String::from_utf8_lossy(&bytes)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clock_fallback_preserves_arguments_and_topic_ack() {
        let s = Settings { ntp: "pool.ntp.org".into(), ..Settings::default() };
        let mut c = tdl(&s).unwrap();
        c.args(["forumclone", "create", "-c", "123", "--title", "--ntp", "--apply"]);
        let next = with_clock(&c, "").unwrap();
        let args: Vec<_> = next.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(&args[4..], &["forumclone", "create", "-c", "123", "--title", "--ntp", "--apply"]);
        assert_eq!(parse_topic_confirmation(r#"Created topic 42 "Música""#), Some((42, "Música".into())));
        assert_eq!(parse_topic_confirmation(r#"Existing topic 1 "General""#), Some((1, "General".into())));
        assert!(parse_topic_confirmation(r#"Created topic -1 "bad""#).is_none());
        assert_eq!(clock_hosts(&s)[1], "");
        assert!(!retryable_read("AUTH_KEY_UNREGISTERED"));
    }
    #[test]
    fn catalog_download_counts_only_increasing_transferred_bytes() {
        let start = Instant::now();
        let limit = Duration::from_secs(60);
        let mut watch = DownloadWatch::new(start);
        let line = "Multimedia(2054978403):2190 -~ ...  0.0% [........] [0 B in 15m38.863s; 0 B/s]";
        assert_eq!(tdl_download_bytes(line), Some(0));
        assert_eq!(tdl_download_bytes("track 12.0% [1.50 MiB in 2s; 768 KiB/s]"), Some(1572864));
        assert_eq!(tdl_download_bytes("CPU: 0.00% Memory: 28 MB Goroutines: 47"), None);
        assert!(tdl_download_animation("CPU: 0.00% Memory: 28 MB Goroutines: 47"));
        assert!(tdl_download_animation("[................................] [15m39s]"));
        assert!(!tdl_download_animation("[ERROR] connection failed"));
        // Hundreds of zero-byte heartbeats do not extend the first-byte deadline.
        for second in 0..60 {
            watch.observe(tdl_download_bytes(line).unwrap(), 10_000_000, start + Duration::from_secs(second));
        }
        assert!(watch.timed_out(start + limit, limit).unwrap().contains("No first byte"));
        watch.observe(1572864, 10_000_000, start + Duration::from_secs(50));
        watch.observe(1572864, 10_000_000, start + Duration::from_secs(100));
        assert!(watch.timed_out(start + Duration::from_secs(109), limit).is_none());
        assert!(watch.timed_out(start + Duration::from_secs(110), limit).unwrap().contains("No download progress"));
        watch.observe(2_000_000, 10_000_000, start + Duration::from_secs(111));
        assert!(watch.timed_out(start + Duration::from_secs(150), limit).is_none());
        assert!(tdl_download_fatal("rpc error: FLOOD_WAIT_120"));
        assert!(tdl_download_fatal("SESSION_REVOKED"));
        assert!(!tdl_download_fatal("connection reset"));
    }

    #[cfg(any(windows, unix))]
    #[test]
    fn catalog_supervisor_stops_a_stalled_child() {
        #[cfg(windows)]
        let mut cmd = { let mut c = Command::new("cmd.exe"); c.args(["/d","/c","ping -n 20 127.0.0.1 >nul"]); c };
        #[cfg(unix)]
        let mut cmd = { let mut c = Command::new("sh"); c.args(["-c","sleep 20"]); c };
        let (tx, _rx) = mpsc::channel();
        let ctx = eframe::egui::Context::default();
        let error = catalog_download_once(&mut cmd, 1000, "#test", &tx, &ctx,
            &AtomicBool::new(false), Duration::from_millis(300)).unwrap_err();
        assert!(!error.fatal, "{error:?}");
        assert!(error.detail.contains("No first byte"), "{error:?}");
    }
    #[test]
    fn forumclone_progress_parser_matches_real_output() {
        assert_eq!(parse_progress("  100_6389.JPG: 86.1% (524288/609232 bytes)"), Some(("100_6389.JPG".into(), 524288, 609232)));
        assert_eq!(parse_confirmation(r#"Sent "100_6389.JPG" -> topic 1"#), Some("100_6389.JPG".into()));
        assert!(parse_progress("bad: 10% (900/2 bytes)").is_none());
    }
    #[test]
    fn folder_selection_recursion_is_explicit() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.mp3"), b"a").unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub").join("b.flac"), b"b").unwrap();
        assert_eq!(collect_files(&[dir.path().to_path_buf()], false).unwrap().len(), 1);
        assert_eq!(collect_files(&[dir.path().to_path_buf()], true).unwrap().len(), 2);
    }
    #[test]
    fn chunks_preserve_paths_and_order() {
        let files = (0..1000).map(|i| PathBuf::from(format!("D:/music/{i}-{}.flac", "x".repeat(90)))).collect::<Vec<_>>();
        let batches = upload_batches(&files);
        assert!(batches.len() > 1);
        assert_eq!(batches.into_iter().flatten().collect::<Vec<_>>(), files.iter().collect::<Vec<_>>());
    }
    #[test]
    fn csv_path_quotes_comma() {
        assert_eq!(csv_path(Path::new("a,b.mp3")), OsString::from("\"a,b.mp3\""));
        assert_eq!(csv_path(Path::new("Música.mp3")), OsString::from("Música.mp3"));
    }
}
