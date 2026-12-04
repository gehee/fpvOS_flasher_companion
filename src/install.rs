//! Installing fpvOS on a unit in fpvOS recovery mode, as the web flasher does:
//! the firmware from the flasher's own catalog (or a file), checked, sent to
//! the recovery's updater over its serial port, installed, and the unit
//! restarted and checked to run it.
//!
//! The wire protocol is the vendor PC tool's, which fpvOS's updater speaks
//! (fpvOS br-external/package/fpvos-update/src/receiver.c); the steps are the
//! web flasher's (fpvOS_flasher stages/fpvos.js), with the same checks. This
//! module knows nothing of USB loading or the window: it runs on a thread and
//! reports through a callback, so the GUI, the command line and the tests
//! share it.

use crate::hash::{crc32, md5, sha256};
use crate::json::{self, Json};
use crate::serial::{self, Port};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

// ---- What is installed where ----------------------------------------------

/// A board fpvOS installs on from recovery: what its updater answers, and the
/// bundle it takes (fpvOS's backends/<board>/profile.json; the flasher's
/// devices/fpvos-*.js).
pub struct Target {
    pub id: &'static str,
    /// The flasher catalog's device id.
    pub device: &'static str,
    pub board_id: u32,
    pub max_size: usize,
    pub names: [&'static str; 3],
    pub limits: [usize; 3],
    pub hardware: &'static str,
    pub serial: &'static str,
    /// Boards whose bundles differ per unit (the P1 ground units' screen).
    pub units: &'static [Unit],
}

pub struct Unit {
    pub id: &'static str,
    pub name: &'static str,
    /// What the unit's device tree calls the board, ended by its NUL: a
    /// whole name, so the goggles are not the Pro.
    pub compatible: &'static str,
}

pub const P1_GND_UNITS: &[Unit] = &[
    Unit { id: "goggles", name: "VR04 HD FPV Goggles", compatible: "betafpv,p1-goggle\0" },
    Unit { id: "goggles-pro", name: "VR04 HD Pro FPV Goggles", compatible: "betafpv,p1-goggle-pro\0" },
    Unit { id: "vrx", name: "P1 HD VRX (Standard or Nano)", compatible: "betafpv,p1-nano-vrx\0" },
];

pub const TARGETS: &[Target] = &[
    Target {
        id: "p1-air",
        device: "fpvos-p1-air",
        board_id: 1345409867,
        max_size: 16777216,
        names: ["kernel.img", "betafpv-p1-air.dtb", "rootfs.cpio.gz"],
        limits: [6291456, 65536, 8388608],
        hardware: "P1_SKY",
        serial: "fpvos-p1-air",
        units: &[],
    },
    Target {
        id: "p1-gnd",
        device: "fpvos-p1-gnd",
        board_id: 1345406788,
        max_size: 25165824,
        names: ["kernel.img", "p1-gnd.dtb", "rootfs.cpio.gz"],
        limits: [6291456, 61440, 16777216],
        hardware: "P1_GND",
        serial: "fpvos-p1-gnd",
        units: P1_GND_UNITS,
    },
    Target {
        id: "steadydigital",
        device: "fpvos-steadydigital",
        board_id: 21316,
        max_size: 33554432,
        names: ["kernel.img", "skyzone-steadydigital.dtb", "rootfs.squashfs"],
        limits: [6291456, 65536, 25165824],
        hardware: "SteadyDigital",
        serial: "fpvos-steadydigital",
        units: &[],
    },
];

pub fn target(id: &str) -> Option<&'static Target> {
    TARGETS.iter().find(|t| t.id == id)
}

impl Target {
    pub fn unit(&self, id: &str) -> Option<&'static Unit> {
        self.units.iter().find(|u| u.id == id)
    }
    fn matches(&self, info: &DeviceInfo) -> bool {
        info.name == "fpvOS updater" && info.hardware == self.hardware && info.serial == self.serial && info.status == 0
    }
}

// ---- Progress -------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step {
    Download,
    Connect,
    Send,
    Install,
    Restart,
}

pub enum Update {
    Step(Step),
    /// Within the current step: done fraction (None: unknown) and what it is at.
    Progress(Option<f32>, String),
    Log(String),
}

pub type Report<'a> = &'a (dyn Fn(Update) + Sync);

/// What to install.
pub struct Plan {
    pub target: &'static Target,
    pub unit: Option<&'static Unit>,
    /// A local bundle; else the newest one in the catalog.
    pub file: Option<std::path::PathBuf>,
    /// The flasher page whose catalog to read (ends with '/'); None: this
    /// release's page, as the flasher's site names it (page.rs), else the one
    /// its version names (engine::FLASHER_URL).
    pub flasher: Option<String>,
}

// ---- Wire protocol --------------------------------------------------------

const MAGIC: u32 = 0x4152_544f; // "OTRA"
const VERSION: u16 = 3292;
const HEADER: usize = 36;
const CMD_UNKNOWN: u32 = 0;
const CMD_REBOOT: u32 = 3;
const CMD_FIND_DEVICE: u32 = 60;
const CMD_REMOTE_UPGRADE: u32 = 114;
const CMD_FILE_START: u32 = 115;
const CMD_FILE_DATA: u32 = 116;
const CMD_FILE_END: u32 = 117;
const CMD_UPGRADE_STATUS: u32 = 118;

fn cmd_name(cmd: u32) -> &'static str {
    match cmd {
        CMD_REBOOT => "REBOOT",
        crate::clock::CMD_SET_LOCATION => "SET_LOCATION",
        crate::clock::CMD_SET_TIME => "SET_TIME",
        CMD_FIND_DEVICE => "FIND_DEVICE",
        CMD_REMOTE_UPGRADE => "REMOTE_UPGRADE",
        CMD_FILE_START => "FILE_START",
        CMD_FILE_DATA => "FILE_DATA",
        CMD_FILE_END => "FILE_END",
        CMD_UPGRADE_STATUS => "UPGRADE_STATUS",
        _ => "a command",
    }
}

pub fn encode_frame(cmd: u32, seq: u32, retry: u32, payload: &[u8]) -> Vec<u8> {
    let mut f = vec![0u8; HEADER + payload.len()];
    f[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    f[4..6].copy_from_slice(&VERSION.to_le_bytes());
    f[6..8].copy_from_slice(&1u16.to_le_bytes()); // request
    f[10..12].copy_from_slice(&0xabcdu16.to_le_bytes());
    f[12..16].copy_from_slice(&cmd.to_le_bytes());
    f[16..18].copy_from_slice(&2u16.to_le_bytes()); // binary
    f[20..24].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    f[24..28].copy_from_slice(&seq.to_le_bytes());
    f[28..32].copy_from_slice(&retry.to_le_bytes());
    f[HEADER..].copy_from_slice(payload);
    let crc = crc32(&f);
    f[32..36].copy_from_slice(&crc.to_le_bytes());
    f
}

#[derive(Debug)]
pub struct Frame {
    pub kind: u16,
    pub cmd: u32,
    pub seq: u32,
    pub payload: Vec<u8>,
    pub crc_ok: bool,
}

/// Frames out of a byte stream; bytes before a magic are skipped.
pub fn take_frames(buf: &mut Vec<u8>) -> Vec<Frame> {
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        let Some(m) = buf[i..].windows(4).position(|w| w == b"OTRA").map(|p| p + i) else {
            i = buf.len().saturating_sub(3).max(i);
            break;
        };
        i = m;
        if buf.len() - i < HEADER {
            break;
        }
        let len = u32::from_le_bytes(buf[i + 20..i + 24].try_into().unwrap()) as usize;
        if len > 64 * 1024 {
            i += 1;
            continue;
        }
        if buf.len() - i < HEADER + len {
            break;
        }
        let mut head = buf[i..i + HEADER].to_vec();
        let crc = u32::from_le_bytes(head[32..36].try_into().unwrap());
        head[32..36].fill(0);
        let payload = buf[i + HEADER..i + HEADER + len].to_vec();
        let mut whole = head.clone();
        whole.extend_from_slice(&payload);
        out.push(Frame {
            kind: u16::from_le_bytes(head[6..8].try_into().unwrap()),
            cmd: u32::from_le_bytes(head[12..16].try_into().unwrap()),
            seq: u32::from_le_bytes(head[24..28].try_into().unwrap()),
            crc_ok: crc32(&whole) == crc,
            payload,
        });
        i += HEADER + len;
    }
    buf.drain(..i);
    out
}

