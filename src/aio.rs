//! The BETAFPV P1 AIO install, run on its stock firmware over USB.
//!
//! Stock 2.1.2 exposes an RNDIS network (`1d6b:0101`) with the unit at
//! 192.168.3.99 and dropbear on port 22. The install bundle the fpvOS build
//! makes (`fpvos-p1-aio-install.tar`) is streamed into
//!   cd /tmp && rm -rf fpvos-p1-aio-install && tar -xf - &&
//!   sh fpvos-p1-aio-install/install.sh <check|bank1|select>
//! exactly as its README has a person do with OpenSSH, but with no driver,
//! no network setup and no SSH client on the PC: `rndis` speaks to the
//! gadget over libusb, `net` carries TCP over it, `ssh` runs the command.
//!
//! The installer does the checking and the writing; it refuses anything but
//! stock 2.1.2 on bank 0, and `check` writes nothing. Stock in bank 0 is
//! never written (see the bundle's README).
//!
//! Each step first reads the unit's GPT record 0 (a connection of its own,
//! read only): the boot record that selects bank 1 carries the unit's own
//! GUIDs, so the bundle sent is made for that record (aio_bundle::for_unit).
//! A record that is not stock 2.1.2's stops the step there.
//!
//! On Windows, libusb needs WinUSB on the gadget's RNDIS function, where
//! Windows binds its own RNDIS driver. The first run binds WinUSB to it with
//! the app's libwdi helper (one UAC prompt); it stays bound on that PC, so
//! later runs ask nothing. That only takes over stock's RNDIS network adapter
//! (every stock BETAFPV P1 firmware puts RNDIS first, `MI_00`): the serial
//! port and MTP are untouched. Whoever reaches stock over its network with
//! other tools (OpenSSH) gets Windows' RNDIS driver back with `--aio-restore`.

use crate::net::{self, FrameLink, TunnelConfig};
use crate::ssh::{self, Event, Output};
use std::sync::atomic::{AtomicBool, Ordering};

/// This session's install bundle (aio_bundle): made from the newest fpvOS
/// release for the AIO in the flasher's catalog, downloaded the first time a
/// step needs it, or from the file `--bundle` names. Its download and origin
/// go to the window's log.
pub fn session_bundle(report: &crate::engine::Report) -> Result<std::sync::Arc<crate::aio_bundle::Made>, String> {
    use crate::engine::Update;
    use crate::install::Update as Got;
    let (tx, rx) = std::sync::mpsc::channel::<Got>();
    static CANCEL: AtomicBool = AtomicBool::new(false);
    let made = std::thread::scope(|s| {
        let worker = s.spawn(move || crate::aio_bundle::get(&move |u| drop(tx.send(u)), &CANCEL));
        for u in rx {
            match u {
                Got::Step(_) => {}
                Got::Progress(Some(f), _) => report(Update::Progress { name: "fpvOS download".into(), done: (f * 1000.0) as usize, total: 1000 }),
                Got::Progress(None, text) => report(Update::Status(text)),
                Got::Log(l) => report(Update::Status(l)),
            }
        }
        worker.join().unwrap_or_else(|_| Err("internal: the download stopped".into()))
    })?;
    report(Update::Status(format!(
        "P1 AIO install: fpvOS {} (bundle SHA-256 {}), made into an install bundle of {} bytes",
        made.release,
        made.fwu_sha256,
        made.tar.len()
    )));
    Ok(made)
}

/// Whether switching the AIO to fpvOS (`select`) is offered. main turns it on
/// at start, now that the switch and the start from bank 1 have run on a
/// tester's unit; `--aio-allow-switch` is kept for the same effect.
static SWITCH_ALLOWED: AtomicBool = AtomicBool::new(false);

pub fn allow_switch() {
    SWITCH_ALLOWED.store(true, Ordering::Relaxed);
}

pub fn switch_allowed() -> bool {
    SWITCH_ALLOWED.load(Ordering::Relaxed)
}

const SWITCH_OFF: &str = "Switching the AIO to fpvOS is not enabled in this version: it has not been proven on a unit yet. Stock stays on its own bank and keeps booting.";

/// What happens during `run_usb`, for a front end to show.
pub enum Note<'a> {
    /// Windows: the one-time WinUSB binding is about to ask (a UAC prompt).
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    Driver,
    /// Opening the AIO's USB network and connecting to it.
    Connecting,
    /// Windows' driver binding, as it goes.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    Status(&'a str),
    Ssh(Event<'a>),
}

/// The stock AIO's USB network gadget.
pub const STOCK_VID: u16 = 0x1d6b;
pub const STOCK_PID: u16 = 0x0101;

/// The name the WinUSB binding is given on Windows. `--aio-restore` removes
/// only a driver by exactly this name.
#[cfg(target_os = "windows")]
pub const AIO_DRIVER_NAME: &str = "fpvOS P1 AIO install link";

/// stock's root account; the password is BETAFPV's.
const USER: &str = "root";

/// BETAFPV's root password, built into the app from the build's environment
/// (FPVOS_AIO_STOCK_PASSWORD, a release workflow secret), so it is never in
/// this repository. A build without it asks the user instead.
pub fn built_in_password() -> Option<&'static str> {
    option_env!("FPVOS_AIO_STOCK_PASSWORD").filter(|p| !p.is_empty())
}

/// The bundle's top-level directory, and the installer's three steps.
const BUNDLE_DIR: &str = "fpvos-p1-aio-install";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Every check, nothing written.
    Check,
    /// Write fpvOS to bank 1; stock still boots.
    Bank1,
    /// Select bank 1: the unit boots fpvOS from then on.
    Select,
    /// The whole install in one connection: `bank1`, then `select`.
    Install,
    /// Start the fpvOS on bank 1 from RAM, through stock's USB loader: stock
    /// stays selected (aio_ram).
    RamBoot,
    /// In the USB loader: erase fpvOS's boot record, so stock boots (aio_ram).
    LoaderStock,
    /// In the USB loader after a failed start: read the kernel's log (aio_ram).
    LoaderLog,
    /// On fpvOS whose own updater refuses the return to stock (an older one,
    /// on a unit it does not know): reach the USB loader through fpvOS, then
    /// LoaderStock there (aio_ram).
    FpvosLoaderStock,
}

impl Mode {
    pub fn arg(self) -> &'static str {
        match self {
            Mode::Check => "check",
            Mode::Bank1 => "bank1",
            Mode::Select => "select",
            Mode::Install => "install",
            Mode::RamBoot => "ram-boot",
            Mode::LoaderStock => "loader-stock",
            Mode::LoaderLog => "loader-log",
            Mode::FpvosLoaderStock => "fpvos-loader-stock",
        }
    }
    /// The installer's own steps (`install.sh <arg>` on stock, over SSH).
    pub fn from_arg(s: &str) -> Option<Mode> {
        [Mode::Check, Mode::Bank1, Mode::Select, Mode::Install].into_iter().find(|m| m.arg() == s)
    }
    /// Whether the step ends with the unit switched to fpvOS.
    pub fn switches(self) -> bool {
        matches!(self, Mode::Select | Mode::Install)
    }
    /// Every step, for the worker line that carries one.
    pub fn from_any(s: &str) -> Option<Mode> {
        [Mode::Check, Mode::Bank1, Mode::Select, Mode::Install, Mode::RamBoot, Mode::LoaderStock, Mode::LoaderLog, Mode::FpvosLoaderStock].into_iter().find(|m| m.arg() == s)
    }
}

