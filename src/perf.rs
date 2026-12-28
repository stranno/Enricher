//! Low-overhead GUI scheduling and opt-in diagnostics. Workers keep sending
//! every event (including durable acknowledgements); only redraws are batched.
use eframe::egui;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const ACTIVE_REFRESH: Duration = Duration::from_millis(200);
const MINIMIZED_REFRESH: Duration = Duration::from_secs(1);
const SAMPLE_INTERVAL: Duration = Duration::from_secs(2);
const MAX_SAMPLES: usize = 120;
const MAX_TIMINGS: usize = 4096;

static BACKGROUND_NOTICES: AtomicU64 = AtomicU64::new(0);
static COMPLETION_WAKES: AtomicU64 = AtomicU64::new(0);
static TIMER_REQUESTS: AtomicU64 = AtomicU64::new(0);

// The GUI drains the existing event queues on its active timer, or on input.
// Don't wake the renderer for each progress/log line. Completion still wakes
// immediately, including while minimized, to keep queue advancement reliable.
pub fn background_notification(_ctx: &egui::Context) {
    BACKGROUND_NOTICES.fetch_add(1, Ordering::Relaxed);
}

pub fn completion_notification(ctx: &egui::Context) {
    COMPLETION_WAKES.fetch_add(1, Ordering::Relaxed);
    ctx.request_repaint();
}

pub fn refresh_delay(busy: bool, backlog: bool, minimized: bool, recording: bool) -> Option<Duration> {
    if busy || backlog {
        Some(if minimized { MINIMIZED_REFRESH } else { ACTIVE_REFRESH })
    } else if recording {
        Some(MINIMIZED_REFRESH)
    } else {
        None
    }
}

pub fn schedule(ctx: &egui::Context, busy: bool, backlog: bool, minimized: bool, recording: bool) {
    if let Some(delay) = refresh_delay(busy, backlog, minimized, recording) {
        TIMER_REQUESTS.fetch_add(1, Ordering::Relaxed);
        ctx.request_repaint_after(delay);
    }
}

#[derive(Clone, Copy, Default)]
struct Counters {
    background: u64,
    completion: u64,
    timer: u64,
}
impl Counters {
    fn now() -> Self {
        Self {
            background: BACKGROUND_NOTICES.load(Ordering::Relaxed),
            completion: COMPLETION_WAKES.load(Ordering::Relaxed),
            timer: TIMER_REQUESTS.load(Ordering::Relaxed),
        }
    }
}

#[derive(Default)]
struct ProcessSample {
    cpu_ticks: Option<u64>,
    working_set: Option<u64>,
    private_bytes: Option<u64>,
}

#[cfg(windows)]
fn process_sample() -> ProcessSample {
    use std::ffi::c_void;
    #[repr(C)]
    #[derive(Default)]
    struct FileTime { low: u32, high: u32 }
    impl FileTime {
        fn ticks(&self) -> u64 { (u64::from(self.high) << 32) | u64::from(self.low) }
    }
    #[repr(C)]
    #[derive(Default)]
    struct MemoryCountersEx {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn GetProcessTimes(process: *mut c_void, creation: *mut FileTime,
            exit: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
        fn K32GetProcessMemoryInfo(process: *mut c_void, counters: *mut MemoryCountersEx, size: u32) -> i32;
    }
    // Read-only, current process only. The pseudo-handle must not be closed.
    unsafe {
        let handle = GetCurrentProcess();
        let (mut creation, mut exit, mut kernel, mut user) = (FileTime::default(), FileTime::default(), FileTime::default(), FileTime::default());
        let cpu_ticks = (GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) != 0)
            .then(|| kernel.ticks().saturating_add(user.ticks()));
        let mut memory = MemoryCountersEx::default();
        memory.cb = std::mem::size_of::<MemoryCountersEx>() as u32;
        let size = memory.cb;
        let valid = K32GetProcessMemoryInfo(handle, &mut memory, size) != 0;
        ProcessSample { cpu_ticks, working_set: valid.then_some(memory.working_set_size as u64),
            private_bytes: valid.then_some(memory.private_usage as u64) }
    }
}
#[cfg(not(windows))]
fn process_sample() -> ProcessSample { ProcessSample::default() }

fn memory_text(value: Option<u64>) -> String {
    value.map_or_else(|| "n/a".into(), |n| format!("{:.1} MiB", n as f64 / 1048576.0))
}