fn i32_at(p: &[u8], off: usize) -> i32 {
    p.get(off..off + 4).map(|b| i32::from_le_bytes(b.try_into().unwrap())).unwrap_or(-1)
}

fn cstr(p: &[u8], off: usize, len: usize) -> String {
    let s = p.get(off.min(p.len())..(off + len).min(p.len())).unwrap_or(&[]);
    let end = s.iter().position(|&b| b == 0).unwrap_or(s.len());
    String::from_utf8_lossy(&s[..end]).into_owned()
}

fn put_cstr(p: &mut [u8], off: usize, len: usize, s: &str) {
    let b = s.as_bytes();
    let n = b.len().min(len - 1);
    p[off..off + n].copy_from_slice(&b[..n]);
}

#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub max_chunk: i32,
    pub sdk: String,
    pub name: String,
    pub firmware: String,
    pub serial: String,
    pub hardware: String,
    pub status: i32,
    pub detail: String,
}

fn parse_device_info(p: &[u8]) -> DeviceInfo {
    DeviceInfo {
        max_chunk: i32_at(p, 0),
        sdk: cstr(p, 4, 32),
        name: cstr(p, 36, 64),
        firmware: cstr(p, 104, 64),
        serial: cstr(p, 168, 32),
        hardware: cstr(p, 200, 32),
        status: i32_at(p, 232),
        detail: cstr(p, 236, 64),
    }
}

fn reboot_payload(mode: &str) -> Vec<u8> {
    let mut p = vec![0u8; 32];
    put_cstr(&mut p, 0, 32, mode);
    p
}

fn file_start_payload(md5hex: &str, length: usize, remote: &str, local: &str) -> Vec<u8> {
    let mut p = vec![0u8; 64 + 4 + 4 + 128 + 128];
    put_cstr(&mut p, 0, 64, md5hex);
    p[64..68].copy_from_slice(&(length as i32).to_le_bytes());
    p[68..72].copy_from_slice(&1i32.to_le_bytes());
    put_cstr(&mut p, 72, 128, remote);
    put_cstr(&mut p, 200, 128, local);
    p
}

enum ReqErr {
    Timeout(String),
    Lost(String),
    Other(String),
}

impl From<ReqErr> for String {
    fn from(e: ReqErr) -> String {
        match e {
            ReqErr::Timeout(s) | ReqErr::Lost(s) | ReqErr::Other(s) => s,
        }
    }
}

/// What USB shows, for the log when a port is lost (the app sets it: aio.rs).
pub static USB_REPORT: std::sync::OnceLock<fn() -> Vec<String>> = std::sync::OnceLock::new();

/// A control reply: status 0 and the unit's text, or its reason.
fn control_reply(cmd: u32, f: &Frame) -> Result<String, String> {
    let detail = cstr(&f.payload, 4, 64);
    if f.payload.len() != 68 {
        return Err(format!("The unit's reply to {} was damaged ({} bytes).", cmd_name(cmd), f.payload.len()));
    }
    let status = i32_at(&f.payload, 0);
    if status != 0 {
        let why = if detail.is_empty() { "no reason given".to_string() } else { detail };
        return Err(format!("fpvOS refused {} (status {status}): {why}.", cmd_name(cmd)));
    }
    Ok(detail)
}

struct Session {
    port: Box<dyn Port>,
    name: String,
    seq: u32,
    buf: Vec<u8>,
}

impl Session {
    fn new(port: Box<dyn Port>, name: &str) -> Session {
        Session { port, name: name.to_string(), seq: 1, buf: Vec::new() }
    }

    /// A request and its reply (matched on seq and command; a resend gets a
    /// new seq and a late reply to an earlier one still counts). Only
    /// replies with a good CRC count, as the flasher's strict fpvOS boards.
    fn request(&mut self, cmd: u32, payload: &[u8], timeout_ms: u64, retry_ms: u64) -> Result<Frame, ReqErr> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut seqs = Vec::new();
        let mut attempt = 0u32;
        loop {
            let seq = self.seq;
            self.seq = self.seq.wrapping_add(1);
            seqs.push(seq);
            self.port
                .write_all(&encode_frame(cmd, seq, attempt, payload))
                .map_err(|e| ReqErr::Lost(format!("Writing to the unit failed: {e}")))?;
            let resend_at = if retry_ms > 0 { Instant::now() + Duration::from_millis(retry_ms) } else { deadline };
            loop {
                for f in take_frames(&mut self.buf) {
                    if f.crc_ok && f.kind == 2 && seqs.contains(&f.seq) && (f.cmd == cmd || f.cmd == CMD_UNKNOWN) {
                        if f.cmd == CMD_UNKNOWN {
                            return Err(ReqErr::Other(format!("The unit does not know {}.", cmd_name(cmd))));
                        }
                        return Ok(f);
                    }
                }
                let now = Instant::now();
                if now >= deadline {
                    return Err(ReqErr::Timeout(format!("The unit did not answer {} on {}.", cmd_name(cmd), self.name)));
                }
                if now >= resend_at {
                    break;
                }
                let wait = (resend_at.min(deadline) - now).as_millis().min(200) as u32;
                let mut chunk = [0u8; 4096];
                let n = self.port.read(&mut chunk, wait.max(1)).map_err(ReqErr::Lost)?;
                self.buf.extend_from_slice(&chunk[..n]);
            }
            attempt += 1;
        }
    }

    fn device_info(&mut self, timeout_ms: u64) -> Result<DeviceInfo, ReqErr> {
        let f = self.request(CMD_FIND_DEVICE, &[], timeout_ms, 1500)?;
        Ok(parse_device_info(&f.payload))
    }

    /// A control request: status 0 and the unit's text, or its reason.
    fn control(&mut self, cmd: u32, payload: &[u8]) -> Result<String, String> {
        self.control_within(cmd, payload, 30_000, 0)
    }

    fn control_within(&mut self, cmd: u32, payload: &[u8], timeout_ms: u64, retry_ms: u64) -> Result<String, String> {
        let f = self.request(cmd, payload, timeout_ms, retry_ms)?;
        control_reply(cmd, &f)
    }
}

// ---- The bundle -----------------------------------------------------------

pub struct Bundle {
    pub bytes: Vec<u8>,
    pub label: String,
    pub md5: String,
    pub sha256: String,
}

