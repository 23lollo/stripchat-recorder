use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui::{self, Color32, RichText};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::api::{self, ModelInfo};
use crate::options::Options;
use crate::parts::{collect_parts, finish_part};
use crate::record::{health_path, read_health, RecordingHealth, MAX_MARKER};
use crate::VERSION;

const ACCENT: Color32 = Color32::from_rgb(225, 29, 72);

#[derive(Clone, Copy)]
struct Palette {
    dark: bool,
    ink: Color32,
    muted: Color32,
    log: Color32,
    ok: Color32,
    warn: Color32,
    danger: Color32,
    panel: Color32,
    window: Color32,
    field: Color32,
    faint: Color32,
    inactive: Color32,
    hovered: Color32,
    border: Color32,
}

impl Palette {
    fn new(dark: bool) -> Self {
        if dark {
            Self {
                dark,
                ink: Color32::from_rgb(232, 234, 238),
                muted: Color32::from_rgb(154, 161, 173),
                log: Color32::from_rgb(200, 205, 214),
                ok: Color32::from_rgb(52, 211, 153),
                warn: Color32::from_rgb(251, 191, 36),
                danger: Color32::from_rgb(248, 113, 113),
                panel: Color32::from_rgb(24, 25, 29),
                window: Color32::from_rgb(31, 33, 38),
                field: Color32::from_rgb(18, 19, 22),
                faint: Color32::from_rgb(35, 37, 43),
                inactive: Color32::from_rgb(45, 48, 55),
                hovered: Color32::from_rgb(58, 62, 70),
                border: Color32::from_rgb(48, 51, 58),
            }
        } else {
            Self {
                dark,
                ink: Color32::from_rgb(22, 24, 29),
                muted: Color32::from_rgb(107, 114, 128),
                log: Color32::from_rgb(55, 60, 70),
                ok: Color32::from_rgb(5, 150, 105),
                warn: Color32::from_rgb(180, 83, 9),
                danger: Color32::from_rgb(185, 28, 28),
                panel: Color32::from_rgb(243, 245, 248),
                window: Color32::WHITE,
                field: Color32::WHITE,
                faint: Color32::from_rgb(238, 240, 244),
                inactive: Color32::from_rgb(235, 238, 243),
                hovered: Color32::from_rgb(226, 230, 236),
                border: Color32::from_rgb(214, 218, 224),
            }
        }
    }
}
const QUALITIES: [&str; 7] = [
    "best", "1080p", "720p", "480p", "360p", "worst", "source",
];
const MEDIA: [&str; 6] = ["mp4", "m4v", "ts", "mkv", "mov", "flv"];
const MAX_JOBS: usize = 8;
/// A recorder that writes nothing for this long is restarted.
const WATCHDOG_IDLE: Duration = Duration::from_secs(180);
const MAX_RESTARTS: u32 = 2;
const KEEP_JOBS: usize = 24;
const MAX_EVENTS: usize = 300;
const RETRY_COOLDOWN: Duration = Duration::from_secs(45);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Starting,
    Recording,
    /// Kept for a job started with `--wait` by an older window.
    Waiting,
    Stopping,
    Stopped,
    Finished,
    Offline,
    Advert,
    Error,
    Ended,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Status::Starting => "starting",
            Status::Recording => "recording",
            Status::Waiting => "waiting",
            Status::Stopping => "stopping",
            Status::Stopped => "stopped",
            Status::Finished => "finished",
            Status::Offline => "offline",
            Status::Advert => "advert",
            Status::Error => "error",
            Status::Ended => "ended",
        }
    }

    fn from_name(name: &str) -> Self {
        match name {
            "starting" => Status::Starting,
            "recording" => Status::Recording,
            "waiting" => Status::Waiting,
            "stopping" => Status::Stopping,
            "stopped" => Status::Stopped,
            "finished" => Status::Finished,
            "offline" => Status::Offline,
            "advert" => Status::Advert,
            "error" => Status::Error,
            _ => Status::Ended,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Status::Starting => "starting",
            Status::Recording => "recording",
            Status::Waiting => "waiting",
            Status::Stopping => "stopping",
            Status::Stopped => "stopped",
            Status::Finished => "done",
            Status::Offline => "offline",
            Status::Advert => "advert only",
            Status::Error => "error",
            Status::Ended => "ended",
        }
    }

    fn color(self, pal: Palette) -> Color32 {
        match self {
            Status::Starting | Status::Recording => ACCENT,
            Status::Waiting | Status::Stopping | Status::Advert => pal.warn,
            Status::Finished => pal.ok,
            Status::Error => pal.danger,
            Status::Offline | Status::Stopped | Status::Ended => pal.muted,
        }
    }

    fn active(self) -> bool {
        matches!(
            self,
            Status::Starting | Status::Recording | Status::Waiting | Status::Stopping
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EventLevel {
    Info,
    Warn,
    Error,
}

impl EventLevel {
    fn color(self, pal: Palette) -> Color32 {
        match self {
            EventLevel::Info => pal.log,
            EventLevel::Warn => pal.warn,
            EventLevel::Error => pal.danger,
        }
    }
}

struct EventLine {
    at: String,
    level: EventLevel,
    text: String,
}

struct Job {
    id: String,
    target: String,
    quality: String,
    session: Session,
    out: PathBuf,
    pid: u32,
    started_ms: u64,
    ended_ms: Option<u64>,
    status: Status,
    note: String,
    auto: bool,
    log_path: PathBuf,
    stop_path: PathBuf,
    child: Option<Child>,
    tail: Vec<String>,
    tail_len: u64,
    stopping_at: Option<Instant>,
    seen_at: Instant,
    restarts: u32,
}

impl Job {
    fn alive(&self) -> bool {
        self.child.is_some() || pid_alive(self.pid)
    }

    fn elapsed(&self) -> String {
        let end = self.ended_ms.unwrap_or_else(now_ms);
        fmt_duration_ms(end.saturating_sub(self.started_ms))
    }

    fn apply_exit(&mut self, code: i32, now: u64) {
        let was_stopping = self.status == Status::Stopping;
        self.ended_ms = Some(now);
        self.child = None;
        self.stopping_at = None;
        if was_stopping {
            self.status = Status::Stopped;
            self.note.clear();
            return;
        }
        match code {
            0 => {
                self.status = Status::Finished;
                self.note = "saved the recording".into();
            }
            3 => {
                self.status = Status::Offline;
                self.note = "the model is offline".into();
            }
            4 => {
                self.status = Status::Advert;
                self.note = "the CDN served only an advert/preview".into();
            }
            _ => {
                self.status = Status::Error;
                self.note = self
                    .tail
                    .iter()
                    .rev()
                    .find(|line| line.to_lowercase().contains("error"))
                    .map(|line| line.trim().to_string())
                    .unwrap_or_else(|| format!("the recorder exited with code {code}"));
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
struct LibraryEntry {
    path: String,
    model: String,
    name: String,
    bytes: u64,
    modified_ms: u64,
    duration_ms: u64,
    #[serde(default)]
    health: RecordingHealth,
}

struct ThumbJob {
    key: String,
    video: PathBuf,
    modified_ms: u64,
    cache: PathBuf,
}

struct Thumb {
    key: String,
    image: Option<Vec<u8>>,
}

#[derive(Serialize, Deserialize)]
struct JobRecord {
    id: String,
    target: String,
    quality: String,
    #[serde(default)]
    max_minutes: f64,
    #[serde(default)]
    origin_ms: u64,
    out: String,
    pid: u32,
    started_ms: u64,
    ended_ms: Option<u64>,
    status: String,
    note: String,
    #[serde(default)]
    auto: bool,
}

#[derive(Clone)]
struct SettingsDraft {
    out: String,
    quality: String,
    poll: u64,
    max_minutes: f64,
    keep_free_gb: f64,
    segment: f64,
    mp4: bool,
    keep_ts: bool,
    stop_offline: bool,
}

/// One recording session: the Max recording limit and when it started. A
/// session survives a watchdog restart, so the limit never starts again.
#[derive(Clone, Copy)]
struct Session {
    limit: f64,
    origin_ms: u64,
}

impl Session {
    fn new(limit: f64, origin_ms: u64) -> Self {
        Self { limit, origin_ms }
    }

    /// 0 means no limit.
    fn limited(&self) -> bool {
        self.limit > 0.0
    }

    /// Minutes left, never below 0.
    fn remaining(&self, now: u64) -> f64 {
        if !self.limited() {
            return 0.0;
        }
        let elapsed = now.saturating_sub(self.origin_ms) as f64 / 60_000.0;
        (self.limit - elapsed).max(0.0)
    }

    /// A limit is used up when less than six seconds remain.
    fn expired(&self, now: u64) -> bool {
        self.limited() && self.remaining(now) < 0.1
    }
}

#[derive(Clone)]
struct WatchDraft {
    quality: Option<String>,
    max_enabled: bool,
    max_value: f64,
    keep_files: u32,
    keep_days: u32,
    custom_out: bool,
    folder: String,
}

impl WatchDraft {
    fn new(watch: &Watch, global_max: f64) -> Self {
        Self {
            quality: watch.quality.clone(),
            max_enabled: watch.max_minutes.is_some(),
            max_value: watch
                .max_minutes
                .or((global_max > 0.0).then_some(global_max))
                .unwrap_or(60.0),
            keep_files: watch.keep_files.unwrap_or(0),
            keep_days: watch.keep_days.unwrap_or(0),
            custom_out: watch.out.is_some(),
            folder: watch.out.clone().unwrap_or_default(),
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
struct Prefs {
    quality: Option<String>,
    out: Option<String>,
    mp4: Option<bool>,
    #[serde(rename = "deleteTs", alias = "delete_ts")]
    delete_ts: Option<bool>,
    #[serde(rename = "keepTs", alias = "keep_ts")]
    keep_ts: Option<bool>,
    poll: Option<u64>,
    segment: Option<f64>,
    #[serde(rename = "maxMinutes", alias = "max_minutes")]
    max_minutes: Option<f64>,
    #[serde(rename = "keepFree", alias = "keep_free")]
    keep_free: Option<f64>,
    monitoring: Option<bool>,
    #[serde(rename = "stopOffline", alias = "stop_offline")]
    stop_offline: Option<bool>,
    dark: Option<bool>,
    #[serde(rename = "activityOpen", alias = "activity_open")]
    activity_open: Option<bool>,
    #[serde(rename = "updateDismissed", alias = "update_dismissed")]
    update_dismissed: Option<String>,
}

/// A newer release found on GitHub.
#[derive(Clone)]
struct UpdateInfo {
    version: String,
    url: String,
}

#[derive(Clone)]
struct Watch {
    username: String,
    model_id: Option<u64>,
    auto: bool,
    live: bool,
    status: String,
    note: String,
    cooldown_until: Option<Instant>,
    quality: Option<String>,
    max_minutes: Option<f64>,
    keep_files: Option<u32>,
    keep_days: Option<u32>,
    out: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct WatchRecord {
    username: String,
    #[serde(default)]
    model_id: Option<u64>,
    #[serde(default = "default_true")]
    auto: bool,
    #[serde(default)]
    quality: Option<String>,
    #[serde(default)]
    max_minutes: Option<f64>,
    #[serde(default)]
    keep_files: Option<u32>,
    #[serde(default)]
    keep_days: Option<u32>,
    #[serde(default)]
    out: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
struct HistoryEvent {
    at_ms: u64,
    model: String,
    live: bool,
}

#[derive(Default, Clone)]
struct ModelTotals {
    bytes: u64,
    files: u64,
    seconds: u64,
    last_ms: u64,
    last_file: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LibraryDate {
    Any,
    Today,
    Week,
    Month,
    Year,
}

impl LibraryDate {
    const ALL: [Self; 5] = [Self::Any, Self::Today, Self::Week, Self::Month, Self::Year];

    fn label(self) -> &'static str {
        match self {
            Self::Any => "Any date",
            Self::Today => "Today",
            Self::Week => "Last 7 days",
            Self::Month => "Last 30 days",
            Self::Year => "Last 365 days",
        }
    }

    fn cutoff(self, now: u64) -> Option<u64> {
        let day = 86_400_000u64;
        match self {
            Self::Any => None,
            Self::Today => Some(local_midnight(now).unwrap_or(now.saturating_sub(day))),
            Self::Week => Some(now.saturating_sub(7 * day)),
            Self::Month => Some(now.saturating_sub(30 * day)),
            Self::Year => Some(now.saturating_sub(365 * day)),
        }
    }
}

fn local_midnight(now: u64) -> Option<u64> {
    use chrono::TimeZone;
    let local = chrono::Local.timestamp_millis_opt(now as i64).single()?;
    let start = local.date_naive().and_hms_opt(0, 0, 0)?;
    chrono::Local
        .from_local_datetime(&start)
        .earliest()
        .map(|time| time.timestamp_millis() as u64)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LibrarySort {
    Newest,
    Oldest,
    Largest,
    Smallest,
    Longest,
    Shortest,
    Name,
}

impl LibrarySort {
    const ALL: [Self; 7] = [
        Self::Newest,
        Self::Oldest,
        Self::Largest,
        Self::Smallest,
        Self::Longest,
        Self::Shortest,
        Self::Name,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Newest => "Newest first",
            Self::Oldest => "Oldest first",
            Self::Largest => "Largest first",
            Self::Smallest => "Smallest first",
            Self::Longest => "Longest first",
            Self::Shortest => "Shortest first",
            Self::Name => "Name A-Z",
        }
    }
}

struct PollResult {
    resolved: Vec<(String, u64)>,
    statuses: Vec<ModelInfo>,
    errors: Vec<(String, String)>,
}

pub fn run() -> i32 {
    let root = app_root();
    let state = root.join(".ui");
    if let Err(err) = fs::create_dir_all(&state) {
        eprintln!("error: cannot create {}: {err}", state.display());
        return 1;
    }
    let lock = state.join("gui.lock");
    if let Some(pid) = other_instance(&lock) {
        eprintln!("Another window is already running (pid {pid}). Use that one.");
        return 1;
    }
    let _ = fs::write(&lock, format!("{{\"pid\":{}}}", std::process::id()));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1220.0, 760.0])
            .with_min_inner_size([1000.0, 600.0])
            .with_clamp_size_to_monitor_size(true)
            .with_title("Stripchat Recorder"),
        ..Default::default()
    };
    let result = eframe::run_native(
        "Stripchat Recorder",
        options,
        Box::new(move |cc| Ok(Box::new(RecorderApp::new(cc, root)))),
    );
    let _ = fs::remove_file(&lock);
    match result {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("window error: {err}");
            1
        }
    }
}

struct RecorderApp {
    root: PathBuf,
    state: PathBuf,
    jobs_file: PathBuf,
    prefs_file: PathBuf,
    watch_file: PathBuf,
    history_file: PathBuf,
    jobs: Vec<Job>,
    dark: bool,
    confirm_remove: Option<String>,
    activity_open: bool,
    window_fitted: bool,
    watches: Vec<Watch>,
    selected_watch: Option<String>,
    settings: Option<SettingsDraft>,
    watch_settings: Option<(String, WatchDraft)>,
    part_rx: Option<Receiver<String>>,
    parts_again: bool,
    parts_at: Option<Instant>,
    update_rx: Option<Receiver<Option<UpdateInfo>>>,
    update: Option<UpdateInfo>,
    update_checked_at: Option<Instant>,
    dismissed_update: Option<String>,
    retention_at: Option<Instant>,
    closing_at: Option<Instant>,
    watch_totals: HashMap<String, ModelTotals>,
    history: Vec<HistoryEvent>,
    new_model: String,
    monitoring: bool,
    stop_offline: bool,
    next_poll: Option<Instant>,
    poll_rx: Option<Receiver<Result<PollResult, String>>>,
    events: Vec<EventLine>,
    quality: String,
    out: String,
    mp4: bool,
    keep_ts: bool,
    poll: u64,
    segment: f64,
    max_minutes: f64,
    keep_free_gb: f64,
    ffmpeg_ready: bool,
    error: String,
    totals_at: Option<Instant>,
    library_open: bool,
    library_query: String,
    library_model: Option<String>,
    library_date: LibraryDate,
    library_sort: LibrarySort,
    library_selected: HashSet<String>,
    library_confirm_delete: bool,
    library: Vec<LibraryEntry>,
    library_scan: Option<Receiver<Vec<LibraryEntry>>>,
    library_scanned_at: Option<Instant>,
    thumb_tx: Sender<ThumbJob>,
    thumb_rx: Receiver<Thumb>,
    thumbs: HashMap<String, egui::TextureHandle>,
    thumb_pending: HashSet<String>,
    thumb_failed: HashSet<String>,
}

impl RecorderApp {
    fn new(cc: &eframe::CreationContext<'_>, root: PathBuf) -> Self {
        let state = root.join(".ui");
        let (thumb_tx, thumb_jobs) = mpsc::channel::<ThumbJob>();
        let (thumb_done, thumb_rx) = mpsc::channel::<Thumb>();
        std::thread::spawn(move || {
            while let Ok(job) = thumb_jobs.recv() {
                let ThumbJob {
                    key,
                    video,
                    modified_ms,
                    cache,
                } = job;
                let image = load_thumb(&cache, modified_ms).or_else(|| {
                    let image = make_thumb(&video)?;
                    save_thumb(&cache, modified_ms, &image);
                    Some(image)
                });
                let thumb = Thumb { key, image };
                if thumb_done.send(thumb).is_err() {
                    break;
                }
            }
        });
        let mut app = Self {
            jobs_file: state.join("jobs.json"),
            prefs_file: state.join("gui.json"),
            watch_file: state.join("models.json"),
            history_file: state.join("history.json"),
            root,
            state,
            jobs: Vec::new(),
            dark: false,
            confirm_remove: None,
            activity_open: true,
            window_fitted: false,
            watches: Vec::new(),
            selected_watch: None,
            settings: None,
            watch_settings: None,
            part_rx: None,
            parts_again: false,
            parts_at: None,
            update_rx: None,
            update: None,
            update_checked_at: None,
            dismissed_update: None,
            retention_at: None,
            closing_at: None,
            watch_totals: HashMap::new(),
            history: Vec::new(),
            new_model: String::new(),
            monitoring: false,
            stop_offline: true,
            next_poll: None,
            poll_rx: None,
            events: Vec::new(),
            quality: "best".into(),
            out: "recordings".into(),
            mp4: true,
            keep_ts: true,
            poll: 60,
            segment: 0.0,
            max_minutes: 0.0,
            keep_free_gb: 0.0,
            ffmpeg_ready: false,
            error: String::new(),
            totals_at: None,
            library_open: false,
            library_query: String::new(),
            library_model: None,
            library_date: LibraryDate::Any,
            library_sort: LibrarySort::Newest,
            library_selected: HashSet::new(),
            library_confirm_delete: false,
            library: Vec::new(),
            library_scan: None,
            library_scanned_at: None,
            thumb_tx,
            thumb_rx,
            thumbs: HashMap::new(),
            thumb_pending: HashSet::new(),
            thumb_failed: HashSet::new(),
        };
        app.load_prefs();
        app.load_watches();
        app.load_history();
        app.load_jobs();
        app.load_library();
        style(&cc.egui_ctx, Palette::new(app.dark));
        app.ffmpeg_ready = ffmpeg_available();
        if app.watches.is_empty() {
            app.monitoring = false;
        }
        app.event(EventLevel::Info, "Ready.");
        app
    }

    fn palette(&self) -> Palette {
        Palette::new(self.dark)
    }

    /// Starting point for the Settings page: the saved values, not the edits.
    fn fresh_settings(&self) -> SettingsDraft {
        SettingsDraft {
            out: self.out.clone(),
            quality: self.quality.clone(),
            poll: self.poll,
            max_minutes: self.max_minutes,
            keep_free_gb: self.keep_free_gb,
            segment: self.segment,
            mp4: self.mp4,
            keep_ts: self.keep_ts,
            stop_offline: self.stop_offline,
        }
    }

    fn fit_window(&mut self, ctx: &egui::Context) {
        if self.window_fitted {
            return;
        }
        let (monitor, inner) = ctx.input(|input| {
            let viewport = input.viewport();
            (
                viewport.monitor_size,
                viewport.inner_rect.map(|rect| rect.size()),
            )
        });
        let (Some(monitor), Some(inner)) = (monitor, inner) else {
            return;
        };
        if monitor.x < 2.0 || monitor.y < 2.0 || inner.x < 200.0 || inner.y < 200.0 {
            return;
        }
        self.window_fitted = true;
        let max_width = (monitor.x - 80.0).max(1000.0);
        let max_height = (monitor.y - 100.0).max(600.0);
        if inner.x > max_width || inner.y > max_height {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                inner.x.min(max_width),
                inner.y.min(max_height),
            )));
        }
    }

    fn set_dark(&mut self, dark: bool, ctx: &egui::Context) {
        if self.dark == dark {
            return;
        }
        self.dark = dark;
        style(ctx, Palette::new(dark));
        self.save_prefs();
        self.event(
            EventLevel::Info,
            if dark { "Dark theme on." } else { "Light theme on." },
        );
    }

    /// Give the recorders and the `.part` recovery a moment to finish.
    fn handle_close(&mut self, ctx: &egui::Context) {
        let busy = self.jobs.iter().any(|job| job.alive()) || self.part_rx.is_some();
        if let Some(at) = self.closing_at {
            if !busy || at.elapsed() > Duration::from_secs(20) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.request_repaint_after(Duration::from_millis(200));
            }
            return;
        }
        if !ctx.input(|input| input.viewport().close_requested()) || !busy {
            return;
        }
        self.closing_at = Some(Instant::now());
        for job in self.jobs.iter().filter(|job| job.alive()) {
            let _ = fs::write(&job.stop_path, "stop");
        }
        self.event(EventLevel::Info, "Closing: finishing the files in use.");
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
    }

    fn event(&mut self, level: EventLevel, text: impl Into<String>) {
        if self.events.len() >= MAX_EVENTS {
            self.events.remove(0);
        }
        self.events.push(EventLine {
            at: chrono::Local::now().format("%H:%M:%S").to_string(),
            level,
            text: text.into(),
        });
    }

    fn out_path(&self) -> PathBuf {
        let raw = self.out.trim();
        let path = PathBuf::from(if raw.is_empty() { "recordings" } else { raw });
        if path.is_absolute() {
            path
        } else {
            self.root.join(path)
        }
    }

    fn watch_base(&self, watch: &Watch) -> PathBuf {
        match watch.out.as_deref().map(str::trim).filter(|out| !out.is_empty()) {
            Some(raw) => {
                let path = PathBuf::from(raw);
                if path.is_absolute() {
                    path
                } else {
                    self.root.join(path)
                }
            }
            None => self.out_path(),
        }
    }

    fn watch_folder(&self, watch: &Watch) -> PathBuf {
        self.watch_base(watch).join(safe_name(&watch.username))
    }

    fn watch_quality(&self, watch: &Watch) -> String {
        watch
            .quality
            .clone()
            .filter(|quality| QUALITIES.contains(&quality.as_str()))
            .unwrap_or_else(|| self.quality.clone())
    }

    fn watch_max_minutes(&self, watch: &Watch) -> f64 {
        watch.max_minutes.unwrap_or(self.max_minutes)
    }

    fn toggle_monitoring(&mut self) {
        if !self.monitoring && self.watches.is_empty() {
            self.error = "Add a model first, then start monitoring.".into();
            self.event(EventLevel::Warn, self.error.clone());
            return;
        }
        self.monitoring = !self.monitoring;
        if self.monitoring {
            self.next_poll = None;
            self.event(EventLevel::Info, "Monitoring started.");
        } else {
            self.event(EventLevel::Info, "Monitoring stopped.");
        }
        self.save_prefs();
    }

    fn header(&mut self, ui: &mut egui::Ui) {
        ui.add_space(10.0);
        let pal = self.palette();
        let compact = ui.available_width() < 1120.0;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Stripchat Recorder")
                    .size(23.0)
                    .strong()
                    .color(pal.ink),
            );
            if !compact {
                ui.add_space(8.0);
                ui.label(
                    RichText::new("follow models and record them when they go live")
                        .color(pal.muted),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let button_width = if compact { 140.0 } else { 160.0 };
                let button = if self.monitoring {
                    egui::Button::new("Stop monitoring")
                } else {
                    egui::Button::new(
                        RichText::new("Start monitoring").color(Color32::WHITE),
                    )
                    .fill(ACCENT)
                };
                let response = ui.add_sized([button_width, 30.0], button);
                let response = response.on_hover_text(if self.watches.is_empty() {
                    "Add a model first. The app checks the list every few seconds."
                } else {
                    "Check followed models and start auto recordings."
                });
                if response.clicked() {
                    self.toggle_monitoring();
                }
                let (text, color) = if self.monitoring {
                    ("Monitoring on", pal.ok)
                } else {
                    ("Monitoring off", pal.muted)
                };
                if compact {
                    ui.label(RichText::new("●").small().color(color))
                        .on_hover_text(text);
                } else {
                    ui.label(RichText::new(format!("● {text}")).small().color(color));
                }
                ui.separator();
                let mut dark = self.dark;
                if ui
                    .checkbox(&mut dark, "Dark mode")
                    .on_hover_text("Switch between light and dark. The app remembers the choice.")
                    .changed()
                {
                    self.set_dark(dark, ui.ctx());
                }
                ui.separator();
                if ui
                    .button(RichText::new("Library").small())
                    .on_hover_text("Search the saved recordings.")
                    .clicked()
                {
                    self.library_open = true;
                    self.settings = None;
                    self.watch_settings = None;
                }
                ui.separator();
                if ui
                    .button(RichText::new("⚙").size(17.0))
                    .on_hover_text("Open settings")
                    .clicked()
                {
                    if self.settings.is_none() {
                        let draft = self.fresh_settings();
                        self.settings = Some(draft);
                    }
                    self.watch_settings = None;
                    self.library_open = false;
                }
            });
        });
        ui.add_space(8.0);
    }

    fn global_settings(&mut self, ui: &mut egui::Ui) {
        let Some(mut draft) = self.settings.take() else {
            return;
        };
        let pal = self.palette();
        let mut close = false;
        let mut apply = false;
        let mut browse = false;
        let mut open_folder_clicked = false;
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if ui
                .button("< Back")
                .on_hover_text("Return to the model list.")
                .clicked()
            {
                close = true;
            }
            ui.label(
                RichText::new("SETTINGS")
                    .size(18.0)
                    .strong()
                    .color(pal.ink),
            );
        });
        ui.separator();
        egui::ScrollArea::vertical()
            .id_salt("global_settings_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("GLOBAL SETTINGS")
                        .small()
                        .strong()
                        .color(pal.muted),
                );
                ui.add_space(4.0);
                egui::Grid::new("global_settings")
                    .num_columns(2)
                    .spacing([12.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("Save to");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut draft.out)
                                    .desired_width(300.0)
                                    .hint_text("recordings"),
                            );
                            if ui.button("Browse").clicked() {
                                browse = true;
                            }
                            if ui.button("Open").clicked() {
                                open_folder_clicked = true;
                            }
                        });
                        ui.end_row();

                        ui.label("Quality");
                        egui::ComboBox::from_id_salt("global_quality")
                            .selected_text(draft.quality.as_str())
                            .show_ui(ui, |ui| {
                                for option in QUALITIES {
                                    ui.selectable_value(
                                        &mut draft.quality,
                                        option.to_string(),
                                        option,
                                    );
                                }
                            });
                        ui.end_row();

                        ui.label("Check every");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::DragValue::new(&mut draft.poll).range(15..=900),
                            );
                            ui.label("s");
                        });
                        ui.end_row();
                    });

                ui.add_space(10.0);
                ui.label(
                    RichText::new("RECORDING")
                        .small()
                        .strong()
                        .color(pal.muted),
                );
                egui::Grid::new("recording_settings")
                    .num_columns(2)
                    .spacing([12.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("Max recording");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::DragValue::new(&mut draft.max_minutes)
                                    .range(0.0..=100000.0)
                                    .suffix(" min"),
                            );
                            ui.label("0 = no limit").on_hover_text(
                                "Stop the recording after this time and turn auto record off.",
                            );
                        });
                        ui.end_row();

                        ui.label("Split every");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::DragValue::new(&mut draft.segment)
                                    .range(0.0..=1440.0)
                                    .suffix(" min"),
                            );
                            ui.label("0 = one file")
                                .on_hover_text(
                                    "Start a new file after this time, so you can delete a bad part.",
                                );
                        });
                        ui.end_row();

                        ui.label("Keep free");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::DragValue::new(&mut draft.keep_free_gb)
                                    .range(0.0..=1000.0)
                                    .suffix(" GB")
                                    .max_decimals(1),
                            );
                            ui.label("0 = off, default").on_hover_text(
                                "Stop the recordings when the disk of their folder is this full. Off until you set it.",
                            );
                        });
                        ui.end_row();
                    });
                ui.label(
                    RichText::new("Applies to new recordings.")
                        .small()
                        .color(pal.muted),
                );

                ui.add_space(10.0);
                ui.label(
                    RichText::new("OPTIONS")
                        .small()
                        .strong()
                        .color(pal.muted),
                );
                ui.checkbox(&mut draft.mp4, "Remux to MP4")
                    .on_hover_text("Convert the recording to MP4 when a file finishes.");
                ui.checkbox(&mut draft.keep_ts, "Keep .ts files")
                    .on_hover_text("Keep the TS segments next to the MP4.");
                ui.checkbox(&mut draft.stop_offline, "Stop when offline")
                    .on_hover_text("Stop a recording when its model goes offline.");
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "Per-model settings override quality, duration and folder.",
                    )
                    .small()
                    .color(pal.muted),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Apply").clicked() {
                        apply = true;
                    }
                    if ui.button("Close").clicked() {
                        close = true;
                    }
                    ui.label(
                        RichText::new("Changes apply when you click Apply.")
                            .small()
                            .color(pal.muted),
                    );
                });
            });

        if browse {
            let mut dialog = rfd::FileDialog::new();
            let current = PathBuf::from(&draft.out);
            if current.is_dir() {
                dialog = dialog.set_directory(&current);
            }
            if let Some(folder) = dialog.pick_folder() {
                draft.out = folder.to_string_lossy().into_owned();
            }
        }
        if open_folder_clicked {
            let path = PathBuf::from(&draft.out);
            let path = if path.is_absolute() {
                path
            } else {
                self.root.join(path)
            };
            open_folder(&path);
        }
        if apply {
            let out_changed = draft.out != self.out;
            self.out = draft.out.clone();
            self.quality = draft.quality.clone();
            self.poll = draft.poll.clamp(15, 900);
            self.max_minutes = draft.max_minutes.max(0.0);
            self.keep_free_gb = draft.keep_free_gb.max(0.0);
            self.segment = draft.segment.max(0.0);
            self.mp4 = draft.mp4;
            self.keep_ts = draft.keep_ts;
            self.stop_offline = draft.stop_offline;
            draft.poll = self.poll;
            draft.max_minutes = self.max_minutes;
            draft.keep_free_gb = self.keep_free_gb;
            draft.segment = self.segment;
            if out_changed {
                self.refresh_totals();
            }
            self.save_prefs();
            self.event(EventLevel::Info, "Settings saved.");
        }
        if close {
            self.settings = None;
        } else {
            self.settings = Some(draft);
        }
    }

    fn models_view(&mut self, ui: &mut egui::Ui) {
        let pal = self.palette();
        let muted = pal.muted;
        let danger = pal.danger;
        if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.confirm_remove = None;
        }
        if let (Some(selected), Some(confirm)) = (&self.selected_watch, &self.confirm_remove) {
            if !selected.eq_ignore_ascii_case(confirm) {
                self.confirm_remove = None;
            }
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let response = ui.add(
                egui::TextEdit::singleline(&mut self.new_model)
                    .desired_width(420.0)
                    .hint_text("add model name or profile url"),
            );
            let enter = response.has_focus()
                && ui.input(|input| input.key_pressed(egui::Key::Enter));
            if ui
                .button("Add")
                .on_hover_text("Add this model to the list.")
                .clicked()
                || enter
            {
                self.add_watch();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("{} followed", self.watches.len()))
                        .small()
                        .color(muted),
                );
            });
        });
        ui.add_space(8.0);

        if self.watches.is_empty() {
            ui.group(|ui| {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "Add a model name or profile URL. The app checks the model \
                         while monitoring is on and records it when it goes live.",
                    )
                    .color(muted),
                );
                ui.add_space(8.0);
            });
        } else {
            let mut clicked = None;
            let rows_height = (self.watches.len() as f32 * 30.0 + 38.0).clamp(90.0, 360.0);
            egui::ScrollArea::vertical()
                .id_salt("watch_rows")
                .max_height(rows_height)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    egui::Grid::new("watch_table")
                        .num_columns(6)
                        .spacing([14.0, 8.0])
                        .show(ui, |ui| {
                            for header in
                                ["MODEL", "STATUS", "AUTO", "TIME", "TOTAL", "FILE"]
                            {
                                ui.label(
                                    RichText::new(header).small().strong().color(muted),
                                );
                            }
                            ui.end_row();

                            for index in 0..self.watches.len() {
                                let watch = self.watches[index].clone();
                                let active = self
                                    .active_job_for(&watch.username)
                                    .map(|job| {
                                        (
                                            job.id.clone(),
                                            job.elapsed(),
                                            job.status.label().to_string(),
                                            job.status.color(pal),
                                        )
                                    });
                                let total = self
                                    .watch_totals
                                    .get(&watch.username)
                                    .map(|totals| totals.bytes)
                                    .unwrap_or(0);
                                let file = self.last_file_for(&watch.username);
                                let (status_text, status_color) =
                                    if let Some((_, _, label, color)) = &active {
                                        (label.to_uppercase(), *color)
                                    } else if watch.live {
                                        ("live".to_string(), pal.ok)
                                    } else if !watch.note.is_empty() {
                                        ("error".to_string(), pal.danger)
                                    } else {
                                        match watch.status.as_str() {
                                            "private" => {
                                                ("private".to_string(), pal.warn)
                                            }
                                            "unknown" => {
                                                ("unknown".to_string(), muted)
                                            }
                                            _ => ("offline".to_string(), muted),
                                        }
                                    };
                                let selected = self
                                    .selected_watch
                                    .as_deref()
                                    .is_some_and(|name| {
                                        name.eq_ignore_ascii_case(&watch.username)
                                    });
                                if ui
                                    .selectable_label(
                                        selected,
                                        RichText::new(&watch.username).strong(),
                                    )
                                    .clicked()
                                {
                                    clicked = Some(watch.username.clone());
                                }
                                ui.label(
                                    RichText::new(status_text)
                                        .small()
                                        .color(status_color),
                                );
                                ui.label(if watch.auto { "on" } else { "off" });
                                ui.label(
                                    active
                                        .as_ref()
                                        .map(|(_, elapsed, _, _)| elapsed.as_str())
                                        .unwrap_or("-"),
                                );
                                ui.add(
                                    egui::Label::new(if total > 0 {
                                        RichText::new(human_size(total)).small().color(muted)
                                    } else {
                                        RichText::new("-").small().color(muted)
                                    }),
                                )
                                .on_hover_text("Total size of saved files for this model.");
                                let name =
                                    file.unwrap_or_else(|| "-".to_string());
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(name).small().color(muted),
                                    )
                                    .truncate(),
                                );
                                ui.end_row();
                            }
                        });
                });
            if let Some(name) = clicked {
                self.selected_watch = Some(name);
                self.confirm_remove = None;
            }

            ui.add_space(8.0);
            let selected = self
                .selected_watch
                .clone()
                .and_then(|name| self.watch_by_key(&name).cloned());
            let active_id = selected
                .as_ref()
                .and_then(|watch| self.active_job_for(&watch.username))
                .map(|job| job.id.clone());
            let armed = selected.as_ref().is_some_and(|watch| {
                self.confirm_remove
                    .as_deref()
                    .is_some_and(|name| name.eq_ignore_ascii_case(&watch.username))
            });
            ui.horizontal(|ui| {
                let can_record = selected.is_some() && active_id.is_none();
                if ui
                    .add_enabled(can_record, egui::Button::new("Record now"))
                    .on_hover_text("Start recording this model now.")
                    .clicked()
                {
                    if let Some(watch) = &selected {
                        let username = watch.username.clone();
                        self.record_watch_now(&username);
                    }
                }
                if ui
                    .add_enabled(active_id.is_some(), egui::Button::new("Stop"))
                    .on_hover_text("Stop the recording and turn auto record off.")
                    .clicked()
                {
                    if let Some(watch) = &selected {
                        let username = watch.username.clone();
                        self.stop_watch(&username);
                    }
                }
                if let Some(watch) = &selected {
                    let label = if watch.auto {
                        "Auto record: on"
                    } else {
                        "Auto record: off"
                    };
                    if ui
                        .button(label)
                        .on_hover_text("Record this model each time it goes live.")
                        .clicked()
                    {
                        let username = watch.username.clone();
                        self.toggle_watch_auto(&username);
                    }
                } else {
                    ui.add_enabled(false, egui::Button::new("Auto record"));
                }
                if ui
                    .add_enabled(selected.is_some(), egui::Button::new("Settings"))
                    .on_hover_text("Quality, duration and folder for this model.")
                    .clicked()
                {
                    if let Some(watch) = &selected {
                        let draft = WatchDraft::new(watch, self.max_minutes);
                        self.watch_settings = Some((watch.username.clone(), draft));
                    }
                }
                if ui
                    .add_enabled(selected.is_some(), egui::Button::new("Open folder"))
                    .on_hover_text("Open the folder with this model's recordings.")
                    .clicked()
                {
                    if let Some(watch) = &selected {
                        open_folder(&self.watch_folder(watch));
                    }
                }
                let remove_label = if armed { "Confirm remove" } else { "Remove" };
                if ui
                    .add_enabled(selected.is_some(), egui::Button::new(remove_label))
                    .on_hover_text("Remove the model from the list. Running recordings stop too.")
                    .clicked()
                {
                    if let Some(watch) = &selected {
                        let username = watch.username.clone();
                        if armed {
                            self.remove_watch(&username);
                            self.confirm_remove = None;
                        } else {
                            self.confirm_remove = Some(username);
                        }
                    }
                }
                if armed {
                    ui.label(
                        RichText::new("Click again to remove")
                            .small()
                            .color(danger),
                    );
                }
            });
            if let Some(watch) = &selected {
                if !watch.note.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!("{}: {}", watch.username, watch.note))
                            .small()
                            .color(pal.warn),
                    );
                }
            }
        }
    }

    fn watch_settings_panel(&mut self, ui: &mut egui::Ui) {
        let Some((username, mut draft)) = self.watch_settings.take() else {
            return;
        };
        let Some(watch) = self.watch_by_key(&username).cloned() else {
            self.watch_settings = None;
            return;
        };
        let pal = self.palette();
        let mut back = false;
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if ui
                .button("< Back")
                .on_hover_text("Return to the model list.")
                .clicked()
            {
                back = true;
            }
            ui.label(
                RichText::new(format!("SETTINGS · {}", watch.username))
                    .size(18.0)
                    .strong()
                    .color(pal.ink),
            );
        });
        ui.separator();
        egui::ScrollArea::vertical()
            .id_salt("model_settings_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.model_settings(ui, &watch, &mut draft);
                ui.add_space(8.0);
                if ui.button("Close").clicked() {
                    back = true;
                }
            });
        if back {
            self.watch_settings = None;
        } else {
            self.watch_settings = Some((username, draft));
        }
    }

    fn model_settings(&mut self, ui: &mut egui::Ui, watch: &Watch, draft: &mut WatchDraft) {
        let pal = self.palette();
        let global_quality = self.quality.clone();
        let global_max = self.max_minutes;
        let global_out = self.out.clone();
        let mut apply = false;

        ui.add_space(6.0);
        ui.separator();
        ui.label(
            RichText::new("MODEL SETTINGS")
                .small()
                .strong()
                .color(pal.muted),
        );
        egui::Grid::new("model_settings")
            .num_columns(2)
            .spacing([10.0, 6.0])
            .show(ui, |ui| {
                ui.label("Quality");
                egui::ComboBox::from_id_salt("watch_quality")
                    .selected_text(draft.quality.as_deref().unwrap_or("Use global"))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut draft.quality,
                            None,
                            format!("Use global ({global_quality})"),
                        );
                        for option in QUALITIES {
                            ui.selectable_value(
                                &mut draft.quality,
                                Some(option.to_string()),
                                option,
                            );
                        }
                    });
                ui.end_row();

                ui.label("Max duration").on_hover_text(
                    "Stop this model's recording after this time and turn auto record off.",
                );
                ui.horizontal(|ui| {
                    ui.checkbox(&mut draft.max_enabled, "Custom");
                    if draft.max_enabled {
                        ui.add(
                            egui::DragValue::new(&mut draft.max_value)
                                .range(1.0..=100000.0)
                                .suffix(" min"),
                        );
                    } else {
                        ui.label(
                            RichText::new(if global_max > 0.0 {
                                format!("global: {} min", fmt_minutes(global_max))
                            } else {
                                "global: no limit".to_string()
                            })
                            .small()
                            .color(pal.muted),
                        );
                    }
                });
                ui.end_row();

                ui.label("Save folder");
                ui.horizontal(|ui| {
                    ui.checkbox(&mut draft.custom_out, "Custom");
                    if draft.custom_out {
                        ui.add(
                            egui::TextEdit::singleline(&mut draft.folder)
                                .desired_width(300.0)
                                .hint_text("folder for this model"),
                        );
                        if ui.button("Browse").clicked() {
                            let mut dialog = rfd::FileDialog::new();
                            let current = PathBuf::from(&draft.folder);
                            if current.is_dir() {
                                dialog = dialog.set_directory(&current);
                            }
                            if let Some(picked) = dialog.pick_folder() {
                                draft.folder = picked.to_string_lossy().into_owned();
                            }
                        }
                    } else {
                        ui.label(RichText::new(&global_out).small().color(pal.muted));
                    }
                });
                ui.end_row();

                ui.label("Keep files").on_hover_text(
                    "Keep only the newest N files of this model; older ones are deleted.",
                );
                ui.horizontal(|ui| {
                    ui.add(egui::DragValue::new(&mut draft.keep_files).range(0..=1000));
                    ui.label(RichText::new("0 = all").small().color(pal.muted));
                });
                ui.end_row();

                ui.label("Delete older").on_hover_text(
                    "Delete this model's files older than this; 0 keeps them.",
                );
                ui.horizontal(|ui| {
                    ui.add(
                        egui::DragValue::new(&mut draft.keep_days)
                            .range(0..=3650)
                            .suffix(" days"),
                    );
                    ui.label(RichText::new("0 = never").small().color(pal.muted));
                });
                ui.end_row();
            });
        ui.horizontal(|ui| {
            if ui
                .button("Apply")
                .on_hover_text("Save these settings for this model.")
                .clicked()
            {
                apply = true;
            }
            if ui
                .button("Reset")
                .on_hover_text("Use the global quality, duration and folder.")
                .clicked()
            {
                draft.quality = None;
                draft.max_enabled = false;
                draft.keep_files = 0;
                draft.keep_days = 0;
                draft.custom_out = false;
                draft.folder.clear();
                apply = true;
            }
            ui.label(
                RichText::new("Changes apply when you click Apply.")
                    .small()
                    .color(pal.muted),
            );
        });

        let new_max = draft.max_enabled.then_some(draft.max_value);
        let new_out = (draft.custom_out && !draft.folder.trim().is_empty())
            .then(|| draft.folder.trim().to_string());
        let new_keep = (draft.keep_files > 0).then_some(draft.keep_files);
        let new_days = (draft.keep_days > 0).then_some(draft.keep_days);
        if apply
            && (draft.quality != watch.quality
                || new_max != watch.max_minutes
                || new_keep != watch.keep_files
                || new_days != watch.keep_days
                || new_out != watch.out)
        {
            if let Some(watched) = self.watch_mut(&watch.username) {
                watched.quality = draft.quality.clone();
                watched.max_minutes = new_max;
                watched.keep_files = new_keep;
                watched.keep_days = new_days;
                watched.out = new_out;
            }
            self.next_poll = None;
            self.save_watches();
            self.event(
                EventLevel::Info,
                format!("{}: model settings saved.", watch.username),
            );
            if let Some(saved) = self.watch_by_key(&watch.username).cloned() {
                *draft = WatchDraft::new(&saved, global_max);
            }
        }

        let totals = self
            .watch_totals
            .get(&watch.username)
            .cloned()
            .unwrap_or_default();
        ui.add_space(6.0);
        let files_word = if totals.files == 1 { "file" } else { "files" };
        ui.label(
            RichText::new(format!(
                "Saved: {} · {} {} · recorded {}",
                human_size(totals.bytes),
                totals.files,
                files_word,
                human_time(totals.seconds)
            ))
            .small()
            .color(pal.muted),
        );
        if totals.last_ms > 0 {
            ui.label(
                RichText::new(format!("Last recording: {}", fmt_time(totals.last_ms)))
                    .small()
                    .color(pal.muted),
            );
        }

        let history: Vec<&HistoryEvent> = self
            .history
            .iter()
            .rev()
            .filter(|event| event.model.eq_ignore_ascii_case(&watch.username))
            .take(6)
            .collect();
        if history.is_empty() {
            ui.label(
                RichText::new("No live/offline changes recorded yet.")
                    .small()
                    .color(pal.muted),
            );
        } else {
            ui.add_space(2.0);
            for event in history {
                ui.label(
                    RichText::new(format!(
                        "{}  {}",
                        fmt_time(event.at_ms),
                        if event.live { "live" } else { "offline" }
                    ))
                    .small()
                    .color(if event.live { pal.ok } else { pal.muted }),
                );
            }
        }
    }

    fn add_watch(&mut self) {
        self.error.clear();
        let name = match api::normalize_username(&self.new_model) {
            Ok(name) => name,
            Err(err) => {
                self.error = err.to_string();
                return;
            }
        };
        if self
            .watches
            .iter()
            .any(|watch| watch.username.eq_ignore_ascii_case(&name))
        {
            self.error = format!("{name} is already in the list");
            return;
        }
        self.new_model.clear();
        self.insert_watch(name, None, false, "unknown".into());
    }

    fn insert_watch(
        &mut self,
        username: String,
        model_id: Option<u64>,
        live: bool,
        status: String,
    ) {
        self.watches.push(Watch {
            username: username.clone(),
            model_id,
            auto: true,
            live,
            status,
            note: String::new(),
            cooldown_until: None,
            quality: None,
            max_minutes: None,
            keep_files: None,
            keep_days: None,
            out: None,
        });
        self.watches.sort_by(|a, b| {
            a.username
                .to_lowercase()
                .cmp(&b.username.to_lowercase())
        });
        self.selected_watch = Some(username.clone());
        self.next_poll = None;
        if !self.monitoring {
            self.monitoring = true;
            self.event(EventLevel::Info, "Monitoring started.");
        }
        self.save_watches();
        self.save_prefs();
        self.event(
            EventLevel::Info,
            format!("{username}: added to the list."),
        );
    }

    fn remove_watch(&mut self, username: &str) {
        if let Some(job) = self.active_job_for(username).map(|job| job.id.clone()) {
            self.stop_job(&job);
        }
        self.watches
            .retain(|watch| !watch.username.eq_ignore_ascii_case(username));
        if self
            .watch_settings
            .as_ref()
            .is_some_and(|(open, _)| open.eq_ignore_ascii_case(username))
        {
            self.watch_settings = None;
        }
        self.selected_watch = self.watches.first().map(|watch| watch.username.clone());
        self.save_watches();
        self.event(EventLevel::Info, format!("{username}: removed."));
        if self.watches.is_empty() && self.monitoring {
            self.monitoring = false;
            self.save_prefs();
            self.event(EventLevel::Info, "Monitoring stopped: no models left.");
        }
    }

    fn toggle_watch_auto(&mut self, username: &str) {
        let mut enabled = false;
        if let Some(watch) = self.watch_mut(username) {
            watch.auto = !watch.auto;
            enabled = watch.auto;
        }
        self.save_watches();
        self.event(
            EventLevel::Info,
            format!(
                "{username}: auto record {}.",
                if enabled { "on" } else { "off" }
            ),
        );
    }

    fn record_watch_now(&mut self, username: &str) {
        self.error.clear();
        let Some(watch) = self.watch_by_key(username).cloned() else {
            return;
        };
        if !watch.live {
            self.error = format!(
                "{} is offline - {}",
                watch.username,
                self.auto_record_hint(&watch)
            );
            self.event(EventLevel::Warn, self.error.clone());
            return;
        }
        self.start_watch_recording(username, false);
        if !self.error.is_empty() {
            self.event(EventLevel::Error, self.error.clone());
        }
    }

    fn stop_watch(&mut self, username: &str) {
        if let Some(job) = self.active_job_for(username).map(|job| job.id.clone()) {
            self.stop_job(&job);
        }
        if let Some(watch) = self.watch_mut(username) {
            watch.auto = false;
            watch.cooldown_until = Some(Instant::now() + RETRY_COOLDOWN);
        }
        self.save_watches();
        self.event(
            EventLevel::Info,
            format!("{username}: stopped; auto record off."),
        );
    }

    fn auto_record_hint(&self, watch: &Watch) -> &'static str {
        if !self.monitoring {
            "start monitoring to check it"
        } else if watch.auto {
            "auto record will start it when it is live"
        } else {
            "turn auto record on to record it when it is live"
        }
    }

    fn spawn_job(
        &mut self,
        target: String,
        auto: bool,
        segment: f64,
        session: Session,
        quality: String,
        out: PathBuf,
    ) -> bool {
        self.error.clear();
        if target.trim().is_empty() {
            self.error = "Enter a model name or stream URL.".into();
            return false;
        }
        let key = target_key(&target);
        if self
            .jobs
            .iter()
            .any(|job| job.status.active() && target_key(&job.target) == key)
        {
            self.error = format!("{target} is already being recorded");
            return false;
        }
        if self.jobs.iter().filter(|job| job.status.active()).count() >= MAX_JOBS {
            self.error = format!("{MAX_JOBS} recordings are already running - stop one first");
            return false;
        }
        if let Err(err) = fs::create_dir_all(&out) {
            self.error = format!("cannot create {}: {err}", out.display());
            return false;
        }
        if self.keep_free_gb > 0.0 {
            let need = (self.keep_free_gb * 1024.0 * 1024.0 * 1024.0) as u64;
            if free_space(&out).is_some_and(|free| free < need) {
                self.error = format!(
                    "less than {} free in {} - recording not started",
                    human_size(need),
                    out.display()
                );
                return false;
            }
        }
        let cli = cli_exe();
        if !cli.is_file() {
            self.error = format!("{} is missing - build it with cargo build", cli.display());
            return false;
        }
        if let Err(err) = fs::create_dir_all(&self.state) {
            self.error = format!("cannot create {}: {err}", self.state.display());
            return false;
        }

        let now = now_ms();
        let base = now as u32;
        let mut id = format!("{base:08x}");
        let mut salt = 1u32;
        while self.jobs.iter().any(|job| job.id == id) {
            id = format!("{:08x}", base.wrapping_add(salt));
            salt += 1;
        }
        let log_path = self.state.join(format!("{id}.log"));
        let stop_path = self.state.join(format!("{id}.stop"));
        let _ = fs::remove_file(&stop_path);

        let log_file = match File::create(&log_path) {
            Ok(file) => file,
            Err(err) => {
                self.error = format!("cannot create the job log: {err}");
                return false;
            }
        };
        let log_err = match log_file.try_clone() {
            Ok(file) => file,
            Err(err) => {
                self.error = format!("cannot open the job log: {err}");
                return false;
            }
        };

        let mut command = Command::new(&cli);
        command
            .current_dir(&self.root)
            .arg(&target)
            .arg("-o")
            .arg(&out)
            .arg("-q")
            .arg(&quality);
        if segment > 0.0 {
            command.arg("--segment-minutes").arg(minutes_arg(segment));
        }
        let remaining = session.remaining(now_ms());
        if remaining > 0.0 {
            command.arg("--max-minutes").arg(minutes_arg(remaining));
        }
        command.arg(if self.mp4 { "--mp4" } else { "--no-mp4" });
        if !self.keep_ts {
            command.arg("--delete-ts");
        }
        command.env("STRIPCHAT_STOP_FILE", &stop_path);
        command.stdout(Stdio::from(log_file));
        command.stderr(Stdio::from(log_err));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }

        match command.spawn() {
            Ok(child) => {
                let pid = child.id();
                let job = Job {
                    id: id.clone(),
                    target,
                    quality: quality.clone(),
                    session,
                    out,
                    pid,
                    started_ms: now,
                    ended_ms: None,
                    status: Status::Starting,
                    note: String::new(),
                    auto,
                    log_path,
                    stop_path,
                    child: Some(child),
                    tail: Vec::new(),
                    tail_len: 0,
                    stopping_at: None,
                    seen_at: Instant::now(),
                    restarts: 0,
                };
                self.jobs.insert(0, job);
                self.prune_jobs();
                self.save_jobs();
                true
            }
            Err(err) => {
                self.error = format!("could not start the recorder: {err}");
                false
            }
        }
    }

    fn start_watch_recording(&mut self, username: &str, auto: bool) {
        self.start_watch_run(username, auto, None);
    }

    /// `session` is the run to continue after a restart.
    fn start_watch_run(&mut self, username: &str, auto: bool, session: Option<Session>) {
        let Some(watch) = self.watch_by_key(username).cloned() else {
            return;
        };
        let quality = self.watch_quality(&watch);
        let session = session
            .unwrap_or_else(|| Session::new(self.watch_max_minutes(&watch), now_ms()));
        if session.expired(now_ms()) {
            if let Some(watched) = self.watch_mut(&watch.username) {
                watched.auto = false;
            }
            self.save_watches();
            self.event(
                EventLevel::Info,
                format!(
                    "{}: maximum recording time reached; auto record off.",
                    watch.username
                ),
            );
            return;
        }
        let segment = self.segment;
        let out = self.watch_base(&watch);
        if self.spawn_job(
            watch.username.clone(),
            auto,
            segment,
            session,
            quality,
            out,
        ) {
            if let Some(watched) = self.watch_mut(&watch.username) {
                watched.cooldown_until = Some(Instant::now() + RETRY_COOLDOWN);
            }
            self.event(
                EventLevel::Info,
                format!(
                    "{}: {} started",
                    watch.username,
                    if auto { "auto record" } else { "recording" }
                ),
            );
        } else if !self.error.is_empty() {
            self.event(EventLevel::Error, self.error.clone());
        }
    }

    fn poll_watches(&mut self) {
        let received = self.poll_rx.as_ref().map(|rx| rx.try_recv());
        match received {
            Some(Ok(Ok(result))) => {
                self.poll_rx = None;
                self.apply_poll(result);
            }
            Some(Ok(Err(err))) => {
                self.poll_rx = None;
                self.error = err.clone();
                self.event(
                    EventLevel::Error,
                    format!("Status check failed: {err}"),
                );
                self.next_poll = self
                    .monitoring
                    .then(|| Instant::now() + Duration::from_secs(self.poll));
            }
            Some(Err(TryRecvError::Disconnected)) => {
                self.poll_rx = None;
                self.next_poll = self
                    .monitoring
                    .then(|| Instant::now() + Duration::from_secs(self.poll));
            }
            _ => {}
        }

        if self.poll_rx.is_none()
            && self.monitoring
            && !self.watches.is_empty()
            && self.next_poll.is_none_or(|at| Instant::now() >= at)
        {
            self.spawn_watch_poll();
        }
    }

    fn spawn_watch_poll(&mut self) {
        let targets: Vec<(String, Option<u64>)> = self
            .watches
            .iter()
            .map(|watch| (watch.username.clone(), watch.model_id))
            .collect();
        let (tx, rx) = mpsc::channel();
        self.poll_rx = Some(rx);
        self.next_poll = None;
        std::thread::spawn(move || {
            let _ = tx.send(poll_targets(targets));
        });
    }

    fn apply_poll(&mut self, result: PollResult) {
        self.error.clear();
        let mut messages = Vec::new();
        let mut changes = Vec::new();
        for (username, id) in result.resolved {
            if let Some(watch) = self.watch_mut(&username) {
                watch.model_id = Some(id);
            }
        }
        let found: HashSet<u64> = result.statuses.iter().map(|model| model.id).collect();
        for model in &result.statuses {
            if let Some(watch) = self
                .watches
                .iter_mut()
                .find(|watch| watch.model_id == Some(model.id))
            {
                let was_live = watch.live;
                watch.live = model.live;
                watch.status = model.status.clone();
                watch.note.clear();
                if was_live != model.live {
                    messages.push(format!(
                        "{}: {}",
                        watch.username,
                        if model.live { "live" } else { "offline" }
                    ));
                    changes.push((watch.username.clone(), model.live));
                }
            }
        }
        for watch in &mut self.watches {
            if let Some(id) = watch.model_id {
                if !found.contains(&id) {
                    if watch.live {
                        messages.push(format!("{}: offline", watch.username));
                        changes.push((watch.username.clone(), false));
                    }
                    watch.live = false;
                    watch.status = "offline".into();
                }
            }
        }
        for message in messages {
            self.event(EventLevel::Info, message);
        }
        for (model, live) in changes {
            self.record_history(&model, live);
        }
        for (username, err) in result.errors {
            if let Some(watch) = self.watch_mut(&username) {
                // A failed check is not an offline model: keep the last state,
                // so a network hiccup cannot stop a running recording.
                watch.status = "unknown".into();
                watch.note = err.clone();
            }
            self.event(
                EventLevel::Warn,
                format!("{username}: {err}"),
            );
        }
        self.next_poll = self
            .monitoring
            .then(|| Instant::now() + Duration::from_secs(self.poll));
        self.save_watches();
        self.run_watch_actions();
    }

    fn run_watch_actions(&mut self) {
        if !self.monitoring {
            return;
        }
        let now = Instant::now();
        let mut start = Vec::new();
        let mut stop = Vec::new();
        for watch in &self.watches {
            let active = self
                .active_job_for(&watch.username)
                .map(|job| job.id.clone());
            if watch.auto
                && watch.live
                && active.is_none()
                && watch.cooldown_until.is_none_or(|at| now >= at)
            {
                start.push(watch.username.clone());
            }
            if self.stop_offline && !watch.live && watch.status != "unknown" {
                if let Some(id) = active {
                    stop.push(id);
                }
            }
        }
        for username in start {
            let session = self.resume_session(&username);
            self.start_watch_run(&username, true, session);
        }
        for id in stop {
            self.stop_job(&id);
        }
    }

    /// Keep the session only when the recorder ended in an unexpected way.
    /// A normal finish, an offline model or a stop by the user starts from zero.
    fn resume_session(&self, username: &str) -> Option<Session> {
        let key = target_key(username);
        let now = now_ms();
        let job = self
            .jobs
            .iter()
            .filter(|job| target_key(&job.target) == key)
            .max_by_key(|job| job.started_ms)?;
        let recent = job
            .ended_ms
            .is_some_and(|ended| now.saturating_sub(ended) < 300_000);
        (job.session.limited() && matches!(job.status, Status::Error | Status::Ended) && recent)
            .then_some(job.session)
    }

    fn stop_job(&mut self, id: &str) {
        let Some(job) = self.jobs.iter_mut().find(|job| job.id == id) else {
            return;
        };
        if !job.alive() {
            return;
        }
        let _ = fs::write(&job.stop_path, "stop");
        job.status = Status::Stopping;
        job.stopping_at = Some(Instant::now());
    }

    fn active_job_for(&self, target: &str) -> Option<&Job> {
        let key = target_key(target);
        self.jobs
            .iter()
            .find(|job| job.status.active() && target_key(&job.target) == key)
    }

    fn watch_by_key(&self, key: &str) -> Option<&Watch> {
        self.watches
            .iter()
            .find(|watch| watch.username.eq_ignore_ascii_case(key))
    }

    fn watch_mut(&mut self, key: &str) -> Option<&mut Watch> {
        self.watches
            .iter_mut()
            .find(|watch| watch.username.eq_ignore_ascii_case(key))
    }

    fn watch_mut_for_target(&mut self, target: &str) -> Option<&mut Watch> {
        let key = target_key(target);
        self.watches
            .iter_mut()
            .find(|watch| target_key(&watch.username) == key)
    }

    fn last_file_for(&self, username: &str) -> Option<String> {
        self.watch_totals
            .get(username)
            .and_then(|totals| totals.last_file.clone())
    }

    fn poll(&mut self) {
        let now = now_ms();
        let mut changed = false;
        let mut ended: Vec<(String, bool, Status, String, bool)> = Vec::new();
        for job in self.jobs.iter_mut() {
            let size = fs::metadata(&job.log_path).map(|meta| meta.len()).unwrap_or(0);
            if size != job.tail_len {
                let tail = read_tail(&job.log_path, 96 * 1024);
                job.tail = tail.lines().map(str::to_string).collect();
                job.tail_len = size;
                job.seen_at = Instant::now();
            }
            if let Some(child) = job.child.as_mut() {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        let code = status.code().unwrap_or(-1);
                        refresh_job_tail(job);
                        job.apply_exit(code, now);
                        let maxed = job.status == Status::Finished && hit_max(&job.tail);
                        ended.push((
                            job.target.clone(),
                            job.auto,
                            job.status,
                            job.note.clone(),
                            maxed,
                        ));
                        changed = true;
                    }
                    Ok(None) => {
                        if job.status != Status::Stopping {
                            let next = next_status(job.status, &job.tail);
                            if next != job.status {
                                job.status = next;
                                job.note = status_note(&job.tail);
                                changed = true;
                            }
                        }
                    }
                    Err(_) => {}
                }
            } else if job.status.active() {
                if pid_alive(job.pid) {
                    if job.status != Status::Stopping {
                        let next = next_status(job.status, &job.tail);
                        if next != job.status {
                            job.status = next;
                            job.note = status_note(&job.tail);
                            changed = true;
                        }
                    }
                } else {
                    refresh_job_tail(job);
                    let maxed = hit_max(&job.tail);
                    job.status = Status::Ended;
                    job.ended_ms = Some(now);
                    ended.push((
                        job.target.clone(),
                        job.auto,
                        job.status,
                        "the recorder process ended".into(),
                        maxed,
                    ));
                    changed = true;
                }
            }
            if let Some(started) = job.stopping_at {
                if started.elapsed() > Duration::from_secs(20) && job.alive() {
                    if let Some(child) = job.child.as_mut() {
                        let _ = child.kill();
                    }
                    job.status = Status::Stopped;
                    job.ended_ms = Some(now);
                    job.child = None;
                    ended.push((
                        job.target.clone(),
                        job.auto,
                        job.status,
                        "stopped".into(),
                        false,
                    ));
                    changed = true;
                }
            }
        }
        for (target, auto, status, note, maxed) in ended {
            if maxed {
                let mut was_auto = false;
                if let Some(watch) = self.watch_mut_for_target(&target) {
                    was_auto = watch.auto;
                    watch.auto = false;
                    watch.cooldown_until = Some(Instant::now() + RETRY_COOLDOWN);
                }
                self.save_watches();
                self.event(
                    EventLevel::Info,
                    format!(
                        "{target}: maximum recording time reached{}.",
                        if was_auto { "; auto record off" } else { "" }
                    ),
                );
            } else if auto {
                if let Some(watch) = self.watch_mut_for_target(&target) {
                    watch.cooldown_until = Some(Instant::now() + RETRY_COOLDOWN);
                }
            }
            let level = if status == Status::Error {
                EventLevel::Error
            } else {
                EventLevel::Info
            };
            self.event(
                level,
                format!(
                    "{target}: {}",
                    if note.is_empty() {
                        status.label().to_string()
                    } else {
                        note
                    }
                ),
            );
            self.apply_retention(&target);
        }
        if changed {
            self.prune_jobs();
            self.save_jobs();
        }

        self.restart_stalled();
        self.guard_disk();

        if self
            .retention_at
            .is_none_or(|at| at.elapsed() > Duration::from_secs(300))
        {
            self.retention_at = Some(Instant::now());
            for watch in self.watches.clone() {
                self.apply_retention(&watch.username);
            }
        }

        self.poll_watches();
        self.check_updates();
        self.drain_library();
        self.drain_part_recovery();

        if self
            .parts_at
            .is_none_or(|at| at.elapsed() > Duration::from_secs(60))
        {
            self.parts_at = Some(Instant::now());
            self.start_part_recovery();
        }

        if self
            .totals_at
            .is_none_or(|at| at.elapsed() > Duration::from_secs(5))
        {
            self.refresh_totals();
            self.totals_at = Some(Instant::now());
        }
    }

    /// Restart a recorder that is alive but has written nothing for a while.
    fn restart_stalled(&mut self) {
        let now = Instant::now();
        let mut stalled: Vec<(String, String, bool, u32, Session)> = Vec::new();
        for job in &self.jobs {
            if !job.alive()
                || job.child.is_none()
                || job.status == Status::Stopping
                || now.duration_since(job.seen_at) < WATCHDOG_IDLE
            {
                continue;
            }
            stalled.push((
                job.id.clone(),
                job.target.clone(),
                job.auto,
                job.restarts,
                job.session,
            ));
        }
        for (id, target, auto, restarts, session) in stalled {
            if let Some(job) = self.jobs.iter_mut().find(|job| job.id == id) {
                if let Some(mut child) = job.child.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                job.status = Status::Ended;
                job.ended_ms = Some(now_ms());
                job.note = if restarts >= MAX_RESTARTS || session.expired(now_ms()) {
                    "no new data, gave up".into()
                } else {
                    "no new data, restarted".into()
                };
            }
            if restarts >= MAX_RESTARTS {
                if let Some(watch) = self.watch_mut_for_target(&target) {
                    watch.auto = false;
                }
                self.save_watches();
                self.event(
                    EventLevel::Error,
                    format!(
                        "{target}: no new data for {} minutes after {MAX_RESTARTS} restarts; auto record off.",
                        WATCHDOG_IDLE.as_secs() / 60
                    ),
                );
                continue;
            }
            if session.expired(now_ms()) {
                if let Some(watch) = self.watch_mut_for_target(&target) {
                    watch.auto = false;
                }
                self.save_watches();
                self.event(
                    EventLevel::Info,
                    format!("{target}: maximum recording time reached; auto record off."),
                );
                continue;
            }
            self.event(
                EventLevel::Warn,
                format!(
                    "{target}: no new data for {} minutes, restarting ({} of {MAX_RESTARTS}).",
                    WATCHDOG_IDLE.as_secs() / 60,
                    restarts + 1
                ),
            );
            self.start_watch_run(&target, auto, Some(session));
            if let Some(job) = self.jobs.first_mut() {
                if job.target == target && job.status.active() {
                    job.restarts = restarts + 1;
                }
            }
        }
    }

    /// Ask GitHub once per start, in the background, for a newer release.
    fn check_updates(&mut self) {
        if let Some(rx) = &self.update_rx {
            match rx.try_recv() {
                Ok(info) => {
                    self.update_rx = None;
                    if let Some(info) = info.filter(|info| is_newer(&info.version, VERSION)) {
                        if self.dismissed_update.as_deref() != Some(info.version.as_str()) {
                            self.update = Some(info);
                        }
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.update_rx = None,
            }
        }
        if self.update_rx.is_none() && self.update_checked_at.is_none() {
            self.update_checked_at = Some(Instant::now());
            let (tx, rx) = mpsc::channel();
            self.update_rx = Some(rx);
            std::thread::spawn(move || {
                let _ = tx.send(latest_release());
            });
        }
    }

    /// Top-level folders to scan, without one nested in another.
    fn library_folders(&self) -> Vec<PathBuf> {
        let mut folders = vec![self.out_path()];
        for watch in &self.watches {
            folders.push(self.watch_base(watch));
        }
        scan_roots(folders)
    }

    /// Scan the folders in the background. Only reads names and sizes.
    fn library_scan(&mut self) {
        if self.library_scan.is_some() {
            return;
        }
        self.library_scanned_at = Some(Instant::now());
        let folders = self.library_folders();
        let thumbs_dir = self.state.join("thumbs");
        let (tx, rx) = mpsc::channel();
        self.library_scan = Some(rx);
        std::thread::spawn(move || {
            let mut files = Vec::new();
            for folder in &folders {
                collect_recordings(folder, 0, &mut files);
            }
            let entries: Vec<LibraryEntry> = files
                .into_iter()
                .filter(|(path, _, _)| !is_ts_twin(path))
                .map(|(path, modified, bytes)| library_entry(path, bytes, since_ms(modified)))
                .collect();
            prune_thumbs(&thumbs_dir, &entries);
            let _ = tx.send(entries);
        });
    }

    fn drain_library(&mut self) {
        let Some(rx) = &self.library_scan else {
            return;
        };
        match rx.try_recv() {
            Ok(entries) => {
                let paths: HashSet<String> =
                    entries.iter().map(|entry| entry.path.clone()).collect();
                self.library = entries;
                self.library_selected.retain(|path| paths.contains(path));
                self.library_confirm_delete = false;
                self.library_scan = None;
                self.save_library();
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => self.library_scan = None,
        }
    }

    fn load_library(&mut self) {
        let Ok(text) = fs::read_to_string(self.state.join("library.json")) else {
            return;
        };
        if let Ok(entries) = serde_json::from_str::<Vec<LibraryEntry>>(&text) {
            self.library = entries;
        }
    }

    fn save_library(&self) {
        if let Ok(text) = serde_json::to_string(&self.library) {
            let _ = fs::write(self.state.join("library.json"), text);
        }
    }

    fn drain_thumbs(&mut self, ctx: &egui::Context) {
        loop {
            let thumb = match self.thumb_rx.try_recv() {
                Ok(thumb) => thumb,
                Err(_) => break,
            };
            self.thumb_pending.remove(&thumb.key);
            match thumb.image {
                Some(rgba) => {
                    let image = egui::ColorImage::from_rgba_unmultiplied(
                        [THUMB_WIDTH, THUMB_HEIGHT],
                        &rgba,
                    );
                    let texture =
                        ctx.load_texture(thumb.key.clone(), image, egui::TextureOptions::LINEAR);
                    self.thumbs.insert(thumb.key, texture);
                }
                None => {
                    self.thumb_failed.insert(thumb.key);
                }
            }
        }
    }

    fn library_view(&mut self, ui: &mut egui::Ui) {
        if self
            .library_scanned_at
            .map_or(true, |at| at.elapsed() > Duration::from_secs(120))
        {
            self.library_scan();
        }
        let pal = self.palette();
        let mut back = false;
        let mut refresh = false;
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if ui
                .button("< Back")
                .on_hover_text("Return to the model list.")
                .clicked()
            {
                back = true;
            }
            ui.label(RichText::new("LIBRARY").size(18.0).strong().color(pal.ink));
            let refresh_text = if self.library_scan.is_some() {
                "Scanning..."
            } else {
                "Refresh"
            };
            if ui.button(refresh_text).clicked() {
                refresh = true;
            }
        });
        ui.separator();
        ui.horizontal(|ui| {
            ui.label("Search");
            ui.add(
                egui::TextEdit::singleline(&mut self.library_query)
                    .desired_width(280.0)
                    .hint_text("model or file name"),
            );
            if !self.library_query.is_empty() && ui.small_button("Clear").clicked() {
                self.library_query.clear();
            }
        });
        let models = library_models(&self.library);
        ui.horizontal_wrapped(|ui| {
            ui.label("Model");
            egui::ComboBox::from_id_salt("library_model")
                .selected_text(
                    self.library_model
                        .clone()
                        .unwrap_or_else(|| "All models".to_string()),
                )
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(self.library_model.is_none(), "All models")
                        .clicked()
                    {
                        self.library_model = None;
                    }
                    for model in &models {
                        let selected = self
                            .library_model
                            .as_deref()
                            .is_some_and(|current| current.eq_ignore_ascii_case(model));
                        if ui.selectable_label(selected, model).clicked() {
                            self.library_model = Some(model.clone());
                        }
                    }
                });
            ui.add_space(8.0);
            ui.label("Date");
            egui::ComboBox::from_id_salt("library_date")
                .selected_text(self.library_date.label())
                .show_ui(ui, |ui| {
                    for value in LibraryDate::ALL {
                        ui.selectable_value(&mut self.library_date, value, value.label());
                    }
                });
            ui.add_space(8.0);
            ui.label("Sort");
            egui::ComboBox::from_id_salt("library_sort")
                .selected_text(self.library_sort.label())
                .show_ui(ui, |ui| {
                    for value in LibrarySort::ALL {
                        ui.selectable_value(&mut self.library_sort, value, value.label());
                    }
                });
        });
        let query = self.library_query.trim().to_lowercase();
        let model = self.library_model.clone();
        let cutoff = self.library_date.cutoff(now_ms());
        let mut rows: Vec<&LibraryEntry> = self
            .library
            .iter()
            .filter(|entry| library_visible(entry, &query, model.as_deref(), cutoff))
            .collect();
        sort_library(&mut rows, self.library_sort);
        let matched = rows.len();
        let mut select_all = false;
        let mut clear_selection = false;
        let mut open_selected = false;
        let mut delete_clicked = false;
        ui.horizontal_wrapped(|ui| {
            let selected = self.library_selected.len();
            ui.label(
                RichText::new(format!("{selected} selected"))
                    .small()
                    .color(pal.muted),
            );
            if ui
                .add_enabled(matched > 0, egui::Button::new("Select all"))
                .on_hover_text("Select every file that matches the filters.")
                .clicked()
            {
                select_all = true;
            }
            if ui
                .add_enabled(selected > 0, egui::Button::new("Clear"))
                .clicked()
            {
                clear_selection = true;
            }
            if ui
                .add_enabled(selected > 0, egui::Button::new("Open selected"))
                .on_hover_text("Open the selected files in the default player.")
                .clicked()
            {
                open_selected = true;
            }
            let delete_label = if self.library_confirm_delete {
                format!("Confirm recycle ({selected})")
            } else {
                "Recycle...".to_string()
            };
            let button = egui::Button::new(
                RichText::new(delete_label).color(if self.library_confirm_delete {
                    Color32::WHITE
                } else {
                    pal.danger
                }),
            );
            let button = if self.library_confirm_delete {
                button.fill(ACCENT)
            } else {
                button
            };
            if ui
                .add_enabled(selected > 0, button)
                .on_hover_text("Move the selected files to the Recycle Bin.")
                .clicked()
            {
                delete_clicked = true;
            }
            let text = if matched == self.library.len() {
                format!("{} files", self.library.len())
            } else {
                format!("{matched} of {} files", self.library.len())
            };
            ui.label(RichText::new(text).small().color(pal.muted));
        });
        ui.add_space(4.0);
        if matched == 0 {
            let filtered = !query.is_empty() || model.is_some() || cutoff.is_some();
            let text = if self.library.is_empty() && !filtered {
                "No files yet. Start a recording, then press Refresh."
            } else {
                "No files match these filters."
            };
            ui.label(RichText::new(text).color(pal.muted));
        }
        let thumbs_dir = self.state.join("thumbs");
        let thumbs = &self.thumbs;
        let pending = &self.thumb_pending;
        let failed = &self.thumb_failed;
        let mut requests: Vec<ThumbJob> = Vec::new();
        let mut select_changes: Vec<(String, bool)> = Vec::new();
        let mut cut = false;
        egui::ScrollArea::vertical()
            .id_salt("library_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let mut shown = 0usize;
                for entry in &rows {
                    if shown >= 400 {
                        cut = true;
                        break;
                    }
                    shown += 1;
                    let key = format!("{}#{}", entry.path, entry.modified_ms);
                    let mut chosen = self.library_selected.contains(&entry.path);
                    let visible = ui
                        .horizontal(|ui| {
                            if ui
                                .checkbox(&mut chosen, "")
                                .on_hover_text("Select this file.")
                                .changed()
                            {
                                select_changes.push((entry.path.clone(), chosen));
                            }
                        let (rect, _) =
                            ui.allocate_exact_size(egui::vec2(128.0, 72.0), egui::Sense::hover());
                        match thumbs.get(&key) {
                            Some(texture) => {
                                ui.put(
                                    rect,
                                    egui::Image::new((texture.id(), rect.size()))
                                        .fit_to_exact_size(rect.size()),
                                );
                            }
                            None => {
                                ui.painter().rect_filled(
                                    rect,
                                    4.0,
                                    pal.muted.gamma_multiply(0.25),
                                );
                                ui.painter().text(
                                    rect.center(),
                                    egui::Align2::CENTER_CENTER,
                                    "preview",
                                    egui::FontId::proportional(11.0),
                                    pal.muted,
                                );
                            }
                        }
                        ui.vertical(|ui| {
                            let model = if entry.model.is_empty() {
                                "unknown model"
                            } else {
                                entry.model.as_str()
                            };
                            let duration = if entry.duration_ms > 0 {
                                fmt_duration_ms(entry.duration_ms + 500)
                            } else {
                                "-".to_string()
                            };
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(&entry.name).strong().color(pal.ink));
                                let health = entry.health;
                                let gaps = health
                                    .missed_segments
                                    .saturating_add(health.failed_segments);
                                if gaps > 0 {
                                    let tip = if health.missed_segments > 0
                                        && health.failed_segments > 0
                                    {
                                        format!(
                                            "The recorder lost {} segments; {} downloads failed and were not recovered.",
                                            health.missed_segments, health.failed_segments
                                        )
                                    } else if health.missed_segments > 0 {
                                        "The recorder lost segments, so this file has holes."
                                            .to_string()
                                    } else {
                                        format!(
                                            "{} segments failed and were not recovered, so this file has holes.",
                                            health.failed_segments
                                        )
                                    };
                                    ui.label(
                                        RichText::new(format!("gaps: {gaps}"))
                                            .small()
                                            .strong()
                                            .color(pal.warn),
                                    )
                                    .on_hover_text(tip);
                                } else {
                                    ui.label(RichText::new("complete").small().color(pal.ok))
                                        .on_hover_text("The recorder did not lose a segment.");
                                }
                            });
                            ui.label(
                                RichText::new(format!(
                                    "{} · {} · {}",
                                    model,
                                    duration,
                                    human_size(entry.bytes)
                                ))
                                .small()
                                .color(pal.muted),
                            );
                        });
                        if ui.small_button("Open").clicked() {
                            let _ = open::that(&entry.path);
                        }
                        if ui
                            .small_button("Folder")
                            .on_hover_text("Open the folder that holds this file.")
                            .clicked()
                        {
                            if let Some(parent) = Path::new(&entry.path).parent() {
                                open_folder(parent);
                            }
                        }
                            ui.is_rect_visible(rect)
                        })
                        .inner;
                    ui.add_space(2.0);
                    if visible
                        && thumbs.get(&key).is_none()
                        && !pending.contains(&key)
                        && !failed.contains(&key)
                    {
                        requests.push(ThumbJob {
                            key,
                            video: PathBuf::from(&entry.path),
                            modified_ms: entry.modified_ms,
                            cache: thumbs_dir.join(thumb_name(&entry.path)),
                        });
                    }
                }
            });
        for job in requests {
            self.thumb_pending.insert(job.key.clone());
            let _ = self.thumb_tx.send(job);
        }
        for (path, chosen) in select_changes {
            if chosen {
                self.library_selected.insert(path);
            } else {
                self.library_selected.remove(&path);
            }
            self.library_confirm_delete = false;
        }
        if select_all {
            let chosen: Vec<String> = rows.iter().map(|entry| entry.path.clone()).collect();
            self.library_selected.extend(chosen);
            self.library_confirm_delete = false;
        }
        if clear_selection {
            self.library_selected.clear();
            self.library_confirm_delete = false;
        }
        if open_selected {
            let paths: Vec<String> = self.library_selected.iter().cloned().collect();
            for path in paths {
                let _ = open::that(path);
            }
        }
        if delete_clicked {
            if self.library_confirm_delete {
                self.delete_library_selection();
            } else {
                self.library_confirm_delete = true;
            }
        }
        if cut {
            ui.label(
                RichText::new("Showing the first 400 matches. Narrow the filters to see more.")
                    .small()
                    .color(pal.muted),
            );
        }
        if back {
            self.library_open = false;
        }
        if refresh {
            self.library_scan();
        }
    }

    /// Delete the files selected in the Library, with their `.ts` twin.
    fn delete_library_selection(&mut self) {
        let selected: Vec<String> = self.library_selected.iter().cloned().collect();
        let (summary, gone) = delete_library_files(&selected);
        drop_library_entries(&mut self.library, &gone);
        self.library_selected.clear();
        self.library_confirm_delete = false;
        if summary.removed > 0 {
            self.save_library();
            self.event(
                EventLevel::Info,
                format!(
                    "Library: moved {} to the Recycle Bin, {} freed.",
                    file_count(summary.removed),
                    human_size(summary.bytes)
                ),
            );
        }
        if summary.failed > 0 {
            self.event(
                EventLevel::Error,
                format!(
                    "Library: {} could not move to the Recycle Bin - close the player and retry.",
                    file_count(summary.failed)
                ),
            );
        }
        self.library_scan();
    }

    /// Delete old files of a model, as set in its settings.
    fn apply_retention(&mut self, username: &str) {
        let Some(watch) = self.watch_by_key(username).cloned() else {
            return;
        };
        let keep = watch.keep_files.unwrap_or(0) as usize;
        let days = watch.keep_days.unwrap_or(0);
        if keep == 0 && days == 0 {
            return;
        }
        if self.active_job_for(&watch.username).is_some() {
            return;
        }
        let mut files = Vec::new();
        collect_recordings(&self.watch_folder(&watch), 0, &mut files);
        let mut groups: HashMap<String, (SystemTime, Vec<(PathBuf, u64)>)> = HashMap::new();
        for (path, modified, size) in files {
            let key = path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default();
            let entry = groups.entry(key).or_insert((modified, Vec::new()));
            entry.0 = entry.0.max(modified);
            entry.1.push((path, size));
        }
        let mut groups: Vec<_> = groups.into_values().collect();
        groups.sort_by(|a, b| b.0.cmp(&a.0));
        let cutoff =
            (days > 0).then(|| SystemTime::now() - Duration::from_secs(days as u64 * 86_400));
        let mut removed = 0usize;
        let mut bytes = 0u64;
        for (index, (modified, files)) in groups.iter().enumerate() {
            let too_many = keep > 0 && index >= keep;
            let too_old = cutoff.is_some_and(|cut| *modified < cut);
            if !too_many && !too_old {
                continue;
            }
            for (path, size) in files {
                if fs::remove_file(path).is_ok() {
                    removed += 1;
                    bytes = bytes.saturating_add(*size);
                    let _ = fs::remove_file(health_path(path));
                }
            }
        }
        if removed > 0 {
            self.event(
                EventLevel::Info,
                format!(
                    "{}: removed {} old {}, {} freed.",
                    watch.username,
                    removed,
                    if removed == 1 { "file" } else { "files" },
                    human_size(bytes)
                ),
            );
            self.refresh_totals();
        }
    }

    /// Stop the recordings whose disk is below the Keep free limit.
    fn guard_disk(&mut self) {
        if self.keep_free_gb <= 0.0 {
            return;
        }
        let need = (self.keep_free_gb * 1024.0 * 1024.0 * 1024.0) as u64;
        let mut free: HashMap<PathBuf, Option<u64>> = HashMap::new();
        let mut low: HashMap<PathBuf, (u64, Vec<String>)> = HashMap::new();
        for job in &self.jobs {
            if !job.status.active() || job.status == Status::Stopping {
                continue;
            }
            let space = *free
                .entry(job.out.clone())
                .or_insert_with(|| free_space(&job.out));
            if let Some(bytes) = space.filter(|bytes| *bytes < need) {
                low.entry(job.out.clone())
                    .or_insert((bytes, Vec::new()))
                    .1
                    .push(job.id.clone());
            }
        }
        for (folder, (bytes, ids)) in low {
            for id in &ids {
                self.stop_job(id);
            }
            self.event(
                EventLevel::Warn,
                format!(
                    "Low disk space in {}: {} free, {} stopped (keep {} free).",
                    folder.display(),
                    human_size(bytes),
                    if ids.len() == 1 {
                        "1 recording".to_string()
                    } else {
                        format!("{} recordings", ids.len())
                    },
                    human_size(need)
                ),
            );
        }
    }

    /// Convert `.part` files left by a crashed or killed recorder.
    fn start_part_recovery(&mut self) {
        if self.part_rx.is_some() {
            self.parts_again = true;
            return;
        }
        let mut folders = vec![self.out_path()];
        for watch in &self.watches {
            folders.push(self.watch_base(watch));
        }
        folders.sort();
        folders.dedup();
        let protected: Vec<PathBuf> = self
            .watches
            .iter()
            .filter(|watch| self.active_job_for(&watch.username).is_some())
            .map(|watch| self.watch_folder(watch))
            .collect();
        let (tx, rx) = mpsc::channel();
        self.part_rx = Some(rx);
        std::thread::spawn(move || {
            for folder in folders {
                let mut parts = Vec::new();
                collect_parts(&folder, 0, &protected, &mut parts);
                for path in parts {
                    let _ = tx.send(finish_part(&path, "ffmpeg").message);
                }
            }
        });
    }

    fn drain_part_recovery(&mut self) {
        let mut messages = Vec::new();
        let mut done = false;
        if let Some(rx) = &self.part_rx {
            loop {
                match rx.try_recv() {
                    Ok(text) => messages.push(text),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        done = true;
                        break;
                    }
                }
            }
        }
        for message in messages {
            self.event(EventLevel::Info, message);
        }
        if done {
            self.part_rx = None;
            if self.parts_again {
                self.parts_again = false;
                self.start_part_recovery();
            }
        }
    }

    fn refresh_totals(&mut self) {
        let watch_roots: Vec<(String, PathBuf)> = self
            .watches
            .iter()
            .map(|watch| (watch.username.clone(), self.watch_base(watch)))
            .collect();
        self.watch_totals.clear();
        for (username, base) in watch_roots {
            let folder = base.join(safe_name(&username));
            let mut totals = ModelTotals::default();
            scan_totals(&folder, 0, &mut totals);
            self.watch_totals.insert(username, totals);
        }
    }

    fn load_prefs(&mut self) {
        let Ok(text) = fs::read_to_string(&self.prefs_file) else {
            return;
        };
        let Ok(prefs) = serde_json::from_str::<Prefs>(&text) else {
            return;
        };
        if let Some(quality) = prefs.quality {
            if QUALITIES.contains(&quality.as_str()) {
                self.quality = quality;
            }
        }
        if let Some(out) = prefs.out {
            if !out.is_empty() {
                self.out = out;
            }
        }
        self.mp4 = prefs.mp4.unwrap_or(self.mp4);
        self.keep_ts = prefs
            .keep_ts
            .or_else(|| prefs.delete_ts.map(|delete| !delete))
            .unwrap_or(self.keep_ts);
        self.poll = prefs.poll.unwrap_or(self.poll).clamp(15, 900);
        self.segment = prefs.segment.unwrap_or(self.segment).max(0.0);
        self.max_minutes = prefs.max_minutes.unwrap_or(self.max_minutes).max(0.0);
        self.keep_free_gb = prefs.keep_free.unwrap_or(self.keep_free_gb).max(0.0);
        self.stop_offline = prefs.stop_offline.unwrap_or(true);
        self.dismissed_update = prefs.update_dismissed;
        self.monitoring = prefs.monitoring.unwrap_or(true);
        self.dark = prefs.dark.unwrap_or(false);
        self.activity_open = prefs.activity_open.unwrap_or(true);
    }

    fn save_prefs(&self) {
        let prefs = Prefs {
            quality: Some(self.quality.clone()),
            out: Some(self.out.clone()),
            mp4: Some(self.mp4),
            delete_ts: None,
            keep_ts: Some(self.keep_ts),
            poll: Some(self.poll),
            segment: Some(self.segment),
            max_minutes: Some(self.max_minutes),
            keep_free: Some(self.keep_free_gb),
            monitoring: Some(self.monitoring),
            stop_offline: Some(self.stop_offline),
            dark: Some(self.dark),
            activity_open: Some(self.activity_open),
            update_dismissed: self.dismissed_update.clone(),
        };
        if let Ok(text) = serde_json::to_string_pretty(&prefs) {
            let _ = fs::write(&self.prefs_file, text);
        }
    }

    fn load_watches(&mut self) {
        let Ok(text) = fs::read_to_string(&self.watch_file) else {
            return;
        };
        let Ok(records) = serde_json::from_str::<Vec<WatchRecord>>(&text) else {
            return;
        };
        for record in records {
            let name = record.username.trim();
            if name.is_empty()
                || self
                    .watches
                    .iter()
                    .any(|watch| watch.username.eq_ignore_ascii_case(name))
            {
                continue;
            }
            self.watches.push(Watch {
                username: name.to_string(),
                model_id: record.model_id,
                auto: record.auto,
                live: false,
                status: "unknown".into(),
                note: String::new(),
                cooldown_until: None,
                quality: record.quality.filter(|q| QUALITIES.contains(&q.as_str())),
                max_minutes: record.max_minutes.filter(|m| *m > 0.0),
                keep_files: record.keep_files.filter(|n| *n > 0),
                keep_days: record.keep_days.filter(|n| *n > 0),
                out: record.out.filter(|out| !out.trim().is_empty()),
            });
        }
        self.watches.sort_by(|a, b| {
            a.username
                .to_lowercase()
                .cmp(&b.username.to_lowercase())
        });
        self.selected_watch = self.watches.first().map(|watch| watch.username.clone());
    }

    fn save_watches(&self) {
        let records: Vec<WatchRecord> = self
            .watches
            .iter()
            .map(|watch| WatchRecord {
                username: watch.username.clone(),
                model_id: watch.model_id,
                auto: watch.auto,
                quality: watch.quality.clone(),
                max_minutes: watch.max_minutes,
                keep_files: watch.keep_files,
                keep_days: watch.keep_days,
                out: watch.out.clone(),
            })
            .collect();
        if let Ok(text) = serde_json::to_string_pretty(&records) {
            let _ = fs::write(&self.watch_file, text);
        }
    }

    fn load_history(&mut self) {
        let Ok(text) = fs::read_to_string(&self.history_file) else {
            return;
        };
        if let Ok(events) = serde_json::from_str::<Vec<HistoryEvent>>(&text) {
            self.history = events;
        }
    }

    fn save_history(&self) {
        if let Ok(text) = serde_json::to_string_pretty(&self.history) {
            let _ = fs::write(&self.history_file, text);
        }
    }

    fn record_history(&mut self, model: &str, live: bool) {
        self.history.push(HistoryEvent {
            at_ms: now_ms(),
            model: model.to_string(),
            live,
        });
        if self.history.len() > 500 {
            let drop = self.history.len() - 500;
            self.history.drain(0..drop);
        }
        self.save_history();
    }

    fn load_jobs(&mut self) {
        let Ok(text) = fs::read_to_string(&self.jobs_file) else {
            return;
        };
        let Ok(records) = serde_json::from_str::<Vec<JobRecord>>(&text) else {
            return;
        };
        for record in records {
            let mut status = Status::from_name(&record.status);
            let mut ended = record.ended_ms;
            let alive = pid_alive(record.pid);
            if status.active() && !alive {
                status = Status::Ended;
                ended = Some(now_ms());
            }
            let log_path = self.state.join(format!("{}.log", record.id));
            let stop_path = self.state.join(format!("{}.stop", record.id));
            let tail = read_tail(&log_path, 96 * 1024);
            let tail_len = fs::metadata(&log_path).map(|meta| meta.len()).unwrap_or(0);
            self.jobs.push(Job {
                id: record.id,
                target: record.target,
                quality: record.quality,
                session: Session::new(
                    record.max_minutes,
                    if record.origin_ms > 0 {
                        record.origin_ms
                    } else {
                        record.started_ms
                    },
                ),
                out: PathBuf::from(record.out),
                pid: record.pid,
                started_ms: record.started_ms,
                ended_ms: ended,
                status,
                note: record.note,
                auto: record.auto,
                log_path,
                stop_path,
                child: None,
                tail: tail.lines().map(str::to_string).collect(),
                tail_len,
                stopping_at: None,
                seen_at: Instant::now(),
                restarts: 0,
            });
        }
        self.jobs.sort_by(|a, b| b.started_ms.cmp(&a.started_ms));
        self.prune_jobs();
    }

    fn save_jobs(&self) {
        let records: Vec<JobRecord> = self
            .jobs
            .iter()
            .map(|job| JobRecord {
                id: job.id.clone(),
                target: job.target.clone(),
                quality: job.quality.clone(),
                max_minutes: job.session.limit,
                origin_ms: job.session.origin_ms,
                out: job.out.to_string_lossy().into_owned(),
                pid: job.pid,
                started_ms: job.started_ms,
                ended_ms: job.ended_ms,
                status: job.status.name().into(),
                note: job.note.clone(),
                auto: job.auto,
            })
            .collect();
        if let Ok(text) = serde_json::to_string(&records) {
            let _ = fs::write(&self.jobs_file, text);
        }
    }

    fn prune_jobs(&mut self) {
        if self.jobs.len() <= KEEP_JOBS {
            return;
        }
        let remove_count = self.jobs.len() - KEEP_JOBS;
        let mut ended: Vec<&Job> = self
            .jobs
            .iter()
            .filter(|job| !job.status.active())
            .collect();
        ended.sort_by_key(|job| job.started_ms);
        let remove: HashSet<String> = ended
            .into_iter()
            .take(remove_count)
            .map(|job| job.id.clone())
            .collect();
        let mut paths = Vec::new();
        self.jobs.retain(|job| {
            if remove.contains(&job.id) {
                paths.push((job.log_path.clone(), job.stop_path.clone()));
                false
            } else {
                true
            }
        });
        for (log, stop) in paths {
            let _ = fs::remove_file(log);
            let _ = fs::remove_file(stop);
        }
    }

    fn activity(&mut self, ui: &mut egui::Ui) {
        let pal = self.palette();
        let muted = pal.muted;
        let mut hide = false;
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("ACTIVITY").small().strong().color(muted));
            ui.label(
                RichText::new("live checks, recordings and errors")
                    .small()
                    .color(muted),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .small_button("Hide")
                    .on_hover_text("Hide the activity panel.")
                    .clicked()
                {
                    hide = true;
                }
            });
        });
        ui.add_space(2.0);
        egui::ScrollArea::vertical()
            .id_salt("events")
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.events.is_empty() {
                    ui.label(RichText::new("No activity yet.").color(muted));
                    return;
                }
                for line in &self.events {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("[{}] {}", line.at, line.text))
                                .small()
                                .monospace()
                                .color(line.level.color(pal)),
                        )
                        .wrap(),
                    );
                }
            });
        if hide {
            self.activity_open = false;
            self.save_prefs();
        }
    }
}

