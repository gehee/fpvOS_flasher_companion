//! The window (egui/eframe), in the fpvOS web flasher's look: the goggle HUD's
//! KESTREL theme (Chakra Petch, navy ground, lime accent, cyan data). One
//! column: the brand bar, a headline that says what to do now, and one panel
//! with the connected unit, the steps of the recovery as they happen, and the
//! one button that matters. The raw log sits under Details.
//!
//! The window runs as the normal user. On macOS, where claiming USB needs root,
//! it launches an elevated `--worker` (one administrator prompt) and tails its
//! status file; otherwise it runs the flow in-process over a channel.

use crate::aio::{self, Mode};
use crate::engine::{self, Board, Detected, Step, Update};
use crate::install;
use crate::shot::Shot;
use eframe::egui::{
    self, text::LayoutJob, vec2, Align, Color32, CursorIcon, FontFamily, FontId, Layout, Margin, Rect, RichText, Sense,
    Stroke, TextFormat,
};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

// KESTREL palette (the flasher's CSS variables).
const GROUND: Color32 = Color32::from_rgb(0x06, 0x20, 0x2f);
const TEXT: Color32 = Color32::from_rgb(0xff, 0xff, 0xff);
const DATA: Color32 = Color32::from_rgb(0x00, 0xe5, 0xff);
const ACCENT: Color32 = Color32::from_rgb(0xb3, 0xff, 0x00);
const ACCENT_HOVER: Color32 = Color32::from_rgb(0xc6, 0xff, 0x40);
const QUIET: Color32 = Color32::from_rgb(0x8c, 0x9e, 0xb3);
const WARN: Color32 = Color32::from_rgb(0xff, 0xb0, 0x21);
const ERROR: Color32 = Color32::from_rgb(0xff, 0x5a, 0x52);
const PANEL: Color32 = Color32::from_rgb(0x0f, 0x2a, 0x3a);
const LINE: Color32 = Color32::from_rgb(0x24, 0x3d, 0x4f);
const FAINT: Color32 = Color32::from_rgb(0x3d, 0x55, 0x69);
const SUNK: Color32 = Color32::from_rgb(0x04, 0x17, 0x22);

/// `a` moved toward `b` by `t` (opaque colours, so boxes tint rather than grey).
fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(m(a.r(), b.r()), m(a.g(), b.g()), m(a.b(), b.b()))
}

/// A tinted note box: dark fill, coloured edge.
fn note_box(ui: &mut egui::Ui, tint: Color32, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::none()
        .fill(mix(SUNK, tint, 0.08))
        .stroke(Stroke::new(1.0_f32, mix(SUNK, tint, 0.5)))
        .rounding(8.0)
        .inner_margin(Margin::symmetric(14.0, 11.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
}

const CHAKRA_MED: &[u8] = include_bytes!("../fonts/ChakraPetch-Medium.ttf");
const CHAKRA_SB: &[u8] = include_bytes!("../fonts/ChakraPetch-SemiBold.ttf");

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn sb() -> FontFamily {
    FontFamily::Name("sb".into())
}

/// Semibold text, as the flasher's headings.
fn strong(text: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(text).family(sb()).size(size).color(color)
}

/// Medium body text.
fn body(text: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(text).size(size).color(color)
}

/// The flasher's small spaced capitals (panel heads, state words, buttons).
fn caps(text: &str, size: f32, color: Color32) -> LayoutJob {
    LayoutJob::single_section(
        text.to_uppercase(),
        TextFormat { font_id: FontId::new(size, sb()), color, extra_letter_spacing: size * 0.15, ..Default::default() },
    )
}

fn setup(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert("chakra".into(), egui::FontData::from_static(CHAKRA_MED));
    fonts.font_data.insert("chakra-sb".into(), egui::FontData::from_static(CHAKRA_SB));
    fonts.families.entry(FontFamily::Proportional).or_default().insert(0, "chakra".into());
    // Semibold first, then every proportional fallback (arrows and other
    // symbols Chakra Petch lacks come from egui's bundled fonts).
    let mut semibold = vec!["chakra-sb".to_string()];
    semibold.extend(fonts.families[&FontFamily::Proportional].iter().cloned());
    fonts.families.insert(sb(), semibold);
    ctx.set_fonts(fonts);

    let mut v = egui::Visuals::dark();
    v.panel_fill = GROUND;
    v.window_fill = GROUND;
    v.extreme_bg_color = SUNK;
    v.override_text_color = Some(TEXT);
    v.hyperlink_color = DATA;
    v.selection.bg_fill = DATA.gamma_multiply(0.35);
    v.selection.stroke = Stroke::new(1.0_f32, TEXT);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, LINE);
    // One look regardless of the system appearance: egui follows the OS theme
    // and keeps a separate light style, so pin Dark and give both slots the
    // fpvOS style - otherwise light mode shows egui's stock light ground.
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(egui::SystemTheme::Dark));
    for theme in [egui::Theme::Dark, egui::Theme::Light] {
        ctx.set_visuals_of(theme, v.clone());
    }
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = vec2(10.0, 8.0);
        style.spacing.scroll.floating = true;
        style.interaction.selectable_labels = false;
    });
}

// ---- Widgets ----------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Look {
    Solid,
    Outline,
}

/// A flasher-style button. Disabled, it is drawn as a faint outline rather
/// than a dimmed fill. Returns whether it was clicked.
fn button(ui: &mut egui::Ui, label: &str, look: Look, enabled: bool, width: Option<f32>) -> bool {
    let galley = ui.fonts(|f| f.layout_job(caps(label, 13.5, Color32::PLACEHOLDER)));
    let size = vec2(width.unwrap_or(galley.size().x + 48.0), 46.0);
    let (rect, resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    let hovered = enabled && resp.hovered();
    let painter = ui.painter();
    let text = match (look, enabled) {
        (Look::Solid, true) => {
            painter.rect_filled(rect, 8.0, if hovered { ACCENT_HOVER } else { ACCENT });
            GROUND
        }
        (Look::Outline, true) => {
            painter.rect_stroke(rect, 8.0, Stroke::new(1.0_f32, if hovered { QUIET } else { FAINT }));
            if hovered {
                TEXT
            } else {
                QUIET
            }
        }
        (_, false) => {
            painter.rect_stroke(rect, 8.0, Stroke::new(1.0_f32, LINE));
            FAINT
        }
    };
    painter.galley(rect.center() - galley.size() / 2.0, galley, text);
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    enabled && resp.clicked()
}

/// A small text action in spaced capitals.
fn link(ui: &mut egui::Ui, label: &str, color: Color32) -> bool {
    let galley = ui.fonts(|f| f.layout_job(caps(label, 12.0, Color32::PLACEHOLDER)));
    let (rect, resp) = ui.allocate_exact_size(galley.size() + vec2(0.0, 4.0), Sense::click());
    let c = if resp.hovered() { TEXT } else { color };
    ui.painter().galley(rect.left_top() + vec2(0.0, 2.0), galley, c);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.clicked()
}

/// The HUD's state word: a small square (or spinner) and spaced capitals.
fn state_word(ui: &mut egui::Ui, label: &str, color: Color32, busy: bool) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 9.0;
        let (r, _) = ui.allocate_exact_size(vec2(12.0, 16.0), Sense::hover());
        if busy {
            egui::Spinner::new()
                .size(12.0)
                .color(color)
                .paint_at(ui, Rect::from_center_size(r.center(), vec2(12.0, 12.0)));
        } else {
            ui.painter().rect_filled(Rect::from_center_size(r.center(), vec2(8.0, 8.0)), 2.0, color);
        }
        ui.label(caps(label, 12.5, color));
    });
}

fn hline(ui: &mut egui::Ui) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(r, 0.0, LINE);
}

fn progress_bar(ui: &mut egui::Ui, frac: f32) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), Sense::hover());
    ui.painter().rect_filled(r, 3.0, SUNK);
    let mut fill = r;
    fill.set_width((r.width() * frac.clamp(0.0, 1.0)).max(6.0));
    ui.painter().rect_filled(fill, 3.0, ACCENT);
}

/// A bar for work whose progress is not known: a segment sweeping across,
/// so the user sees it is still going. Needs repainting while it shows.
fn activity_bar(ui: &mut egui::Ui, since: Instant) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), Sense::hover());
    ui.painter().rect_filled(r, 3.0, SUNK);
    let seg = r.width() * 0.22;
    let phase = (since.elapsed().as_secs_f32() / 1.6).fract();
    let x0 = r.left() - seg + phase * (r.width() + seg);
    let fill = Rect::from_min_max(egui::pos2(x0.max(r.left()), r.top()), egui::pos2((x0 + seg).min(r.right()), r.bottom()));
    if fill.width() > 0.0 {
        ui.painter().rect_filled(fill, 3.0, ACCENT);
    }
}

fn fmt_elapsed(since: Instant) -> String {
    let s = since.elapsed().as_secs();
    format!("{}:{:02}", s / 60, s % 60)
}

#[derive(Clone, Copy, PartialEq)]
enum Mark {
    Pending,
    Active,
    Done,
    Failed,
}

/// One line of the step list: its mark, label and, while it runs, `extra`.
fn step_row(ui: &mut egui::Ui, mark: Mark, label: &str, extra: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        let (r, _) = ui.allocate_exact_size(vec2(20.0, 22.0), Sense::hover());
        let c = r.center();
        let p = ui.painter();
        match mark {
            Mark::Pending => {
                p.circle_stroke(c, 7.0, Stroke::new(1.5_f32, FAINT));
            }
            Mark::Active => {
                egui::Spinner::new().size(16.0).color(DATA).paint_at(ui, Rect::from_center_size(c, vec2(16.0, 16.0)));
            }
            Mark::Done => {
                p.circle_filled(c, 8.5, ACCENT);
                let s = Stroke::new(2.0_f32, GROUND);
                p.line_segment([c + vec2(-3.8, 0.2), c + vec2(-1.2, 2.8)], s);
                p.line_segment([c + vec2(-1.2, 2.8), c + vec2(3.9, -2.6)], s);
            }
            Mark::Failed => {
                p.circle_filled(c, 8.5, ERROR);
                let s = Stroke::new(2.0_f32, GROUND);
                p.line_segment([c + vec2(-3.0, -3.0), c + vec2(3.0, 3.0)], s);
                p.line_segment([c + vec2(-3.0, 3.0), c + vec2(3.0, -3.0)], s);
            }
        }
        ui.vertical(|ui| {
            ui.set_max_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 5.0;
            let color = match mark {
                Mark::Pending => QUIET,
                Mark::Active => TEXT,
                Mark::Done => TEXT.gamma_multiply(0.82),
                Mark::Failed => ERROR,
            };
            ui.add_space(1.0);
            ui.label(body(label, 15.0, color));
            if mark == Mark::Active {
                extra(ui);
            }
        });
    });
}

/// One line of the install: fetching the firmware, the engine's steps that
/// start fpvOS's installer in the unit's memory, then the install itself.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Stage {
    Download,
    Run(Step),
    Send,
    Install,
    Restart,
    /// A P1 AIO on fpvOS back to stock: the request, then the restart.
    Stock,
    StockRestart,
}

fn stage_label(stage: Stage) -> &'static str {
    match stage {
        Stage::Download => "Download fpvOS",
        Stage::Run(Step::Authorize) => "Allow access to USB",
        Stage::Run(Step::Reboot) => "Restart the unit into its bootloader",
        Stage::Run(Step::Driver) => "Install the USB driver",
        Stage::Run(Step::Verify) => "Check the bootloader",
        Stage::Run(Step::Load) => "Load the fpvOS installer into memory",
        Stage::Run(Step::Boot) => "Start the installer",
        Stage::Run(Step::Connect) => "Connect to the AIO's stock firmware",
        Stage::Run(Step::Send) => "Send fpvOS to the unit",
        Stage::Run(Step::Check) => "Check the AIO",
        Stage::Run(Step::Write) => "Write fpvOS to the spare flash bank",
        Stage::Run(Step::Switch) => "Switch the AIO to fpvOS",
        Stage::Send => "Send fpvOS to the unit",
        Stage::Install => "Install it",
        Stage::Restart => "Restart on fpvOS",
        Stage::Stock => "Ask fpvOS to select stock",
        Stage::StockRestart => "Restart on stock",
    }
}

/// What the user should know (or do) while a stage runs.
fn stage_detail(stage: Stage) -> Option<&'static str> {
    match stage {
        Stage::Run(Step::Authorize) => Some("Enter your Mac password in the dialog that opened."),
        Stage::Run(Step::Reboot) => Some("The unit disconnects and comes back as its bootloader."),
        Stage::Run(Step::Driver) => Some("Approve the Windows prompt. It happens once per computer."),
        Stage::Install => Some("fpvOS goes on the bank stock is not on: stock stays on the other one."),
        Stage::Stock => Some("fpvOS checks that stock's bank is intact, then selects it. fpvOS stays on the spare bank."),
        Stage::Run(Step::Check) => Some("Its stock version, its flash layout, and that the spare bank is free."),
        Stage::Run(Step::Write) => Some("Each part is written, then read back. A few minutes: keep the AIO plugged in."),
        _ => None,
    }
}