impl std::fmt::Debug for Bundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Bundle({}, {} bytes, sha256 {})", self.label, self.bytes.len(), self.sha256)
    }
}

/// The FPVOSUP1 checks the web flasher makes (devices/fpvos-bundle.js): this
/// board, a full install, every field and component hash, and for a board with
/// a bundle per unit, the chosen unit's device tree.
pub fn check_bundle(bytes: Vec<u8>, t: &Target, unit: Option<&Unit>) -> Result<Bundle, String> {
    let u32_at = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
    if bytes.len() < 512 || &bytes[0..8] != b"FPVOSUP1" {
        return Err("This is not an fpvOS bundle (no FPVOSUP1 header).".into());
    }
    if u32_at(8) != 1 || u32_at(12) != t.board_id {
        return Err(format!("This bundle is for another board (board {}), not this one.", u32_at(12)));
    }
    if u32_at(88) != 0 || u32_at(20) != 3 {
        return Err("This bundle is not a full fpvOS install.".into());
    }
    if u32_at(16) as usize != bytes.len() || bytes.len() > t.max_size {
        return Err("The bundle's length is wrong: it is damaged or incomplete.".into());
    }
    let mut header = bytes[..512].to_vec();
    header[508..512].fill(0);
    if crc32(&header) != u32_at(508) {
        return Err("The bundle's header is damaged (CRC-32).".into());
    }
    let label_field = &bytes[24..88];
    let end = label_field.iter().position(|&b| b == 0).unwrap_or(0);
    if end == 0 || label_field[..end].iter().any(|&b| !(32..=126).contains(&b)) {
        return Err("The bundle's release name is damaged.".into());
    }
    let label = String::from_utf8_lossy(&label_field[..end]).into_owned();
    let zeros = |r: std::ops::Range<usize>| bytes[r].iter().all(|&b| b == 0);
    if !zeros(92..96) || !zeros(408..508) || !zeros(96 + 3 * 104..408) {
        return Err("The bundle has unexpected header fields.".into());
    }
    let mut offset = 512;
    let mut dtb = None;
    for (i, name) in t.names.iter().enumerate() {
        let at = 96 + i * 104;
        let length = u32_at(at + 32) as usize;
        let hash = String::from_utf8_lossy(&bytes[at + 36..at + 100]).into_owned();
        let name_ok = bytes[at..at + name.len()] == *name.as_bytes() && zeros(at + name.len()..at + 32);
        if !name_ok
            || u32_at(at + 100) != 0
            || length == 0
            || length > t.limits[i]
            || hash.len() != 64
            || !hash.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || offset + length > bytes.len()
        {
            return Err(format!("The bundle's {name} entry is invalid."));
        }
        if sha256(&bytes[offset..offset + length]) != hash {
            return Err(format!("The bundle's {name} is damaged (SHA-256)."));
        }
        if name.ends_with(".dtb") {
            dtb = Some(offset..offset + length);
        }
        offset += length;
    }
    if offset != bytes.len() {
        return Err("The bundle has missing or extra bytes.".into());
    }
    if let (Some(u), Some(range)) = (unit, dtb) {
        let tree = &bytes[range];
        if !tree.windows(u.compatible.len()).any(|w| w == u.compatible.as_bytes()) {
            return Err(format!("This bundle is not the one for the {}.", u.name));
        }
    }
    Ok(Bundle { md5: md5(&bytes), sha256: sha256(&bytes), label, bytes })
}

// ---- The catalog and the download -----------------------------------------

pub struct Release {
    pub release: String,
    pub url: String,
    pub size: usize,
    pub md5: String,
}

/// A catalog's link, as the page resolves it (new URL(link, catalog)): a full
/// URL as it is, else beside the catalog. Enough for what a catalog holds: a
/// path relative to its folder, or a URL of its own (a gist's file).
pub fn resolve(catalog_url: &str, link: &str) -> String {
    if link.contains("://") {
        return link.to_string();
    }
    let dir = catalog_url.rfind('/').map_or("", |i| &catalog_url[..=i]);
    format!("{dir}{link}")
}

/// The catalog a page points at, if it does: a page whose firmware/catalog.json
/// is {"catalog": URL} (a test page whose catalog lives in a gist) hands off to
/// that catalog, followed once.
pub fn catalog_pointer(catalog: &Json, catalog_url: &str) -> Option<String> {
    let link = catalog.get("catalog")?.str()?;
    catalog.get("releases").is_none().then(|| resolve(catalog_url, link))
}

/// The newest release in the catalog with an image for this board (and unit),
/// as the page offers it first; its file resolved against the catalog's URL.
pub fn pick_release(catalog: &Json, catalog_url: &str, t: &Target, unit: Option<&Unit>) -> Option<Release> {
    for r in catalog.get("releases")?.arr() {
        for image in r.get("images").map(Json::arr).unwrap_or(&[]) {
            let for_board = image.get("devices").map(Json::arr).unwrap_or(&[]).iter().any(|d| d.str() == Some(t.device));
            let for_unit = image.get("unit").and_then(Json::str) == unit.map(|u| u.id);
            if for_board && for_unit {
                return Some(Release {
                    release: r.get("release")?.str()?.to_string(),
                    url: resolve(catalog_url, image.get("file")?.str()?),
                    size: image.get("size")?.num()? as usize,
                    md5: image.get("md5")?.str()?.to_string(),
                });
            }
        }
    }
    None
}