fn timing_stats(values: &mut Vec<f32>) -> String {
    if values.is_empty() { return "n/a".into(); }
    values.sort_unstable_by(f32::total_cmp);
    let at = |percent: usize| values[(values.len() * percent).div_ceil(100).saturating_sub(1)];
    format!("{:.2}/{:.2}/{:.2} ms (n={})", at(50), at(95), at(99), values.len())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewState {
    pub width: u32,
    pub height: u32,
    pub busy: bool,
    pub queue: bool,
    pub focused: Option<bool>,
    pub minimized: bool,
}
impl ViewState {
    pub fn from_context(ctx: &egui::Context, busy: bool, queue: bool) -> Self {
        let (size, focused, minimized) = ctx.input(|i| {
            let v = i.viewport();
            (v.inner_rect.map(|r| r.size()).unwrap_or_else(|| i.screen_rect().size()),
                v.focused, v.minimized.unwrap_or(false))
        });
        let scale = ctx.pixels_per_point();
        Self { width: (size.x * scale).round() as u32, height: (size.y * scale).round() as u32,
            busy, queue, focused, minimized }
    }
}

pub struct Monitor {
    pub recording: bool,
    pub open: bool,
    started: Instant,
    sample_at: Instant,
    baseline: Counters,
    process: ProcessSample,
    frames: u64,
    events: u64,
    log_updates: u64,
    log_bytes: u64,
    durations: Vec<f32>,
    frame_cpu: Vec<f32>,
    history: VecDeque<String>,
    last_view: Option<ViewState>,
    mixed_view: bool,
    logical_cpus: usize,
}
impl Default for Monitor {
    fn default() -> Self {
        let now = Instant::now();
        Self { recording: false, open: false, started: now, sample_at: now,
            baseline: Counters::default(), process: ProcessSample::default(),
            frames: 0, events: 0, log_updates: 0, log_bytes: 0,
            durations: Vec::new(), frame_cpu: Vec::new(), history: VecDeque::new(),
            last_view: None, mixed_view: false, logical_cpus: 1 }
    }
}
impl Monitor {
    pub fn start(&mut self) {
        let now = Instant::now();
        self.recording = true;
        self.started = now;
        self.sample_at = now;
        self.baseline = Counters::now();
        self.process = process_sample();
        self.logical_cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        self.history.clear();
        self.clear_interval();
        self.last_view = None;
    }

    fn clear_interval(&mut self) {
        self.frames = 0;
        self.events = 0;
        self.log_updates = 0;
        self.log_bytes = 0;
        self.durations.clear();
        self.frame_cpu.clear();
        self.mixed_view = false;
    }

    pub fn event(&mut self) {
        if self.recording { self.events += 1; }
    }
    pub fn log_append(&mut self, len: usize) {
        if self.recording {
            self.log_updates += 1;
            self.log_bytes += len as u64;
        }
    }

    // One callback is not necessarily one GPU presentation. Report update
    // callbacks and eframe's previous-frame CPU time, not invented GPU FPS.
    pub fn frame(&mut self, view: ViewState, update_time: Duration, previous_cpu: Option<f32>, retained_log: usize) {
        if !self.recording { return; }
        self.frames += 1;
        if self.durations.len() < MAX_TIMINGS {
            self.durations.push(update_time.as_secs_f32() * 1000.0);
        }
        if let Some(cpu) = previous_cpu.filter(|n| n.is_finite() && *n >= 0.0) {
            if self.frame_cpu.len() < MAX_TIMINGS { self.frame_cpu.push(cpu * 1000.0); }
        }
        if self.last_view.is_some_and(|last| last != view) { self.mixed_view = true; }
        self.last_view = Some(view);

        let now = Instant::now();
        let interval = now.duration_since(self.sample_at);
        if interval < SAMPLE_INTERVAL { return; }
        let seconds = interval.as_secs_f64();
        let counters = Counters::now();
        let current = process_sample();
        let cpu = match (current.cpu_ticks, self.process.cpu_ticks) {
            (Some(end), Some(start)) => {
                let one_core = end.saturating_sub(start) as f64 / 10_000_000.0 / seconds * 100.0;
                format!("{one_core:.1}% one core / {:.1}% normalized ({} logical CPUs)",
                    one_core / self.logical_cpus as f64, self.logical_cpus)
            }
            _ => "n/a".into(),
        };
        let report = format!(
            "t={:.1}s ({seconds:.2}s window) | {}x{} px | busy={} queue={} focused={:?} minimized={} mixed={}\n             UI updates/s {:.1} | update P50/P95/P99 {} | eframe CPU P50/P95/P99 {}\n             events/s {:.1} | log appends/s {:.1} | log incoming {:.1} KiB/s | retained {:.1} KiB\n             worker notices/s {:.1} | completion wakes/s {:.1} | timer requests/s {:.1}\n             process CPU {cpu} | working set {} | private commit {}",
            now.duration_since(self.started).as_secs_f64(), view.width, view.height,
            view.busy, view.queue, view.focused, view.minimized, self.mixed_view,
            self.frames as f64 / seconds, timing_stats(&mut self.durations), timing_stats(&mut self.frame_cpu),
            self.events as f64 / seconds, self.log_updates as f64 / seconds,
            self.log_bytes as f64 / seconds / 1024.0, retained_log as f64 / 1024.0,
            counters.background.saturating_sub(self.baseline.background) as f64 / seconds,
            counters.completion.saturating_sub(self.baseline.completion) as f64 / seconds,
            counters.timer.saturating_sub(self.baseline.timer) as f64 / seconds,
            memory_text(current.working_set), memory_text(current.private_bytes));
        if self.history.len() >= MAX_SAMPLES { self.history.pop_front(); }
        self.history.push_back(report);
        self.sample_at = now;
        self.baseline = counters;
        self.process = current;
        self.clear_interval();
    }

    fn report(&self) -> String {
        let mut text = format!("ENRICHER {} | UI performance DBG\nUI callbacks, not GPU-present FPS. CPU/RAM: Enricher process only.\n\n", env!("CARGO_PKG_VERSION"));
        for sample in &self.history {
            text.push_str(sample);
            text.push_str("\n\n");
        }
        text
    }

    pub fn memory_report(&self, breakdown: &str) -> String {
        let process = process_sample();
        let buffers = self.history.capacity() * std::mem::size_of::<String>()
            + self.history.iter().map(|s| s.capacity()).sum::<usize>()
            + (self.durations.capacity() + self.frame_cpu.capacity()) * std::mem::size_of::<f32>();
        format!("ENRICHER {} | memory DBG\nProcess working set: {} | private commit: {}\n{}\nDBG allocated buffers: {} | {} recorded samples\nEstimates cover selected application structures only; not allocator overhead, egui, fonts, driver or child processes. Do not sum them to infer total process RAM.",
            env!("CARGO_PKG_VERSION"), memory_text(process.working_set),
            memory_text(process.private_bytes), breakdown, crate::model::bytes(buffers as u64), self.history.len())
    }

    // True on an explicit snapshot request. The caller collects the more
    // expensive browser/queue counters only then, not during every repaint.
    pub fn window(&mut self, ctx: &egui::Context) -> bool {
        if !self.open { return false; }
        let mut memory = false;
        let mut open = self.open;
        egui::Window::new("UI performance / DBG").open(&mut open).default_width(620.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if self.recording {
                        if ui.button("Stop recording").clicked() { self.recording = false; }
                    } else if ui.button("Start recording").clicked() { self.start(); }
                    if ui.add_enabled(!self.history.is_empty(), egui::Button::new("Copy report")).clicked() {
                        ui.ctx().copy_text(self.report());
                    }
                    if self.recording && ui.button("Reset recording").clicked() { self.start(); }
                });
                if ui.button("Copy memory snapshot").clicked() { memory = true; }
                ui.label("Memory snapshot does not require recording and adds no polling.");
                ui.label("Recording adds a 1 Hz idle sample wake. Close this window to reduce its impact; recording continues.");
                ui.label("2-second samples; up to 120 retained. UI updates are not GPU presentations. Use Windows Task Manager for GPU utilization.");
                if let Some(sample) = self.history.back() {
                    ui.label(egui::RichText::new(sample).monospace().size(11.0));
                    ui.label(format!("{} samples retained", self.history.len()));
                } else {
                    ui.label(if self.recording { "Waiting for first sample…" } else { "Start recording to collect a report." });
                }
            });
        self.open = open;
        memory
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn background_timer_is_bounded_and_idle_does_not_poll() {
        assert_eq!(refresh_delay(false, false, false, false), None);
        assert_eq!(refresh_delay(true, false, false, false), Some(Duration::from_millis(200)));
        assert_eq!(refresh_delay(true, false, true, false), Some(Duration::from_secs(1)));
        assert_eq!(refresh_delay(false, true, false, false), Some(Duration::from_millis(200)));
        assert_eq!(refresh_delay(false, false, false, true), Some(Duration::from_secs(1)));
    }
    #[test]
    fn background_notifications_do_not_request_repaints() {
        let ctx = egui::Context::default();
        let calls = std::sync::Arc::new(AtomicU64::new(0));
        let copy = calls.clone();
        ctx.set_request_repaint_callback(move |_| { copy.fetch_add(1, Ordering::Relaxed); });
        for _ in 0..1000 { background_notification(&ctx); }
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }
    #[test]
    fn timings_use_nearest_rank_percentiles() {
        assert_eq!(timing_stats(&mut vec![]), "n/a");
        assert_eq!(timing_stats(&mut vec![4.0, 1.0, 3.0, 2.0]), "2.00/4.00/4.00 ms (n=4)");
    }
}