/// A unit on fpvOS's USB id, asked once what it is.
enum Probe {
    None,
    Asking(Receiver<Result<install::FpvosUnit, String>>),
    Known(Result<install::FpvosUnit, String>),
}

/// What detection sees, for the log.
fn detected_text(d: Detected) -> String {
    match d {
        Detected::None => "no unit".into(),
        Detected::Stock(b) => format!("stock firmware, {}", b.label()),
        Detected::StockOneOf(_) => "stock firmware, a BETAFPV P1 (which one not known)".into(),
        Detected::Bootloader => "the Artosyn bootloader".into(),
        Detected::Fpvos => "fpvOS's updater (1d6b:0104)".into(),
    }
}

/// What fpvOS's updater calls the board, as people know it.
fn hardware_name(hw: &str) -> &'static str {
    match hw {
        "P1_SKY" => "BETAFPV P1 Air",
        "P1_AIO" => "BETAFPV P1 AIO",
        "P1_GND" => "BETAFPV P1 ground unit",
        "SteadyDigital" => "Skyzone SteadyDigital",
        "Gnd485" => "Caddx Ascent VRX",
        _ => "A unit on fpvOS",
    }
}

/// From the threads that fetch the firmware and install it.
enum Job {
    Up(install::Update),
    Firmware(Result<install::Bundle, String>),
    Installed(Result<String, String>),
    /// A P1 AIO's return to stock ended.
    Stocked(Result<String, String>),
}

fn fmt_eta(secs: f32) -> String {
    let s = secs.max(0.0).round() as u64;
    if s >= 60 {
        format!("about {} min {:02} s left", s / 60, s % 60)
    } else {
        format!("about {s} s left")
    }
}

// ---- State ------------------------------------------------------------------

enum Phase {
    Idle,
    Running,
    Done { dry_run: bool },
    /// A P1 AIO install step finished.
    Installed(Mode),
    /// A P1 AIO went back to stock: what to tell the user.
    Returned(String),
    Failed(String),
}

enum RunSource {
    None,
    Channel(Receiver<Update>),
    File { file: std::fs::File, buf: String },
}

pub struct FlasherCompanionApp {
    source: RunSource,
    det_rx: Option<Receiver<Detected>>,
    started_detect: bool,
    detected: Detected,
    board_pick: Option<Board>,
    phase: Phase,
    /// The unit being recovered: kept while running and after, whatever the
    /// live detection says as it reboots.
    run_board: Option<Board>,
    steps: Vec<(Stage, Mark)>,
    progress: Option<f32>,
    load_start: Option<(Instant, usize)>,
    eta: Option<f32>,
    winusb: Option<String>,
    notice: Option<String>,
    log: Vec<String>,
    show_log: bool,
    /// The unit the user said it is (P1 ground units: fpvOS differs by
    /// screen), the firmware once fetched, the threads' messages, what they
    /// are at, whether writing began, and how it ended.
    unit_pick: Option<&'static install::Unit>,
    bundle: Option<Arc<install::Bundle>>,
    jobs: Option<Receiver<Job>>,
    cancel: Arc<AtomicBool>,
    detail: String,
    /// When the running stage began (its elapsed time, where the unit gives
    /// no progress).
    stage_start: Option<Instant>,
    /// A unit on fpvOS's USB id: installed fpvOS, or an installer left in
    /// its memory by an attempt that did not finish.
    probe: Probe,
    wrote: bool,
    /// The install stopped because another program (the flasher page in a
    /// browser) held the unit's port: the installer still runs in memory, so
    /// Install fpvOS goes on from there once that is closed.
    resume_install: bool,
    done_message: Option<String>,
    ctx: Option<egui::Context>,
    /// When the run began (each log line says how long after), and where its
    /// log was saved once it ended.
    run_start: Option<Instant>,
    log_file: Option<std::path::PathBuf>,
    dry_run: bool,
    demo: bool,
    shot: Option<Shot>,
    /// The P1 AIO: stock's root password as typed (never logged or saved),
    /// the step being run, the switch awaiting confirmation, and giving the
    /// network back to Windows.
    aio_password: String,
    aio_mode: Option<Mode>,
    confirm_switch: bool,
    /// Ask for stock's password although the build carries one: the user
    /// asked to, or the unit refused the built-in one.
    aio_other_password: bool,
    restore_rx: Option<Receiver<Result<&'static str, String>>>,
    restore_msg: Option<Result<&'static str, String>>,
    /// A P1 AIO on fpvOS: its return to stock asked for (awaiting the
    /// confirmation), and running.
    confirm_stock: bool,
    stock_return: bool,
}

/// The Downloads folder of the user running the window.
fn home_downloads() -> Option<std::path::PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })?;
    let dir = std::path::PathBuf::from(home).join("Downloads");
    dir.is_dir().then_some(dir)
}

/// The time now in UTC, "YYYY-MM-DD HH:MM:SS", with no date library.
fn utc_now() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (days, rem) = ((secs / 86400) as i64, secs % 86400);
    // civil from days (Howard Hinnant's algorithm)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