impl eframe::App for RecorderApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll();
        self.drain_thumbs(ui.ctx());
        self.handle_close(ui.ctx());
        self.fit_window(ui.ctx());
        let error = self.error.clone();
        let active = self.jobs.iter().filter(|job| job.status.active()).count();
        let pal = self.palette();
        let muted = pal.muted;
        let models_word = if self.watches.len() == 1 {
            "model"
        } else {
            "models"
        };
        let recordings_word = if active == 1 { "recording" } else { "recordings" };

        egui::Panel::top("header").show(ui, |ui| self.header(ui));
        if let Some(update) = self.update.clone() {
            egui::Panel::top("update_notice").show(ui, |ui| {
                ui.add_space(3.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Version {} is available.", update.version))
                            .small()
                            .color(pal.ok),
                    );
                    if ui.small_button("Open release").clicked() {
                        let _ = open::that(&update.url);
                    }
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            if ui
                                .small_button("Dismiss")
                                .on_hover_text("Hide this notice for this version.")
                                .clicked()
                            {
                                self.dismissed_update = Some(update.version.clone());
                                self.update = None;
                                self.save_prefs();
                            }
                        },
                    );
                });
                ui.add_space(3.0);
            });
        }
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.add_space(3.0);
            ui.horizontal(|ui| {
                let (text, color) = if error.is_empty() {
                    ("ready".to_string(), muted)
                } else {
                    (error.clone(), pal.danger)
                };
                ui.label(RichText::new(text).small().color(color));
                ui.with_layout(
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        let next_check = if self.monitoring {
                            if self.poll_rx.is_some() {
                                " · checking...".to_string()
                            } else if let Some(at) = self.next_poll {
                                let seconds = at
                                    .saturating_duration_since(Instant::now())
                                    .as_secs();
                                format!(" · next check in {seconds}s")
                            } else {
                                " · next check soon".to_string()
                            }
                        } else {
                            String::new()
                        };
                        ui.label(
                            RichText::new(format!(
                                "{} {} · {} {} · {} · every {}s{} · quality {}",
                                self.watches.len(),
                                models_word,
                                active,
                                recordings_word,
                                if self.ffmpeg_ready {
                                    "ffmpeg ready"
                                } else {
                                    "ffmpeg missing"
                                },
                                self.poll,
                                next_check,
                                self.quality
                            ))
                            .small()
                            .color(muted),
                        );
                    },
                );
            });
            ui.add_space(3.0);
        });
        if self.activity_open {
            egui::Panel::bottom("activity")
                .resizable(true)
                .default_size(150.0)
                .show(ui, |ui| self.activity(ui));
        } else {
            egui::Panel::bottom("activity_bar").show(ui, |ui| {
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("ACTIVITY · {} events", self.events.len()))
                            .small()
                            .strong()
                            .color(muted),
                    );
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            if ui
                                .small_button("Show")
                                .on_hover_text("Show the activity panel.")
                                .clicked()
                            {
                                self.activity_open = true;
                                self.save_prefs();
                            }
                        },
                    );
                });
                ui.add_space(2.0);
            });
        }
        egui::CentralPanel::default().show(ui, |ui| {
            if self.settings.is_some() {
                self.global_settings(ui);
            } else if self.watch_settings.is_some() {
                self.watch_settings_panel(ui);
            } else if self.library_open {
                self.library_view(ui);
            } else {
                self.models_view(ui);
            }
        });
        ui.ctx().request_repaint_after(Duration::from_millis(600));
    }
}

