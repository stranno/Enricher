#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod activity;
mod browse_cache;
mod perf;
#[cfg(windows)]
mod tray;
mod model;
mod music;
mod catalog;
mod process;
mod session;
mod upload;
mod worker;

use eframe::egui::{self, Color32, RichText};
use model::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::time::Instant;
use worker::{Event, Outcome, Work};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const ACCENT: Color32 = Color32::from_rgb(99, 212, 181);

struct Entry {
    path: PathBuf,
    name: String,
    dir: bool,
    size: u64,
}
struct LocalTab {
    folder: PathBuf,
    address: String,
    filter: String,
    entries: Vec<Entry>,
    loaded: bool,
    selected: BTreeSet<PathBuf>,
    anchor: Option<PathBuf>,
    error: Option<String>,
    expanded: BTreeSet<PathBuf>,
    tree_cache: HashMap<PathBuf, Vec<PathBuf>>,
    roots: Vec<PathBuf>,
}
impl LocalTab {
    fn new(folder: PathBuf) -> Self {
        let mut tab = Self { address: folder.to_string_lossy().into_owned(), folder,
            filter: String::new(), entries: vec![], loaded: false, selected: BTreeSet::new(), anchor: None, error: None,
            expanded: BTreeSet::new(), tree_cache: HashMap::new(), roots: local_roots() };
        tab.expand_ancestors();
        tab
    }
    fn expand_ancestors(&mut self) {
        self.expanded.extend(self.folder.ancestors().skip(1).map(std::path::Path::to_path_buf));
        if let Some(root) = self.folder.ancestors().last() {
            if !self.roots.iter().any(|p| p == root) { self.roots.push(root.to_path_buf()); }
        }
    }
    // A collapsed branch's expansion state is preserved, but its directory
    // listings are no longer retained. Reopen lazily on the next expansion.
    fn prune_tree_cache(&mut self) {
        let expanded = &self.expanded;
        self.tree_cache.retain(|path, _| path.ancestors().all(|p| expanded.contains(p)));
        if self.tree_cache.capacity() > self.tree_cache.len().saturating_mul(2) + 16 {
            self.tree_cache.shrink_to_fit();
        }
    }
    fn tree_rows(&mut self) -> Vec<(PathBuf, usize, bool)> {
        let mut result = Vec::new();
        let mut stack: Vec<_> = self.roots.iter().rev().cloned().map(|p| (p, 0usize)).collect();
        while let Some((path, depth)) = stack.pop() {
            if result.len() >= 20_000 { break; }
            let expanded = self.expanded.contains(&path);
            if expanded && depth < 64 {
                let children = self.tree_cache.entry(path.clone()).or_insert_with(|| {
                    let mut children = fs::read_dir(&path).ok().into_iter().flatten().filter_map(Result::ok)
                        .filter(|e| e.file_type().map(|ty| ty.is_dir() && !ty.is_symlink()).unwrap_or(false))
                        .map(|e| e.path()).collect::<Vec<_>>();
                    children.sort_by_key(|p| filename(p).to_lowercase());
                    children
                });
                stack.extend(children.iter().rev().cloned().map(|p| (p, depth + 1)));
            }
            result.push((path, depth, expanded));
        }
        result
    }
    fn navigate(&mut self, folder: PathBuf) {
        let folder = if folder.is_absolute() { folder } else {
            self.folder.join(folder)
        };
        if !folder.is_dir() {
            self.error = Some(format!("Directory unavailable: {}", folder.display()));
            return;
        }
        self.folder = folder;
        self.expand_ancestors();
        self.address = self.folder.to_string_lossy().into_owned();
        self.filter.clear();
        self.selected.clear();
        self.anchor = None;
        self.refresh();
    }
    fn refresh(&mut self) {
        self.loaded = true;
        self.tree_cache.remove(&self.folder);
        match fs::read_dir(&self.folder) {
            Ok(dir) => {
                self.error = None;
                self.entries = dir.filter_map(Result::ok).filter_map(|item| {
                    let path = item.path();
                    let ty = item.file_type().ok()?;
                    if !ty.is_dir() && !ty.is_file() { return None; }
                    Some(Entry { name: filename(&path), dir: ty.is_dir(),
                        size: if ty.is_file() { item.metadata().map(|m| m.len()).unwrap_or(0) } else { 0 }, path })
                }).collect();
                self.entries.sort_by(|a, b| b.dir.cmp(&a.dir)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
                if !self.selected.is_empty() {
                    let present: HashSet<&std::path::Path> = self.entries.iter().map(|e| e.path.as_path()).collect();
                    self.selected.retain(|p| present.contains(p.as_path()));
                }
            }
            Err(e) => { self.error = Some(e.to_string()); self.entries = Vec::new(); self.selected.clear(); }
        }
    }
}

#[cfg(windows)]
fn rename_no_replace(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" { fn MoveFileW(existing: *const u16, new: *const u16) -> i32; }
    let from: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    if unsafe { MoveFileW(from.as_ptr(), to.as_ptr()) } != 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}
#[cfg(not(windows))]
fn rename_no_replace(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    if to.symlink_metadata().is_ok() { return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "Destination exists")); }
    fs::rename(from, to)
}

fn local_roots() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" { fn GetLogicalDrives() -> u32; }
        let mask = unsafe { GetLogicalDrives() };
        return (0u32..26).filter(|i| mask & (1u32 << *i) != 0)
            .map(|i| PathBuf::from(format!("{}:\\", (b'A' + i as u8) as char))).collect();
    }
    #[cfg(not(windows))]
    { vec![PathBuf::from("/")] }
}
fn plan_upload(selected: Vec<PathBuf>, to: Destination, music: bool, recursive: bool) -> Vec<Action> {
    if selected.iter().any(|p| p.is_dir()) {
        return vec![Action::FolderUpload { roots: selected, to, recursive, music }];
    }
    let mut result = Vec::new();
    let mut raw = Vec::new();
    let selected = if music { music_sources(selected) } else { selected };
    for file in selected {
        if music && is_music(&file) {
            result.push(Action::MusicUpload { file, to: to.clone() });
        } else { raw.push(file); }
    }
    if !raw.is_empty() { result.push(Action::Upload { files: raw, to }); }
    result
}

struct RemoteTab {
    id: u64,
    chat: Option<i64>,
    destination: Option<Destination>,
    export: Option<Arc<browse_cache::Snapshot>>,
    selected: BTreeSet<i64>,
    anchor: Option<i64>,
    filter: String,
    tree_filter: String,
    expanded: BTreeSet<i64>,
    auto_pending: bool,
}
impl RemoteTab {
    fn new(id: u64, location: RemoteLocation) -> Self {
        Self { id, chat: location.chat, destination: location.destination, export: None,
            selected: BTreeSet::new(), anchor: None, filter: String::new(), tree_filter: String::new(),
            expanded: location.expanded.into_iter().collect(), auto_pending: true }
    }
    fn location(&self) -> RemoteLocation {
        RemoteLocation { chat: self.chat, destination: self.destination.clone(), expanded: self.expanded.iter().copied().collect() }
    }
    fn reset(&mut self) {
        *self = Self::new(self.id, RemoteLocation::default());
    }
    fn choose(&mut self, destination: Destination, cache: &mut browse_cache::RemoteCache) {
        self.chat = Some(destination.chat);
        self.expanded.insert(destination.chat);
        let key = (destination.chat, destination.topic);
        self.export = if destination.pending_title.is_some() {
            None
        } else {
            cache.get(key).or_else(|| {
                self.destination.as_ref().filter(|d| d.pending_title.is_none() && (d.chat, d.topic) == key)
                    .and(self.export.clone())
            })
        };
        self.auto_pending = destination.pending_title.is_none() && self.export.is_none();
        self.destination = Some(destination);
        self.selected.clear();
        self.anchor = None;
        self.filter.clear();
    }
}

fn telegram_tree_row(ui: &mut egui::Ui, depth: usize, expandable: bool, expanded: bool, selected: bool, name: &str, id: &str, icon: &str) -> (bool, bool, bool) {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 25.0), egui::Sense::click());
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    let visuals = ui.visuals();
    if selected { painter.rect_filled(rect, 3.0, visuals.selection.bg_fill); }
    else if response.hovered() { painter.rect_filled(rect, 3.0, visuals.widgets.hovered.bg_fill); }
    let start = rect.left() + 6.0 + depth as f32 * 23.0;
    if depth > 0 {
        let x = rect.left() + 14.0;
        let stroke = egui::Stroke::new(1.0_f32, visuals.widgets.noninteractive.bg_stroke.color);
        painter.line_segment([egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())], stroke);
        painter.line_segment([egui::pos2(x, rect.center().y), egui::pos2(start, rect.center().y)], stroke);
    }
    let arrow = egui::Rect::from_min_size(egui::pos2(start, rect.top()), egui::vec2(20.0, rect.height()));
    if expandable {
        painter.text(arrow.center(), egui::Align2::CENTER_CENTER, if expanded { "▾" } else { "▸" }, egui::FontId::proportional(14.0), visuals.text_color());
    }
    let icon_pos = egui::pos2(start + 23.0, rect.center().y);
    painter.text(icon_pos, egui::Align2::LEFT_CENTER, icon, egui::FontId::proportional(14.0), ACCENT);
    let color = if selected { visuals.selection.stroke.color } else if icon == "□" || icon == "▣" { Color32::from_rgb(240, 212, 131) } else { visuals.text_color() };
    let id_color = Color32::from_rgb(240, 212, 131);
    let id_galley = painter.layout_no_wrap(id.to_owned(), egui::FontId::monospace(11.0), id_color);
    let id_x = rect.right() - id_galley.size().x - 6.0;
    if id_x > icon_pos.x + 60.0 {
        painter.galley(egui::pos2(id_x, rect.center().y - id_galley.size().y * 0.5), id_galley, id_color);
    }
    let label_rect = egui::Rect::from_min_max(egui::pos2(icon_pos.x + 22.0, rect.top()), egui::pos2((id_x - 7.0).max(icon_pos.x + 22.0), rect.bottom()));
    painter.with_clip_rect(label_rect.intersect(rect)).text(label_rect.left_center(), egui::Align2::LEFT_CENTER, name, egui::FontId::proportional(14.0), color);
    let clicked = response.clicked();
    let toggle = clicked && expandable && response.interact_pointer_pos().is_some_and(|p| arrow.contains(p));
    let over = ui.input(|i| i.pointer.interact_pos().is_some_and(|p| rect.intersect(ui.clip_rect()).contains(p)));
    response.on_hover_text(format!("{name} · {id}"));
    (clicked && !toggle, toggle, over)
}

fn apply_theme(ctx: &egui::Context, classic: bool) {
    // Both Enricher palettes are dark. egui's system preference can otherwise
    // switch to its untouched light style when Windows reports its theme
    // on the first frame (or when the OS appearance changes later).
    ctx.set_theme(egui::Theme::Dark);
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert("VGA".into(), Arc::new(egui::FontData::from_static(include_bytes!("../assets/PxPlus_IBM_VGA8.ttf"))));
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts.families.entry(family).or_default().insert(0, "VGA".into());
    }
    ctx.set_fonts(fonts);
    let mut v = egui::Visuals::dark();
    if classic {
        let c = Color32::from_rgb;
        v.panel_fill = c(9, 20, 36);
        v.window_fill = c(16, 34, 57);
        v.extreme_bg_color = c(11, 25, 43);
        v.faint_bg_color = c(16, 34, 57);
        v.override_text_color = Some(c(199, 233, 237));
        v.selection.bg_fill = c(50, 107, 121);
        v.selection.stroke.color = c(230, 255, 249);
        v.widgets.inactive.bg_fill = c(27, 61, 81);
        v.widgets.inactive.weak_bg_fill = c(27, 61, 81);
        v.widgets.hovered.bg_fill = c(35, 79, 95);
        v.widgets.hovered.weak_bg_fill = c(35, 79, 95);
        v.widgets.active.bg_fill = c(50, 107, 121);
        v.widgets.active.weak_bg_fill = c(50, 107, 121);
        v.widgets.noninteractive.bg_stroke.color = c(40, 70, 90);
    } else {
        v.panel_fill = Color32::from_rgb(20, 24, 29);
        v.window_fill = Color32::from_rgb(24, 29, 34);
        v.extreme_bg_color = Color32::from_rgb(14, 18, 22);
        v.selection.bg_fill = Color32::from_rgb(37, 83, 75);
    }
    ctx.style_mut_of(egui::Theme::Dark, |style| {
        style.visuals = v;
        style.spacing.item_spacing = egui::vec2(7.0, 4.0);
        style.spacing.button_padding = egui::vec2(8.0, 4.0);
    });
}