fn shq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// AppleScript string literal.
fn asq(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

impl FlasherCompanionApp {
    fn new(dry_run: bool, shot: Option<Shot>) -> Self {
        Self {
            source: RunSource::None,
            det_rx: None,
            started_detect: false,
            detected: Detected::None,
            board_pick: None,
            phase: Phase::Idle,
            run_board: None,
            steps: Vec::new(),
            progress: None,
            load_start: None,
            eta: None,
            winusb: None,
            notice: None,
            log: Vec::new(),
            show_log: false,
            unit_pick: None,
            bundle: None,
            jobs: None,
            cancel: Arc::new(AtomicBool::new(false)),
            detail: String::new(),
            stage_start: None,
            probe: Probe::None,
            wrote: false,
            resume_install: false,
            done_message: None,
            ctx: None,
            run_start: None,
            log_file: None,
            dry_run,
            demo: false,
            shot,
            aio_password: String::new(),
            aio_mode: None,
            confirm_switch: false,
            aio_other_password: false,
            restore_rx: None,
            restore_msg: None,
            confirm_stock: false,
            stock_return: false,
        }
    }

    fn start_detection(&mut self, ctx: &egui::Context) {
        let (tx, rx) = mpsc::channel();
        self.det_rx = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || loop {
            if tx.send(engine::detect()).is_err() {
                return;
            }
            ctx.request_repaint();
            std::thread::sleep(Duration::from_millis(1000));
        });
    }

    /// Back to the start screen, ready for this or another unit.
    fn reset(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.phase = Phase::Idle;
        self.run_board = None;
        self.steps.clear();
        self.progress = None;
        self.load_start = None;
        self.eta = None;
        self.winusb = None;
        self.board_pick = None;
        self.unit_pick = None;
        self.bundle = None;
        self.jobs = None;
        self.detail.clear();
        self.wrote = false;
        self.resume_install = false;
        self.done_message = None;
        self.aio_mode = None;
        self.confirm_switch = false;
        self.restore_msg = None;
        self.confirm_stock = false;
        self.stock_return = false;
    }

    /// The board being installed, as the install knows it.
    fn install_target(&self) -> Option<&'static install::Target> {
        self.run_board.and_then(|b| install::target(b.id()))
    }

    fn plan(&self) -> Option<install::Plan> {
        Some(install::Plan {
            target: self.install_target()?,
            unit: self.unit_pick,
            file: None,
            flasher: None,
        })
    }

    /// Install fpvOS on BOARD: first the firmware (downloaded and checked
    /// before anything touches the unit), then the installer started in its
    /// memory (start_engine), then the install (start_install).
    fn start(&mut self, ctx: &egui::Context, board: Board) {
        // a --demo screen shows made-up data: its buttons never touch a unit
        if self.demo {
            return;
        }
        let unit = self.unit_pick;
        self.reset();
        self.unit_pick = unit;
        self.cancel = Arc::new(AtomicBool::new(false));
        self.log.clear();
        self.log_file = None;
        self.run_start = Some(Instant::now());
        self.note(format!(
            "fpvOS Flasher Companion {} on {} {}, {} (UTC {}); the unit is a {}{}; firmware from {}",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            if self.dry_run { "dry run" } else { "install" },
            utc_now(),
            board.label(),
            self.unit_pick.map(|u| format!(" ({})", u.name)).unwrap_or_default(),
            crate::page::flasher_url()
        ));
        self.notice = None;
        self.phase = Phase::Running;
        self.run_board = Some(board);
        let dry = self.dry_run;
        if !dry {
            self.steps.push((Stage::Download, Mark::Pending));
        }
        if engine::needs_elevation() {
            self.steps.push((Stage::Run(Step::Authorize), Mark::Pending));
        }
        for step in [Step::Reboot, Step::Verify, Step::Load, Step::Boot] {
            if !(dry && step == Step::Boot) {
                self.steps.push((Stage::Run(step), Mark::Pending));
            }
        }
        if !dry {
            for s in [Stage::Send, Stage::Install, Stage::Restart] {
                self.steps.push((s, Mark::Pending));
            }
        }
        if dry {
            self.start_engine(ctx, board);
            return;
        }
        let Some(plan) = self.plan() else {
            self.fail(format!("This app has no fpvOS for the {}.", board.label()));
            return;
        };
        self.enter_stage(Stage::Download);
        let (tx, rx) = mpsc::channel();
        self.jobs = Some(rx);
        let cancel = self.cancel.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let report = |u: install::Update| {
                let _ = tx.send(Job::Up(u));
                ctx.request_repaint();
            };
            let result = install::firmware(&plan, &report, &cancel);
            let _ = tx.send(Job::Firmware(result));
            ctx.request_repaint();
        });
    }

    /// The engine: the unit restarted into its bootloader, which is checked,
    /// and fpvOS's installer loaded into its memory and started.
    fn start_engine(&mut self, ctx: &egui::Context, board: Board) {
        let dry = self.dry_run;
        let elevate = engine::needs_elevation();
        if elevate {
            self.enter_stage(Stage::Run(Step::Authorize));
        }
        if elevate {
            // macOS: run an elevated worker and tail its status file.
            let path = std::env::temp_dir().join(format!("fpvos-flasher-companion-{}.log", std::process::id()));
            let _ = std::fs::File::create(&path); // truncate / create as the user
            match std::fs::File::open(&path) {
                Ok(file) => self.source = RunSource::File { file, buf: String::new() },
                Err(e) => {
                    self.fail(format!("Could not create the status file: {e}"));
                    return;
                }
            }
            let worker_path = path.to_string_lossy().into_owned();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
                let mut inner = format!("{} --worker --status {} --board {}", shq(&exe), shq(&worker_path), board.id());
                if dry {
                    inner.push_str(" --dry-run");
                }
                inner.push_str(" >/dev/null 2>&1");
                let script = format!(
                    "do shell script {} with prompt {} with administrator privileges",
                    asq(&inner),
                    asq("fpvOS Flasher Companion needs your password to reach your unit over USB. \
                         Nothing is installed on this Mac.")
                );
                let out = std::process::Command::new("osascript").arg("-e").arg(&script).output();
                let (ok, err) = match &out {
                    Ok(o) => (o.status.success(), String::from_utf8_lossy(&o.stderr).into_owned()),
                    Err(e) => (false, e.to_string()),
                };
                if !ok {
                    // If the worker never reached a terminal line, the prompt was
                    // dismissed (-128) or could not run: record it so the window
                    // resolves.
                    let had_terminal = std::fs::read_to_string(&worker_path)
                        .map(|s| s.lines().any(|l| l.starts_with("D\t") || l.starts_with("F\t")))
                        .unwrap_or(false);
                    if !had_terminal {
                        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(&worker_path) {
                            let _ = if err.contains("-128") {
                                writeln!(f, "C")
                            } else {
                                writeln!(f, "F\tCould not get administrator access: {}", err.trim())
                            };
                        }
                    }
                }
                ctx.request_repaint();
            });
        } else {
            // Already root, or Windows: run in-process over a channel.
            let (tx, rx) = mpsc::channel();
            self.source = RunSource::Channel(rx);
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let report = move |u: Update| {
                    let _ = tx.send(u);
                    ctx.request_repaint();
                };
                engine::run_recovery(dry, board, &report);
            });
        }
    }


    /// After a busy port (resume_install): the installer still runs in the
    /// unit's memory and the firmware is at hand, so the install picks up
    /// where it stopped, waiting for the installer's port.
    fn resume(&mut self, ctx: &egui::Context) {
        self.resume_install = false;
        self.note("the port is free again, by the user's word: on with the install".into());
        for (_, mark) in self.steps.iter_mut() {
            if *mark == Mark::Failed {
                *mark = Mark::Active;
            }
        }
        self.cancel.store(false, Ordering::Relaxed);
        self.phase = Phase::Running;
        self.start_install(ctx);
    }

    /// The install, once the installer runs: update mode, send, install,
    /// restart on fpvOS, checked.
    fn start_install(&mut self, ctx: &egui::Context) {
        let (Some(plan), Some(bundle)) = (self.plan(), self.bundle.clone()) else {
            self.fail("The firmware went missing before the install.".into());
            return;
        };
        let (tx, rx) = mpsc::channel();
        self.jobs = Some(rx);
        let cancel = self.cancel.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let report = |u: install::Update| {
                let _ = tx.send(Job::Up(u));
                ctx.request_repaint();
            };
            let result = install::install(&plan, &bundle, &report, &cancel);
            let _ = tx.send(Job::Installed(result));
            ctx.request_repaint();
        });
    }

    /// Run a P1 AIO install step in-process: reaching stock's network needs
    /// no administrator access (Windows asks once, for its driver).
    fn start_aio(&mut self, ctx: &egui::Context, mode: Mode) {
        if self.demo {
            return;
        }
        let password = self.aio_pw();
        self.reset();
        self.cancel = Arc::new(AtomicBool::new(false));
        self.log.clear();
        self.log_file = None;
        self.run_start = Some(Instant::now());
        self.note(format!(
            "fpvOS Flasher Companion {} on {} {}, BETAFPV P1 AIO install step \"{}\" (UTC {})",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            mode.arg(),
            utc_now(),
        ));
        self.notice = None;
        self.confirm_switch = false;
        self.phase = Phase::Running;
        self.run_board = Some(Board::P1Aio);
        self.board_pick = Some(Board::P1Aio);
        self.aio_mode = Some(mode);
        let steps: &[Step] = match mode {
            Mode::Check => &[Step::Connect, Step::Send, Step::Check],
            Mode::Bank1 => &[Step::Connect, Step::Send, Step::Check, Step::Write],
            Mode::Select => &[Step::Connect, Step::Send, Step::Check, Step::Switch],
            Mode::Install => &[Step::Connect, Step::Send, Step::Check, Step::Write, Step::Switch],
            Mode::RamBoot => &[Step::Connect, Step::Send, Step::Check, Step::Reboot, Step::Verify, Step::Load, Step::Boot],
            Mode::LoaderStock => &[Step::Verify, Step::Switch],
            Mode::LoaderLog => &[Step::Verify, Step::Load],
            Mode::FpvosLoaderStock => &[Step::Connect, Step::Reboot, Step::Verify, Step::Switch],
        };
        self.steps = steps.iter().map(|s| (Stage::Run(*s), Mark::Pending)).collect();
        self.enter_stage(Stage::Run(steps[0]));
        let (tx, rx) = mpsc::channel();
        self.source = RunSource::Channel(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let report = move |u: Update| {
                let _ = tx.send(u);
                ctx.request_repaint();
            };
            aio::run_gui(&password, mode, &report);
        });
    }

    /// A unit on fpvOS (a P1 AIO or P1 Air) back to stock, through its updater.
    fn start_stock(&mut self, ctx: &egui::Context, board: Board) {
        if self.demo {
            return;
        }
        self.reset();
        self.cancel = Arc::new(AtomicBool::new(false));
        self.log.clear();
        self.log_file = None;
        self.run_start = Some(Instant::now());
        self.note(format!(
            "fpvOS Flasher Companion {} on {} {}, {} back to stock (UTC {})",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            board.label(),
            utc_now(),
        ));
        self.notice = None;
        self.phase = Phase::Running;
        self.run_board = Some(board);
        self.stock_return = true;
        self.probe = Probe::None;
        self.steps = vec![(Stage::Stock, Mark::Pending), (Stage::StockRestart, Mark::Pending)];
        self.enter_stage(Stage::Stock);
        let (tx, rx) = mpsc::channel();
        self.jobs = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let report = |u: install::Update| {
                let _ = tx.send(Job::Up(u));
                ctx.request_repaint();
            };
            let on_stock = || matches!(engine::detect(), Detected::Stock(_) | Detected::StockOneOf(_));
            let result = install::return_to_stock(&report, &on_stock);
            let _ = tx.send(Job::Stocked(result));
            ctx.request_repaint();
        });
    }

    /// Give the AIO's network back to Windows' RNDIS driver (its UAC prompt
    /// waits on another thread).
    fn start_restore(&mut self, ctx: &egui::Context) {
        if self.demo {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.restore_rx = Some(rx);
        self.restore_msg = None;
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(aio::restore());
            ctx.request_repaint();
        });
    }

    /// A stage begins: the ones before it are done. One not in the list yet
    /// (the Windows driver) goes in right after the one that was running.
    fn enter_stage(&mut self, stage: Stage) {
        if !self.steps.iter().any(|(s, _)| *s == stage) {
            let at = self.steps.iter().position(|(_, m)| *m == Mark::Active).map(|i| i + 1).unwrap_or(self.steps.len());
            self.steps.insert(at, (stage, Mark::Pending));
        }
        let idx = self.steps.iter().position(|(s, _)| *s == stage).unwrap_or(0);
        for (i, (_, mark)) in self.steps.iter_mut().enumerate() {
            *mark = if i < idx {
                Mark::Done
            } else if i == idx {
                Mark::Active
            } else {
                Mark::Pending
            };
        }
        self.progress = None;
        self.detail.clear();
        self.stage_start = Some(Instant::now());
    }

    fn fail(&mut self, message: String) {
        for (_, mark) in self.steps.iter_mut() {
            if *mark == Mark::Active {
                *mark = Mark::Failed;
            }
        }
        self.note(format!("Error: {message}"));
        if message.contains(crate::ssh::PASSWORD_REFUSED) {
            // the built-in password is not this unit's: ask for it
            self.aio_other_password = true;
        }
        self.phase = Phase::Failed(message);
        // what to send when asking for help, in view
        self.show_log = true;
        self.progress = None;
        self.jobs = None;
    }

    fn apply_job(&mut self, job: Job) {
        match job {
            Job::Up(install::Update::Step(step)) if self.stock_return => {
                let stage = if step == install::Step::Restart { Stage::StockRestart } else { Stage::Stock };
                if !self.steps.iter().any(|(s, m)| *s == stage && *m == Mark::Active) {
                    self.enter_stage(stage);
                }
            }
            Job::Stocked(Ok(s)) => {
                for (_, mark) in self.steps.iter_mut() {
                    *mark = Mark::Done;
                }
                self.note(format!("Back to stock: {s}"));
                self.phase = Phase::Returned(s);
                self.progress = None;
                self.jobs = None;
                self.save_log();
            }
            Job::Stocked(Err(e)) => {
                self.fail(e);
                self.save_log();
            }
            Job::Up(install::Update::Step(step)) => {
                let stage = match step {
                    install::Step::Download => Stage::Download,
                    // waiting for the installer to answer: still starting it
                    install::Step::Connect => Stage::Run(Step::Boot),
                    install::Step::Send => Stage::Send,
                    install::Step::Install => Stage::Install,
                    install::Step::Restart => Stage::Restart,
                };
                if matches!(stage, Stage::Install | Stage::Restart) {
                    self.wrote = true;
                }
                if !self.steps.iter().any(|(s, m)| *s == stage && *m == Mark::Active) {
                    self.enter_stage(stage);
                }
            }
            Job::Up(install::Update::Progress(frac, text)) => {
                self.progress = frac;
                self.detail = text;
            }
            Job::Up(install::Update::Log(s)) => self.note(s),
            Job::Firmware(Ok(bundle)) => {
                self.note(format!("firmware ready: fpvOS {}", bundle.label));
                self.bundle = Some(Arc::new(bundle));
                self.jobs = None;
                if let (Some(ctx), Some(board)) = (self.ctx.clone(), self.run_board) {
                    self.start_engine(&ctx, board);
                }
            }
            Job::Installed(Err(e)) if e.starts_with(install::PORT_BUSY) => {
                self.fail(e);
                self.resume_install = true;
                self.save_log();
            }
            Job::Firmware(Err(e)) | Job::Installed(Err(e)) => {
                self.fail(e);
                self.save_log();
            }
            Job::Installed(Ok(s)) => {
                for (_, mark) in self.steps.iter_mut() {
                    *mark = Mark::Done;
                }
                self.note(format!("Installed: {s}"));
                self.done_message = Some(s);
                self.phase = Phase::Done { dry_run: false };
                self.progress = None;
                self.jobs = None;
                self.save_log();
            }
        }
    }

    /// A log line, with how long into the run it came.
    fn note(&mut self, line: String) {
        match self.run_start {
            Some(t0) => self.log.push(format!("{:>6.1}s  {line}", t0.elapsed().as_secs_f32())),
            None => self.log.push(line),
        }
    }

    /// The run's log, saved where the user finds it (Downloads, else the
    /// temporary folder), to send with a question or a bug report.
    fn save_log(&mut self) {
        let dir = home_downloads().unwrap_or_else(std::env::temp_dir);
        let path = dir.join(format!("fpvOS-Flasher-Companion-{}.log", utc_now().replace([':', '-'], "").replace(' ', "-")));
        match std::fs::write(&path, self.log.join("\n") + "\n") {
            Ok(()) => {
                self.note(format!("Log saved to {}", path.display()));
                self.log_file = Some(path);
            }
            Err(e) => self.note(format!("Could not save the log to {}: {e}", path.display())),
        }
    }

    fn apply(&mut self, u: Update, finished: &mut bool) {
        match u {
            Update::Status(s) => {
                // the AIO installer's own lines, shown under their step
                if let Some(line) = s.strip_prefix("fpvOS: ") {
                    self.detail = line.trim().to_string();
                }
                self.note(s)
            }
            Update::Step(step) => {
                self.enter_stage(Stage::Run(step));
                self.load_start = None;
                self.eta = None;
            }
            Update::Progress { done, total, .. } => {
                self.progress = Some(done as f32 / total.max(1) as f32);
                let (t0, d0) = *self.load_start.get_or_insert((Instant::now(), done));
                let elapsed = t0.elapsed().as_secs_f32();
                if done > d0 && elapsed > 1.5 {
                    let rate = (done - d0) as f32 / elapsed;
                    self.eta = Some(total.saturating_sub(done) as f32 / rate);
                }
            }
            Update::NeedsWinusb { driver } => {
                self.note(format!("The bootloader is bound to {driver}, not WinUSB."));
                self.winusb = Some(driver);
            }
            Update::Finished { dry_run: true } => {
                for (_, mark) in self.steps.iter_mut() {
                    *mark = Mark::Done;
                }
                self.phase = Phase::Done { dry_run: true };
                self.progress = None;
                self.note("Finished.".into());
                self.save_log();
                *finished = true;
            }
            Update::Finished { dry_run: false } => {
                // the installer runs: on with the install
                self.note("the fpvOS installer started".into());
                self.progress = None;
                *finished = true;
                if let Some(ctx) = self.ctx.clone() {
                    self.start_install(&ctx);
                }
            }
            Update::Installed(mode) => {
                // The whole install ends before the switch on a unit whose
                // stock runs from bank 1 (aio::run_usb): no switch was made.
                if mode == Mode::Bank1 && self.aio_mode == Some(Mode::Install) {
                    self.steps.retain(|(stage, _)| *stage != Stage::Run(Step::Switch));
                    self.aio_mode = Some(Mode::Bank1);
                }
                for (_, mark) in self.steps.iter_mut() {
                    *mark = Mark::Done;
                }
                self.phase = Phase::Installed(mode);
                self.progress = None;
                self.detail.clear();
                if mode.switches() {
                    self.aio_password.clear();
                }
                self.note("Finished.".into());
                self.save_log();
                *finished = true;
            }
            Update::Failed(e) => {
                self.fail(e);
                self.save_log();
                *finished = true;
            }
            Update::Cancelled => {
                self.reset();
                self.notice = Some(CANCELLED.into());
                *finished = true;
            }
        }
    }

    fn drain(&mut self) {
        let seen: Vec<Detected> = self.det_rx.as_ref().map(|rx| rx.try_iter().collect()).unwrap_or_default();
        {
            for d in seen {
                // A unit choice belongs to the unit it was made for: another
                // one plugged in (or the same one in another state) is asked anew.
                if d != self.detected {
                    if matches!(self.phase, Phase::Idle) || self.stock_return {
                        self.note(format!("USB: {}", detected_text(d)));
                    }
                    self.board_pick = None;
                    self.probe = Probe::None;
                    // the unit is gone: so is what was typed for it
                    if d == Detected::None {
                        self.aio_password.clear();
                    }
                }
                self.detected = d;
            }
        }
        // A unit on fpvOS's USB id is asked once what it is - never while
        // this app's own install talks to it.
        if let Probe::Asking(rx) = &self.probe {
            if let Ok(r) = rx.try_recv() {
                match &r {
                    Ok(u) => self.note(format!("the unit on fpvOS's USB id: {u:?}")),
                    Err(e) => self.note(format!("could not ask the unit on fpvOS's USB id: {e}")),
                }
                self.probe = Probe::Known(r);
            }
        }
        if matches!(self.phase, Phase::Idle) && self.detected == Detected::Fpvos && matches!(self.probe, Probe::None) {
            if let Some(ctx) = self.ctx.clone() {
                let (tx, rx) = mpsc::channel();
                self.probe = Probe::Asking(rx);
                std::thread::spawn(move || {
                    // the unit may still be starting: give it a moment
                    std::thread::sleep(Duration::from_millis(1500));
                    let _ = tx.send(install::probe());
                    ctx.request_repaint();
                });
            }
        }
        if let Some(rx) = &self.restore_rx {
            if let Ok(r) = rx.try_recv() {
                self.restore_msg = Some(r);
                self.restore_rx = None;
            }
        }
        // A crash anywhere, into the log.
        let panics: Vec<String> = crate::PANICS.lock().map(|mut p| p.drain(..).collect()).unwrap_or_default();
        for p in panics {
            self.note(p);
            self.show_log = true;
        }
        let mut worker_gone = false;
        let mut updates: Vec<Update> = Vec::new();
        match &mut self.source {
            RunSource::Channel(rx) => loop {
                match rx.try_recv() {
                    Ok(u) => updates.push(u),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        worker_gone = true;
                        break;
                    }
                }
            },
            RunSource::File { file, buf } => {
                let mut s = String::new();
                let _ = file.read_to_string(&mut s);
                buf.push_str(&s);
                while let Some(nl) = buf.find('\n') {
                    let line: String = buf.drain(..=nl).collect();
                    if let Some(u) = engine::parse_line(line.trim_end()) {
                        updates.push(u);
                    }
                }
            }
            RunSource::None => {}
        }
        let mut finished = false;
        for u in updates {
            self.apply(u, &mut finished);
        }
        let mut jobs = Vec::new();
        let mut jobs_gone = false;
        if let Some(rx) = &self.jobs {
            loop {
                match rx.try_recv() {
                    Ok(j) => jobs.push(j),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        jobs_gone = true;
                        break;
                    }
                }
            }
        }
        for j in jobs {
            self.apply_job(j);
        }
        if finished {
            self.source = RunSource::None;
        }
        // A worker that ended without its last word (it crashed): the run
        // must not sit at "running" for ever with nothing said.
        let lost = (worker_gone && !finished) || (jobs_gone && self.jobs.is_some());
        if lost && matches!(self.phase, Phase::Running) {
            self.source = RunSource::None;
            self.fail(WORKER_LOST.into());
            self.save_log();
        }
    }

    /// What the user chooses between for the connected unit. A stock P1 Air
    /// and a stock P1 AIO are the same over USB (ids, functions, strings), so
    /// a P1 that may be the air unit may be the AIO too. The AIO is installed
    /// from stock only, so it is never offered for a unit in its bootloader.
    fn options(&self) -> Vec<Board> {
        match self.detected {
            // a P1 AIO's loader too: for its kernel log and the way back to stock
            Detected::Bootloader => Board::ALL.into_iter().chain([Board::P1Aio]).collect(),
            Detected::StockOneOf(list) => {
                let mut v = list.to_vec();
                if v.contains(&Board::P1Air) {
                    v.push(Board::P1Aio);
                }
                v
            }
            Detected::Stock(Board::P1Air) => vec![Board::P1Air, Board::P1Aio],
            Detected::Stock(_) | Detected::None | Detected::Fpvos => Vec::new(),
        }
    }

    /// The board a press of Install would install.
    fn ready_board(&self) -> Option<Board> {
        match self.detected {
            Detected::Stock(b) if self.options().is_empty() => Some(b),
            Detected::None | Detected::Fpvos => None,
            // a pick made for one state never carries to the other
            _ => self.board_pick.filter(|b| self.options().contains(b)),
        }
    }

    /// The window is about a P1 AIO: chosen, or being installed.
    fn is_aio(&self) -> bool {
        self.run_board.or_else(|| self.ready_board()) == Some(Board::P1Aio)
    }

    /// The unit on fpvOS's USB id runs fpvOS with stock on its other bank
    /// (a P1 AIO or a P1 Air): the board, for its return to stock.
    fn fpvos_stock_bank(&self) -> Option<Board> {
        if self.detected != Detected::Fpvos {
            return None;
        }
        match &self.probe {
            Probe::Known(Ok(install::FpvosUnit::Installed { hardware, .. })) if install::STOCK_BANK.contains(&hardware.as_str()) => {
                Some(if hardware == install::P1_AIO { Board::P1Aio } else { Board::P1Air })
            }
            _ => None,
        }
    }
}