/// The latest public release, or `None` when offline or on an error.
fn latest_release() -> Option<UpdateInfo> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    runtime.block_on(async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .ok()?;
        let response = client
            .get("https://api.github.com/repos/23lollo/stripchat-recorder/releases/latest")
            .header("User-Agent", "stripchat-recorder")
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let text = response.text().await.ok()?;
        let json: serde_json::Value = serde_json::from_str(&text).ok()?;
        let tag = json.get("tag_name")?.as_str()?;
        let url = json.get("html_url")?.as_str()?;
        Some(UpdateInfo {
            version: tag.trim_start_matches('v').to_string(),
            url: url.to_string(),
        })
    })
}

fn version_parts(text: &str) -> Vec<u32> {
    text.trim_start_matches('v')
        .split('.')
        .map(|part| {
            let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse().unwrap_or(0)
        })
        .collect()
}

fn is_newer(remote: &str, local: &str) -> bool {
    version_parts(remote) > version_parts(local)
}

fn poll_targets(targets: Vec<(String, Option<u64>)>) -> Result<PollResult, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| err.to_string())?;
    runtime.block_on(async move {
        let client = api::client(&Options::default()).map_err(|err| err.to_string())?;
        let mut resolved = Vec::new();
        let mut errors = Vec::new();
        let mut ids = Vec::new();
        for (username, known) in targets {
            let id = match known {
                Some(id) => Some(id),
                None => match api::model_id(&client, &username).await {
                    Ok(id) => {
                        resolved.push((username.clone(), id));
                        Some(id)
                    }
                    Err(err) => {
                        errors.push((username, err.to_string()));
                        None
                    }
                },
            };
            if let Some(id) = id {
                ids.push(id);
            }
        }
        let statuses = api::statuses(&client, &ids)
            .await
            .map_err(|err| err.to_string())?;
        Ok(PollResult {
            resolved,
            statuses,
            errors,
        })
    })
}