fn select_row<'a, T: Ord + Clone + 'a>(selected: &mut BTreeSet<T>, anchor: &mut Option<T>, ordered: impl Iterator<Item = &'a T> + Clone, value: &T, modifiers: egui::Modifiers) {
    if modifiers.shift {
        let a = anchor.as_ref().and_then(|a| ordered.clone().position(|v| v == a));
        let b = ordered.clone().position(|v| v == value);
        if let (Some(a), Some(b)) = (a, b) {
            if !modifiers.ctrl && !modifiers.command { selected.clear(); }
            selected.extend(ordered.skip(a.min(b)).take(a.max(b) - a.min(b) + 1).cloned());
            return;
        }
    }
    if modifiers.ctrl || modifiers.command {
        if !selected.remove(value) { selected.insert(value.clone()); }
    } else {
        selected.clear(); selected.insert(value.clone());
    }
    *anchor = Some(value.clone());
}
fn tree_resize(ui: &mut egui::Ui, fraction: &mut f32, height: f32) {
    let (rect, r) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 8.0), egui::Sense::drag());
    ui.painter().hline(rect.x_range(), rect.center().y, egui::Stroke::new(1.0_f32, ui.visuals().widgets.noninteractive.bg_stroke.color));
    if r.dragged() { *fraction = (*fraction + r.drag_delta().y / height.max(100.0)).clamp(0.15, 0.65); }
    r.on_hover_cursor(egui::CursorIcon::ResizeVertical);
}
fn file_row(ui: &mut egui::Ui, name: &str, detail: &str, dir: bool, selected: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 25.0), egui::Sense::click_and_drag());
    let p = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    let v = ui.visuals();
    if selected { p.rect_filled(rect, 3.0, v.selection.bg_fill); }
    else if response.hovered() { p.rect_filled(rect, 3.0, v.widgets.hovered.bg_fill); }
    let right = rect.right() - 7.0;
    let color = if selected { v.selection.stroke.color } else if dir { Color32::from_rgb(240, 212, 131) } else { v.text_color() };
    let detail_color = Color32::from_rgb(240, 212, 131);
    let galley = p.layout_no_wrap(detail.to_owned(), egui::FontId::monospace(13.0), detail_color);
    let x = right - galley.size().x;
    p.galley(egui::pos2(x, rect.center().y - galley.size().y / 2.0), galley, detail_color);
    let label = egui::Rect::from_min_max(egui::pos2(rect.left() + 8.0, rect.top()), egui::pos2((x - 9.0).max(rect.left() + 8.0), rect.bottom()));
    p.with_clip_rect(label.intersect(rect)).text(label.left_center(), egui::Align2::LEFT_CENTER,
        if dir { format!("[DIR] {name}") } else { name.to_owned() }, egui::FontId::proportional(14.0), color);
    response.on_hover_text(name)
}

#[derive(Clone)]
enum DropItems { Local(Vec<PathBuf>), Remote(Export, Destination) }
#[derive(Clone)]
enum PanelTarget { Local(PathBuf), Telegram(Destination), Forum(i64), None }
struct DragItems { pane: usize, items: DropItems }

struct TransferProgress {
    files: BTreeMap<String, (u64, u64, bool)>,
    total: u64,
    started: Instant,
}
impl Default for TransferProgress {
    fn default() -> Self { Self { files: BTreeMap::new(), total: 0, started: Instant::now() } }
}

struct App {
    store: Store,
    state: State,
    local_tabs: Vec<LocalTab>,
    local_active: usize,
    remote_tabs: Vec<RemoteTab>,
    remote_cache: browse_cache::RemoteCache,
    remote_active: usize,
    next_tab: u64,
    chats: Vec<Chat>,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    active: Option<String>,
    active_job: Option<u64>,
    cancel: Option<Arc<AtomicBool>>,
    read_tx: Sender<Event>,
    read_rx: Receiver<Event>,
    read_active: Option<String>,
    read_waiting: bool,
    encoding: Option<(String, u64, u64)>,
    catalog_progress: Option<(usize, usize, String)>,
    read_cancel: Option<Arc<AtomicBool>>,
    stopping_transfer: bool,
    progress: TransferProgress,
    running: bool,
    log: activity::ActivityLog,
    perf: perf::Monitor,
    #[cfg(windows)]
    tray: Option<tray::Tray>,
    notice: String,
    settings_open: bool,
    draft: Settings,
    focused: usize,
    drag: Option<DragItems>,
    create_topic: Option<(u64, i64, String)>,
    tree_fraction: [f32; 2],
    queue_visible: bool,
    local_edit: Option<(PathBuf, Option<PathBuf>, String)>,
    drop_target: Option<(usize, PanelTarget)>,

}
impl App {
    fn new(cc: &eframe::CreationContext<'_>, store: Store, mut state: State) -> Self {
        apply_theme(&cc.egui_ctx, state.classic);
        let local_tabs: Vec<_> = state.local_paths.iter().cloned().enumerate().map(|(i, path)| {
            let mut tab = LocalTab::new(path);
            if let Some(expanded) = state.local_expanded.get(i) {
                tab.expanded.extend(expanded.iter().cloned());
            }
            tab
        }).collect();
        let remote_tabs: Vec<_> = if state.remote_locations.is_empty() {
            vec![RemoteTab::new(1, RemoteLocation::default())]
        } else {
            state.remote_locations.iter().cloned().enumerate().map(|(i, location)| RemoteTab::new(i as u64 + 1, location)).collect()
        };
        let next_tab = remote_tabs.len() as u64 + 1;
        if state.panes[0].is_empty() && state.panes[1].is_empty() {
            state.panes = [(0..local_tabs.len()).map(BrowserTab::Local).collect(),
                (0..remote_tabs.len()).map(BrowserTab::Telegram).collect()];
        }
        let mut seen = Vec::new();
        for (i, pane) in state.panes.iter_mut().enumerate() {
            pane.retain(|t| {
                let valid = match *t { BrowserTab::Local(n) => n < local_tabs.len(), BrowserTab::Telegram(n) => n < remote_tabs.len() };
                if !valid || seen.contains(t) { return false; }
                seen.push(*t); true
            });
            state.pane_active[i] = state.pane_active[i].min(pane.len().saturating_sub(1));
        }
        let draft = state.settings.clone();
        let (tx, rx) = mpsc::channel();
        let (read_tx, read_rx) = mpsc::channel();
        #[cfg(windows)]
        let tray = tray::Tray::new(cc, state.minimize_to_tray);
        Self {
            #[cfg(windows)]
            tray,
            store, state, local_tabs, local_active: 0, remote_tabs, remote_cache: browse_cache::RemoteCache::default(),
            remote_active: 0, next_tab, chats: vec![], tx, rx, active: None, active_job: None,
            cancel: None, read_tx, read_rx, read_active: None, read_waiting: false, encoding: None, catalog_progress: None, read_cancel: None, stopping_transfer: false, progress: TransferProgress::default(), running: false, log: activity::ActivityLog::default(), perf: perf::Monitor::default(), notice: "Choose Settings to configure executables; then connect to Telegram.".into(),
            settings_open: false, draft, focused: 0, drag: None, create_topic: None, tree_fraction: [0.35, 0.35], queue_visible: true, local_edit: None, drop_target: None }
    }

    fn persist(&mut self) -> bool {
        self.state.local_paths = self.local_tabs.iter().map(|t| t.folder.clone()).collect();
        self.state.local_expanded = self.local_tabs.iter().map(|t| t.expanded.iter().cloned().collect()).collect();
        self.state.remote_locations = self.remote_tabs.iter().map(RemoteTab::location).collect();
        match self.store.save(&self.state) {
            Ok(()) => true,
            Err(e) => {
                self.running = false;
                self.notice = format!("Cannot save queue: {e}. Queue paused.");
                false
            }
        }
    }

    fn append_log(&mut self, message: &str) {
        self.perf.log_append(message.len());
        self.log.append(message);
    }

    fn start_work(&mut self, ctx: &egui::Context, mut work: Work, label: String, id: Option<u64>) {
        let settings = match &mut work {
            Work::Chats(s) | Work::Browse { settings: s, .. } => Some(s),
            _ => None,
        };
        if let Some(settings) = settings {
            if self.read_active.is_some() { return; }
            if !settings.browse_namespace.is_empty() {
                settings.namespace = settings.browse_namespace.clone();
            }
            self.append_log(&format!("\n--- {label} (read session {}) ---\n", settings.namespace));
            self.read_active = Some(label);
            self.read_waiting = false;
            self.read_cancel = Some(worker::start(work, self.read_tx.clone(), ctx.clone()));
            return;
        }
        if self.active.is_some() { return; }
        self.catalog_progress = None;
        self.active = Some(label.clone());
        self.active_job = id;
        self.append_log(&format!("\n--- {label} ---\n"));
        self.stopping_transfer = false;
        self.progress = TransferProgress::default();
        self.encoding = None;
        self.cancel = Some(worker::start(work, self.tx.clone(), ctx.clone()));
    }

    fn busy(&self) -> bool { self.active.is_some() || self.read_active.is_some() }
    fn transfer_active(&self) -> bool {
        self.active_job.and_then(|id| self.state.jobs.iter().find(|j| j.id == id)).is_some_and(|j| j.action.is_transfer())
    }

    fn enqueue(&mut self, actions: Vec<Action>) {
        if actions.is_empty() { return; }
        let count = actions.len();
        for action in actions {
            let id = self.state.next_id;
            self.state.next_id = id.saturating_add(1);
            self.state.jobs.push(Job { id, action, settings: self.state.settings.clone(), status: Status::Pending, detail: String::new(), music_reports: vec![] });
        }
        self.notice = format!("{count} job(s) added. Review the destination, then Start queue.");
        // New jobs do not get silently incorporated into an already running session.
        self.running = false;
        self.persist();
    }

