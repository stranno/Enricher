//! Replay catalogue v1. The source of truth is the confirmed server message ID,
//! not a local basename, topic name, or a TDLib file ID that changes per device.
use crate::{model::*, music, worker::{self, Event}};
use base64::{engine::general_purpose::STANDARD, Engine};
use eframe::egui;
use flate2::{write::GzEncoder, Compression};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{mpsc::Sender, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::thread;

pub const MARKER: &str = "ReplayCatalogV1";
const MAX_ROWS: usize = 128;
const MAX_JSON: usize = 8 * 1024 * 1024;
const MAX_IMAGE: usize = 512 * 1024;
const MAX_EXPORT: u64 = 256 * 1024 * 1024;
const MAX_SCAN_FILE: u64 = 512 * 1024 * 1024;
const SCAN_ATTEMPTS: usize = 3;
const MAX_CONSECUTIVE_DOWNLOAD_FAILURES: usize = 3;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteReceipt {
    pub peer: String,
    pub chat: i64,
    pub topic: i64,
    pub message: i64,
    pub file: String,
    pub bytes: u64,
    #[serde(default)]
    pub document: i64,
}
impl RemoteReceipt {
    pub fn valid(&self, to: &Destination) -> bool {
        self.peer == "channel" && self.chat > 0 && self.chat == to.chat
            && self.topic >= 0 && self.topic == to.topic.unwrap_or(0)
            && (1..=i32::MAX as i64).contains(&self.message) && self.bytes > 0
            && !self.file.is_empty() && self.file.len() <= 4096
    }
}
pub fn parse_receipt(line: &str) -> Option<RemoteReceipt> {
    serde_json::from_str(line.strip_prefix("ReplayReceiptV1 ")?).ok()
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Entry {
    message: i64,
    // Keep 64-bit MTProto document IDs as decimal strings for JSON clients.
    #[serde(skip_serializing_if = "Option::is_none")]
    document: Option<String>,
    file: String,
    bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    recording_id: Option<String>,
    duration_ms: u64,
    codec: String,
    sample_rate: u64,
    channels: u64,
    bitrate: u64,
    tags: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    artwork: Option<String>,
    // False means Replay should retain its native metadata fallback.
    embedded_art_complete: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Scope {
    peer: String,
    chat: i64,
    topic: i64,
}
#[derive(Serialize)]
struct Payload<'a> {
    schema: &'static str,
    version: u8,
    source: Scope,
    entries: &'a [Entry],
    artwork: &'a BTreeMap<String, String>,
}
struct Pending {
    entry: Entry,
    hash: String,
}
fn hash(data: &[u8]) -> String { format!("{:x}", Sha256::digest(data)) }
fn now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() }
fn active(stop: &AtomicBool) -> Result<(), String> {
    if stop.load(Ordering::Relaxed) { Err("Replay catalog operation paused; completed records retained".into()) } else { Ok(()) }
}
fn db_err(e: rusqlite::Error) -> String { format!("Replay catalog database: {e}") }

struct Catalog { db: Connection }
impl Catalog {
    fn open() -> Result<Self, String> {
        let path = data_root().join("replay-catalog.sqlite3");
        fs::create_dir_all(path.parent().ok_or("Missing application data directory")?).map_err(|e| e.to_string())?;
        Self::at(&path)
    }
    fn at(path: &Path) -> Result<Self, String> {
        let db = Connection::open(path).map_err(db_err)?;
        db.busy_timeout(std::time::Duration::from_secs(5)).map_err(db_err)?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS entries(namespace TEXT NOT NULL, chat INTEGER NOT NULL, topic INTEGER NOT NULL, message INTEGER NOT NULL,
                document TEXT, bytes INTEGER NOT NULL, filename TEXT NOT NULL, body TEXT NOT NULL, digest TEXT NOT NULL,
                published TEXT NOT NULL DEFAULT '', artwork TEXT, PRIMARY KEY(namespace,chat,message));
            CREATE INDEX IF NOT EXISTS source_entries ON entries(namespace,chat,topic,message);
            CREATE TABLE IF NOT EXISTS artwork(hash TEXT PRIMARY KEY, jpeg BLOB NOT NULL);
            CREATE TABLE IF NOT EXISTS checkpoints(namespace TEXT NOT NULL, chat INTEGER NOT NULL, topic INTEGER NOT NULL, high INTEGER NOT NULL,
                PRIMARY KEY(namespace,chat,topic));
            CREATE TABLE IF NOT EXISTS deferred(namespace TEXT NOT NULL, chat INTEGER NOT NULL, topic INTEGER NOT NULL, message INTEGER NOT NULL,
                filename TEXT NOT NULL, reason TEXT NOT NULL, updated INTEGER NOT NULL, PRIMARY KEY(namespace,chat,topic,message));
            CREATE TABLE IF NOT EXISTS outbox(namespace TEXT NOT NULL, chat INTEGER NOT NULL, topic INTEGER NOT NULL,
                digest TEXT NOT NULL, payload BLOB NOT NULL, created INTEGER NOT NULL, PRIMARY KEY(namespace,chat,topic));").map_err(db_err)?;
        Ok(Self { db })
    }
    fn put(&mut self, ns: &str, r: &RemoteReceipt, entry: &Entry, art: Option<&[u8]>) -> Result<(), String> {
        if entry.bytes > i64::MAX as u64 { return Err("File size out of range".into()); }
        let body = serde_json::to_string(entry).map_err(|e| e.to_string())?;
        let digest = hash(body.as_bytes());
        let tx = self.db.transaction().map_err(db_err)?;
        if let (Some(key), Some(jpeg)) = (&entry.artwork, art) {
            if hash(jpeg) != *key { return Err("Artwork hash mismatch".into()); }
            tx.execute("INSERT OR IGNORE INTO artwork(hash,jpeg) VALUES(?1,?2)", params![key,jpeg]).map_err(db_err)?;
        }
        tx.execute("INSERT INTO entries(namespace,chat,topic,message,document,bytes,filename,body,digest,artwork)
          VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
          ON CONFLICT(namespace,chat,message) DO UPDATE SET topic=excluded.topic,document=excluded.document,
          bytes=excluded.bytes,filename=excluded.filename,body=excluded.body,digest=excluded.digest,artwork=excluded.artwork",
          params![ns,r.chat,r.topic,r.message,entry.document,entry.bytes as i64,entry.file,body,digest,entry.artwork]).map_err(db_err)?;
        tx.execute("DELETE FROM deferred WHERE namespace=?1 AND chat=?2 AND topic=?3 AND message=?4",
            params![ns,r.chat,r.topic,r.message]).map_err(db_err)?;
        tx.commit().map_err(db_err)
    }
    fn same_document(&self, ns: &str, r: &RemoteReceipt) -> Result<bool, String> {
        if r.document == 0 { return Ok(false); }
        let found: Option<i64> = self.db.query_row("SELECT 1 FROM entries WHERE namespace=?1 AND chat=?2 AND topic=?3 AND message=?4 AND document=?5 AND bytes=?6 AND filename=?7",
            params![ns,r.chat,r.topic,r.message,r.document.to_string(),r.bytes as i64,r.file], |row| row.get(0)).optional().map_err(db_err)?;
        Ok(found.is_some())
    }
    fn high(&self, ns: &str, source: &Destination) -> Result<i64, String> {
        Ok(self.db.query_row("SELECT high FROM checkpoints WHERE namespace=?1 AND chat=?2 AND topic=?3",
            params![ns,source.chat,source.topic.unwrap_or(0)], |r| r.get(0)).optional().map_err(db_err)?.unwrap_or(0))
    }
    fn set_high(&self, ns: &str, source: &Destination, high: i64) -> Result<(), String> {
        self.db.execute("INSERT INTO checkpoints(namespace,chat,topic,high) VALUES(?1,?2,?3,?4)
            ON CONFLICT(namespace,chat,topic) DO UPDATE SET high=max(high,excluded.high)",
            params![ns,source.chat,source.topic.unwrap_or(0),high]).map_err(db_err)?;
        Ok(())
    }
    fn defer(&self, ns: &str, source: &Destination, message: i64, filename: &str, reason: &str) -> Result<(), String> {
        let reason: String = reason.chars().take(1000).collect();
        self.db.execute("INSERT INTO deferred(namespace,chat,topic,message,filename,reason,updated) VALUES(?1,?2,?3,?4,?5,?6,?7)
            ON CONFLICT(namespace,chat,topic,message) DO UPDATE SET filename=excluded.filename,reason=excluded.reason,updated=excluded.updated",
            params![ns,source.chat,source.topic.unwrap_or(0),message,filename,reason,now() as i64]).map_err(db_err)?;
        Ok(())
    }
    fn clear_deferred(&self, ns: &str, source: &Destination, message: i64) -> Result<(), String> {
        self.db.execute("DELETE FROM deferred WHERE namespace=?1 AND chat=?2 AND topic=?3 AND message=?4",
            params![ns,source.chat,source.topic.unwrap_or(0),message]).map_err(db_err)?;
        Ok(())
    }
    fn deferred_count(&self, ns: &str, source: &Destination) -> Result<u64, String> {
        self.db.query_row("SELECT count(*) FROM deferred WHERE namespace=?1 AND chat=?2 AND topic=?3",
            params![ns,source.chat,source.topic.unwrap_or(0)], |r| r.get::<_,i64>(0)).map(|n| n as u64).map_err(db_err)
    }
    fn scan_low(&self, ns: &str, source: &Destination) -> Result<i64, String> {
        let next = self.high(ns,source)?.saturating_add(1);
        let oldest: Option<i64> = self.db.query_row("SELECT min(message) FROM deferred WHERE namespace=?1 AND chat=?2 AND topic=?3",
            params![ns,source.chat,source.topic.unwrap_or(0)], |r| r.get(0)).map_err(db_err)?;
        // A selected scan or full verification can defer an older message
        // below the current high-water mark. Never lose that pending ID.
        Ok(oldest.map_or(next, |id| id.min(next)))
    }
    fn pending(&self, ns: &str, source: &Destination) -> Result<Vec<Pending>, String> {
        let mut stmt = self.db.prepare("SELECT body,digest FROM entries WHERE namespace=?1 AND chat=?2 AND topic=?3 AND digest<>published ORDER BY message LIMIT 128").map_err(db_err)?;
        let rows = stmt.query_map(params![ns,source.chat,source.topic.unwrap_or(0)], |row| Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?))).map_err(db_err)?;
        rows.map(|row| {
            let (body,hash) = row.map_err(db_err)?;
            let entry = serde_json::from_str(&body).map_err(|e| format!("Invalid stored catalog entry: {e}"))?;
            Ok(Pending { entry, hash })
        }).collect()
    }
    fn image(&self, hash: &str) -> Result<Vec<u8>, String> {
        let bytes: Vec<u8> = self.db.query_row("SELECT jpeg FROM artwork WHERE hash=?1", [hash], |r| r.get(0)).map_err(db_err)?;
        if bytes.len() > MAX_IMAGE || crate::catalog::hash(&bytes) != hash { return Err("Invalid stored artwork".into()); }
        Ok(bytes)
    }
    fn outbox(&self, ns:&str, dest:&Destination)->Result<Option<(String,Vec<u8>,u64)>,String> {
        self.db.query_row("SELECT digest,payload,created FROM outbox WHERE namespace=?1 AND chat=?2 AND topic=?3",
            params![ns,dest.chat,dest.topic.unwrap_or(0)],|r|Ok((r.get(0)?,r.get(1)?,r.get::<_,i64>(2)? as u64))).optional().map_err(db_err)
    }
    fn save_outbox(&self,ns:&str,dest:&Destination,digest:&str,json:&[u8],created:u64)->Result<(),String> {
        self.db.execute("INSERT INTO outbox(namespace,chat,topic,digest,payload,created) VALUES(?1,?2,?3,?4,?5,?6)",
            params![ns,dest.chat,dest.topic.unwrap_or(0),digest,json,created as i64]).map_err(db_err)?;
        Ok(())
    }
    fn mark_published(&mut self, ns: &str, dest: &Destination, rows: &[Pending]) -> Result<(), String> {
        let tx = self.db.transaction().map_err(db_err)?;
        for r in rows {
            tx.execute("UPDATE entries SET published=?1 WHERE namespace=?2 AND chat=?3 AND topic=?4 AND message=?5 AND digest=?1",
                params![r.hash,ns,dest.chat,dest.topic.unwrap_or(0),r.entry.message]).map_err(db_err)?;
        }
        tx.execute("DELETE FROM outbox WHERE namespace=?1 AND chat=?2 AND topic=?3",params![ns,dest.chat,dest.topic.unwrap_or(0)]).map_err(db_err)?;
        tx.commit().map_err(db_err)
    }
}

