use crate::model::*;
use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::Sender;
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
    Done(Result<Outcome, String>),
}

pub fn start(work: Work, tx: Sender<Event>, ctx: eframe::egui::Context) {
    thread::spawn(move || {
        let result = execute(work, &tx, &ctx);
        let _ = tx.send(Event::Done(result));
        ctx.request_repaint();
    });
}

fn exe(program: &str) -> Result<Command, String> {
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
    c.args(["-n", &s.namespace]);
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

fn log(tx: &Sender<Event>, ctx: &eframe::egui::Context, message: impl Into<String>) {
    let _ = tx.send(Event::Log(message.into()));
    ctx.request_repaint();
}

fn streamed(c: &mut Command, tx: &Sender<Event>, ctx: &eframe::egui::Context) -> Result<(), String> {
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
                    Ok(_) => log(&tx, &ctx, String::from_utf8_lossy(&bytes).replace('\r', "\n")),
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

fn probe(s: &Settings, file: &Path) -> Result<serde_json::Value, String> {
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

fn execute(work: Work, tx: &Sender<Event>, ctx: &eframe::egui::Context) -> Result<Outcome, String> {
    match work {
        Work::Chats(s) => {
            let mut c = tdl(&s)?;
            c.args(["chat", "ls", "-o", "json"]);
            let stdout = checked(&mut c)?;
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
            streamed(&mut c, tx, ctx)?;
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
                    if files.is_empty() { return Err("Empty upload".into()); }
                    for file in files { ensure_file(file)?; }
                    // One TDL session process at a time; let that process manage its concurrency.
                    // Windows has a command line size limit. Chunk conservatively, without changing destinations.
                    for batch in upload_batches(files) {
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
                    format!("Sent {} file(s)", files.len())
                }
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