    fn handle_events(&mut self) -> bool {
        let mut received = 0;
        // Interleave channels so a high-volume upload log cannot starve navigation.
        for i in 0..512 {
            let next = if i % 2 == 0 {
                self.read_rx.try_recv().map(|e| (true, e)).or_else(|_| self.rx.try_recv().map(|e| (false, e)))
            } else {
                self.rx.try_recv().map(|e| (false, e)).or_else(|_| self.read_rx.try_recv().map(|e| (true, e)))
            };
            let (read, event) = match next { Ok(e) => e, Err(_) => break };
            received += 1;
            self.perf.event();
            match event {
                Event::Log(line) => self.append_log(&line),
                Event::Batch { total } => self.progress = TransferProgress { total, ..TransferProgress::default() },
                Event::Progress { name, current, total } => {
                    let prev = self.progress.files.get(&name).copied();
                    self.progress.files.insert(name, (current, total, prev.is_some_and(|(_, _, yes)| yes)));
                }
                Event::Confirmed { name } => {
                    if let Some(row) = self.progress.files.get_mut(&name) { row.2 = true; }
                }
                Event::ReadWaiting(waiting) => { if read { self.read_waiting = waiting; } }
                Event::Encoding { name, current, total } => {
                    if total == 0 { self.progress = TransferProgress::default(); }
                    self.encoding = Some((name, current, total));
                }
                Event::EncodingDone => { self.encoding = None; }
                Event::CatalogProgress { processed, total, detail } => {
                    if !read { self.catalog_progress = Some((processed, total, detail)); }
                }
                Event::MusicReport(report) => {
                    if let Some(job) = self.active_job.and_then(|id| self.state.jobs.iter_mut().find(|job| job.id == id)) {
                        if let Some(existing) = job.music_reports.iter_mut().find(|r| r.source == report.source) { *existing = report; }
                        else { job.music_reports.push(report); }
                        self.persist();
                    }
                }
                Event::MusicConfirmed(source) => {
                    if let Some(job) = self.active_job.and_then(|id| self.state.jobs.iter_mut().find(|job| job.id == id)) {
                        if let Some(report) = job.music_reports.iter_mut().find(|r| r.source == source) { report.confirmed = true; }
                        self.persist();
                    }
                }
                Event::Done(result) => {
                    let paused = !read && self.stopping_transfer;
                    let job_id = if read {
                        self.read_active = None;
                        self.read_waiting = false;
                        self.read_cancel = None;
                        None
                    } else {
                        self.active = None;
                        self.progress = TransferProgress::default();
                        self.encoding = None;
                        self.catalog_progress = None;
                        self.cancel = None;
                        self.stopping_transfer = false;
                        self.active_job.take()
                    };
                    match result {
                        Ok(Outcome::Chats(chats)) => {
                            self.chats = chats;
                            let chats = &self.chats;
                            self.remote_cache.retain(|(id, topic)| chats.iter().any(|c| c.id == id &&
                                match topic { Some(t) => c.topics.iter().any(|x| x.id == t), None => c.topics.is_empty() }));
                            // Retain existing tabs, but never keep a stale destination that disappeared.
                            for tab in &mut self.remote_tabs {
                                let Some(id) = tab.chat else { continue; };
                                let Some(chat) = self.chats.iter().find(|c| c.id == id) else { tab.reset(); continue; };
                                if let Some(target) = tab.destination.as_mut() {
                                    if target.pending_title.is_some() { continue; }
                                    if let Some(topic) = target.topic {
                                        if let Some(t) = chat.topics.iter().find(|t| t.id == topic) {
                                            target.label = format!("{} / {}", chat.name(), t.title);
                                        } else { tab.reset(); }
                                    } else if chat.topics.is_empty() { target.label = chat.name(); }
                                    else { tab.destination = None; tab.export = None; tab.selected.clear(); }
                                }
                            }
                            self.persist();
                            self.notice = format!("{} channels and groups available.", self.chats.len());
                        }
                        Ok(Outcome::Files { tab, target, export }) => {
                            let n = export.messages.len();
                            if self.remote_tabs.iter().any(|t| t.id == tab) {
                                let snapshot = self.remote_cache.insert((target.chat, target.topic), export);
                                // All open views of this exact location share the new snapshot.
                                // Preserve valid selections in other tabs; clear the requester.
                                for t in &mut self.remote_tabs {
                                    if !t.destination.as_ref().is_some_and(|d| d.chat == target.chat && d.topic == target.topic && d.pending_title.is_none()) { continue; }
                                    if t.id == tab {
                                        t.selected.clear(); t.anchor = None;
                                        self.notice = format!("{n} media messages loaded.");
                                    } else if !t.selected.is_empty() || t.anchor.is_some() {
                                        let present: HashSet<_> = snapshot.messages.iter().map(|m| m.id).collect();
                                        t.selected.retain(|id| present.contains(id));
                                        if t.anchor.is_some_and(|id| !present.contains(&id)) { t.anchor = None; }
                                    }
                                    t.export = Some(Arc::clone(&snapshot));
                                    t.auto_pending = false;
                                }
                            }
                        }
                        Ok(Outcome::Tools(report)) => {
                            self.notice = "Tool check finished; see activity.".into();
                            self.append_log(&report);
                        }
                        Ok(Outcome::TopicCreated { id, target, topic }) => {
                            let title = target.pending_title.clone().unwrap_or_default();
                            let session = self.state.jobs.iter().find(|j| j.id == id).map(|j| j.settings.namespace.clone());
                            if session.as_ref() == Some(&self.state.settings.namespace) {
                                if let Some(chat) = self.chats.iter_mut().find(|c| c.id == target.chat) {
                                    if !chat.topics.iter().any(|t| t.id == topic) { chat.topics.push(Topic { id: topic, title: title.clone() }); }
                                }
                            }
                            let mut resolved = target.clone();
                            resolved.pending_title = None;
                            resolved.topic = Some(topic);
                            for job in &mut self.state.jobs {
                                if Some(&job.settings.namespace) != session.as_ref() { continue; }
                                if let Some(to) = job.action.destination_mut() {
                                    if to.chat == target.chat && to.pending_title == target.pending_title && job.status != Status::Done {
                                        *to = resolved.clone();
                                    }
                                }
                                if job.id == id { job.status = Status::Done; job.detail = format!("Confirmed topic #{topic}"); }
                            }
                            if session.as_ref() == Some(&self.state.settings.namespace) {
                                for tab in &mut self.remote_tabs {
                                    if tab.destination.as_ref().is_some_and(|d| d.chat == target.chat && d.pending_title == target.pending_title) {
                                        tab.choose(resolved.clone(), &mut self.remote_cache);
                                    }
                                }
                            }
                            self.notice = format!("Topic confirmed: {} (#{topic})", target.label);
                            self.persist();
                        }
                        Ok(Outcome::Job { id, detail }) => {
                            if let Some(job) = self.state.jobs.iter_mut().find(|j| j.id == id) {
                                job.status = Status::Done;
                                job.detail = detail.clone();
                            }
                            self.notice = detail.clone();
                            self.append_log(&format!("\n{detail}\n"));
                            if self.persist() {
                                if let Err(e) = upload::cleanup(id) { self.append_log(&format!("Checkpoint cleanup: {e}\n")); }
                            }
                            for tab in &mut self.local_tabs { if tab.loaded { tab.refresh(); } }
                        }
                        Err(error) => {
                            if !read { self.running = false; }
                            if let Some(id) = job_id {
                                if let Some(job) = self.state.jobs.iter_mut().find(|j| j.id == id) {
                                    job.status = if paused && job.action.is_transfer() { Status::Paused } else if job.action.is_transfer() { Status::Review } else { Status::Failed };
                                    job.detail = error.clone();
                                }
                                self.persist();
                            }
                            self.notice = format!("{}: {}", if paused { "Paused" } else { "Operation failed" }, error.lines().next().unwrap_or(&error));
                            self.append_log(&format!("\nERROR: {error}\n"));
                        }
                    }
                }
            }
        }
        // The timer is scheduled after tick_queue, including newly started work.
        // If a capped drain leaves a backlog, keep polling even after Done.
        received == 512
    }

    fn tick_queue(&mut self, ctx: &egui::Context) {
        if !self.running || self.active.is_some() { return; }
        // Paused/review jobs are not silently skipped when the user resumes a queue.
        if self.state.jobs.iter().any(|j| j.status == Status::Paused || j.status == Status::Review) {
            self.running = false;
            self.notice = "Resolve paused or uncertain transfers before continuing the queue.".into();
            return;
        }
        if let Some(idx) = self.state.jobs.iter().position(|j| j.status == Status::Pending) {
            if !matches!(&self.state.jobs[idx].action, Action::CreateTopic { .. }) &&
                self.state.jobs[idx].action.destination().is_some_and(|d| d.pending_title.is_some()) {
                self.running = false;
                self.notice = "This job needs a confirmed topic. Resolve its creation job first.".into();
                return;
            }
            self.state.jobs[idx].status = Status::Running;
            self.state.jobs[idx].detail.clear();
            if !self.persist() {
                self.state.jobs[idx].status = Status::Pending;
                return;
            }
            let job = self.state.jobs[idx].clone();
            let id = job.id;
            let name = job.action.label();
            self.start_work(ctx, Work::Job(job), name, Some(id));
        } else {
            self.running = false;
        }
    }