pub fn audio_name(name: &str) -> bool {
    Path::new(name).extension().and_then(|e| e.to_str()).is_some_and(|ext|
        ["flac","mp3","ogg","opus","oga","m4a","aac","wav","aiff","aif","alac","ape","wma","mka","mp2"].iter().any(|e| ext.eq_ignore_ascii_case(e)))
}
fn valid_id(id: &str) -> bool {
    id.len() == 71 && id.starts_with("sha256:") && id[7..].bytes().all(|b| b.is_ascii_hexdigit())
}
fn integer(v: &serde_json::Value) -> u64 {
    v.as_u64().or_else(|| v.as_str()?.parse().ok()).unwrap_or(0)
}
fn selected_tags(meta: &serde_json::Value) -> BTreeMap<String,String> {
    // Whitelist only library metadata. No file paths, user account/session data,
    // arbitrary comments, URLs or unrelated vendor metadata.
    let mut tags = music::read_tags(meta);
    let allowed = ["title","artist","album","album_artist","genre","track","disc","date",
        "musicbrainz_trackid","musicbrainz_albumid","musicbrainz_releasegroupid","lyrics",
        "replaygain_track_gain","replaygain_track_peak","replaygain_album_gain","replaygain_album_peak"];
    tags.retain(|k,v| allowed.contains(&k.as_str()) && !v.trim().is_empty()
        && v.len() <= if k == "lyrics" { 256 * 1024 } else { 4096 });
    tags
}
fn cover(s: &Settings, file: &Path, meta: &serde_json::Value, tx: &Sender<Event>, ctx: &egui::Context) -> (Option<Vec<u8>>, bool) {
    let Some(index) = music::art_index(meta) else { return (None,true); };
    let result = (|| -> Result<Vec<u8>,String> {
        let work = tempfile::tempdir().map_err(|e| e.to_string())?;
        let path = work.path().join("cover.jpg");
        // Attached art only; never decode the audio. Bound image dimensions and size.
        let mut cmd = worker::exe(&s.ffmpeg)?;
        cmd.args(["-nostdin","-v","error","-n","-i"]).arg(file)
            .args(["-map",&format!("0:{index}"),"-an","-frames:v","1","-vf",
                "scale=600:600:force_original_aspect_ratio=decrease","-c:v","mjpeg","-q:v","4","-update","1"]).arg(&path);
        let out = cmd.output().map_err(|e| e.to_string())?;
        if !out.status.success() { return Err("FFmpeg artwork extraction failed".into()); }
        let n = fs::metadata(&path).map_err(|e| e.to_string())?.len();
        if n == 0 || n > MAX_IMAGE as u64 { return Err("Artwork exceeded catalog limit".into()); }
        let jpeg = fs::read(&path).map_err(|e| e.to_string())?;
        if !jpeg.starts_with(&[0xff,0xd8,0xff]) { return Err("Invalid JPEG artwork".into()); }
        Ok(jpeg)
    })();
    match result {
        Ok(bytes) => (Some(bytes),true),
        Err(e) => { worker::log(tx,ctx,format!("Replay catalog artwork deferred for {}: {e}\n",filename(file))); (None,false) }
    }
}
fn entry(s: &Settings, r: &RemoteReceipt, path: &Path, shared: Option<&str>, tx: &Sender<Event>, ctx: &egui::Context) -> Result<(Entry,Option<Vec<u8>>),String> {
    if fs::metadata(path).map_err(|e| e.to_string())?.len() != r.bytes { return Err("Catalog source size does not match acknowledged document".into()); }
    let meta = worker::probe(s,path)?;
    let audio = music::audio_stream(&meta)?;
    if meta["streams"].as_array().is_some_and(|v| v.iter().any(|x| x["codec_type"] == "video" && x["disposition"]["attached_pic"] != 1)) {
        return Err("Catalog scan only accepts audio recordings, not video".into());
    }
    let all = music::read_tags(&meta);
    let mut rid = shared.filter(|v| valid_id(v)).or_else(|| all.get("replay_recording_id").map(String::as_str).filter(|v| valid_id(v))).map(str::to_ascii_lowercase);
    // Conversion-only preserves the original FLAC, so an offline scan can
    // reconstruct its exact identity from the unchanged FLAC bytes.
    if rid.is_none() && audio["codec_name"] == "flac" {
        rid = Some(music::recording_id(path, &all)?);
    }
    let tags = selected_tags(&meta);
    let (image, embedded_art_complete) = cover(s,path,&meta,tx,ctx);
    let artwork = image.as_ref().map(|b| hash(b));
    let duration_ms = music::duration(&meta).map(|d| (d*1000.0).round() as u64).unwrap_or(0);
    let bitrate = integer(&audio["bit_rate"]);
    Ok((Entry {
        message:r.message, document:(r.document != 0).then(|| r.document.to_string()), file:r.file.clone(), bytes:r.bytes,
        recording_id:rid, duration_ms, codec:audio["codec_name"].as_str().unwrap_or("").to_owned(),
        sample_rate:integer(&audio["sample_rate"]), channels:integer(&audio["channels"]),
        bitrate:if bitrate > 0 { bitrate } else { integer(&meta["format"]["bit_rate"]) }, tags, artwork, embedded_art_complete,
    },image))
}

