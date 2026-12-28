use crate::model::{filename, is_flac, is_music, MusicReport, Settings};
use crate::worker::{exe, log, probe, streamed, streamed_flame, Event};
use eframe::egui;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{mpsc::Sender, Mutex, OnceLock};
use std::time::{Duration, Instant};

const USER_AGENT: &str = concat!("Enricher/", env!("CARGO_PKG_VERSION"), " (https://github.com/stranno/Enricher)");
const MAX_JSON: u64 = 4 * 1024 * 1024;
const MAX_ART: u64 = 8 * 1024 * 1024;
pub(crate) type Tags = BTreeMap<String, String>;

fn nonempty(v: &Value) -> Option<&str> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty())
}
fn norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}
fn same(a: &str, b: &str) -> bool { norm(a) == norm(b) }
fn tag<'a>(tags: &'a Tags, key: &str) -> Option<&'a str> {
    tags.get(key).map(|s| s.as_str()).filter(|s| !s.trim().is_empty())
}
fn set_missing(tags: &mut Tags, key: &str, value: &str) {
    if !value.trim().is_empty() && tag(tags, key).is_none() {
        tags.insert(key.to_owned(), value.to_owned());
    }
}
fn valid_mbid(s: &str) -> bool {
    s.len() == 36 && s.bytes().enumerate().all(|(i, b)| {
        if [8, 13, 18, 23].contains(&i) { b == b'-' } else { b.is_ascii_hexdigit() }
    })
}
fn title_from_filename(file: &Path, tags: &mut Tags) {
    // Only the explicit "Artist - Title" convention; do not strip version suffixes.
    let Some(stem) = file.file_stem().and_then(|v| v.to_str()) else { return };
    let Some((artist, title)) = stem.split_once(" - ") else { return };
    if artist.trim().is_empty() || title.trim().is_empty() { return; }
    match (tag(tags, "artist"), tag(tags, "title")) {
        (None, None) => {
            set_missing(tags, "artist", artist.trim());
            set_missing(tags, "title", title.trim());
        }
        (Some(existing), None) if same(existing, artist) => set_missing(tags, "title", title.trim()),
        (None, Some(existing)) if same(existing, title) => set_missing(tags, "artist", artist.trim()),
        _ => {}
    }
}

pub(crate) fn audio_stream(meta: &Value) -> Result<&Value, String> {
    meta["streams"].as_array().and_then(|a| a.iter().find(|x| x["codec_type"] == "audio"))
        .ok_or_else(|| "No audio stream".to_owned())
}
pub(crate) fn art_index(meta: &Value) -> Option<i64> {
    meta["streams"].as_array()?.iter()
        .find(|x| x["codec_type"] == "video" && x["disposition"]["attached_pic"] == 1)?
        ["index"].as_i64()
}
pub(crate) fn duration(meta: &Value) -> Option<f64> {
    fn number(v: &Value) -> Option<f64> {
        v.as_f64().or_else(|| v.as_str()?.parse().ok()).filter(|x| x.is_finite() && *x > 0.0)
    }
    number(&meta["format"]["duration"]).or_else(|| number(&audio_stream(meta).ok()?["duration"]))
}

pub(crate) fn read_tags(meta: &Value) -> Tags {
    let mut out = Tags::new();
    let audio_tags = audio_stream(meta).ok().and_then(|a| a["tags"].as_object());
    for object in [meta["format"]["tags"].as_object(), audio_tags].into_iter().flatten() {
        for (k, v) in object {
            if let Some(value) = v.as_str().filter(|s| !s.trim().is_empty()) {
                let key = k.to_lowercase().replace("album artist", "album_artist");
                // Format tags take precedence, preserve case-insensitively.
                out.entry(key).or_insert_with(|| value.to_owned());
            }
        }
    }
    if let Some(year) = tag(&out, "year").map(str::to_owned) {
        set_missing(&mut out, "date", &year);
    }
    if let Some(artist) = tag(&out, "albumartist").map(str::to_owned) {
        set_missing(&mut out, "album_artist", &artist);
    }
    if let Some(track) = tag(&out, "tracknumber").map(str::to_owned) {
        set_missing(&mut out, "track", &track);
    }
    if let Some(disc) = tag(&out, "discnumber").map(str::to_owned) {
        set_missing(&mut out, "disc", &disc);
    }
    // Give Replay a canonical lyrics tag without removing the source's specialized key.
    if tag(&out, "lyrics").is_none() {
        let alternative = out.iter().filter(|(k, _)| k.contains("lyric") || k.as_str() == "sylt" || k.as_str() == "uslt")
            .max_by_key(|(k, v)| (v.contains("[00:"), k.contains("synced") && !k.contains("unsynced"), v.len()))
            .map(|(_, v)| v.clone());
        if let Some(value) = alternative { set_missing(&mut out, "lyrics", &value); }
    }
    out
}

fn has_lyrics(tags: &Tags) -> bool {
    tags.iter().any(|(key, value)| {
        (key.contains("lyric") || key == "uslt" || key == "sylt") && !value.trim().is_empty()
    })
}

pub(crate) fn recording_id(file: &Path, tags: &Tags) -> Result<String, String> {
    if let Some(id) = tag(tags, "replay_recording_id") {
        if id.len() == 71 && id.starts_with("sha256:") && id[7..].bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(id.to_ascii_lowercase());
        }
    }
    file_digest(file)
}

fn file_digest(file: &Path) -> Result<String, String> {
    let mut input = BufReader::new(fs::File::open(file).map_err(|e| e.to_string())?);
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let n = input.read(&mut buffer).map_err(|e| e.to_string())?;
        if n == 0 { break; }
        digest.update(&buffer[..n]);
    }
    Ok(format!("sha256:{:x}", digest.finalize()))
}