const WORKER_LOST: &str = "The app stopped working on this without a result (an internal error; the log has what it was doing). Unplug the unit and plug it back in before you try again, and send the log.";

const CANCELLED: &str = "The app needs your Mac password to reach the unit over USB. Start again when you're ready.";

impl eframe::App for FlasherCompanionApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(s) = &mut self.shot {
            s.tick(ctx);
        }
        if !self.started_detect && !self.demo {
            self.start_detection(ctx);
            self.started_detect = true;
        }
        self.drain();
        if self.ctx.is_none() {
            self.ctx = Some(ctx.clone());
        }
        if matches!(self.phase, Phase::Running) {
            ctx.request_repaint_after(Duration::from_millis(100));
        }

        // macOS draws the content under a transparent title bar; leave room
        // for the window buttons.
        let top = if cfg!(target_os = "macos") { 40.0 } else { 22.0 };
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(GROUND).inner_margin(Margin { left: 0.0, right: 0.0, top, bottom: 0.0 }))
            .show(ctx, |ui| {
                if cfg!(target_os = "macos") {
                    // The hidden title bar's strip still moves the window.
                    let strip = Rect::from_min_size(ctx.screen_rect().min, vec2(ctx.screen_rect().width(), top));
                    let drag = ui.interact(strip, egui::Id::new("title-strip"), Sense::click_and_drag());
                    if drag.drag_started_by(egui::PointerButton::Primary) {
                        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                    }
                }
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    let avail = ui.available_width();
                    let w = (avail - 64.0).clamp(280.0, 540.0);
                    let pad = ((avail - w) / 2.0).max(0.0);
                    ui.horizontal_top(|ui| {
                        ui.add_space(pad);
                        ui.vertical(|ui| {
                            ui.set_width(w);
                            self.content(ui, ctx);
                            ui.add_space(28.0);
                        });
                    });
                });
            });
    }
}

// ---- Layout -------------------------------------------------------------------

impl FlasherCompanionApp {
    fn content(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.header(ui);
        ui.add_space(26.0);

        let (title, lead) = self.headline();
        ui.label(strong(title, 24.0, TEXT));
        ui.add_space(2.0);
        ui.label(body(lead, 15.0, QUIET));
        ui.add_space(20.0);

        egui::Frame::none()
            .fill(PANEL)
            .stroke(Stroke::new(1.0_f32, LINE))
            .rounding(12.0)
            .inner_margin(Margin::symmetric(22.0, 20.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                self.panel(ui, ctx);
            });

        if let Some(notice) = &self.notice {
            if matches!(self.phase, Phase::Idle) {
                ui.add_space(12.0);
                note_box(ui, WARN, |ui| {
                    ui.label(body(notice, 14.0, TEXT));
                });
            }
        }

        ui.add_space(18.0);
        self.footer(ui);
    }

