//! fpvOS Flasher Companion: installs fpvOS on stock units the web flasher cannot reach from a browser.
//!
//! Boots a stock unit (Skyzone SteadyDigital, BETAFPV P1 Air, VR04 goggles,
//! P1 HD VRX) into fpvOS recovery mode so the fpvOS web
//! flasher can take over and install over USB. By default it opens a native
//! window (`gui`); `--cli` runs the same flow in the terminal. The recovery
//! logic lives in `engine`, which drives the `loader` (libusb) and reports
//! progress so either front end can show it.
//!
//! On macOS the window runs as the normal user and launches an elevated
//! `--worker` for the USB step (one admin prompt), streaming status back
//! through `--status <file>`. On Windows the app runs as the user; the first
//! time, a helper binds WinUSB to the bootloader (one UAC prompt). Everything lives in RAM: a power cycle restores stock.

// A GUI program on Windows: no console window opens with the app. `--cli`
// and `--help` attach to the console of the terminal that started them.
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod aio;
mod aio_bundle;
mod aio_gpt;
mod aio_ram;
mod clock;
mod engine;
mod hash;
mod install;
mod json;
mod serial;
mod gui;
mod loader;
mod lz4;
mod net;
mod page;
mod rndis;
mod shot;
mod ssh;
#[cfg(target_os = "windows")]
mod win;