fn hit_max(lines: &[String]) -> bool {
    lines.iter().any(|line| line.contains(MAX_MARKER))
}

fn parse_status(lines: &[String]) -> Status {
    for line in lines.iter().rev() {
        let lower = line.to_lowercase();
        if lower.contains("checking again in") {
            return Status::Waiting;
        }
        if lower.contains("recording from segment")
            || lower.contains("segments,")
            || lower.contains("starting a new file")
        {
            return Status::Recording;
        }
    }
    Status::Starting
}

/// Recording is sticky: its progress line scrolls out of the tail on long runs.
fn next_status(current: Status, lines: &[String]) -> Status {
    let next = parse_status(lines);
    if current == Status::Recording && next == Status::Starting {
        current
    } else {
        next
    }
}

fn status_note(lines: &[String]) -> String {
    for line in lines.iter().rev() {
        let lower = line.to_lowercase();
        if lower.contains("checking again in") {
            if lower.contains("advert") {
                return "the model may be live; the CDN served only an advert/preview".into();
            }
            return "the model is offline - checking again".into();
        }
        if lower.contains("warning:") {
            return line
                .split("warning:")
                .nth(1)
                .map(|text| text.trim().to_string())
                .unwrap_or_default();
        }
    }
    String::new()
}

fn style(ctx: &egui::Context, pal: Palette) {
    let mut visuals = if pal.dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    visuals.override_text_color = Some(pal.ink);
    visuals.panel_fill = pal.panel;
    visuals.window_fill = pal.window;
    visuals.extreme_bg_color = pal.field;
    visuals.faint_bg_color = pal.faint;
    visuals.widgets.inactive.bg_fill = pal.inactive;
    visuals.widgets.hovered.bg_fill = pal.hovered;
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, pal.border);
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, pal.border);
    visuals.window_stroke = egui::Stroke::new(1.0, pal.border);
    visuals.selection.bg_fill = ACCENT;
    visuals.selection.stroke = egui::Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.active.bg_fill = ACCENT;
    visuals.hyperlink_color = ACCENT;
    let radius = egui::CornerRadius::same(6);
    visuals.widgets.inactive.corner_radius = radius;
    visuals.widgets.hovered.corner_radius = radius;
    visuals.widgets.active.corner_radius = radius;
    visuals.widgets.noninteractive.corner_radius = radius;
    visuals.menu_corner_radius = egui::CornerRadius::same(10);
    ctx.set_visuals(visuals);
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 7.0);
        style.spacing.button_padding = egui::vec2(10.0, 6.0);
    });
}