    fn toolbar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("ENRICHER").size(23.0).strong().color(ACCENT));
                ui.label(RichText::new(VERSION).small().color(Color32::GRAY));
                ui.separator();
                if ui.button(if self.state.classic { "Classic" } else { "Modern" }).on_hover_text("Switch color theme; keep VGA font").clicked() {
                    self.state.classic = !self.state.classic;
                    apply_theme(ctx, self.state.classic);
                    self.persist();
                }
                if ui.add_enabled(self.read_active.is_none(), egui::Button::new("Connect / refresh chats")).clicked() {
                    let s = self.state.settings.clone();
                    self.start_work(ctx, Work::Chats(s), "Reading Telegram dialogs".into(), None);
                }
                if ui.add_enabled(!self.busy(), egui::Button::new("Settings")).clicked() {
                    self.draft = self.state.settings.clone();
                    self.settings_open = true;
                }
                if ui.add_enabled(!self.busy(), egui::Button::new("Check tools")).clicked() {
                    self.start_work(ctx, Work::Tools(self.state.settings.clone()), "Checking tools".into(), None);
                }
                if ui.button("Queue [F9]").clicked() { self.queue_visible = !self.queue_visible; }
                if ui.button(if self.perf.recording { "DBG (REC)" } else { "DBG" }).clicked() {
                    self.perf.open = !self.perf.open;
                }
                #[cfg(windows)]
                ui.menu_button("Window", |ui| {
                    let available = self.tray.is_some();
                    let previous = self.state.minimize_to_tray;
                    let mut enabled = previous;
                    if ui.add_enabled(available, egui::Checkbox::new(&mut enabled, "Minimize to tray")).changed() {
                        self.state.minimize_to_tray = enabled;
                        if self.persist() {
                            if let Some(tray) = &self.tray { tray.set_enabled(enabled); }
                        } else {
                            self.state.minimize_to_tray = previous;
                        }
                    }
                    if !available {
                        ui.small("Notification area unavailable; standard minimization remains active.");
                    }
                    if ui.button("Minimize now").clicked() {
                        ui.close_menu();
                        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                    }
                });
                if self.read_active.is_some() {
                    ui.label(if self.read_waiting { "Query waiting for current batch" } else { "Reading Telegram" });
                }
                if self.read_active.is_some() && ui.button("Cancel query").clicked() {
                    if let Some(cancel) = &self.read_cancel { cancel.store(true, Ordering::Relaxed); }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(format!("Session: {}", self.state.settings.namespace));
                });
            });
        });
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(if self.busy() { "BUSY" } else { "READY" }).small().color(ACCENT).strong());
                ui.separator();
                let status = match (&self.active, &self.read_active) {
                    (Some(job), Some(read)) => format!("{job}  |  {read}"),
                    (Some(job), None) => job.clone(),
                    (None, Some(read)) => read.clone(),
                    (None, None) => self.notice.clone(),
                };
                ui.add(egui::Label::new(&status).truncate()).on_hover_text(status);
            });
        });
    }

    fn panel_target(&self, pane: usize) -> PanelTarget {
        match self.state.panes[pane].get(self.state.pane_active[pane]).copied() {
            Some(BrowserTab::Local(i)) => PanelTarget::Local(self.local_tabs[i].folder.clone()),
            Some(BrowserTab::Telegram(i)) => {
                let tab = &self.remote_tabs[i];
                if let Some(to) = &tab.destination { PanelTarget::Telegram(to.clone()) }
                else if let Some(chat) = tab.chat { PanelTarget::Forum(chat) }
                else { PanelTarget::None }
            }
            None => PanelTarget::None,
        }
    }
    fn new_tab(&mut self, pane: usize, remote: bool) {
        let tab = if remote {
            let i = self.remote_tabs.len();
            self.remote_tabs.push(RemoteTab::new(self.next_tab, RemoteLocation::default()));
            self.next_tab += 1;
            BrowserTab::Telegram(i)
        } else {
            let path = match self.panel_target(pane) {
                PanelTarget::Local(path) => path,
                _ => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            };
            let i = self.local_tabs.len();
            self.local_tabs.push(LocalTab::new(path));
            BrowserTab::Local(i)
        };
        self.state.panes[pane].push(tab);
        self.state.pane_active[pane] = self.state.panes[pane].len() - 1;
        self.persist();
    }
    fn close_tab(&mut self, pane: usize, index: usize) {
        let tab = self.state.panes[pane].remove(index);
        match tab {
            BrowserTab::Local(i) => {
                self.local_tabs.remove(i);
                for t in self.state.panes.iter_mut().flatten() {
                    if let BrowserTab::Local(n) = t { if *n > i { *n -= 1; } }
                }
            }
            BrowserTab::Telegram(i) => {
                let id = self.remote_tabs[i].id;
                if self.create_topic.as_ref().is_some_and(|(t, _, _)| *t == id) { self.create_topic = None; }
                self.remote_tabs.remove(i);
                for t in self.state.panes.iter_mut().flatten() {
                    if let BrowserTab::Telegram(n) = t { if *n > i { *n -= 1; } }
                }
            }
        }
        let active = self.state.pane_active[pane];
        self.state.pane_active[pane] = if active > index { active - 1 } else { active.min(self.state.panes[pane].len().saturating_sub(1)) };
        self.persist();
    }
    fn browser_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, pane: usize) {
        let mut activate = None;
        let mut close = None;
        let mut create = None;
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 42.0).max(40.0);
            egui::ScrollArea::horizontal().id_salt("tabs").max_width(width).auto_shrink([true, true]).show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (n, tab) in self.state.panes[pane].iter().enumerate() {
                        let title = match *tab {
                            BrowserTab::Local(i) => format!("[PC] {}", filename(&self.local_tabs[i].folder)),
                            BrowserTab::Telegram(i) => format!("[TG] {}", self.remote_tabs[i].destination.as_ref().map(|d| d.label.as_str()).unwrap_or("Telegram")),
                        };
                        let active = self.state.pane_active[pane] == n;
                        let fill = if active { ui.visuals().selection.bg_fill } else { ui.visuals().widgets.inactive.bg_fill };
                        egui::Frame::new().fill(fill).corner_radius(egui::CornerRadius { nw: 5, ne: 5, sw: 0, se: 0 }).inner_margin(egui::Margin::same(5)).show(ui, |ui| {
                            let short: String = title.chars().take(24).collect();
                            if ui.add(egui::Button::new(short).frame(false)).on_hover_text(&title).clicked() { activate = Some(n); }
                            if ui.small_button("×").on_hover_text("Close tab").clicked() { close = Some(n); }
                        });
                    }
                });
            });
            ui.menu_button("+", |ui| {
                if ui.button("Local files").clicked() { create = Some(false); ui.close_menu(); }
                if ui.button("Telegram").clicked() { create = Some(true); ui.close_menu(); }
            });
        });
        if let Some(n) = activate { self.state.pane_active[pane] = n; self.focused = pane; self.persist(); }
        if let Some(n) = close { self.close_tab(pane, n); }
        if let Some(remote) = create { self.new_tab(pane, remote); }
        ui.separator();
        let other = self.panel_target(1 - pane);
        match self.state.panes[pane].get(self.state.pane_active[pane]).copied() {
            Some(BrowserTab::Local(i)) => { self.local_active = i; self.local_panel(ui, pane, other); }
            Some(BrowserTab::Telegram(i)) => { self.remote_active = i; self.remote_panel(ui, ctx, pane, other); }
            None => { ui.label("Use + to open a local or Telegram tab."); }
        }
    }
    fn actions_for(&self, items: DropItems, target: PanelTarget) -> Result<Vec<Action>, String> {
        let settings = &self.state.settings;
        match (items, target) {
            (DropItems::Local(files), PanelTarget::Telegram(to)) => Ok(plan_upload(files, to, settings.auto_music, settings.recursive)),
            (DropItems::Local(files), PanelTarget::Local(folder)) if files.iter().all(|f| f.is_file()) => Ok(vec![Action::CopyLocal { files, folder }]),
            (DropItems::Remote(export, from), PanelTarget::Local(folder)) => Ok(vec![Action::Download { export, folder, from: from.label }]),
            (DropItems::Remote(export, from), PanelTarget::Telegram(to)) if from.chat != to.chat || from.topic != to.topic || to.pending_title.is_some() =>
                Ok(vec![Action::CopyRemote { export, from, to }]),
            _ => Err("Select a destination folder, channel or topic in the other panel. Local-to-local copy currently supports files only.".into()),
        }
    }

    fn local_panel(&mut self, ui: &mut egui::Ui, pane: usize, other: PanelTarget) {
        let destination = if let PanelTarget::Telegram(d) = &other { Some(d.clone()) } else { None };
        let forum = match &other {
            PanelTarget::Forum(id) => self.chats.iter().find(|c| c.id == *id),
            PanelTarget::Telegram(d) => self.chats.iter().find(|c| c.id == d.chat && !c.topics.is_empty()),
            _ => None,
        }.map(|chat| Destination { chat: chat.id, topic: None, label: chat.name(), pending_title: None });
        let mut dropped = None;
        let settings = self.state.settings.clone();
        let mut dirty = false;
        let mut jobs = vec![];
        {
            let tab = &mut self.local_tabs[self.local_active];
            if !tab.loaded { tab.refresh(); }
            ui.horizontal(|ui| {
                if ui.button("Up").clicked() {
                    if let Some(parent) = tab.folder.parent().map(std::path::Path::to_path_buf) { tab.navigate(parent); dirty = true; }
                }
                if ui.button("Open folder…").clicked() {
                    if let Some(folder) = rfd::FileDialog::new().set_directory(&tab.folder).pick_folder() { tab.navigate(folder); dirty = true; }
                }
                if ui.button("Refresh").clicked() { tab.tree_cache = HashMap::new(); tab.refresh(); }
                if ui.button("New folder [F7]").clicked() || (self.focused == pane && !ui.ctx().wants_keyboard_input() && self.create_topic.is_none() && self.local_edit.is_none() && ui.input(|i| i.key_pressed(egui::Key::F7))) {
                    self.local_edit = Some((tab.folder.clone(), None, String::new()));
                }
            });
            ui.horizontal(|ui| {
                let response = ui.add_sized([(ui.available_width() - 52.0).max(100.0), 26.0], egui::TextEdit::singleline(&mut tab.address));
                if ui.button("Go").clicked() || (response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) {
                    tab.navigate(PathBuf::from(tab.address.trim())); dirty = true;
                }
            });
            // Tree and file list remain visible at the same time.
            let available = ui.available_height();
            let tree_height = (available * self.tree_fraction[pane]).max(65.0);
            let rows = tab.tree_rows();
            let mut toggle = None;
            let mut open = None;
            egui::Frame::group(ui.style()).show(ui, |ui| {
                egui::ScrollArea::vertical().id_salt(("local-tree", self.local_active)).max_height(tree_height)
                    .auto_shrink([false, false]).show_rows(ui, 25.0, rows.len(), |ui, range| {
                        for i in range {
                            let (path, depth, expanded) = &rows[i];
                            let (click, expand, over) = telegram_tree_row(ui, *depth, true, *expanded, tab.folder == *path,
                                &filename(path), "", "□");
                            if over && self.drag.as_ref().is_some_and(|d| d.pane != pane) {
                                self.drop_target = Some((pane, PanelTarget::Local(path.clone())));
                            }
                            if expand { toggle = Some(path.clone()); }
                            if click { open = Some(path.clone()); }
                        }
                    });
            });
            tree_resize(ui, &mut self.tree_fraction[pane], available);
            if let Some(path) = toggle {
                if tab.expanded.remove(&path) { tab.prune_tree_cache(); }
                else { tab.expanded.insert(path); }
                dirty = true;
            }
            if let Some(path) = open { tab.navigate(path); dirty = true; }

            ui.horizontal_wrapped(|ui| {
                let ancestors: Vec<_> = tab.folder.ancestors().map(std::path::Path::to_path_buf).collect();
                for (i, path) in ancestors.into_iter().rev().enumerate() {
                    if i != 0 { ui.label("/"); }
                    if ui.small_button(filename(&path)).clicked() { tab.navigate(path); dirty = true; }
                }
            });
            if ui.add(egui::TextEdit::singleline(&mut tab.filter).hint_text("Filter files and folders").desired_width(f32::INFINITY)).changed() { tab.selected.clear(); tab.anchor = None; }
            if let Some(error) = &tab.error { ui.colored_label(Color32::LIGHT_RED, error); }
            ui.label(format!("{} selected", tab.selected.len()));
            ui.separator();
            let height = (ui.available_height() - 97.0).max(65.0);
            let mut navigate = None;
            let filter = tab.filter.to_lowercase();
            let visible: Vec<_> = tab.entries.iter().filter(|e| filter.is_empty() || e.name.to_lowercase().contains(&filter)).collect();
            if self.focused == pane && !ui.ctx().wants_keyboard_input() && self.create_topic.is_none() && self.local_edit.is_none() && ui.input(|i| (i.modifiers.ctrl || i.modifiers.command) && i.key_pressed(egui::Key::A)) {
                tab.selected = visible.iter().map(|e| e.path.clone()).collect();
            }
            egui::ScrollArea::vertical().id_salt(("local-files", self.local_active)).max_height(height).auto_shrink([false, false])
                .show_rows(ui, 25.0, visible.len(), |ui, row_range| {
                    for i in row_range {
                        let entry = visible[i];
                        let detail = if entry.dir { "<DIR>".to_owned() } else { bytes(entry.size) };
                        let row = file_row(ui, &entry.name, &detail, entry.dir, tab.selected.contains(&entry.path));
                        if entry.dir && self.drag.as_ref().is_some_and(|d| d.pane != pane) &&
                            ui.input(|i| i.pointer.interact_pos().is_some_and(|p| row.rect.intersect(ui.clip_rect()).contains(p))) {
                            self.drop_target = Some((pane, PanelTarget::Local(entry.path.clone())));
                        }
                        if row.clicked() {
                            self.focused = pane;
                            select_row(&mut tab.selected, &mut tab.anchor, visible.iter().map(|e| &e.path), &entry.path, ui.input(|i| i.modifiers));
                        }
                        if row.double_clicked() && entry.dir { navigate = Some(entry.path.clone()); }
                        if row.drag_started_by(egui::PointerButton::Primary) {
                            self.focused = pane;
                            if !tab.selected.contains(&entry.path) {
                                tab.selected.clear(); tab.selected.insert(entry.path.clone()); tab.anchor = Some(entry.path.clone());
                            }
                            self.drag = Some(DragItems { pane, items: DropItems::Local(tab.selected.iter().cloned().collect()) });
                        }
                        row.context_menu(|ui| {
                            if ui.button("Queue to other panel").clicked() {
                                if !tab.selected.contains(&entry.path) { tab.selected.clear(); tab.selected.insert(entry.path.clone()); }
                                dropped = Some(DropItems::Local(tab.selected.iter().cloned().collect()));
                                ui.close_menu();
                            }
                            if ui.add_enabled(entry.dir, egui::Button::new("Open folder")).clicked() { navigate = Some(entry.path.clone()); ui.close_menu(); }
                            if ui.button("Rename [F2]").clicked() {
                                self.local_edit = Some((tab.folder.clone(), Some(entry.path.clone()), entry.name.clone()));
                                ui.close_menu();
                            }
                        });
                    }
                });
            if let Some(path) = navigate { tab.navigate(path); dirty = true; }
            ui.separator();
            let selected: Vec<&Entry> = tab.entries.iter().filter(|e| tab.selected.contains(&e.path)).collect();
            let selected_paths = || selected.iter().map(|e| e.path.clone()).collect::<Vec<_>>();
            let count = selected.len();
            if count == 1 && self.focused == pane && !ui.ctx().wants_keyboard_input() && self.create_topic.is_none() && self.local_edit.is_none() && ui.input(|i| i.key_pressed(egui::Key::F2)) {
                self.local_edit = Some((tab.folder.clone(), Some(selected[0].path.clone()), selected[0].name.clone()));
            }
            let has_dirs = selected.iter().any(|e| e.dir);
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(count > 0 && (destination.is_some() || matches!(&other, PanelTarget::Local(_))), egui::Button::new("Queue copy [F5]").fill(Color32::from_rgb(31, 92, 75))).clicked() || (count > 0 && self.focused == pane && !ui.ctx().wants_keyboard_input() && self.create_topic.is_none() && self.local_edit.is_none() && ui.input(|i| i.key_pressed(egui::Key::F5))) {
                    dropped = Some(DropItems::Local(selected_paths()));
                }
                ui.menu_button("More actions…", |ui| {
                    if ui.add_enabled(count > 0 && destination.is_some(), egui::Button::new("Transfer originals")).clicked() {
                        if let Some(to) = destination.clone() { jobs.extend(plan_upload(selected_paths(), to, false, settings.recursive)); }
                        ui.close_menu();
                    }
                    if ui.add_enabled(count > 0 && destination.is_some(), egui::Button::new("Convert & transfer")).on_hover_text("Original FLAC + new MP3; no online enrichment or ReplayGain calculation. Other files are transferred unchanged. If both same-name FLAC and MP3 are selected, the MP3 is regenerated.").clicked() {
                        if let Some(to) = destination.clone() { jobs.push(Action::ConvertUpload { roots: selected_paths(), to, recursive: settings.recursive }); }
                        ui.close_menu();
                    }
                    if ui.add_enabled(count > 0 && destination.is_some(), egui::Button::new("Enrich, convert & transfer")).on_hover_text("Find missing tags, artwork and lyrics; prepare validated audio variants with configured ReplayGain.").clicked() {
                        if let Some(to) = destination.clone() { jobs.extend(plan_upload(selected_paths(), to, true, settings.recursive)); }
                        ui.close_menu();
                    }
                    if ui.add_enabled(count == 1 && has_dirs && forum.is_some(), egui::Button::new("Queue folder → topics (originals)")).clicked() {
                        if let Some(to) = forum.clone() {
                            let root = selected[0].path.clone();
                            let confirm = rfd::MessageDialog::new().set_title("Create topics and send files?")
                                .set_description(format!("Create or reuse one topic per subfolder of {} in {}. This sends original files, without musical enrichment.", root.display(), to.label))
                                .set_buttons(rfd::MessageButtons::YesNo).show() == rfd::MessageDialogResult::Yes;
                            if confirm { jobs.push(Action::FolderTopics { root, to, recursive: settings.recursive }); }
                        }
                        ui.close_menu();
                    }
                    if ui.add_enabled(count > 0 && !has_dirs, egui::Button::new("Inspect with FFprobe")).clicked() {
                        jobs.extend(selected_paths().into_iter().map(|file| Action::Probe { file }));
                        ui.close_menu();
                    }
                    if ui.add_enabled(count > 0 && !has_dirs && selected.iter().all(|e| is_music(&e.path)), egui::Button::new("Enrich copies locally")).clicked() {
                        if let Some(folder) = rfd::FileDialog::new().set_directory(&tab.folder).set_title("Choose enriched music output folder").pick_folder() {
                            jobs.extend(music_sources(selected_paths()).into_iter().map(|file| Action::Enrich { file, folder: folder.clone() }));
                        }
                        ui.close_menu();
                    }
                    if ui.add_enabled(count > 0 && !has_dirs && selected.iter().all(|e| is_music(&e.path)), egui::Button::new("Enrich originals in place…")).clicked() {
                        let yes = rfd::MessageDialog::new().set_title("Replace original audio metadata?")
                            .set_description("Validated enriched copies will replace the selected original files. FLAC audio will not be re-encoded; a new MP3 companion is created. Existing companions are never overwritten. A recovery backup is retained if replacement fails. Close other editors before starting.")
                            .set_buttons(rfd::MessageButtons::YesNo).show() == rfd::MessageDialogResult::Yes;
                        if yes { jobs.extend(music_sources(selected_paths()).into_iter().map(|file| Action::EnrichInPlace { file })); }
                        ui.close_menu();
                    }
                    if ui.add_enabled(count > 0 && selected.iter().all(|e| is_flac(&e.path)), egui::Button::new(format!("MP3 only · {} kbps", settings.bitrate))).clicked() {
                        if let Some(folder) = rfd::FileDialog::new().set_directory(&tab.folder).set_title("Choose MP3 output folder").pick_folder() {
                            jobs.extend(selected_paths().into_iter().map(|file| Action::Convert { file, folder: folder.clone() }));
                        }
                        ui.close_menu();
                    }
                });
            });
            ui.label(RichText::new(format!("{} entries · {}", tab.entries.len(),
                destination.as_ref().map(|d| d.label.as_str()).unwrap_or("Choose destination in opposite pane"))).small().color(Color32::GRAY));
        }
        if dirty { self.persist(); }
        if let Some(items) = dropped {
            match self.actions_for(items, other) { Ok(a) => jobs.extend(a), Err(e) => self.notice = e }
        }
        self.enqueue(jobs);
    }

    fn remote_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, pane: usize, other: PanelTarget) {
        let mut dirty = false;
        let mut dropped = None;
        if self.chats.is_empty() {
            ui.label("Use Connect / refresh chats to load your channels and groups.");
            if dirty { self.persist(); }
            return;
        }

        let other_destinations = self.remote_tabs.iter().enumerate().filter(|(i, _)| *i != self.remote_active)
            .filter_map(|(_, t)| t.destination.clone().filter(|d| d.topic.is_some())).collect::<Vec<_>>();
        let mut work = None;
        let mut actions = vec![];
        let is_busy = self.read_active.is_some();
        let settings = self.state.settings.clone();
        let tab = &mut self.remote_tabs[self.remote_active];
        ui.add(egui::TextEdit::singleline(&mut tab.tree_filter).hint_text("Find chat or topic, name or ID").desired_width(f32::INFINITY));
        let tree_filter = tab.tree_filter.to_lowercase();
        let mut rows: Vec<(&Chat, Option<&Topic>)> = vec![];
        for chat in &self.chats {
            let chat_match = chat.name().to_lowercase().contains(&tree_filter) || chat.id.to_string().contains(&tree_filter);
            let topic_matches = chat.topics.iter().any(|t| t.title.to_lowercase().contains(&tree_filter) || t.id.to_string().contains(&tree_filter));
            if !chat_match && !topic_matches { continue; }
            rows.push((chat, None));
            if tab.expanded.contains(&chat.id) || !tree_filter.is_empty() {
                for topic in &chat.topics {
                    if chat_match || topic.title.to_lowercase().contains(&tree_filter) || topic.id.to_string().contains(&tree_filter) {
                        rows.push((chat, Some(topic)));
                    }
                }
            }
        }
        let available = ui.available_height();
        let tree_height = (available * self.tree_fraction[pane]).max(65.0);
        let mut choice = None;
        let mut group = None;
        egui::Frame::group(ui.style()).show(ui, |ui| {
            egui::ScrollArea::vertical().id_salt(("remote-tree", tab.id)).max_height(tree_height)
                .auto_shrink([false, false]).show_rows(ui, 25.0, rows.len(), |ui, range| {
                    for i in range {
                        let (chat, topic) = rows[i];
                        ui.push_id((chat.id, topic.map(|t| t.id)), |ui| {
                            let depth = if topic.is_some() { 1 } else { 0 };
                            let expandable = topic.is_none() && !chat.topics.is_empty();
                            let expanded = tab.expanded.contains(&chat.id);
                            let selected = match topic {
                                Some(t) => tab.destination.as_ref().is_some_and(|d| d.chat == chat.id && d.topic == Some(t.id)),
                                None => tab.chat == Some(chat.id) && tab.destination.as_ref().is_none_or(|d| d.topic.is_none()),
                            };
                            let (name, id, icon) = match topic {
                                Some(t) => (t.title.clone(), format!("#{}", t.id), "#"),
                                None => (chat.name(), chat.id.to_string(), if expandable { "▣" } else if chat.kind == "channel" { "◈" } else { "□" }),
                            };
                            let (click, toggle, over) = telegram_tree_row(ui, depth, expandable, expanded || !tree_filter.is_empty(), selected, &name, &id, icon);
                            if over && self.drag.as_ref().is_some_and(|d| d.pane != pane) {
                                let target = if let Some(t) = topic {
                                    PanelTarget::Telegram(Destination { chat: chat.id, topic: Some(t.id), label: format!("{} / {}", chat.name(), t.title), pending_title: None })
                                } else if expandable { PanelTarget::Forum(chat.id) }
                                else { PanelTarget::Telegram(Destination { chat: chat.id, topic: None, label: chat.name(), pending_title: None }) };
                                self.drop_target = Some((pane, target));
                            }
                            if toggle && expandable {
                                if !tab.expanded.remove(&chat.id) { tab.expanded.insert(chat.id); }
                                dirty = true;
                            }
                            if click {
                                if let Some(t) = topic {
                                    choice = Some(Destination { chat: chat.id, topic: Some(t.id), label: format!("{} / {}", chat.name(), t.title), pending_title: None });
                                } else if expandable {
                                    // The root is a tree folder, never an ambiguous upload target.
                                    group = Some(chat.id);
                                } else {
                                    choice = Some(Destination { chat: chat.id, topic: None, label: chat.name(), pending_title: None });
                                }
                            }
                        });
                    }
                });
        });
        tree_resize(ui, &mut self.tree_fraction[pane], available);
        if let Some(chat) = group {
            tab.chat = Some(chat); tab.destination = None; tab.export = None; tab.selected.clear();
            tab.expanded.insert(chat); tab.auto_pending = false; dirty = true;
        }
        if let Some(destination) = choice { tab.choose(destination, &mut self.remote_cache); dirty = true; }

        let current_forum = tab.chat.and_then(|id| self.chats.iter().find(|c| c.id == id && !c.topics.is_empty())).map(|c| c.id);
        if let Some(chat) = current_forum {
            if ui.button("New topic [F7]").clicked() || (self.focused == pane && !ui.ctx().wants_keyboard_input() && self.create_topic.is_none() && self.local_edit.is_none() && ui.input(|i| i.key_pressed(egui::Key::F7))) {
                self.create_topic = Some((tab.id, chat, String::new()));
            }
            let pending: Vec<_> = self.state.jobs.iter().filter_map(|j| match &j.action {
                Action::CreateTopic { to } if j.status != Status::Done && to.chat == chat && j.settings.namespace == settings.namespace => Some(to.clone()),
                _ => None,
            }).collect();
            for to in pending {
                let row = ui.selectable_label(tab.destination.as_ref() == Some(&to), format!("[queued topic] {}", to.pending_title.as_deref().unwrap_or(&to.label)));
                if self.drag.as_ref().is_some_and(|d| d.pane != pane) &&
                    ui.input(|i| i.pointer.interact_pos().is_some_and(|p| row.rect.intersect(ui.clip_rect()).contains(p))) {
                    self.drop_target = Some((pane, PanelTarget::Telegram(to.clone())));
                }
                if row.clicked() {
                    tab.choose(to, &mut self.remote_cache); dirty = true;
                }
            }
        }
        if let Some(target) = tab.destination.clone() {
            if target.pending_title.is_some() {
                ui.label(format!("{} · waiting for confirmed topic ID", target.label));
                ui.label("Queue files from the other pane now; creation runs first.");
                if dirty { self.persist(); }
                return;
            }
            ui.label(RichText::new(format!("{}  ·  {}{}", target.label, target.chat, target.topic.map(|id| format!("/#{id}")).unwrap_or_default())).color(ACCENT).strong());
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(!is_busy, egui::Button::new(format!("Refresh files (last {})", settings.recent_limit))).clicked() {
                    work = Some(Work::Browse { settings: settings.clone(), target: target.clone(), tab: tab.id });
                    tab.auto_pending = false;
                }
                ui.label(format!("{} selected", tab.selected.len()));
            });
            if ui.add(egui::TextEdit::singleline(&mut tab.filter).hint_text("Filter media files").desired_width(f32::INFINITY)).changed() { tab.selected.clear(); tab.anchor = None; }
            if work.is_none() && tab.auto_pending && settings.auto_browse && !is_busy {
                work = Some(Work::Browse { settings: settings.clone(), target: target.clone(), tab: tab.id });
                tab.auto_pending = false;
            }
            let height = (ui.available_height() - 61.0).max(60.0);
            if let Some(export) = &tab.export {
                let filter = tab.filter.to_lowercase();
                let files: Vec<_> = export.messages.iter().filter(|m| filter.is_empty() || m.file.to_lowercase().contains(&filter)).collect();
                if self.focused == pane && !ui.ctx().wants_keyboard_input() && self.create_topic.is_none() && self.local_edit.is_none() && ui.input(|i| (i.modifiers.ctrl || i.modifiers.command) && i.key_pressed(egui::Key::A)) {
                    tab.selected = files.iter().map(|m| m.id).collect();
                }
                egui::ScrollArea::vertical().id_salt(("remote-files", tab.id)).max_height(height).auto_shrink([false, false])
                    .show_rows(ui, 25.0, files.len(), |ui, range| {
                        for i in range {
                            let file = files[i];
                            let row = file_row(ui, &file.file, &format!("#{}", file.id), false, tab.selected.contains(&file.id));
                            if row.clicked() {
                                self.focused = pane;
                                select_row(&mut tab.selected, &mut tab.anchor, files.iter().map(|m| &m.id), &file.id, ui.input(|i| i.modifiers));
                            }
                            if row.drag_started_by(egui::PointerButton::Primary) {
                                self.focused = pane;
                                if !tab.selected.contains(&file.id) {
                                    tab.selected.clear(); tab.selected.insert(file.id); tab.anchor = Some(file.id);
                                }
                                self.drag = Some(DragItems { pane, items: DropItems::Remote(Export { id: export.id,
                                    messages: export.messages.iter().filter(|m| tab.selected.contains(&m.id)).cloned().collect() }, target.clone()) });
                            }
                            row.context_menu(|ui| {
                                if ui.button("Queue to other panel").clicked() {
                                    if !tab.selected.contains(&file.id) { tab.selected.clear(); tab.selected.insert(file.id); }
                                    dropped = Some(DropItems::Remote(Export { id: export.id,
                                        messages: export.messages.iter().filter(|m| tab.selected.contains(&m.id)).cloned().collect() }, target.clone()));
                                    ui.close_menu();
                                }
                            });
                        }
                    });
            } else {
                ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), height), egui::Layout::top_down(egui::Align::Min), |ui| {
                    ui.label(if is_busy { "Waiting for Telegram…" } else { "Destination ready. Refresh files to browse." });
                });
            }
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(!tab.selected.is_empty() && tab.export.is_some(), egui::Button::new("Queue copy [F5]")).clicked() || (self.focused == pane && !ui.ctx().wants_keyboard_input() && self.create_topic.is_none() && self.local_edit.is_none() && ui.input(|i| i.key_pressed(egui::Key::F5))) {
                    if let Some(export) = &tab.export {
                        let selected = Export { id: export.id,
                            messages: export.messages.iter().filter(|m| tab.selected.contains(&m.id)).cloned().collect() };
                        if !selected.messages.is_empty() { dropped = Some(DropItems::Remote(selected, target.clone())); }
                    }
                }
                ui.menu_button("Replay catalog…", |ui| {
                    let allowed = self.chats.iter().find(|c| c.id == target.chat).is_some_and(|c|
                        (c.kind == "channel" || c.kind == "group") &&
                        (c.topics.is_empty() || target.topic.is_some()));
                    if !allowed {
                        ui.label("Select a channel or an individual forum topic (including General).");
                        return;
                    }
                    let chosen: Vec<i64> = tab.export.as_ref().map(|export| export.messages.iter()
                        .filter(|m| tab.selected.contains(&m.id) && catalog::audio_name(&m.file)).map(|m| m.id).collect()).unwrap_or_default();
                    if ui.add_enabled(!chosen.is_empty(),egui::Button::new("Scan selected audio")).clicked() {
                        let yes=rfd::MessageDialog::new().set_title("Index selected audio?")
                            .set_description(format!("Index {} selected audio messages from {}. Download unmatched audio temporarily and read embedded tags, lyrics, artwork and ReplayGain. Telegram originals remain unchanged.",chosen.len(),target.label))
                            .set_buttons(rfd::MessageButtons::YesNo).show()==rfd::MessageDialogResult::Yes;
                        if yes { actions.push(Action::CatalogScan{from:target.clone(),selected:chosen,full:false}); }
                        ui.close_menu();
                    }
                    if ui.button("Scan source incrementally").clicked() {
                        let yes=rfd::MessageDialog::new().set_title("Index this music source?")
                            .set_description(format!("Scan new audio messages from {}. The first run may download all audio in this one channel/topic; later runs skip indexed messages. Uses temporary files and does not change Telegram.",target.label))
                            .set_buttons(rfd::MessageButtons::YesNo).show()==rfd::MessageDialogResult::Yes;
                        if yes {actions.push(Action::CatalogScan{from:target.clone(),selected:vec![],full:false});}
                        ui.close_menu();
                    }
                    if ui.button("Verify all source messages").on_hover_text("Check the full source for changes in document IDs; unchanged documents are not downloaded again.").clicked() {
                        let yes=rfd::MessageDialog::new().set_title("Verify full catalog source?")
                            .set_description(format!("Check {} from the beginning and scan only documents missing or changed in the local catalog. This may take time.",target.label))
                            .set_buttons(rfd::MessageButtons::YesNo).show()==rfd::MessageDialogResult::Yes;
                        if yes {actions.push(Action::CatalogScan{from:target.clone(),selected:vec![],full:true});}
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.add_enabled(settings.use_forumclone,egui::Button::new("Publish pending catalog")).clicked() {
                        let yes=rfd::MessageDialog::new().set_title("Publish Replay catalog?")
                            .set_description(format!("Send pending metadata records, lyrics and compressed artwork as compact .json.gz documents to {}. Anyone with access to this source can read the catalog. No audio files are resent and unchanged records are not republished.",target.label))
                            .set_buttons(rfd::MessageButtons::YesNo).show()==rfd::MessageDialogResult::Yes;
                        if yes {actions.push(Action::CatalogPublish{to:target.clone()});}
                        ui.close_menu();
                    }
                    ui.label(RichText::new("Channels / supergroup topics · no Saved Messages").small());
                });
                ui.menu_button("Copy location to…", |ui| {
                    if other_destinations.is_empty() { ui.label("Open another Telegram tab and select a destination topic."); }
                    for to in &other_destinations {
                        if target.chat == to.chat && target.topic == to.topic { continue; }
                        if ui.button(&to.label).clicked() {
                            let yes = rfd::MessageDialog::new().set_title("Queue remote copy")
                                .set_description(format!("Copy all media from {} to {} using ForumClone? Not limited to the currently loaded messages.", target.label, to.label))
                                .set_buttons(rfd::MessageButtons::YesNo).show() == rfd::MessageDialogResult::Yes;
                            if yes { actions.push(Action::Forward { from: target.clone(), to: to.clone() }); }
                            ui.close_menu();
                        }
                    }
                });
            });
        } else {
            ui.label(if tab.chat.is_some() { "Select a topic in the expanded group." } else { "Select a channel or group in the tree." });
        }
        if dirty { self.persist(); }
        if let Some(work) = work { self.start_work(ctx, work, "Reading selected Telegram location".into(), None); }
        if let Some(items) = dropped {
            match self.actions_for(items, other) { Ok(a) => actions.extend(a), Err(e) => self.notice = e }
        }
        self.enqueue(actions);
    }

    fn local_edit_window(&mut self, ctx: &egui::Context) {
        let Some((folder, source, mut name)) = self.local_edit.take() else { return; };
        let mut open = true;
        let mut confirm = false;
        egui::Window::new(if source.is_some() { "Rename" } else { "New folder" }).open(&mut open).collapsible(false).show(ctx, |ui| {
            ui.label(folder.display().to_string());
            ui.text_edit_singleline(&mut name);
            if ui.button("Apply").clicked() { confirm = true; }
        });
        if confirm {
            let name = name.trim();
            let valid = !name.is_empty() && name != "." && name != ".." &&
                !name.ends_with('.') && !name.chars().any(|c| c.is_control() || "<>:\"/\\|?*".contains(c));
            if !valid { self.notice = "Invalid file or folder name".into(); return; }
            let target = folder.join(name);
            let result = if let Some(source) = source {
                if self.active.is_some() {
                    self.notice = "Pause transfers before renaming a local file or folder.".into();
                    return;
                }
                rename_no_replace(&source, &target)
            } else { fs::create_dir(&target) };
            match result {
                Ok(()) => { self.notice = format!("Updated {}", target.display()); for t in &mut self.local_tabs { t.tree_cache = HashMap::new(); if t.loaded { t.refresh(); } } }
                Err(e) => self.notice = format!("Local operation failed: {e}"),
            }
        } else if open { self.local_edit = Some((folder, source, name)); }
    }

    fn topic_window(&mut self, ctx: &egui::Context) {
        let Some((index, chat, mut title)) = self.create_topic.take() else { return; };
        let mut open = true;
        let mut confirm = false;
        egui::Window::new("Create topic").open(&mut open).collapsible(false).show(ctx, |ui| {
            ui.label("Create or reuse an exact topic name. Queued uploads will wait for confirmation.");
            ui.text_edit_singleline(&mut title);
            if ui.add_enabled(!title.trim().is_empty() && title.trim().chars().count() <= 128, egui::Button::new("Queue topic")).clicked() { confirm = true; }
        });
        if confirm {
            if !self.remote_tabs.iter().any(|t| t.id == index) { self.notice = "Topic tab closed; creation cancelled".into(); return; }
            let title = title.trim().to_owned();
            if let Some(group) = self.chats.iter().find(|c| c.id == chat) {
                let mut matching = group.topics.iter().filter(|t| t.title == title);
                let existing = matching.next().map(|t| t.id);
                if matching.next().is_some() {
                    self.notice = "Multiple topics have that exact title. Select the intended topic by ID.".into();
                    return;
                }
                let to = Destination { chat, topic: existing, label: format!("{} / {}", group.name(), title),
                    pending_title: existing.is_none().then_some(title.clone()) };
                if existing.is_some() && !self.state.jobs.iter().any(|j| j.status != Status::Done &&
                    j.settings.namespace == self.state.settings.namespace &&
                    matches!(&j.action, Action::CreateTopic { to: d } if d.chat == chat && d.pending_title.as_deref() == Some(title.as_str()))) {
                    for j in &mut self.state.jobs {
                        if j.status == Status::Pending && j.settings.namespace == self.state.settings.namespace {
                            if let Some(d) = j.action.destination_mut() {
                                if d.chat == chat && d.pending_title.as_deref() == Some(title.as_str()) { *d = to.clone(); }
                            }
                        }
                    }
                }
                if let Some(tab) = self.remote_tabs.iter_mut().find(|t| t.id == index) { tab.choose(to.clone(), &mut self.remote_cache); }
                if to.pending_title.is_some() && !self.state.jobs.iter().any(|j| j.status != Status::Done &&
                    j.settings.namespace == self.state.settings.namespace && matches!(&j.action, Action::CreateTopic { to: d } if d == &to)) {
                    let dependent = self.state.jobs.iter().position(|j| j.status == Status::Pending && j.settings.namespace == self.state.settings.namespace &&
                        j.action.destination().is_some_and(|d| d.chat == to.chat && d.pending_title == to.pending_title));
                    self.enqueue(vec![Action::CreateTopic { to }]);
                    if let Some(i) = dependent {
                        if let Some(job) = self.state.jobs.pop() { self.state.jobs.insert(i, job); }
                        self.persist();
                    }
                } else { self.persist(); }
            }
        } else if open { self.create_topic = Some((index, chat, title)); }
    }

    fn queue_panel(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("queue").resizable(true).default_height(245.0).min_height(155.0).show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.heading("Transfer & enrichment queue");
                let pending = self.state.jobs.iter().filter(|j| j.status == Status::Pending).count();
                let complete = self.state.jobs.iter().filter(|j| j.status == Status::Done).count();
                ui.label(format!("{pending} pending · {complete}/{} done", self.state.jobs.len()));
                let needs_review = self.state.jobs.iter().any(|j| j.status == Status::Paused || j.status == Status::Review);
                if ui.add_enabled(!self.running && pending > 0 && self.active.is_none() && !needs_review, egui::Button::new("Start queue").fill(Color32::from_rgb(31, 92, 75))).clicked() {
                    self.running = self.persist();
                    if self.running { self.notice = "Queue started".into(); }
                }
                if ui.add_enabled(self.running, egui::Button::new("Pause after job")).clicked() {
                    self.running = false;
                    self.notice = "Queue will pause when the active job finishes.".into();
                }
                if ui.add_enabled(self.transfer_active() && !self.stopping_transfer, egui::Button::new("Pause transfer now")).on_hover_text("Stop the current transfer; retain the job and confirmed files/parts.").clicked() {
                    self.running = false;
                    self.stopping_transfer = true;
                    if let Some(cancel) = &self.cancel { cancel.store(true, Ordering::Relaxed); }
                    self.notice = "Stopping current transfer… local music preparation may finish first; accepted sends remain on Telegram.".into();
                }
                if self.stopping_transfer { ui.label("Stopping…"); }
                if ui.button("Clear completed").clicked() {
                    let done = self.state.jobs.iter().filter(|j| j.status == Status::Done).map(|j| j.id).collect::<Vec<_>>();
                    self.state.jobs.retain(|j| j.status != Status::Done);
                    self.state.jobs.shrink_to_fit();
                    if self.persist() { for id in done { let _ = upload::cleanup(id); } }
                }
            });
            if let Some((processed, total, detail)) = &self.catalog_progress {
                let fraction = if *total > 0 { *processed as f32 / *total as f32 } else { 0.0 };
                ui.add(egui::ProgressBar::new(fraction).text(format!("Catalog scan: {processed}/{total} checked")));
                ui.label(RichText::new(detail).small());
            }
            if let Some((name, current, total)) = &self.encoding {
                let fraction = if *total > 0 { *current as f32 / *total as f32 } else { 0.0 };
                ui.add(egui::ProgressBar::new(fraction).text(if *total > 0 {
                    format!("FLAME · {name} · {:.0}%", fraction * 100.0)
                } else { format!("FLAME · {name} · encoding…") }));
            }
            if self.active_job.is_some() && !self.progress.files.is_empty() {
                let sum: u64 = self.progress.files.values().map(|(current, _, _)| *current).sum();
                let confirmed = self.progress.files.values().filter(|(_, _, yes)| *yes).count();
                let seconds = self.progress.started.elapsed().as_secs_f64().max(0.1);
                let rate = sum as f64 / seconds;
                if self.progress.total > 0 {
                    let frac = (sum as f64 / self.progress.total as f64).min(1.0) as f32;
                    let remaining = self.progress.total.saturating_sub(sum);
                    let eta = if rate > 0.0 { format!(" · ~{}s", (remaining as f64 / rate).ceil() as u64) } else { String::new() };
                    ui.add(egui::ProgressBar::new(frac).text(format!("Current batch: {} / {} · {}/s{} · {confirmed} confirmed",
                        bytes(sum), bytes(self.progress.total), bytes(rate as u64), eta)));
                }
                for (name, (current, total, confirmed)) in self.progress.files.iter().filter(|(_, (_, _, yes))| !*yes).take(4) {
                    let fraction = if *total > 0 { *current as f32 / *total as f32 } else { 0.0 };
                    ui.add(egui::ProgressBar::new(fraction).text(format!("{name} · {} / {}{}", bytes(*current), bytes(*total),
                        if *confirmed { " · sent" } else { "" })));
                }
            }
            ui.separator();
            ui.columns(2, |columns| {
                let mut remove = None;
                let mut retry = None;
                let height = columns[0].available_height();
                egui::ScrollArea::vertical().id_salt("jobs").max_height(height).auto_shrink([false, false]).show(&mut columns[0], |ui| {
                    for job in &self.state.jobs {
                        ui.horizontal_wrapped(|ui| {
                            let color = match job.status {
                                Status::Done => ACCENT, Status::Running => Color32::LIGHT_BLUE,
                                Status::Paused => Color32::YELLOW,
                                Status::Failed | Status::Review => Color32::LIGHT_RED, _ => Color32::GRAY,
                            };
                            ui.label(RichText::new(job.status.name()).color(color).small().strong());
                            ui.label(RichText::new(format!("#{} {}", job.id, job.action.label())).size(13.0)).on_hover_text(format!("Session: {}\n{}", job.settings.namespace, job.detail));
                            if job.status != Status::Running {
                                if ui.small_button(if job.status == Status::Paused { "Cancel" } else { "Remove" }).clicked() { remove = Some(job.id); }
                            }
                            if matches!(job.status, Status::Failed | Status::Review | Status::Paused) {
                                if ui.small_button(if job.status == Status::Paused { "Resume…" } else { "Retry…" }).clicked() { retry = Some(job.id); }
                            }
                        });
                        if !job.detail.is_empty() {
                            ui.add(egui::Label::new(RichText::new(&job.detail).small().color(Color32::GRAY)).truncate()).on_hover_text(&job.detail);
                        }
                        match &job.action {
                            Action::Upload { files, to } => {
                                ui.label(RichText::new(format!("{} · Topic {:?} · {} threads · {} concurrent · {}", to.chat, to.topic, job.settings.threads, job.settings.parallel, job.settings.namespace)).small().color(Color32::GRAY));
                                ui.push_id(job.id, |ui| {
                                    ui.collapsing(format!("{} local files", files.len()), |ui| {
                                        for file in files { ui.label(file.display().to_string()); }
                                    });
                                });
                            }
                            Action::MusicUpload { file, to } => {
                                ui.label(RichText::new(format!("Chat {} / {:?} · {} · {}", to.chat, to.topic, job.settings.namespace,
                                    if is_flac(file) { format!("FLAC + {} kbps MP3", job.settings.bitrate) } else { "MP3, no re-encoding".into() })).small().color(Color32::GRAY));
                            }
                            Action::ConvertUpload { roots, to, recursive } => {
                                ui.label(RichText::new(format!("Chat {} / {:?} · {} · original FLAC + {} kbps MP3",
                                    to.chat, to.topic, if *recursive { "Recursive" } else { "Top level" }, job.settings.bitrate)).small().color(Color32::GRAY));
                                ui.push_id(job.id, |ui| { ui.collapsing("Selected paths", |ui| { for p in roots { ui.label(p.display().to_string()); } }); });
                            }
                            Action::FolderUpload { roots, to, recursive, music } => {
                                ui.label(RichText::new(format!("Chat {} / {:?} · {} · {}", to.chat, to.topic,
                                    if *recursive { "Recursive" } else { "Top level" }, if *music { "Music auto" } else { "Originals" })).small().color(Color32::GRAY));
                                ui.push_id(job.id, |ui| { ui.collapsing("Selected paths", |ui| { for p in roots { ui.label(p.display().to_string()); } }); });
                            }
                            Action::CatalogScan { from, selected, full } => {
                                ui.label(RichText::new(format!("Chat {} / {:?} · {}",from.chat,from.topic,
                                    if *full {"Verify all"} else if selected.is_empty() {"Incremental"} else {"Selected messages"})).small().color(Color32::GRAY));
                            }
                            Action::CatalogPublish { to } => {
                                ui.label(RichText::new(format!("Chat {} / {:?} · pending JSON.gz only",to.chat,to.topic)).small().color(Color32::GRAY));
                            }
                            Action::FolderTopics { root, to, .. } => {
                                ui.label(format!("{} → chat {} (originals)", root.display(), to.chat));
                            }
                            Action::Download { export, folder, .. } => {
                                ui.push_id(job.id, |ui| {
                                    ui.collapsing(format!("{} remote files", export.messages.len()), |ui| {
                                        ui.label(folder.display().to_string());
                                        for file in &export.messages { ui.label(format!("#{} {}", file.id, file.file)); }
                                    });
                                });
                            }
                            _ => {}
                        }
                        if !job.music_reports.is_empty() {
                            let confirmed = job.music_reports.iter().filter(|r| r.confirmed).count();
                            ui.push_id(("music-report", job.id), |ui| {
                                ui.collapsing(format!("Music summary · {confirmed}/{} confirmed/saved", job.music_reports.len()), |ui| {
                                    for report in &job.music_reports {
                                        ui.label(RichText::new(format!("{} · {} · {} variant(s)",
                                            if report.confirmed { "Confirmed/saved" } else { "Validated; not confirmed/saved" }, report.source, report.variants)).strong());
                                        ui.label(&report.detail);
                                    }
                                });
                            });
                        }
                        ui.separator();
                    }
                });
                if let Some(id) = remove {
                    let uncertain = self.state.jobs.iter().find(|j| j.id == id).is_some_and(|j| matches!(j.status, Status::Paused | Status::Review));
                    let remove = !uncertain || rfd::MessageDialog::new().set_title("Cancel retained transfer?")
                        .set_description("Remove this job and its local checkpoint? Files already accepted by Telegram will remain there.")
                        .set_buttons(rfd::MessageButtons::YesNo).show() == rfd::MessageDialogResult::Yes;
                    if remove {
                        self.state.jobs.retain(|j| j.id != id || j.status == Status::Running);
                        if self.state.jobs.capacity() > self.state.jobs.len().saturating_mul(2) + 16 { self.state.jobs.shrink_to_fit(); }
                        if self.persist() { if let Err(e) = upload::cleanup(id) { self.append_log(&format!("Checkpoint cleanup: {e}\n")); } }
                    }
                }
                if let Some(id) = retry {
                    if let Some(job) = self.state.jobs.iter().find(|j| j.id == id) {
                        let help = if matches!(&job.action,Action::CatalogPublish{..}) {
                            "The durable catalog outbox will check the exact content-addressed document and caption in Telegram before trying an uncertain publication again. Continue?"
                        } else if matches!(&job.action,Action::CatalogScan{..}) {
                            "Completed catalog records remain saved; unchanged documents will be skipped. Continue the analysis?"
                        } else if job.action.is_checkpointed_upload() {
                            "Confirmed files and binary parts will be skipped when a checkpoint is available. If Telegram accepted a send immediately before interruption, but no acknowledgement was saved, it may still be present. Check the destination before resuming; remove and queue only the missing files when necessary. Resume the remaining items?"
                        } else if job.action.is_transfer() {
                            "This operation uses the underlying TDL/ForumClone state, not the per-part upload checkpoint. Review the destination/local files first. Retrying may repeat unconfirmed work. Resume?"
                        } else { "Retry this local operation?" };
                        let yes = rfd::MessageDialog::new().set_title("Resume / retry operation?")
                            .set_description(help).set_buttons(rfd::MessageButtons::YesNo).show() == rfd::MessageDialogResult::Yes;
                        if yes {
                            if let Some(job) = self.state.jobs.iter_mut().find(|j| j.id == id) { job.status = Status::Pending; job.detail.clear(); }
                            self.running = false;
                            if self.persist() && self.active.is_none() && !self.state.jobs.iter().any(|j| matches!(j.status, Status::Paused | Status::Review)) {
                                self.running = true;
                            }
                        }
                    }
                }
                let ui = &mut columns[1];
                ui.horizontal(|ui| {
                    ui.strong("Activity / DBG");
                    if ui.small_button("Copy").clicked() { ui.ctx().copy_text(self.log.text().to_owned()); }
                    if ui.small_button("Copy music summary").clicked() {
                        let mut report = String::new();
                        for job in &self.state.jobs {
                            for row in &job.music_reports {
                                report.push_str(&format!("#{} · {} · {} · {} variant(s) · {}\n", job.id, row.source, row.detail, row.variants, if row.confirmed { "confirmed/saved" } else { "validated; not confirmed/saved" }));
                            }
                        }
                        ui.ctx().copy_text(report);
                    }
                    if ui.small_button("Clear").clicked() { self.log.clear(); }
                });
                self.log.show(ui);
            });
        });
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let mut open = self.settings_open;
        let mut apply = false;
        egui::Window::new("Enricher settings").open(&mut open).collapsible(false).resizable(true)
            .default_width(580.0).show(ctx, |ui| {
                egui::ScrollArea::vertical().max_height(670.0).show(ui, |ui| {
                let draft = &mut self.draft;
                ui.label("Executables — actual binaries, not .bat wrappers. Existing TDL login is reused.");
                egui::Grid::new("executables").num_columns(3).spacing([10.0, 8.0]).show(ui, |ui| {
                    for (label, value) in [
                        ("TDL", &mut draft.tdl), ("FFmpeg", &mut draft.ffmpeg),
                        ("FFprobe", &mut draft.ffprobe), ("FLAME", &mut draft.flame),
                    ] {
                        ui.label(label);
                        ui.add(egui::TextEdit::singleline(value).desired_width(315.0));
                        if ui.small_button("…").clicked() {
                            if let Some(file) = rfd::FileDialog::new().add_filter("Executables", &["exe"]).pick_file() {
                                *value = file.to_string_lossy().into_owned();
                            }
                        }
                        ui.end_row();
                    }
                    ui.label("TDL namespace"); ui.text_edit_singleline(&mut draft.namespace);
                    ui.menu_button("Presets", |ui| {
                        for value in ["default", "enricher"] {
                            if ui.button(value).clicked() { draft.namespace = value.into(); ui.close_menu(); }
                        }
                    }); ui.end_row();
                    ui.label("Read namespace (optional)"); ui.text_edit_singleline(&mut draft.browse_namespace); ui.label("Same account, separate login"); ui.end_row();
                    ui.label("NTP host"); ui.text_edit_singleline(&mut draft.ntp); ui.label("Empty: system clock"); ui.end_row();
                });
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label("Reconnect timeout (s)"); ui.add(egui::DragValue::new(&mut draft.reconnect_secs).range(10..=600));
                    ui.label("Read timeout (s)"); ui.add(egui::DragValue::new(&mut draft.query_secs).range(15..=1800));
                });
                ui.checkbox(&mut draft.clock_fallback, "Retry safe clock initialization failures with system clock / alternative NTP hosts");
                ui.checkbox(&mut draft.tdl_debug, "Enable verbose TDL debug logging");
                ui.label(RichText::new("Leave read namespace empty to reuse your login: queries wait for the next transfer batch. For live browsing during a long upload, independently log in to the SAME Telegram account in a separate namespace, then enter its name here. No session data is copied.").small());
                ui.separator();
                ui.label("Transfer settings");
                ui.checkbox(&mut draft.recursive, "Include subdirectories in folder uploads");
                ui.checkbox(&mut draft.auto_browse, "Load recent media when selecting a new Telegram location");
                ui.checkbox(&mut draft.use_forumclone, "Use ForumClone for uploads (automatic binary splitting)");
                ui.horizontal(|ui| {
                    ui.label("Threads per file"); ui.add(egui::DragValue::new(&mut draft.threads).range(1..=32));
                    ui.label("Concurrent files"); ui.add(egui::DragValue::new(&mut draft.parallel).range(1..=8));
                });
                ui.horizontal(|ui| {
                    ui.label("Binary part size");
                    ui.selectable_value(&mut draft.split_size, 2, "2000 MiB");
                    ui.selectable_value(&mut draft.split_size, 4, "4000 MiB (Premium)");
                });
                ui.horizontal(|ui| {
                    ui.label("Recent messages"); ui.add(egui::DragValue::new(&mut draft.recent_limit).range(10..=5000));
                });
                ui.separator();
                ui.heading("Music enrichment");
                ui.checkbox(&mut draft.auto_music, "Automatic music upload: FLAC + MP3, or existing MP3");
                ui.checkbox(&mut draft.replay_catalog, "Collect Replay catalog metadata for confirmed audio uploads")
                    .on_hover_text("Requires exact server receipts from ForumClone 0.3.6+. Does not publish automatically. Original transfers remain byte-for-byte unchanged.");
                ui.checkbox(&mut draft.replay_gain, "Calculate per-track ReplayGain and peak (no normalization)");
                ui.checkbox(&mut draft.online_tags, "Fill missing tags via MusicBrainz");
                ui.checkbox(&mut draft.online_art, "Find missing embedded covers via Cover Art Archive");
                ui.checkbox(&mut draft.online_lyrics, "Find missing lyrics via LRCLIB");
                ui.label(RichText::new("Online lookup sends artist, title, album and duration, never audio or Telegram account details. Existing tags and lyrics take precedence.").small());
                ui.horizontal(|ui| {
                    ui.label("FLAME CBR");
                    egui::ComboBox::from_id_salt("bitrate").selected_text(format!("{} kbps", draft.bitrate)).show_ui(ui, |ui| {
                        for n in [64, 80, 96, 112, 128, 160, 192, 224, 256, 320] {
                            ui.selectable_value(&mut draft.bitrate, n, format!("{n} kbps"));
                        }
                    });
                });
                ui.label(RichText::new("Changes apply to new jobs only. Existing jobs retain their session, destination and options. Switching TDL sessions resets the Telegram browser.").small());
                if ui.add_enabled(!self.busy(), egui::Button::new("Save settings")).clicked() { apply = true; }
                });
            });
        if apply {
            self.draft.normalize();
            let reset = self.state.settings.namespace != self.draft.namespace || self.state.settings.browse_namespace != self.draft.browse_namespace || self.state.settings.tdl != self.draft.tdl;
            if reset || self.state.settings.recent_limit != self.draft.recent_limit {
                self.remote_cache.clear();
            }
            self.state.settings = self.draft.clone();
            if reset {
                self.chats = Vec::new();
                self.create_topic = None;
                for tab in &mut self.remote_tabs { tab.reset(); }
            }
            self.persist();
            open = false;
        }
        self.settings_open = open;
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let started = Instant::now();
        let backlog = self.handle_events();
        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        if ctx.input(|i| i.viewport().close_requested()) {
            self.running = false;
            if self.busy() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.notice = "Wait for the current operation to complete before exiting. Queue paused.".into();
            } else {
                return;
            }
        }
        if minimized {
            // Keep the queue alive without rebuilding invisible browser/log UI.
            self.tick_queue(ctx);
            self.finish_frame(ctx, frame, started, backlog, true);
            return;
        }
        self.toolbar(ctx);
        if !ctx.wants_keyboard_input() && ctx.input(|i| i.key_pressed(egui::Key::F9)) { self.queue_visible = !self.queue_visible; }
        if self.queue_visible { self.queue_panel(ctx); }
        self.drop_target = None;
        let mut pane_rects = [egui::Rect::NOTHING; 2];
        egui::CentralPanel::default().show(ctx, |ui| {
            let max_left = (ui.available_width() - 320.0).max(320.0);
            let default_left = ui.available_width() * 0.5;
            egui::SidePanel::left("browser-left").resizable(true).default_width(default_left).width_range(320.0..=max_left).show_inside(ui, |column| {
                pane_rects[0] = column.available_rect_before_wrap();
                if ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| pane_rects[0].contains(p))) { self.focused = 0; }
                column.push_id(0, |ui| self.browser_panel(ui, ctx, 0));
                if self.drag.as_ref().is_some_and(|d| d.pane != 0) && ctx.input(|i| i.pointer.hover_pos().is_some_and(|p| pane_rects[0].contains(p))) {
                    column.painter().rect_stroke(pane_rects[0], 5.0, egui::Stroke::new(2.0_f32, ACCENT), egui::StrokeKind::Inside);
                }
            });
            egui::CentralPanel::default().show_inside(ui, |column| {
                pane_rects[1] = column.available_rect_before_wrap();
                if ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| pane_rects[1].contains(p))) { self.focused = 1; }
                column.push_id(1, |ui| self.browser_panel(ui, ctx, 1));
                if self.drag.as_ref().is_some_and(|d| d.pane != 1) && ctx.input(|i| i.pointer.hover_pos().is_some_and(|p| pane_rects[1].contains(p))) {
                    column.painter().rect_stroke(pane_rects[1], 5.0, egui::Stroke::new(2.0_f32, ACCENT), egui::StrokeKind::Inside);
                }
            });
        });
        if ctx.input(|i| i.pointer.any_released() || !i.pointer.primary_down()) {
            if let Some(drag) = self.drag.take() {
                if let Some(p) = ctx.input(|i| i.pointer.interact_pos()) {
                    let pane = 1 - drag.pane;
                    if pane_rects[pane].contains(p) && ctx.input(|i| i.pointer.any_released()) {
                        let target = self.drop_target.take().filter(|(i, _)| *i == pane).map(|(_, t)| t).unwrap_or_else(|| self.panel_target(pane));
                        match self.actions_for(drag.items, target) { Ok(a) => self.enqueue(a), Err(e) => self.notice = e }
                    }
                }
            }
        }
        self.topic_window(ctx);
        self.local_edit_window(ctx);
        if self.settings_open { self.settings_window(ctx); }
        if self.perf.window(ctx) {
            ctx.copy_text(self.perf.memory_report(&self.memory_breakdown()));
        }
        self.tick_queue(ctx);
        self.finish_frame(ctx, frame, started, backlog, false);
    }
}