/// Called only after ForumClone acknowledges the actual server messages; every
/// staged variant is independently associated, not grouped by filename matching.
pub fn stage_uploads(s: &Settings, to: &Destination, variants: &[(PathBuf, RemoteReceipt)], source: &Path, pair: bool,
    tx: &Sender<Event>, ctx: &egui::Context) -> Result<usize,String> {
    if variants.is_empty() { return Ok(0); }
    let mut db = Catalog::open()?;
    // The enriched MP3/FLAC contains the shared id; for conversion-only the
    // generated MP3 now contains it, even though the original FLAC stays intact.
    let mut shared = None;
    if pair {
        for (path, _) in variants {
            if !path.is_file() { continue; }
            if let Ok(meta) = worker::probe(s,path) {
                if let Some(id) = music::read_tags(&meta).get("replay_recording_id").filter(|id| valid_id(id)) {
                    shared = Some(id.to_ascii_lowercase()); break;
                }
            }
        }
        if shared.is_none() && source.is_file() {
            shared = Some(music::recording_id(source,&music::read_tags(&worker::probe(s,source)?))?);
        }
    }
    let mut count=0;
    for (path, r) in variants {
        if !r.valid(to) || !audio_name(&r.file) { continue; }
        if !path.is_file() { continue; } // already cleaned by an earlier completed checkpoint
        let (row, image) = entry(s,r,path,shared.as_deref(),tx,ctx)?;
        db.put(&s.namespace,r,&row,image.as_deref())?;
        count+=1;
    }
    Ok(count)
}

