use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText, Stroke};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::agent::{self, AgentSettings, AgentTrace};
use crate::execute_fix;
use crate::store::{self, Event};
use crate::tools::{self, ProposedFix, ToolOutcome};
use crate::watchers::{self, PortOwner};

const REFRESH_INTERVAL: Duration = Duration::from_secs(3);
const PORTS: [u16; 4] = [8000, 5432, 80, 443];
const PORT_CARD_WIDTH: f32 = 188.0;

const BG: Color32 = Color32::from_rgb(15, 17, 23);
const PANEL: Color32 = Color32::from_rgb(22, 27, 34);
const CARD: Color32 = Color32::from_rgb(33, 38, 45);
const CODE_BG: Color32 = Color32::from_rgb(13, 17, 23);
const BORDER: Color32 = Color32::from_rgb(48, 54, 61);
const TEXT: Color32 = Color32::from_rgb(230, 237, 243);
const MUTED: Color32 = Color32::from_rgb(139, 148, 158);
const ACCENT: Color32 = Color32::from_rgb(88, 166, 255);
const ACCENT_DARK: Color32 = Color32::from_rgb(31, 111, 235);
const GREEN: Color32 = Color32::from_rgb(63, 185, 80);
const RED: Color32 = Color32::from_rgb(248, 81, 73);
const YELLOW: Color32 = Color32::from_rgb(210, 153, 34);
const PURPLE: Color32 = Color32::from_rgb(188, 140, 255);

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Debug)]
#[serde(default)]
struct Config {
    folder: Option<String>,
    api_key: String,
    api_url: String,
    model: String,
}

fn data_dir() -> PathBuf {
    env::var_os("APPDATA")
        .or_else(|| env::var_os("LOCALAPPDATA"))
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
        .join("Blackbox")
}

fn load_config_from(path: &Path) -> Config {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default()
}

fn save_config_to(path: &Path, cfg: &Config) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    let text = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    fs::write(path, text).map_err(|e| format!("write {}: {e}", path.display()))
}

fn pick_project_folder(current: Option<&str>) -> Option<String> {
    let mut dialog = rfd::FileDialog::new().set_title("Select project folder to watch");
    if let Some(dir) = current.filter(|d| Path::new(d).is_dir()) {
        dialog = dialog.set_directory(dir);
    }
    dialog
        .pick_folder()
        .map(|p| p.to_string_lossy().into_owned())
}

struct PortInfo {
    port: u16,
    owners: Result<Vec<PortOwner>, String>,
}

enum Msg {
    Ports(Vec<PortInfo>),
    Trace(AgentTrace),
    AgentDone(Result<Vec<ProposedFix>, String>),
    WatchError(String),
}

#[derive(Clone, Copy)]
enum LogKind {
    Info,
    Tool,
    Assistant,
    Error,
    Ok,
}

struct LogEntry {
    kind: LogKind,
    text: String,
}

impl LogEntry {
    fn new(kind: LogKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
        }
    }
}

pub fn run_gui() -> Result<(), String> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1240.0, 760.0])
            .with_min_inner_size([900.0, 600.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Blackbox — AI Flight Recorder",
        options,
        Box::new(|cc| Ok(Box::new(GuiApp::new(cc)))),
    )
    .map_err(|e| format!("GUI error: {e}"))
}

struct GuiApp {
    db: Option<Connection>,
    db_path: PathBuf,
    config_path: PathBuf,
    config: Config,
    draft: Config,
    settings_open: bool,
    watch_stop: Option<Arc<AtomicBool>>,
    watch_thread: Option<std::thread::JoinHandle<()>>,
    watch_error: Option<String>,
    db_ok: bool,
    db_status: String,
    events: Vec<Event>,
    event_count: usize,
    selected: Option<i64>,
    diff_title: Option<String>,
    diff_text: Option<String>,
    ports: Vec<PortInfo>,
    complaint: String,
    loading: bool,
    log: Vec<LogEntry>,
    proposals: Vec<ProposedFix>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    last_refresh: Instant,
}