/// The command run on the unit, with the bundle on its standard input.
/// `Install` is the installer's `bank1` then, only if that ended well, its
/// `select` (which checks the unit again and compares bank 1 with the bundle
/// before it selects it): the same two runs, without a second connection.
/// Then, only if that ended well too, stock restarts itself (as its own
/// `fb_reboot` ends: `sync`, `reboot`), and the unit comes back on fpvOS.
/// The restart waits three seconds, detached, so that the session ends first
/// with every line delivered: a restart at once can take the last ones.
pub fn command(mode: Mode) -> String {
    let run = |arg: &str| format!("sh {BUNDLE_DIR}/install.sh {arg}");
    let steps = match mode {
        Mode::Install => format!("{} && {} && echo '{SAYS_REBOOT}' && sync && {{ (sleep 3; PATH=/sbin:/usr/sbin:/bin:/usr/bin reboot) </dev/null >/dev/null 2>&1 & }}", run("bank1"), run("select")),
        m => run(m.arg()),
    };
    format!("cd /tmp && rm -rf {BUNDLE_DIR} && tar -xf - && {steps}")
}

/// Refuse anything that is not an install bundle: a ustar archive whose first
/// entry is the bundle directory. (The installer checks its own contents.)
pub fn check_bundle(bundle: &[u8]) -> Result<(), String> {
    let name_ok = bundle
        .get(..100)
        .map(|n| n.starts_with(BUNDLE_DIR.as_bytes()))
        .unwrap_or(false);
    let ustar = bundle.get(257..262) == Some(b"ustar".as_slice());
    if bundle.len() < 1024 || !ustar || !name_ok {
        return Err(format!("not a P1 AIO install bundle ({BUNDLE_DIR}.tar from the fpvOS build)"));
    }
    Ok(())
}

/// If the Windows device `instance` (upper case) is the RNDIS function of the
/// composite device `id` (e.g. "VID_1D6B&PID_0101"), its interface number:
/// the `MI_xx` of a child that its compatible ids, or the driver bound to it
/// (`service`), say is RNDIS. A stock AIO declares it as Linux's RNDIS gadget
/// does, an interface association of class 02/06/00 (seen on a tester's
/// unit, 2026-12-01); E0/01/03 (wireless, RNDIS), the bare CDC form
/// (02/02/FF) and Windows' own `MS_COMP_RNDIS` match too. Compatible ids come
/// from the descriptors, so this still matches once WinUSB is bound in place
/// of Windows' RNDIS driver. Whether the function really is RNDIS is settled
/// when the link is opened (loader::rndis_interfaces, then the handshake).
#[cfg(any(target_os = "windows", test))]
pub fn rndis_child(instance: &str, compatible: &[String], service: &str, id: &str) -> Option<u8> {
    let child = format!("{id}&MI_");
    let at = instance.find(&child)? + child.len();
    let mi = u8::from_str_radix(instance.get(at..at + 2)?, 16).ok()?;
    let by_id = compatible.iter().any(|c| {
        c.contains("CLASS_02&SUBCLASS_06&PROT_00")
            || c.contains("CLASS_E0&SUBCLASS_01&PROT_03")
            || c.contains("CLASS_02&SUBCLASS_02&PROT_FF")
            || c.contains("MS_COMP_RNDIS")
    });
    let by_driver = service.to_ascii_lowercase().contains("rndis");
    (by_id || by_driver).then_some(mi)
}

/// Run one install step over `link` (a test link; the window and terminal go
/// through `run_usb`).
#[cfg(test)]
pub fn run_over<L: FrameLink + 'static>(
    link: L,
    cfg: TunnelConfig,
    password: &str,
    bundle: &[u8],
    mode: Mode,
    on_event: &mut dyn FnMut(Event),
) -> Result<Output, String> {
    check_bundle(bundle)?;
    run_cmd_over(link, cfg, password, Some(bundle), &command(mode), on_event)
}

/// Run `cmd` on the unit over `link`, with `input` (the bundle) on its
/// standard input.
fn run_cmd_over<L: FrameLink + 'static>(
    link: L,
    cfg: TunnelConfig,
    password: &str,
    input: Option<&[u8]>,
    cmd: &str,
    on_event: &mut dyn FnMut(Event),
) -> Result<Output, String> {
    let tunnel = net::open(link, cfg)?;
    let socket = tunnel.stream.try_clone().map_err(|e| format!("local socket: {e}"))?;
    let mut input = input;
    let result = ssh::run(socket, USER, password, cmd, input.as_mut().map(|i| i as &mut dyn std::io::Read), on_event);
    // An SSH session that completed is what matters; a late network error
    // after it (the unit tearing the link down) is not a failure. One that
    // failed is told with what the USB network said, which is often the cause.
    match (result, tunnel.finish()) {
        (Ok(out), _) => Ok(out),
        (Err(e), Err(net)) => Err(format!("{e} (the USB network: {net})")),
        (Err(e), Ok(())) => Err(e),
    }
}

/// How many times both of stock's addresses are tried (10 s each at most).
const CONNECT_ROUNDS: usize = 3;

/// The connection was never made (net::open's two errors), so nothing was sent.
fn not_reached(e: &str) -> bool {
    e.starts_with("no answer from") || e.ends_with("refused the connection")
}

/// Connect to stock at one of `addrs` and run the step, opening the link
/// anew for each try (`open` gives it and its description for the log).
fn connect_and_run<L: FrameLink + 'static>(
    open: &mut dyn FnMut() -> Result<(L, String), String>,
    addrs: &[TunnelConfig],
    password: &str,
    input: Option<&[u8]>,
    cmd: &str,
    on_note: &mut dyn FnMut(Note),
) -> Result<Output, String> {
    // Stock answers at .99, some units at .100, and only once it has fully
    // started: a unit just plugged in gives no answer, or refuses, for a
    // while. Nothing is sent before the connection is made, so keep trying.
    let mut tries = 0;
    let mut last = String::new();
    let mut done = None;
    'rounds: for _ in 0..CONNECT_ROUNDS {
        for cfg in addrs.iter().copied() {
            tries += 1;
            let (link, what) = match open() {
                Ok(l) => l,
                Err(e) => {
                    for line in usb_report() {
                        on_note(Note::Status(&line));
                    }
                    if tries == 1 {
                        return Err(format!("{e}. Is the AIO plugged in and on stock firmware (not in its USB loader or on fpvOS)?"));
                    }
                    return Err(format!("{last}; then the AIO's USB network was lost: {e}. Unplug it, plug it back in, wait until stock has started, and retry."));
                }
            };
            if tries == 1 {
                on_note(Note::Status(&what));
                on_note(Note::Status(&format!("running on the unit: {cmd}")));
            }
            match run_cmd_over(link, cfg, password, input, cmd, &mut |e| on_note(Note::Ssh(e))) {
                Err(e) if not_reached(&e) => {
                    on_note(Note::Status(&format!("{e}; nothing was sent (try {tries} of {})", CONNECT_ROUNDS * addrs.len())));
                    if e.contains("refused") {
                        std::thread::sleep(std::time::Duration::from_secs(3));
                    }
                    last = e;
                }
                other => {
                    done = Some(other?);
                    break 'rounds;
                }
            }
        }
    }
    if done.is_none() {
        for line in usb_report() {
            on_note(Note::Status(&line));
        }
        return Err(format!(
            "The AIO's stock firmware did not accept a connection at 192.168.3.99 or 192.168.3.100 over USB in {} tries (last: {last}). Nothing was sent. Is it on stock firmware and fully started? Unplug it, plug it back in, wait 30 s, and retry.",
            CONNECT_ROUNDS * addrs.len()
        ));
    }
    Ok(done.unwrap())
}

