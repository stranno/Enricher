use crate::model::*;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::Sender;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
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
}
pub enum Event {
    Log(String),
    Batch { total: u64 },
    Progress { name: String, current: u64, total: u64 },
    Confirmed { name: String },
    Done(Result<Outcome, String>),
}

pub fn start(work: Work, tx: Sender<Event>, ctx: eframe::egui::Context) -> Arc<AtomicBool> {
    let cancel = Arc::new(AtomicBool::new(false));
    let token = cancel.clone();
    thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute(work, &tx, &ctx, &token)))
            .unwrap_or_else(|_| Err("Worker stopped unexpectedly. Check results before retrying.".into()));
        let _ = tx.send(Event::Done(result));
        ctx.request_repaint();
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

fn tdl(s: &Settings) -> Result<Command, String> {
    let mut c = exe(&s.tdl)?;
    c.args(["-n", &s.namespace, "--reconnect-timeout"]).arg(format!("{}s", s.reconnect_secs));
    if !s.ntp.is_empty() { c.args(["--ntp", &s.ntp]); }
    if s.tdl_debug { c.arg("--debug"); }
    Ok(c)
}
fn target_args(c: &mut Command, target: &Destination) {
    c.arg("-c").arg(target.chat.to_string());
    if let Some(t) = target.topic { c.arg("--topic").arg(t.to_string()); }
}
fn transfer_args(c: &mut Command, s: &Settings) {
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
    ctx.request_repaint();
}

pub(crate) fn streamed(c: &mut Command, tx: &Sender<Event>, ctx: &eframe::egui::Context) -> Result<(), String> {
    let program = c.get_program().to_string_lossy().into_owned();
    log(tx, ctx, format!("\nRunning {program}\n"));
    let mut child = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
        .map_err(|e| format!("Cannot start {program}: {e}"))?;
    fn pump<R: Read + Send + 'static>(mut r: R, tx: Sender<Event>, ctx: eframe::egui::Context)
        -> thread::JoinHandle<()>
    {
        thread::spawn(move || {
            // Preserve multi-byte UTF-8 characters across reads, and keep progress updates visible.
            let mut reader = std::io::BufReader::new(&mut r);
            let mut bytes = Vec::new();
            use std::io::BufRead;
            loop {
                bytes.clear();
                match reader.read_until(b'\n', &mut bytes) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let decoded = String::from_utf8_lossy(&bytes).replace('\r', "\n");
                        for line in decoded.lines() {
                            if let Some((name, current, total)) = parse_progress(line) {
                                let _ = tx.send(Event::Progress { name, current, total });
                            }
                            if let Some(name) = parse_confirmation(line) {
                                let _ = tx.send(Event::Confirmed { name });
                            }
                        }
                        log(&tx, &ctx, decoded);
                    },
                }
            }
        })
    }
    let a = pump(child.stdout.take().ok_or("Missing stdout")?, tx.clone(), ctx.clone());
    let b = pump(child.stderr.take().ok_or("Missing stderr")?, tx.clone(), ctx.clone());
    let status = child.wait().map_err(|e| e.to_string());
    let _ = a.join();
    let _ = b.join();
    let status = status?;
    if status.success() { Ok(()) } else { Err(format!("{program} exited with {status}. See the activity log.")) }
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
fn csv_path(path: &Path) -> OsString {
    let x = path.to_string_lossy();
    if x.contains(',') || x.contains('"') || x.contains('\n') {
        format!("\"{}\"", x.replace('"', "\"\"")).into()
    } else { path.as_os_str().to_owned() }
}