impl GuiApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let ctx = &cc.egui_ctx;

        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = BG;
        visuals.window_fill = PANEL;
        visuals.extreme_bg_color = CODE_BG;
        visuals.faint_bg_color = CARD;
        visuals.override_text_color = Some(TEXT);
        visuals.selection.bg_fill = ACCENT_DARK;

        let mut style = (*ctx.global_style()).clone();
        style.visuals = visuals;
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.text_styles = [
            (
                egui::TextStyle::Heading,
                egui::FontId::new(20.0, egui::FontFamily::Proportional),
            ),
            (
                egui::TextStyle::Body,
                egui::FontId::new(13.5, egui::FontFamily::Proportional),
            ),
            (
                egui::TextStyle::Button,
                egui::FontId::new(13.5, egui::FontFamily::Proportional),
            ),
            (
                egui::TextStyle::Monospace,
                egui::FontId::new(12.5, egui::FontFamily::Monospace),
            ),
            (
                egui::TextStyle::Small,
                egui::FontId::new(11.5, egui::FontFamily::Proportional),
            ),
        ]
        .into();
        ctx.set_theme(egui::ThemePreference::Dark);
        ctx.set_global_style(style);

        let (tx, rx) = mpsc::channel();
        let dir = data_dir();
        let config_path = dir.join("config.json");
        let db_path = dir.join("blackbox.db");
        let config = load_config_from(&config_path);
        let draft = config.clone();
        let mut app = Self {
            db: None,
            db_path,
            config_path,
            config,
            draft,
            settings_open: false,
            watch_stop: None,
            watch_thread: None,
            watch_error: None,
            db_ok: false,
            db_status: String::new(),
            events: Vec::new(),
            event_count: 0,
            selected: None,
            diff_title: None,
            diff_text: None,
            ports: Vec::new(),
            complaint: String::new(),
            loading: false,
            log: Vec::new(),
            proposals: Vec::new(),
            tx,
            rx,
            last_refresh: Instant::now(),
        };
        if let Err(e) = fs::create_dir_all(&dir) {
            app.db_status = format!("DB error: cannot create {}: {e}", dir.display());
        } else {
            match store::open_db_at(&app.db_path) {
                Ok(conn) => {
                    app.db = Some(conn);
                    app.db_ok = true;
                    app.db_status = "DB connected".to_string();
                }
                Err(e) => app.db_status = format!("DB error: {e}"),
            }
        }
        app.refresh();
        spawn_ports_thread(app.tx.clone(), ctx.clone());
        if let Some(folder) = app.config.folder.clone() {
            app.start_watch(ctx, folder);
        }
        app
    }

    fn save_config(&mut self) {
        if let Err(e) = save_config_to(&self.config_path, &self.config) {
            self.log
                .push(LogEntry::new(LogKind::Error, format!("Config error: {e}")));
        }
    }

    fn stop_watch(&mut self) {
        if let Some(stop) = self.watch_stop.take() {
            stop.store(true, Ordering::SeqCst);
        }
        if let Some(handle) = self.watch_thread.take() {
            let _ = handle.join();
        }
    }

    fn start_watch(&mut self, ctx: &egui::Context, folder: String) {
        self.stop_watch();
        self.watch_error = None;
        let path = PathBuf::from(&folder);
        if !path.is_dir() {
            self.watch_error = Some(format!("folder not found: {folder}"));
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let db_path = self.db_path.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        let handle = std::thread::spawn(move || {
            let run = || -> Result<(), String> {
                let conn = store::open_db_at(&db_path).map_err(|e| format!("open blackbox.db: {e}"))?;
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("tokio runtime: {e}"))?;
                rt.block_on(watchers::watch_directory_until(&path, &conn, Some(&flag)))
                    .map_err(|e| e.to_string())
            };
            if let Err(e) = run() {
                let _ = tx.send(Msg::WatchError(e));
                ctx.request_repaint();
            }
        });
        self.watch_stop = Some(stop);
        self.watch_thread = Some(handle);
    }

    fn refresh(&mut self) {
        self.last_refresh = Instant::now();
        let Some(conn) = &self.db else {
            return;
        };
        match store::get_recent_events(conn, store::MAX_EVENT_AGE_MINUTES as u32) {
            Ok(events) => {
                self.event_count = events.len();
                self.events = events;
                self.db_ok = true;
                self.db_status = "DB connected".to_string();
            }
            Err(e) => {
                self.db_ok = false;
                self.db_status = format!("DB error: {e}");
                return;
            }
        }
        match self.selected {
            Some(id) => match self.events.iter().find(|e| e.id == id).cloned() {
                Some(ev) => self.load_diff(&ev),
                None => {
                    self.selected = None;
                    self.diff_title = None;
                    self.diff_text = None;
                }
            },
            None => {}
        }
    }

    fn load_diff(&mut self, ev: &Event) {
        self.selected = Some(ev.id);
        let Some(path) = ev.file_path.clone() else {
            self.diff_title = None;
            self.diff_text = None;
            return;
        };
        self.diff_title = Some(path.clone());
        if ev.prev_snapshot.is_none() {
            self.diff_text = Some(
                "No previous snapshot was captured for this event, so there is no diff yet."
                    .to_string(),
            );
            return;
        }
        let Some(conn) = &self.db else {
            self.diff_text = Some("blackbox.db is not available.".to_string());
            return;
        };
        let args = serde_json::json!({ "path": path });
        self.diff_text = Some(match tools::execute_tool("get_file_diff", &args, conn) {
            Ok(ToolOutcome::Text(text)) => text,
            Ok(ToolOutcome::Proposal(_)) => "Unexpected proposal from get_file_diff.".to_string(),
            Err(e) => format!("Could not build diff: {e}"),
        });
    }

    fn pump(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Ports(ports) => self.ports = ports,
                Msg::Trace(AgentTrace::Assistant(text)) => {
                    let text = text.trim().to_string();
                    if !text.is_empty() {
                        self.log.push(LogEntry::new(LogKind::Assistant, text));
                    }
                }
                Msg::Trace(AgentTrace::ToolCall { name, args }) => {
                    self.log.push(LogEntry::new(
                        LogKind::Tool,
                        format!("[tool] {name}({args})"),
                    ));
                }
                Msg::AgentDone(Ok(fixes)) => {
                    self.loading = false;
                    if fixes.is_empty() {
                        self.log.push(LogEntry::new(
                            LogKind::Info,
                            "AI agent did not propose a fix.",
                        ));
                    } else {
                        self.log.push(LogEntry::new(
                            LogKind::Info,
                            format!(
                                "{} fix(es) proposed — waiting for your decision.",
                                fixes.len()
                            ),
                        ));
                        self.proposals = fixes;
                    }
                }
                Msg::AgentDone(Err(e)) => {
                    self.loading = false;
                    self.log
                        .push(LogEntry::new(LogKind::Error, format!("Agent error: {e}")));
                }
                Msg::WatchError(e) => {
                    self.watch_error = Some(e);
                }
            }
        }
    }

    fn start_diagnose(&mut self, ctx: &egui::Context) {
        let complaint = self.complaint.trim().to_string();
        if complaint.is_empty() || self.loading {
            return;
        }
        let settings = match AgentSettings::from_parts(
            Some(&self.config.api_key),
            Some(&self.config.api_url),
            Some(&self.config.model),
        ) {
            Ok(settings) => settings,
            Err(e) => {
                self.log.clear();
                self.proposals.clear();
                self.log.push(LogEntry::new(LogKind::Error, e));
                return;
            }
        };
        self.loading = true;
        self.log.clear();
        self.proposals.clear();
        self.log
            .push(LogEntry::new(LogKind::Info, format!("Investigating: {complaint}")));

        let tx = self.tx.clone();
        let ctx = ctx.clone();
        let db_path = self.db_path.clone();
        std::thread::spawn(move || {
            let result = (|| -> Result<Vec<ProposedFix>, String> {
                let conn =
                    store::open_db_at(&db_path).map_err(|e| format!("open blackbox.db: {e}"))?;
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("tokio runtime: {e}"))?;
                rt.block_on(agent::diagnose_with_settings(
                    &complaint,
                    &conn,
                    &settings,
                    |event| {
                        let _ = tx.send(Msg::Trace(event));
                        ctx.request_repaint();
                    },
                ))
            })();
            let _ = tx.send(Msg::AgentDone(result));
            ctx.request_repaint();
        });
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.settings_open {
            return;
        }
        let mut open = true;
        let mut save = false;
        let mut cancel = false;
        egui::Window::new("Settings")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.set_width(420.0);
                ui.label(RichText::new("AI provider").strong().color(TEXT));
                ui.label(RichText::new("API_KEY").size(12.0).color(MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut self.draft.api_key)
                        .password(true)
                        .desired_width(f32::INFINITY)
                        .hint_text("sk-or-..."),
                );
                ui.label(RichText::new("API_URL").size(12.0).color(MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut self.draft.api_url)
                        .desired_width(f32::INFINITY)
                        .hint_text("https://openrouter.ai/api/v1/chat/completions"),
                );
                ui.label(RichText::new("MODEL").size(12.0).color(MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut self.draft.model)
                        .desired_width(f32::INFINITY)
                        .hint_text("openai/gpt-4o-mini"),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Priority: Settings > environment (.env). Empty fields fall back to env/default.",
                    )
                    .size(11.0)
                    .color(MUTED),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Save").strong().color(TEXT))
                                .fill(ACCENT_DARK),
                        )
                        .clicked()
                    {
                        save = true;
                    }
                    if ui
                        .add(egui::Button::new(RichText::new("Cancel").color(TEXT)).fill(CARD))
                        .clicked()
                    {
                        cancel = true;
                    }
                });
            });
        if save {
            self.config = self.draft.clone();
            self.save_config();
            self.settings_open = false;
        } else if cancel || !open {
            self.settings_open = false;
        }
    }

    fn resolve_fix(&mut self, index: usize, approve: bool) {
        if index >= self.proposals.len() {
            return;
        }
        if !approve {
            let fix = self.proposals.remove(index);
            self.log.push(LogEntry::new(
                LogKind::Info,
                format!("Rejected {} -> {}.", fix.action_type, fix.target),
            ));
            return;
        }
        let fix = self.proposals[index].clone();
        let result = match &self.db {
            Some(conn) => execute_fix(&fix, conn),
            None => Err("blackbox.db is not available".to_string()),
        };
        self.proposals.remove(index);
        match result {
            Ok(message) => {
                self.log.push(LogEntry::new(
                    LogKind::Ok,
                    format!("Executed {}: {message}", fix.action_type),
                ));
                self.refresh();
            }
            Err(e) => self.log.push(LogEntry::new(
                LogKind::Error,
                format!("Failed to execute {}: {e}", fix.action_type),
            )),
        }
    }
}