/// Read which bank the unit's stock runs from and its two GPT records, and
/// make `bundle` for it (read only: nothing is sent but the command). What
/// was read goes to the log only when the unit is refused, for a bug report.
fn bundle_for_unit<L: FrameLink + 'static>(
    open: &mut dyn FnMut() -> Result<(L, String), String>,
    addrs: &[TunnelConfig],
    password: &str,
    bundle: &[u8],
    on_note: &mut dyn FnMut(Note),
) -> Result<(Vec<u8>, u8), String> {
    use crate::aio_gpt::{Read, Unit};
    let out = connect_and_run(open, addrs, password, None, crate::aio_gpt::READ_COMMAND, &mut |n| match n {
        Note::Ssh(Event::Line(_)) => {}
        n => on_note(n),
    })?;
    let made = if out.exit_status != 0 {
        Err(format!("The AIO's boot records could not be read (exit status {})", out.exit_status))
    } else {
        Read::of(&out.text)
            .map_err(|e| format!("The AIO's boot records could not be read: {e}"))
            .and_then(|read| Unit::of(&read).map_err(|e| format!("The AIO's {e}")))
            .and_then(|unit| crate::aio_bundle::for_unit(bundle, &unit).map(|made| (made, unit)))
    };
    let (made, unit) = match made {
        Ok(m) => m,
        Err(why) => {
            on_note(Note::Status("What the unit answered:"));
            for l in out.text.lines() {
                on_note(Note::Status(&format!("gpt {l}")));
            }
            // What this unit is instead, for the log (read only). Its failure
            // changes nothing: the step has stopped.
            on_note(Note::Status("Reading what this unit is, for the log (read only):"));
            let mut lines = Vec::new();
            let diag = connect_and_run(open, addrs, password, None, crate::aio_gpt::DIAG_COMMAND, &mut |n| {
                if let Note::Ssh(Event::Line(l)) = n {
                    lines.push(format!("diag {l}"));
                }
            });
            for l in &lines {
                on_note(Note::Status(l));
            }
            if let Err(d) = diag {
                on_note(Note::Status(&format!("the unit's state could not be read: {d}")));
            }
            return Err(format!("{why}. Nothing was written. Send the log."));
        }
    };
    on_note(Note::Status(&match &unit {
        Unit::StockOn0 { record0, .. } => format!(
            "Stock runs from bank 0 (GPT record 0: SHA-256 {}, stock 2.1.2's layout): fpvOS goes to bank 1, and its boot record is made from that record",
            crate::hash::sha256(record0)
        ),
        Unit::StockOn1 { tail, .. } => format!(
            "Stock runs from bank 1 (GPT record 1, the flash's last 20 KiB: SHA-256 {}, a bank-1 stock 2.1.2 unit's layout): fpvOS goes to bank 0, and its boot record is made from that record",
            crate::hash::sha256(tail)
        ),
    }));
    Ok((made, unit.fpvos_bank()))
}

/// Run one install step on the stock AIO plugged in over USB. Ok: what the
/// installer said, and the step that was run.
///
/// The whole install (`Install`) on a unit whose stock runs from bank 1 is
/// its first stage only, the write of bank 0: no such unit has started fpvOS
/// yet, so it is not selected before a start from RAM has shown that it
/// starts there and that this app can drive that unit's USB loader, which is
/// the way back. The window then offers that test, and the switch after it.
pub fn run_usb(password: &str, bundle: &[u8], mode: Mode, on_note: &mut dyn FnMut(Note)) -> Result<(Output, Mode), String> {
    check_bundle(bundle)?;
    if mode.switches() && !switch_allowed() {
        return Err(SWITCH_OFF.into());
    }
    // What USB shows, into the log before anything is tried.
    for line in usb_report() {
        on_note(Note::Status(&line));
    }
    #[cfg(target_os = "windows")]
    prepare_windows(on_note)?;
    on_note(Note::Connecting);
    let addrs = [TunnelConfig::stock_aio(), TunnelConfig::stock_aio_other()];
    let mut open = || open_link().map(|l| { let d = l.describe(); (l, d) });
    let (bundle, fpvos_bank) = bundle_for_unit(&mut open, &addrs, password, bundle, on_note)?;
    let mode = if mode == Mode::Install && fpvos_bank == 0 {
        on_note(Note::Status("A unit that runs stock from bank 1 is new to fpvOS: this run writes fpvOS to bank 0 and stops there, with stock still selected. Test a start from RAM next, then switch."));
        Mode::Bank1
    } else {
        mode
    };
    let mut lines: Vec<String> = Vec::new();
    let result = connect_and_run(&mut open, &addrs, password, Some(&bundle), &command(mode), &mut |n| {
        if let Note::Ssh(Event::Line(l)) = &n {
            lines.push(l.to_string());
        }
        on_note(n)
    });
    let out = through_restart(mode, result, &lines)?;
    on_note(Note::Status(&format!("the installer exited with status {}", out.exit_status)));
    Ok((out, mode))
}

/// The whole install ends with the unit restarting, which usually takes the
/// session with it: once everything was said, down to the restart, a lost
/// session (or whatever status the dying shell left) is the install done.
fn through_restart(mode: Mode, result: Result<Output, String>, lines: &[String]) -> Result<Output, String> {
    let said_all = mode == Mode::Install && done_lines(mode).iter().all(|d| lines.iter().any(|l| says(l, d)));
    match result {
        _ if said_all => Ok(Output { exit_status: 0, text: lines.join("\n") }),
        other => other,
    }
}

/// What stock runs to go to its USB loader: its own `fb_reboot` (stock has no
/// other way in), with the PATH dropbear's shell lacks.
const TO_LOADER: &str = "sync && PATH=/sbin:/usr/sbin:/bin:/usr/bin /etc/fb_reboot 9311";
const SAYS_REBOOT: &str = "fpvOS: restarting the AIO";
const SAYS_HELD: &str = "fpvOS: the spare bank holds this image";
const SAYS_RESTART: &str = "fpvOS: restarting into the USB loader";

/// The command for `enter_loader`: the installer's checks, then each image of
/// the bundle compared with its partition on the spare bank (as `select`
/// compares them; nothing is written), then `then`.
fn loader_command(then: &str, fpvos_bank: u8) -> String {
    // fpvOS's bank: kernel1, dtb1 and userapp1 (mtd13, 15, 17), or kernel0,
    // dtb0 and userapp0 (mtd12, 14, 16) on a unit whose stock runs from bank 1
    let (k, d, r) = if fpvos_bank == 0 { (12, 14, 16) } else { (13, 15, 17) };
    format!(
        "cd /tmp && rm -rf {BUNDLE_DIR} && tar -xf - && sh {BUNDLE_DIR}/install.sh check && cd {BUNDLE_DIR} && \
         for p in 'kernel.img {k}' 'betafpv-p1-aio.dtb {d}' 'rootfs.squashfs {r}'; do set -- $p; \
         n=$(( $(wc -c < $1) / 4096 )); \
         [ \"$(dd if=/dev/mtd$2 bs=4096 count=$n 2>/dev/null | md5sum | cut -d' ' -f1)\" = \"$(md5sum < $1 | cut -d' ' -f1)\" ] \
         || {{ echo \"fpvOS: STOP: the spare bank does not hold this app's $1: install fpvOS first\"; echo 'fpvOS: Nothing was written.'; exit 1; }}; \
         done && echo '{SAYS_HELD}' && echo '{SAYS_RESTART}' && {then}"
    )
}

/// How `enter_loader`'s command ended: Ok when the spare bank held the image
/// and the restart was announced. The session usually dies with the restart,
/// so its error after that line is no failure.
fn loader_entry(result: Result<Output, String>, lines: &[String]) -> Result<(), String> {
    let said = |what: &str| lines.iter().any(|l| l.trim() == what);
    match result {
        _ if said(SAYS_HELD) && said(SAYS_RESTART) => Ok(()),
        Ok(out) => Err(stop_reason(&out.text)),
        Err(e) => Err(e),
    }
}

