// The app's install, alone, for run.py's end-to-end test against fpvOS's real
// updater (Linux: it needs the receiver built from an fpvOS checkout):
//   install-e2e <board> <unit|-> <flasher base URL> [file]
#[allow(dead_code)]
#[path = "../../../src/clock.rs"]
mod clock;
#[allow(dead_code)]
#[path = "../../../src/hash.rs"]
mod hash;
#[allow(dead_code)]
#[path = "../../../src/install.rs"]
mod install;
#[allow(dead_code)]
#[path = "../../../src/json.rs"]
mod json;
#[allow(dead_code)]
#[path = "../../../src/serial.rs"]
mod serial;
use std::sync::atomic::AtomicBool;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    // install-e2e probe: what the unit on the port is
    if a.get(1).map(String::as_str) == Some("probe") {
        match install::probe() {
            Ok(u) => println!("PROBE {u:?}"),
            Err(e) => {
                println!("PROBE ERR {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    let target = install::target(&a[1]).expect("board");
    let unit = if a[2] == "-" { None } else { Some(target.unit(&a[2]).expect("unit")) };
    let plan = install::Plan { target, unit, file: a.get(4).map(Into::into), flasher: a[3].clone() };
    let report = |u: install::Update| match u {
        install::Update::Step(s) => println!("STEP {s:?}"),
        install::Update::Progress(_, _) => {}
        install::Update::Log(s) => println!("LOG {s}"),
    };
    let cancel = AtomicBool::new(false);
    match install::run(&plan, &report, &cancel) {
        Ok(s) => println!("RESULT OK {s}"),
        Err(e) => {
            println!("RESULT ERR {e}");
            std::process::exit(1);
        }
    }
}