impl App {
    fn memory_breakdown(&self) -> String {
        use std::mem::size_of;
        let mut local_entries = 0;
        let mut local_bytes = 0;
        let mut tree_dirs = 0;
        let mut tree_children = 0;
        let mut tree_bytes = 0;
        for tab in &self.local_tabs {
            local_entries += tab.entries.len();
            local_bytes += tab.entries.capacity() * size_of::<Entry>()
                + tab.entries.iter().map(|e| e.path.capacity() + e.name.capacity()).sum::<usize>();
            tree_dirs += tab.tree_cache.len();
            tree_bytes += tab.tree_cache.capacity() * size_of::<(PathBuf, Vec<PathBuf>)>();
            for (path, children) in &tab.tree_cache {
                tree_children += children.len();
                tree_bytes += path.capacity() + children.capacity() * size_of::<PathBuf>()
                    + children.iter().map(|p| p.capacity()).sum::<usize>();
            }
        }
        let mut unique = HashSet::new();
        let mut remote_bytes = 0;
        let mut remote_rows = 0;
        for snapshot in self.remote_cache.snapshots().chain(self.remote_tabs.iter().filter_map(|t| t.export.as_ref())) {
            if unique.insert(Arc::as_ptr(snapshot)) {
                remote_bytes += snapshot.estimated_bytes;
                remote_rows += snapshot.messages.len();
            }
        }
        let b = |n: usize| bytes(n as u64);
        format!("Local tabs: {} ({} loaded) | {} entries | list estimate {}\nLocal tree: {} cached directories / {} child paths | estimate {}\nTelegram: {} tabs | {} unique snapshots / {} messages | estimate {}\nShared history: {} lists / {} estimated (budget {}; open tabs can pin extra)\nQueue: {} jobs / {} music reports | {} allocated job slots | {} progress rows\nActivity: {} retained / {} allocated (text + line index)",
            self.local_tabs.len(), self.local_tabs.iter().filter(|t| t.loaded).count(),
            local_entries, b(local_bytes), tree_dirs, tree_children, b(tree_bytes),
            self.remote_tabs.len(), unique.len(), remote_rows, b(remote_bytes),
            self.remote_cache.len(), b(self.remote_cache.estimated_bytes()), b(browse_cache::BUDGET),
            self.state.jobs.len(), self.state.jobs.iter().map(|j| j.music_reports.len()).sum::<usize>(),
            self.state.jobs.capacity(), self.progress.files.len(), b(self.log.text().len()), b(self.log.allocated_bytes()))
    }