fn app_root() -> PathBuf {
    // Launched from the project (or from start_gui.bat, which cds to the
    // script folder): keep state and recordings next to Cargo.toml. A copied
    // build that runs beside its own recordings keeps them in its folder.
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if cwd.join("Cargo.toml").is_file() || cwd.join("recordings").is_dir() {
        return cwd;
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn cli_exe() -> PathBuf {
    let name = if cfg!(windows) {
        "stripchat-recorder.exe"
    } else {
        "stripchat-recorder"
    };
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(name)))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from(name))
}

fn ffmpeg_available() -> bool {
    let mut command = Command::new("ffmpeg");
    command.arg("-version");
    command.stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn other_instance(lock: &Path) -> Option<u32> {
    let text = fs::read_to_string(lock).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let pid = value.get("pid")?.as_u64()? as u32;
    (pid != std::process::id() && pid_alive(pid)).then_some(pid)
}

const THUMB_WIDTH: usize = 128;
const THUMB_HEIGHT: usize = 72;
const TS_PACKET: usize = 188;
const TS_WINDOW: u64 = 2 * 1024 * 1024;

/// Grab one frame with ffmpeg as raw RGBA. Runs in its own thread.
fn make_thumb(video: &Path) -> Option<Vec<u8>> {
    let mut command = Command::new("ffmpeg");
    command
        .args(["-v", "error", "-ss", "2", "-i"])
        .arg(video)
        .args(["-frames:v", "1"])
        .args([
            "-vf",
            "scale=128:72:force_original_aspect_ratio=increase,crop=128:72",
        ])
        .args(["-f", "rawvideo", "-pix_fmt", "rgba", "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let output = command.output().ok()?;
    if output.stdout.len() != THUMB_WIDTH * THUMB_HEIGHT * 4 {
        return None;
    }
    Some(output.stdout)
}

/// One cache file per video path; the header tells if it fits the current file.
fn thumb_name(path: &str) -> String {
    let digest = Sha256::digest(path.as_bytes());
    let hex: String = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{hex}.thumb")
}

fn load_thumb(path: &Path, modified_ms: u64) -> Option<Vec<u8>> {
    let data = fs::read(path).ok()?;
    if data.len() != 8 + THUMB_WIDTH * THUMB_HEIGHT * 4 {
        return None;
    }
    let stamp = u64::from_le_bytes(data[..8].try_into().ok()?);
    if stamp != modified_ms {
        return None;
    }
    Some(data[8..].to_vec())
}

fn save_thumb(path: &Path, modified_ms: u64, rgba: &[u8]) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut data = Vec::with_capacity(8 + rgba.len());
    data.extend_from_slice(&modified_ms.to_le_bytes());
    data.extend_from_slice(rgba);
    let _ = fs::write(path, data);
}

/// Remove cached frames of files that are no longer in the library.
fn prune_thumbs(dir: &Path, entries: &[LibraryEntry]) {
    let Ok(reader) = fs::read_dir(dir) else {
        return;
    };
    let keep: HashSet<String> = entries
        .iter()
        .map(|entry| thumb_name(&entry.path))
        .collect();
    for file in reader.flatten() {
        let name = file.file_name().to_string_lossy().into_owned();
        if name.ends_with(".thumb") && !keep.contains(&name) {
            let _ = fs::remove_file(file.path());
        }
    }
}

/// Keep only the outermost folders, so a file is never scanned twice.
fn scan_roots(mut folders: Vec<PathBuf>) -> Vec<PathBuf> {
    folders.sort_by_key(|path| path.components().count());
    let mut roots: Vec<PathBuf> = Vec::new();
    for folder in folders {
        if !roots.iter().any(|root| folder.starts_with(root)) {
            roots.push(folder);
        }
    }
    roots
}

fn library_entry(path: PathBuf, bytes: u64, modified_ms: u64) -> LibraryEntry {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let model = path
        .parent()
        .and_then(|parent| parent.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let estimate = file_start_ms(&path)
        .filter(|start| modified_ms > *start)
        .map(|start| modified_ms - start)
        .unwrap_or(0);
    let is_mp4 = ext_is(&path, &["mp4", "m4v", "mov"]);
    let is_ts = ext_is(&path, &["ts"]);
    let duration_ms = if is_mp4 {
        mp4_duration_ms(&path)
    } else if is_ts {
        ts_duration_ms(&path)
    } else {
        None
    }
    .unwrap_or(estimate);
    LibraryEntry {
        path: path.to_string_lossy().into_owned(),
        model,
        name,
        bytes,
        modified_ms,
        duration_ms,
        health: read_health(&path),
    }
}

fn ext_is(path: &Path, known: &[&str]) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| known.iter().any(|name| ext.eq_ignore_ascii_case(name)))
}

/// A `.ts` that still has its `.mp4` twin is the same recording.
fn is_ts_twin(path: &Path) -> bool {
    ext_is(path, &["ts"]) && path.with_extension("mp4").is_file()
}

/// Length in milliseconds from the `mvhd` box of an MP4/MOV file.
fn mp4_duration_ms(path: &Path) -> Option<u64> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut offset = 0u64;
    let mut head = [0u8; 16];
    while offset + 8 <= len {
        file.seek(SeekFrom::Start(offset)).ok()?;
        file.read_exact(&mut head[..8]).ok()?;
        let mut size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as u64;
        let kind = [head[4], head[5], head[6], head[7]];
        let mut header = 8u64;
        if size == 1 {
            file.read_exact(&mut head[8..16]).ok()?;
            size = u64::from_be_bytes(head[8..16].try_into().ok()?);
            header = 16;
        } else if size == 0 {
            size = len - offset;
        }
        if size < header {
            return None;
        }
        if kind == *b"moov" {
            let body = usize::try_from(size - header).ok()?;
            if body > 16 * 1024 * 1024 {
                return None;
            }
            let mut data = vec![0u8; body];
            file.read_exact(&mut data).ok()?;
            return mvhd_duration_ms(&data);
        }
        offset = offset.checked_add(size)?;
    }
    None
}

