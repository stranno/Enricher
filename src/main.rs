#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod model;
mod music;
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
    selected: BTreeSet<PathBuf>,
    error: Option<String>,
    expanded: BTreeSet<PathBuf>,
    tree_cache: HashMap<PathBuf, Vec<PathBuf>>,
    roots: Vec<PathBuf>,
}
impl LocalTab {
    fn new(folder: PathBuf) -> Self {
        let mut tab = Self { address: folder.to_string_lossy().into_owned(), folder,
            filter: String::new(), entries: vec![], selected: BTreeSet::new(), error: None,
            expanded: BTreeSet::new(), tree_cache: HashMap::new(), roots: local_roots() };
        tab.expand_ancestors();
        tab.refresh();
        tab
    }
    fn expand_ancestors(&mut self) {
        self.expanded.extend(self.folder.ancestors().skip(1).map(std::path::Path::to_path_buf));
        if let Some(root) = self.folder.ancestors().last() {
            if !self.roots.iter().any(|p| p == root) { self.roots.push(root.to_path_buf()); }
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
        self.refresh();
    }
    fn refresh(&mut self) {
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
                let present: HashSet<_> = self.entries.iter().map(|e| e.path.clone()).collect();
                self.selected.retain(|p| present.contains(p));
            }
            Err(e) => { self.error = Some(e.to_string()); self.entries.clear(); self.selected.clear(); }
        }
    }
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
    export: Option<Export>,
    selected: BTreeSet<i64>,
    filter: String,
    tree_filter: String,
    expanded: BTreeSet<i64>,
    cache: HashMap<(i64, Option<i64>), Export>,
    auto_pending: bool,
}
impl RemoteTab {
    fn new(id: u64, location: RemoteLocation) -> Self {
        Self { id, chat: location.chat, destination: location.destination, export: None,
            selected: BTreeSet::new(), filter: String::new(), tree_filter: String::new(),
            expanded: location.expanded.into_iter().collect(), cache: HashMap::new(), auto_pending: true }
    }
    fn location(&self) -> RemoteLocation {
        RemoteLocation { chat: self.chat, destination: self.destination.clone(), expanded: self.expanded.iter().copied().collect() }
    }
    fn reset(&mut self) {
        *self = Self::new(self.id, RemoteLocation::default());
    }
    fn choose(&mut self, destination: Destination) {
        self.chat = Some(destination.chat);
        self.expanded.insert(destination.chat);
        self.export = self.cache.get(&(destination.chat, destination.topic)).cloned();
        self.auto_pending = self.export.is_none();
        self.destination = Some(destination);
        self.selected.clear();
        self.filter.clear();
    }
}