    fn finish_frame(&mut self, ctx: &egui::Context, frame: &eframe::Frame, started: Instant, backlog: bool, minimized: bool) {
        let busy = self.busy();
        perf::schedule(ctx, busy, backlog, minimized, self.perf.recording);
        if self.perf.recording {
            let view = perf::ViewState::from_context(ctx, busy, self.queue_visible);
            self.perf.frame(view, started.elapsed(), frame.info().cpu_usage, self.log.text().len());
        }
    }
}

fn main() -> eframe::Result<()> {
    let store = match Store::open(data_root()) {
        Ok(s) => s,
        Err(e) => {
            rfd::MessageDialog::new().set_title("Enricher").set_description(&e).set_level(rfd::MessageLevel::Error).show();
            return Ok(());
        }
    };
    let state = match store.load() {
        Ok(s) => s,
        Err(e) => {
            rfd::MessageDialog::new().set_title("Enricher").set_description(&e).set_level(rfd::MessageLevel::Error).show();
            return Ok(());
        }
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1350.0, 900.0]).with_min_inner_size([1050.0, 700.0]),
        ..Default::default()
    };
    eframe::run_native(&format!("Enricher {VERSION}"), options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, store, state)))))
}

#[cfg(test)]
mod browser_tests {
    use super::*;