/// A download through the system's curl (in macOS, and in Windows 10 and
/// later): no TLS stack in this app. Progress from the file as it grows.
/// `site_only`: the URL must be on the flasher's site (page::on_site), over
/// https, and no redirect is followed, so nothing else is ever fetched.
fn download(url: &str, size: Option<usize>, site_only: bool, report: Report, cancel: &AtomicBool) -> Result<Vec<u8>, String> {
    if site_only && !crate::page::on_site(url) {
        return Err(format!("{url} is not on the fpvOS flasher's site ({}): not downloaded.", crate::page::SITE));
    }
    let dir = std::env::temp_dir();
    let path = dir.join(format!("fpvos-flasher-companion-{}-{}.part", std::process::id(), crc32(url.as_bytes())));
    let _ = std::fs::remove_file(&path);
    let follow: &[&str] = if site_only { &["--proto", "=https"] } else { &["-L"] };
    let mut curl = std::process::Command::new("curl");
    let mut child = crate::engine::quiet(&mut curl)
        .args(follow)
        .args(["-fsS", "--retry", "3", "--connect-timeout", "20", "-o"])
        .arg(&path)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("Could not start curl to download the firmware: {e}"))?;
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = std::fs::remove_file(&path);
            return Err("Cancelled.".into());
        }
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
            break s;
        }
        if let Some(total) = size {
            let got = std::fs::metadata(&path).map(|m| m.len() as usize).unwrap_or(0);
            report(Update::Progress(
                Some((got as f32 / total.max(1) as f32).min(1.0)),
                format!("{:.1} of {:.1} MB", got as f64 / 1e6, total as f64 / 1e6),
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    if !status.success() {
        let mut err = String::new();
        if let Some(mut e) = child.stderr.take() {
            use std::io::Read;
            let _ = e.read_to_string(&mut err);
        }
        let _ = std::fs::remove_file(&path);
        return Err(format!("The download failed ({}): {}", url, err.trim()));
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("Could not read the download: {e}"))?;
    let _ = std::fs::remove_file(&path);
    Ok(bytes)
}

/// The firmware to install: the plan's file, or the newest release in the
/// flasher's catalog, downloaded; checked either way.
pub fn firmware(plan: &Plan, report: Report, cancel: &AtomicBool) -> Result<Bundle, String> {
    let t = plan.target;
    let log = |s: String| report(Update::Log(s));
    if let Some(path) = &plan.file {
        log(format!("firmware: the file {}", path.display()));
        let bytes = std::fs::read(path).map_err(|e| format!("Could not read {}: {e}", path.display()))?;
        return check_bundle(bytes, t, plan.unit);
    }
    report(Update::Progress(None, "Looking for the newest fpvOS release".into()));
    // This release's page (plan.flasher None) in a build that names no page or
    // catalog of its own: every catalog and image comes from the flasher's
    // site, nowhere else.
    let site_only = plan.flasher.is_none() && !crate::page::overridden();
    let read = |url: &str| -> Result<Json, String> {
        let text = download(url, None, site_only, report, cancel)?;
        json::parse(&String::from_utf8_lossy(&text)).map_err(|e| format!("The firmware list is damaged: {e}"))
    };
    // FPVOS_CATALOG_URL at build time: a test build's own catalog (a gist's),
    // where its page publishes none; the page still opens as FLASHER_URL.
    let (mut catalog_url, mut catalog) = match (option_env!("FPVOS_CATALOG_URL"), &plan.flasher) {
        (Some(url), _) if !url.is_empty() => (url.to_string(), read(url)?),
        (_, Some(page)) => {
            let url = format!("{page}firmware/catalog.json");
            let c = read(&url)?;
            (url, c)
        }
        (_, None) => match crate::page::found() {
            Ok(f) => {
                log(format!("firmware: {} names {} for this release", crate::page::file_url(), f.page));
                (f.catalog_url(), f.catalog.clone())
            }
            Err(why) => {
                log(format!("firmware: {why}; this version's page, {}", crate::engine::FLASHER_URL));
                let url = format!("{}firmware/catalog.json", crate::engine::FLASHER_URL);
                let c = read(&url)?;
                (url, c)
            }
        },
    };
    if let Some(next) = catalog_pointer(&catalog, &catalog_url) {
        log(format!("firmware: {catalog_url} points at {next}"));
        catalog = read(&next)?;
        catalog_url = next;
    }
    let unit_name = plan.unit.map(|u| format!(" for the {}", u.name)).unwrap_or_default();
    let r = pick_release(&catalog, &catalog_url, t, plan.unit)
        .ok_or_else(|| format!("{catalog_url} lists no fpvOS release{unit_name} yet."))?;
    log(format!("firmware: fpvOS {} from {} ({} bytes, md5 {})", r.release, r.url, r.size, r.md5));
    let bytes = download(&r.url, Some(r.size), site_only, report, cancel)?;
    if bytes.len() != r.size || md5(&bytes) != r.md5 {
        return Err(format!("The downloaded firmware is not the one listed ({} bytes, md5 {}): try again.", bytes.len(), md5(&bytes)));
    }
    let b = check_bundle(bytes, t, plan.unit)?;
    log(format!("firmware: checked, fpvOS {}, sha256 {}", b.label, b.sha256));
    Ok(b)
}

// ---- Finding the unit -----------------------------------------------------

/// The recovery's serial port: the first candidate that answers as this board.
/// The start of find_unit's error when the unit's port stays held by another
/// program: the installer runs, so the window asks for the tabs to be closed
/// and goes on from there.
pub const PORT_BUSY: &str = "Another program has the unit's USB port open";

/// Since when a present port has refused us as in use: a few seconds of it is
/// someone else's open (the flasher page in a browser), not the unit
/// restarting, and the wait ends saying so.
#[derive(Default)]
struct BusyWatch {
    since: Option<Instant>,
}

impl BusyWatch {
    fn see(&mut self, busy: Option<&str>, now: Instant) -> Option<String> {
        let Some(name) = busy else {
            self.since = None;
            return None;
        };
        let since = *self.since.get_or_insert(now);
        (now.duration_since(since) >= Duration::from_secs(3)).then(|| {
            format!(
                "{PORT_BUSY} ({name}): most likely the fpvOS flasher page in your browser. \
                 The installer is running on the unit and waits for this app."
            )
        })
    }
}

fn find_unit(t: &Target, within: Duration, report: Report, cancel: &AtomicBool) -> Result<(Session, DeviceInfo), String> {
    let log = |s: String| report(Update::Log(s));
    let deadline = Instant::now() + within;
    let mut said = std::collections::HashSet::new();
    let mut watch = BusyWatch::default();
    loop {
        let mut busy = None;
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled.".into());
        }
        for name in serial::candidates() {
            let port = match serial::open(&name) {
                Ok(p) => p,
                Err(e) => {
                    // a port that went (the unit restarting) is no news
                    if serial::present(&name) && said.insert(format!("{name}{e}")) {
                        log(format!("connect: {e}"));
                    }
                    if e.contains(serial::BUSY) && serial::present(&name) {
                        busy = Some(name.clone());
                    }
                    continue;
                }
            };
            let mut s = Session::new(port, &name);
            match s.device_info(4000) {
                Ok(info) if t.matches(&info) => {
                    log(format!(
                        "connect: {name}: {} (hw {}, sn {}), detail \"{}\", sdk \"{}\", firmware {}, chunk {}",
                        info.name, info.hardware, info.serial, info.detail, info.sdk, info.firmware, info.max_chunk
                    ));
                    return Ok((s, info));
                }
                Ok(info) => {
                    if said.insert(format!("{name}{}{}", info.name, info.hardware)) {
                        log(format!("connect: {name} is {} (hw {}), not this unit's installer", info.name, info.hardware));
                    }
                }
                Err(e) => {
                    let e = String::from(e);
                    if said.insert(format!("{name}{e}")) {
                        log(format!("connect: {name}: {e}"));
                    }
                }
            }
        }
        if let Some(e) = watch.see(busy.as_deref(), Instant::now()) {
            return Err(e);
        }
        if Instant::now() >= deadline {
            return Err(
                "The unit's fpvOS installer did not answer on USB. Unplug it and its power, plug it back in, and start again."
                    .into(),
            );
        }
        std::thread::sleep(Duration::from_millis(1000));
    }
}

/// What a unit on fpvOS's USB id (1d6b:0104) is: fpvOS installed (it reports
/// the SHA-256 of the bundle it runs), or fpvOS's installer still in its
/// memory from an attempt that did not finish (it reports no bundle).
#[derive(Clone, Debug, PartialEq)]
pub enum FpvosUnit {
    Installed { hardware: String, version: String },
    InstallerInMemory { hardware: String },
}

pub fn classify(info: &DeviceInfo) -> FpvosUnit {
    let installed = info.firmware.len() == 64 && info.firmware.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        // The P1 AIO has no installer in memory: its updater is installed
        // fpvOS, which reports no bundle until its first update (one put on
        // from stock carries no record of it).
        || info.hardware == P1_AIO;
    if installed {
        FpvosUnit::Installed { hardware: info.hardware.clone(), version: info.sdk.clone() }
    } else {
        FpvosUnit::InstallerInMemory { hardware: info.hardware.clone() }
    }
}

/// Asks the first port that answers as fpvOS's updater what it is. Once, not
/// in a loop: the port is the web flasher's too, and a held port only says so.
pub fn probe() -> Result<FpvosUnit, String> {
    let mut last = "no serial port of the unit was found".to_string();
    for name in serial::candidates() {
        let port = match serial::open(&name) {
            Ok(p) => p,
            Err(e) => {
                last = e;
                continue;
            }
        };
        let mut s = Session::new(port, &name);
        match s.device_info(3000) {
            Ok(info) if info.name == "fpvOS updater" => return Ok(classify(&info)),
            Ok(_) => {}
            Err(e) => last = String::from(e),
        }
    }
    Err(last)
}

/// What fpvOS's updater calls the P1 AIO.
pub const P1_AIO: &str = "P1_AIO";

/// The boards whose fpvOS keeps stock on its other bank and switches back to
/// it on the updater's "stock" request (the web flasher's stockReturn
/// 'bank'): the P1 AIO and the P1 Air.
pub const STOCK_BANK: [&str; 2] = [P1_AIO, "P1_SKY"];

/// The unit running installed fpvOS with stock on its other bank, on its
/// updater's port.
fn find_stock_bank_unit(log: &dyn Fn(String)) -> Result<Session, String> {
    let mut found = None;
    let mut last = "No serial port of the unit was found: is it plugged in and running fpvOS?".to_string();
    for name in serial::candidates() {
        let port = match serial::open(&name) {
            Ok(p) => p,
            Err(e) => {
                log(format!("stock: {name}: {e}"));
                last = e;
                continue;
            }
        };
        let mut s = Session::new(port, &name);
        match s.device_info(4000) {
            Ok(info) => {
                log(format!(
                    "stock: {name}: {} (hw {}, sn {}), detail \"{}\", sdk \"{}\", firmware \"{}\", status {}",
                    info.name, info.hardware, info.serial, info.detail, info.sdk, info.firmware, info.status
                ));
                // installed fpvOS only: an installer in memory (the P1 Air's
                // recovery) goes back to stock by unplugging the unit
                if info.name == "fpvOS updater" && STOCK_BANK.contains(&info.hardware.as_str()) && matches!(classify(&info), FpvosUnit::Installed { .. }) {
                    found = Some(s);
                    break;
                }
                last = format!("{name} is {} ({}), not a P1 AIO or P1 Air running fpvOS.", info.name, info.hardware);
            }
            Err(e) => {
                let e = String::from(e);
                log(format!("stock: {name}: {e}"));
                last = e;
            }
        }
    }
    found.ok_or(last)
}

/// Ask fpvOS's updater to restart the unit into its USB loader (fpvOS images
/// from 2026-12-04 on, on a P1 AIO: it writes nothing). Err: refused (an
/// older image has no such request, and says "invalid command or state"),
/// or the unit could not be reached.
pub fn ask_for_loader(log: &dyn Fn(String)) -> Result<(), String> {
    let mut s = find_stock_bank_unit(log)?;
    match s.request(CMD_REBOOT, &reboot_payload("loader"), 30_000, 0) {
        Ok(f) => control_reply(CMD_REBOOT, &f).map(|detail| log(format!("loader: {detail}"))),
        // lost as it restarts: it may well be on its way
        Err(ReqErr::Lost(e)) | Err(ReqErr::Timeout(e)) => {
            log(format!("loader: no answer ({e}): the unit may be restarting"));
            Ok(())
        }
        Err(ReqErr::Other(e)) => Err(e),
    }
}

/// A unit on fpvOS back to stock (a STOCK_BANK board: the P1 AIO, the P1
/// Air): its updater's "stock" request, which checks stock's bank is intact,
/// selects it and restarts; then the unit is awaited until `on_stock` says it is
/// back on stock's USB. Every answer goes to the log. Ok: what to tell the
/// user.
pub fn return_to_stock(report: Report, on_stock: &dyn Fn() -> bool) -> Result<String, String> {
    let log = |s: String| report(Update::Log(s));
    report(Update::Step(Step::Connect));
    report(Update::Progress(None, "Looking for the unit's fpvOS updater".into()));
    let mut unit = Some(find_stock_bank_unit(&log)?);
    report(Update::Progress(None, "fpvOS checks stock's bank and selects it".into()));
    // The unit checks stock's bank and selects it (the AIO erases 20 KiB of
    // NOR) before it answers, then restarts. An answer lost as it restarts
    // is no refusal: stock may already be selected, so watch for it.
    let mut resets = 0;
    loop {
    let Some(s) = unit.as_mut() else { break };
    match s.request(CMD_REBOOT, &reboot_payload("stock"), 60_000, 0) {
        Ok(f) => {
            let (status, detail) = (i32_at(&f.payload, 0), cstr(&f.payload, 4, 64));
            if f.payload.len() != 68 {
                log(format!("stock: a damaged answer ({} bytes): watching for stock", f.payload.len()));
            } else if status != 0 {
                let why = if detail.is_empty() { "no reason given".to_string() } else { detail };
                log(format!("stock: refused (status {status}): {why}"));
                return Err(format!(
                    "fpvOS did not return the unit to stock: {why}. Unplug it and plug it back in: it starts fpvOS again, unless that message says stock may start. Send the log."
                ));
            } else {
                log(format!("stock: {detail}"));
            }
        }
        Err(ReqErr::Other(e)) => {
            log(format!("stock: {e}"));
            return Err(format!("{e} Nothing was changed: the unit still runs fpvOS."));
        }
        // The port was lost under the request: either it reset (seen on
        // Windows at first contact) and the unit never got it, or the unit
        // is already restarting. A unit that answers again as fpvOS is asked
        // again (asking twice is harmless); one that stays away is watched.
        Err(ReqErr::Lost(e)) if resets < 3 => {
            resets += 1;
            log(format!("stock: the port was lost ({e}); looking for the unit again (attempt {resets})"));
            for line in USB_REPORT.get().map(|f| f()).unwrap_or_default() {
                log(format!("stock: {line}"));
            }
            // the lost port's handle would keep its name from coming back
            unit = None;
            let quiet = |_: String| {};
            let until = Instant::now() + Duration::from_secs(8);
            let again = loop {
                std::thread::sleep(Duration::from_millis(1500));
                match find_stock_bank_unit(&quiet) {
                    Ok(s) => break Some(s),
                    Err(_) if Instant::now() < until => {}
                    Err(_) => break None,
                }
            };
            match again {
                Some(found) => {
                    log("stock: the unit still runs fpvOS: asking again".into());
                    unit = Some(found);
                    continue;
                }
                None => log("stock: the unit did not come back as fpvOS: it may be restarting; watching for stock".into()),
            }
        }
        Err(ReqErr::Lost(e)) | Err(ReqErr::Timeout(e)) => {
            log(format!("stock: no answer ({e}): the unit may be restarting; watching for stock"));
        }
    }
    break;
    }
    report(Update::Step(Step::Restart));
    report(Update::Progress(None, "Restarting on stock".into()));
    if let Some(mut s) = unit {
        if let Err(e) = wait_gone(&mut s, Duration::from_secs(30)) {
            log(format!("stock: {e}"));
        }
    }
    // stock's own USB functions (1d6b:0101), as detection sees them
    let deadline = Instant::now() + Duration::from_secs(120);
    while Instant::now() < deadline {
        if on_stock() {
            log("stock: the unit is back on its stock firmware's USB".into());
            return Ok("The unit is back on its stock firmware. fpvOS stays on its other bank, unused.".into());
        }
        std::thread::sleep(Duration::from_millis(1000));
    }
    log("stock: stock's USB did not appear within 2 minutes".into());
    Err("Stock's USB did not appear within 2 minutes of the request. Unplug the unit and plug it back in: if it starts stock, it went back; if it starts fpvOS, nothing was changed. Send the log either way.".into())
}

/// Until the unit's port is gone (it restarts), at most `within`.
fn wait_gone(s: &mut Session, within: Duration) -> Result<(), String> {
    let deadline = Instant::now() + within;
    let mut buf = [0u8; 256];
    while Instant::now() < deadline {
        if !serial::present(&s.name) {
            return Ok(());
        }
        if s.port.read(&mut buf, 200).is_err() {
            return Ok(());
        }
    }
    Err("The unit did not restart.".into())
}

// ---- The install ----------------------------------------------------------

/// The firmware, then the install.
pub fn run(plan: &Plan, report: Report, cancel: &AtomicBool) -> Result<String, String> {
    report(Update::Step(Step::Download));
    let bundle = firmware(plan, report, cancel)?;
    install(plan, &bundle, report, cancel)
}

/// BUNDLE onto the unit, which runs fpvOS's installer (its updater in
/// memory, or installed fpvOS): update mode, send, install, restart, check.
pub fn install(plan: &Plan, bundle: &Bundle, report: Report, cancel: &AtomicBool) -> Result<String, String> {
    let t = plan.target;
    let log = |s: String| report(Update::Log(s));
    let cancelled = || if cancel.load(Ordering::Relaxed) { Err("Cancelled.".to_string()) } else { Ok(()) };
    cancelled()?;

    report(Update::Step(Step::Connect));
    report(Update::Progress(None, "Waiting for the unit's installer".into()));
    // The installer's port can answer once and then reset while the unit is
    // still starting (seen on Windows: the first write after the greeting
    // failed with error 31). Nothing has been sent yet, so find it again.
    let first_contact = Instant::now() + Duration::from_secs(120);
    let mut resets = 0;
    let (mut s, info) = loop {
        let (mut s, _) = find_unit(t, Duration::from_secs(90), report, cancel)?;
        // Update mode: the recovery is in it from the start; installed fpvOS
        // restarts into it.
        let lost = match s.request(CMD_REBOOT, &reboot_payload("clean"), 30_000, 0) {
            Ok(f) => {
                let detail = control_reply(CMD_REBOOT, &f)?;
                if detail.starts_with("rebooting into ") {
                    log(format!("connect: {detail}"));
                    report(Update::Progress(None, "Restarting into update mode".into()));
                    wait_gone(&mut s, Duration::from_secs(30))?;
                    drop(s);
                    break find_unit(t, Duration::from_secs(120), report, cancel)?;
                }
                match s.device_info(15_000) {
                    Ok(info) => break (s, info),
                    Err(ReqErr::Lost(e)) => e,
                    Err(e) => return Err(e.into()),
                }
            }
            Err(ReqErr::Lost(e)) => e,
            Err(e) => return Err(e.into()),
        };
        let name = s.name.clone();
        drop(s);
        resets += 1;
        log(format!("connect: {name} was lost before anything was sent ({lost}); attempt {resets}, looking for the installer again"));
        for line in USB_REPORT.get().map(|f| f()).unwrap_or_default() {
            log(format!("connect: {line}"));
        }
        if Instant::now() >= first_contact || resets >= 6 {
            return Err(format!(
                "The unit's installer keeps dropping off USB: {lost} Nothing was sent to it. Unplug it and its power, plug it straight into the computer (no hub), and start again."
            ));
        }
        report(Update::Progress(None, "The unit's USB link reset: reconnecting".into()));
        std::thread::sleep(Duration::from_millis(1500));
    };
    if info.detail != "clean RAM mode" {
        return Err(format!("The unit is not in update mode: it says \"{}\".", info.detail));
    }
    let chunk = (info.max_chunk.max(0) as usize).min(1 << 20);
    if chunk == 0 {
        return Err("The unit gave no transfer size.".into());
    }
    cancelled()?;

    report(Update::Step(Step::Send));
    s.control(CMD_REMOTE_UPGRADE, &[])?;
    s.control(CMD_FILE_START, &file_start_payload(&bundle.md5, bundle.bytes.len(), "/tmp/pc/fpvos.fwu", "/fpvos-flasher-companion/fpvos.fwu"))?;
    let total = bundle.bytes.len();
    for (i, part) in bundle.bytes.chunks(chunk).enumerate() {
        cancelled()?;
        let sent = (i * chunk + part.len()) as i32;
        // never resent: the updater appends each chunk
        let f = s.request(CMD_FILE_DATA, part, 30_000, 0)?;
        let p = &f.payload;
        let (length, cursize, totalsize, status, detail) =
            (i32_at(p, 0), i32_at(p, 4), i32_at(p, 8), i32_at(p, 12), cstr(p, 16, 64));
        if status != 0 || detail != "OK" || length != part.len() as i32 || cursize != sent || totalsize != total as i32 {
            return Err(format!(
                "The unit rejected chunk {}: status {status} {detail} (received {cursize}/{totalsize}, expected {sent}/{total}).",
                i + 1
            ));
        }
        report(Update::Progress(
            Some(sent as f32 / total as f32),
            format!("{:.1} of {:.1} MB", sent as f64 / 1e6, total as f64 / 1e6),
        ));
    }
    // From here on the unit writes: no more cancelling.
    match s.request(CMD_FILE_END, &[], 120_000, 0) {
        Ok(f) => {
            let p = &f.payload;
            if p.len() != 80 || i32_at(p, 12) != 0 || i32_at(p, 4) != total as i32 || i32_at(p, 8) != total as i32 {
                let detail = cstr(p, 16, 64);
                return Err(format!("fpvOS did not take the firmware: {}", if detail.is_empty() { "invalid reply".into() } else { detail }));
            }
        }
        Err(ReqErr::Timeout(_)) => log("send: the unit's reply to FILE_END was lost; asking how the install goes".into()),
        Err(e) => return Err(e.into()),
    }

    report(Update::Step(Step::Install));
    let deadline = Instant::now() + Duration::from_secs(15 * 60);
    let mut last = String::new();
    loop {
        let f = s.request(CMD_UPGRADE_STATUS, &[], 8000, 2000)?;
        let p = &f.payload;
        let (percent, status, detail) = (i32_at(p, 0), i32_at(p, 4), cstr(p, 8, 64));
        if p.len() != 72 || !(0..=100).contains(&percent) {
            return Err("The unit's install status was damaged.".into());
        }
        if status < 0 {
            return Err(format!("fpvOS could not install the firmware ({status}): {detail}"));
        }
        if status == 4 && percent == 100 {
            log(format!("install: {detail}"));
            break;
        }
        if status != 3 {
            return Err(format!("fpvOS has not installed the firmware (state {status}): {detail}"));
        }
        if detail != last {
            log(format!("install: {percent}% {detail}"));
            last = detail.clone();
        }
        report(Update::Progress(Some(percent as f32 / 100.0), detail));
        if Instant::now() >= deadline {
            return Err("The install did not finish in 15 minutes. Keep the unit powered, and ask for help with the log.".into());
        }
        std::thread::sleep(Duration::from_millis(500));
    }

    report(Update::Step(Step::Restart));
    report(Update::Progress(None, "Restarting the unit on fpvOS".into()));
    let detail = s.control(CMD_REBOOT, &reboot_payload("reboot"))?;
    log(format!("restart: {detail}"));
    wait_gone(&mut s, Duration::from_secs(30))?;
    drop(s);
    let (mut s, after) = find_unit(t, Duration::from_secs(180), report, cancel)?;
    if after.firmware != bundle.sha256 {
        return Err(format!(
            "The unit restarted, but on another firmware ({}) than the one installed ({}).",
            after.firmware, bundle.sha256
        ));
    }
    let what = plan.unit.map(|u| u.name).unwrap_or(match t.id {
        "p1-air" => "P1 Air",
        "steadydigital" => "SteadyDigital",
        _ => "unit",
    });
    // a goggle's clock and time zone, as the web flasher sets them (not an air unit's)
    let clock = if t.id == "p1-air" { None } else { Some(set_clock(&mut s, &log)) };
    let done = format!("fpvOS {} is installed on your {what}, and it restarted on it.", bundle.label);
    Ok(match clock {
        Some(ClockSet { time: Some(kept), .. }) if kept.starts_with("set, and kept") => {
            format!("{done} Its clock and time zone are set from this computer's.")
        }
        Some(ClockSet { time: Some(_), .. }) => format!("{done} Its clock is set until it is switched off."),
        _ => done,
    })
}

/// What a goggle said to SET_LOCATION and SET_TIME (None: it refused, or
/// an older fpvOS that does not know it; logged, never a failed install).
struct ClockSet {
    #[allow(dead_code)]
    location: Option<crate::clock::Location>,
    time: Option<String>,
}

fn set_clock(s: &mut Session, log: &dyn Fn(String)) -> ClockSet {
    use crate::clock::*;
    let mut done = ClockSet { location: None, time: None };
    let where_ = host_location();
    match encode_location(&where_).and_then(|p| s.control_within(CMD_SET_LOCATION, &p, 5000, 1500)) {
        Ok(_) => {
            let zone = if where_.zone.is_empty() { "a fixed offset" } else { &where_.zone };
            let country = if where_.country.is_empty() { String::new() } else { format!(", country {}", where_.country) };
            log(format!("gave the goggle the time zone {zone} ({}){country}", where_.tz));
            done.location = Some(where_);
        }
        Err(e) => log(format!("the goggle did not take this computer's time zone: {e}")),
    }
    let ms = now_ms();
    match s.control_within(CMD_SET_TIME, &encode_time(ms), 5000, 1500) {
        Ok(detail) => {
            log(format!("set the goggle's clock to {} ms since 1970: {detail}", ms));
            done.time = Some(detail);
        }
        Err(e) => log(format!("the goggle did not take this computer's time: {e}")),
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bundle as fpvOS's build makes it (scripts/mkfwu): header, three
    /// components, header CRC.
    pub fn make_bundle(t: &Target, label: &str, dtb: &[u8]) -> Vec<u8> {
        let parts: [Vec<u8>; 3] = [vec![0x11; 1000], dtb.to_vec(), vec![0x33; 3000]];
        let mut b = vec![0u8; 512];
        b[0..8].copy_from_slice(b"FPVOSUP1");
        b[8..12].copy_from_slice(&1u32.to_le_bytes());
        b[12..16].copy_from_slice(&t.board_id.to_le_bytes());
        b[20..24].copy_from_slice(&3u32.to_le_bytes());
        b[24..24 + label.len()].copy_from_slice(label.as_bytes());
        for (i, name) in t.names.iter().enumerate() {
            let at = 96 + i * 104;
            b[at..at + name.len()].copy_from_slice(name.as_bytes());
            b[at + 32..at + 36].copy_from_slice(&(parts[i].len() as u32).to_le_bytes());
            b[at + 36..at + 100].copy_from_slice(sha256(&parts[i]).as_bytes());
        }
        for p in &parts {
            b.extend_from_slice(p);
        }
        let len = b.len() as u32;
        b[16..20].copy_from_slice(&len.to_le_bytes());
        let crc = crc32(&b[..512]);
        b[508..512].copy_from_slice(&crc.to_le_bytes());
        b
    }

    #[test]
    fn installed_fpvos_is_told_from_an_installer_left_in_memory() {
        let mut info = DeviceInfo {
            max_chunk: 1 << 20,
            sdk: "2026.11.beta1".into(),
            name: "fpvOS updater".into(),
            firmware: "fpvOS unsigned development updates".into(),
            serial: "fpvos-p1-gnd".into(),
            hardware: "P1_GND".into(),
            status: 0,
            detail: "clean RAM mode".into(),
        };
        assert_eq!(classify(&info), FpvosUnit::InstallerInMemory { hardware: "P1_GND".into() });
        info.firmware = "731b2a2c67d208a4d05d9a9a89841c885cd3ee3e9a501610073334a5cdc57f52".into();
        info.detail = "normal mode".into();
        assert_eq!(classify(&info), FpvosUnit::Installed { hardware: "P1_GND".into(), version: "2026.11.beta1".into() });
        info.firmware = "731B2A2C".into();
        assert!(matches!(classify(&info), FpvosUnit::InstallerInMemory { .. }));
        // The P1 AIO runs installed fpvOS even before its first update
        // records a bundle: there is no installer in memory on it.
        info.hardware = P1_AIO.into();
        info.firmware = "fpvOS unsigned development updates".into();
        assert!(matches!(classify(&info), FpvosUnit::Installed { .. }));
    }

    #[test]
    fn the_stock_request_is_the_web_flashers() {
        // REBOOT with "stock" in a 32-byte field, as fpvOS_flasher's stockReturn 'bank'
        let mut want = b"stock".to_vec();
        want.resize(32, 0);
        assert_eq!(reboot_payload("stock"), want);
    }

    #[test]
    fn frames_round_trip_and_survive_noise() {
        let f = encode_frame(CMD_FIND_DEVICE, 7, 1, b"hello");
        let mut buf = b"\x00garbageOT".to_vec();
        buf.extend_from_slice(&f);
        buf.extend_from_slice(&f[..10]);
        let frames = take_frames(&mut buf);
        assert_eq!(frames.len(), 1);
        assert_eq!((frames[0].cmd, frames[0].seq, frames[0].kind), (CMD_FIND_DEVICE, 7, 1));
        assert!(frames[0].crc_ok);
        assert_eq!(frames[0].payload, b"hello");
        assert_eq!(buf, f[..10]);
        let mut bad = f.clone();
        bad[40] ^= 1;
        assert!(!take_frames(&mut bad)[0].crc_ok);
    }

    #[test]
    fn the_flasher_encodes_the_same_frame() {
        // transports/ascent.js encodeFrame({ cmd: 115, seq: 3, retry: 0, payload: [1,2,3] })
        let f = encode_frame(CMD_FILE_START, 3, 0, &[1, 2, 3]);
        let hex: String = f.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, include_str!("../tests/frame-115-3.hex").trim());
    }

    #[test]
    fn bundles_are_checked_as_the_flasher_does() {
        let t = target("p1-gnd").unwrap();
        let vrx = t.unit("vrx").unwrap();
        let goggles = t.unit("goggles").unwrap();
        let tree = b"\xd0\x0d\xfe\xed...compatible\0betafpv,p1-nano-vrx\0betafpv,p1-gnd\0".to_vec();
        let good = make_bundle(t, "2026.11.beta1", &tree);
        let b = check_bundle(good.clone(), t, Some(vrx)).unwrap();
        assert_eq!(b.label, "2026.11.beta1");
        assert_eq!(b.sha256, sha256(&good));
        assert!(check_bundle(good.clone(), t, Some(goggles)).unwrap_err().contains("not the one for the VR04 HD FPV Goggles"));
        let other = target("p1-air").unwrap();
        assert!(check_bundle(good.clone(), other, None).unwrap_err().contains("another board"));
        let mut damaged = good.clone();
        let last = damaged.len() - 1;
        damaged[last] ^= 1;
        assert!(check_bundle(damaged, t, Some(vrx)).unwrap_err().contains("rootfs.cpio.gz is damaged"));
        let mut header = good.clone();
        header[30] ^= 1;
        assert!(check_bundle(header, t, Some(vrx)).unwrap_err().contains("header is damaged"));
        assert!(check_bundle(good[..600].to_vec(), t, Some(vrx)).is_err());
        // the goggles' tree is not the Pro's
        let pro_tree = b"compatible\0betafpv,p1-goggle-pro\0".to_vec();
        let pro = make_bundle(t, "x", &pro_tree);
        assert!(check_bundle(pro.clone(), t, Some(goggles)).is_err());
        assert!(check_bundle(pro, t, t.unit("goggles-pro")).is_ok());
    }

    #[test]
    fn the_catalog_gives_the_newest_release_for_the_board_and_unit() {
        let c = json::parse(
            r#"{"releases":[
            {"release":"2026.11.beta1","images":[
              {"devices":["ascent-air"],"file":"a/x.img","size":1,"md5":"m0"},
              {"devices":["fpvos-p1-gnd"],"unit":"goggles","file":"b/goggles/fpvos.fwu","size":2,"md5":"m1"},
              {"devices":["fpvos-p1-gnd"],"unit":"vrx","file":"b/vrx/fpvos.fwu","size":3,"md5":"m2"},
              {"devices":["fpvos-p1-air"],"file":"c/fpvos.fwu","size":4,"md5":"m3"}]},
            {"release":"2026.10.beta4","images":[{"devices":["fpvos-steadydigital"],"file":"d/fpvos.fwu","size":5,"md5":"m4"}]}]}"#,
        )
        .unwrap();
        let base = "https://example/preview/firmware/catalog.json";
        let gnd = target("p1-gnd").unwrap();
        let r = pick_release(&c, base, gnd, gnd.unit("vrx")).unwrap();
        assert_eq!((r.release.as_str(), r.url.as_str(), r.size, r.md5.as_str()),
            ("2026.11.beta1", "https://example/preview/firmware/b/vrx/fpvos.fwu", 3, "m2"));
        assert!(pick_release(&c, base, gnd, gnd.unit("goggles-pro")).is_none());
        assert_eq!(pick_release(&c, base, target("p1-air").unwrap(), None).unwrap().md5, "m3");
        assert_eq!(pick_release(&c, base, target("steadydigital").unwrap(), None).unwrap().release, "2026.10.beta4");
    }

    #[test]
    fn a_test_page_points_at_a_catalog_in_a_gist_whose_files_are_links_of_their_own() {
        let page = "https://gehee.github.io/fpvOS_flasher/preview1/firmware/catalog.json";
        let gist = "https://gist.githubusercontent.com/gehee/abc/raw/catalog.json";
        let pointer = json::parse(&format!(r#"{{"catalog":"{gist}"}}"#)).unwrap();
        assert_eq!(catalog_pointer(&pointer, page).as_deref(), Some(gist));
        // a relative pointer, beside the page's own
        let rel = json::parse(r#"{"catalog":"other.json"}"#).unwrap();
        assert_eq!(catalog_pointer(&rel, page).unwrap(), "https://gehee.github.io/fpvOS_flasher/preview1/firmware/other.json");
        // a catalog with releases is the catalog, not a pointer
        let full = json::parse(r#"{"catalog":"x","releases":[]}"#).unwrap();
        assert!(catalog_pointer(&full, page).is_none());
        let pinned = "https://gist.githubusercontent.com/gehee/abc/raw/1c2b7b2/fpvos-p1-air-x.fwu";
        let c = json::parse(&format!(
            r#"{{"releases":[{{"release":"2026.12.beta1-fe529882","images":[{{"devices":["fpvos-p1-air"],"file":"{pinned}","name":"fpvos.fwu","size":4,"md5":"m"}}]}}]}}"#
        ))
        .unwrap();
        assert_eq!(pick_release(&c, gist, target("p1-air").unwrap(), None).unwrap().url, pinned);
        assert_eq!(resolve(gist, "b/fpvos.fwu"), "https://gist.githubusercontent.com/gehee/abc/raw/b/fpvos.fwu");
    }

    // A port held by another program, as Chrome holds one the flasher page
    // opened: named after 3 seconds of it, not after the 90-second wait; a
    // port that frees up or goes (the unit restarting) starts the count again.
    #[test]
    fn a_port_held_by_another_program_is_named_within_seconds() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut w = BusyWatch::default();
        assert!(w.see(Some("/dev/cu.usbmodem103"), at(0)).is_none());
        assert!(w.see(Some("/dev/cu.usbmodem103"), at(2)).is_none());
        let e = w.see(Some("/dev/cu.usbmodem103"), at(3)).unwrap();
        assert!(e.starts_with(PORT_BUSY) && e.contains("/dev/cu.usbmodem103") && e.contains("flasher page"), "{e}");
        let mut w = BusyWatch::default();
        assert!(w.see(Some("x"), at(0)).is_none());
        assert!(w.see(None, at(2)).is_none());
        assert!(w.see(Some("x"), at(4)).is_none());
        assert!(w.see(Some("x"), at(7)).is_some());
        assert!(serial::busy_error("/dev/cu.usbmodem103").contains(serial::BUSY));
    }

    // On the network: a page like /preview1/ (here a folder, through curl's
    // file://) whose catalog is a pointer to the catalog gist, followed to the
    // P1 HD VRX's bundle in the image gist, downloaded and checked.
    //   cargo test --release -- --ignored preview1
    #[test]
    #[ignore]
    fn preview1_catalog_in_a_gist_downloads_and_checks() {
        let page = std::env::temp_dir().join(format!("fpvos-preview1-{}", std::process::id()));
        std::fs::create_dir_all(page.join("firmware")).unwrap();
        std::fs::write(
            page.join("firmware/catalog.json"),
            r#"{"catalog":"https://gist.githubusercontent.com/gehee/7be8435f8c398c29f9547ca2104771b0/raw/catalog.json"}"#,
        )
        .unwrap();
        let gnd = target("p1-gnd").unwrap();
        let plan = Plan { target: gnd, unit: gnd.unit("vrx"), file: None, flasher: Some(format!("file://{}/", page.display())) };
        let report = |u: Update| {
            if let Update::Log(s) = u {
                println!("{s}");
            }
        };
        let b = firmware(&plan, &report, &AtomicBool::new(false)).unwrap();
        let _ = std::fs::remove_dir_all(&page);
        assert!(b.label.contains("2026.12.beta1-fe529882"), "{}", b.label);
        assert_eq!(b.sha256, "b64a443d20fcd88d27b7f364646fee3a94abe72146ac095cd2ff79132a89d5fe");
    }
}