fn convert(s: &Settings, file: &Path, folder: &Path, tx: &Sender<Event>, ctx: &eframe::egui::Context)
    -> Result<String, String>
{
    ensure_file(file)?;
    if !file.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("flac")) {
        return Err("This first conversion profile accepts FLAC sources only.".into());
    }
    fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    let stem = file.file_stem().ok_or("Missing file stem")?;
    // set_extension would replace a dotted song title, so append the extension instead.
    let mut name = stem.to_os_string();
    name.push(".mp3");
    let final_path = folder.join(name);
    if final_path.exists() { return Err(format!("Output exists; not overwritten: {}", final_path.display())); }
    let meta = probe(s, file)?;
    let audio = meta["streams"].as_array().and_then(|a| a.iter().find(|x| x["codec_type"] == "audio"))
        .ok_or("No audio stream")?;
    let rate = audio["sample_rate"].as_str().and_then(|r| r.parse::<u32>().ok()).unwrap_or(44100);
    let sample_rate = if rate % 44100 == 0 { 44100 } else { 48000 };
    let channels = if audio["channels"].as_u64() == Some(1) { "1" } else { "2" };
    let art = meta["streams"].as_array().is_some_and(|a| a.iter().any(|x| x["codec_type"] == "video" && x["disposition"]["attached_pic"] == 1));
    let temp = tempfile::tempdir_in(folder).map_err(|e| e.to_string())?;
    let wav = temp.path().join("decoded.wav");
    let raw = temp.path().join("encoded.mp3");
    let mut ff = exe(&s.ffmpeg)?;
    ff.args(["-nostdin", "-v", "warning", "-n", "-i"]).arg(file)
        .args(["-map", "0:a:0", "-vn", "-c:a", "pcm_s16le", "-ar", &sample_rate.to_string(), "-ac", channels]).arg(&wav);
    streamed(&mut ff, tx, ctx)?;
    let mut flame = exe(&s.flame)?;
    flame.args(["--cbr", "-b", &s.bitrate.to_string()]).arg(&wav).arg(&raw);
    streamed(&mut flame, tx, ctx)?;
    // Only the private staging file is overwritten; source and existing user outputs are untouched.
    let staged = tempfile::Builder::new().prefix(".enricher-").suffix(".mp3").tempfile_in(folder)
        .map_err(|e| e.to_string())?;
    let mut tag = exe(&s.ffmpeg)?;
    tag.args(["-nostdin", "-v", "warning", "-y", "-i"]).arg(&raw).arg("-i").arg(file)
        .args(["-map", "0:a:0", "-map_metadata", "1", "-c:a", "copy", "-id3v2_version", "3"]);
    if art {
        // Use the first attached artwork, not an actual video stream.
        if let Some(index) = meta["streams"].as_array().and_then(|a| a.iter().find(|x| x["codec_type"] == "video" && x["disposition"]["attached_pic"] == 1)).and_then(|x| x["index"].as_i64()) {
            tag.arg("-map").arg(format!("1:{index}")).args(["-c:v", "mjpeg", "-disposition:v", "attached_pic"]);
        }
    }
    tag.arg(staged.path());
    streamed(&mut tag, tx, ctx)?;
    let result = probe(s, staged.path())?;
    if !result["streams"].as_array().is_some_and(|a| a.iter().any(|v| v["codec_name"] == "mp3")) {
        return Err("Output validation failed: no MP3 stream".into());
    }
    // Close the staging file and install without replacing an existing target.
    staged.persist_noclobber(&final_path).map_err(|e| format!("Cannot install MP3: {}", e.error))?;
    Ok(format!("Created {}", final_path.display()))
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
            let mut export: Export = serde_json::from_slice(&fs::read(path).map_err(|e| e.to_string())?)
                .map_err(|e| format!("TDL export JSON: {e}"))?;
            export.messages.retain(|m| !m.file.is_empty() && m.id > 0);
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
            let detail = match &j.action {
                Action::Upload { files, to } => {
                    upload(s, files, to, tx, ctx)?;
                    format!("Sent {} file(s)", files.len())
                }
                Action::MusicUpload { file, to } => {
                    let count = music_upload(s, file, to, tx, ctx)?;
                    format!("Sent {} music variant(s) for {}", count, filename(file))
                }
                Action::FolderUpload { roots, to, recursive, music } => {
                    let files = collect_files(roots, *recursive)?;
                    let files = if *music { music_sources(files) } else { files };
                    let total = files.len();
                    if total == 0 { return Err("No files found in selected directories".into()); }
                    log(tx, ctx, format!("Resolved directory selection: {total} file(s)\n"));
                    let mut raw = Vec::new();
                    let mut count = 0usize;
                    for file in files {
                        if *music && is_music(&file) {
                            if !raw.is_empty() {
                                upload(s, &raw, to, tx, ctx)?;
                                count += raw.len();
                                raw.clear();
                            }
                            count += music_upload(s, &file, to, tx, ctx)?;
                        } else { raw.push(file); }
                    }
                    if !raw.is_empty() {
                        upload(s, &raw, to, tx, ctx)?;
                        count += raw.len();
                    }
                    format!("Sent {count} file(s) from {total} sources")
                }
                Action::FolderTopics { root, to, recursive } => {
                    if !root.is_dir() { return Err("Folder no longer exists".into()); }
                    let mut c = tdl(s)?;
                    c.args(["forumclone", "upload", "-c"]).arg(to.chat.to_string()).arg("-p").arg(root)
                        .args(["--folders-as-topics", "--split-size"]).arg(s.split_size.to_string());
                    if !recursive { c.arg("--no-recursive"); }
                    transfer_args(&mut c, s);
                    c.arg("--apply");
                    streamed(&mut c, tx, ctx)?;
                    "Folder-to-topic upload completed (original files)".into()
                }
                Action::Enrich { file, folder } => crate::music::export(s, file, folder, tx, ctx)?,
                Action::Download { export, folder, .. } => {
                    if export.messages.is_empty() { return Err("Empty download".into()); }
                    fs::create_dir_all(folder).map_err(|e| e.to_string())?;
                    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
                    let path = dir.path().join("selection.json");
                    fs::write(&path, serde_json::to_vec(export).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
                    let mut c = tdl(s)?;
                    c.arg("dl").arg("-f").arg(&path).arg("-d").arg(folder);
                    transfer_args(&mut c, s);
                    streamed(&mut c, tx, ctx)?;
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
                    streamed(&mut c, tx, ctx)?;
                    "ForumClone forward completed".into()
                }
            };
            Ok(Outcome::Job { id: j.id, detail })
        }
    }
}