    fn header(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let mut brand = LayoutJob::default();
            let f = |color| TextFormat {
                font_id: FontId::new(23.0, sb()),
                color,
                extra_letter_spacing: 0.4,
                ..Default::default()
            };
            brand.append("fpv", 0.0, f(TEXT));
            brand.append("OS", 0.0, f(ACCENT));
            ui.label(brand);
            ui.add_space(4.0);
            ui.label(caps("Flasher companion", 12.5, QUIET));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(body(format!("v{VERSION}"), 12.5, FAINT));
                if self.dry_run {
                    ui.label(caps("Dry run", 11.0, WARN));
                }
            });
        });
        ui.add_space(12.0);
        hline(ui);
    }

    fn headline(&self) -> (&'static str, &'static str) {
        if self.is_aio() || self.stock_return || matches!(self.phase, Phase::Returned(_)) {
            return self.aio_headline();
        }
        match &self.phase {
            Phase::Idle => match self.detected {
                Detected::None => (
                    "Connect your unit",
                    "Plug in a Skyzone SteadyDigital, or a BETAFPV P1 Air, P1 AIO, VR04 goggles or P1 HD VRX, running its stock firmware and with its power connected.",
                ),
                Detected::Stock(Board::P1Air) if self.ready_board().is_none() => (
                    "Which P1 is this?",
                    "A P1 Air and a P1 AIO look the same over USB. Choose yours below: each has its own way to fpvOS, and nothing checks the choice for you.",
                ),
                Detected::StockOneOf(_) if self.ready_board().is_none() => (
                    "Which P1 is this?",
                    "This P1 on its stock firmware didn't say whether it is the air unit or a ground unit. Choose it below: each has its own fpvOS, and nothing checks the choice for you.",
                ),
                Detected::Stock(_) | Detected::StockOneOf(_) => (
                    "Ready to install fpvOS",
                    "The app downloads the newest fpvOS for your unit, then installs it over USB. Stock stays on the other bank, so you can go back to it.",
                ),
                Detected::Bootloader => (
                    "Which unit is this?",
                    "The unit is in its bootloader, which doesn't say what it is. Choose it below. A P1 AIO is not installed from here, but its kernel log can be read and stock brought back.",
                ),
                Detected::Fpvos => match &self.probe {
                    Probe::None | Probe::Asking(_) => (
                        "Checking the unit",
                        "It runs fpvOS, or fpvOS's installer from an earlier attempt: the app is asking which.",
                    ),
                    Probe::Known(Ok(install::FpvosUnit::Installed { hardware, .. })) if install::STOCK_BANK.contains(&hardware.as_str()) => (
                        "This unit runs fpvOS",
                        "Update it with the fpvOS web flasher, or return it to stock here. Stock stays on its other bank.",
                    ),
                    Probe::Known(Ok(install::FpvosUnit::Installed { .. })) => (
                        "This unit already runs fpvOS",
                        "Update it, or switch it back to stock, with the fpvOS web flasher.",
                    ),
                    Probe::Known(Ok(install::FpvosUnit::InstallerInMemory { .. })) => (
                        "Unplug the unit first",
                        "It is still running fpvOS's installer from an earlier attempt, in its memory. Unplug it and its power for a few seconds: it starts its stock firmware again, and you can install fpvOS from here.",
                    ),
                    Probe::Known(Err(_)) => (
                        "This unit runs fpvOS, or an earlier installer",
                        "If an install didn't finish, unplug it and its power for a few seconds, then install from here. If it runs fpvOS, update it with the fpvOS web flasher.",
                    ),
                },
            },
            Phase::Running => ("Installing fpvOS", "Keep the unit plugged in and powered until this finishes."),
            Phase::Done { dry_run: false } => ("fpvOS is installed", "Your unit restarted on fpvOS. You can unplug it."),
            Phase::Done { dry_run: true } => (
                "Dry run complete",
                "The bootloader was checked, and the installer loaded and verified in memory but not started. Unplug the unit to return it to stock.",
            ),
            Phase::Failed(_) if self.resume_install => (
                "Close the fpvOS flasher tabs",
                "Your browser has the unit's USB port open, so this app can't reach it. Close every fpvOS flasher tab (or press Disconnect in it), then press Install fpvOS: the install goes on from here, with the installer already in the unit's memory.",
            ),
            Phase::Failed(_) if self.wrote => (
                "The install stopped",
                "Keep the unit powered, and send the log below when you ask for help. Stock is still on the other bank.",
            ),
            Phase::Failed(_) => (
                "fpvOS wasn't installed",
                "Nothing was written to the unit. Unplug it and its power, plug it back in, and try again.",
            ),
            Phase::Installed(_) | Phase::Returned(_) => self.aio_headline(),
        }
    }

    fn aio_headline(&self) -> (&'static str, &'static str) {
        if self.stock_return || matches!(self.phase, Phase::Returned(_)) {
            return match &self.phase {
                Phase::Running => ("Returning to stock", "Keep the unit plugged in until this finishes."),
                Phase::Failed(_) => ("The return to stock stopped", "Read the message below, and send the log when you ask for help."),
                _ => ("Your unit runs stock again", "fpvOS stays on its other bank, unused. You can unplug the unit."),
            };
        }
        match (&self.phase, self.aio_mode) {
            (Phase::Running, Some(Mode::Check)) => ("Checking your P1 AIO", "Nothing is written. Keep the AIO plugged in."),
            (Phase::Running, Some(Mode::Select)) => ("Switching the AIO to fpvOS", "Keep the AIO plugged in until this finishes."),
            (Phase::Running, Some(Mode::Install)) => (
                "Installing fpvOS",
                "It is written to the spare bank and read back, then the AIO is switched to it and restarted. Keep the AIO plugged in until this finishes.",
            ),
            (Phase::Running, Some(Mode::RamBoot)) => (
                "Starting fpvOS from RAM",
                "A test start: nothing is written to the AIO's flash, and stock stays selected. Keep the AIO plugged in.",
            ),
            (Phase::Running, Some(Mode::LoaderStock)) => ("Bringing stock back", "In the AIO's USB loader. Keep the AIO plugged in until this finishes."),
            (Phase::Running, Some(Mode::FpvosLoaderStock)) => (
                "Bringing stock back",
                "Through the AIO's USB loader: fpvOS restarts a few times first. Keep the AIO plugged in until this finishes (a few minutes).",
            ),
            (Phase::Running, Some(Mode::LoaderLog)) => ("Reading the kernel's log", "From the AIO's USB loader; nothing is written. Keep the AIO plugged in."),
            (Phase::Installed(Mode::RamBoot), _) => (
                "fpvOS started from RAM",
                "It runs with its files read from the spare bank. Stock is still selected: unplugging the AIO brings stock back. Save the log; then Return to stock can be tried from here, safely.",
            ),
            (Phase::Installed(Mode::LoaderStock | Mode::FpvosLoaderStock), _) => (
                "Stock is selected",
                "fpvOS's boot record is erased, or was not there. Unplug the AIO and its power for five seconds: it starts stock.",
            ),
            (Phase::Installed(Mode::LoaderLog), _) => (
                "The kernel's log is in the log",
                "Save the log and send it. Unplug the AIO and its power for five seconds: it starts stock.",
            ),
            (Phase::Failed(_), Some(Mode::RamBoot)) => (
                "The test start stopped",
                "Nothing was written to the AIO's flash. Read the message below and save the log.",
            ),
            (Phase::Failed(_), Some(Mode::LoaderStock | Mode::LoaderLog | Mode::FpvosLoaderStock)) => ("It stopped", "Read the message below and save the log before you unplug the AIO."),
            (Phase::Running, _) => (
                "Installing fpvOS on the spare bank",
                "Keep the AIO plugged in until this finishes. Stock stays on its own bank.",
            ),
            (Phase::Installed(Mode::Check), _) => (
                "Your P1 AIO is ready for fpvOS",
                "Every check passed and nothing was written. Install fpvOS on its spare bank next.",
            ),
            (Phase::Installed(Mode::Bank1), _) if aio::switch_allowed() => (
                "fpvOS is on the spare bank",
                "Written and read back. Stock still boots. Test a start from RAM, then switch the AIO to fpvOS.",
            ),
            (Phase::Installed(Mode::Bank1), _) => ("fpvOS is on the spare bank", "Written and read back. Stock still boots as before."),
            (Phase::Installed(Mode::Install), _) => (
                "Your P1 AIO runs fpvOS",
                "It is restarting into fpvOS now: give it a minute. If it does not come back on USB, unplug the AIO and its power for five seconds. Stock stays on its other bank. To go back, open this app with the AIO on fpvOS: it offers Return to stock.",
            ),
            (Phase::Installed(Mode::Select), _) => (
                "Your P1 AIO runs fpvOS",
                "Unplug the AIO and its power, then plug it back in: it starts fpvOS. Stock stays on its other bank. To go back, open this app with the AIO on fpvOS: it offers Return to stock.",
            ),
            (Phase::Failed(_), Some(Mode::Select)) => ("The switch stopped", "Read the message below before you unplug the AIO."),
            (Phase::Failed(_), Some(Mode::Install)) => ("The install stopped", "Read the message below before you unplug the AIO: it says what was written."),
            (Phase::Failed(_), _) => (
                "The install stopped",
                "Stock still boots: its own bank was not touched. Unplug the AIO, plug it back in, and try again.",
            ),
            (Phase::Idle, _) if self.detected == Detected::Bootloader => (
                "Your P1 AIO is in its USB loader",
                "After a start of fpvOS that failed, or put there by hand. Its flash is not touched unless you bring stock back.",
            ),
            (Phase::Idle | Phase::Done { .. } | Phase::Returned(_), _) => (
                "Install fpvOS on your P1 AIO",
                "fpvOS goes onto the AIO's spare flash bank, over its USB cable, and the AIO is then switched to it. Stock stays on its own bank.",
            ),
        }
    }

    /// The P1 ground unit's choice of screen: its fpvOS differs by unit.
    fn unit_choice(&mut self, ui: &mut egui::Ui) {
        let Some(target) = install::target(Board::P1Gnd.id()) else { return };
        ui.add_space(14.0);
        ui.label(body("Which one is it? Each has its own fpvOS: the wrong one leaves it with no picture.", 14.0, TEXT));
        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            for u in target.units {
                let look = if self.unit_pick.map(|p| p.id) == Some(u.id) { Look::Solid } else { Look::Outline };
                if button(ui, u.name, look, true, None) {
                    self.unit_pick = Some(u);
                }
            }
        });
    }

    fn panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        // The unit.
        let shown = self.run_board.or(match self.detected {
            Detected::Stock(b) => Some(b),
            _ => None,
        });
        match (&self.phase, self.detected) {
            (Phase::Idle, Detected::None) => state_word(ui, "Searching", DATA, true),
            (Phase::Idle, Detected::Stock(_) | Detected::StockOneOf(_)) => state_word(ui, "Stock firmware", ACCENT, false),
            (Phase::Idle, Detected::Bootloader) => state_word(ui, "Bootloader", DATA, false),
            (Phase::Idle, Detected::Fpvos) => match &self.probe {
                Probe::None | Probe::Asking(_) => state_word(ui, "Checking", DATA, true),
                Probe::Known(Ok(install::FpvosUnit::Installed { .. })) => state_word(ui, "fpvOS", ACCENT, false),
                Probe::Known(Ok(install::FpvosUnit::InstallerInMemory { .. })) => state_word(ui, "Installer in memory", WARN, false),
                Probe::Known(Err(_)) => state_word(ui, "fpvOS or its installer", QUIET, false),
            },
            (Phase::Running, _) if self.stock_return => state_word(ui, "Returning to stock", DATA, true),
            (Phase::Running, _) if self.aio_mode == Some(Mode::RamBoot) && self.is_aio() => state_word(ui, "Test start from RAM", DATA, true),
            (Phase::Running, _) if matches!(self.aio_mode, Some(Mode::LoaderStock | Mode::LoaderLog)) && self.is_aio() => {
                state_word(ui, "In the USB loader", DATA, true)
            }
            (Phase::Running, _) => state_word(ui, "Installing", DATA, true),
            (Phase::Done { dry_run: false }, _) => state_word(ui, "fpvOS installed", ACCENT, false),
            (Phase::Done { dry_run: true }, _) => state_word(ui, "Dry run done", ACCENT, false),
            (Phase::Installed(Mode::Check), _) => state_word(ui, "Checks passed", ACCENT, false),
            (Phase::Installed(Mode::Bank1), _) => state_word(ui, "fpvOS on spare bank", ACCENT, false),
            (Phase::Installed(Mode::Select | Mode::Install), _) => state_word(ui, "fpvOS installed", ACCENT, false),
            (Phase::Installed(Mode::RamBoot), _) => state_word(ui, "fpvOS running from RAM", ACCENT, false),
            (Phase::Installed(Mode::LoaderStock | Mode::FpvosLoaderStock), _) => state_word(ui, "Stock selected", ACCENT, false),
            (Phase::Installed(Mode::LoaderLog), _) => state_word(ui, "Log read", ACCENT, false),
            (Phase::Returned(_), _) => state_word(ui, "Stock firmware", ACCENT, false),
            (Phase::Failed(_), _) if self.resume_install => state_word(ui, "Waiting", WARN, false),
            (Phase::Failed(_), _) => state_word(ui, "Stopped", ERROR, false),
        }
        ui.add_space(2.0);
        // A stock P1 is named once the user has said which it is.
        let shown = shown.or(match (&self.phase, self.detected) {
            (Phase::Idle, Detected::Stock(_) | Detected::StockOneOf(_) | Detected::Bootloader) => self.ready_board(),
            _ => None,
        });
        let name = match (shown, &self.phase, self.detected) {
            (Some(Board::P1Gnd), _, _) if self.unit_pick.is_some() => self.unit_pick.map(|u| u.name).unwrap_or(""),
            (Some(b), _, _) => b.label(),
            (None, Phase::Idle, Detected::Stock(Board::P1Air)) => "BETAFPV P1 Air or P1 AIO",
            (None, Phase::Idle, Detected::StockOneOf(_)) => "BETAFPV P1",
            (None, Phase::Idle, Detected::Bootloader) => "Unknown unit",
            (None, Phase::Idle, Detected::Fpvos) => match &self.probe {
                Probe::Known(Ok(install::FpvosUnit::Installed { hardware, .. }))
                | Probe::Known(Ok(install::FpvosUnit::InstallerInMemory { hardware })) => hardware_name(hardware),
                _ => "A unit on fpvOS",
            },
            _ => "No unit connected",
        };
        let known = shown.is_some() || matches!((&self.phase, &self.probe), (Phase::Idle, Probe::Known(Ok(_))));
        ui.label(strong(name, 21.0, if known { TEXT } else { QUIET }));

        let choices = self.options();
        if matches!(self.phase, Phase::Idle) && !choices.is_empty() {
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                for b in choices {
                    let look = if self.ready_board() == Some(b) { Look::Solid } else { Look::Outline };
                    if button(ui, b.label(), look, true, None) {
                        self.board_pick = Some(b);
                    }
                }
            });
        }
        if matches!(self.phase, Phase::Idle) && self.ready_board() == Some(Board::P1Gnd) {
            self.unit_choice(ui);
        }

        // The stages while it runs or has stopped; once done the state says it.
        if !self.steps.is_empty() && matches!(self.phase, Phase::Running | Phase::Failed(_)) {
            ui.add_space(16.0);
            hline(ui);
            ui.add_space(14.0);
            let (progress, eta, winusb, detail) = (self.progress, self.eta, self.winusb.clone(), self.detail.clone());
            let since = self.stage_start.unwrap_or_else(Instant::now);
            for (stage, mark) in self.steps.clone() {
                // the P1 AIO's loader steps reuse the P1's stages under their own names
                let label = match (self.aio_mode.filter(|_| self.run_board == Some(Board::P1Aio)), stage) {
                    (Some(Mode::RamBoot), Stage::Run(Step::Send)) => "Send fpvOS's image to compare",
                    (Some(Mode::RamBoot), Stage::Run(Step::Check)) => "Check the AIO and its spare bank",
                    (Some(Mode::RamBoot), Stage::Run(Step::Reboot)) => "Restart the AIO into its USB loader",
                    (Some(_), Stage::Run(Step::Verify)) => "Check the loader",
                    (Some(Mode::RamBoot), Stage::Run(Step::Load)) => "Load fpvOS into memory",
                    (Some(Mode::RamBoot), Stage::Run(Step::Boot)) => "Start fpvOS and wait for it on USB",
                    (Some(Mode::LoaderLog), Stage::Run(Step::Load)) => "Read the kernel's log",
                    (Some(Mode::LoaderStock | Mode::FpvosLoaderStock), Stage::Run(Step::Switch)) => "Erase fpvOS's boot record",
                    (Some(Mode::FpvosLoaderStock), Stage::Run(Step::Connect)) => "Restart fpvOS into the USB loader",
                    (Some(Mode::FpvosLoaderStock), Stage::Run(Step::Reboot)) => "Open the USB loader",
                    _ => stage_label(stage),
                };
                step_row(ui, mark, label, |ui| {
                    if let Some(d) = stage_detail(stage) {
                        ui.label(body(d, 13.5, QUIET));
                    }
                    // Where the unit says nothing of its progress (the P1
                    // installer goes from 0 to done), show that it goes on.
                    let unknown = matches!(
                        stage,
                        Stage::Run(Step::Boot | Step::Connect | Step::Check | Step::Write | Step::Switch)
                            | Stage::Install
                            | Stage::Restart
                            | Stage::Stock
                            | Stage::StockRestart
                    )
                        && progress.map(|f| f <= 0.0).unwrap_or(true);
                    if unknown {
                        ui.add_space(2.0);
                        activity_bar(ui, since);
                        let what = if detail.is_empty() { String::new() } else { format!("{detail}  ·  ") };
                        ui.label(body(format!("{what}{}", fmt_elapsed(since)), 13.0, QUIET));
                        return;
                    }
                    if let Some(frac) = progress {
                        ui.add_space(2.0);
                        progress_bar(ui, frac);
                    }
                    if stage == Stage::Run(Step::Load) {
                        if let Some(frac) = progress {
                            let left = eta.map(fmt_eta).unwrap_or_else(|| "estimating time left".into());
                            ui.label(body(format!("{:.0}%  ·  {left}", frac * 100.0), 13.0, QUIET));
                        }
                    } else if !detail.is_empty() {
                        ui.label(body(&detail, 13.0, QUIET));
                    }
                    if stage == Stage::Run(Step::Driver) {
                        if let Some(driver) = &winusb {
                            zadig(ui, driver);
                        }
                    }
                });
                ui.add_space(6.0);
            }
        }

        // The error, in full.
        if let Phase::Failed(message) = &self.phase {
            ui.add_space(8.0);
            note_box(ui, if self.resume_install { WARN } else { ERROR }, |ui| {
                ui.label(body(message, 14.0, TEXT));
            });
        }

        // The one action that matters now.
        let full = Some(ui.available_width());
        match &self.phase {
            Phase::Running => {
                // Cancel while nothing touches the unit yet (the download),
                // or before the unit starts writing.
                let cancellable = self.steps.iter().any(|(s, m)| matches!(s, Stage::Download | Stage::Send) && *m == Mark::Active);
                if cancellable {
                    ui.add_space(10.0);
                    if link(ui, "Cancel", QUIET) {
                        self.cancel.store(true, Ordering::Relaxed);
                    }
                }
            }
            Phase::Idle if self.ready_board() == Some(Board::P1Aio) => {
                ui.add_space(20.0);
                self.aio_start(ui, ctx);
            }
            Phase::Installed(mode) => {
                let mode = *mode;
                ui.add_space(20.0);
                self.aio_done(ui, ctx, mode);
            }
            Phase::Returned(message) => {
                ui.add_space(8.0);
                let message = message.clone();
                note_box(ui, ACCENT, |ui| {
                    ui.label(body(&message, 14.0, TEXT));
                });
                ui.add_space(16.0);
                if button(ui, "Done", Look::Outline, true, full) {
                    self.reset();
                }
            }
            Phase::Idle => {
                ui.add_space(20.0);
                if self.detected == Detected::Fpvos {
                    match &self.probe {
                        Probe::Known(Ok(install::FpvosUnit::InstallerInMemory { .. })) => {
                            ui.label(body("Once it is back on stock, this window shows it and Install fpvOS.", 13.5, QUIET));
                        }
                        Probe::Known(Ok(install::FpvosUnit::Installed { version, .. })) => {
                            if !version.is_empty() && version != "development" {
                                ui.label(body(format!("It runs fpvOS {version}."), 13.5, QUIET));
                                ui.add_space(10.0);
                            }
                            let stock_board = self.fpvos_stock_bank();
                            let aio = stock_board.is_some();
                            if aio && self.confirm_stock {
                                note_box(ui, WARN, |ui| {
                                    ui.label(caps("Return it to stock?", 12.0, WARN));
                                    ui.label(body(
                                        "fpvOS checks that stock's bank is intact, selects it and restarts the unit on stock. fpvOS stays on its other bank, unused.",
                                        13.5,
                                        TEXT,
                                    ));
                                });
                                ui.add_space(10.0);
                                let half = Some((ui.available_width() - 10.0) / 2.0);
                                let mut go = false;
                                ui.horizontal(|ui| {
                                    if button(ui, "Cancel", Look::Outline, true, half) {
                                        self.confirm_stock = false;
                                    }
                                    go = button(ui, "Yes, return to stock", Look::Solid, true, half);
                                });
                                if let (true, Some(b)) = (go, stock_board) {
                                    self.start_stock(ctx, b);
                                }
                                return;
                            }
                            if !crate::aio_bundle::local_only() && button(ui, "Open the fpvOS web flasher", Look::Solid, true, full) {
                                engine::open_url(&crate::page::flasher_url());
                            }
                            if aio {
                                ui.add_space(10.0);
                                if button(ui, "Return to stock", Look::Outline, true, full) {
                                    self.confirm_stock = true;
                                }
                            }
                        }
                        Probe::Known(Err(e)) => {
                            let e = e.clone();
                            if !crate::aio_bundle::local_only() && button(ui, "Open the fpvOS web flasher", Look::Outline, true, full) {
                                engine::open_url(&crate::page::flasher_url());
                            }
                            ui.add_space(6.0);
                            ui.label(body(format!("The app could not ask it: {e}"), 12.5, QUIET));
                        }
                        _ => {}
                    }
                    return;
                }
                let board = self.ready_board();
                let ready = board.is_some() && (board != Some(Board::P1Gnd) || self.unit_pick.is_some());
                if button(ui, "Install fpvOS", Look::Solid, ready, full) {
                    if let Some(b) = board {
                        self.start(ctx, b);
                    }
                }
                let hint = match self.detected {
                    _ if board.is_none() && !self.options().is_empty() => Some("Choose the unit above to continue."),
                    _ if board == Some(Board::P1Gnd) && self.unit_pick.is_none() => Some("Choose which one it is above to continue."),
                    Detected::None => None,
                    _ if cfg!(target_os = "macos") => {
                        Some("macOS asks for your password on the way: it lets the app reach the unit over USB.")
                    }
                    _ if cfg!(target_os = "windows") => {
                        Some("The first time, Windows asks to install a USB driver for the unit.")
                    }
                    _ => None,
                };
                if let Some(hint) = hint {
                    ui.add_space(4.0);
                    ui.label(body(hint, 13.5, QUIET));
                }
            }
            Phase::Done { dry_run: false } => {
                ui.add_space(8.0);
                let message = self.done_message.clone().unwrap_or_default();
                note_box(ui, ACCENT, |ui| {
                    ui.label(body(&message, 14.0, TEXT));
                    ui.add_space(4.0);
                    ui.label(body("For future updates, use the fpvOS web flasher.", 14.0, TEXT));
                });
                ui.add_space(16.0);
                if !crate::aio_bundle::local_only() && button(ui, "Open the fpvOS web flasher", Look::Solid, true, full) {
                    engine::open_url(&crate::page::flasher_url());
                }
                ui.add_space(8.0);
                if link(ui, "Install on another unit", QUIET) {
                    self.reset();
                }
            }
            Phase::Done { dry_run: true } => {
                ui.add_space(20.0);
                if button(ui, "Done", Look::Outline, true, full) {
                    self.reset();
                }
            }
            Phase::Failed(_) if self.resume_install => {
                ui.add_space(20.0);
                if button(ui, "Install fpvOS", Look::Solid, true, full) {
                    self.resume(ctx);
                }
                ui.add_space(8.0);
                if link(ui, "Start over", QUIET) {
                    self.reset();
                }
            }
            Phase::Failed(why) if self.stock_return && self.run_board == Some(Board::P1Aio) && why.contains("fpvOS did not return the unit to stock") => {
                ui.add_space(14.0);
                if !self.confirm_stock {
                    note_box(ui, DATA, |ui| {
                        ui.label(body(
                            "The fpvOS on this AIO does not know its flash layout, so it will not do the return itself. This app can do it from the AIO's USB loader instead.",
                            13.5,
                            TEXT,
                        ));
                    });
                    ui.add_space(10.0);
                    if button(ui, "Return to stock through the USB loader", Look::Solid, true, full) {
                        self.confirm_stock = true;
                    }
                } else {
                    note_box(ui, WARN, |ui| {
                        ui.label(caps("Return to stock through the USB loader?", 12.0, WARN));
                        ui.label(body(
                            "The app logs in to fpvOS over USB and makes it restart by a crash, up to four times, until the AIO starts its USB loader; that writes nothing. In the loader it finds fpvOS's boot record and stock's, erases only fpvOS's, and reads both back. The AIO then starts stock. fpvOS stays on its bank, unused.",
                            13.5,
                            TEXT,
                        ));
                    });
                    ui.add_space(10.0);
                    let half = Some((ui.available_width() - 10.0) / 2.0);
                    let mut go = false;
                    ui.horizontal(|ui| {
                        if button(ui, "Cancel", Look::Outline, true, half) {
                            self.confirm_stock = false;
                        }
                        go = button(ui, "Yes, return to stock", Look::Solid, true, half);
                    });
                    if go {
                        self.confirm_stock = false;
                        self.start_aio(ctx, Mode::FpvosLoaderStock);
                        return;
                    }
                }
                ui.add_space(8.0);
                if link(ui, "Copy the log for a bug report", DATA) {
                    ui.ctx().copy_text(self.log.join("\n"));
                }
                if let Some(path) = &self.log_file {
                    ui.add_space(4.0);
                    ui.label(body(&format!("Also saved as {}", path.display()), 12.5, QUIET));
                }
            }
            Phase::Failed(_) => {
                ui.add_space(20.0);
                if button(ui, "Try again", Look::Solid, true, full) {
                    // the AIO stays chosen, and what was typed for it
                    let aio = self.run_board == Some(Board::P1Aio);
                    self.reset();
                    if aio {
                        self.board_pick = Some(Board::P1Aio);
                    }
                }
                ui.add_space(8.0);
                if link(ui, "Copy the log for a bug report", DATA) {
                    ui.ctx().copy_text(self.log.join("\n"));
                }
                if let Some(path) = &self.log_file {
                    ui.add_space(4.0);
                    ui.label(body(&format!("Also saved as {}", path.display()), 12.5, QUIET));
                }
            }
        }
    }

    fn footer(&mut self, ui: &mut egui::Ui) {
        let note = match &self.phase {
            _ if self.stock_return || matches!(self.phase, Phase::Returned(_)) => {
                Some("Only which bank starts changes: stock's bank and fpvOS's are left as they are.")
            }
            _ if self.is_aio() => Some("Stock stays on its own flash bank; this app can bring it back."),
            Phase::Idle if self.detected == Detected::Fpvos => None,
            Phase::Running if self.wrote => {
                Some("Keep the unit plugged in and powered: fpvOS goes on the bank stock is not on, so stock stays on the other one.")
            }
            Phase::Done { dry_run: false } => Some("fpvOS is on one bank and stock on the other: the web flasher switches between them."),
            _ => Some("Until the install begins, only the unit's memory is used: unplug it to return it to stock."),
        };
        if let Some(note) = note {
            ui.label(body(note, 13.0, QUIET));
        }
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let label = if self.show_log { "Hide details" } else { "Show details" };
            if link(ui, label, QUIET) {
                self.show_log = !self.show_log;
            }
            if !self.log.is_empty() {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if link(ui, "Save the log", DATA) {
                        self.save_log();
                        self.show_log = true;
                    }
                    if self.show_log {
                        ui.add_space(14.0);
                        if link(ui, "Copy", DATA) {
                            ui.ctx().copy_text(self.log.join("\n"));
                        }
                    }
                });
            }
        });
        if let Some(path) = &self.log_file {
            ui.add_space(4.0);
            ui.label(body(format!("Log saved as {}", path.display()), 12.5, QUIET));
        }
        if self.show_log {
            ui.add_space(6.0);
            egui::Frame::none()
                .fill(SUNK)
                .stroke(Stroke::new(1.0_f32, LINE))
                .rounding(8.0)
                .inner_margin(Margin::symmetric(12.0, 10.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    egui::ScrollArea::vertical()
                        .max_height(170.0)
                        .auto_shrink([false, true])
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            if self.log.is_empty() {
                                ui.label(RichText::new("Nothing yet.").monospace().size(12.0).color(FAINT));
                            }
                            for line in &self.log {
                                ui.label(RichText::new(line).monospace().size(12.0).color(QUIET));
                            }
                        });
                });
        }
    }
}