fn mvhd_duration_ms(moov: &[u8]) -> Option<u64> {
    let mut offset = 0usize;
    while offset + 8 <= moov.len() {
        let size = u32::from_be_bytes(moov[offset..offset + 4].try_into().ok()?) as usize;
        let kind = &moov[offset + 4..offset + 8];
        if size < 8 || offset + size > moov.len() {
            return None;
        }
        if kind == b"mvhd" {
            let body = &moov[offset + 8..offset + size];
            let (timescale, duration) = if *body.first()? == 1 {
                (
                    u32::from_be_bytes(body.get(20..24)?.try_into().ok()?) as u64,
                    u64::from_be_bytes(body.get(24..32)?.try_into().ok()?),
                )
            } else {
                (
                    u32::from_be_bytes(body.get(12..16)?.try_into().ok()?) as u64,
                    u32::from_be_bytes(body.get(16..20)?.try_into().ok()?) as u64,
                )
            };
            if timescale == 0 || duration == 0 {
                return None;
            }
            return Some(duration.saturating_mul(1000) / timescale);
        }
        offset += size;
    }
    None
}

/// Length of a transport stream from the PTS of its first and last packets.
fn ts_duration_ms(path: &Path) -> Option<u64> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len < (TS_PACKET * 2) as u64 {
        return None;
    }
    let head = read_window(&mut file, 0, TS_WINDOW.min(len) as usize);
    let mut streams: HashMap<u32, (u32, u64, u64)> = HashMap::new();
    scan_pts(&head, &mut |pts, pid| {
        let entry = streams.entry(pid).or_insert((0, pts, pts));
        entry.0 += 1;
        entry.1 = entry.1.min(pts);
        entry.2 = entry.2.max(pts);
    });
    let (pid, start, mut end) = streams
        .iter()
        .max_by_key(|(_, (count, start, end))| (*count, end - start))
        .map(|(pid, (_, start, end))| (*pid, *start, *end))?;
    if len > TS_WINDOW {
        let tail = read_window(&mut file, len - TS_WINDOW, TS_WINDOW as usize);
        scan_pts(&tail, &mut |pts, packet_pid| {
            if packet_pid == pid {
                end = end.max(pts);
            }
        });
    }
    let delta = end.wrapping_sub(start) & 0x1FFF_FFFF;
    let ms = delta / 90;
    if ms == 0 || ms > 24 * 3600 * 1000 {
        return None;
    }
    Some(ms)
}