fn telegram_tree_row(ui: &mut egui::Ui, depth: usize, expandable: bool, expanded: bool, selected: bool, name: &str, id: &str, icon: &str) -> (bool, bool) {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 25.0), egui::Sense::click());
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    let visuals = ui.visuals();
    if selected { painter.rect_filled(rect, 3.0, visuals.selection.bg_fill); }
    else if response.hovered() { painter.rect_filled(rect, 3.0, visuals.widgets.hovered.bg_fill); }
    let start = rect.left() + 6.0 + depth as f32 * 23.0;
    if depth > 0 {
        let x = rect.left() + 14.0;
        let stroke = egui::Stroke::new(1.0, visuals.widgets.noninteractive.bg_stroke.color);
        painter.line_segment([egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())], stroke);
        painter.line_segment([egui::pos2(x, rect.center().y), egui::pos2(start, rect.center().y)], stroke);
    }
    let arrow = egui::Rect::from_min_size(egui::pos2(start, rect.top()), egui::vec2(20.0, rect.height()));
    if expandable {
        painter.text(arrow.center(), egui::Align2::CENTER_CENTER, if expanded { "▾" } else { "▸" }, egui::FontId::proportional(14.0), visuals.text_color());
    }
    let icon_pos = egui::pos2(start + 23.0, rect.center().y);
    painter.text(icon_pos, egui::Align2::LEFT_CENTER, icon, egui::FontId::proportional(14.0), ACCENT);
    let color = if selected { visuals.selection.stroke.color } else { visuals.text_color() };
    let id_galley = painter.layout_no_wrap(id.to_owned(), egui::FontId::monospace(11.0), Color32::GRAY);
    let id_x = rect.right() - id_galley.size().x - 6.0;
    if id_x > icon_pos.x + 60.0 {
        painter.galley(egui::pos2(id_x, rect.center().y - id_galley.size().y * 0.5), id_galley, Color32::GRAY);
    }
    let label_rect = egui::Rect::from_min_max(egui::pos2(icon_pos.x + 22.0, rect.top()), egui::pos2((id_x - 7.0).max(icon_pos.x + 22.0), rect.bottom()));
    painter.with_clip_rect(label_rect.intersect(rect)).text(label_rect.left_center(), egui::Align2::LEFT_CENTER, name, egui::FontId::proportional(14.0), color);
    let clicked = response.clicked();
    let toggle = clicked && expandable && response.interact_pointer_pos().is_some_and(|p| arrow.contains(p));
    response.on_hover_text(format!("{name} · {id}"));
    (clicked && !toggle, toggle)
}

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
    read_cancel: Option<Arc<AtomicBool>>,
    stopping_transfer: bool,
    progress: TransferProgress,
    running: bool,
    log: String,
    notice: String,
    settings_open: bool,
    draft: Settings,
}
impl App {
    fn new(cc: &eframe::CreationContext<'_>, store: Store, state: State) -> Self {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = Color32::from_rgb(20, 24, 29);
        visuals.window_fill = Color32::from_rgb(24, 29, 34);
        visuals.extreme_bg_color = Color32::from_rgb(14, 18, 22);
        visuals.selection.bg_fill = Color32::from_rgb(37, 83, 75);
        cc.egui_ctx.set_visuals(visuals);
        let mut style = (*cc.egui_ctx.style()).clone();
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(9.0, 5.0);
        cc.egui_ctx.set_style(style);
        let local_tabs = state.local_paths.iter().cloned().enumerate().map(|(i, path)| {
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
        let draft = state.settings.clone();
        let (tx, rx) = mpsc::channel();
        let (read_tx, read_rx) = mpsc::channel();
        Self { store, state, local_tabs, local_active: 0, remote_tabs,
            remote_active: 0, next_tab, chats: vec![], tx, rx, active: None, active_job: None,
            cancel: None, read_tx, read_rx, read_active: None, read_cancel: None, stopping_transfer: false, progress: TransferProgress::default(), running: false, log: String::new(), notice: "Choose Settings to configure executables; then connect to Telegram.".into(),
            settings_open: false, draft }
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
        self.log.push_str(message);
        const LIMIT: usize = 96 * 1024;
        if self.log.len() > LIMIT {
            let mut start = self.log.len() - LIMIT;
            while !self.log.is_char_boundary(start) { start += 1; }
            self.log.drain(..start);
        }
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
            self.read_cancel = Some(worker::start(work, self.read_tx.clone(), ctx.clone()));
            return;
        }
        if self.active.is_some() { return; }
        self.active = Some(label.clone());
        self.active_job = id;
        self.append_log(&format!("\n--- {label} ---\n"));
        self.stopping_transfer = false;
        self.progress = TransferProgress::default();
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
            self.state.jobs.push(Job { id, action, settings: self.state.settings.clone(), status: Status::Pending, detail: String::new() });
        }
        self.notice = format!("{count} job(s) added. Review the destination, then Start queue.");
        // New jobs do not get silently incorporated into an already running session.
        self.running = false;
        self.persist();
    }