// ---- The P1 AIO ---------------------------------------------------------------

impl FlasherCompanionApp {
    /// The password for stock's SSH: what was typed, else the built-in one.
    fn aio_pw(&self) -> String {
        match aio::built_in_password() {
            Some(p) if self.aio_password.is_empty() => p.to_string(),
            _ => self.aio_password.clone(),
        }
    }

    fn aio_ready(&self) -> bool {
        !self.aio_pw().is_empty()
    }

    /// Stock's root password (unless built in) and the install.
    fn aio_start(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let full = Some(ui.available_width());
        if self.detected == Detected::Bootloader {
            self.aio_loader(ui, ctx);
            return;
        }
        // A release build carries stock's password (aio::built_in_password):
        // it asks only when told to, or once a unit has refused that one. An
        // empty field still means the built-in one.
        let mut enter = false;
        let built_in = aio::built_in_password().is_some();
        if !built_in || self.aio_other_password {
            ui.label(caps(if built_in { "Another root password for stock" } else { "Stock's root password" }, 12.0, QUIET));
            ui.add_space(2.0);
            let edit = egui::TextEdit::singleline(&mut self.aio_password)
                .password(true)
                .hint_text("The root password of BETAFPV's firmware")
                .font(FontId::new(15.0, FontFamily::Proportional))
                .margin(vec2(10.0, 9.0))
                .desired_width(f32::INFINITY);
            let resp = ui.add(edit);
            enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.label(body("It lets the app reach the AIO's stock firmware over USB. Used for this, never saved.", 12.5, QUIET));
            ui.add_space(14.0);
        }
        let ready = self.aio_ready();
        if crate::aio_bundle::local_only() {
            let what = match crate::aio_bundle::local_file() {
                Ok(p) => format!("Test build: installs {} only, never a download.", p.file_name().and_then(|n| n.to_str()).unwrap_or("?")),
                Err(e) => e,
            };
            ui.label(body(&what, 12.5, WARN));
            ui.add_space(10.0);
        }
        if self.confirm_switch {
            self.aio_install_confirm(ui, ctx);
            return;
        }
        if button(ui, "Install fpvOS", Look::Solid, ready, full) || (enter && ready) {
            self.confirm_switch = true;
            return;
        }
        if cfg!(target_os = "windows") {
            ui.add_space(4.0);
            ui.label(body("The first time, Windows asks to install a USB driver for the AIO's network.", 13.5, QUIET));
        }
        self.aio_restore_row(ui, ctx);
    }