fn raw_number(v: &serde_json::Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str()?.parse().ok())
}
fn raw_receipt(m: &RemoteFile, source: &Destination) -> Option<RemoteReceipt> {
    if !audio_name(&m.file) { return None; }
    // TDL --raw is the Go JSON representation of tg.Message. Do not copy
    // the raw object (it contains access hashes and file references) into catalogues.
    let raw = m.other.get("raw")?;
    if raw_number(&raw["ID"])? != m.id { return None; }
    let peer = &raw["PeerID"];
    if raw_number(&peer["ChannelID"])? != source.chat { return None; }
    let doc = &raw["Media"]["Document"];
    let document = raw_number(&doc["ID"])?;
    if document == 0 { return None; }
    let bytes = u64::try_from(raw_number(&doc["Size"])?).ok()?;
    let r = RemoteReceipt { peer:"channel".into(), chat:source.chat, topic:source.topic.unwrap_or(0),
        message:m.id, document, file:m.file.clone(), bytes };
    r.valid(source).then_some(r)
}
fn fetch_export(s: &Settings, source: &Destination, low: i64, high: i64, tx: &Sender<Event>, ctx: &egui::Context, stop: &AtomicBool) -> Result<Export,String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let path = dir.path().join("raw.json");
    let mut cmd = worker::tdl(s)?;
    cmd.args(["chat","export","-T","id","-i",&format!("{low},{high}"),"--raw","-o"]).arg(&path);
    worker::target_args(&mut cmd,source);
    worker::query(&mut cmd,s,tx,ctx,stop,false)?;
    if fs::metadata(&path).map_err(|e| e.to_string())?.len() > MAX_EXPORT { return Err("Export exceeds 256 MiB; scan a smaller topic or selected range".into()); }
    let export: Export = serde_json::from_reader(BufReader::new(fs::File::open(&path).map_err(|e| e.to_string())?)).map_err(|e| format!("TDL raw export: {e}"))?;
    if export.id != source.chat { return Err("Export chat ID does not match the selected source".into()); }
    Ok(export)
}
// TDL's JSON parser silently skips entries with no type or with a type other
// than "message". A file and positive ID alone are not a download request.
fn download_spec(r: &RemoteReceipt) -> Export {
    Export {
        id: r.chat,
        messages: vec![RemoteFile {
            id: r.message,
            file: r.file.clone(),
            other: BTreeMap::from([("type".into(), serde_json::Value::String("message".into()))]),
        }],
    }
}

const DOWNLOAD_NAME: &str = "replay-audio";

fn completed_download(out: &Path, expected_bytes: u64) -> Result<PathBuf,String> {
    let paths = fs::read_dir(out).map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>,_>>().map_err(|e| e.to_string())?;
    if paths.is_empty() {
        return Err("TDL exited successfully but produced no file; the message may have been skipped or deleted. Check its availability in Telegram.".into());
    }
    if paths.len() != 1 {
        return Err(format!("TDL produced {} directory entries; expected exactly one completed audio file", paths.len()));
    }
    // TDL first writes a .tmp file and renames it after success. Never accept
    // a leftover temporary file (even one with the correct byte count).
    let path=paths[0].path();
    if paths[0].file_name().as_os_str() != std::ffi::OsStr::new(DOWNLOAD_NAME) ||
        !paths[0].file_type().map_err(|e| e.to_string())?.is_file() {
        return Err("TDL did not finalize the expected audio file (unexpected name, temporary file or directory)".into());
    }
    let bytes=fs::metadata(&path).map_err(|e| e.to_string())?.len();
    if bytes != expected_bytes {
        return Err(format!("Downloaded size differs from Telegram document: expected {expected_bytes} bytes, got {bytes}"));
    }
    Ok(path)
}