impl Drop for GuiApp {
    fn drop(&mut self) {
        self.stop_watch();
    }
}

fn spawn_ports_thread(tx: Sender<Msg>, ctx: egui::Context) {
    std::thread::spawn(move || loop {
        let ports = PORTS
            .iter()
            .map(|&port| PortInfo {
                port,
                owners: watchers::check_port_owner(port),
            })
            .collect();
        if tx.send(Msg::Ports(ports)).is_err() {
            break;
        }
        ctx.request_repaint();
        std::thread::sleep(REFRESH_INTERVAL);
    });
}

fn fmt_time(ts: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|_| ts.to_string())
}

fn diff_line_color(line: &str) -> Color32 {
    if line.starts_with("+++") || line.starts_with("---") {
        MUTED
    } else if line.starts_with('+') {
        GREEN
    } else if line.starts_with('-') {
        RED
    } else if line.starts_with("@@") {
        ACCENT
    } else {
        TEXT
    }
}

fn panel_frame(fill: Color32) -> egui::Frame {
    egui::Frame::NONE
        .fill(fill)
        .inner_margin(egui::Margin::same(12))
}

fn port_card(ui: &mut egui::Ui, info: &PortInfo) {
    let (pill, pill_color) = match &info.owners {
        Ok(owners) if owners.is_empty() => ("FREE", GREEN),
        Ok(_) => ("IN USE", YELLOW),
        Err(_) => ("ERROR", RED),
    };
    egui::Frame::NONE
        .fill(CARD)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(8)
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(PORT_CARD_WIDTH - 20.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(info.port.to_string())
                        .strong()
                        .size(18.0)
                        .color(TEXT),
                );
                ui.label(RichText::new("port").size(11.0).color(MUTED));
                let bg = Color32::from_rgba_unmultiplied(
                    pill_color.r(),
                    pill_color.g(),
                    pill_color.b(),
                    32,
                );
                egui::Frame::NONE
                    .fill(bg)
                    .corner_radius(6)
                    .inner_margin(egui::Margin::symmetric(6, 2))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(pill)
                                .strong()
                                .size(10.0)
                                .color(pill_color),
                        );
                    });
            });
            match &info.owners {
                Ok(owners) if owners.is_empty() => {
                    ui.label(RichText::new("no process listening").size(11.0).color(MUTED));
                }
                Ok(owners) => {
                    for o in owners {
                        ui.label(
                            RichText::new(format!("{}  PID {}", o.name, o.pid))
                                .monospace()
                                .size(12.0)
                                .color(TEXT),
                        );
                    }
                }
                Err(e) => {
                    ui.label(RichText::new(e).size(11.0).color(RED));
                }
            }
        });
}