    #[test]
    fn both_palettes_ignore_windows_appearance_from_first_frame() {
        for (classic, expected_fill) in [
            (true, Color32::from_rgb(9, 20, 36)),
            (false, Color32::from_rgb(20, 24, 29)),
        ] {
            let ctx = egui::Context::default();
            ctx.set_theme(egui::ThemePreference::System);
            apply_theme(&ctx, classic);
            for system_theme in [egui::Theme::Light, egui::Theme::Dark, egui::Theme::Light] {
                let input = egui::RawInput { system_theme: Some(system_theme), ..Default::default() };
                let _ = ctx.run(input, |ctx| {
                    assert_eq!(ctx.theme(), egui::Theme::Dark);
                    assert!(ctx.style().visuals.dark_mode);
                    assert_eq!(ctx.style().visuals.panel_fill, expected_fill);
                });
            }
            // Switching Classic/Modern after the first frame must also
            // keep the same explicit dark theme preference.
            apply_theme(&ctx, !classic);
            let expected_after_switch = if classic {
                Color32::from_rgb(20, 24, 29)
            } else {
                Color32::from_rgb(9, 20, 36)
            };
            let _ = ctx.run(egui::RawInput {
                system_theme: Some(egui::Theme::Light),
                ..Default::default()
            }, |ctx| {
                assert_eq!(ctx.theme(), egui::Theme::Dark);
                assert_eq!(ctx.style().visuals.panel_fill, expected_after_switch);
            });
        }
    }