fn download_one(s: &Settings, r: &RemoteReceipt, tx: &Sender<Event>, ctx: &egui::Context, stop: &AtomicBool)
    -> Result<(tempfile::TempDir,PathBuf),worker::CatalogDownloadError>
{
    use worker::CatalogDownloadError as Error;
    let dir = tempfile::tempdir().map_err(|e| Error::fatal(e.to_string()))?;
    let out = dir.path().join("audio");
    fs::create_dir(&out).map_err(|e| Error::fatal(e.to_string()))?;
    let spec = dir.path().join("download.json");
    // TDL selects by exact chat/message ID; the remote filename is never used as a path.
    fs::write(&spec,serde_json::to_vec(&download_spec(r)).map_err(|e| Error::fatal(e.to_string()))?)
        .map_err(|e| Error::fatal(e.to_string()))?;
    let mut cmd=worker::tdl(s).map_err(Error::fatal)?;
    cmd.args(["dl","-f"]).arg(&spec).arg("-d").arg(&out).args(["--template",DOWNLOAD_NAME,"--restart"]);
    worker::transfer_args(&mut cmd,s);
    worker::log(tx,ctx,format!("Replay catalog: downloading #{} · {} · {}\n",r.message,r.file,crate::model::bytes(r.bytes)));
    worker::catalog_download(s,&cmd,r.bytes,&format!("#{}",r.message),tx,ctx,stop)?;
    let file=completed_download(&out,r.bytes).map_err(Error::retryable)?;
    Ok((dir,file))
}

#[derive(Default)]
struct ScanStats {
    total: usize, done: usize, cached: usize, skipped: usize, deferred: usize,
    attempts: usize, retries: usize, downloaded: u64,
}
impl ScanStats {
    fn processed(&self) -> usize { self.done + self.cached + self.skipped + self.deferred }
    fn text(&self, started: Instant) -> String {
        format!("Replay catalog: {}/{} checked · {} new/updated · {} unchanged · {} deferred · {} too large · {} attempts / {} retries · {} verified audio · {}s elapsed",
            self.processed(),self.total,self.done,self.cached,self.deferred,self.skipped,
            self.attempts,self.retries,crate::model::bytes(self.downloaded),started.elapsed().as_secs())
    }
    fn update(&self, started: Instant, tx: &Sender<Event>, ctx: &egui::Context) {
        let _ = tx.send(Event::CatalogProgress { processed: self.processed(), total: self.total, detail: self.text(started) });
        crate::perf::background_notification(ctx);
    }
}

fn download_with_retries(s: &Settings, r: &RemoteReceipt, stats: &mut ScanStats, started: Instant,
    tx: &Sender<Event>, ctx: &egui::Context, stop: &AtomicBool)
    -> Result<(tempfile::TempDir,PathBuf),worker::CatalogDownloadError>
{
    use worker::CatalogDownloadError as Error;
    for attempt in 0..SCAN_ATTEMPTS {
        active(stop).map_err(Error::fatal)?;
        if attempt>0 {
            let delay = 2 * attempt as u64;
            worker::log(tx,ctx,format!("Retrying catalog #{} ({}/{SCAN_ATTEMPTS}) in {delay}s\n",r.message,attempt+1));
            for _ in 0..delay*10 {
                active(stop).map_err(Error::fatal)?;
                thread::sleep(Duration::from_millis(100));
            }
            stats.retries+=1;
        }
        stats.attempts+=1;
        stats.update(started,tx,ctx);
        match download_one(s,r,tx,ctx,stop) {
            Ok(value)=>{ stats.downloaded=stats.downloaded.saturating_add(r.bytes); return Ok(value); },
            Err(e) if !e.fatal && attempt+1<SCAN_ATTEMPTS => {
                worker::log(tx,ctx,format!("Catalog #{} attempt {}/{SCAN_ATTEMPTS} failed: {}\n",r.message,attempt+1,e.detail));
            }
            Err(e)=>return Err(e),
        }
    }
    unreachable!()
}

