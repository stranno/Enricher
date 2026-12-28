use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Settings {
    pub tdl: String,
    pub namespace: String,
    pub browse_namespace: String,
    pub ffmpeg: String,
    pub ffprobe: String,
    pub flame: String,
    pub threads: u32,
    pub parallel: u32,
    pub split_size: u32,
    pub bitrate: u32,
    pub use_forumclone: bool,
    pub recent_limit: u32,
    pub ntp: String,
    pub clock_fallback: bool,
    pub reconnect_secs: u32,
    pub query_secs: u32,
    pub tdl_debug: bool,
    pub auto_music: bool,
    pub replay_catalog: bool,
    pub online_tags: bool,
    pub online_art: bool,
    pub online_lyrics: bool,
    pub replay_gain: bool,
    pub recursive: bool,
    pub auto_browse: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            tdl: "tdl.exe".into(), namespace: "default".into(), browse_namespace: String::new(),
            ffmpeg: "ffmpeg.exe".into(), ffprobe: "ffprobe.exe".into(),
            flame: "flame.exe".into(), threads: 4, parallel: 1,
            split_size: 4, bitrate: 128, use_forumclone: true, recent_limit: 200,
            ntp: String::new(), clock_fallback: true, reconnect_secs: 60, query_secs: 180, tdl_debug: false,
            auto_music: true, replay_catalog: true, online_tags: true, online_art: true, online_lyrics: true,
            replay_gain: true, recursive: true, auto_browse: true,
        }
    }
}