static PROVIDER_COOLDOWN: OnceLock<Mutex<BTreeMap<String, Instant>>> = OnceLock::new();
static JSON_CACHE: OnceLock<Mutex<BTreeMap<String, (Instant, Vec<u8>)>>> = OnceLock::new();
static COVER_CACHE: OnceLock<Mutex<BTreeMap<String, Option<Vec<u8>>>>> = OnceLock::new();

fn provider_ready(host: &str) -> Result<(), String> {
    let cooldown = PROVIDER_COOLDOWN.get_or_init(|| Mutex::new(BTreeMap::new()));
    if let Some(until) = cooldown.lock().ok().and_then(|v| v.get(host).copied()) {
        if until > Instant::now() {
            return Err(format!("Provider cooldown active; retry in ~{}s", until.saturating_duration_since(Instant::now()).as_secs() + 1));
        }
    }
    Ok(())
}

struct Providers { agent: ureq::Agent }
impl Providers {
    fn new() -> Self {
        Self { agent: ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(8))
            .timeout_read(Duration::from_secs(12))
            .timeout_write(Duration::from_secs(8))
            .user_agent(USER_AGENT).build() }
    }
    fn bytes(&self, url: &str, args: &[(&str, &str)], max: u64) -> Result<Option<Vec<u8>>, String> {
        let host = url.split('/').nth(2).unwrap_or("").to_owned();
        let cooldown = PROVIDER_COOLDOWN.get_or_init(|| Mutex::new(BTreeMap::new()));
        provider_ready(&host)?;
        let mut req = self.agent.get(url);
        for (k, v) in args { req = req.query(k, v); }
        let response = match req.call() {
            Ok(r) => r,
            Err(ureq::Error::Status(404, _)) => return Ok(None),
            Err(ureq::Error::Status(code, response)) if code == 429 || code == 503 => {
                let seconds = response.header("Retry-After").and_then(|v| v.parse::<u64>().ok()).unwrap_or(120).max(5);
                if let Some(until) = Instant::now().checked_add(Duration::from_secs(seconds)) {
                    if let Ok(mut map) = cooldown.lock() { map.insert(host, until); }
                }
                return Err(format!("Provider HTTP {code}; requests paused for {seconds}s"));
            }
            Err(e) => return Err(e.to_string()),
        };
        let mut result = Vec::new();
        response.into_reader().take(max + 1).read_to_end(&mut result).map_err(|e| e.to_string())?;
        if result.len() as u64 > max { return Err("Provider response exceeded size limit".into()); }
        Ok(Some(result))
    }
    fn json(&self, url: &str, args: &[(&str, &str)]) -> Result<Option<Value>, String> {
        // Cache successful responses for identical queries only. Consumers still
        // apply their own exact title/artist/duration/album validation.
        let key = serde_json::to_string(&(url, args)).map_err(|e| e.to_string())?;
        let cache = JSON_CACHE.get_or_init(|| Mutex::new(BTreeMap::new()));
        if let Some(data) = cache.lock().ok().and_then(|m| m.get(&key)
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(600)).map(|(_, data)| data.clone())) {
            return serde_json::from_slice(&data).map(Some).map_err(|e| e.to_string());
        }
        let host = url.split('/').nth(2).unwrap_or("");
        provider_ready(host)?;
        std::thread::sleep(Duration::from_millis(if host == "musicbrainz.org" { 1150 } else { 350 }));
        let Some(data) = self.bytes(url, args, MAX_JSON)? else { return Ok(None); };
        let parsed: Value = serde_json::from_slice(&data).map_err(|e| e.to_string())?;
        if let Ok(mut map) = cache.lock() {
            map.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(600));
            let used: usize = map.values().map(|(_, value)| value.len()).sum();
            if map.len() >= 24 || used + data.len() > 8 * 1024 * 1024 { map.clear(); }
            map.insert(key, (Instant::now(), data));
        }
        Ok(Some(parsed))
    }
    fn metadata(&self, tags: &mut Tags, secs: f64, allow_tags: bool) -> Result<(), String> {
        let title = tag(tags, "title").ok_or("Missing title")?.to_owned();
        let artist = tag(tags, "artist").ok_or("Missing artist")?.to_owned();
        let quote = |x: &str| x.replace('\\', "\\\\").replace('"', "\\\"");
        let query = format!("recording:\"{}\" AND artist:\"{}\"", quote(&title), quote(&artist));
        // Uncached MusicBrainz requests are paced in Providers::json.
        let result = self.json("https://musicbrainz.org/ws/2/recording/", &[("query", &query), ("fmt", "json"), ("limit", "25")])?
            .ok_or("No MusicBrainz results")?;
        let rows = result["recordings"].as_array().ok_or("No MusicBrainz recordings")?;
        let chosen = unique_recording(rows, &title, &artist, secs, tag(tags, "album"))
            .ok_or("No unique exact recording (title, artist, duration and album)")?;
        if let Some(id) = nonempty(&chosen["id"]).filter(|id| valid_mbid(id)) {
            if allow_tags { set_missing(tags, "musicbrainz_trackid", id); }
        }
        let releases = chosen["releases"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        // Never select a different album/remaster to force an artwork match.
        let album = tag(tags, "album").map(str::to_owned);
        let candidates: Vec<&Value> = releases.iter().filter(|r| {
            nonempty(&r["title"]).is_some_and(|title| album.as_ref().is_none_or(|a| same(a, title)))
        }).collect();
        let names: BTreeSet<String> = candidates.iter().filter_map(|r| nonempty(&r["title"]).map(norm)).collect();
        if names.len() == 1 && !candidates.is_empty() {
            let first = candidates[0];
            if allow_tags {
                if let Some(a) = nonempty(&first["title"]) { set_missing(tags, "album", a); }
                let years: BTreeSet<&str> = candidates.iter().filter_map(|r| nonempty(&r["date"]).and_then(|d| d.get(..4))).collect();
                if years.len() == 1 {
                    if let Some(year) = years.iter().next() { set_missing(tags, "date", year); }
                }
                let mut track_numbers = BTreeSet::<String>::new();
                for release in &candidates {
                    if let Some(media) = release["media"].as_array() {
                        for medium in media {
                            for tracks in [medium["track"].as_array(), medium["tracks"].as_array()].into_iter().flatten() {
                                for track in tracks {
                                    if nonempty(&track["title"]).is_some_and(|v| same(v, &title)) {
                                        if let Some(number) = nonempty(&track["number"]) {
                                            track_numbers.insert(number.to_owned());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if track_numbers.len() == 1 {
                    if let Some(number) = track_numbers.iter().next() { set_missing(tags, "track", number); }
                }
            }
            // Only choose an edition if identical/unique, or a common release group.
            let ids: BTreeSet<&str> = candidates.iter().filter_map(|r| nonempty(&r["id"]).filter(|id| valid_mbid(id))).collect();
            let groups: BTreeSet<&str> = candidates.iter().filter_map(|r| nonempty(&r["release-group"]["id"]).filter(|id| valid_mbid(id))).collect();
            if ids.len() == 1 {
                set_missing(tags, "musicbrainz_albumid", ids.iter().next().unwrap());
            } else if groups.len() == 1 && candidates.iter().all(|r| nonempty(&r["release-group"]["id"]).is_some()) {
                set_missing(tags, "musicbrainz_releasegroupid", groups.iter().next().unwrap());
            }
        }
        if allow_tags && tag(tags, "genre").is_none() {
            if let Some(id) = nonempty(&chosen["id"]).filter(|id| valid_mbid(id)) {
                if let Ok(Some(recording)) = self.json(&format!("https://musicbrainz.org/ws/2/recording/{id}"), &[("inc", "genres"), ("fmt", "json")]) {
                    if let Some(g) = recording["genres"].as_array().and_then(|v| v.iter().filter(|g| g["count"].as_i64().unwrap_or(0) > 0)
                        .max_by_key(|g| g["count"].as_i64().unwrap_or(0))).and_then(|v| nonempty(&v["name"])) {
                        set_missing(tags, "genre", g);
                    }
                }
            }
        }
        Ok(())
    }
    fn lyrics(&self, tags: &mut Tags, secs: f64) -> Result<bool, String> {
        if has_lyrics(tags) { return Ok(false); }
        let title = tag(tags, "title").ok_or("Missing title")?.to_owned();
        let artist = tag(tags, "artist").ok_or("Missing artist")?.to_owned();
        let album = tag(tags, "album").unwrap_or("").to_owned();
        let dur = (secs.round() as u64).to_string();
        let matches = |v: &Value| {
            nonempty(&v["trackName"]).is_some_and(|x| same(x, &title))
                && nonempty(&v["artistName"]).is_some_and(|x| same(x, &artist))
                && v["duration"].as_f64().is_some_and(|x| (x - secs).abs() <= 2.5)
                && (album.is_empty() || nonempty(&v["albumName"]).is_some_and(|x| same(x, &album)))
                && v["instrumental"].as_bool() != Some(true)
        };
        let mut plain = None;
        if !album.is_empty() {
            if let Some(v) = self.json("https://lrclib.net/api/get", &[("track_name", &title), ("artist_name", &artist), ("album_name", &album), ("duration", &dur)])? {
                if matches(&v) {
                    if let Some(lyrics) = nonempty(&v["syncedLyrics"]).filter(|l| l.len() <= 256 * 1024) {
                        set_missing(tags, "lyrics", lyrics);
                        return Ok(true);
                    }
                    plain = nonempty(&v["plainLyrics"]).filter(|l| l.len() <= 256 * 1024).map(str::to_owned);
                }
            }
        }
        // Search is the fallback when the precise signature has no synced result or album is unknown.
        let mut args = vec![("track_name", title.as_str()), ("artist_name", artist.as_str())];
        if !album.is_empty() { args.push(("album_name", &album)); }
        if let Some(v) = self.json("https://lrclib.net/api/search", &args)? {
            if let Some(rows) = v.as_array() {
                let mut candidates: Vec<_> = rows.iter().filter(|v| matches(v)).collect();
                candidates.sort_by(|a, b| {
                    let dist = |v: &Value| (v["duration"].as_f64().unwrap_or(secs) - secs).abs();
                    dist(a).total_cmp(&dist(b))
                });
                if let Some(lyrics) = candidates.iter().find_map(|r| nonempty(&r["syncedLyrics"]).filter(|l| l.len() <= 256 * 1024)) {
                    set_missing(tags, "lyrics", lyrics);
                    return Ok(true);
                }
                if plain.is_none() {
                    plain = candidates.iter().find_map(|r| nonempty(&r["plainLyrics"]).filter(|l| l.len() <= 256 * 1024)).map(str::to_owned);
                }
            }
        }
        if let Some(lyrics) = plain { set_missing(tags, "lyrics", &lyrics); return Ok(true); }
        Ok(false)
    }
    fn cover(&self, tags: &Tags, dir: &Path) -> Result<Option<PathBuf>, String> {
        let key = tag(tags, "musicbrainz_albumid").filter(|v| valid_mbid(v)).map(|id| ("release", id))
            .or_else(|| tag(tags, "musicbrainz_releasegroupid").filter(|v| valid_mbid(v)).map(|id| ("release-group", id)));
        let Some((kind, id)) = key else { return Ok(None); };
        let url = format!("https://coverartarchive.org/{kind}/{id}/front-500");
        // The album cover is shared by many tracks; keep a small bounded in-memory cache.
        let cache = COVER_CACHE.get_or_init(|| Mutex::new(BTreeMap::new()));
        let cached = cache.lock().ok().and_then(|m| m.get(&url).cloned());
        let data = match cached {
            Some(data) => data,
            None => {
                let result = self.bytes(&url, &[], MAX_ART)?;
                if let Ok(mut m) = cache.lock() {
                    let used: usize = m.values().filter_map(|v| v.as_ref().map(Vec::len)).sum();
                    if m.len() >= 16 || used + result.as_ref().map(Vec::len).unwrap_or(0) > 24 * 1024 * 1024 { m.clear(); }
                    m.insert(url, result.clone());
                }
                result
            }
        };
        let Some(data) = data else { return Ok(None) };
        // Accept only common raster image signatures, not HTML or arbitrary response bodies.
        let name = if data.starts_with(&[0xff, 0xd8, 0xff]) { "cover.jpg" }
            else if data.starts_with(b"\x89PNG\r\n\x1a\n") { "cover.png" }
            else { return Err("Unsupported artwork response".into()); };
        let path = dir.join(name);
        fs::write(&path, data).map_err(|e| e.to_string())?;
        Ok(Some(path))
    }
}

fn artist_credit(row: &Value) -> String {
    let Some(credits) = row["artist-credit"].as_array() else { return String::new() };
    let mut result = String::new();
    for credit in credits {
        result.push_str(nonempty(&credit["name"]).or_else(|| nonempty(&credit["artist"]["name"])).unwrap_or(""));
        result.push_str(credit["joinphrase"].as_str().unwrap_or(""));
    }
    result
}
fn unique_recording<'a>(rows: &'a [Value], title: &str, artist: &str, secs: f64, album: Option<&str>) -> Option<&'a Value> {
    let mut matches = rows.iter().filter(|r| {
        r["score"].as_i64().unwrap_or(0) >= 90
            && nonempty(&r["title"]).is_some_and(|v| same(v, title))
            && same(&artist_credit(r), artist)
            && r["length"].as_f64().is_some_and(|v| (v / 1000.0 - secs).abs() <= 3.0)
            && album.is_none_or(|a| r["releases"].as_array().is_some_and(|rs|
                rs.iter().any(|release| nonempty(&release["title"]).is_some_and(|v| same(v, a)))))
    });
    let first = matches.next()?;
    // Multiple recordings with the same duration can be different performances/masters.
    if matches.any(|r| r["id"] != first["id"]) { None } else { Some(first) }
}

fn rg_values(text: &str) -> Option<(String, String)> {
    let mut gain = None;
    let mut peak = None;
    for line in text.lines() {
        if let Some((_, rest)) = line.split_once("track_gain =") {
            if let Some(value) = rest.split_whitespace().next().and_then(|v| v.parse::<f64>().ok())
                .filter(|x| x.is_finite() && (-80.0..=80.0).contains(x)) {
                gain = Some(format!("{value:+.2} dB"));
            }
        }
        if let Some((_, rest)) = line.split_once("track_peak =") {
            if let Some(value) = rest.split_whitespace().next().and_then(|v| v.parse::<f64>().ok())
                .filter(|x| x.is_finite() && *x > 0.0 && *x <= 16.0) {
                peak = Some(format!("{value:.6}"));
            }
        }
    }
    Some((gain?, peak?))
}
fn replay_gain(s: &Settings, file: &Path, tags: &mut Tags, tx: &Sender<Event>, ctx: &egui::Context) -> Result<(), String> {
    log(tx, ctx, format!("ReplayGain scan: {}\n", filename(file)));
    let out = exe(&s.ffmpeg)?.args(["-nostdin", "-hide_banner", "-nostats", "-v", "info", "-i"])
        .arg(file).args(["-map", "0:a:0", "-vn", "-af", "replaygain", "-f", "null", "-"])
        .output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("ReplayGain FFmpeg failed: {}", String::from_utf8_lossy(&out.stderr)));
    }
    let (gain, peak) = rg_values(&String::from_utf8_lossy(&out.stderr)).ok_or("No finite ReplayGain result")?;
    log(tx, ctx, format!("ReplayGain: {gain} · peak {peak}\n"));
    tags.insert("replaygain_track_gain".into(), gain);
    tags.insert("replaygain_track_peak".into(), peak);
    Ok(())
}

fn escape_metadata(s: &str) -> String {
    let mut out = String::new();
    for c in s.replace("\r\n", "\n").replace('\r', "\n").chars() {
        if matches!(c, '\\' | '=' | ';' | '#' | '\n') { out.push('\\'); }
        if c != '\0' { out.push(c); }
    }
    out
}
fn metadata_file(path: &Path, tags: &Tags) -> Result<(), String> {
    // FFmetadata avoids the Windows command-line limit for long synchronized lyrics.
    let mut f = fs::File::create(path).map_err(|e| e.to_string())?;
    writeln!(f, ";FFMETADATA1").map_err(|e| e.to_string())?;
    for (key, value) in tags {
        if key.is_empty() || key.contains('\n') || key.contains('\r') || key.contains('\0') { continue; }
        writeln!(f, "{}={}", escape_metadata(key), escape_metadata(value)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn copy_tagged(s: &Settings, audio: &Path, art_source: &Path, art: Option<i64>, downloaded: Option<&Path>,
               tags: &Tags, output: &Path, workdir: &Path, tx: &Sender<Event>, ctx: &egui::Context) -> Result<(), String> {
    let meta = workdir.join("tags.ffmeta");
    metadata_file(&meta, tags)?;
    // Inputs must precede all output options; add artwork input separately.
    let mut ff = exe(&s.ffmpeg)?;
    ff.args(["-nostdin", "-v", "warning", "-n", "-i"]).arg(audio).args(["-f", "ffmetadata", "-i"]).arg(&meta);
    let cover_map = if let Some(path) = downloaded {
        ff.arg("-i").arg(path);
        Some("2:v:0".to_owned())
    } else if let Some(index) = art {
        if audio == art_source { Some(format!("0:{index}")) }
        else { ff.arg("-i").arg(art_source); Some(format!("2:{index}")) }
    } else { None };
    ff.args(["-map", "0:a:0", "-map_metadata", "1", "-c:a", "copy"]);
    if let Some(map) = cover_map {
        ff.arg("-map").arg(map).args(["-c:v", "copy", "-disposition:v", "attached_pic"]);
    }
    if output.extension().and_then(|e| e.to_str()).is_some_and(|v| v.eq_ignore_ascii_case("mp3")) {
        ff.args(["-id3v2_version", "3"]);
    }
    ff.arg(output);
    streamed(&mut ff, tx, ctx)?;
    Ok(())
}

fn validate(s: &Settings, input_meta: &Value, out: &Path, expected_codec: &str, art: bool, tags: &Tags) -> Result<(), String> {
    let result = probe(s, out)?;
    if audio_stream(&result)?["codec_name"].as_str() != Some(expected_codec) {
        return Err("Output validation: unexpected codec".into());
    }
    if let (Some(a), Some(b)) = (duration(input_meta), duration(&result)) {
        if (a - b).abs() > 0.5 { return Err(format!("Output duration mismatch ({a:.2} vs {b:.2})")); }
    }
    if art && art_index(&result).is_none() { return Err("Output lost embedded artwork; no files sent".into()); }
    let actual = read_tags(&result);
    for key in ["title", "artist", "album", "replay_recording_id", "replaygain_track_gain", "replaygain_track_peak"] {
        if let Some(value) = tag(tags, key) {
            if tag(&actual, key).is_none_or(|out| out.trim() != value.trim()) {
                return Err(format!("Output validation: missing or changed tag {key}. No files sent."));
            }
        }
    }
    if let Some(lyrics) = tag(tags, "lyrics") {
        let normalized = lyrics.replace("\r\n", "\n").replace('\r', "\n");
        if !actual.iter().any(|(key, value)| (key.contains("lyric") || key == "uslt" || key == "sylt")
            && value.replace("\r\n", "\n").replace('\r', "\n").trim() == normalized.trim()) {
            return Err("Output validation: lyrics changed or not detected after writing. No files sent.".into());
        }
    } else if has_lyrics(tags) && !has_lyrics(&actual) {
        return Err("Output validation: lyrics not detected after writing. No files sent.".into());
    }
    Ok(())
}

fn encode_mp3(s: &Settings, file: &Path, scratch: &Path, source_meta: &Value, tx: &Sender<Event>, ctx: &egui::Context) -> Result<PathBuf, String> {
    let wav = scratch.join("decoded.wav");
    let raw = scratch.join("encoded.mp3");
    let audio = audio_stream(source_meta)?;
    let rate = audio["sample_rate"].as_str().and_then(|r| r.parse::<u32>().ok()).unwrap_or(44100);
    let sample_rate = if rate % 44100 == 0 { 44100 } else { 48000 };
    let channels = if audio["channels"].as_u64() == Some(1) { "1" } else { "2" };
    let mut ff = exe(&s.ffmpeg)?;
    ff.args(["-nostdin", "-v", "warning", "-n", "-i"]).arg(file)
        .args(["-map", "0:a:0", "-vn", "-c:a", "pcm_s16le", "-ar", &sample_rate.to_string(), "-ac", channels]).arg(&wav);
    streamed(&mut ff, tx, ctx)?;
    let mut flame = exe(&s.flame)?;
    flame.args(["--nohist", "--disptime", "0.25", "--cbr", "-b", &s.bitrate.to_string()]).arg(&wav).arg(&raw);
    streamed_flame(&mut flame, &filename(file), tx, ctx)?;
    let _ = fs::remove_file(&wav);
    Ok(raw)
}
fn clear_gain(tags: &mut Tags) {
    for key in ["replaygain_track_gain", "replaygain_track_peak", "replaygain_album_gain", "replaygain_album_peak"] {
        tags.remove(key);
    }
}
fn gain_description(tags: &Tags) -> String {
    match (tag(tags, "replaygain_track_gain"), tag(tags, "replaygain_track_peak")) {
        (Some(gain), Some(peak)) => format!("{gain}, peak {peak}"),
        _ => "no track gain/peak".into(),
    }
}
fn report(file: &Path, detail: String, variants: usize, tx: &Sender<Event>, ctx: &egui::Context) {
    let detail = detail.chars().take(4000).collect::<String>();
    log(tx, ctx, format!("Music summary: {} · {detail} · {variants} validated variant(s)\n", filename(file)));
    let _ = tx.send(Event::MusicReport(MusicReport { source: file.to_string_lossy().into_owned(), detail, variants, confirmed: false }));
    crate::perf::background_notification(ctx);
}
fn confirmed(file: &Path, tx: &Sender<Event>, ctx: &egui::Context) {
    let _ = tx.send(Event::MusicConfirmed(file.to_string_lossy().into_owned()));
    crate::perf::background_notification(ctx);
}
fn companion_name(file: &Path) -> Result<std::ffi::OsString, String> {
    let mut name = file.file_stem().ok_or("Missing file stem")?.to_os_string();
    name.push(".mp3");
    Ok(name)
}
fn check_absent(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(format!("Output already exists; no files overwritten: {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Cannot check {}: {e}", path.display())),
    }
}
fn targets(file: &Path, folder: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = vec![folder.join(file.file_name().ok_or("Missing filename")?)];
    if is_flac(file) { out.push(folder.join(companion_name(file)?)); }
    Ok(out)
}

pub fn prepare(s: &Settings, file: &Path, dir: &Path, tx: &Sender<Event>, ctx: &egui::Context) -> Result<Vec<PathBuf>, String> {
    if !is_music(file) { return Err("Music profile currently supports FLAC and MP3; other formats are uploaded unchanged.".into()); }
    if !file.is_file() { return Err(format!("Missing: {}", file.display())); }
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    for target in targets(file, dir)? { check_absent(&target)?; }
    let source_meta = probe(s, file)?;
    let mut tags = read_tags(&source_meta);
    let mut metadata_status = "embedded tags / online lookup not needed or disabled".to_owned();
    let mut lyrics_status = if has_lyrics(&tags) { "embedded".to_owned() } else { "not available / lookup disabled".to_owned() };
    let mut artwork_status = "not available / lookup disabled".to_owned();
    let source_codec = audio_stream(&source_meta)?["codec_name"].as_str().ok_or("Missing source codec")?;
    if (is_flac(file) && source_codec != "flac") || (!is_flac(file) && source_codec != "mp3") {
        return Err("Extension does not match the detected codec".into());
    }
    let audio_count = source_meta["streams"].as_array().map(|list| list.iter().filter(|stream| stream["codec_type"] == "audio").count()).unwrap_or(0);
    if audio_count != 1 { return Err("Music enrichment requires exactly one audio stream".into()); }
    let intermediates = tempfile::tempdir_in(dir).map_err(|e| e.to_string())?;
    let scratch = intermediates.path();
    let existing_art = art_index(&source_meta);
    if existing_art.is_some() { artwork_status = "embedded".into(); }
    let mut downloaded = None;
    title_from_filename(file, &mut tags);
    let id = recording_id(file, &tags)?;
    tags.insert("replay_recording_id".into(), id);
    let secs = duration(&source_meta);
    let providers = Providers::new();
    let missing_metadata = ["album", "date", "genre", "track", "musicbrainz_trackid"].iter().any(|k| tag(&tags, k).is_none());
    if let Some(secs) = secs.filter(|_| tag(&tags, "title").is_some() && tag(&tags, "artist").is_some()) {
        let missing_cover_id = tag(&tags, "musicbrainz_albumid").is_none() && tag(&tags, "musicbrainz_releasegroupid").is_none();
        if (s.online_tags && missing_metadata) || (s.online_art && existing_art.is_none() && missing_cover_id) {
            match providers.metadata(&mut tags, secs, s.online_tags) {
                Ok(()) => { metadata_status = "MusicBrainz exact recording".into(); log(tx, ctx, "MusicBrainz: exact recording found\n"); },
                Err(e) => { metadata_status = format!("existing tags retained; MusicBrainz: {e}"); log(tx, ctx, format!("MusicBrainz skipped: {e}\n")); },
            }
        }
        if s.online_lyrics && !has_lyrics(&tags) {
            match providers.lyrics(&mut tags, secs) {
                Ok(true) => { lyrics_status = "LRCLIB match".into(); log(tx, ctx, "LRCLIB: matched lyrics\n"); },
                Ok(false) => { lyrics_status = "LRCLIB no exact match".into(); log(tx, ctx, "LRCLIB: no exact lyrics match\n"); },
                Err(e) => { lyrics_status = format!("LRCLIB: {e}"); log(tx, ctx, format!("LRCLIB skipped: {e}\n")); },
            }
        }
    }
    if has_lyrics(&tags) { log(tx, ctx, "Lyrics: existing or matched text retained\n"); }
    if s.online_art && existing_art.is_none() {
        match providers.cover(&tags, scratch) {
            Ok(Some(path)) => { downloaded = Some(path); artwork_status = "Cover Art Archive".into(); log(tx, ctx, "Cover Art Archive: artwork found\n"); }
            Ok(None) => { artwork_status = "no confirmed cover".into(); log(tx, ctx, "Cover Art Archive: no confirmed cover\n"); },
            Err(e) => { artwork_status = format!("CAA: {e}"); log(tx, ctx, format!("Artwork skipped: {e}\n")); },
        }
    }
    let mut gain_status = "scan disabled".to_owned();
    if s.replay_gain {
        // Scan only; the original samples are not normalized or re-encoded.
        match replay_gain(s, file, &mut tags, tx, ctx) {
            Ok(()) => gain_status = "calculated".into(),
            Err(e) => { gain_status = format!("scan failed: {e}"); log(tx, ctx, format!("ReplayGain unavailable (original tags retained): {e}\n")); }
        }
    }

    // Write a TAGGED COPY in the private job staging directory: original user file is untouched.
    let primary = dir.join(file.file_name().ok_or("Missing source filename")?);
    copy_tagged(s, file, file, existing_art, downloaded.as_deref(), &tags, &primary, scratch, tx, ctx)?;
    let art = existing_art.is_some() || downloaded.is_some();
    validate(s, &source_meta, &primary, source_codec, art, &tags)?;
    let mut outputs = vec![primary];
    let mut mp3_status = String::new();
    if is_flac(file) {
        let raw = encode_mp3(s, file, scratch, &source_meta, tx, ctx)?;
        // ReplayGain/peak of the newly compressed audio must not inherit stale FLAC peak values.
        let mut mp3_tags = tags.clone();
        clear_gain(&mut mp3_tags);
        let mut mp3_gain_status = "scan disabled".to_owned();
        if s.replay_gain {
            match replay_gain(s, &raw, &mut mp3_tags, tx, ctx) {
                Ok(()) => mp3_gain_status = "calculated".into(),
                Err(e) => { mp3_gain_status = format!("scan failed: {e}"); log(tx, ctx, format!("MP3 ReplayGain unavailable: {e}\n")); }
            }
        }
        let mp3 = dir.join(companion_name(file)?);
        copy_tagged(s, &raw, file, existing_art, downloaded.as_deref(), &mp3_tags, &mp3, scratch, tx, ctx)?;
        validate(s, &source_meta, &mp3, "mp3", art, &mp3_tags)?;
        mp3_status = format!(" · FLAME {} kbps, MP3 RG: {mp3_gain_status}, {}", s.bitrate, gain_description(&mp3_tags));
        outputs.push(mp3);
    }
    report(file, format!("Metadata: {metadata_status} · Lyrics: {lyrics_status} · Art: {artwork_status} · {} RG: {gain_status}, {}{mp3_status}",
        source_codec.to_uppercase(), gain_description(&tags)), outputs.len(), tx, ctx);
    Ok(outputs)
}

// Convert-only keeps the original lossless file byte-for-byte; only the MP3
// is written through FFmpeg. Staging owns both variants, not the user's source.
fn convert_variant(s: &Settings, file: &Path, output: &Path, scratch: &Path, tx: &Sender<Event>, ctx: &egui::Context) -> Result<(), String> {
    if !is_flac(file) { return Err("Conversion requires FLAC".into()); }
    let meta = probe(s, file)?;
    if audio_stream(&meta)?["codec_name"].as_str() != Some("flac") || meta["streams"].as_array().map(|list| list.iter().filter(|x| x["codec_type"] == "audio").count()) != Some(1) {
        return Err("Conversion requires exactly one FLAC audio stream".into());
    }
    let raw = encode_mp3(s, file, scratch, &meta, tx, ctx)?;
    let mut tags = read_tags(&meta);
    let art = art_index(&meta);
    clear_gain(&mut tags);
    let id = recording_id(file, &tags)?;
    tags.insert("replay_recording_id".into(), id);
    copy_tagged(s, &raw, file, art, None, &tags, output, scratch, tx, ctx)?;
    validate(s, &meta, output, "mp3", art.is_some(), &tags)?;
    Ok(())
}
pub fn prepare_conversion_pair(s: &Settings, file: &Path, dir: &Path, tx: &Sender<Event>, ctx: &egui::Context) -> Result<Vec<PathBuf>, String> {
    if !is_flac(file) { return Err("Conversion pair requires FLAC".into()); }
    let outputs = targets(file, dir)?;
    for target in &outputs { check_absent(target)?; }
    let scratch = tempfile::tempdir_in(dir).map_err(|e| e.to_string())?;
    convert_variant(s, file, &outputs[1], scratch.path(), tx, ctx)?;
    fs::copy(file, &outputs[0]).map_err(|e| e.to_string())?;
    if file_digest(file)? != file_digest(&outputs[0])? { return Err("Lossless staging copy does not match the source".into()); }
    report(file, format!("Convert only · original FLAC unchanged · FLAME {} kbps · original tags/artwork copied to MP3; stale ReplayGain removed from MP3 · no provider queries", s.bitrate), 2, tx, ctx);
    Ok(outputs)
}
pub fn export_mp3(s: &Settings, file: &Path, folder: &Path, tx: &Sender<Event>, ctx: &egui::Context) -> Result<String, String> {
    fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    let name = companion_name(file)?;
    let output = folder.join(&name);
    check_absent(&output)?;
    let stage = tempfile::tempdir_in(folder).map_err(|e| e.to_string())?;
    let mp3 = stage.path().join(&name);
    let scratch = tempfile::tempdir_in(stage.path()).map_err(|e| e.to_string())?;
    convert_variant(s, file, &mp3, scratch.path(), tx, ctx)?;
    report(file, format!("Convert only · FLAME {} kbps · original tags/artwork copied; stale ReplayGain removed · no provider queries", s.bitrate), 1, tx, ctx);
    staged_copy(&mp3, folder)?.persist_noclobber(&output).map_err(|e| format!("Cannot publish {}: {}", output.display(), e.error))?;
    confirmed(file, tx, ctx);
    Ok(format!("Created {}", output.display()))
}


fn staged_copy(source: &Path, folder: &Path) -> Result<tempfile::NamedTempFile, String> {
    let mut from = fs::File::open(source).map_err(|e| e.to_string())?;
    let mut temp = tempfile::NamedTempFile::new_in(folder).map_err(|e| e.to_string())?;
    std::io::copy(&mut from, &mut temp).map_err(|e| e.to_string())?;
    temp.as_file().sync_all().map_err(|e| e.to_string())?;
    Ok(temp)
}
pub fn export(s: &Settings, source: &Path, folder: &Path, tx: &Sender<Event>, ctx: &egui::Context) -> Result<String, String> {
    fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    let targets = targets(source, folder)?;
    // Reject every collision before network requests, scans or encoding.
    for target in &targets { check_absent(target)?; }
    let stage = tempfile::tempdir_in(folder).map_err(|e| e.to_string())?;
    let outputs = prepare(s, source, stage.path(), tx, ctx)?;
    for target in &targets { check_absent(target)?; }
    // Stage all outputs before publishing any. Never overwrite another local file.
    let copies = outputs.iter().map(|p| staged_copy(p, folder)).collect::<Result<Vec<_>, _>>()?;
    for (temp, target) in copies.into_iter().zip(&targets) {
        temp.persist_noclobber(target).map_err(|e| format!("Cannot publish {}: {}. Check any outputs already created.", target.display(), e.error))?;
    }
    confirmed(source, tx, ctx);
    Ok(format!("Created {} enriched file(s) in {}", targets.len(), folder.display()))
}

pub fn enrich_in_place(s: &Settings, source: &Path, tx: &Sender<Event>, ctx: &egui::Context) -> Result<String, String> {
    let meta = fs::symlink_metadata(source).map_err(|e| e.to_string())?;
    if !meta.file_type().is_file() { return Err("In-place enrichment requires a regular file, not a link".into()); }
    let folder = source.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let targets = targets(source, folder)?;
    let mut backup_name = source.as_os_str().to_os_string();
    backup_name.push(".enricher-backup");
    let backup = PathBuf::from(backup_name);
    check_absent(&backup)?;
    for target in targets.iter().skip(1) { check_absent(target)?; }
    let digest = file_digest(source)?;
    let original_meta = probe(s, source)?;
    let streams = original_meta["streams"].as_array().ok_or("Missing source streams")?;
    if streams.iter().any(|st| st["codec_type"] != "audio" && (st["codec_type"] != "video" || st["disposition"]["attached_pic"] != 1))
        || streams.iter().filter(|st| st["disposition"]["attached_pic"] == 1).count() > 1 {
        return Err("In-place enrichment would risk losing an extra stream/artwork; use Enrich copies locally instead".into());
    }
    let stage = tempfile::tempdir_in(folder).map_err(|e| e.to_string())?;
    let outputs = prepare(s, source, stage.path(), tx, ctx)?;
    let actual = read_tags(&probe(s, &outputs[0])?);
    let normalize = |v: &str| v.replace("\r\n", "\n").replace('\r', "\n").trim().to_owned();
    for (key, value) in read_tags(&original_meta) {
        if ["encoder", "replay_recording_id", "replaygain_track_gain", "replaygain_track_peak"].contains(&key.as_str()) { continue; }
        if !value.trim().is_empty() && tag(&actual, &key).is_none_or(|out| normalize(out) != normalize(&value)) {
            return Err(format!("In-place enrichment would alter original tag {key}; source was not replaced. Use Enrich copies locally instead."));
        }
    }
    if file_digest(source)? != digest { return Err("Original changed during enrichment; nothing replaced".into()); }
    let mut copies = outputs.iter().map(|p| staged_copy(p, folder)).collect::<Result<Vec<_>, _>>()?.into_iter();
    let primary = copies.next().ok_or("Missing validated primary output")?;
    fs::set_permissions(primary.path(), meta.permissions()).map_err(|e| e.to_string())?;
    let original_copy = staged_copy(source, folder)?;
    if file_digest(original_copy.path())? != digest { return Err("Original changed during backup; nothing replaced".into()); }
    // A named durable backup is published before any replacement. Do not remove
    // it after a failed publish or if the original changed concurrently.
    original_copy.persist_noclobber(&backup).map_err(|e| format!("Cannot reserve backup {}: {}", backup.display(), e.error))?;
    let recovery = || format!("Original backup retained at {}", backup.display());
    for (temp, target) in copies.zip(targets.iter().skip(1)) {
        temp.persist_noclobber(target).map_err(|e| format!("Cannot publish {}: {}. {}", target.display(), e.error, recovery()))?;
    }
    if file_digest(source).ok().as_deref() != Some(digest.as_str()) { return Err(format!("Original changed; it was not replaced. {}", recovery())); }
    primary.persist(source).map_err(|e| format!("Cannot replace original: {}. {}", e.error, recovery()))?;
    if let Err(e) = fs::remove_file(&backup) { log(tx, ctx, format!("Could not remove recovery copy: {} ({e})\n", backup.display())); }
    confirmed(source, tx, ctx);
    Ok(format!("Original safely replaced with validated enriched copy; {} variant(s) saved in {}", targets.len(), folder.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_output_precheck_rejects_both_existing_variants() {
        let dir = tempfile::tempdir().unwrap();
        let paths = targets(Path::new("Track.01.FLAC"), dir.path()).unwrap();
        assert_eq!(paths[0].file_name().unwrap(), "Track.01.FLAC");
        assert_eq!(paths[1].file_name().unwrap(), "Track.01.mp3");
        fs::write(&paths[1], b"existing").unwrap();
        assert!(check_absent(&paths[0]).is_ok());
        assert!(check_absent(&paths[1]).is_err());
        let s = Settings::default();
        let (tx, _) = std::sync::mpsc::channel();
        let result = export(&s, Path::new("Track.01.FLAC"), dir.path(), &tx, &egui::Context::default());
        assert!(result.unwrap_err().contains("already exists"));
        assert_eq!(fs::read(&paths[1]).unwrap(), b"existing");
    }
    #[test]
    fn converted_gain_tags_removed_without_touching_other_metadata() {
        let mut tags = Tags::from([("title".into(), "Song".into()), ("replaygain_track_gain".into(), "-3 dB".into()), ("replaygain_album_peak".into(), "0.9".into())]);
        clear_gain(&mut tags);
        assert_eq!(tags.len(), 1);
        assert_eq!(tag(&tags, "title"), Some("Song"));
    }
    #[test]
    fn replaygain_parse() {
        assert_eq!(rg_values("[Parsed] track_gain = -6.31 dB\n[Parsed] track_peak = 0.812345\n"),
            Some(("-6.31 dB".into(), "0.812345".into())));
        assert!(rg_values("track_gain = NaN dB\ntrack_peak = 0.0").is_none());
    }
    #[test]
    fn ffmetadata_escape() {
        assert_eq!(escape_metadata("hola\n[00:02.03] sí # = \\"), "hola\\\n[00:02.03] sí \\# \\= \\\\");
    }
    #[test]
    fn wrong_version_and_ambiguous_results_rejected() {
        let row = serde_json::json!({"score":100,"id":"a","title":"Track","length":120000,
            "artist-credit":[{"name":"Ártist"}],"releases":[{"title":"Album"}]});
        assert!(unique_recording(&[row.clone()], "Track (Sped Up)", "Ártist", 120.0, Some("Album")).is_none());
        assert!(unique_recording(&[row.clone()], "Track", "Ártist", 160.0, Some("Album")).is_none());
        let mut other = row.clone(); other["id"] = Value::String("b".into());
        assert!(unique_recording(&[row.clone(), other], "Track", "Ártist", 120.0, Some("Album")).is_none());
        assert!(unique_recording(&[row], "Track", "Ártist", 120.0, Some("Album")).is_some());
    }
    #[test]
    fn existing_lyrics_detected() {
        let mut tags = Tags::new();
        tags.insert("unsyncedlyrics".into(), "[00:02.00] line".into());
        assert!(has_lyrics(&tags));
    }
}