impl eframe::App for GuiApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.pump();

        if self.last_refresh.elapsed() >= REFRESH_INTERVAL {
            self.refresh();
        }
        if self.loading {
            ctx.request_repaint();
        }
        ctx.request_repaint_after(REFRESH_INTERVAL);

        let mut refresh_clicked = false;
        let mut settings_clicked = false;
        egui::Panel::top("top_bar")
            .frame(panel_frame(PANEL))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Blackbox — AI Flight Recorder")
                            .strong()
                            .size(18.0)
                            .color(TEXT),
                    );
                    ui.add_space(6.0);
                    egui::Frame::NONE
                        .fill(CARD)
                        .corner_radius(10)
                        .inner_margin(egui::Margin::symmetric(8, 3))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(format!("{} events · last 60 min", self.event_count))
                                    .strong()
                                    .size(12.0)
                                    .color(ACCENT),
                            );
                        });
                    let db_color = if self.db_ok { GREEN } else { RED };
                    egui::Frame::NONE
                        .fill(CARD)
                        .corner_radius(10)
                        .stroke(Stroke::new(1.0, db_color))
                        .inner_margin(egui::Margin::symmetric(8, 3))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let (rect, _) = ui.allocate_exact_size(
                                    egui::vec2(9.0, 9.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter()
                                    .circle_filled(rect.center(), 4.0, db_color);
                                ui.label(
                                    RichText::new(&self.db_status)
                                        .size(12.0)
                                        .color(db_color),
                                );
                            });
                        });
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            if ui
                                .add(
                                    egui::Button::new(RichText::new("Refresh").color(TEXT))
                                        .fill(CARD),
                                )
                                .clicked()
                            {
                                refresh_clicked = true;
                            }
                            if ui
                                .add(
                                    egui::Button::new(RichText::new("Settings").color(TEXT))
                                        .fill(CARD),
                                )
                                .clicked()
                            {
                                settings_clicked = true;
                            }
                        },
                    );
                });
            });
        if refresh_clicked {
            self.refresh();
            ctx.request_repaint();
        }
        if settings_clicked {
            self.draft = self.config.clone();
            self.settings_open = true;
        }

        let mut clicked_event: Option<Event> = None;
        let mut picked_folder: Option<String> = None;
        egui::Panel::left("timeline")
            .resizable(true)
            .default_size(340.0)
            .min_size(240.0)
            .frame(panel_frame(PANEL))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("Watched Folder")
                        .strong()
                        .size(15.0)
                        .color(TEXT),
                );
                match &self.config.folder {
                    Some(folder) => {
                        ui.add(
                            egui::Label::new(
                                RichText::new(folder).monospace().size(12.0).color(TEXT),
                            )
                            .extend(),
                        );
                    }
                    None => {
                        ui.label(
                            RichText::new("No folder selected yet.")
                                .size(12.0)
                                .color(MUTED),
                        );
                    }
                }
                if ui
                    .add(egui::Button::new(RichText::new("Select Folder...").color(TEXT)).fill(CARD))
                    .clicked()
                {
                    picked_folder = pick_project_folder(self.config.folder.as_deref());
                }
                let actively_watching = self
                    .watch_thread
                    .as_ref()
                    .is_some_and(|h| !h.is_finished());
                if let Some(err) = &self.watch_error {
                    ui.label(
                        RichText::new(format!("Watcher error: {err}"))
                            .size(12.0)
                            .color(RED),
                    );
                } else if actively_watching {
                    if let Some(folder) = &self.config.folder {
                        ui.label(
                            RichText::new(format!("● Watching: {folder}"))
                                .strong()
                                .size(12.0)
                                .color(GREEN),
                        );
                    }
                } else {
                    ui.label(RichText::new("● Idle").size(12.0).color(MUTED));
                }
                ui.add_space(6.0);
                ui.separator();
                ui.label(
                    RichText::new("Timeline Events")
                        .strong()
                        .size(15.0)
                        .color(TEXT),
                );
                ui.label(
                    RichText::new("Auto-refresh every 3s · newest first")
                        .size(11.0)
                        .color(MUTED),
                );
                ui.add_space(4.0);
                if self.events.is_empty() {
                    ui.label(
                        RichText::new("No events in the last 60 minutes.")
                            .size(12.0)
                            .color(MUTED),
                    );
                }
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for e in self.events.iter().rev() {
                            let selected = self.selected == Some(e.id);
                            let label = format!(
                                "{}  [{}]\n{}",
                                fmt_time(&e.timestamp),
                                e.category,
                                e.detail
                            );
                            if e.file_path.is_some() {
                                let resp = ui.selectable_label(
                                    selected,
                                    RichText::new(label).monospace().size(12.0).color(TEXT),
                                );
                                if resp.clicked() {
                                    clicked_event = Some(e.clone());
                                }
                            } else {
                                ui.label(
                                    RichText::new(label).monospace().size(12.0).color(MUTED),
                                );
                            }
                            ui.add_space(2.0);
                        }
                    });
            });
        if let Some(ev) = clicked_event {
            self.load_diff(&ev);
        }
        if let Some(folder) = picked_folder {
            self.config.folder = Some(folder.clone());
            self.save_config();
            self.start_watch(&ctx, folder);
            ctx.request_repaint();
        }

        let mut wants_diagnose = false;
        let mut decision: Option<(bool, usize)> = None;
        egui::Panel::bottom("diagnose_panel")
            .resizable(true)
            .default_size(300.0)
            .min_size(170.0)
            .frame(panel_frame(PANEL))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("AI Diagnose")
                            .strong()
                            .size(15.0)
                            .color(TEXT),
                    );
                    if self.loading {
                        ui.spinner();
                        ui.label(
                            RichText::new("AI sedang menganalisis...")
                                .size(12.0)
                                .color(ACCENT),
                        );
                    }
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let button_width = 110.0;
                    let input_width = (ui.available_width() - button_width - 8.0).max(120.0);
                    let input = ui.add(
                        egui::TextEdit::singleline(&mut self.complaint)
                            .hint_text(
                                "Ketik keluhan error, mis. \"port 8000 bentrok saat menjalankan laravel\"",
                            )
                            .desired_width(input_width),
                    );
                    let entered =
                        input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let can_run = !self.loading && !self.complaint.trim().is_empty();
                    let btn = ui.add_enabled(
                        can_run,
                        egui::Button::new(RichText::new("Diagnose").strong().color(TEXT))
                            .fill(ACCENT_DARK),
                    );
                    if can_run && (btn.clicked() || entered) {
                        wants_diagnose = true;
                    }
                });
                ui.add_space(8.0);

                if let Some(fix) = self.proposals.first().cloned() {
                    let risk_color = match fix.risk_level.as_str() {
                        "LOW" => GREEN,
                        "MEDIUM" => YELLOW,
                        _ => RED,
                    };
                    egui::Frame::NONE
                        .fill(CARD)
                        .stroke(Stroke::new(1.0, risk_color))
                        .corner_radius(8)
                        .inner_margin(egui::Margin::same(10))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("PROPOSED FIX")
                                        .strong()
                                        .size(13.0)
                                        .color(PURPLE),
                                );
                                ui.label(
                                    RichText::new(format!("risk: {}", fix.risk_level))
                                        .strong()
                                        .size(11.0)
                                        .color(risk_color),
                                );
                            });
                            ui.label(
                                RichText::new(format!("action_type : {}", fix.action_type))
                                    .monospace()
                                    .size(12.0)
                                    .color(TEXT),
                            );
                            ui.label(
                                RichText::new(format!("target      : {}", fix.target))
                                    .monospace()
                                    .size(12.0)
                                    .color(TEXT),
                            );
                            ui.label(
                                RichText::new(format!("risk_level  : {}", fix.risk_level))
                                    .monospace()
                                    .size(12.0)
                                    .color(risk_color),
                            );
                            ui.label(
                                RichText::new(format!("reason      : {}", fix.reason))
                                    .size(12.0)
                                    .color(TEXT),
                            );
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                let text_color = if fix.risk_level == "HIGH" {
                                    Color32::WHITE
                                } else {
                                    Color32::from_rgb(10, 14, 10)
                                };
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("Approve & Execute")
                                                .strong()
                                                .color(text_color),
                                        )
                                        .fill(risk_color),
                                    )
                                    .clicked()
                                {
                                    decision = Some((true, 0));
                                }
                                if ui
                                    .add(
                                        egui::Button::new(RichText::new("Reject").color(TEXT))
                                            .fill(Color32::from_rgb(48, 54, 61)),
                                    )
                                    .clicked()
                                {
                                    decision = Some((false, 0));
                                }
                            });
                        });
                    ui.add_space(6.0);
                }

                ui.separator();
                egui::ScrollArea::vertical()
                    .id_salt("agent_log")
                    .auto_shrink([false, false])
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        if self.log.is_empty() {
                            ui.label(
                                RichText::new("Trace tool_calls dan analisis AI akan muncul di sini.")
                                    .size(12.0)
                                    .color(MUTED),
                            );
                        }
                        for entry in &self.log {
                            let (color, prefix, mono) = match entry.kind {
                                LogKind::Info => (ACCENT, "", false),
                                LogKind::Tool => (MUTED, "", true),
                                LogKind::Assistant => (TEXT, "Blackbox: ", false),
                                LogKind::Error => (RED, "", false),
                                LogKind::Ok => (GREEN, "", false),
                            };
                            let text = if prefix.is_empty() {
                                entry.text.clone()
                            } else {
                                format!("{prefix}{}", entry.text)
                            };
                            let mut rt = RichText::new(text)
                                .color(color)
                                .size(if mono { 12.0 } else { 13.0 });
                            if mono {
                                rt = rt.monospace();
                            }
                            ui.add(egui::Label::new(rt).selectable(true));
                        }
                    });
            });
        if wants_diagnose {
            self.start_diagnose(&ctx);
        }
        if let Some((approve, index)) = decision {
            self.resolve_fix(index, approve);
            ctx.request_repaint();
        }

        egui::CentralPanel::default()
            .frame(panel_frame(BG))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("Port Status")
                        .strong()
                        .size(15.0)
                        .color(TEXT),
                );
                ui.add_space(4.0);
                if self.ports.is_empty() {
                    ui.label(
                        RichText::new("Checking ports...")
                            .size(12.0)
                            .color(MUTED),
                    );
                } else {
                    for row in self.ports.chunks(2) {
                        ui.horizontal(|ui| {
                            for info in row {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(PORT_CARD_WIDTH, 0.0),
                                    egui::Layout::top_down(egui::Align::Min),
                                    |ui| {
                                        ui.set_width(PORT_CARD_WIDTH);
                                        port_card(ui, info);
                                    },
                                );
                            }
                        });
                    }
                }
                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Diff Viewer")
                            .strong()
                            .size(15.0)
                            .color(TEXT),
                    );
                    if let Some(title) = &self.diff_title {
                        ui.label(
                            RichText::new(title)
                                .monospace()
                                .size(12.0)
                                .color(MUTED),
                        );
                    }
                });
                ui.add_space(4.0);
                egui::Frame::NONE
                    .fill(CODE_BG)
                    .stroke(Stroke::new(1.0, BORDER))
                    .corner_radius(8)
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        let height = (ui.available_height() - 22.0).max(120.0);
                        ui.set_min_height(height);
                        match &self.diff_text {
                            None => {
                                ui.label(
                                    RichText::new(
                                        "Pilih event file di Timeline untuk melihat diff-nya.",
                                    )
                                    .size(12.0)
                                    .color(MUTED),
                                );
                            }
                            Some(diff) => {
                                egui::ScrollArea::both()
                                    .id_salt("diff_scroll")
                                    .auto_shrink([false, false])
                                    .max_height(height)
                                    .show(ui, |ui| {
                                        for line in diff.lines() {
                                            let color = diff_line_color(line);
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(line)
                                                        .monospace()
                                                        .size(12.5)
                                                        .color(color),
                                                )
                                                .extend(),
                                            );
                                        }
                                    });
                            }
                        }
                    });
            });

        self.settings_window(&ctx);
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_lines_are_colored_by_kind() {
        assert_eq!(diff_line_color("+added"), GREEN);
        assert_eq!(diff_line_color("-removed"), RED);
        assert_eq!(diff_line_color("+++ b/file"), MUTED);
        assert_eq!(diff_line_color("--- a/file"), MUTED);
        assert_eq!(diff_line_color("@@ -1 +1 @@"), ACCENT);
        assert_eq!(diff_line_color(" context"), TEXT);
    }

    #[test]
    fn fmt_time_converts_rfc3339_to_local_hms() {
        let out = fmt_time("2026-12-27T12:34:56Z");
        assert_eq!(out.len(), 8, "expected HH:MM:SS, got {out}");
        assert!(out.chars().nth(2) == Some(':'));
    }

    #[test]
    fn config_roundtrips_and_missing_file_gives_defaults() {
        let path = std::env::temp_dir().join(format!("blackbox_cfg_{}.json", std::process::id()));
        let _ = fs::remove_file(&path);
        assert_eq!(load_config_from(&path), Config::default());

        let cfg = Config {
            folder: Some("C:/proj".to_string()),
            api_key: "sk-test".to_string(),
            api_url: "https://example.test/v1".to_string(),
            model: "test-model".to_string(),
        };
        save_config_to(&path, &cfg).unwrap();
        assert_eq!(load_config_from(&path), cfg);
        let _ = fs::remove_file(&path);
    }
}