fn upload(s: &Settings, files: &[PathBuf], to: &Destination, tx: &Sender<Event>, ctx: &eframe::egui::Context) -> Result<(), String> {
    if files.is_empty() { return Err("Empty upload".into()); }
    for file in files { ensure_file(file)?; }
    for batch in upload_batches(files) {
        let total = batch.iter().filter_map(|p| fs::metadata(p).ok()).map(|m| m.len()).sum();
        // Repeated basenames cannot be safely aggregated by the human-readable progress lines.
        let unique: std::collections::BTreeSet<_> = batch.iter().map(|p| filename(p).to_lowercase()).collect();
        let _ = tx.send(Event::Batch { total: if unique.len() == batch.len() { total } else { 0 } });
        let mut c = tdl(s)?;
        if s.use_forumclone {
            c.args(["forumclone", "upload"]);
            target_args(&mut c, to);
            transfer_args(&mut c, s);
            c.arg("--split-size").arg(s.split_size.to_string()).arg("--apply");
            for file in batch { c.arg("-p").arg(file); }
        } else {
            c.arg("up");
            target_args(&mut c, to);
            transfer_args(&mut c, s);
            for file in batch { c.arg("-p").arg(csv_path(file)); }
        }
        streamed(&mut c, tx, ctx)?;
    }
    Ok(())
}

fn music_upload(s: &Settings, file: &Path, to: &Destination, tx: &Sender<Event>, ctx: &eframe::egui::Context) -> Result<usize, String> {
    let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
    // Prepare and validate the entire pair before the first byte is uploaded.
    let files = crate::music::prepare(s, file, tmp.path(), tx, ctx)?;
    upload(s, &files, to, tx, ctx)?;
    Ok(files.len())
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

fn collect_files(roots: &[PathBuf], recursive: bool) -> Result<Vec<PathBuf>, String> {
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
    let rest = line.trim().strip_prefix("Sent \"")?;
    let (name, _) = rest.rsplit_once("\" -> ")?;
    Some(name.to_owned())
}

fn connection_error(error: &str) -> String {
    if error.contains("retry limit reached") || error.contains("initConnection") {
        format!("Telegram MTProto connection failed. Check Windows date/time, NTP, connectivity and namespace.\n{error}")
    } else { error.to_owned() }
}

// Only read-only TDL operations use this cancellable watchdog. Never kill a write process
// automatically, since Telegram may have accepted files before the process acknowledges them.
fn query(c: &mut Command, s: &Settings, tx: &Sender<Event>, ctx: &eframe::egui::Context,
    cancel: &AtomicBool, capture_json: bool) -> Result<Vec<u8>, String>
{
    log(tx, ctx, format!("Reading Telegram · session {} · NTP {} · timeout {}s\n",
        s.namespace, if s.ntp.is_empty() { "system clock" } else { &s.ntp }, s.query_secs));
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

fn upload_batches(files: &[PathBuf]) -> Vec<&[PathBuf]> {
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
mod tests {
    use super::*;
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
