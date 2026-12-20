#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod model;
mod worker;

use eframe::egui::{self, Color32, RichText};
use model::*;
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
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
}
impl LocalTab {
    fn new(folder: PathBuf) -> Self {
        let mut tab = Self { address: folder.to_string_lossy().into_owned(), folder,
            filter: String::new(), entries: vec![], selected: BTreeSet::new(), error: None };
        tab.refresh();
        tab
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
        self.address = self.folder.to_string_lossy().into_owned();
        self.filter.clear();
        self.selected.clear();
        self.refresh();
    }
    fn refresh(&mut self) {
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

struct RemoteTab {
    id: u64,
    chat: Option<i64>,
    destination: Option<Destination>,
    export: Option<Export>,
    selected: BTreeSet<i64>,
    filter: String,
}
impl RemoteTab {
    fn new(id: u64) -> Self {
        Self { id, chat: None, destination: None, export: None,
            selected: BTreeSet::new(), filter: String::new() }
    }
    fn reset(&mut self) {
        self.chat = None;
        self.destination = None;
        self.export = None;
        self.selected.clear();
        self.filter.clear();
    }
    fn choose(&mut self, destination: Destination) {
        self.chat = Some(destination.chat);
        self.destination = Some(destination);
        self.export = None;
        self.selected.clear();
        self.filter.clear();
    }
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
        let local_tabs = state.local_paths.iter().cloned().map(LocalTab::new).collect();
        let draft = state.settings.clone();
        let (tx, rx) = mpsc::channel();
        Self { store, state, local_tabs, local_active: 0, remote_tabs: vec![RemoteTab::new(1)],
            remote_active: 0, next_tab: 2, chats: vec![], tx, rx, active: None, active_job: None,
            running: false, log: String::new(), notice: "Choose Settings to configure executables; then connect to Telegram.".into(),
            settings_open: false, draft }
    }

    fn persist(&mut self) -> bool {
        self.state.local_paths = self.local_tabs.iter().map(|t| t.folder.clone()).collect();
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

    fn start_work(&mut self, ctx: &egui::Context, work: Work, label: String, id: Option<u64>) {
        if self.active.is_some() { return; }
        self.active = Some(label.clone());
        self.active_job = id;
        self.append_log(&format!("\n--- {label} ---\n"));
        worker::start(work, self.tx.clone(), ctx.clone());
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
        for _ in 0..256 {
            let event = match self.rx.try_recv() { Ok(e) => e, Err(_) => break };
            match event {
                Event::Log(line) => self.append_log(&line),
                Event::Done(result) => {
                    let job_id = self.active_job.take();
                    self.active = None;
                    match result {
                        Ok(Outcome::Chats(chats)) => {
                            self.chats = chats;
                            // Old tab locations were tied to the previous list of destinations.
                            for tab in &mut self.remote_tabs { tab.reset(); }
                            self.notice = format!("{} channels and groups available.", self.chats.len());
                        }
                        Ok(Outcome::Files { tab, target, export }) => {
                            let n = export.messages.len();
                            if let Some(t) = self.remote_tabs.iter_mut().find(|t| t.id == tab) {
                                if t.destination.as_ref() == Some(&target) {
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
                            self.persist();
                            for tab in &mut self.local_tabs { tab.refresh(); }
                        }
                        Err(error) => {
                            self.running = false;
                            if let Some(id) = job_id {
                                if let Some(job) = self.state.jobs.iter_mut().find(|j| j.id == id) {
                                    job.status = if matches!(&job.action, Action::Upload { .. } | Action::Forward { .. } | Action::Download { .. }) { Status::Review } else { Status::Failed };
                                    job.detail = error.clone();
                                }
                                self.persist();
                            }
                            self.notice = format!("Operation failed: {}", error.lines().next().unwrap_or(&error));
                            self.append_log(&format!("\nERROR: {error}\n"));
                        }
                    }
                }
            }
        }
        if self.active.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
    }

    fn tick_queue(&mut self, ctx: &egui::Context) {
        if !self.running || self.active.is_some() { return; }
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
                if ui.add_enabled(self.active.is_none(), egui::Button::new("Connect / refresh chats")).clicked() {
                    let s = self.state.settings.clone();
                    self.start_work(ctx, Work::Chats(s), "Reading Telegram dialogs".into(), None);
                }
                if ui.add_enabled(self.active.is_none(), egui::Button::new("Settings")).clicked() {
                    self.draft = self.state.settings.clone();
                    self.settings_open = true;
                }
                if ui.add_enabled(self.active.is_none(), egui::Button::new("Check tools")).clicked() {
                    self.start_work(ctx, Work::Tools(self.state.settings.clone()), "Checking tools".into(), None);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(format!("Session: {}", self.state.settings.namespace));
                    if self.active.is_some() { ui.spinner(); }
                });
            });
        });
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(if self.active.is_some() { "BUSY" } else { "READY" }).small().color(ACCENT).strong());
                ui.separator();
                ui.add(egui::Label::new(self.active.as_deref().unwrap_or(&self.notice)).truncate());
            });
        });
    }

    fn local_panel(&mut self, ui: &mut egui::Ui) {
        ui.heading("Local files");
        ui.horizontal_wrapped(|ui| {
            for (i, tab) in self.local_tabs.iter().enumerate() {
                let name = filename(&tab.folder);
                if ui.selectable_label(self.local_active == i, name).on_hover_text(tab.folder.display().to_string()).clicked() {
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
        let destination = self.remote_tabs[self.remote_active].destination.clone();
        let mut dirty = false;
        let mut jobs = vec![];
        {
            let tab = &mut self.local_tabs[self.local_active];
            ui.horizontal(|ui| {
                if ui.button("Up").clicked() {
                    if let Some(parent) = tab.folder.parent().map(std::path::Path::to_path_buf) {
                        tab.navigate(parent);
                        dirty = true;
                    }
                }
                if ui.button("Open folder…").clicked() {
                    if let Some(folder) = rfd::FileDialog::new().set_directory(&tab.folder).pick_folder() {
                        tab.navigate(folder);
                        dirty = true;
                    }
                }
                if ui.button("Refresh").clicked() { tab.refresh(); }
            });
            ui.horizontal(|ui| {
                let response = ui.add_sized([ (ui.available_width() - 52.0).max(100.0), 26.0],
                    egui::TextEdit::singleline(&mut tab.address));
                if ui.button("Go").clicked() || (response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) {
                    tab.navigate(PathBuf::from(tab.address.trim()));
                    dirty = true;
                }
            });
            ui.add(egui::TextEdit::singleline(&mut tab.filter).hint_text("Filter filenames").desired_width(f32::INFINITY));
            if let Some(error) = &tab.error { ui.colored_label(Color32::LIGHT_RED, error); }
            ui.horizontal(|ui| {
                if ui.button("Select visible").clicked() {
                    let filter = tab.filter.to_lowercase();
                    tab.selected.extend(tab.entries.iter().filter(|e| !e.dir && e.name.to_lowercase().contains(&filter)).map(|e| e.path.clone()));
                }
                if ui.button("Clear").clicked() { tab.selected.clear(); }
                ui.label(format!("{} selected", tab.selected.len()));
            });
            ui.separator();
            let height = (ui.available_height() - 94.0).max(85.0);
            let mut navigate = None;
            let filter = tab.filter.to_lowercase();
            let visible: Vec<_> = tab.entries.iter().filter(|e| e.name.to_lowercase().contains(&filter)).collect();
            egui::ScrollArea::vertical().id_salt(("local-files", self.local_active)).max_height(height).auto_shrink([false, false])
                .show_rows(ui, 26.0, visible.len(), |ui, row_range| {
                    for i in row_range {
                        let entry = visible[i];
                        ui.horizontal(|ui| {
                            if entry.dir {
                                ui.label(RichText::new("DIR").small().color(ACCENT));
                                let clicked = ui.selectable_label(false, &entry.name).on_hover_text("Open directory");
                                if clicked.clicked() { navigate = Some(entry.path.clone()); }
                            } else {
                                let mut selected = tab.selected.contains(&entry.path);
                                if ui.checkbox(&mut selected, "").changed() {
                                    if selected { tab.selected.insert(entry.path.clone()); } else { tab.selected.remove(&entry.path); }
                                }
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
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(count > 0 && destination.is_some(), egui::Button::new("Queue upload →").fill(Color32::from_rgb(31, 92, 75))).clicked() {
                    if let Some(to) = destination.clone() {
                        jobs.push(Action::Upload { files: selected.clone(), to });
                    }
                }
                if ui.add_enabled(count > 0, egui::Button::new("Inspect")).clicked() {
                    jobs.extend(selected.iter().cloned().map(|file| Action::Probe { file }));
                }
                let flacs: Vec<_> = selected.iter().filter(|f| f.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("flac"))).cloned().collect();
                if ui.add_enabled(!flacs.is_empty() && flacs.len() == count, egui::Button::new(format!("FLAME · {} kbps", self.state.settings.bitrate))).clicked() {
                    if let Some(folder) = rfd::FileDialog::new().set_directory(&tab.folder).set_title("Choose output folder for MP3 versions").pick_folder() {
                        jobs.extend(flacs.into_iter().map(|file| Action::Convert { file, folder: folder.clone() }));
                    }
                }
            });
            ui.label(RichText::new(format!("{} entries · {}", tab.entries.len(),
                destination.as_ref().map(|d| d.label.as_str()).unwrap_or("Select a Telegram destination"))).small().color(Color32::GRAY));
        }
        if dirty { self.persist(); }
        self.enqueue(jobs);
    }

    fn remote_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.heading("Telegram");
        ui.horizontal_wrapped(|ui| {
            for (i, tab) in self.remote_tabs.iter().enumerate() {
                let title = tab.destination.as_ref().map(|d| d.label.clone()).unwrap_or_else(|| format!("Chats {}", i + 1));
                let short: String = title.chars().take(24).collect();
                if ui.selectable_label(self.remote_active == i, short).on_hover_text(title).clicked() { self.remote_active = i; }
            }
            if ui.button("+").on_hover_text("New Telegram tab").clicked() {
                self.remote_tabs.push(RemoteTab::new(self.next_tab));
                self.next_tab += 1;
                self.remote_active = self.remote_tabs.len() - 1;
            }
            if ui.add_enabled(self.remote_tabs.len() > 1, egui::Button::new("Close tab")).clicked() {
                self.remote_tabs.remove(self.remote_active);
                self.remote_active = self.remote_active.min(self.remote_tabs.len() - 1);
            }
        });

        let other_destinations = self.remote_tabs.iter().enumerate()
            .filter(|(i, _)| *i != self.remote_active)
            .filter_map(|(_, t)| t.destination.clone().filter(|d| d.topic.is_some())).collect::<Vec<_>>();
        let mut work = None;
        let mut actions = vec![];
        let is_busy = self.active.is_some() || self.running;
        let tab = &mut self.remote_tabs[self.remote_active];
        let current_chat = tab.chat.and_then(|id| self.chats.iter().find(|c| c.id == id));
        let local_folder = self.local_tabs[self.local_active].folder.clone();

        if self.chats.is_empty() {
            ui.add_space(20.0);
            ui.label("Use Connect / refresh chats to load your channels and groups.");
            return;
        }
        ui.horizontal_wrapped(|ui| {
            if ui.button("All chats").clicked() { tab.reset(); }
            if let Some(chat) = current_chat {
                if !chat.topics.is_empty() && ui.button("Topics").clicked() {
                    tab.destination = None;
                    tab.export = None;
                    tab.selected.clear();
                    tab.filter.clear();
                }
            }
            if let Some(d) = &tab.destination {
                ui.label(RichText::new(&d.label).strong().color(ACCENT));
            } else if let Some(chat) = current_chat { ui.label(chat.name()); }
        });
        if let Some(d) = &tab.destination {
            ui.label(RichText::new(format!("Chat {}{}", d.chat, d.topic.map(|id| format!(" · Topic {id}")).unwrap_or_default())).small().color(Color32::GRAY));
        }
        ui.add(egui::TextEdit::singleline(&mut tab.filter).hint_text("Filter this view").desired_width(f32::INFINITY));
        let filter = tab.filter.to_lowercase();
        ui.separator();
        let height = (ui.available_height() - 105.0).max(85.0);

        if tab.chat.is_none() {
            let chats: Vec<_> = self.chats.iter().filter(|c| c.name().to_lowercase().contains(&filter) || c.id.to_string().contains(&filter)).collect();
            egui::ScrollArea::vertical().id_salt(("chats", tab.id)).max_height(height).auto_shrink([false, false])
                .show_rows(ui, 27.0, chats.len(), |ui, range| {
                    for i in range {
                        let chat = chats[i];
                        ui.horizontal(|ui| {
                            if ui.selectable_label(false, chat.name()).clicked() {
                                tab.chat = Some(chat.id);
                                tab.filter.clear();
                                if chat.topics.is_empty() {
                                    tab.choose(Destination { chat: chat.id, topic: None, label: chat.name() });
                                } else {
                                    tab.destination = None;
                                    tab.export = None;
                                    tab.selected.clear();
                                }
                            }
                            ui.label(RichText::new(if chat.topics.is_empty() { chat.kind.clone() } else { format!("{} topics", chat.topics.len()) }).small().color(Color32::GRAY));
                        });
                    }
                });
        } else if tab.destination.is_none() {
            if let Some(chat) = current_chat {
                let topics = chat.topics.iter().filter(|t| t.title.to_lowercase().contains(&filter)).collect::<Vec<_>>();
                egui::ScrollArea::vertical().id_salt(("topics", tab.id)).max_height(height).auto_shrink([false, false])
                    .show_rows(ui, 27.0, topics.len(), |ui, range| {
                        for i in range {
                            let topic = topics[i];
                            ui.horizontal(|ui| {
                                if ui.selectable_label(false, &topic.title).clicked() {
                                    tab.choose(Destination { chat: chat.id, topic: Some(topic.id), label: format!("{} / {}", chat.name(), topic.title) });
                                }
                                ui.label(RichText::new(format!("#{}", topic.id)).small().color(Color32::GRAY));
                            });
                        }
                    });
            }
        } else {
            let target = tab.destination.clone().expect("checked above");
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(!is_busy, egui::Button::new(format!("Load last {}", self.state.settings.recent_limit))).clicked() {
                    work = Some(Work::Browse { settings: self.state.settings.clone(), target: target.clone(), tab: tab.id });
                }
                if let Some(export) = &tab.export {
                    if ui.button("Select visible").clicked() {
                        tab.selected.extend(export.messages.iter().filter(|m| m.file.to_lowercase().contains(&filter)).map(|m| m.id));
                    }
                }
                if ui.button("Clear").clicked() { tab.selected.clear(); }
                ui.label(format!("{} selected", tab.selected.len()));
            });
            if let Some(export) = &tab.export {
                let files: Vec<_> = export.messages.iter().filter(|m| m.file.to_lowercase().contains(&filter)).collect();
                egui::ScrollArea::vertical().id_salt(("remote-files", tab.id)).max_height((height - 32.0).max(65.0)).auto_shrink([false, false])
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
                ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), (height - 32.0).max(65.0)),
                    egui::Layout::top_down(egui::Align::Min), |ui| {
                        ui.label("Destination selected. Load messages only when you want to browse or download.");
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
                                .set_description(format!("Copy all media from {} to {} using ForumClone? This is not limited to the currently loaded messages.", target.label, to.label))
                                .set_buttons(rfd::MessageButtons::YesNo).show() == rfd::MessageDialogResult::Yes;
                            if yes { actions.push(Action::Forward { from: target.clone(), to: to.clone() }); }
                            ui.close_menu();
                        }
                    }
                });
            });
        }
        if let Some(work) = work { self.start_work(ctx, work, "Reading selected Telegram location".into(), None); }
        self.enqueue(actions);
    }

    fn queue_panel(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("queue").resizable(true).default_height(245.0).min_height(155.0).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Transfer & enrichment queue");
                let pending = self.state.jobs.iter().filter(|j| j.status == Status::Pending).count();
                ui.label(format!("{pending} pending"));
                if ui.add_enabled(!self.running && pending > 0 && self.active.is_none(), egui::Button::new("Start queue").fill(Color32::from_rgb(31, 92, 75))).clicked() {
                    self.running = self.persist();
                    if self.running { self.notice = "Queue started".into(); }
                }
                if ui.add_enabled(self.running, egui::Button::new("Pause after current")).clicked() {
                    self.running = false;
                    self.notice = "Queue paused after active operation".into();
                }
                if ui.button("Clear completed").clicked() {
                    self.state.jobs.retain(|j| j.status != Status::Done);
                    self.persist();
                }
            });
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
                                Status::Failed | Status::Review => Color32::LIGHT_RED, _ => Color32::GRAY,
                            };
                            ui.label(RichText::new(job.status.name()).color(color).small().strong());
                            ui.label(RichText::new(format!("#{} {}", job.id, job.action.label())).size(13.0)).on_hover_text(format!("Session: {}\n{}", job.settings.namespace, job.detail));
                            if job.status != Status::Running {
                                if ui.small_button("Remove").clicked() { remove = Some(job.id); }
                            }
                            if job.status == Status::Failed || job.status == Status::Review {
                                if ui.small_button("Retry…").clicked() { retry = Some(job.id); }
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
                    self.state.jobs.retain(|j| j.id != id || j.status == Status::Running);
                    self.persist();
                }
                if let Some(id) = retry {
                    let yes = rfd::MessageDialog::new().set_title("Retry operation?")
                        .set_description("For interrupted transfers, check the destination first. Retrying an upload may duplicate files or binary parts already sent. Use Remove and queue only the missing files when necessary.")
                        .set_buttons(rfd::MessageButtons::YesNo).show() == rfd::MessageDialogResult::Yes;
                    if yes {
                        if let Some(job) = self.state.jobs.iter_mut().find(|j| j.id == id) { job.status = Status::Pending; job.detail.clear(); }
                        self.running = false;
                        self.persist();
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
            .default_width(550.0).show(ctx, |ui| {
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
                    ui.label("TDL namespace"); ui.text_edit_singleline(&mut draft.namespace); ui.end_row();
                });
                ui.separator();
                ui.label("Transfer settings");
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
                ui.horizontal(|ui| {
                    ui.label("FLAME CBR");
                    egui::ComboBox::from_id_salt("bitrate").selected_text(format!("{} kbps", draft.bitrate)).show_ui(ui, |ui| {
                        for n in [64, 80, 96, 112, 128, 160, 192, 224, 256, 320] {
                            ui.selectable_value(&mut draft.bitrate, n, format!("{n} kbps"));
                        }
                    });
                });
                ui.label(RichText::new("Changes apply to new jobs only. Existing jobs retain their session, destination and options. Switching TDL sessions resets the Telegram browser.").small());
                if ui.add_enabled(self.active.is_none(), egui::Button::new("Save settings")).clicked() { apply = true; }
            });
        if apply {
            self.draft.normalize();
            let reset = self.state.settings.namespace != self.draft.namespace || self.state.settings.tdl != self.draft.tdl;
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
            if self.active.is_some() {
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
        viewport: egui::ViewportBuilder::default().with_inner_size([1250.0, 800.0]).with_min_inner_size([940.0, 570.0]),
        ..Default::default()
    };
    eframe::run_native(&format!("Enricher {VERSION}"), options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, store, state)))))
}