    fn handle_events(&mut self, ctx: &egui::Context) {
        // Interleave channels so a high-volume upload log cannot starve navigation.
        for i in 0..512 {
            let next = if i % 2 == 0 {
                self.read_rx.try_recv().map(|e| (true, e)).or_else(|_| self.rx.try_recv().map(|e| (false, e)))
            } else {
                self.rx.try_recv().map(|e| (false, e)).or_else(|_| self.read_rx.try_recv().map(|e| (true, e)))
            };
            let (read, event) = match next { Ok(e) => e, Err(_) => break };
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
                Event::Done(result) => {
                    let paused = !read && self.stopping_transfer;
                    let job_id = if read {
                        self.read_active = None;
                        self.read_cancel = None;
                        None
                    } else {
                        self.active = None;
                        self.cancel = None;
                        self.stopping_transfer = false;
                        self.active_job.take()
                    };
                    match result {
                        Ok(Outcome::Chats(chats)) => {
                            self.chats = chats;
                            // Retain existing tabs, but never keep a stale destination that disappeared.
                            for tab in &mut self.remote_tabs {
                                let Some(id) = tab.chat else { continue; };
                                let Some(chat) = self.chats.iter().find(|c| c.id == id) else { tab.reset(); continue; };
                                if let Some(target) = tab.destination.as_mut() {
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
                            if let Some(t) = self.remote_tabs.iter_mut().find(|t| t.id == tab) {
                                if t.cache.len() >= 8 { t.cache.clear(); }
                                t.cache.insert((target.chat, target.topic), export.clone());
                                if t.destination.as_ref().is_some_and(|d| d.chat == target.chat && d.topic == target.topic) {
                                    t.export = Some(export);
                                    t.selected.clear();
                                    self.notice = format!("{n} media messages loaded.");
                                }
                            }
                        }
                        Ok(Outcome::Tools(report)) => {
                            self.notice = "Tool check finished; see activity.".into();
                            self.append_log(&report);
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
                            for tab in &mut self.local_tabs { tab.refresh(); }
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
        if self.busy() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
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
                if self.read_active.is_some() && ui.button("Cancel query").clicked() {
                    if let Some(cancel) = &self.read_cancel { cancel.store(true, Ordering::Relaxed); }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(format!("Session: {}", self.state.settings.namespace));
                    if self.busy() { ui.spinner(); }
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

    fn local_panel(&mut self, ui: &mut egui::Ui) {
        ui.heading("Local files");
        ui.horizontal_wrapped(|ui| {
            for (i, tab) in self.local_tabs.iter().enumerate() {
                if ui.selectable_label(self.local_active == i, filename(&tab.folder)).on_hover_text(tab.folder.display().to_string()).clicked() {
                    self.local_active = i;
                }
            }
            if ui.button("+").on_hover_text("New local tab").clicked() {
                let folder = self.local_tabs[self.local_active].folder.clone();
                self.local_tabs.push(LocalTab::new(folder));
                self.local_active = self.local_tabs.len() - 1;
                self.persist();
            }
            if ui.add_enabled(self.local_tabs.len() > 1, egui::Button::new("Close tab")).clicked() {
                self.local_tabs.remove(self.local_active);
                self.local_active = self.local_active.min(self.local_tabs.len() - 1);
                self.persist();
            }
        });
        let remote = &self.remote_tabs[self.remote_active];
        let destination = remote.destination.clone();
        let forum = remote.chat.and_then(|id| self.chats.iter().find(|c| c.id == id))
            .filter(|chat| !chat.topics.is_empty())
            .map(|chat| Destination { chat: chat.id, topic: None, label: chat.name() });
        let settings = self.state.settings.clone();
        let mut dirty = false;
        let mut jobs = vec![];
        {
            let tab = &mut self.local_tabs[self.local_active];
            ui.horizontal(|ui| {
                if ui.button("Up").clicked() {
                    if let Some(parent) = tab.folder.parent().map(std::path::Path::to_path_buf) { tab.navigate(parent); dirty = true; }
                }
                if ui.button("Open folder…").clicked() {
                    if let Some(folder) = rfd::FileDialog::new().set_directory(&tab.folder).pick_folder() { tab.navigate(folder); dirty = true; }
                }
                if ui.button("Refresh").clicked() { tab.tree_cache.clear(); tab.refresh(); }
            });
            ui.horizontal(|ui| {
                let response = ui.add_sized([(ui.available_width() - 52.0).max(100.0), 26.0], egui::TextEdit::singleline(&mut tab.address));
                if ui.button("Go").clicked() || (response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) {
                    tab.navigate(PathBuf::from(tab.address.trim())); dirty = true;
                }
            });
            // Tree and file list remain visible at the same time.
            let tree_height = (ui.available_height() * 0.34).clamp(72.0, 220.0);
            let rows = tab.tree_rows();
            let mut toggle = None;
            let mut open = None;
            egui::Frame::group(ui.style()).show(ui, |ui| {
                egui::ScrollArea::vertical().id_salt(("local-tree", self.local_active)).max_height(tree_height)
                    .auto_shrink([false, false]).show_rows(ui, 24.0, rows.len(), |ui, range| {
                        for i in range {
                            let (path, depth, expanded) = &rows[i];
                            ui.horizontal(|ui| {
                                ui.add_space((*depth as f32 * 13.0).min(160.0));
                                if ui.small_button(if *expanded { "▼" } else { "▶" }).clicked() { toggle = Some(path.clone()); }
                                if ui.selectable_label(tab.folder == *path, filename(path)).on_hover_text(path.display().to_string()).clicked() { open = Some(path.clone()); }
                            });
                        }
                    });
            });
            if let Some(path) = toggle {
                if !tab.expanded.remove(&path) { tab.expanded.insert(path); }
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
            ui.add(egui::TextEdit::singleline(&mut tab.filter).hint_text("Filter files and folders").desired_width(f32::INFINITY));
            if let Some(error) = &tab.error { ui.colored_label(Color32::LIGHT_RED, error); }
            ui.horizontal(|ui| {
                if ui.button("Select visible").clicked() {
                    let filter = tab.filter.to_lowercase();
                    tab.selected.extend(tab.entries.iter().filter(|e| e.name.to_lowercase().contains(&filter)).map(|e| e.path.clone()));
                }
                if ui.button("Clear").clicked() { tab.selected.clear(); }
                ui.label(format!("{} selected", tab.selected.len()));
            });
            ui.separator();
            let height = (ui.available_height() - 97.0).max(65.0);
            let mut navigate = None;
            let filter = tab.filter.to_lowercase();
            let visible: Vec<_> = tab.entries.iter().filter(|e| e.name.to_lowercase().contains(&filter)).collect();
            egui::ScrollArea::vertical().id_salt(("local-files", self.local_active)).max_height(height).auto_shrink([false, false])
                .show_rows(ui, 26.0, visible.len(), |ui, row_range| {
                    for i in row_range {
                        let entry = visible[i];
                        ui.horizontal(|ui| {
                            let mut selected = tab.selected.contains(&entry.path);
                            if ui.checkbox(&mut selected, "").changed() {
                                if selected { tab.selected.insert(entry.path.clone()); } else { tab.selected.remove(&entry.path); }
                            }
                            if entry.dir {
                                ui.label(RichText::new("DIR").small().color(ACCENT));
                                if ui.selectable_label(false, &entry.name).on_hover_text("Open directory").clicked() { navigate = Some(entry.path.clone()); }
                            } else {
                                let width = (ui.available_width() - 90.0).max(35.0);
                                ui.add_sized([width, 22.0], egui::Label::new(&entry.name).truncate()).on_hover_text(&entry.name);
                                ui.label(RichText::new(bytes(entry.size)).small().color(Color32::GRAY));
                            }
                        });
                    }
                });
            if let Some(path) = navigate { tab.navigate(path); dirty = true; }
            ui.separator();
            let selected: Vec<PathBuf> = tab.entries.iter().filter(|e| tab.selected.contains(&e.path)).map(|e| e.path.clone()).collect();
            let count = selected.len();
            let has_dirs = selected.iter().any(|p| p.is_dir());
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(count > 0 && destination.is_some(), egui::Button::new(if settings.auto_music { "Queue upload (Music auto) →" } else { "Queue upload →" }).fill(Color32::from_rgb(31, 92, 75))).clicked() {
                    if let Some(to) = destination.clone() {
                        jobs.extend(plan_upload(selected.clone(), to, settings.auto_music, settings.recursive));
                    }
                }
                ui.menu_button("More actions…", |ui| {
                    if ui.add_enabled(count > 0 && destination.is_some(), egui::Button::new("Queue originals only")).clicked() {
                        if let Some(to) = destination.clone() { jobs.extend(plan_upload(selected.clone(), to, false, settings.recursive)); }
                        ui.close_menu();
                    }
                    if ui.add_enabled(count == 1 && has_dirs && forum.is_some(), egui::Button::new("Queue folder → topics (originals)")).clicked() {
                        if let Some(to) = forum.clone() {
                            let root = selected[0].clone();
                            let confirm = rfd::MessageDialog::new().set_title("Create topics and send files?")
                                .set_description(format!("Create or reuse one topic per subfolder of {} in {}. This sends original files, without musical enrichment.", root.display(), to.label))
                                .set_buttons(rfd::MessageButtons::YesNo).show() == rfd::MessageDialogResult::Yes;
                            if confirm { jobs.push(Action::FolderTopics { root, to, recursive: settings.recursive }); }
                        }
                        ui.close_menu();
                    }
                    if ui.add_enabled(count > 0 && !has_dirs, egui::Button::new("Inspect with FFprobe")).clicked() {
                        jobs.extend(selected.iter().cloned().map(|file| Action::Probe { file }));
                        ui.close_menu();
                    }
                    if ui.add_enabled(count > 0 && !has_dirs && selected.iter().all(|p| is_music(p)), egui::Button::new("Enrich copies locally")).clicked() {
                        if let Some(folder) = rfd::FileDialog::new().set_directory(&tab.folder).set_title("Choose enriched music output folder").pick_folder() {
                            jobs.extend(music_sources(selected.clone()).into_iter().map(|file| Action::Enrich { file, folder: folder.clone() }));
                        }
                        ui.close_menu();
                    }
                    if ui.add_enabled(count > 0 && selected.iter().all(|p| is_flac(p)), egui::Button::new(format!("MP3 only · {} kbps", settings.bitrate))).clicked() {
                        if let Some(folder) = rfd::FileDialog::new().set_directory(&tab.folder).set_title("Choose MP3 output folder").pick_folder() {
                            jobs.extend(selected.iter().cloned().map(|file| Action::Convert { file, folder: folder.clone() }));
                        }
                        ui.close_menu();
                    }
                });
            });
            ui.label(RichText::new(format!("{} entries · {}", tab.entries.len(),
                destination.as_ref().map(|d| d.label.as_str()).unwrap_or("Choose a Telegram channel or topic"))).small().color(Color32::GRAY));
        }
        if dirty { self.persist(); }
        self.enqueue(jobs);
    }

    fn remote_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.heading("Telegram");
        let mut dirty = false;
        ui.horizontal_wrapped(|ui| {
            for (i, tab) in self.remote_tabs.iter().enumerate() {
                let title = tab.destination.as_ref().map(|d| d.label.clone()).unwrap_or_else(|| format!("Chats {}", i + 1));
                let short: String = title.chars().take(24).collect();
                if ui.selectable_label(self.remote_active == i, short).on_hover_text(title).clicked() { self.remote_active = i; }
            }
            if ui.button("+").on_hover_text("New Telegram tab").clicked() {
                self.remote_tabs.push(RemoteTab::new(self.next_tab, RemoteLocation::default()));
                self.next_tab += 1;
                self.remote_active = self.remote_tabs.len() - 1;
                dirty = true;
            }
            if ui.add_enabled(self.remote_tabs.len() > 1, egui::Button::new("Close tab")).clicked() {
                self.remote_tabs.remove(self.remote_active);
                self.remote_active = self.remote_active.min(self.remote_tabs.len() - 1);
                dirty = true;
            }
        });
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
        let local_folder = self.local_tabs[self.local_active].folder.clone();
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
        let tree_height = (ui.available_height() * 0.44).clamp(96.0, 300.0);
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
                            let (click, toggle) = telegram_tree_row(ui, depth, expandable, expanded || !tree_filter.is_empty(), selected, &name, &id, icon);
                            if toggle && expandable {
                                if !tab.expanded.remove(&chat.id) { tab.expanded.insert(chat.id); }
                                dirty = true;
                            }
                            if click {
                                if let Some(t) = topic {
                                    choice = Some(Destination { chat: chat.id, topic: Some(t.id), label: format!("{} / {}", chat.name(), t.title) });
                                } else if expandable {
                                    // The root is a tree folder, never an ambiguous upload target.
                                    group = Some(chat.id);
                                } else {
                                    choice = Some(Destination { chat: chat.id, topic: None, label: chat.name() });
                                }
                            }
                        });
                    }
                });
        });
        if let Some(chat) = group {
            tab.chat = Some(chat); tab.destination = None; tab.export = None; tab.selected.clear();
            tab.expanded.insert(chat); tab.auto_pending = false; dirty = true;
        }
        if let Some(destination) = choice { tab.choose(destination); dirty = true; }