    /// The whole install is about to start: it ends with the AIO switched to
    /// fpvOS, so it is asked for once.
    fn aio_install_confirm(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        note_box(ui, WARN, |ui| {
            ui.label(caps("Install fpvOS and switch the AIO to it?", 12.0, WARN));
            ui.label(body(
                "fpvOS is written to the spare bank and read back; then the AIO is switched to it and restarted: it starts fpvOS instead of stock. Stock stays on its own bank. If fpvOS does not come up on USB, the way back may need the serial console.",
                13.5,
                TEXT,
            ));
        });
        ui.add_space(10.0);
        let half = Some((ui.available_width() - 10.0) / 2.0);
        let mut go = false;
        ui.horizontal(|ui| {
            if button(ui, "Cancel", Look::Outline, true, half) {
                self.confirm_switch = false;
            }
            go = button(ui, "Yes, install", Look::Solid, self.aio_ready(), half);
        });
        if go {
            self.start_aio(ctx, Mode::Install);
        }
    }

    /// The AIO is in its USB loader (after a failed start, or put there): what
    /// can be done from it. Both steps first verify it is the AIO's loader.
    fn aio_loader(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let full = Some(ui.available_width());
        ui.label(body(
            "The unit is in its USB loader. If it is a P1 AIO that did not start fpvOS, read the kernel's log first, then bring stock back.",
            13.5,
            TEXT,
        ));
        ui.add_space(12.0);
        if !self.confirm_switch {
            if button(ui, "Read the kernel's log  (writes nothing)", Look::Solid, true, full) {
                self.start_aio(ctx, Mode::LoaderLog);
                return;
            }
            ui.add_space(8.0);
            if button(ui, "Back to stock", Look::Outline, true, full) {
                self.confirm_switch = true;
            }
            ui.add_space(6.0);
            ui.label(body("Or unplug the AIO and its power for five seconds: it starts whatever is selected.", 12.5, QUIET));
        } else {
            note_box(ui, WARN, |ui| {
                ui.label(caps("Erase fpvOS's boot record?", 12.0, WARN));
                ui.label(body(
                    "The loader finds fpvOS's record and stock's, erases the 64 KiB that hold only fpvOS's, and reads both back. The AIO then starts stock. fpvOS stays on its bank, unused. Nothing is erased unless stock's own record is whole.",
                    13.5,
                    TEXT,
                ));
            });
            ui.add_space(10.0);
            let half = Some((ui.available_width() - 10.0) / 2.0);
            let mut go = false;
            ui.horizontal(|ui| {
                if button(ui, "Cancel", Look::Outline, true, half) {
                    self.confirm_switch = false;
                }
                go = button(ui, "Yes, back to stock", Look::Solid, true, half);
            });
            if go {
                self.start_aio(ctx, Mode::LoaderStock);
            }
        }
    }

    /// After a step: what comes next.
    fn aio_done(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, mode: Mode) {
        let full = Some(ui.available_width());
        match mode {
            Mode::Check => {
                if self.confirm_switch {
                    self.aio_install_confirm(ui, ctx);
                    return;
                }
                let ready = self.aio_ready();
                if button(ui, "Install fpvOS", Look::Solid, ready, full) {
                    self.confirm_switch = true;
                    return;
                }
            }
            Mode::Bank1 if aio::switch_allowed() => {
                if !self.confirm_switch {
                    if button(ui, "Test start from RAM  (writes nothing)", Look::Outline, self.aio_ready(), full) {
                        self.start_aio(ctx, Mode::RamBoot);
                        return;
                    }
                    ui.add_space(8.0);
                    if button(ui, "Switch to fpvOS", Look::Solid, self.aio_ready(), full) {
                        self.confirm_switch = true;
                    }
                } else {
                    note_box(ui, WARN, |ui| {
                        ui.label(caps("Switch the AIO to fpvOS?", 12.0, WARN));
                        ui.label(body(
                            "From the next power cycle the AIO starts fpvOS instead of stock. Stock stays on its own bank. If fpvOS does not come up on USB, the way back may need the serial console.",
                            13.5,
                            TEXT,
                        ));
                    });
                    ui.add_space(10.0);
                    let half = Some((ui.available_width() - 10.0) / 2.0);
                    let mut go = false;
                    ui.horizontal(|ui| {
                        if button(ui, "Cancel", Look::Outline, true, half) {
                            self.confirm_switch = false;
                        }
                        go = button(ui, "Yes, switch", Look::Solid, true, half);
                    });
                    if go {
                        self.start_aio(ctx, Mode::Select);
                        return;
                    }
                }
            }
            Mode::Bank1 => {
                if button(ui, "Test start from RAM  (writes nothing)", Look::Solid, self.aio_ready(), full) {
                    self.start_aio(ctx, Mode::RamBoot);
                    return;
                }
                ui.add_space(10.0);
                note_box(ui, DATA, |ui| {
                    ui.label(body(
                        "Switching the AIO to fpvOS comes once it has been proven on a unit. Until then the AIO keeps starting stock, with fpvOS ready on its spare bank.",
                        13.5,
                        TEXT,
                    ));
                });
            }
            Mode::RamBoot | Mode::LoaderStock | Mode::LoaderLog | Mode::FpvosLoaderStock => {
                if button(ui, "Done", Look::Solid, true, full) {
                    self.reset();
                }
                return;
            }
            Mode::Select | Mode::Install => {
                if !crate::aio_bundle::local_only() && button(ui, "Open the fpvOS web flasher", Look::Solid, true, full) {
                    engine::open_url(&crate::page::flasher_url());
                }
                ui.add_space(8.0);
                if link(ui, "Done", QUIET) {
                    self.reset();
                }
                return;
            }
        }
        if !self.confirm_switch {
            ui.add_space(8.0);
            if link(ui, "Done", QUIET) {
                self.reset();
                return;
            }
        }
        self.aio_restore_row(ui, ctx);
    }

    /// Windows: give stock's network back to Windows' own driver, for anyone
    /// who reaches stock with other tools (OpenSSH).
    fn aio_restore_row(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if !cfg!(target_os = "windows") {
            return;
        }
        ui.add_space(14.0);
        hline(ui);
        ui.add_space(10.0);
        if self.restore_rx.is_some() {
            state_word(ui, "Waiting for the Windows prompt", DATA, true);
        } else if link(ui, "Give the AIO's network back to Windows", QUIET) {
            self.start_restore(ctx);
        }
        ui.label(body(
            "For tools that reach stock over its network (ssh). This app then asks for its driver again next time.",
            12.5,
            FAINT,
        ));
        if let Some(r) = &self.restore_msg {
            ui.add_space(6.0);
            let (tint, text) = match r {
                Ok(m) => (ACCENT, m.to_string()),
                Err(e) => (ERROR, e.clone()),
            };
            note_box(ui, tint, |ui| {
                ui.label(body(text, 13.5, TEXT));
            });
        }
    }
}

/// Windows fallback when the driver could not be installed automatically.
fn zadig(ui: &mut egui::Ui, driver: &str) {
    ui.add_space(4.0);
    note_box(ui, WARN, |ui| {
        ui.spacing_mut().item_spacing.y = 5.0;
        ui.label(caps("Install it with Zadig", 12.0, WARN));
        let seen = if driver.is_empty() || driver == "no driver" {
            "no driver".to_string()
        } else {
            format!("the {driver} driver")
        };
        ui.label(body(
            format!("The automatic install didn't finish, and the bootloader still uses {seen}. Bind it once by hand:"),
            13.5,
            TEXT,
        ));
        ui.label(body("1.  Open Zadig.", 13.5, QUIET));
        ui.label(body("2.  Options › List All Devices, then pick “USB download gadget” (1D6B 0100).", 13.5, QUIET));
        ui.label(body("3.  Choose WinUSB and click Install Driver. This window carries on by itself.", 13.5, QUIET));
        if link(ui, "Get Zadig  ›", DATA) {
            engine::open_url("https://zadig.akeo.ie");
        }
    });
}

// ---- Design previews ----------------------------------------------------------