fn read_window(file: &mut File, start: u64, len: usize) -> Vec<u8> {
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut data = vec![0u8; len];
    let mut got = 0usize;
    while got < data.len() {
        let Ok(read) = file.read(&mut data[got..]) else {
            break;
        };
        if read == 0 {
            break;
        }
        got += read;
    }
    data.truncate(got);
    data
}

/// Call `visit` for every packet that carries a PTS, in file order.
fn scan_pts(data: &[u8], visit: &mut impl FnMut(u64, u32)) {
    let mut offset = 0usize;
    while offset + TS_PACKET * 2 <= data.len()
        && !(data[offset] == 0x47 && data[offset + TS_PACKET] == 0x47)
    {
        offset += 1;
    }
    while offset + TS_PACKET <= data.len() {
        if data[offset] == 0x47 {
            if let Some((pts, pid)) = packet_pts(&data[offset..offset + TS_PACKET]) {
                visit(pts, pid);
            }
        }
        offset += TS_PACKET;
    }
}

fn packet_pts(packet: &[u8]) -> Option<(u64, u32)> {
    if packet.len() < TS_PACKET || packet[0] != 0x47 || packet[1] & 0x40 == 0 {
        return None;
    }
    let pid = (((packet[1] & 0x1F) as u32) << 8) | packet[2] as u32;
    if pid == 0x1FFF {
        return None;
    }
    let afc = (packet[3] >> 4) & 0x03;
    let mut payload = 4usize;
    if afc & 0x02 != 0 {
        payload = 5 + packet[4] as usize;
    }
    if afc & 0x01 == 0 || payload + 14 > TS_PACKET {
        return None;
    }
    let pes = &packet[payload..];
    if pes[0] != 0 || pes[1] != 0 || pes[2] != 1 || pes[7] & 0x80 == 0 {
        return None;
    }
    let p = &pes[9..14];
    let pts = (((p[0] >> 1) as u64 & 0x07) << 30)
        | ((p[1] as u64) << 22)
        | (((p[2] >> 1) as u64) << 15)
        | ((p[3] as u64) << 7)
        | ((p[4] >> 1) as u64);
    Some((pts, pid))
}

fn library_matches(entry: &LibraryEntry, query: &str) -> bool {
    entry.model.to_lowercase().contains(query) || entry.name.to_lowercase().contains(query)
}

fn library_visible(
    entry: &LibraryEntry,
    query: &str,
    model: Option<&str>,
    cutoff: Option<u64>,
) -> bool {
    if !query.is_empty() && !library_matches(entry, query) {
        return false;
    }
    if let Some(model) = model {
        if !entry.model.eq_ignore_ascii_case(model) {
            return false;
        }
    }
    cutoff.is_none_or(|cut| entry.modified_ms >= cut)
}

fn sort_library(rows: &mut [&LibraryEntry], sort: LibrarySort) {
    use std::cmp::Reverse;
    match sort {
        LibrarySort::Newest => rows.sort_by_key(|entry| Reverse(entry.modified_ms)),
        LibrarySort::Oldest => rows.sort_by_key(|entry| entry.modified_ms),
        LibrarySort::Largest => rows.sort_by_key(|entry| Reverse(entry.bytes)),
        LibrarySort::Smallest => rows.sort_by_key(|entry| entry.bytes),
        LibrarySort::Longest => rows.sort_by_key(|entry| Reverse(entry.duration_ms)),
        LibrarySort::Shortest => rows.sort_by_key(|entry| entry.duration_ms),
        LibrarySort::Name => rows.sort_by_cached_key(|entry| entry.name.to_lowercase()),
    }
}

#[derive(Default, Debug)]
struct DeleteSummary {
    removed: usize,
    bytes: u64,
    failed: usize,
}

/// Move the given files to the Recycle Bin, with their `.ts` or `.mp4` twin.
fn delete_library_files(selected: &[String]) -> (DeleteSummary, HashSet<String>) {
    delete_library_files_with(selected, recycle)
}

fn recycle(path: &Path) -> std::io::Result<()> {
    trash::delete(path)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::Other, err.to_string()))
}

/// The remove step is a parameter so tests do not fill the real Recycle Bin.
fn delete_library_files_with(
    selected: &[String],
    remove: impl Fn(&Path) -> std::io::Result<()>,
) -> (DeleteSummary, HashSet<String>) {
    let mut summary = DeleteSummary::default();
    let mut gone: HashSet<String> = HashSet::new();
    for raw in selected {
        let path = PathBuf::from(raw);
        let mut targets = vec![path.clone()];
        let twin = if ext_is(&path, &["mp4", "m4v", "mov"]) {
            Some(path.with_extension("ts"))
        } else if ext_is(&path, &["ts"]) {
            Some(path.with_extension("mp4"))
        } else {
            None
        };
        if let Some(twin) = twin.filter(|twin| twin.is_file()) {
            targets.push(twin);
        }
        for target in targets {
            let size = fs::metadata(&target).map(|meta| meta.len()).unwrap_or(0);
            match remove(&target) {
                Ok(()) => {
                    summary.removed += 1;
                    summary.bytes = summary.bytes.saturating_add(size);
                    gone.insert(target.to_string_lossy().into_owned());
                    // The sidecar is tiny; send it along so a restore keeps the report.
                    let _ = remove(&health_path(&target));
                }
                Err(_) => summary.failed += 1,
            }
        }
    }
    (summary, gone)
}

fn drop_library_entries(library: &mut Vec<LibraryEntry>, gone: &HashSet<String>) {
    library.retain(|entry| !gone.contains(&entry.path));
}

fn library_models(entries: &[LibraryEntry]) -> Vec<String> {
    let mut models: Vec<String> = entries
        .iter()
        .map(|entry| entry.model.clone())
        .filter(|model| !model.is_empty())
        .collect();
    models.sort_by_key(|model| model.to_lowercase());
    models.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    models
}

fn open_folder(path: &Path) {
    let _ = fs::create_dir_all(path);
    let _ = open::that(path);
}

fn safe_name(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.trim_matches('_').is_empty() {
        "model".into()
    } else {
        cleaned
    }
}

fn scan_totals(dir: &Path, depth: usize, totals: &mut ModelTotals) {
    if depth > 3 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            scan_totals(&path, depth + 1, totals);
            continue;
        }
        let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
            continue;
        };
        let ext = ext.to_lowercase();
        if !MEDIA.contains(&ext.as_str()) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if is_ts_twin(&path) {
            continue;
        }
        let mtime = meta.modified().map(since_ms).unwrap_or(0);
        totals.bytes = totals.bytes.saturating_add(meta.len());
        totals.files += 1;
        if mtime >= totals.last_ms {
            totals.last_ms = mtime;
            totals.last_file = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned());
        }
        if let Some(start) = file_start_ms(&path) {
            if mtime > start {
                totals.seconds = totals.seconds.saturating_add((mtime - start) / 1000);
            }
        }
    }
}

/// Delete old files of a model: keep the newest N recordings, or files newer
/// than X days. A recording is its `.mp4`/`.ts`, grouped by file stem.
fn collect_recordings(dir: &Path, depth: usize, out: &mut Vec<(PathBuf, SystemTime, u64)>) {
    if depth > 3 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            collect_recordings(&path, depth + 1, out);
            continue;
        }
        let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
            continue;
        };
        if !MEDIA.contains(&ext.to_lowercase().as_str()) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        out.push((path, modified, meta.len()));
    }
}

/// Free bytes on the volume that holds the folder, or `None` when unknown.
#[cfg(windows)]
fn free_space(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    extern "system" {
        fn GetDiskFreeSpaceExW(
            directory: *const u16,
            free_bytes: *mut u64,
            total_bytes: *mut u64,
            total_free: *mut u64,
        ) -> i32;
    }
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let (mut free, mut total, mut total_free) = (0u64, 0u64, 0u64);
    let ok = unsafe {
        GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut total_free)
    };
    (ok != 0).then_some(free)
}

#[cfg(not(windows))]
fn free_space(path: &Path) -> Option<u64> {
    let output = Command::new("df").arg("-Pk").arg(path).output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let kb: u64 = text.lines().nth(1)?.split_whitespace().nth(3)?.parse().ok()?;
    Some(kb * 1024)
}

fn file_start_ms(path: &Path) -> Option<u64> {
    let stem = path.file_stem()?.to_str()?;
    let mut parts = stem.rsplit('_');
    let millis: u32 = parts.next()?.parse().ok()?;
    let time = parts.next()?;
    let date = parts.next()?;
    if date.len() != 8 || time.len() != 6 || millis > 999 {
        return None;
    }
    let date = chrono::NaiveDate::parse_from_str(date, "%Y%m%d").ok()?;
    let time = chrono::NaiveTime::parse_from_str(time, "%H%M%S").ok()?;
    let local = date
        .and_time(time)
        .and_local_timezone(chrono::Local)
        .single()?;
    Some((local.timestamp_millis() as u64).saturating_add(millis as u64))
}

fn fmt_minutes(minutes: f64) -> String {
    if minutes.fract().abs() < 0.001 {
        format!("{minutes:.0}")
    } else {
        format!("{minutes:.1}")
    }
}

fn minutes_arg(minutes: f64) -> String {
    let value = (minutes.max(0.0) * 100.0).ceil() / 100.0;
    format!("{value:.2}")
}

fn human_time(seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = seconds % 3600 / 60;
    if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else {
        format!("{minutes}m")
    }
}

fn read_tail(path: &Path, max: u64) -> String {
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    if len > max {
        let _ = file.seek(SeekFrom::Start(len - max));
    }
    let mut bytes = Vec::new();
    let _ = file.read_to_end(&mut bytes);
    String::from_utf8_lossy(&bytes).into_owned()
}

fn refresh_job_tail(job: &mut Job) {
    let tail = read_tail(&job.log_path, 96 * 1024);
    job.tail = tail.lines().map(str::to_string).collect();
    job.tail_len = fs::metadata(&job.log_path)
        .map(|meta| meta.len())
        .unwrap_or(0);
}

fn since_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn now_ms() -> u64 {
    since_ms(SystemTime::now())
}