#[cfg(target_os = "windows")]
fn attach_console() {
    extern "system" {
        fn AttachConsole(process: u32) -> i32;
    }
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

#[cfg(not(target_os = "windows"))]
fn attach_console() {}

fn print_help() {
    println!(
        "fpvOS Flasher Companion: install fpvOS on a stock unit (SteadyDigital, P1 Air, P1 AIO, VR04 goggles, P1 HD VRX)\n\n\
         Usage: fpvos-flasher-companion [--cli] [--board <board>] [--unit <unit>] [--file <bundle.fwu>]\n\
         \x20      fpvos-flasher-companion --aio <check|bank1|select|install> [--bundle <file>] [--log <file>]\n\
         \x20      fpvos-flasher-companion --aio-restore\n\n\
         Default opens a window; --cli runs in the terminal. It downloads the newest fpvOS\n\
         for the unit from the fpvOS web flasher ({}), restarts the unit into\n\
         its bootloader, starts fpvOS's installer in its memory and installs fpvOS on the\n\
         bank stock is not on. Later updates: the fpvOS web flasher.\n\n\
         macOS:   it prompts for administrator access when it needs to claim USB.\n\
         Windows: the first time, it installs the WinUSB driver for the bootloader\n\
                  (1D6B 0100) after one Windows prompt; Zadig is the fallback.\n\n\
         --cli       run in the terminal instead of opening a window.\n\
         --board     steadydigital, p1-air or p1-gnd (the VR04 goggles and the P1 HD\n\
         \x20           VRX). Needed for a unit already in its bootloader.\n\
         --unit      p1-gnd: goggles, goggles-pro or vrx (each has its own fpvOS).\n\
         --file      install this .fwu instead of downloading one.\n\
         --install-only  only the install, on a unit whose installer already runs.\n\
         --dry-run   check the bootloader and load the installer, but do not start it\n\
                     or install anything. Power-cycle afterwards.\n\
         --aio       BETAFPV P1 AIO on stock 2.1.2: a step of its fpvOS install (the newest\n\
         \x20           release in the flasher's catalog, or --bundle: an AIO .fwu or the\n\
         \x20           build's install .tar), over the AIO's USB network: check (writes\n\
         \x20           nothing), bank1 (writes the spare bank; stock still boots), select\n\
         \x20           (boot fpvOS from then on), install (bank1, select, then a restart\n\
         \x20           into fpvOS, in one run). Stock's root password: FPVOS_AIO_PASSWORD,\n\
         \x20           else the release's built-in one, else asked for. Windows: binds WinUSB to stock's USB network the\n\
         \x20           first time (one prompt); run it as  start /wait fpvos-flasher-companion ...\n\
         --aio-restore  Windows: give stock's USB network back to Windows' RNDIS driver\n\
         \x20           (for OpenSSH to stock); removes only the driver --aio installed.",
        engine::FLASHER_URL
    );
}

/// The install, in the terminal: fpvOS from the flasher's catalog (or FILE)
/// onto BOARD in recovery mode.
fn install_console(board: engine::Board, unit: Option<&str>, file: Option<&str>) -> bool {
    let Some(target) = install::target(board.id()) else {
        eprintln!("No fpvOS install for the {}.", board.label());
        return false;
    };
    let unit = match (unit, target.units.is_empty()) {
        (None, true) => None,
        (Some(id), false) => match target.unit(id) {
            Some(u) => Some(u),
            None => {
                eprintln!("Unknown unit '{id}' (use {})", target.units.iter().map(|u| u.id).collect::<Vec<_>>().join(" | "));
                return false;
            }
        },
        (None, false) => {
            eprintln!("Say which unit with --unit {}", target.units.iter().map(|u| u.id).collect::<Vec<_>>().join(" | "));
            return false;
        }
        (Some(_), true) => {
            eprintln!("The {} has no --unit choice.", board.label());
            return false;
        }
    };
    let plan = install::Plan { target, unit, file: file.map(Into::into), flasher: None };
    let last = std::sync::Mutex::new(String::new());
    let report = |u: install::Update| match u {
        install::Update::Step(s) => println!("== {s:?}"),
        install::Update::Progress(_, text) => {
            let mut l = last.lock().unwrap();
            if *l != text {
                eprint!("\r   {text:<60}");
                *l = text;
            }
        }
        install::Update::Log(s) => println!("\r   {s}"),
    };
    let cancel = std::sync::atomic::AtomicBool::new(false);
    match install::run(&plan, &report, &cancel) {
        Ok(s) => {
            println!("\n{s}");
            true
        }
        Err(e) => {
            eprintln!("\nERROR: {e}");
            false
        }
    }
}

/// What a panic said, on any thread, for the window's log (gui drains it):
/// a crash in a worker must not leave a run with no word of why.
pub static PANICS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn main() {
    let _ = install::USB_REPORT.set(aio::usb_report);
    // Switching a P1 AIO to fpvOS is offered: the install, the RAM start, the
    // switch and the start from flash have run on a tester's unit
    // (2026-12-01). The confirm box says how far that goes.
    aio::allow_switch();
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Ok(mut p) = PANICS.lock() {
            p.push(format!(
                "internal error on thread {:?}: {info}",
                std::thread::current().name().unwrap_or("unnamed")
            ));
        }
        default_hook(info);
    }));
    page::start();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--cli" || a == "--aio" || a == "--aio-restore" || a == "-h" || a == "--help") {
        attach_console();
    }
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_help();
        return;
    }

    let mut cli = false;
    let mut dry_run = false;
    let mut worker = false;
    let mut status: Option<String> = None;
    let mut board_id: Option<String> = None;
    let mut demo: Option<String> = None;
    let mut install = false;
    let mut install_only = false;
    let mut unit_id: Option<String> = None;
    let mut file: Option<String> = None;
    let mut screenshot: Option<String> = None;
    let mut aio_mode: Option<String> = None;
    let mut bundle: Option<String> = None;
    let mut log: Option<String> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--cli" => cli = true,
            // Hidden design aids: a screen with made-up data, and saving the
            // window to a PNG once drawn (then quitting).
            "--demo" => demo = it.next().cloned(),
            "--screenshot" => screenshot = it.next().cloned(),
            "--dry-run" => dry_run = true,
            "--install" => install = true,
            "--install-only" => install_only = true,
            "--unit" => unit_id = it.next().cloned(),
            "--file" => file = it.next().cloned(),
            "--aio" => aio_mode = it.next().cloned(),
            "--aio-restore" => std::process::exit(if aio::restore_console() { 0 } else { 1 }),
            // Hidden: allow switching a P1 AIO to fpvOS (not proven on a unit yet).
            "--aio-allow-switch" => aio::allow_switch(),
            #[cfg(target_os = "windows")]
            "--aio-restore-elevated" => std::process::exit(aio::restore_elevated()),
            "--bundle" => bundle = it.next().cloned(),
            "--log" => log = it.next().cloned(),
            "--worker" => worker = true,
            "--status" => {
                status = it.next().cloned();
                if status.is_none() {
                    eprintln!("--status needs a file path");
                    std::process::exit(2);
                }
            }
            "--board" => {
                board_id = it.next().cloned();
                if board_id.is_none() {
                    eprintln!("--board needs a value ({})", engine::Board::ids(&engine::Board::ALL));
                    std::process::exit(2);
                }
            }
            other => {
                eprintln!("Unknown option: {other} (use --help)");
                std::process::exit(2);
            }
        }
    }

    // The P1 AIO install, on stock over its USB network (no bootloader).
    if let Some(m) = aio_mode {
        let Some(mode) = aio::Mode::from_arg(&m) else {
            eprintln!("--aio takes check, bank1, select or install");
            std::process::exit(2);
        };
        std::process::exit(if aio::run_console(mode, bundle.as_deref(), log.as_deref()) { 0 } else { 1 });
    }

    let board = match &board_id {
        Some(id) => match engine::Board::from_id(id) {
            Some(b) => Some(b),
            None => {
                eprintln!("Unknown board '{id}' (use {})", engine::Board::ids(&engine::Board::ALL));
                std::process::exit(2);
            }
        },
        None => None,
    };

    // Hidden: the elevated helper the GUI launches to do the USB work.
    if worker {
        let (Some(path), Some(board)) = (status, board) else {
            eprintln!("--worker requires --status <file> and --board <id>");
            std::process::exit(2);
        };
        std::process::exit(if engine::run_worker(dry_run, board, &path) { 0 } else { 1 });
    }

    // Install fpvOS on a unit already in recovery mode (or running fpvOS).
    if install_only {
        attach_console();
        let Some(board) = board else {
            eprintln!("--install-only needs --board {}", engine::Board::ids(&engine::Board::ALL));
            std::process::exit(2);
        };
        std::process::exit(if install_console(board, unit_id.as_deref(), file.as_deref()) { 0 } else { 1 });
    }

    if cli {
        // Use the given board, else whatever is connected in stock.
        // A stock unit that says what it is is never driven as another.
        let detected = engine::detect();
        if let Some(b) = board {
            if !engine::consistent(b, detected) {
                eprintln!("The connected unit is not a {}: it is on stock firmware and its USB interfaces say otherwise.", b.label());
                std::process::exit(2);
            }
        }
        let board = board.or_else(|| match detected {
            engine::Detected::Stock(b) => Some(b),
            engine::Detected::StockOneOf(list) => {
                eprintln!(
                    "A stock BETAFPV P1 is connected, and its USB interfaces do not say whether it is the air unit or a ground unit. Pass --board {}.",
                    engine::Board::ids(list)
                );
                std::process::exit(2);
            }
            _ => None,
        });
        let Some(board) = board else {
            eprintln!("No stock device detected. Connect one, or pass --board {}.", engine::Board::ids(&engine::Board::ALL));
            std::process::exit(2);
        };
        // a P1 ground unit's choice of fpvOS, before anything touches it
        if !dry_run && unit_id.is_none() && install::target(board.id()).map(|t| !t.units.is_empty()).unwrap_or(false) {
            eprintln!("Say which unit it is with --unit goggles | goggles-pro | vrx.");
            std::process::exit(2);
        }
        if !engine::run_console(dry_run, board) {
            std::process::exit(1);
        }
        let _ = install; // --install: the default now, kept for old scripts
        if !dry_run && !install_console(board, unit_id.as_deref(), file.as_deref()) {
            std::process::exit(1);
        }
    } else if let Err(e) = gui::run(gui::Options { dry_run, demo, screenshot }) {
        eprintln!("ERROR: {e}");
        std::process::exit(1);
    }
}