        if let Some(target) = tab.destination.clone() {
            ui.label(RichText::new(format!("{}  ·  {}{}", target.label, target.chat, target.topic.map(|id| format!("/#{id}")).unwrap_or_default())).color(ACCENT).strong());
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(!is_busy, egui::Button::new(format!("Refresh files (last {})", settings.recent_limit))).clicked() {
                    work = Some(Work::Browse { settings: settings.clone(), target: target.clone(), tab: tab.id });
                    tab.auto_pending = false;
                }
                if let Some(export) = &tab.export {
                    if ui.button("Select visible").clicked() {
                        let filter = tab.filter.to_lowercase();
                        tab.selected.extend(export.messages.iter().filter(|m| m.file.to_lowercase().contains(&filter)).map(|m| m.id));
                    }
                }
                if ui.button("Clear").clicked() { tab.selected.clear(); }
                ui.label(format!("{} selected", tab.selected.len()));
            });
            ui.add(egui::TextEdit::singleline(&mut tab.filter).hint_text("Filter media files").desired_width(f32::INFINITY));
            if work.is_none() && tab.auto_pending && settings.auto_browse && !is_busy {
                work = Some(Work::Browse { settings: settings.clone(), target: target.clone(), tab: tab.id });
                tab.auto_pending = false;
            }
            let height = (ui.available_height() - 61.0).max(60.0);
            if let Some(export) = &tab.export {
                let filter = tab.filter.to_lowercase();
                let files: Vec<_> = export.messages.iter().filter(|m| m.file.to_lowercase().contains(&filter)).collect();
                egui::ScrollArea::vertical().id_salt(("remote-files", tab.id)).max_height(height).auto_shrink([false, false])
                    .show_rows(ui, 26.0, files.len(), |ui, range| {
                        for i in range {
                            let file = files[i];
                            ui.horizontal(|ui| {
                                let mut checked = tab.selected.contains(&file.id);
                                if ui.checkbox(&mut checked, "").changed() {
                                    if checked { tab.selected.insert(file.id); } else { tab.selected.remove(&file.id); }
                                }
                                let width = (ui.available_width() - 75.0).max(30.0);
                                ui.add_sized([width, 22.0], egui::Label::new(&file.file).truncate()).on_hover_text(&file.file);
                                ui.label(RichText::new(format!("#{}", file.id)).small().color(Color32::GRAY));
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
                if ui.add_enabled(!tab.selected.is_empty() && tab.export.is_some(), egui::Button::new("← Queue download")).clicked() {
                    if let Some(export) = &tab.export {
                        let selected = Export { id: export.id,
                            messages: export.messages.iter().filter(|m| tab.selected.contains(&m.id)).cloned().collect() };
                        actions.push(Action::Download { export: selected, folder: local_folder, from: target.label.clone() });
                    }
                }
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
        self.enqueue(actions);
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
                if self.stopping_transfer { ui.spinner(); }
                if ui.button("Clear completed").clicked() {
                    let done = self.state.jobs.iter().filter(|j| j.status == Status::Done).map(|j| j.id).collect::<Vec<_>>();
                    self.state.jobs.retain(|j| j.status != Status::Done);
                    if self.persist() { for id in done { let _ = upload::cleanup(id); } }
                }
            });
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
                            Action::FolderUpload { roots, to, recursive, music } => {
                                ui.label(RichText::new(format!("Chat {} / {:?} · {} · {}", to.chat, to.topic,
                                    if *recursive { "Recursive" } else { "Top level" }, if *music { "Music auto" } else { "Originals" })).small().color(Color32::GRAY));
                                ui.push_id(job.id, |ui| { ui.collapsing("Selected paths", |ui| { for p in roots { ui.label(p.display().to_string()); } }); });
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
                        if self.persist() { if let Err(e) = upload::cleanup(id) { self.append_log(&format!("Checkpoint cleanup: {e}\n")); } }
                    }
                }
                if let Some(id) = retry {
                    if let Some(job) = self.state.jobs.iter().find(|j| j.id == id) {
                        let help = if job.action.is_checkpointed_upload() {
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
                    if ui.small_button("Copy").clicked() { ui.ctx().copy_text(self.log.clone()); }
                    if ui.small_button("Clear").clicked() { self.log.clear(); }
                });
                egui::ScrollArea::vertical().id_salt("activity").stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
                    ui.label(RichText::new(&self.log).monospace().size(11.0));
                });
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
            self.state.settings = self.draft.clone();
            if reset {
                self.chats.clear();
                for tab in &mut self.remote_tabs { tab.reset(); }
            }
            self.persist();
            open = false;
        }
        self.settings_open = open;
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_events(ctx);
        if ctx.input(|i| i.viewport().close_requested()) {
            self.running = false;
            if self.busy() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.notice = "Wait for the current operation to complete before exiting. Queue paused.".into();
            } else {
                return;
            }
        }
        self.toolbar(ctx);
        self.queue_panel(ctx);
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.columns(2, |columns| {
                columns[0].push_id("left", |ui| self.local_panel(ui));
                columns[1].push_id("right", |ui| self.remote_panel(ui, ctx));
            });
        });
        if self.settings_open { self.settings_window(ctx); }
        self.tick_queue(ctx);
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