    #[test]
    fn local_tabs_load_lazily_and_collapsed_branches_release_cached_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let child = root.join("child");
        std::fs::create_dir(&child).unwrap();
        let mut tab = LocalTab::new(root.clone());
        assert!(!tab.loaded && tab.entries.is_empty());
        tab.refresh();
        assert!(tab.loaded && tab.entries.iter().any(|e| e.path == child));
        tab.expanded.insert(root.clone());
        tab.expanded.insert(child.clone());
        tab.tree_cache.insert(root.clone(), vec![child.clone()]);
        tab.tree_cache.insert(child.clone(), vec![]);
        tab.expanded.remove(&root);
        tab.prune_tree_cache();
        assert!(tab.tree_cache.is_empty());
        assert!(tab.expanded.contains(&child)); // reopening restores expansion
    }

    #[test]
    fn explorer_selection_ranges_and_toggle() {
        let mut selected = BTreeSet::new();
        let mut anchor = None;
        let rows = [1, 2, 3, 4, 5];
        select_row(&mut selected, &mut anchor, rows.iter(), &2, egui::Modifiers::NONE);
        select_row(&mut selected, &mut anchor, rows.iter(), &4, egui::Modifiers { shift: true, ..Default::default() });
        assert_eq!(selected, BTreeSet::from([2, 3, 4]));
        select_row(&mut selected, &mut anchor, rows.iter(), &3, egui::Modifiers { ctrl: true, ..Default::default() });
        assert_eq!(selected, BTreeSet::from([2, 4]));
        select_row(&mut selected, &mut anchor, rows.iter(), &5, egui::Modifiers::NONE);
        assert_eq!(selected, BTreeSet::from([5]));
    }
}