/// On stock, over its USB network: check the unit and that its spare bank
/// holds this app's image, then restart it into its USB loader (1d6b:0100).
/// Writes nothing.
pub fn enter_loader(password: &str, bundle: &[u8], on_note: &mut dyn FnMut(Note)) -> Result<u8, String> {
    check_bundle(bundle)?;
    for line in usb_report() {
        on_note(Note::Status(&line));
    }
    #[cfg(target_os = "windows")]
    prepare_windows(on_note)?;
    on_note(Note::Connecting);
    let addrs = [TunnelConfig::stock_aio(), TunnelConfig::stock_aio_other()];
    let mut open = || open_link().map(|l| { let d = l.describe(); (l, d) });
    let (bundle, fpvos_bank) = bundle_for_unit(&mut open, &addrs, password, bundle, on_note)?;
    let mut lines: Vec<String> = Vec::new();
    let result = connect_and_run(
        &mut open,
        &addrs,
        password,
        Some(&bundle),
        &loader_command(TO_LOADER, fpvos_bank),
        &mut |n| {
            if let Note::Ssh(Event::Line(l)) = &n {
                lines.push(l.to_string());
            }
            on_note(n)
        },
    );
    loader_entry(result, &lines).map(|()| fpvos_bank)
}

/// What USB shows of the unit, for the log: on Windows every device of the
/// P1's vendor id with the driver bound to it (the RNDIS function's is what
/// matters), elsewhere what detection sees.
pub fn usb_report() -> Vec<String> {
    #[cfg(target_os = "windows")]
    {
        let mut out: Vec<String> = crate::win::usb_devices()
            .iter()
            .filter(|d| d.instance.contains("VID_1D6B"))
            .map(|d| {
                format!(
                    "USB: {} driver \"{}\" {}",
                    d.instance,
                    if d.service.is_empty() { "none" } else { &d.service },
                    d.compatible.join(" ")
                )
            })
            .collect();
        if out.is_empty() {
            out.push("USB: no device with vendor id 1D6B is present".into());
        }
        out
    }
    #[cfg(not(target_os = "windows"))]
    {
        let (p1, sd, boot, fpvos) = crate::loader::present();
        vec![format!(
            "USB: stock P1 (1d6b:0101) {}, stock SteadyDigital {}, bootloader (1d6b:0100) {}, fpvOS updater (1d6b:0104) {}",
            p1.map(|c| format!("present, interface classes {c:02x?}")).unwrap_or_else(|| "absent".into()),
            if sd { "present" } else { "absent" },
            if boot { "present" } else { "absent" },
            if fpvos { "present" } else { "absent" }
        )]
    }
}

/// The line the installer ends each step with when it did it. An exit status
/// of 0 without it is no success: a shell killed on the unit leaves none.
const SELECTED: &str = "fpvOS: selected.";
/// The installer's "selected" line asks for a power cycle; the whole install
/// restarts the unit itself, so its log says that instead.
const SELECTED_THEN_RESTART: &str = "fpvOS: selected. The AIO restarts by itself and boots fpvOS (USB Ethernet 192.168.2.1, root/root).";

/// Does the installer's line `l` start with `done`? A '?' in `done` stands for
/// the bank fpvOS went to, 0 or 1.
fn says(l: &str, done: &str) -> bool {
    let l = l.trim_start();
    ["0", "1"].iter().any(|bank| l.starts_with(&done.replace('?', bank)))
}

fn done_lines(mode: Mode) -> &'static [&'static str] {
    const WRITTEN: &str = "fpvOS: bank ? written and verified.";
    match mode {
        Mode::Check => &["fpvOS: all checks pass; nothing written."],
        Mode::Bank1 => &[WRITTEN],
        Mode::Select => &[SELECTED],
        Mode::Install => &[WRITTEN, SELECTED, SAYS_REBOOT],
        // not installer steps: these never reach here (aio_ram)
        Mode::RamBoot | Mode::LoaderStock | Mode::LoaderLog | Mode::FpvosLoaderStock => &[],
    }
}

/// How an installer run ended: Ok when it exited 0 and said it was done.
fn outcome(mode: Mode, out: &Output) -> Result<(), String> {
    if out.exit_status != 0 {
        return Err(stop_reason(&out.text));
    }
    if !done_lines(mode).iter().all(|d| out.text.lines().any(|l| says(l, d))) {
        return Err(format!(
            "The installer ended without saying it was done (exit status 0, last line: \"{}\"). Treat the step as not done. Send the log.",
            out.text.lines().map(str::trim).filter(|l| !l.is_empty()).last().unwrap_or("none")
        ));
    }
    Ok(())
}

/// Why the installer stopped, from its output: its "STOP:" line and the line
/// after it (which says what was written, if anything).
fn stop_reason(text: &str) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    match lines.iter().position(|l| l.contains("STOP:")) {
        Some(i) => {
            let why = lines[i].split_once("STOP:").map(|(_, w)| w.trim()).unwrap_or(lines[i]);
            let then = lines.get(i + 1).map(|l| l.trim_start_matches("fpvOS:").trim()).unwrap_or("");
            format!("The installer stopped: {why}. {then}").trim().to_string()
        }
        None => format!("The installer stopped: {}", lines.last().copied().unwrap_or("no output")),
    }
}

/// One `run_usb` event as the window's `Update`s: the installer's own output
/// lines move the step list along (checking, writing, selecting).
pub(crate) fn report_note(n: Note, total: usize, report: &crate::engine::Report) {
    use crate::engine::{Step, Update};
    match n {
        Note::Driver => report(Update::Step(Step::Driver)),
        Note::Connecting => {
            report(Update::Step(Step::Connect));
            report(Update::Status("Connecting to the AIO over USB...".into()));
        }
        Note::Status(s) => report(Update::Status(s.into())),
        Note::Ssh(Event::HostKey(k)) => {
            report(Update::Status(format!("Connected (host key SHA256 {k}).")));
            report(Update::Step(Step::Send));
        }
        Note::Ssh(Event::Sent(n)) => report(Update::Progress { name: "bundle".into(), done: n as usize, total }),
        Note::Ssh(Event::Line(l)) => {
            if l.starts_with("fpvOS: checking") {
                report(Update::Step(Step::Check));
            } else if l.starts_with("fpvOS: writing ") {
                report(Update::Step(Step::Write));
            } else if l.contains("selecting it") {
                report(Update::Step(Step::Switch));
            }
            report(Update::Status(l.into()));
        }
        Note::Ssh(Event::Quiet(s)) => report(Update::Status(format!("no output for {s} s: the unit is still working"))),
    }
}

/// The window's run: one install step on the plugged-in AIO, with this
/// session's bundle, reported as `Update`s. The installer's output lines move
/// the step list along. Returns whether it succeeded.
pub fn run_gui(password: &str, mode: Mode, report: &crate::engine::Report) -> bool {
    use crate::engine::Update;
    if matches!(mode, Mode::RamBoot | Mode::LoaderStock | Mode::LoaderLog | Mode::FpvosLoaderStock) {
        return crate::aio_ram::run_gui(password, mode, report);
    }
    let run = || -> Result<(Output, Mode), String> {
        let made = session_bundle(report)?;
        let total = made.tar.len();
        // `Install` checks the unit a second time, before it selects bank 1:
        // the step list stays on its way forward.
        let mut written = false;
        run_usb(password, &made.tar, mode, &mut |n| match n {
            Note::Ssh(Event::Line(l)) if written && l.starts_with("fpvOS: checking") => report(Update::Status(l.into())),
            Note::Ssh(Event::Line(l)) if mode == Mode::Install && l.starts_with(SELECTED) => report(Update::Status(SELECTED_THEN_RESTART.into())),
            n => {
                if let Note::Ssh(Event::Line(l)) = &n {
                    written |= says(l, "fpvOS: bank ? written");
                }
                report_note(n, total, report)
            }
        })
    };
    match run().and_then(|(out, ran)| outcome(ran, &out).map(|()| ran)) {
        Ok(ran) => {
            report(Update::Installed(ran));
            true
        }
        Err(e) => {
            report(Update::Failed(e));
            false
        }
    }
}