impl FlasherCompanionApp {
    /// `--demo STATE`: a screen with made-up data, for checking the design
    /// without hardware. No detection or USB runs.
    fn demo(&mut self, which: &str) -> Result<(), String> {
        use Mark::*;
        use Step::*;
        self.demo = true;
        let log: Vec<String> = [
            "firmware: fpvOS 2026.11.beta1 from https://gehee.github.io/fpvOS_flasher/preview/firmware/2026.11.beta1/fpvos-p1-gnd/vrx/fpvos.fwu",
            "firmware: checked, fpvOS 2026.11.beta1",
            "Rebooting into the bootloader via COM15…",
            "Waiting for the Artosyn USB download gadget…",
            "Bootloader detected — USB high speed.",
            "Bootloader verified: the stock 2.x one (4 fingerprints + dispatch table).",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let vrx = install::target("p1-gnd").and_then(|t| t.unit("vrx"));
        let all = |marks: &[Mark]| -> Vec<(Stage, Mark)> {
            [Stage::Download, Stage::Run(Authorize), Stage::Run(Reboot), Stage::Run(Verify), Stage::Run(Load),
             Stage::Run(Boot), Stage::Send, Stage::Install, Stage::Restart]
                .into_iter()
                .zip(marks.iter().copied())
                .collect()
        };
        match which {
            "idle" => {}
            "found" => self.detected = Detected::Stock(Board::SteadyDigital),
            "bootloader" => self.detected = Detected::Bootloader,
            "stock-p1" => self.detected = Detected::StockOneOf(&Board::STOCK_P1),
            "stock-p1-gnd" => {
                self.detected = Detected::Stock(Board::P1Gnd);
                self.unit_pick = vrx;
            }
            "fpvos" => {
                self.detected = Detected::Fpvos;
                self.probe = Probe::Known(Ok(install::FpvosUnit::Installed { hardware: "P1_SKY".into(), version: "2026.11.beta1".into() }));
            }
            "fpvos-leftover" => {
                self.detected = Detected::Fpvos;
                self.probe = Probe::Known(Ok(install::FpvosUnit::InstallerInMemory { hardware: "P1_GND".into() }));
            }
            "cancelled" => {
                self.detected = Detected::Stock(Board::SteadyDigital);
                self.notice = Some(CANCELLED.into());
            }
            "install-wait" => {
                self.phase = Phase::Running;
                self.run_board = Some(Board::P1Air);
                self.wrote = true;
                self.steps = all(&[Done, Done, Done, Done, Done, Done, Done, Active, Pending]);
                self.progress = Some(0.0);
                self.detail = "verifying and installing".into();
                self.stage_start = Instant::now().checked_sub(Duration::from_secs(12));
            }
            "auth" | "loading" | "installing" => {
                self.phase = Phase::Running;
                self.run_board = Some(Board::P1Gnd);
                self.unit_pick = vrx;
                self.log = log;
                if which == "auth" {
                    self.steps = all(&[Done, Active, Pending, Pending, Pending, Pending, Pending, Pending, Pending]);
                } else if which == "loading" {
                    self.steps = all(&[Done, Done, Done, Done, Active, Pending, Pending, Pending, Pending]);
                    self.progress = Some(0.54);
                    self.eta = Some(41.0);
                    self.show_log = true;
                } else {
                    self.steps = all(&[Done, Done, Done, Done, Done, Done, Active, Pending, Pending]);
                    self.progress = Some(0.42);
                    self.detail = "8.9 of 21.1 MB".into();
                }
            }
            "driver" => {
                self.phase = Phase::Running;
                self.run_board = Some(Board::SteadyDigital);
                self.steps = vec![
                    (Stage::Download, Done),
                    (Stage::Run(Reboot), Done),
                    (Stage::Run(Driver), Active),
                    (Stage::Run(Verify), Pending),
                    (Stage::Run(Load), Pending),
                    (Stage::Run(Boot), Pending),
                    (Stage::Send, Pending),
                    (Stage::Install, Pending),
                    (Stage::Restart, Pending),
                ];
                self.winusb = Some("HidUsb".into());
            }
            "done" => {
                self.phase = Phase::Done { dry_run: false };
                self.run_board = Some(Board::P1Gnd);
                self.unit_pick = vrx;
                self.done_message =
                    Some("fpvOS 2026.11.beta1 is installed on your P1 HD VRX (Standard or Nano), and it restarted on it.".into());
            }
            "dry" => {
                self.dry_run = true;
                self.phase = Phase::Done { dry_run: true };
                self.run_board = Some(Board::SteadyDigital);
            }
            "failed" | "failed-install" => {
                self.run_board = Some(Board::P1Gnd);
                self.unit_pick = vrx;
                self.log = log;
                self.show_log = true;
                if which == "failed" {
                    self.phase = Phase::Failed("The bootloader did not appear on USB within 30 seconds after the restart.".into());
                    self.steps = all(&[Done, Done, Failed, Pending, Pending, Pending, Pending, Pending, Pending]);
                } else {
                    self.wrote = true;
                    self.phase = Phase::Failed("fpvOS could not install the firmware (-1): installation failed; inspect bank selection".into());
                    self.steps = all(&[Done, Done, Done, Done, Done, Done, Done, Failed, Pending]);
                }
                self.log_file = Some(std::path::PathBuf::from("C:\\Users\\pilot\\Downloads\\fpvOS-Flasher-Companion-20261127-050122.log"));
            }
            "aio-pick" => self.detected = Detected::Stock(Board::P1Air),
            "aio-fpvos" | "aio-stock-confirm" | "p1-fpvos" => {
                self.detected = Detected::Fpvos;
                let hardware = if which == "p1-fpvos" { "P1_SKY" } else { "P1_AIO" };
                self.probe = Probe::Known(Ok(install::FpvosUnit::Installed { hardware: hardware.into(), version: "2026.11.beta1".into() }));
                self.confirm_stock = which == "aio-stock-confirm";
            }
            "aio-stocking" => {
                self.phase = Phase::Running;
                self.run_board = Some(Board::P1Aio);
                self.stock_return = true;
                self.steps = vec![(Stage::Stock, Done), (Stage::StockRestart, Active)];
                self.detail = "Restarting on stock".into();
                self.stage_start = Instant::now().checked_sub(Duration::from_secs(9));
                self.log = vec!["  0.0s  fpvOS Flasher Companion 0.1.1 on windows x86_64, BETAFPV P1 AIO back to stock".into()];
            }
            "aio-stocked" => {
                self.run_board = Some(Board::P1Aio);
                self.stock_return = true;
                self.phase = Phase::Returned("The unit is back on its stock firmware. fpvOS stays on its other bank, unused.".into());
                self.log = vec!["  0.0s  fpvOS Flasher Companion 0.1.1 on windows x86_64, BETAFPV P1 AIO back to stock".into()];
                self.log_file = Some(std::path::PathBuf::from("C:\\Users\\pilot\\Downloads\\fpvOS-Flasher-Companion-20261130-210122.log"));
            }
            "aio-ready" => {
                self.detected = Detected::Stock(Board::P1Air);
                self.board_pick = Some(Board::P1Aio);
                self.aio_password = "password".into();
            }
            "aio-sending" | "aio-writing" => {
                self.phase = Phase::Running;
                self.run_board = Some(Board::P1Aio);
                self.aio_mode = Some(Mode::Bank1);
                self.log = vec![
                    "fpvOS Flasher Companion 0.1.1 on windows x86_64, BETAFPV P1 AIO install step \"bank1\"".into(),
                    "P1 AIO install bundle: 5765120 bytes".into(),
                    "Connecting to the AIO over USB...".into(),
                    "Connected (host key SHA256 3f1a…).".into(),
                ];
                let aio = |m: &[Mark]| -> Vec<(Stage, Mark)> {
                    [Connect, Send, Check, Write].into_iter().map(Stage::Run).zip(m.iter().copied()).collect()
                };
                if which == "aio-sending" {
                    self.steps = aio(&[Done, Active, Pending, Pending]);
                    self.progress = Some(0.42);
                } else {
                    self.steps = aio(&[Done, Done, Done, Active]);
                    self.detail = "writing rootfs.squashfs to userapp1".into();
                    self.stage_start = Instant::now().checked_sub(Duration::from_secs(40));
                }
            }
            "aio-checked" | "aio-written" | "aio-switch" | "aio-switched" => {
                self.run_board = Some(Board::P1Aio);
                self.aio_password = "password".into();
                let mode = match which {
                    "aio-checked" => Mode::Check,
                    "aio-switched" => Mode::Select,
                    _ => Mode::Bank1,
                };
                self.aio_mode = Some(mode);
                self.phase = Phase::Installed(mode);
                if which == "aio-switch" {
                    aio::allow_switch();
                    self.confirm_switch = true;
                }
            }
            "aio-loader" | "aio-loader-confirm" => {
                self.detected = Detected::Bootloader;
                self.board_pick = Some(Board::P1Aio);
                self.confirm_switch = which == "aio-loader-confirm";
            }
            "aio-ramboot" => {
                self.phase = Phase::Running;
                self.run_board = Some(Board::P1Aio);
                self.aio_mode = Some(Mode::RamBoot);
                self.steps = [Connect, Send, Check, Reboot, Verify, Load, Boot]
                    .into_iter()
                    .map(Stage::Run)
                    .zip([Done, Done, Done, Done, Done, Active, Pending])
                    .collect();
                self.progress = Some(0.6);
            }
            "aio-rambooted" | "aio-loader-stocked" | "aio-loader-logged" => {
                self.run_board = Some(Board::P1Aio);
                let mode = match which {
                    "aio-rambooted" => Mode::RamBoot,
                    "aio-loader-stocked" => Mode::LoaderStock,
                    _ => Mode::LoaderLog,
                };
                self.aio_mode = Some(mode);
                self.phase = Phase::Installed(mode);
            }
            "aio-failed" => {
                self.run_board = Some(Board::P1Aio);
                self.aio_mode = Some(Mode::Bank1);
                self.steps = vec![(Stage::Run(Connect), Done), (Stage::Run(Send), Done), (Stage::Run(Check), Failed), (Stage::Run(Write), Pending)];
                self.phase = Phase::Failed(
                    "The installer stopped: flash layout differs from stock 2.1.2's (/proc/mtd). Nothing was written.".into(),
                );
                self.show_log = true;
            }
            other => return Err(format!("unknown --demo state: {other}")),
        }
        Ok(())
    }
}

pub struct Options {
    pub dry_run: bool,
    pub demo: Option<String>,
    pub screenshot: Option<String>,
}

pub fn run(opts: Options) -> Result<(), String> {
    let mut app = FlasherCompanionApp::new(opts.dry_run, opts.screenshot.map(Shot::new));
    if let Some(state) = &opts.demo {
        app.demo(state)?;
    }
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([600.0, 720.0])
        .with_min_inner_size([440.0, 520.0])
        .with_title("fpvOS Flasher Companion")
        // Dock / taskbar icon while running (the bundle and exe carry their own).
        .with_icon(
            eframe::icon_data::from_png_bytes(include_bytes!("../packaging/icon.png")).expect("packaging/icon.png"),
        );
    if cfg!(target_os = "macos") {
        // Content runs under a transparent title bar, as native Mac apps do.
        viewport = viewport.with_fullsize_content_view(true).with_titlebar_shown(false).with_title_shown(false);
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native(
        "fpvOS Flasher Companion",
        options,
        Box::new(move |cc| {
            setup(&cc.egui_ctx);
            #[cfg(target_os = "windows")]
            dark_title_bar(cc);
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| e.to_string())
}

/// Windows keeps its own title bar (the window buttons, snapping): painted the
/// app's background and white text, so the window reads as the Mac one does,
/// whose content runs under a transparent title bar. Windows 11 takes the
/// colours; Windows 10 (1809 and later) takes the dark mode alone.
#[cfg(target_os = "windows")]
fn dark_title_bar(cc: &eframe::CreationContext<'_>) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(hwnd: isize, attribute: u32, value: *const std::ffi::c_void, size: u32) -> i32;
    }
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_CAPTION_COLOR: u32 = 35;
    const DWMWA_TEXT_COLOR: u32 = 36;
    let Ok(handle) = cc.window_handle() else { return };
    let RawWindowHandle::Win32(w) = handle.as_raw() else { return };
    let hwnd = w.hwnd.get();
    let colorref = |c: Color32| u32::from(c.r()) | u32::from(c.g()) << 8 | u32::from(c.b()) << 16;
    let dark: i32 = 1;
    let caption = colorref(GROUND);
    let text = colorref(TEXT);
    unsafe {
        DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, (&dark as *const i32).cast(), 4);
        DwmSetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR, (&caption as *const u32).cast(), 4);
        DwmSetWindowAttribute(hwnd, DWMWA_TEXT_COLOR, (&text as *const u32).cast(), 4);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(d: Detected, pick: Option<Board>) -> FlasherCompanionApp {
        let mut a = FlasherCompanionApp::new(false, None);
        a.detected = d;
        a.board_pick = pick;
        a
    }

    #[test]
    fn a_stock_p1_air_may_be_an_aio_and_the_user_says() {
        // Same over USB: both offered, nothing ready until one is chosen.
        let a = app(Detected::Stock(Board::P1Air), None);
        assert!(a.options() == vec![Board::P1Air, Board::P1Aio]);
        assert!(a.ready_board().is_none() && !a.is_aio());
        let a = app(Detected::Stock(Board::P1Air), Some(Board::P1Aio));
        assert!(a.ready_board() == Some(Board::P1Aio) && a.is_aio());
        let a = app(Detected::Stock(Board::P1Air), Some(Board::P1Air));
        assert!(a.ready_board() == Some(Board::P1Air) && !a.is_aio());
        // A pick that is not on offer counts for nothing.
        let a = app(Detected::Stock(Board::P1Air), Some(Board::P1Gnd));
        assert!(a.ready_board().is_none());
    }

    #[test]
    fn units_that_say_what_they_are_need_no_choice() {
        for b in [Board::SteadyDigital, Board::P1Gnd] {
            let a = app(Detected::Stock(b), None);
            assert!(a.options().is_empty() && a.ready_board() == Some(b));
        }
        // An unknown P1 may be any of them; the AIO is not offered for a
        // unit on fpvOS (the web flasher's), and in the bootloader only for
        // its loader steps.
        let a = app(Detected::StockOneOf(&Board::STOCK_P1), None);
        assert!(a.options().contains(&Board::P1Aio));
        // a unit in its loader may be a P1 AIO too (its kernel log, its way back
        // to stock); choosing it shows the loader's own steps, never an install
        assert!(app(Detected::Bootloader, None).options().contains(&Board::P1Aio));
        assert!(app(Detected::Bootloader, Some(Board::P1Aio)).is_aio());
        assert!(app(Detected::Fpvos, Some(Board::P1Aio)).ready_board().is_none());
        assert!(app(Detected::None, Some(Board::P1Aio)).ready_board().is_none());
    }

    #[test]
    fn utc_now_is_a_plain_date_and_time() {
        let now = super::utc_now();
        assert_eq!(now.len(), 19, "{now}");
        assert!(now.starts_with("20"), "{now}");
        let year: i32 = now[..4].parse().unwrap();
        let month: u32 = now[5..7].parse().unwrap();
        let day: u32 = now[8..10].parse().unwrap();
        assert!(year >= 2026 && (1..=12).contains(&month) && (1..=31).contains(&day), "{now}");
        assert_eq!(&now[10..11], " ");
    }
}