pub fn scan(s: &Settings, from: &Destination, selected: &[i64], full: bool, tx: &Sender<Event>, ctx: &egui::Context, stop: &AtomicBool) -> Result<String,String> {
    if from.pending_title.is_some() || from.chat <= 0 { return Err("Choose an existing channel or forum topic".into()); }
    let mut db=Catalog::open()?;
    let selected:BTreeSet<i64>=selected.iter().copied().filter(|id| *id>0).collect();
    let (low,high) = if selected.is_empty() {
        (if full { 0 } else { db.scan_low(&s.namespace,from)? },i32::MAX as i64)
    } else { (*selected.first().unwrap(),*selected.last().unwrap()) };
    if low>high { return Ok("No new catalog messages".into()); }
    let started=Instant::now();
    let export = fetch_export(s,from,low,high,tx,ctx,stop)?;
    let checkpoint=export.messages.iter().map(|m|m.id).max().unwrap_or(low.saturating_sub(1));
    let mut media:Vec<_>=export.messages.into_iter().filter(|m|
        m.id>0 && (selected.is_empty() || selected.contains(&m.id)) && audio_name(&m.file)).collect();
    media.sort_by_key(|m| m.id);
    let mut stats=ScanStats { total:media.len(), ..Default::default() };
    let mut consecutive_download_failures=0;
    stats.update(started,tx,ctx);
    worker::log(tx,ctx,format!("Replay catalog: {} eligible audio messages in selected source; {} previously deferred\n", stats.total, db.deferred_count(&s.namespace,from)?));
    // Successful rows are committed independently. Failures are retained by
    // exact source/message ID, so a later incremental scan can revisit them.
    let result=(||->Result<(),String>{
        for m in media {
            active(stop)?;
            let Some(r)=raw_receipt(&m,from) else {
                db.defer(&s.namespace,from,m.id,&m.file,"Cannot verify channel/document")?;
                stats.deferred+=1;
                worker::log(tx,ctx,format!("Replay catalog: cannot verify channel/document for #{}; deferred\n",m.id));
                stats.update(started,tx,ctx);
                continue;
            };
            if r.bytes>MAX_SCAN_FILE {
                stats.skipped+=1;
                db.clear_deferred(&s.namespace,from,r.message)?;
                worker::log(tx,ctx,format!("Replay catalog: #{} exceeds 512 MiB scan limit\n",r.message));
                stats.update(started,tx,ctx);
                continue;
            }
            if db.same_document(&s.namespace,&r)? {
                db.clear_deferred(&s.namespace,from,r.message)?;
                stats.cached+=1;
                // Cached checks need no individual log lines.
                if stats.processed()%25==0 || stats.processed()==stats.total { stats.update(started,tx,ctx); }
                continue;
            }
            let (_dir,path)=match download_with_retries(s,&r,&mut stats,started,tx,ctx,stop) {
                Ok(value)=>{ consecutive_download_failures=0; value },
                Err(e)=>{
                    active(stop)?;
                    db.defer(&s.namespace,from,r.message,&r.file,&e.detail)?;
                    stats.deferred+=1;
                    consecutive_download_failures+=1;
                    worker::log(tx,ctx,format!("Replay catalog: #{} deferred · {}: {}\n",r.message,r.file,e.detail));
                    stats.update(started,tx,ctx);
                    if e.fatal { return Err(e.detail); }
                    if consecutive_download_failures>=MAX_CONSECUTIVE_DOWNLOAD_FAILURES {
                        return Err("Three consecutive audio downloads failed after retries; scan paused to avoid hammering an unavailable connection. Retry later.".into());
                    }
                    continue;
                }
            };
            active(stop)?;
            match entry(s,&r,&path,None,tx,ctx) {
                Ok((row,art))=>{
                    // A storage error is not an individual audio error: stop the
                    // scan rather than lose metadata or advance the checkpoint.
                    db.put(&s.namespace,&r,&row,art.as_deref())?;
                    stats.done+=1;
                    worker::log(tx,ctx,format!("Replay catalog: #{} indexed · {}\n",r.message,r.file));
                },
                Err(e)=>{
                    active(stop)?;
                    db.defer(&s.namespace,from,r.message,&r.file,&e)?;
                    stats.deferred+=1;
                    worker::log(tx,ctx,format!("Replay catalog: #{} analysis deferred: {e}\n",r.message));
                }
            }
            stats.update(started,tx,ctx);
        }
        active(stop)?;
        // Any deferred record was durably stored before this cursor can advance.
        // scan_low revisits the oldest pending ID even when below the cursor.
        if selected.is_empty() && checkpoint>0 {
            db.set_high(&s.namespace,from,checkpoint)?;
        }
        Ok(())
    })();
    stats.update(started,tx,ctx);
    let remaining=db.deferred_count(&s.namespace,from)?;
    let report=format!("{} · {remaining} pending in source. Completed metadata retained; publish it or retry pending audio.",stats.text(started));
    worker::log(tx,ctx,format!("{report}\n"));
    match result {
        Err(e)=>Err(format!("{e}\n{report}")),
        Ok(())=>Ok(report),
    }
}

fn payload(source:&Destination, entries:&[Entry], images:&BTreeMap<String,String>) -> Result<Vec<u8>,String> {
    serde_json::to_vec(&Payload { schema:MARKER,version:1,source:Scope{peer:"channel".into(),chat:source.chat,topic:source.topic.unwrap_or(0)},entries,artwork:images }).map_err(|e| e.to_string())
}
fn pack(db:&Catalog,source:&Destination,pending:&[Pending]) -> Result<(Vec<u8>,usize),String> {
    let mut rows=Vec::new();
    let mut images=BTreeMap::new();
    let mut size=0usize;
    for p in pending.iter().take(MAX_ROWS) {
        let row=serde_json::to_vec(&p.entry).map_err(|e| e.to_string())?;
        let mut img=None;
        if let Some(key)=p.entry.artwork.as_ref().filter(|key|!images.contains_key(*key)){
            let bytes=STANDARD.encode(db.image(key)?);
            img=Some((key.clone(),bytes));
        }
        let next=size.saturating_add(row.len()+32).saturating_add(img.as_ref().map(|(key,value)|key.len()+value.len()+32).unwrap_or(0));
        if next>MAX_JSON-4096 {
            if rows.is_empty(){return Err("Single catalog entry exceeds batch limit".into());}
            break;
        }
        size=next;
        if let Some((hash,image))=img{images.insert(hash,image);}
        rows.push(p.entry.clone());
    }
    let json=payload(source,&rows,&images)?;
    if json.len()>MAX_JSON || rows.is_empty(){return Err("Invalid catalog batch size".into());}
    Ok((json,rows.len()))
}

fn published_remotely(s:&Settings,to:&Destination,name:&str,caption:&str,tx:&Sender<Event>,ctx:&egui::Context,stop:&AtomicBool)->Result<bool,String>{
    // Only on interrupted publication: perform a complete, read-only media
    // export, then reconcile the exact content-addressed name and caption.
    let dir=tempfile::tempdir().map_err(|e|e.to_string())?;
    let path=dir.path().join("published.json");
    let mut cmd=worker::tdl(s)?;
    cmd.args(["chat","export","-T","id","-i","0,2147483647","--with-content","-o"]).arg(&path);
    worker::target_args(&mut cmd,to);
    worker::query(&mut cmd,s,tx,ctx,stop,false)?;
    if fs::metadata(&path).map_err(|e|e.to_string())?.len()>MAX_EXPORT {return Err("Publication recovery export exceeds limit; verify catalog manually".into());}
    let export:Export=serde_json::from_reader(BufReader::new(fs::File::open(&path).map_err(|e|e.to_string())?)).map_err(|e|e.to_string())?;
    if export.id!=to.chat{return Err("Publication recovery export does not match destination".into());}
    Ok(export.messages.iter().any(|m|m.file==name && m.other.get("text").and_then(|v|v.as_str())==Some(caption)))
}