/// Open the gadget. Right after Windows rebinds a driver the device is briefly
/// unavailable, so a few attempts are made there.
fn open_link() -> Result<crate::rndis::RndisLink, String> {
    let attempts = if cfg!(target_os = "windows") { 20 } else { 1 };
    let mut last = String::new();
    for i in 0..attempts {
        match crate::rndis::RndisLink::open(STOCK_VID, STOCK_PID) {
            Ok(l) => return Ok(l),
            Err(e) => last = e,
        }
        if i + 1 < attempts {
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    }
    Err(last)
}

/// Windows: make sure stock's RNDIS function is bound to WinUSB.
#[cfg(target_os = "windows")]
fn prepare_windows(on_note: &mut dyn FnMut(Note)) -> Result<(), String> {
    use std::time::{Duration, Instant};
    const ID: &str = "VID_1D6B&PID_0101";
    let find = || crate::win::rndis_function(&crate::win::usb_devices(), ID);
    let Some((mi, service)) = find() else {
        return Err("No stock P1 AIO network (USB 1D6B:0101) found. Is the AIO plugged in and on stock firmware? The USB lines above show what Windows sees.".into());
    };
    if service.eq_ignore_ascii_case("winusb") {
        return Ok(());
    }
    on_note(Note::Driver);
    on_note(Note::Status("Windows needs the WinUSB driver on the AIO's USB network (once on this PC): approve the Windows prompt..."));
    on_note(Note::Status("(It replaces Windows' RNDIS driver for stock P1 units on this PC; it can be given back.)"));
    crate::engine::bind_winusb(STOCK_VID, STOCK_PID, Some(mi), AIO_DRIVER_NAME, "driver-aio")?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match find() {
            Some((_, svc)) if svc.eq_ignore_ascii_case("winusb") => {
                on_note(Note::Status("WinUSB is bound to the AIO's USB network."));
                return Ok(());
            }
            None => return Err("The AIO left USB while its driver was being changed. Plug it back in and retry.".into()),
            _ if Instant::now() >= deadline => {
                return Err("Windows did not switch the AIO's USB network to WinUSB. Unplug it, plug it back in, and retry.".into())
            }
            _ => std::thread::sleep(Duration::from_millis(300)),
        }
    }
}

// ---- terminal front end ----------------------------------------------------

const PASSWORD_PROMPT: &str = "Root password of the AIO's stock firmware (BETAFPV's): ";

/// BETAFPV's root password: FPVOS_AIO_PASSWORD, else the built-in one, else
/// asked for with the console's echo off. Used for this one connection; never
/// written anywhere.
fn password() -> Result<String, String> {
    let p = match std::env::var("FPVOS_AIO_PASSWORD") {
        Ok(p) => p,
        Err(_) => match built_in_password() {
            Some(p) => p.to_string(),
            None => ask_password()?,
        },
    };
    if p.is_empty() {
        return Err("no password given".into());
    }
    Ok(p)
}

#[cfg(target_os = "windows")]
fn ask_password() -> Result<String, String> {
    crate::win::read_password(PASSWORD_PROMPT)
}

#[cfg(not(target_os = "windows"))]
fn ask_password() -> Result<String, String> {
    use std::process::{Command, Stdio};
    eprint!("{PASSWORD_PROMPT}");
    let quiet = Command::new("stty").arg("-echo").stdin(Stdio::inherit()).status().map(|s| s.success()).unwrap_or(false);
    let mut line = String::new();
    let read = std::io::stdin().read_line(&mut line);
    if quiet {
        let _ = Command::new("stty").arg("echo").stdin(Stdio::inherit()).status();
    }
    eprintln!();
    read.map_err(|e| format!("reading the password: {e}"))?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

/// The terminal, and optionally a log file with the same lines (for sending
/// back). The password is never written to either.
struct Log {
    file: Option<std::fs::File>,
}

impl Log {
    fn write(&mut self, s: &str) {
        if let Some(f) = &mut self.file {
            let _ = std::io::Write::write_all(f, s.as_bytes());
            let _ = std::io::Write::write_all(f, b"\n");
            let _ = std::io::Write::flush(f);
        }
    }
    fn line(&mut self, s: &str) {
        println!("{s}");
        self.write(s);
    }
    fn error(&mut self, s: &str) -> bool {
        eprintln!("ERROR: {s}");
        self.write(&format!("ERROR: {s}"));
        false
    }
}

/// `--aio <mode> [--bundle <file>] [--log <file>]`: one install step, in the
/// terminal, with fpvOS from the flasher's catalog unless a file is given (an
/// AIO .fwu, or the build's install bundle).
pub fn run_console(mode: Mode, bundle_path: Option<&str>, log_path: Option<&str>) -> bool {
    let file = match log_path.map(std::fs::File::create).transpose() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("ERROR: {}: {e}", log_path.unwrap_or_default());
            return false;
        }
    };
    let log = std::cell::RefCell::new(Log { file });
    let say = |s: &str| log.borrow_mut().line(s);
    let fail = |e: String| log.borrow_mut().error(&e);

    say(&format!(
        "fpvOS Flasher Companion {} ({}): BETAFPV P1 AIO install, step \"{}\"",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        mode.arg()
    ));
    match mode {
        Mode::Check => say("  Checks only: nothing is written."),
        Mode::Bank1 => say("  Writes fpvOS to the unused bank 1. Stock stays on bank 0 and still boots."),
        Mode::Select => say("  Selects bank 1: from the next power cycle the AIO boots fpvOS."),
        Mode::Install => say("  Writes fpvOS to the unused bank 1, selects it, and restarts the AIO: it boots fpvOS. Stock stays on bank 0."),
        Mode::RamBoot | Mode::LoaderStock | Mode::LoaderLog | Mode::FpvosLoaderStock => {}
    }
    if mode.switches() && !switch_allowed() {
        return fail(format!("{SWITCH_OFF} (--aio-allow-switch turns it on, for testing.)"));
    }
    // the firmware: the file given (an AIO .fwu, or the build's install
    // bundle), else the newest release in the flasher's catalog
    static CANCEL: AtomicBool = AtomicBool::new(false);
    let made = match bundle_path {
        Some(path) => crate::aio_bundle::use_file(std::path::Path::new(path)),
        None => crate::aio_bundle::get(
            &|u| match u {
                crate::install::Update::Log(l) => println!("  {l}"),
                crate::install::Update::Progress(None, t) => println!("  {t}"),
                _ => {}
            },
            &CANCEL,
        ),
    };
    let made = match made {
        Ok(m) => m,
        Err(e) => return fail(e),
    };
    let bundle = &made.tar[..];
    say(&format!(
        "  fpvOS {} (SHA-256 {}): install bundle of {} bytes, SHA256 {}",
        made.release,
        made.fwu_sha256,
        bundle.len(),
        crate::engine::sha256(bundle)
    ));
    let pw = match password() {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    say("Connecting to the AIO over USB...");
    let total = bundle.len() as u64;
    let mut last_pct = u64::MAX;
    let result = run_usb(&pw, &bundle, mode, &mut |n| match n {
        Note::Driver | Note::Connecting => {}
        Note::Status(s) => say(&format!("  {s}")),
        Note::Ssh(Event::HostKey(k)) => say(&format!("  connected (host key SHA256 {k})")),
        Note::Ssh(Event::Sent(n)) => {
            let pct = n * 100 / total.max(1);
            if pct != last_pct {
                last_pct = pct;
                print!("\r  sending the bundle: {pct}%");
                let _ = std::io::Write::flush(&mut std::io::stdout());
                if n == total {
                    println!();
                    log.borrow_mut().write(&format!("  sent the bundle ({n} bytes)"));
                }
            }
        }
        Note::Ssh(Event::Line(l)) if mode == Mode::Install && l.starts_with(SELECTED) => say(&format!("  {SELECTED_THEN_RESTART}")),
        Note::Ssh(Event::Line(l)) => say(&format!("  {l}")),
        Note::Ssh(Event::Quiet(s)) => say(&format!("  (no output for {s} s: the unit is still working)")),
    });
    match result.and_then(|(out, ran)| outcome(ran, &out)) {
        Ok(()) => {
            say("Done.");
            true
        }
        Err(e) => fail(e),
    }
}

