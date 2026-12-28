//! Persistent, local upload checkpoints. An acknowledgement is recorded only after
//! ForumClone emits its server-confirmed "Sent" record (or TDL exits successfully).
//! Never infer a successful send from a percentage or a filename in a chat.
use crate::model::*;
use crate::catalog::{self, RemoteReceipt};
use crate::worker::{self, Event};
use eframe::egui;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{mpsc::Sender, atomic::{AtomicBool, Ordering}};
use std::time::UNIX_EPOCH;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Stamp { bytes: u64, modified_secs: u64, modified_nanos: u32 }
impl Stamp {
    fn read(path: &Path) -> Result<Self, String> {
        let meta = fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if !meta.is_file() || meta.len() == 0 { return Err(format!("Missing or empty file: {}", path.display())); }
        let modified = meta.modified().map_err(|e| e.to_string())?.duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?;
        Ok(Self { bytes: meta.len(), modified_secs: modified.as_secs(), modified_nanos: modified.subsec_nanos() })
    }
    fn check(&self, path: &Path) -> Result<(), String> {
        if Self::read(path)? != *self { Err(format!("Source changed: {}. Remove this job and queue the intended file again after checking Telegram.", path.display())) } else { Ok(()) }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Source { path: PathBuf, stamp: Stamp, music: bool, #[serde(default)] convert_only: bool }
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Artifact { path: PathBuf, stamp: Stamp }
#[derive(Debug, Serialize, Deserialize)]
struct Plan { version: u32, key: serde_json::Value, sources: Vec<Source> }
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
struct Receipt { source: usize, variant: usize, part: u64 }
#[derive(Clone, Debug)]
struct Item { source: usize, variant: usize, artifact: Artifact }
impl Item {
    fn parts(&self, s: &Settings) -> u64 { part_count(self.artifact.stamp.bytes, limit(s)) }
    fn receipt(&self, part: u64) -> Receipt { Receipt { source: self.source, variant: self.variant, part } }
    fn name(&self, s: &Settings, part: u64) -> String {
        let name = filename(&self.artifact.path);
        if self.parts(s) > 1 { format!("{name}.{part:03}") } else { name }
    }
    fn done(&self, s: &Settings, journal: &Journal) -> bool {
        (1..=self.parts(s)).all(|part| journal.confirmed.contains(&self.receipt(part)))
    }
}
fn limit(s: &Settings) -> u64 {
    if s.use_forumclone { s.split_size as u64 * 1000 * 1024 * 1024 } else { u64::MAX }
}
fn part_count(size: u64, limit: u64) -> u64 { 1 + (size - 1) / limit }
fn root(id: u64) -> PathBuf { data_root().join("transfers").join(id.to_string()) }
pub fn cleanup(id: u64) -> Result<(), String> {
    let path = root(id);
    if path.exists() { fs::remove_dir_all(path).map_err(|e| e.to_string())?; }
    Ok(())
}
fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let parent = path.parent().ok_or("Missing checkpoint directory")?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    serde_json::to_writer(&mut temp, value).map_err(|e| e.to_string())?;
    temp.flush().map_err(|e| e.to_string())?;
    temp.as_file().sync_all().map_err(|e| e.to_string())?;
    temp.persist(path).map_err(|e| e.error.to_string())?;
    Ok(())
}
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    serde_json::from_reader(BufReader::new(file)).map_err(|e| format!("{}: {e}", path.display()))
}
#[derive(Serialize, Deserialize)]
struct JournalRecord {
    #[serde(flatten)]
    receipt: Receipt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote: Option<RemoteReceipt>,
}
struct Journal { confirmed: BTreeSet<Receipt>, remote: BTreeMap<Receipt, RemoteReceipt>, file: File }
impl Journal {
    fn open(path: &Path) -> Result<Self, String> {
        let mut file = OpenOptions::new().create(true).read(true).write(true).truncate(false).open(path).map_err(|e| e.to_string())?;
        let mut confirmed = BTreeSet::new();
        let mut remote = BTreeMap::new();
        let mut offset = 0u64;
        {
            let mut reader = BufReader::new(&file);
            let mut line = Vec::new();
            loop {
                line.clear();
                let size = reader.read_until(b'\n', &mut line).map_err(|e| e.to_string())?;
                if size == 0 { break; }
                // A power loss can truncate the last record. Only complete records count.
                if line.last() != Some(&b'\n') { break; }
                let record: JournalRecord = serde_json::from_slice(&line).map_err(|e| format!("Invalid upload checkpoint: {e}"))?;
                confirmed.insert(record.receipt);
                if let Some(r) = record.remote {
                    if remote.insert(record.receipt,r.clone()).is_some_and(|prev| prev != r) {
                        return Err("Conflicting remote message acknowledgements; verify destination".into());
                    }
                }
                offset += size as u64;
            }
        }
        file.set_len(offset).map_err(|e| e.to_string())?;
        file.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
        Ok(Self { confirmed, remote, file })
    }
    fn record(&mut self, receipt: Receipt) -> Result<(), String> {
        if self.confirmed.contains(&receipt) { return Ok(()); }
        self.append(receipt, None)
    }
    fn record_remote(&mut self, receipt: Receipt, remote: RemoteReceipt) -> Result<(), String> {
        if let Some(previous)=self.remote.get(&receipt) {
            if previous != &remote { return Err("Conflicting remote receipt; verify destination".into()); }
            return Ok(());
        }
        self.append(receipt, Some(remote))
    }
    fn append(&mut self, receipt: Receipt, remote: Option<RemoteReceipt>) -> Result<(),String>{
        let mut line = serde_json::to_vec(&JournalRecord { receipt,remote:remote.clone() }).map_err(|e| e.to_string())?;
        line.push(b'\n');
        self.file.write_all(&line).map_err(|e| e.to_string())?;
        self.file.sync_data().map_err(|e| e.to_string())?;
        self.confirmed.insert(receipt);
        if let Some(r)=remote { self.remote.insert(receipt,r); }
        Ok(())
    }
}
fn pause(stop: &AtomicBool) -> Result<(), String> {
    if stop.load(Ordering::Relaxed) { Err("Transfer paused before starting next file or part".into()) } else { Ok(()) }
}
pub fn run(job: &Job, tx: &Sender<Event>, ctx: &egui::Context, stop: &AtomicBool) -> Result<String, String> {
    let to = match &job.action {
        Action::Upload { to, .. } | Action::MusicUpload { to, .. } | Action::ConvertUpload { to, .. } | Action::FolderUpload { to, .. } => to,
        _ => return Err("Not an upload job".into()),
    };
    let dir = root(job.id);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let plan_path = dir.join("plan.json");
    let key = serde_json::to_value((&job.action, &job.settings)).map_err(|e| e.to_string())?;
    let plan = if plan_path.exists() {
        let plan: Plan = read_json(&plan_path)?;
        if plan.version != 1 || serde_json::from_value::<(Action, Settings)>(plan.key.clone()).ok().and_then(|v| serde_json::to_value(v).ok()).as_ref() != Some(&key) { return Err("Upload checkpoint belongs to a different job/options. Check destination and queue a new job.".into()); }
        plan
    } else {
        pause(stop)?;
        let convert_only = matches!(&job.action, Action::ConvertUpload { .. });
        let (files, music) = match &job.action {
            Action::Upload { files, .. } => (files.clone(), false),
            Action::MusicUpload { file, .. } => (vec![file.clone()], true),
            Action::ConvertUpload { roots, recursive, .. } => (worker::collect_files(roots, *recursive)?, true),
            Action::FolderUpload { roots, recursive, music, .. } => (worker::collect_files(roots, *recursive)?, *music),
            _ => unreachable!(),
        };
        let files = if music { music_sources(files) } else { files };
        if files.is_empty() { return Err("No files to upload".into()); }
        let mut sources = Vec::with_capacity(files.len());
        for path in files {
            let stamp = Stamp::read(&path)?;
            sources.push(Source { music: music && (if convert_only { is_flac(&path) } else { is_music(&path) }), convert_only, stamp, path });
        }
        let plan = Plan { version: 1, key, sources };
        write_json(&plan_path, &plan)?;
        plan
    };
    let mut journal = Journal::open(&dir.join("confirmed.jsonl"))?;
    worker::log(tx, ctx, format!("Upload checkpoint: {} sources, {} confirmed files/parts.\n", plan.sources.len(), journal.confirmed.len()));
    let result = run_plan(job, to, &dir, &plan, &mut journal, tx, ctx, stop);
    match result {
        Ok(()) => Ok(format!("All {} source file(s) confirmed ({} Telegram files/parts)", plan.sources.len(), journal.confirmed.len())),
        Err(e) => Err(format!("{e}\n{} confirmed file/part receipt(s) retained locally. Verify any in-flight sends before retrying.", journal.confirmed.len())),
    }
}

fn artifacts(s: &Settings, dir: &Path, source: &Source, index: usize, tx: &Sender<Event>, ctx: &egui::Context, stop: &AtomicBool) -> Result<Vec<Artifact>, String> {
    if !source.music { return Ok(vec![Artifact { path: source.path.clone(), stamp: source.stamp.clone() }]); }
    let music_dir = dir.join(format!("music-{index}"));
    let prepared = music_dir.join("prepared.json");
    if prepared.exists() { return read_json(&prepared); }
    pause(stop)?;
    source.stamp.check(&source.path)?;
    // Only the app's own directory is replaced after an incomplete preparation.
    if music_dir.exists() { fs::remove_dir_all(&music_dir).map_err(|e| e.to_string())?; }
    fs::create_dir_all(&music_dir).map_err(|e| e.to_string())?;
    let outputs = if source.convert_only {
        crate::music::prepare_conversion_pair(s, &source.path, &music_dir, tx, ctx)?
    } else {
        crate::music::prepare(s, &source.path, &music_dir, tx, ctx)?
    };
    source.stamp.check(&source.path)?;
    let mut artifacts = Vec::new();
    for path in outputs { artifacts.push(Artifact { stamp: Stamp::read(&path)?, path }); }
    write_json(&prepared, &artifacts)?;
    Ok(artifacts)
}

fn stage_catalog(s:&Settings,to:&Destination,source:&Source,index:usize,prepared:&[Artifact],journal:&Journal,tx:&Sender<Event>,ctx:&egui::Context) {
    if !s.replay_catalog { return; }
    let mut variants=Vec::new();
    let mut missing=0;
    for (variant,artifact) in prepared.iter().enumerate() {
        if !catalog::audio_name(&filename(&artifact.path)) || part_count(artifact.stamp.bytes,limit(s)) != 1 || !artifact.path.is_file() { continue; }
        let receipt=Receipt{source:index,variant,part:1};
        if let Some(r)=journal.remote.get(&receipt).filter(|r| r.valid(to) && r.file==filename(&artifact.path) && r.bytes==artifact.stamp.bytes) {
            if artifact.stamp.check(&artifact.path).is_ok() { variants.push((artifact.path.clone(),r.clone())); }
        } else { missing+=1; }
    }
    if missing>0 { worker::log(tx,ctx,format!("Replay catalog: {missing} audio file(s) have no exact server ID receipt; scan the source to index them (ForumClone 0.3.6+ required for automatic capture).\n")); }
    if !variants.is_empty() {
        match catalog::stage_uploads(s,to,&variants,&source.path,prepared.len()>1,tx,ctx) {
            Ok(n)=>worker::log(tx,ctx,format!("Replay catalog: {n} confirmed audio variant(s) saved locally, ready to publish.\n")),
            Err(e)=>worker::log(tx,ctx,format!("Replay catalog staging failed: {e}. Audio uploads remain confirmed; scan the source later.\n")),
        }
    }
}

fn run_plan(job: &Job, to: &Destination, dir: &Path, plan: &Plan, journal: &mut Journal, tx: &Sender<Event>, ctx: &egui::Context, stop: &AtomicBool) -> Result<(), String> {
    let s = &job.settings;
    // Bounded batches give same-session queries a chance between uploads, without
    // giving up the configured concurrency for normal (non-split) files.
    let max_batch = if s.browse_namespace.is_empty() || s.browse_namespace.eq_ignore_ascii_case(&s.namespace) {
        (s.parallel as usize * 2).clamp(2, 16)
    } else { (s.parallel as usize * 4).clamp(4, 32) };
    let mut batch = Vec::<Item>::new();
    let mut names = BTreeSet::<String>::new();
    for (index, source) in plan.sources.iter().enumerate() {
        pause(stop)?;
        if !batch.is_empty() && (source.music || crate::session::has_waiting_read(&s.namespace)) {
            send_batch(s, to, &batch, journal, tx, ctx, stop)?;
            batch.clear(); names.clear();
        }
        let reused = source.music && dir.join(format!("music-{index}")).join("prepared.json").exists();
        let prepared = artifacts(s, dir, source, index, tx, ctx, stop)?;
        if reused && !job.music_reports.iter().any(|r| r.source.as_str() == &*source.path.to_string_lossy()) {
            let _ = tx.send(Event::MusicReport(MusicReport { source: source.path.to_string_lossy().into_owned(), detail: "Validated variants restored from upload checkpoint".into(), variants: prepared.len(), confirmed: false }));
        }
        for (variant, artifact) in prepared.into_iter().enumerate() {
            let item = Item { source: index, variant, artifact };
            if item.done(s, journal) {
                worker::log(tx, ctx, format!("Already confirmed; skipping {}\n", filename(&item.artifact.path)));
                continue;
            }
            source.stamp.check(&source.path)?;
            item.artifact.stamp.check(&item.artifact.path)?;
            if item.parts(s) > 1 {
                if !batch.is_empty() { send_batch(s, to, &batch, journal, tx, ctx, stop)?; batch.clear(); names.clear(); }
                if (1..=item.parts(s)).any(|p| journal.confirmed.contains(&item.receipt(p))) {
                    resume_parts(s, to, dir, &item, journal, tx, ctx, stop)?;
                } else { send_batch(s, to, std::slice::from_ref(&item), journal, tx, ctx, stop)?; }
            } else {
                let name = filename(&item.artifact.path).to_lowercase();
                // ForumClone receipts contain the basename, not its full path. Do not mix collisions.
                if batch.len() >= max_batch || names.contains(&name) {
                    send_batch(s, to, &batch, journal, tx, ctx, stop)?;
                    batch.clear(); names.clear();
                }
                batch.push(item); names.insert(name);
            }
        }
        if source.music {
            if !batch.is_empty() { send_batch(s, to, &batch, journal, tx, ctx, stop)?; batch.clear(); names.clear(); }
            // Retain the small prepared manifest across interruptions but release large files once all variants are confirmed.
            let prepared: Vec<Artifact> = read_json(&dir.join(format!("music-{index}")).join("prepared.json"))?;
            stage_catalog(s,to,source,index,&prepared,journal,tx,ctx);
            let _ = tx.send(Event::MusicConfirmed(source.path.to_string_lossy().into_owned()));
            crate::perf::background_notification(ctx);
            for artifact in prepared { let _ = fs::remove_file(artifact.path); }
        }
    }
    if !batch.is_empty() { send_batch(s, to, &batch, journal, tx, ctx, stop)?; }
    for (index,source) in plan.sources.iter().enumerate().filter(|(_,source)| !source.music && catalog::audio_name(&filename(&source.path))) {
        let artifact=Artifact{path:source.path.clone(),stamp:source.stamp.clone()};
        stage_catalog(s,to,source,index,&[artifact],journal,tx,ctx);
    }
    Ok(())
}
fn send_batch(s: &Settings, to: &Destination, batch: &[Item], journal: &mut Journal, tx: &Sender<Event>, ctx: &egui::Context, stop: &AtomicBool) -> Result<(), String> {
    if batch.is_empty() { return Ok(()); }
    let paths: Vec<_> = batch.iter().map(|i| i.artifact.path.clone()).collect();
    let mut offset = 0;
    for paths in worker::upload_batches(&paths) {
        pause(stop)?;
        let items = &batch[offset..offset+paths.len()];
        offset += paths.len();
        let mut expected = BTreeMap::<String, Receipt>::new();
        let mut expected_bytes = BTreeMap::<String,u64>::new();
        for item in items {
            item.artifact.stamp.check(&item.artifact.path)?;
            for part in 1..=item.parts(s) {
                let name=item.name(s,part);
                if expected.insert(name.clone(), item.receipt(part)).is_some() { return Err("Ambiguous filenames in upload batch".into()); }
                let offset=(part-1).saturating_mul(limit(s));
                expected_bytes.insert(name,(item.artifact.stamp.bytes-offset).min(limit(s)));
            }
        }
        let total = items.iter().map(|i| i.artifact.stamp.bytes).sum();
        send(s, to, paths, total, false, &expected, &expected_bytes, journal, tx, ctx, stop)?;
    }
    Ok(())
}

fn send(s: &Settings, to: &Destination, paths: &[PathBuf], total: u64, document: bool, expected: &BTreeMap<String, Receipt>, expected_bytes: &BTreeMap<String,u64>, journal: &mut Journal, tx: &Sender<Event>, ctx: &egui::Context, stop: &AtomicBool) -> Result<(), String> {
    pause(stop)?;
    let _ = tx.send(Event::Batch { total });
    let mut c = worker::tdl(s)?;
    if s.use_forumclone {
        c.args(["forumclone", "upload"]);
        worker::target_args(&mut c, to); worker::transfer_args(&mut c, s);
        c.arg("--split-size").arg(s.split_size.to_string()).arg("--apply");
        if document { c.arg("--document"); }
        for file in paths { c.arg("-p").arg(file); }
    } else {
        c.arg("up"); worker::target_args(&mut c, to); worker::transfer_args(&mut c, s);
        for file in paths { c.arg("-p").arg(worker::csv_path(file)); }
    }
    let result = worker::transfer(s, &mut c, tx, ctx, stop, &mut |name| {
        if s.use_forumclone {
            if let Some(line)=name.strip_prefix('\u{2}') {
                if let Some(remote)=catalog::parse_receipt(line) {
                    if let Some(receipt)=expected.get(&remote.file).filter(|_| remote.valid(to) && expected_bytes.get(&remote.file)==Some(&remote.bytes)) {
                        journal.record_remote(*receipt,remote)?;
                    }
                }
            } else if let Some(receipt) = expected.get(name) { journal.record(*receipt)?; }
        }
        Ok(())
    });
    if let Err(e) = result {
        let pending: Vec<_> = expected.iter().filter(|(_, receipt)| !journal.confirmed.contains(*receipt)).map(|(name, _)| name.as_str()).collect();
        let names = pending.iter().take(24).copied().collect::<Vec<_>>().join("; ");
        worker::log(tx, ctx, format!("Unconfirmed entries in this batch ({}): {}{}\n", pending.len(), names, if pending.len() > 24 { "; …" } else { "" }));
        return Err(format!("{e}\nUnconfirmed in current batch ({}): {names}", pending.len()));
    }
    // ForumClone's successful exit means all planned files were server-confirmed.
    // Standard TDL lacks the same per-part acknowledgement log: record only on success.
    for receipt in expected.values() { journal.record(*receipt)?; }
    Ok(())
}

fn resume_parts(s: &Settings, to: &Destination, dir: &Path, item: &Item, journal: &mut Journal, tx: &Sender<Event>, ctx: &egui::Context, stop: &AtomicBool) -> Result<(), String> {
    let count = item.parts(s);
    let chunk = limit(s);
    let mut input = File::open(&item.artifact.path).map_err(|e| e.to_string())?;
    worker::log(tx, ctx, format!("Resuming split file {}: only unconfirmed parts will be staged and sent.\n", filename(&item.artifact.path)));
    // A previous crash may leave this one temporary chunk behind. The original source is never changed.
    let staging = dir.join("resume-part");
    if staging.exists() { fs::remove_dir_all(&staging).map_err(|e| e.to_string())?; }
    fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    for part in 1..=count {
        pause(stop)?;
        let receipt = item.receipt(part);
        let name = item.name(s, part);
        if journal.confirmed.contains(&receipt) { worker::log(tx, ctx, format!("Already confirmed; skipping {name}\n")); continue; }
        item.artifact.stamp.check(&item.artifact.path)?;
        let offset = (part - 1) * chunk;
        let size = (item.artifact.stamp.bytes - offset).min(chunk);
        let free = fs2::available_space(&staging).map_err(|e| e.to_string())?;
        if free < size { return Err(format!("Resuming {name} requires {} of temporary disk space", bytes(size))); }
        let temp = tempfile::tempdir_in(&staging).map_err(|e| e.to_string())?;
        let path = temp.path().join(&name);
        input.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
        let mut out = File::create(&path).map_err(|e| e.to_string())?;
        let mut buffer = vec![0u8; 1024 * 1024];
        let mut remaining = size;
        while remaining != 0 {
            pause(stop)?;
            let n = remaining.min(buffer.len() as u64) as usize;
            input.read_exact(&mut buffer[..n]).map_err(|e| e.to_string())?;
            out.write_all(&buffer[..n]).map_err(|e| e.to_string())?;
            remaining -= n as u64;
        }
        out.sync_all().map_err(|e| e.to_string())?;
        drop(out);
        item.artifact.stamp.check(&item.artifact.path)?;
        let expected_bytes = BTreeMap::from([(name.clone(),size)]);
        let expected = BTreeMap::from([(name, receipt)]);
        // Force binary document and keep the exact ForumClone suffix; it is <= split limit.
        send(s, to, &[path], size, true, &expected, &expected_bytes, journal, tx, ctx, stop)?;
    }
    let _ = fs::remove_dir_all(staging);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checkpoint_survives_reopen_and_ignores_torn_last_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let receipt = Receipt { source: 0, variant: 1, part: 7 };
        { let mut j = Journal::open(&path).unwrap(); j.record(receipt).unwrap(); j.record(receipt).unwrap(); }
        OpenOptions::new().append(true).open(&path).unwrap().write_all(b"{\"source\":").unwrap();
        let mut j = Journal::open(&path).unwrap();
        assert_eq!(j.confirmed.len(), 1);
        assert!(j.confirmed.contains(&receipt));
        j.record(Receipt { part: 8, ..receipt }).unwrap();
        drop(j);
        assert_eq!(Journal::open(&path).unwrap().confirmed.len(), 2);
    }
    #[test]
    fn legacy_checkpoint_and_exact_remote_receipt_coexist() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let receipt = Receipt { source: 0, variant: 0, part: 1 };
        fs::write(&path, format!("{}\n", serde_json::to_string(&receipt).unwrap())).unwrap();
        let remote = RemoteReceipt { peer: "channel".into(), chat: 12345, topic: 42, message: 100,
            file: "Song.flac".into(), bytes: 42, document: 98765 };
        {
            let mut j = Journal::open(&path).unwrap();
            assert!(j.confirmed.contains(&receipt));
            assert!(j.remote.is_empty());
            j.record_remote(receipt, remote.clone()).unwrap();
            j.record(receipt).unwrap();
        }
        let mut j = Journal::open(&path).unwrap();
        assert_eq!(j.remote.get(&receipt), Some(&remote));
        assert_eq!(j.confirmed.len(), 1);
        let mut conflicting = remote.clone();
        conflicting.message += 1;
        assert!(j.record_remote(receipt, conflicting).is_err());
    }
    #[test]
    fn split_names_match_forumclone_and_skip_confirmed_parts() {
        let s = Settings { split_size: 2, ..Settings::default() };
        let dir = tempfile::tempdir().unwrap();
        let item = Item { source: 0, variant: 0, artifact: Artifact { path: PathBuf::from("film.mkv"), stamp: Stamp {bytes: limit(&s)*2 + 1, modified_secs: 1, modified_nanos: 0 } } };
        assert_eq!(item.parts(&s), 3);
        assert_eq!(item.name(&s, 2), "film.mkv.002");
        let mut journal = Journal::open(&dir.path().join("receipts")).unwrap();
        for p in [1, 3] { journal.record(item.receipt(p)).unwrap(); }
        assert!(!item.done(&s, &journal));
        assert_eq!((1..=item.parts(&s)).filter(|&p| !journal.confirmed.contains(&item.receipt(p))).collect::<Vec<_>>(), vec![2]);
        journal.record(item.receipt(2)).unwrap();
        assert!(item.done(&s, &journal));
    }
}