/// User initiates publication on a selected source. Never sends private account
/// settings, never deletes previous documents. Durable outbox recovers uncertain
/// sends by checking the exact content hash/name/caption before another attempt.
pub fn publish(s:&Settings,to:&Destination,tx:&Sender<Event>,ctx:&egui::Context,stop:&AtomicBool)->Result<String,String>{
    if to.pending_title.is_some() || to.chat<=0 {return Err("Choose an existing channel or topic".into());}
    if !s.use_forumclone {return Err("Catalog publication requires ForumClone to set the searchable caption".into());}
    let mut db=Catalog::open()?;
    let mut n=0usize;let mut documents=0;
    loop {
        active(stop)?;
        let existing=db.outbox(&s.namespace,to)?;
        let recovering=existing.is_some();
        let (digest,json,created)=if let Some(row)=existing{row}else{
            let pending=db.pending(&s.namespace,to)?;
            if pending.is_empty(){break;}
            let (json,_)=pack(&db,to,&pending)?;
            let digest=hash(&json);let created=now();
            db.save_outbox(&s.namespace,to,&digest,&json,created)?;
            (digest,json,created)
        };
        if json.len()>MAX_JSON || hash(&json)!=digest {return Err("Invalid durable catalog outbox".into());}
        let parsed:serde_json::Value=serde_json::from_slice(&json).map_err(|e|e.to_string())?;
        let rows:Vec<Entry>=serde_json::from_value(parsed["entries"].clone()).map_err(|e|e.to_string())?;
        if rows.is_empty() || rows.len()>MAX_ROWS || parsed["source"]["chat"]!=to.chat || parsed["source"]["topic"]!=to.topic.unwrap_or(0) {return Err("Invalid catalog outbox scope".into());}
        let pending=rows.into_iter().map(|entry| {
            let hash=hash(&serde_json::to_vec(&entry).map_err(|e|e.to_string())?);
            Ok(Pending{entry,hash})
        }).collect::<Result<Vec<_>,String>>()?;
        let count=pending.len();
        let name=format!("replay_catalog_v1_{}_{}_{}.json.gz",to.chat,to.topic.unwrap_or(0),&digest[..24]);
        let caption=format!("{MARKER} {} {} {} {} {}",to.chat,to.topic.unwrap_or(0),digest,count,created);
        if recovering && published_remotely(s,to,&name,&caption,tx,ctx,stop)? {
            db.mark_published(&s.namespace,to,&pending)?;
            n+=count;documents+=1;
            worker::log(tx,ctx,format!("Replay catalog: recovered confirmed batch {name}; not uploaded again.\n"));
            continue;
        }
        let dir=tempfile::tempdir().map_err(|e|e.to_string())?;
        let file=dir.path().join(&name);
        let mut gz=GzEncoder::new(fs::File::create(&file).map_err(|e|e.to_string())?,Compression::default());
        gz.write_all(&json).map_err(|e|e.to_string())?;
        gz.finish().map_err(|e|e.to_string())?.sync_all().map_err(|e|e.to_string())?;
        let mut cmd=worker::tdl(s)?;
        cmd.args(["forumclone","upload","--document","--caption",&caption,"--apply","-p"]).arg(&file);
        worker::target_args(&mut cmd,to);
        worker::transfer_args(&mut cmd,s);
        worker::log(tx,ctx,format!("Replay catalog: publishing {count} entries · {} · {}\n",crate::model::bytes(fs::metadata(&file).map_err(|e|e.to_string())?.len()),name));
        let result=worker::transfer(s,&mut cmd,tx,ctx,stop,&mut |_|Ok(()));
        if let Err(e)=result { return Err(format!("{e}\n{n} entries already confirmed. Publication retained in outbox; retry will first check {name} in Telegram.")); }
        db.mark_published(&s.namespace,to,&pending)?;
        n+=count;documents+=1;
    }
    Ok(format!("Replay catalog: {n} entries published/recovered in {documents} document(s); no unchanged records re-uploaded"))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn dest()->Destination{Destination{chat:1234567890,topic:Some(42),label:"Music".into(),pending_title:None}}
    fn remote(message:i64)->RemoteReceipt{RemoteReceipt{peer:"channel".into(),chat:1234567890,topic:42,message,file:"Song.flac".into(),bytes:1000,document:9876543210}}
    fn row(r:&RemoteReceipt)->Entry{Entry{message:r.message,document:Some(r.document.to_string()),file:r.file.clone(),bytes:r.bytes,recording_id:Some(format!("sha256:{}","a".repeat(64))),duration_ms:180000,codec:"flac".into(),sample_rate:44100,channels:2,bitrate:900000,tags:BTreeMap::from([("title".into(),"Álbum".into())]),artwork:None,embedded_art_complete:true}}
    #[test] fn deferred_message_survives_cursor_advance_and_reopen(){
        let dir=tempfile::tempdir().unwrap();
        let path=dir.path().join("db");
        let d=dest();
        {
            let db=Catalog::at(&path).unwrap();
            db.set_high("default",&d,100).unwrap();
            db.defer("default",&d,7,"Song.flac","No first byte").unwrap();
            db.defer("default",&d,80,"Other.mp3","Timeout").unwrap();
            db.set_high("default",&d,200).unwrap();
            assert_eq!(db.scan_low("default",&d).unwrap(),7);
            assert_eq!(db.deferred_count("default",&d).unwrap(),2);
            assert_eq!(db.deferred_count("other",&d).unwrap(),0);
            let mut other=d.clone();other.topic=Some(43);
            assert_eq!(db.deferred_count("default",&other).unwrap(),0);
        }
        let mut db=Catalog::at(&path).unwrap();
        assert_eq!(db.scan_low("default",&d).unwrap(),7);
        let r=remote(7);
        db.put("default",&r,&row(&r),None).unwrap();
        assert_eq!(db.scan_low("default",&d).unwrap(),80);
        db.clear_deferred("default",&d,80).unwrap();
        assert_eq!(db.scan_low("default",&d).unwrap(),201);
        assert_eq!(db.deferred_count("default",&d).unwrap(),0);
        assert_eq!(db.pending("default",&d).unwrap().len(),1);
    }
    #[test] fn download_request_matches_tdl_message_schema(){
        let r=remote(7);
        let value=serde_json::to_value(download_spec(&r)).unwrap();
        assert_eq!(value,serde_json::json!({
            "id":1234567890i64,"messages":[{"id":7,"file":"Song.flac","type":"message"}]
        }));
    }
    #[test] fn download_requires_finalized_exact_size_file(){
        let dir=tempfile::tempdir().unwrap();
        let out=dir.path();
        assert!(completed_download(out,3).unwrap_err().contains("no file"));
        let partial=out.join(format!("{DOWNLOAD_NAME}.tmp"));
        fs::write(&partial,b"abc").unwrap();
        assert!(completed_download(out,3).unwrap_err().contains("finalize"));
        fs::remove_file(partial).unwrap();
        let final_file=out.join(DOWNLOAD_NAME);
        fs::write(&final_file,b"ab").unwrap();
        assert!(completed_download(out,3).unwrap_err().contains("expected 3 bytes, got 2"));
        fs::write(&final_file,b"abc").unwrap();
        assert_eq!(completed_download(out,3).unwrap(),final_file);
        fs::write(out.join("extra"),b"abc").unwrap();
        assert!(completed_download(out,3).unwrap_err().contains("2 directory entries"));
    }
    #[test] fn exact_ids_and_incremental_publication(){
        let dir=tempfile::tempdir().unwrap();let mut db=Catalog::at(&dir.path().join("db")).unwrap();
        let r=remote(7);let d=dest();assert!(r.valid(&d));let mut wrong=r.clone();wrong.topic=1;assert!(!wrong.valid(&d));
        db.put("default",&r,&row(&r),None).unwrap();assert!(db.same_document("default",&r).unwrap());
        assert!(!db.same_document("other",&r).unwrap());
        let pending=db.pending("default",&d).unwrap();let (bytes,count)=pack(&db,&d,&pending).unwrap();assert_eq!(count,1);
        let body:serde_json::Value=serde_json::from_slice(&bytes).unwrap();assert_eq!(body["source"]["topic"],42);assert_eq!(body["entries"][0]["message"],7);assert_eq!(body["entries"][0]["document"],"9876543210");
        db.mark_published("default",&d,&pending).unwrap();
        db.put("default",&r,&row(&r),None).unwrap();assert!(db.pending("default",&d).unwrap().is_empty());
        let mut changed=row(&r);changed.tags.insert("genre".into(),"Rock".into());db.put("default",&r,&changed,None).unwrap();assert_eq!(db.pending("default",&d).unwrap().len(),1);
    }
    #[test] fn raw_message_requires_channel_document(){
        let d=dest();let m=RemoteFile{id:7,file:"Song.mp3".into(),other:BTreeMap::from([("raw".into(),serde_json::json!({"ID":7,"PeerID":{"ChannelID":1234567890i64},"Media":{"Document":{"ID":9876543210i64,"Size":1000}}}))])};
        assert_eq!(raw_receipt(&m,&d).unwrap().document,9876543210);
        let mut wrong=d.clone();wrong.chat=1;assert!(raw_receipt(&m,&wrong).is_none());
    }
    #[test] fn outbox_survives_reopen_and_preserves_newer_updates(){
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("db");
        let r=remote(7);let d=dest();let mut db=Catalog::at(&path).unwrap();
        db.put("default",&r,&row(&r),None).unwrap();
        let old=db.pending("default",&d).unwrap();
        let (json,_)=pack(&db,&d,&old).unwrap();let digest=hash(&json);
        db.save_outbox("default",&d,&digest,&json,123).unwrap();
        drop(db);
        let mut db=Catalog::at(&path).unwrap();
        assert_eq!(db.outbox("default",&d).unwrap(),Some((digest,json,123)));
        let mut changed=row(&r);changed.tags.insert("genre".into(),"Rock".into());
        db.put("default",&r,&changed,None).unwrap();
        db.mark_published("default",&d,&old).unwrap();
        assert!(db.outbox("default",&d).unwrap().is_none());
        assert_eq!(db.pending("default",&d).unwrap()[0].entry,changed);
    }
    #[test] fn exact_receipt_and_album_art_dedup(){
        let r=remote(7);let d=dest();let dir=tempfile::tempdir().unwrap();let mut db=Catalog::at(&dir.path().join("db")).unwrap();
        let art=b"test artwork";let key=hash(art);
        for id in [7,8]{
            let r=remote(id);let mut e=row(&r);e.artwork=Some(key.clone());db.put("default",&r,&e,Some(art)).unwrap();
        }
        let (json,count)=pack(&db,&d,&db.pending("default",&d).unwrap()).unwrap();assert_eq!(count,2);
        let j:serde_json::Value=serde_json::from_slice(&json).unwrap();assert_eq!(j["artwork"].as_object().unwrap().len(),1);
        let line=format!("ReplayReceiptV1 {}",serde_json::to_string(&r).unwrap());assert_eq!(parse_receipt(&line),Some(r));
    }
}