/// Give stock's USB network back to Windows' RNDIS driver, for tools that
/// use it (OpenSSH to stock): undoes the WinUSB binding the install made, with
/// one UAC prompt. Windows only; elsewhere the app changes no driver. Ok has
/// what happened, for the user.
pub fn restore() -> Result<&'static str, String> {
    #[cfg(not(target_os = "windows"))]
    {
        Ok("Only Windows needs this: fpvOS Flasher Companion changed no driver on this system.")
    }
    #[cfg(target_os = "windows")]
    {
        use crate::win::{self, Elevated};
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        match win::run_elevated(&exe, "--aio-restore-elevated") {
            Elevated::Exited(0) => Ok("Windows' RNDIS driver is back on the AIO's USB network. If its network does not come up, unplug the AIO and plug it in again."),
            Elevated::Exited(2) => Ok("Nothing to give back: no AIO network bound by fpvOS Flasher Companion is plugged in. Plug the AIO in on stock firmware first."),
            Elevated::Exited(c) => Err(format!("Restoring the driver failed (code {c}).")),
            Elevated::Declined => Err("The Windows prompt was not approved; nothing was changed.".into()),
            Elevated::Failed(e) => Err(format!("Could not start the restore (error {e}).")),
        }
    }
}

/// `--aio-restore` in the terminal.
pub fn restore_console() -> bool {
    if cfg!(target_os = "windows") {
        println!("Giving the AIO's USB network back to Windows' RNDIS driver. Approve the Windows prompt...");
    }
    match restore() {
        Ok(msg) => {
            println!("{msg}");
            true
        }
        Err(e) => {
            eprintln!("ERROR: {e}");
            false
        }
    }
}

/// The elevated half of `--aio-restore`: 0 done, 2 nothing of ours present,
/// 1 failed.
#[cfg(target_os = "windows")]
pub fn restore_elevated() -> i32 {
    match crate::win::unbind_winusb("VID_1D6B&PID_0101&MI_", AIO_DRIVER_NAME) {
        Ok(0) => 2,
        Ok(_) => 0,
        Err(_) => 1,
    }
}