fn fmt_duration_ms(ms: u64) -> String {
    let total = ms / 1000;
    let hours = total / 3600;
    let minutes = total % 3600 / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m {seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

fn fmt_time(ms: u64) -> String {
    let time = UNIX_EPOCH + Duration::from_millis(ms);
    chrono::DateTime::<chrono::Local>::from(time)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

fn file_count(count: usize) -> String {
    format!("{count} {}", if count == 1 { "file" } else { "files" })
}

fn human_size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if value < 1024.0 || unit == "GB" {
            return if unit == "B" {
                format!("{value:.0} {unit}")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.0;
    }
    format!("{value:.1} GB")
}

#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(
            desired_access: u32,
            inherit_handle: i32,
            process_id: u32,
        ) -> *mut c_void;
        fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    const SYNCHRONIZE: u32 = 0x0010_0000;
    const QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const WAIT_TIMEOUT: u32 = 0x102;

    unsafe {
        let handle = OpenProcess(SYNCHRONIZE | QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let state = WaitForSingleObject(handle, 0);
        CloseHandle(handle);
        state == WAIT_TIMEOUT
    }
}

#[cfg(not(windows))]
fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn target_key(raw: &str) -> String {
    let text = raw.trim().to_lowercase();
    if text.is_empty() {
        return String::new();
    }
    let without_scheme = text.split_once("://").map(|(_, rest)| rest).unwrap_or(&text);
    let host_end = without_scheme.find('/').unwrap_or(without_scheme.len());
    let host = &without_scheme[..host_end];
    if host.contains("stripchat") || host.contains("strpst") {
        let path = &without_scheme[host_end..];
        if let Some(name) = path.split(['/', '?', '#']).find(|part| !part.is_empty()) {
            let name = name.trim_start_matches(|ch| ch == '@' || ch == '!');
            return format!("user:{name}");
        }
    }
    if text.starts_with("http://") || text.starts_with("https://") || text.ends_with(".m3u8") {
        return format!("url:{text}");
    }
    format!("user:{}", text.trim_start_matches('@'))
}

#[cfg(test)]
mod tests {
    use super::{
        file_start_ms, fmt_minutes, hit_max, human_time, is_newer, library_entry, library_matches,
        library_models, library_visible, minutes_arg, safe_name, scan_roots, sort_library, target_key,
        LibraryDate, LibraryEntry, LibrarySort, Session,
    };
    use crate::record::{RecordingHealth, MAX_MARKER};
    use chrono::TimeZone;
    use std::path::Path;

    #[test]
    fn reads_a_library_entry_from_the_file_name() {
        let modified = chrono::Local
            .with_ymd_and_hms(2027, 1, 1, 0, 0, 0)
            .unwrap()
            .timestamp_millis() as u64;
        let entry = library_entry(
            std::path::PathBuf::from("recordings\\alice\\alice_20261210_100000_000.mp4"),
            2_000_000,
            modified,
        );
        assert_eq!(entry.model, "alice");
        assert_eq!(entry.name, "alice_20261210_100000_000.mp4");
        assert!(entry.duration_ms > 0);
    }

    fn ts_packet(pid: u16, pts: u64) -> [u8; 188] {
        let mut packet = [0xFFu8; 188];
        packet[0] = 0x47;
        packet[1] = 0x40 | ((pid >> 8) as u8 & 0x1F);
        packet[2] = pid as u8;
        packet[3] = 0x10;
        let pes = &mut packet[4..];
        pes[0] = 0;
        pes[1] = 0;
        pes[2] = 1;
        pes[3] = 0xE0;
        pes[4] = 0;
        pes[5] = 0;
        pes[6] = 0x80;
        pes[7] = 0x80;
        pes[8] = 5;
        pes[9] = 0x21 | (((pts >> 30) as u8 & 0x07) << 1);
        pes[10] = (pts >> 22) as u8;
        pes[11] = (((pts >> 15) as u8) << 1) | 1;
        pes[12] = (pts >> 7) as u8;
        pes[13] = ((pts as u8) << 1) | 1;
        packet
    }

    #[test]
    fn caches_a_thumbnail_and_drops_it_when_the_file_changes() {
        let dir = std::env::temp_dir().join(format!("stripchat-thumb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp folder");
        let cache = dir.join("a.thumb");
        let mut rgba = vec![0u8; super::THUMB_WIDTH * super::THUMB_HEIGHT * 4];
        rgba[0] = 7;
        super::save_thumb(&cache, 111, &rgba);
        assert_eq!(super::load_thumb(&cache, 111), Some(rgba));
        assert_eq!(super::load_thumb(&cache, 222), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn sample_entry(name: &str, model: &str, bytes: u64, modified_ms: u64, duration_ms: u64) -> LibraryEntry {
        LibraryEntry {
            path: format!("recordings/{model}/{name}"),
            model: model.into(),
            name: name.into(),
            bytes,
            modified_ms,
            duration_ms,
            health: RecordingHealth::default(),
        }
    }

    #[test]
    fn deletes_the_file_the_ts_twin_and_the_index_entry() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "stripchat-delete-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp folder");
        let mp4 = dir.join("rec_1.mp4");
        let ts = dir.join("rec_1.ts");
        let other = dir.join("rec_2.mp4");
        std::fs::write(&mp4, b"mp4-data").expect("write mp4");
        std::fs::write(&ts, b"ts").expect("write ts");
        std::fs::write(&other, b"other").expect("write other");
        let mut first = sample_entry("rec_1.mp4", "alice", 0, 1, 0);
        first.path = mp4.to_string_lossy().into_owned();
        let mut second = sample_entry("rec_2.mp4", "bob", 0, 2, 0);
        second.path = other.to_string_lossy().into_owned();
        let mut library = vec![first, second];

        let selected = vec![mp4.to_string_lossy().into_owned()];
        let (summary, gone) =
            super::delete_library_files_with(&selected, |path| std::fs::remove_file(path));
        super::drop_library_entries(&mut library, &gone);

        assert!(!mp4.exists(), "the mp4 is gone");
        assert!(!ts.exists(), "the ts twin is gone");
        assert!(other.exists(), "the other file stays");
        assert_eq!(summary.removed, 2);
        assert_eq!(summary.bytes, 10);
        assert_eq!(summary.failed, 0);
        assert_eq!(library.len(), 1);
        assert_eq!(library[0].path, other.to_string_lossy().into_owned());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deletes_the_mp4_twin_of_a_selected_ts() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "stripchat-delete-ts-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp folder");
        let ts = dir.join("rec.ts");
        let mp4 = dir.join("rec.mp4");
        std::fs::write(&ts, b"ts").expect("write ts");
        std::fs::write(&mp4, b"mp4").expect("write mp4");
        let selected = vec![ts.to_string_lossy().into_owned()];
        let (summary, gone) =
            super::delete_library_files_with(&selected, |path| std::fs::remove_file(path));
        assert!(!ts.exists(), "the ts is gone");
        assert!(!mp4.exists(), "the mp4 twin is gone");
        assert_eq!(summary.removed, 2);
        assert_eq!(summary.failed, 0);
        assert_eq!(gone.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deletes_the_health_sidecar_with_the_recording() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "stripchat-delete-health-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp folder");
        let mp4 = dir.join("rec.mp4");
        let sidecar = dir.join("rec.health.json");
        std::fs::write(&mp4, b"mp4").expect("write mp4");
        std::fs::write(&sidecar, br#"{"missed_segments":2}"#).expect("write health");
        let selected = vec![mp4.to_string_lossy().into_owned()];
        let (summary, _) =
            super::delete_library_files_with(&selected, |path| std::fs::remove_file(path));
        assert_eq!(summary.removed, 1);
        assert!(!mp4.exists(), "the mp4 is gone");
        assert!(!sidecar.exists(), "the health sidecar is gone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn marks_a_recording_with_gaps_from_its_health_sidecar() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "stripchat-health-entry-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp folder");
        let mp4 = dir.join("alice_20261210_100000_000.mp4");
        std::fs::write(&mp4, b"x").expect("write mp4");
        std::fs::write(
            dir.join("alice_20261210_100000_000.health.json"),
            br#"{"missed_segments":2,"failed_segments":5}"#,
        )
        .expect("write health");
        let entry = library_entry(mp4, 1, super::now_ms());
        assert_eq!(entry.health.missed_segments, 2);
        assert_eq!(entry.health.failed_segments, 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn filters_the_library_by_model_date_and_query() {
        let a = sample_entry("a.mp4", "alice", 10, 1_000, 500);
        let b = sample_entry("b.mp4", "bob", 30, 3_000, 100);
        let c = sample_entry("c.mp4", "alice", 20, 2_000, 900);
        let entries = [a, b, c];
        let alice: Vec<&LibraryEntry> = entries
            .iter()
            .filter(|entry| library_visible(entry, "", Some("alice"), None))
            .collect();
        assert_eq!(alice.len(), 2);
        let upper: Vec<&LibraryEntry> = entries
            .iter()
            .filter(|entry| library_visible(entry, "", Some("ALICE"), None))
            .collect();
        assert_eq!(upper.len(), 2);
        assert!(library_visible(&entries[0], "a.mp4", None, None));
        assert!(library_visible(&entries[0], "", None, Some(1_000)));
        assert!(!library_visible(&entries[0], "", None, Some(1_001)));
        assert_eq!(library_models(&entries), vec!["alice", "bob"]);
        let mixed = [
            sample_entry("x.mp4", "Alice", 1, 1, 1),
            sample_entry("y.mp4", "alice", 1, 1, 1),
            sample_entry("z.mp4", "bob", 1, 1, 1),
        ];
        assert_eq!(library_models(&mixed), vec!["Alice", "bob"]);
    }

    #[test]
    fn cuts_the_library_by_date() {
        let now = chrono::Local
            .with_ymd_and_hms(2027, 1, 10, 12, 0, 0)
            .unwrap()
            .timestamp_millis() as u64;
        assert_eq!(LibraryDate::Any.cutoff(now), None);
        let today = LibraryDate::Today.cutoff(now).expect("today cutoff");
        assert!(today <= now);
        assert!(today > now - 86_400_000);
        assert_eq!(LibraryDate::Week.cutoff(now), Some(now - 7 * 86_400_000));
        assert_eq!(LibraryDate::Month.cutoff(now), Some(now - 30 * 86_400_000));
        assert_eq!(LibraryDate::Year.cutoff(now), Some(now - 365 * 86_400_000));
    }

    #[test]
    fn treats_a_ts_with_an_mp4_twin_as_the_same_recording() {
        let dir = std::env::temp_dir().join(format!("stripchat-twin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp folder");
        let ts = dir.join("a.ts");
        std::fs::write(&ts, b"ts").expect("write ts");
        assert!(!super::is_ts_twin(&ts));
        std::fs::write(dir.join("a.mp4"), b"mp4").expect("write mp4");
        assert!(super::is_ts_twin(&ts));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn reports_a_file_that_cannot_be_deleted() {
        use std::os::windows::fs::OpenOptionsExt;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "stripchat-locked-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp folder");
        let path = dir.join("locked.mp4");
        std::fs::write(&path, b"data").expect("write mp4");
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .expect("open mp4");
        let selected = vec![path.to_string_lossy().into_owned()];
        let (summary, gone) =
            super::delete_library_files_with(&selected, |path| std::fs::remove_file(path));
        assert_eq!(summary.removed, 0);
        assert_eq!(summary.failed, 1);
        assert!(gone.is_empty());
        assert!(path.exists());
        drop(handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "moves a temp file into the real Recycle Bin"]
    fn moves_a_temp_file_to_the_recycle_bin() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "stripchat-recycle-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp folder");
        let path = dir.join(format!("stripchat-recycle-check-{stamp}.mp4"));
        std::fs::write(&path, b"data").expect("write mp4");
        let selected = vec![path.to_string_lossy().into_owned()];
        let (summary, _) = super::delete_library_files(&selected);
        assert_eq!(summary.removed, 1);
        assert_eq!(summary.failed, 0);
        assert!(!path.exists(), "the file left the folder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sorts_the_library() {
        let a = sample_entry("a.mp4", "alice", 10, 1_000, 500);
        let b = sample_entry("b.mp4", "bob", 30, 3_000, 100);
        let c = sample_entry("c.mp4", "alice", 20, 2_000, 900);
        let entries = [a, b, c];
        let names = |sort: LibrarySort| {
            let mut rows: Vec<&LibraryEntry> = entries.iter().collect();
            sort_library(&mut rows, sort);
            rows.iter().map(|entry| entry.name.clone()).collect::<Vec<_>>()
        };
        assert_eq!(names(LibrarySort::Newest), vec!["b.mp4", "c.mp4", "a.mp4"]);
        assert_eq!(names(LibrarySort::Oldest), vec!["a.mp4", "c.mp4", "b.mp4"]);
        assert_eq!(names(LibrarySort::Largest), vec!["b.mp4", "c.mp4", "a.mp4"]);
        assert_eq!(names(LibrarySort::Smallest), vec!["a.mp4", "c.mp4", "b.mp4"]);
        assert_eq!(names(LibrarySort::Longest), vec!["c.mp4", "a.mp4", "b.mp4"]);
        assert_eq!(names(LibrarySort::Shortest), vec!["b.mp4", "a.mp4", "c.mp4"]);
        assert_eq!(names(LibrarySort::Name), vec!["a.mp4", "b.mp4", "c.mp4"]);
    }

    #[test]
    fn prunes_thumbnails_of_missing_files() {
        let dir = std::env::temp_dir().join(format!("stripchat-prune-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp folder");
        let entry = super::library_entry(
            std::path::PathBuf::from("recordings/alice/a.mp4"),
            1,
            2,
        );
        let keep = super::thumb_name(&entry.path);
        std::fs::write(dir.join(&keep), b"x").expect("write keep");
        std::fs::write(dir.join("old.thumb"), b"x").expect("write old");
        super::prune_thumbs(&dir, &[entry]);
        assert!(dir.join(&keep).exists());
        assert!(!dir.join("old.thumb").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_the_ts_duration_instead_of_the_mtime_estimate() {
        let dir = std::env::temp_dir().join(format!("stripchat-ts-rec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp folder");
        let path = dir.join("alice_20200101_000000_000.ts");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&ts_packet(256, 0));
        bytes.extend_from_slice(&ts_packet(256, 90_000));
        std::fs::write(&path, &bytes).expect("write ts");
        let entry = super::library_entry(path, bytes.len() as u64, super::now_ms());
        assert_eq!(entry.duration_ms, 1000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_the_duration_from_ts_packets() {
        let dir = std::env::temp_dir().join(format!("stripchat-ts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp folder");
        let path = dir.join("a.ts");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&ts_packet(256, 0));
        bytes.extend_from_slice(&ts_packet(256, 90_000));
        std::fs::write(&path, &bytes).expect("write ts");
        assert_eq!(super::ts_duration_ms(&path), Some(1000));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_the_duration_from_mvhd() {
        let dir = std::env::temp_dir().join(format!("stripchat-mvhd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp folder");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&24u32.to_be_bytes());
        bytes.extend_from_slice(b"ftyp");
        bytes.extend_from_slice(b"isom\0\0\0\0isommp42");
        let mut body = vec![0u8; 100];
        body[12..16].copy_from_slice(&1000u32.to_be_bytes());
        body[16..20].copy_from_slice(&5000u32.to_be_bytes());
        bytes.extend_from_slice(&((8 + 8 + body.len()) as u32).to_be_bytes());
        bytes.extend_from_slice(b"moov");
        bytes.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
        bytes.extend_from_slice(b"mvhd");
        bytes.extend_from_slice(&body);
        let path = dir.join("a.mp4");
        std::fs::write(&path, &bytes).expect("write mp4");
        assert_eq!(super::mp4_duration_ms(&path), Some(5000));
        let plain = dir.join("b.mp4");
        std::fs::write(&plain, b"not an mp4").expect("write junk");
        assert_eq!(super::mp4_duration_ms(&plain), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keeps_the_outer_folders_for_the_library() {
        let roots = scan_roots(vec![
            std::path::PathBuf::from("recordings\\alice"),
            std::path::PathBuf::from("recordings"),
            std::path::PathBuf::from("D:\\media"),
        ]);
        assert_eq!(
            roots,
            vec![
                std::path::PathBuf::from("recordings"),
                std::path::PathBuf::from("D:\\media")
            ]
        );
    }

    #[test]
    fn matches_the_library_search() {
        let entry = library_entry(
            std::path::PathBuf::from("recordings\\alice\\alice_20261210_100000_000.mp4"),
            1,
            2,
        );
        assert!(library_matches(&entry, "ali"));
        assert!(library_matches(&entry, "alice"));
        assert!(!library_matches(&entry, "bob"));
    }

    #[test]
    fn compares_versions() {
        assert!(is_newer("3.1.0", "3.0.0"));
        assert!(is_newer("v3.0.1", "3.0.0"));
        assert!(is_newer("4.0", "3.9.9"));
        assert!(!is_newer("3.0.0", "3.0.0"));
        assert!(!is_newer("2.9.9", "3.0.0"));
    }

    #[test]
    fn counts_the_time_left_in_a_session() {
        let start = 1_000_000u64;
        let session = Session::new(60.0, start);
        assert_eq!(session.remaining(start), 60.0);
        assert_eq!(session.remaining(start + 30 * 60_000), 30.0);
        assert_eq!(session.remaining(start + 61 * 60_000), 0.0);
        assert!(session.expired(start + 61 * 60_000));
        assert!(!session.expired(start + 59 * 60_000));
        let open = Session::new(0.0, start);
        assert_eq!(open.remaining(start + 90 * 60_000), 0.0);
        assert!(!open.expired(start + 90 * 60_000));
    }

    #[test]
    fn normalizes_room_keys() {
        assert_eq!(target_key("SomeModel"), "user:somemodel");
        assert_eq!(
            target_key("https://ita.stripchat.com/SomeModel/profile"),
            "user:somemodel"
        );
        assert_eq!(target_key("@SomeModel"), "user:somemodel");
        assert_eq!(
            target_key("https://stripchat.com/#!SomeModel"),
            "user:somemodel"
        );
        assert!(target_key("https://cdn.example/live.m3u8").starts_with("url:"));
    }

    #[test]
    fn keeps_model_folder_names_safe() {
        assert_eq!(safe_name("SomeModel"), "SomeModel");
        assert_eq!(safe_name("a/b"), "a_b");
    }

    #[test]
    fn parses_recording_start_from_the_file_name() {
        let start = file_start_ms(Path::new("model_20251209_221500_123.mp4"))
            .expect("timestamp in the file name");
        let local = chrono::Local
            .timestamp_millis_opt(start as i64)
            .single()
            .expect("local time");
        assert_eq!(
            local.format("%Y%m%d_%H%M%S_%3f").to_string(),
            "20251209_221500_123"
        );
        assert!(file_start_ms(Path::new("renamed.mp4")).is_none());
    }

    #[test]
    fn formats_recorded_time() {
        assert_eq!(human_time(0), "0m");
        assert_eq!(human_time(125), "2m");
        assert_eq!(human_time(3661), "1h 01m");
    }

    #[test]
    fn formats_minutes_for_the_recorder() {
        assert_eq!(minutes_arg(120.0), "120.00");
        assert_eq!(minutes_arg(0.001), "0.01");
        assert_eq!(fmt_minutes(120.0), "120");
        assert_eq!(fmt_minutes(10.5), "10.5");
    }

    #[test]
    fn finds_the_maximum_time_marker() {
        assert!(hit_max(&[format!(
            "[23:00:00] {MAX_MARKER} (10.0 min) - stopping"
        )]));
        assert!(!hit_max(&["[23:00:00] recording from segment 1".into()]));
    }
}