impl Settings {
    pub fn normalize(&mut self) {
        self.threads = self.threads.clamp(1, 32);
        self.parallel = self.parallel.clamp(1, 8);
        self.recent_limit = self.recent_limit.clamp(10, 5000);
        self.reconnect_secs = self.reconnect_secs.clamp(10, 600);
        self.query_secs = self.query_secs.clamp(15, 1800);
        self.ntp = self.ntp.trim().to_owned();
        if ![2, 4].contains(&self.split_size) { self.split_size = 4; }
        if ![64, 80, 96, 112, 128, 160, 192, 224, 256, 320].contains(&self.bitrate) {
            self.bitrate = 128;
        }
        self.namespace = self.namespace.trim().to_owned();
        if self.namespace.is_empty() { self.namespace = "default".into(); }
        self.browse_namespace = self.browse_namespace.trim().to_owned();
        if self.browse_namespace.eq_ignore_ascii_case(&self.namespace) { self.browse_namespace.clear(); }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Chat {
    pub id: i64,
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub visible_name: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub topics: Vec<Topic>,
}
impl Chat {
    pub fn name(&self) -> String {
        if !self.visible_name.is_empty() { self.visible_name.clone() }
        else if !self.username.is_empty() { format!("@{}", self.username) }
        else { self.id.to_string() }
    }
}
#[derive(Clone, Debug, Deserialize)]
pub struct Topic {
    pub id: i64,
    pub title: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Destination {
    pub chat: i64,
    pub topic: Option<i64>,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_title: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteFile {
    pub id: i64,
    #[serde(default)]
    pub file: String,
    #[serde(flatten)]
    pub other: BTreeMap<String, serde_json::Value>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Export {
    pub id: i64,
    pub messages: Vec<RemoteFile>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Action {
    Upload { files: Vec<PathBuf>, to: Destination },
    MusicUpload { file: PathBuf, to: Destination },
    ConvertUpload { roots: Vec<PathBuf>, to: Destination, recursive: bool },
    FolderUpload { roots: Vec<PathBuf>, to: Destination, recursive: bool, music: bool },
    FolderTopics { root: PathBuf, to: Destination, recursive: bool },
    Enrich { file: PathBuf, folder: PathBuf },
    EnrichInPlace { file: PathBuf },
    Download { export: Export, folder: PathBuf, from: String },
    Probe { file: PathBuf },
    Convert { file: PathBuf, folder: PathBuf },
    Forward { from: Destination, to: Destination },
    CopyRemote { export: Export, from: Destination, to: Destination },
    CreateTopic { to: Destination },
    CatalogScan { from: Destination, selected: Vec<i64>, #[serde(default)] full: bool },
    CatalogPublish { to: Destination },
    CopyLocal { files: Vec<PathBuf>, folder: PathBuf },
}
impl Action {
    pub fn is_transfer(&self) -> bool {
        matches!(self, Self::Upload { .. } | Self::MusicUpload { .. } | Self::ConvertUpload { .. } | Self::FolderUpload { .. } | Self::FolderTopics { .. } | Self::Download { .. } | Self::Forward { .. } | Self::CopyRemote { .. } | Self::CreateTopic { .. } | Self::CatalogScan { .. } | Self::CatalogPublish { .. })
    }
    pub fn is_checkpointed_upload(&self) -> bool {
        matches!(self, Self::Upload { .. } | Self::MusicUpload { .. } | Self::ConvertUpload { .. } | Self::FolderUpload { .. })
    }
    pub fn destination_mut(&mut self) -> Option<&mut Destination> {
        match self {
            Self::Upload { to, .. } | Self::MusicUpload { to, .. } | Self::ConvertUpload { to, .. } | Self::FolderUpload { to, .. }
            | Self::FolderTopics { to, .. } | Self::Forward { to, .. } | Self::CopyRemote { to, .. }
            | Self::CreateTopic { to } | Self::CatalogPublish { to } => Some(to),
            _ => None,
        }
    }
    pub fn destination(&self) -> Option<&Destination> {
        match self {
            Self::Upload { to, .. } | Self::MusicUpload { to, .. } | Self::ConvertUpload { to, .. } | Self::FolderUpload { to, .. }
            | Self::FolderTopics { to, .. } | Self::Forward { to, .. } | Self::CopyRemote { to, .. }
            | Self::CreateTopic { to } | Self::CatalogPublish { to } => Some(to),
            _ => None,
        }
    }
    pub fn label(&self) -> String {
        match self {
            Self::Upload { files, to } => format!("Upload {} file(s) → {}", files.len(), to.label),
            Self::MusicUpload { file, to } => format!("Music · {} → {}", filename(file), to.label),
            Self::ConvertUpload { roots, to, .. } => format!("Convert & transfer {} selection(s) → {}", roots.len(), to.label),
            Self::FolderUpload { roots, to, .. } => format!("Upload {} selection(s) → {}", roots.len(), to.label),
            Self::FolderTopics { root, to, .. } => format!("Folders → topics · {} → {}", filename(root), to.label),
            Self::Enrich { file, .. } => format!("Enrich · {}", filename(file)),
            Self::EnrichInPlace { file } => format!("Enrich original · {}", filename(file)),
            Self::Download { export, folder, from } => format!("Download {} file(s) · {} → {}", export.messages.len(), from, folder.display()),
            Self::Probe { file } => format!("Inspect {}", filename(file)),
            Self::Convert { file, .. } => format!("FLAME · {}", filename(file)),
            Self::Forward { from, to } => format!("Copy media · {} → {}", from.label, to.label),
            Self::CopyRemote { export, from, to } => format!("Copy {} messages · {} → {}", export.messages.len(), from.label, to.label),
            Self::CreateTopic { to } => format!("Create topic · {}", to.label),
            Self::CatalogScan { from, selected, .. } => format!("Replay catalog scan · {} · {}", from.label, if selected.is_empty() { "source".into() } else { format!("{} selected", selected.len()) }),
            Self::CatalogPublish { to } => format!("Publish Replay catalog → {}", to.label),
            Self::CopyLocal { files, folder } => format!("Copy {} local files → {}", files.len(), folder.display()),
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Status { Pending, Running, Paused, Done, Failed, Review }
impl Status {
    pub fn name(self) -> &'static str {
        match self { Self::Pending => "Queued", Self::Running => "Running", Self::Done => "Done",
            Self::Paused => "Paused", Self::Failed => "Failed", Self::Review => "Check destination" }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MusicReport {
    pub source: String,
    pub detail: String,
    pub variants: usize,
    #[serde(default)]
    pub confirmed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    pub id: u64,
    pub action: Action,
    pub settings: Settings,
    pub status: Status,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub music_reports: Vec<MusicReport>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteLocation {
    pub chat: Option<i64>,
    pub destination: Option<Destination>,
    pub expanded: Vec<i64>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum BrowserTab { Local(usize), Telegram(usize) }

#[derive(Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub settings: Settings,
    pub jobs: Vec<Job>,
    pub next_id: u64,
    pub local_paths: Vec<PathBuf>,
    pub local_expanded: Vec<Vec<PathBuf>>,
    pub remote_locations: Vec<RemoteLocation>,
    pub panes: [Vec<BrowserTab>; 2],
    pub pane_active: [usize; 2],
    pub classic: bool,
    pub minimize_to_tray: bool,
}
impl Default for State {
    fn default() -> Self {
        Self { settings: Settings::default(), jobs: vec![], next_id: 1,
            local_paths: vec![std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))],
            local_expanded: vec![], remote_locations: vec![], panes: [vec![], vec![]], pane_active: [0, 0], classic: true, minimize_to_tray: false }
    }
}

pub fn data_root() -> PathBuf {
    if let Some(dir) = std::env::var_os("LOCALAPPDATA") { return PathBuf::from(dir).join("Enricher"); }
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME") { return PathBuf::from(dir).join("enricher"); }
    if let Some(home) = std::env::var_os("HOME") { return PathBuf::from(home).join(".local/share/enricher"); }
    PathBuf::from(".enricher")
}

pub struct Store { pub root: PathBuf, _lock: File }
impl Store {
    pub fn open(root: PathBuf) -> Result<Self, String> {
        fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        let lock = OpenOptions::new().create(true).truncate(false).read(true).write(true)
            .open(root.join("session.lock")).map_err(|e| e.to_string())?;
        fs2::FileExt::try_lock_exclusive(&lock)
            .map_err(|_| "Another Enricher instance uses this workspace. Close it first.".to_owned())?;
        Ok(Self { root, _lock: lock })
    }
    pub fn load(&self) -> Result<State, String> {
        let path = self.root.join("state.json");
        match File::open(&path) {
            Ok(file) => {
                let mut s: State = serde_json::from_reader(io::BufReader::new(file))
                    .map_err(|e| format!("Cannot read {}: {e}. Original left unchanged.", path.display()))?;
                s.settings.normalize();
                if s.local_paths.is_empty() { s.local_paths = State::default().local_paths; }
                s.next_id = s.next_id.max(s.jobs.iter().map(|j| j.id.saturating_add(1)).max().unwrap_or(1));
                for j in &mut s.jobs {
                    j.settings.normalize();
                    if j.status == Status::Running {
                        j.status = Status::Review;
                        j.detail = "Previous run stopped while active. Check results before retrying.".into();
                    }
                }
                Ok(s)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(e.to_string()),
        }
    }
    pub fn save(&self, state: &State) -> Result<(), String> {
        let mut temp = tempfile::NamedTempFile::new_in(&self.root).map_err(|e| e.to_string())?;
        serde_json::to_writer_pretty(&mut temp, state).map_err(|e| e.to_string())?;
        temp.flush().map_err(|e| e.to_string())?;
        temp.as_file().sync_all().map_err(|e| e.to_string())?;
        temp.persist(self.root.join("state.json")).map_err(|e| e.error.to_string())?;
        Ok(())
    }
}

pub fn is_music(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e|
        ["flac", "mp3"].iter().any(|x| e.eq_ignore_ascii_case(x)))
}
pub fn is_flac(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("flac"))
}
pub fn music_sources(files: Vec<PathBuf>) -> Vec<PathBuf> {
    let identity = |p: &Path| (p.parent().map(|p| p.to_string_lossy().to_lowercase()).unwrap_or_default(),
        p.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default());
    let lossless: std::collections::BTreeSet<_> = files.iter().filter(|p| is_flac(p)).map(|p| identity(p)).collect();
    files.into_iter().filter(|p| {
        let mp3 = p.extension().and_then(|e| e.to_str()).is_some_and(|v| v.eq_ignore_ascii_case("mp3"));
        !mp3 || !lossless.contains(&identity(p))
    }).collect()
}
pub fn filename(p: &Path) -> String {
    p.file_name().unwrap_or(p.as_os_str()).to_string_lossy().into_owned()
}
pub fn bytes(n: u64) -> String {
    if n < 1024 { format!("{n} B") }
    else if n < 1024 * 1024 { format!("{:.1} KiB", n as f64 / 1024.0) }
    else if n < 1024 * 1024 * 1024 { format!("{:.1} MiB", n as f64 / 1048576.0) }
    else { format!("{:.2} GiB", n as f64 / 1073741824.0) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn interrupted_queue_requires_review() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().into()).unwrap();
        let mut s = State::default();
        s.jobs.push(Job { id: 8, action: Action::Probe { file: "x.flac".into() },
            settings: s.settings.clone(), status: Status::Running, detail: String::new(), music_reports: vec![] });
        store.save(&s).unwrap();
        let restored = store.load().unwrap();
        assert_eq!(restored.jobs[0].status, Status::Review);
        assert_eq!(restored.next_id, 9);
        assert!(Store::open(dir.path().into()).is_err());
    }
    #[test]
    fn old_settings_get_music_defaults() {
        let s: Settings = serde_json::from_str(r#"{"namespace":"default","bitrate":192}"#).unwrap();
        assert_eq!(s.bitrate, 192);
        assert!(s.auto_music);
        // A missing clock setting now defaults to system time. An explicit
        // NTP host from an older configuration must still be preserved.
        assert!(s.ntp.is_empty());
        assert!(s.clock_fallback);
        let explicit: Settings = serde_json::from_str(r#"{"ntp":"pool.ntp.org"}"#).unwrap();
        assert_eq!(explicit.ntp, "pool.ntp.org");
    }
    #[test]
    fn companion_selection_does_not_send_duplicate_mp3() {
        let files = vec![PathBuf::from("a/Song.FLAC"), PathBuf::from("a/Song.mp3"), PathBuf::from("b/Song.mp3"), PathBuf::from("a/other.ogg")];
        let result = music_sources(files);
        assert_eq!(result, vec![PathBuf::from("a/Song.FLAC"), PathBuf::from("b/Song.mp3"), PathBuf::from("a/other.ogg")]);
    }
    #[test]
    fn tdl_export_keeps_fields_for_download() {
        let ex: Export = serde_json::from_str(r#"{"id":123,"messages":[{"id":40,"file":"Música.flac","type":"document","date":1234}]}"#).unwrap();
        assert_eq!(ex.messages[0].file, "Música.flac");
        assert_eq!(ex.messages[0].other["type"], "document");
        assert_eq!(serde_json::to_value(ex).unwrap()["messages"][0]["id"], 40);
    }
}

#[cfg(test)]
mod classic_migration_tests {
    use super::*;
    #[test]
    fn old_checkpoint_and_state_defaults() {
        let settings = Settings { ntp: "pool.ntp.org".into(), ..Settings::default() };
        let action = Action::Upload { files: vec![PathBuf::from("music.flac")],
            to: Destination { chat: 12, topic: Some(3), label: "Music".into(), pending_title: None } };
        let mut old = serde_json::to_value((&action, &settings)).unwrap();
        old[1].as_object_mut().unwrap().remove("clock_fallback");
        let decoded: (Action, Settings) = serde_json::from_value(old).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), serde_json::to_value((&action, &settings)).unwrap());
        let state: State = serde_json::from_str("{}").unwrap();
        assert!(state.classic);
        assert!(!state.minimize_to_tray);
        assert!(state.settings.ntp.is_empty());
    }

    #[test]
    fn tray_preference_round_trips() {
        let mut state = State::default();
        state.minimize_to_tray = true;
        let restored: State = serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(restored.minimize_to_tray);
    }
}