// ---- tests -----------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_round_trip_and_command_is_the_readme_one() {
        for m in [Mode::Check, Mode::Bank1, Mode::Select, Mode::Install] {
            assert_eq!(Mode::from_arg(m.arg()), Some(m));
        }
        assert_eq!(Mode::from_arg("ram-boot"), None);
        // the whole install: select runs only if bank1 ended well
        assert_eq!(
            command(Mode::Install),
            "cd /tmp && rm -rf fpvos-p1-aio-install && tar -xf - && sh fpvos-p1-aio-install/install.sh bank1 && sh fpvos-p1-aio-install/install.sh select \
             && echo 'fpvOS: restarting the AIO' && sync && { (sleep 3; PATH=/sbin:/usr/sbin:/bin:/usr/bin reboot) </dev/null >/dev/null 2>&1 & }"
        );
        assert_eq!(
            command(Mode::Bank1),
            "cd /tmp && rm -rf fpvos-p1-aio-install && tar -xf - && sh fpvos-p1-aio-install/install.sh bank1"
        );
    }

    /// A ustar archive holding `fpvos-p1-aio-install/install.sh` = `script`.
    fn bundle_with(script: &str) -> Vec<u8> {
        let dir = std::env::temp_dir().join(format!("aio-bundle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(BUNDLE_DIR)).unwrap();
        std::fs::write(dir.join(BUNDLE_DIR).join("install.sh"), script).unwrap();
        let tar = dir.join("b.tar");
        let ok = std::process::Command::new("tar")
            .args(["--format", "ustar", "-cf"])
            .arg(&tar)
            .arg("-C")
            .arg(&dir)
            .arg(BUNDLE_DIR)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let b = std::fs::read(&tar).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        b
    }

    #[test]
    fn stock_rndis_function_is_found_and_nothing_else() {
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        const P1: &str = "VID_1D6B&PID_0101";
        // Stock's RNDIS function, as Windows lists it (in-box driver or WinUSB).
        let rndis = ids(&["USB\\CLASS_E0&SUBCLASS_01&PROT_03", "USB\\CLASS_E0&SUBCLASS_01", "USB\\CLASS_E0"]);
        assert_eq!(rndis_child("USB\\VID_1D6B&PID_0101&MI_00\\7&2F3A1B2&0&0000", &rndis, "", P1), Some(0));
        let ms = ids(&["USB\\MS_COMP_RNDIS&MS_SUBCOMP_5162001", "USB\\MS_COMP_RNDIS"]);
        assert_eq!(rndis_child("USB\\VID_1D6B&PID_0101&MI_00\\7&2F3A1B2&0&0000", &ms, "", P1), Some(0));
        // Its serial port (CDC ACM) and a ground unit's MTP are not it.
        let acm = ids(&["USB\\CLASS_02&SUBCLASS_02&PROT_01", "USB\\CLASS_02&SUBCLASS_02", "USB\\CLASS_02"]);
        assert_eq!(rndis_child("USB\\VID_1D6B&PID_0101&MI_02\\7&2F3A1B2&0&0002", &acm, "", P1), None);
        let mtp = ids(&["USB\\CLASS_06&SUBCLASS_01&PROT_01"]);
        assert_eq!(rndis_child("USB\\VID_1D6B&PID_0101&MI_02\\7&2F3A1B2&0&0002", &mtp, "", P1), None);
        // The parent composite device, and another product, are not it.
        assert_eq!(rndis_child("USB\\VID_1D6B&PID_0101\\5&1A2B3C&0&3", &rndis, "", P1), None);
        assert_eq!(rndis_child("USB\\VID_1D6B&PID_0104&MI_00\\7&1&0&0000", &rndis, "", P1), None);
        // a tester's stock AIO (2026-12-01): Linux's RNDIS gadget, under Windows' RNDIS driver or none
        let linux = vec!["USB\\COMPAT_VID_1D6B&CLASS_02&SUBCLASS_06&PROT_00".to_string()];
        assert_eq!(rndis_child("USB\\VID_1D6B&PID_0101&MI_00\\8&1F948C3&0&0000", &linux, "usbrndis6", P1), Some(0));
        assert_eq!(rndis_child("USB\\VID_1D6B&PID_0101&MI_00\\8&1F948C3&0&0000", &linux, "", P1), Some(0));
        assert_eq!(rndis_child("USB\\VID_1D6B&PID_0101&MI_00\\8&1F948C3&0&0000", &[], "usbrndis6", P1), Some(0));
        let serial = vec!["USB\\COMPAT_VID_1D6B&CLASS_02&SUBCLASS_02&PROT_01".to_string()];
        assert_eq!(rndis_child("USB\\VID_1D6B&PID_0101&MI_02\\8&1F948C3&0&0002", &serial, "usbser", P1), None);
    }

    /// install.sh's own output (bank1 and select runs) walks the steps in order.
    #[test]
    fn installer_output_moves_the_steps_along() {
        use crate::engine::{Step, Update};
        let steps_for = |lines: &[&str]| {
            let got = std::cell::RefCell::new(Vec::new());
            let report = |u: Update| {
                if let Update::Step(s) = u {
                    let mut g = got.borrow_mut();
                    if g.last() != Some(&s) {
                        g.push(s);
                    }
                }
            };
            report_note(Note::Connecting, 10, &report);
            report_note(Note::Ssh(Event::HostKey("ab")), 10, &report);
            report_note(Note::Ssh(Event::Sent(10)), 10, &report);
            for l in lines {
                report_note(Note::Ssh(Event::Line(l)), 10, &report);
            }
            got.into_inner()
        };
        let bank1 = [
            "fpvOS: checking the bundle",
            "fpvOS: checking the unit",
            "fpvOS:   kernel.img: 3739648 bytes for kernel1",
            "fpvOS: writing kernel.img to kernel1",
            "fpvOS: writing betafpv-p1-aio.dtb to dtb1",
            "fpvOS: writing rootfs.squashfs to userapp1",
            "fpvOS: bank 1 written and verified. Nothing selects it: the unit still boots stock.",
        ];
        assert_eq!(steps_for(&bank1), [Step::Connect, Step::Send, Step::Check, Step::Write]);
        let select = [
            "fpvOS: checking the bundle",
            "fpvOS: checking the unit",
            "fpvOS: bank 1 holds this bundle; selecting it (GPT backup record, generation 2)",
            "fpvOS: selected. Power-cycle the AIO: it boots fpvOS (USB Ethernet 192.168.2.1, root/root).",
        ];
        assert_eq!(steps_for(&select), [Step::Connect, Step::Send, Step::Check, Step::Switch]);
    }

    /// An install bundle as this app makes one, around small images.
    fn test_bundle() -> Vec<u8> {
        let fwu = crate::aio_bundle::tests::fwu([&[1; 5000], &[2; 300], &[3; 4096]], "2026.12.test");
        crate::aio_bundle::from_fwu(fwu).unwrap().tar
    }

    #[test]
    fn the_bundle_made_from_a_release_is_an_install_bundle() {
        assert!(check_bundle(&test_bundle()).is_ok());
    }

    #[test]
    fn switching_is_refused_unless_allowed_before_any_usb() {
        // Off by default: refused before the USB device is even looked for.
        if !switch_allowed() {
            let err = run_usb("pw", &test_bundle(), Mode::Select, &mut |_| {}).unwrap_err();
            assert!(err.contains("not enabled"), "{err}");
        }
    }

    /// Every step of the install through the whole chain above USB (libssh2,
    /// socket pair, smoltcp tunnel, relay) on stock's own dropbear and busybox
    /// over a simulated stock AIO flash (fpvOS's board/p1-aio/tests): each
    /// must end as done. FPVOS_AIO_SIM=host:port:user:password of that unit;
    /// the bundle is the one this app makes from FPVOS_AIO_FWU (a build's).
    #[test]
    #[ignore = "needs FPVOS_AIO_SIM=host:port:user:password (stock's dropbear on a simulated AIO) and FPVOS_AIO_FWU"]
    fn every_install_step_runs_on_a_simulated_stock_aio() {
        let v = std::env::var("FPVOS_AIO_SIM").expect("FPVOS_AIO_SIM");
        let parts: Vec<&str> = v.splitn(4, ':').collect();
        let (addr, password) = (format!("{}:{}", parts[0], parts[1]), parts[3].to_string());
        let fwu = std::fs::read(std::env::var("FPVOS_AIO_FWU").expect("FPVOS_AIO_FWU")).unwrap();
        let made = crate::aio_bundle::from_fwu(fwu).unwrap();
        // The unit's record 0, read as each step reads it, and the bundle
        // made for it (FPVOS_AIO_SIM_RECORD: the record the unit was given).
        let mut units = Vec::new();
        let mut notes = Vec::new();
        let made_for_unit = bundle_for_unit(
            &mut || {
                let (pc, unit) = net::test_cable();
                units.push(net::test_relay_unit(unit, 22, addr.clone()));
                Ok((pc, "cable".to_string()))
            },
            &[TunnelConfig::stock_aio()],
            &password,
            &made.tar,
            &mut |n| {
                if let Note::Status(s) = n {
                    notes.push(s.to_string());
                }
            },
        );
        for u in units {
            u.join().unwrap();
        }
        let (unit_bundle, fpvos_bank) = made_for_unit.unwrap_or_else(|e| panic!("{e}\n{notes:?}"));
        if let Ok(path) = std::env::var("FPVOS_AIO_SIM_RECORD") {
            let record = std::fs::read(path).unwrap();
            assert_eq!(crate::aio_ram::tar_file(&unit_bundle, "gpt-tail.bin").unwrap(), &crate::aio_gpt::tail_for(&record).unwrap()[..]);
        }
        // FPVOS_AIO_SIM_TAIL: the unit runs stock from bank 1, by the record
        // in those last 0x5000 bytes of its flash: the bundle is for bank 0.
        if let Ok(path) = std::env::var("FPVOS_AIO_SIM_TAIL") {
            let tail = std::fs::read(path).unwrap();
            assert_eq!(crate::aio_ram::tar_file(&unit_bundle, "gpt-head.bin").unwrap(), &crate::aio_gpt::head_for(&tail).unwrap()[..]);
            assert!(crate::aio_ram::tar_file(&unit_bundle, "gpt-tail.bin").is_none());
            assert!(notes.iter().any(|n| n.contains("Stock runs from bank 1") && n.contains("fpvOS goes to bank 0")), "{notes:?}");
        }
        let bundle = &unit_bundle[..];
        // The RAM start's command on stock, with a harmless end in place of
        // the restart: (lines, result).
        let before_loader = || {
            let (pc, unit) = net::test_cable();
            let unit_thread = net::test_relay_unit(unit, 22, addr.clone());
            let mut lines = Vec::new();
            let r = run_cmd_over(pc, TunnelConfig::stock_aio(), &password, Some(bundle), &loader_command("true", fpvos_bank), &mut |e| {
                if let Event::Line(l) = e {
                    lines.push(l.to_string());
                }
            });
            unit_thread.join().unwrap();
            (loader_entry(r, &lines), lines)
        };
        // A spare bank that does not hold the image: refused, no restart.
        let (r, lines) = before_loader();
        let err = r.unwrap_err();
        assert!(err.contains("does not hold this app's kernel.img"), "{err}\n{lines:?}");
        assert!(!lines.iter().any(|l| l.contains("restarting")), "{lines:?}");
        // FPVOS_AIO_SIM_INSTALL: the whole install in one connection, on a
        // unit nothing was written to (the steps one by one, without it).
        let modes: &[Mode] = if std::env::var("FPVOS_AIO_SIM_INSTALL").is_ok() { &[Mode::Install] } else { &[Mode::Check, Mode::Bank1, Mode::Select] };
        for mode in modes.iter().copied() {
            if mode == Mode::Select {
                // installed, not selected: the bank is compared and the restart follows
                let (r, lines) = before_loader();
                r.unwrap_or_else(|e| panic!("{e}\n{lines:?}"));
                assert!(lines.iter().any(|l| l == SAYS_HELD) && lines.iter().any(|l| l == SAYS_RESTART), "{lines:?}");
            }
            let (pc, unit) = net::test_cable();
            let unit_thread = net::test_relay_unit(unit, 22, addr.clone());
            let mut lines = Vec::new();
            let result = run_over(pc, TunnelConfig::stock_aio(), &password, bundle, mode, &mut |e| {
                if let Event::Line(l) = e {
                    lines.push(l.to_string());
                }
            });
            let out = through_restart(mode, result, &lines).unwrap_or_else(|e| panic!("{mode:?}: {e}\n{lines:?}"));
            outcome(mode, &out).unwrap_or_else(|e| panic!("{mode:?}: {e}\n{}", out.text));
            assert!(done_lines(mode).iter().all(|d| lines.iter().any(|l| says(l, d))), "{mode:?}: {lines:?}");
            unit_thread.join().unwrap();
        }
    }

    /// A unit whose SSH is not up yet refuses; the install keeps trying and
    /// goes on once it is (here to a server that is no SSH server: the error
    /// is then SSH's, not the connection's).
    #[test]
    fn a_unit_still_starting_is_tried_again() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            for c in server.incoming() {
                drop(c);
            }
        });
        let mut opened = 0;
        let mut units = Vec::new();
        let mut notes = Vec::new();
        let err = connect_and_run(
            &mut || {
                opened += 1;
                let (pc, unit) = net::test_cable();
                // the first two units have nothing on port 22
                units.push(net::test_relay_unit(unit, if opened < 3 { 2222 } else { 22 }, addr.clone()));
                Ok((pc, format!("cable {opened}")))
            },
            &[TunnelConfig::stock_aio()],
            "x",
            Some(&test_bundle()),
            &command(Mode::Check),
            &mut |n| {
                if let Note::Status(s) = n {
                    notes.push(s.to_string());
                }
            },
        )
        .unwrap_err();
        assert_eq!(opened, 3, "{err}");
        assert_eq!(notes.iter().filter(|n| n.contains("nothing was sent")).count(), 2, "{notes:?}");
        assert!(!not_reached(&err) && !err.contains("did not accept a connection"), "{err}");
    }

    #[test]
    fn the_loader_is_entered_only_after_the_bank_was_compared() {
        let l = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let out = |exit_status, text: &str| Output { exit_status, text: text.into() };
        // the session usually dies with the restart: no failure once it was announced
        assert!(loader_entry(Err("ssh: connection lost".into()), &l(&[SAYS_HELD, SAYS_RESTART])).is_ok());
        assert!(loader_entry(Ok(out(0, "")), &l(&[SAYS_HELD, SAYS_RESTART])).is_ok());
        // lost before that: the error stands
        assert_eq!(loader_entry(Err("ssh: connection lost".into()), &l(&["fpvOS: checking the unit"])).unwrap_err(), "ssh: connection lost");
        // the installer's or the comparison's stop is told
        let stop = "fpvOS: STOP: the spare bank does not hold this app's kernel.img: install fpvOS first\nfpvOS: Nothing was written.\n";
        let err = loader_entry(Ok(out(1, stop)), &l(&[])).unwrap_err();
        assert!(err.contains("install fpvOS first") && err.contains("Nothing was written"), "{err}");
        // the command stays what stock's shell takes: one line, the restart last
        let cmd = loader_command(TO_LOADER, 1);
        assert!(cmd.contains("'kernel.img 13' 'betafpv-p1-aio.dtb 15' 'rootfs.squashfs 17'"), "{cmd}");
        assert!(loader_command(TO_LOADER, 0).contains("'kernel.img 12' 'betafpv-p1-aio.dtb 14' 'rootfs.squashfs 16'"));
        assert!(cmd.ends_with("/etc/fb_reboot 9311") && cmd.contains("install.sh check") && !cmd.contains('\n'), "{cmd}");
    }

    #[test]
    fn a_step_is_done_only_when_the_installer_says_so() {
        let out = |exit_status, text: &str| Output { exit_status, text: text.into() };
        let check = "fpvOS: checking the unit\nfpvOS: all checks pass; nothing written. Stage 1: sh install.sh bank1\n";
        assert!(outcome(Mode::Check, &out(0, check)).is_ok());
        let bank1 = "fpvOS: writing rootfs.squashfs to userapp1\nfpvOS: bank 1 written and verified. Nothing selects it: the unit still boots stock.\n";
        assert!(outcome(Mode::Bank1, &out(0, bank1)).is_ok());
        assert!(outcome(Mode::Select, &out(0, "fpvOS: selected. Power-cycle the AIO\n")).is_ok());
        // Exit status 0 with no word of the end (the shell was killed): not done.
        // the whole install is done only when both were said
        let selected = "fpvOS: bank 1 holds this bundle; selecting it (GPT backup record, generation 2)\nfpvOS: selected. Power-cycle the AIO\n";
        let all = format!("{bank1}{selected}{SAYS_REBOOT}\n");
        assert!(outcome(Mode::Install, &out(0, &all)).is_ok());
        assert!(outcome(Mode::Install, &out(0, bank1)).is_err());
        assert!(outcome(Mode::Install, &out(0, &format!("{bank1}{selected}"))).is_err());
        // the restart usually takes the session: no failure once all was said
        let l = |t: &str| t.lines().map(str::to_string).collect::<Vec<_>>();
        let lost = || Err::<Output, String>("ssh: connection lost".into());
        assert!(through_restart(Mode::Install, lost(), &l(&all)).and_then(|o| outcome(Mode::Install, &o)).is_ok());
        assert!(through_restart(Mode::Install, Ok(out(137, &all)), &l(&all)).and_then(|o| outcome(Mode::Install, &o)).is_ok());
        // lost before the restart was announced, or in another step: the error stands
        assert!(through_restart(Mode::Install, lost(), &l(&format!("{bank1}{selected}"))).is_err());
        assert!(through_restart(Mode::Select, lost(), &l(selected)).is_err());
        let cut = outcome(Mode::Bank1, &out(0, "fpvOS: writing rootfs.squashfs to userapp1\n")).unwrap_err();
        assert!(cut.contains("without saying it was done") && cut.contains("writing rootfs.squashfs"), "{cut}");
        // Another step's last line is not this one's.
        assert!(outcome(Mode::Bank1, &out(0, check)).is_err());
        // A stop is told as the installer told it.
        let stop = outcome(Mode::Bank1, &out(1, "fpvOS: STOP: erasing mtd13 failed\nfpvOS: Stock still boots.\n")).unwrap_err();
        assert!(stop.contains("erasing mtd13 failed"), "{stop}");
    }

    #[test]
    fn the_installers_stop_is_told_plainly() {
        let out = "fpvOS: checking the bundle\nfpvOS: checking the unit\n\
                   fpvOS: STOP: flash layout differs from stock 2.1.2's (/proc/mtd)\nfpvOS: Nothing was written.\n";
        assert_eq!(
            stop_reason(out),
            "The installer stopped: flash layout differs from stock 2.1.2's (/proc/mtd). Nothing was written."
        );
        assert_eq!(stop_reason("tar: short read\n"), "The installer stopped: tar: short read");
    }

    #[test]
    fn only_install_bundles_are_sent() {
        assert!(check_bundle(&bundle_with("true")).is_ok());
        assert!(check_bundle(b"not a tar").is_err());
        let mut other = bundle_with("true");
        other[..BUNDLE_DIR.len()].copy_from_slice(&b"x".repeat(BUNDLE_DIR.len()));
        assert!(check_bundle(&other).is_err());
    }

    /// The whole chain above USB: libssh2 -> socket pair -> our smoltcp
    /// tunnel -> in-memory Ethernet -> a stand-in unit (smoltcp at
    /// 192.168.3.99) relaying its port 22 to a real dropbear.
    /// FPVOS_SSH_TEST=host:port:user:password; FPVOS_AIO_BUNDLE optionally
    /// names a real bundle to run `check` with.
    #[test]
    #[ignore = "needs FPVOS_SSH_TEST=host:port:user:password (a dropbear)"]
    fn installer_runs_through_the_userspace_tunnel() {
        let v = std::env::var("FPVOS_SSH_TEST").expect("FPVOS_SSH_TEST");
        let parts: Vec<&str> = v.splitn(4, ':').collect();
        let (addr, password) = (format!("{}:{}", parts[0], parts[1]), parts[3].to_string());

        let (pc, unit) = net::test_cable();
        let unit_thread = net::test_relay_unit(unit, 22, addr);

        let (bundle, expect_exit, expect_text) = match std::env::var("FPVOS_AIO_BUNDLE") {
            // A real bundle on stock's root without its flash: the installer
            // runs, checks, and stops on the missing /proc/mtd.
            Ok(path) => (std::fs::read(path).unwrap(), 1, "fpvOS: checking the unit"),
            Err(_) => (bundle_with("echo \"fpvOS: mode $1\"; exit 7\n"), 7, "fpvOS: mode check"),
        };
        let mut lines = Vec::new();
        let mut sent = 0u64;
        let out = run_over(pc, TunnelConfig::stock_aio(), &password, &bundle, Mode::Check, &mut |e| match e {
            Event::Line(l) => lines.push(l.to_string()),
            Event::Sent(n) => sent = n,
            Event::HostKey(_) | Event::Quiet(_) => {}
        })
        .expect("install over the tunnel");
        assert_eq!(sent, bundle.len() as u64);
        assert_eq!(out.exit_status, expect_exit, "{}", out.text);
        assert!(out.text.contains(expect_text), "{}", out.text);
        assert!(!lines.is_empty());
        unit_thread.join().unwrap();
    }
}
