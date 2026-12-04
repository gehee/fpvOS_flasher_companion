//! The P1 AIO's install bundle, made by this app from the flasher catalog's
//! fpvOS release, as every other board's firmware comes.
//!
//! The catalog lists the AIO's `.fwu` (kernel, device tree, squashfs root: the
//! same file the web flasher updates an AIO already on fpvOS with). The stock
//! side of the install is not firmware and is carried here, as the other
//! boards' RAM updaters are: `install.sh`, the boot record that selects bank 1
//! (`gpt-tail.bin`) and the SHA-256 of the GPT record 0 it was made from
//! (`gpt0.sha256`), stock 2.1.2's `/proc/mtd` and the README, from fpvOS's
//! board/p1-aio (assets/p1-aio-installer/README.md has the commit). The images
//! are padded to whole 4 KiB sectors with 0xff and packed with a SHA256SUMS
//! into `fpvos-p1-aio-install.tar`, exactly as fpvOS's post-image.sh packs it:
//! the same bytes, which `install.sh` checks before it writes anything.
//!
//! That bundle's boot record is the reference unit's: each unit's GPT carries
//! its own GUIDs. Before each step, the unit's record 0 is read and the bundle
//! is made for it (`for_unit`, with aio_gpt): the same images and installer,
//! that unit's `gpt-tail.bin` and `gpt0.sha256`. `install.sh` refuses a unit
//! whose record 0 is not the one in `gpt0.sha256`.

use crate::install::{self, Target};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

/// fpvOS's backends/p1-aio/profile.json; the flasher's devices/fpvos-p1-aio.js.
pub const TARGET: Target = Target {
    id: "p1-aio",
    device: "fpvos-p1-aio",
    board_id: 1345405257,
    max_size: 16777216,
    names: ["kernel.img", "betafpv-p1-aio.dtb", "rootfs.squashfs"],
    // the bank-1 partitions: kernel1, dtb1, userapp1
    limits: [0x3a_0000, 0x4_0000, 0x83_0000],
    hardware: "P1_AIO",
    serial: "fpvos-p1-aio",
    units: &[],
};

const DIR: &str = "fpvos-p1-aio-install";
const INSTALL_SH: &[u8] = include_bytes!("../assets/p1-aio-installer/install.sh");
const PROC_MTD: &[u8] = include_bytes!("../assets/p1-aio-installer/proc-mtd.expected");
const README: &[u8] = include_bytes!("../assets/p1-aio-installer/README.txt");

/// Whether `b` holds a carriage return. The installer runs in stock's shell,
/// which reads "set -eu\r" as an unknown option and stops; the partition table
/// and README must match the build's byte for byte. A checkout that turned them
/// into CRLF (Windows' git, without .gitattributes) fails the build here.
const fn has_cr(b: &[u8]) -> bool {
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\r' {
            return true;
        }
        i += 1;
    }
    false
}
const _: () = assert!(
    !has_cr(INSTALL_SH) && !has_cr(PROC_MTD) && !has_cr(README),
    "assets/p1-aio-installer has CRLF line ends: check out with .gitattributes (assets/** -text)"
);
const SECTOR: usize = 4096;

/// An install bundle and where it came from.
#[derive(Debug)]
pub struct Made {
    pub tar: Vec<u8>,
    /// The fpvOS release (the .fwu's label).
    pub release: String,
    /// The .fwu's SHA-256.
    pub fwu_sha256: String,
}

/// The three images of a checked AIO .fwu, in TARGET.names order.
fn images(fwu: &[u8]) -> [&[u8]; 3] {
    let len = |i: usize| u32::from_le_bytes(fwu[96 + i * 104 + 32..96 + i * 104 + 36].try_into().unwrap()) as usize;
    let (a, b, c) = (len(0), len(1), len(2));
    [&fwu[512..512 + a], &fwu[512 + a..512 + a + b], &fwu[512 + a + b..512 + a + b + c]]
}

fn pad(image: &[u8]) -> Vec<u8> {
    let mut v = image.to_vec();
    v.resize(image.len().div_ceil(SECTOR) * SECTOR, 0xff);
    v
}

/// A ustar header as GNU tar writes it with --format=ustar --owner=0
/// --group=0 --numeric-owner --mtime=@0 (fpvOS's post-image.sh).
fn header(name: &str, mode: u32, size: usize, dir: bool) -> [u8; 512] {
    let mut h = [0u8; 512];
    let mut put = |at: usize, s: &[u8]| h[at..at + s.len()].copy_from_slice(s);
    put(0, name.as_bytes());
    put(100, format!("{mode:07o}\0").as_bytes());
    put(108, b"0000000\0");
    put(116, b"0000000\0");
    put(124, format!("{size:011o}\0").as_bytes());
    put(136, b"00000000000\0");
    put(156, if dir { b"5" } else { b"0" });
    put(257, b"ustar\x0000");
    // no user or group name, no device numbers: left empty
    h[148..156].fill(b' ');
    let sum: u32 = h.iter().map(|&b| b as u32).sum();
    h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    h
}

/// What a bundle is made of: padded images, the boot record for one unit
/// (`record`, under `record_name`) with the stock record it was made from
/// (`stock`, whose SHA-256 goes under `stock_name`), and the installer's files.
/// A unit on bank 0: gpt-tail.bin, for its record 0 (gpt0.sha256). A unit on
/// bank 1: gpt-head.bin, for the flash's last 0x5000 bytes (gpt1.sha256).
struct Parts<'a> {
    kernel: &'a [u8],
    dtb: &'a [u8],
    root: &'a [u8],
    record_name: &'static str,
    record: &'a [u8],
    stock_name: &'static str,
    stock: &'a [u8],
    install_sh: &'a [u8],
    readme: &'a [u8],
    proc_mtd: &'a [u8],
}

/// The install bundle for a checked AIO .fwu, for the reference unit (the
/// build's own bundle).
pub fn tar_from_fwu(fwu: &[u8]) -> Vec<u8> {
    let [kernel, dtb, root] = images(fwu);
    let (kernel, dtb, root) = (pad(kernel), pad(dtb), pad(root));
    tar_of(&Parts {
        kernel: &kernel,
        dtb: &dtb,
        root: &root,
        record_name: "gpt-tail.bin",
        record: crate::aio_gpt::STOCK_TAIL,
        stock_name: "gpt0.sha256",
        stock: crate::aio_gpt::STOCK_RECORD0,
        install_sh: INSTALL_SH,
        readme: README,
        proc_mtd: PROC_MTD,
    })
}

/// `bundle` (an install bundle) made for `unit`: its images and installer,
/// with that unit's boot record, for the bank stock is not on there.
pub fn for_unit(bundle: &[u8], unit: &crate::aio_gpt::Unit) -> Result<Vec<u8>, String> {
    use crate::aio_gpt::Unit;
    let file = |n: &str| crate::aio_ram::tar_file(bundle, n).ok_or_else(|| format!("the install bundle has no {n}"));
    let (record_name, record, stock_name, stock): (_, &[u8], _, &[u8]) = match unit {
        Unit::StockOn0 { record0, tail } => ("gpt-tail.bin", tail, "gpt0.sha256", record0),
        Unit::StockOn1 { tail, head } => ("gpt-head.bin", head, "gpt1.sha256", tail),
    };
    Ok(tar_of(&Parts {
        kernel: file("kernel.img")?,
        dtb: file("betafpv-p1-aio.dtb")?,
        root: file("rootfs.squashfs")?,
        record_name,
        record,
        stock_name,
        stock,
        install_sh: file("install.sh")?,
        readme: file("README.txt")?,
        proc_mtd: file("proc-mtd.expected")?,
    }))
}
fn tar_of(p: &Parts) -> Vec<u8> {
    let gpt0 = format!("{}\n", crate::hash::sha256(p.stock));
    let sums: String = [
        ("kernel.img", p.kernel),
        ("betafpv-p1-aio.dtb", p.dtb),
        ("rootfs.squashfs", p.root),
        (p.record_name, p.record),
        (p.stock_name, gpt0.as_bytes()),
        ("install.sh", p.install_sh),
        ("proc-mtd.expected", p.proc_mtd),
    ]
    .iter()
    .map(|(n, b)| format!("{}  {n}\n", crate::hash::sha256(b)))
    .collect();
    // sorted by name, as --sort=name; the modes are the build's files'
    let files: [(&str, u32, &[u8]); 9] = [
        ("README.txt", 0o644, p.readme),
        ("SHA256SUMS", 0o644, sums.as_bytes()),
        ("betafpv-p1-aio.dtb", 0o755, p.dtb),
        (p.record_name, 0o644, p.record),
        (p.stock_name, 0o644, gpt0.as_bytes()),
        ("install.sh", 0o755, p.install_sh),
        ("kernel.img", 0o644, p.kernel),
        ("proc-mtd.expected", 0o644, p.proc_mtd),
        ("rootfs.squashfs", 0o644, p.root),
    ];
    let mut tar = Vec::with_capacity(files.iter().map(|f| f.2.len() + 1024).sum::<usize>() + 20 * 512);
    tar.extend(header(&format!("{DIR}/"), 0o755, 0, true));
    for (name, mode, data) in files {
        tar.extend(header(&format!("{DIR}/{name}"), mode, data.len(), false));
        tar.extend(data);
        tar.resize(tar.len().div_ceil(512) * 512, 0);
    }
    // two zero blocks, then GNU tar's padding to a 10 KiB record
    tar.resize(tar.len() + 1024, 0);
    tar.resize(tar.len().div_ceil(10240) * 10240, 0);
    tar
}

/// An AIO .fwu, checked as the web flasher checks it, made into the bundle.
pub fn from_fwu(fwu: Vec<u8>) -> Result<Made, String> {
    let b = install::check_bundle(fwu, &TARGET, None)?;
    Ok(Made { tar: tar_from_fwu(&b.bytes), release: b.label, fwu_sha256: b.sha256 })
}

/// A file named on the command line: an AIO .fwu, or (development) an
/// install bundle from the fpvOS build as it is.
pub fn from_file(path: &std::path::Path) -> Result<Made, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.starts_with(b"FPVOSUP1") {
        return from_fwu(bytes);
    }
    crate::aio::check_bundle(&bytes)?;
    let sha = crate::hash::sha256(&bytes);
    Ok(Made { tar: bytes, release: format!("the file {}", path.display()), fwu_sha256: sha })
}

/// Once made, a session keeps its bundle: every step (check, bank 1, the RAM
/// start, select) then sends the same one, and `select` only selects a bank
/// that holds exactly it.
static MADE: Mutex<Option<Arc<Made>>> = Mutex::new(None);

/// The bundle: this session's, else the newest fpvOS release for the AIO in
/// the flasher's catalog (or FPVOS_CATALOG_URL's), downloaded and made.
/// A test build (built with FPVOS_COMPANION_LOCAL_FIRMWARE set) installs the
/// P1 AIO's fpvOS only from a file next to the app, `fpvos-p1-aio-….fwu`,
/// and never downloads it: what a tester is sent is what goes on the unit.
pub fn local_only() -> bool {
    option_env!("FPVOS_COMPANION_LOCAL_FIRMWARE").is_some_and(|v| !v.is_empty())
}

/// The one `fpvos-p1-aio-*.fwu` next to the app. Err: none, or several.
pub fn local_file() -> Result<std::path::PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("where this app is: {e}"))?;
    let dir = exe.parent().ok_or("where this app is: no folder")?.to_path_buf();
    let mut found: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                let n = n.to_ascii_lowercase();
                n.starts_with("fpvos-p1-aio") && n.ends_with(".fwu")
            })
        })
        .collect();
    found.sort();
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err(format!(
            "This test build installs only the fpvOS file sent with it (fpvos-p1-aio-….fwu), next to the app, and there is none in {}. Put it back there and try again. Nothing was done.",
            dir.display()
        )),
        _ => Err(format!("There are {} fpvOS files (fpvos-p1-aio-….fwu) next to the app, in {}: keep only the one sent with it. Nothing was done.", found.len(), dir.display())),
    }
}

pub fn get(report: install::Report, cancel: &AtomicBool) -> Result<Arc<Made>, String> {
    if let Some(m) = MADE.lock().unwrap().clone() {
        return Ok(m);
    }
    if local_only() {
        let path = local_file()?;
        report(install::Update::Log(format!("firmware: {} (this test build installs only the file next to it; nothing is downloaded)", path.display())));
        let made = Arc::new(from_file(&path)?);
        report(install::Update::Log(format!("firmware: checked, fpvOS {}, sha256 {}", made.release, made.fwu_sha256)));
        *MADE.lock().unwrap() = Some(made.clone());
        return Ok(made);
    }
    let plan = install::Plan { target: &TARGET, unit: None, file: None, flasher: None };
    let b = install::firmware(&plan, report, cancel)?;
    let made = Arc::new(Made { tar: tar_from_fwu(&b.bytes), release: b.label, fwu_sha256: b.sha256 });
    *MADE.lock().unwrap() = Some(made.clone());
    Ok(made)
}

/// A file given on the command line instead of the catalog, for the session.
pub fn use_file(path: &std::path::Path) -> Result<Arc<Made>, String> {
    let made = Arc::new(from_file(path)?);
    *MADE.lock().unwrap() = Some(made.clone());
    Ok(made)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A well-formed AIO .fwu around these images (as tools/fpvos-update's
    /// package.py builds one).
    pub(crate) fn fwu(images: [&[u8]; 3], label: &str) -> Vec<u8> {
        let mut h = vec![0u8; 512];
        h[..8].copy_from_slice(b"FPVOSUP1");
        let total = 512 + images.iter().map(|i| i.len()).sum::<usize>();
        h[8..12].copy_from_slice(&1u32.to_le_bytes());
        h[12..16].copy_from_slice(&TARGET.board_id.to_le_bytes());
        h[16..20].copy_from_slice(&(total as u32).to_le_bytes());
        h[20..24].copy_from_slice(&3u32.to_le_bytes());
        h[24..24 + label.len()].copy_from_slice(label.as_bytes());
        for (i, (name, img)) in TARGET.names.iter().zip(images).enumerate() {
            let at = 96 + i * 104;
            h[at..at + name.len()].copy_from_slice(name.as_bytes());
            h[at + 32..at + 36].copy_from_slice(&(img.len() as u32).to_le_bytes());
            h[at + 36..at + 100].copy_from_slice(crate::hash::sha256(img).as_bytes());
        }
        let crc = crate::hash::crc32(&h);
        h[508..512].copy_from_slice(&crc.to_le_bytes());
        h.extend(images.concat());
        h
    }

    #[test]
    fn a_fwu_becomes_an_install_bundle_the_installer_accepts() {
        let (k, d, r) = (vec![1u8; 5000], vec![2u8; 300], vec![3u8; 8192]);
        let made = from_fwu(fwu([&k, &d, &r], "2026.12.test")).unwrap();
        assert_eq!(made.release, "2026.12.test");
        let tar = &made.tar;
        crate::aio::check_bundle(tar).unwrap();
        assert_eq!(tar.len() % 10240, 0);
        let file = |n: &str| crate::aio_ram::tar_file(tar, n).unwrap();
        // padded to whole sectors with erased flash
        assert_eq!(file("kernel.img").len(), 8192);
        assert_eq!(&file("kernel.img")[..5000], &k[..]);
        assert!(file("kernel.img")[5000..].iter().all(|&b| b == 0xff));
        assert_eq!(file("betafpv-p1-aio.dtb").len(), 4096);
        assert_eq!(file("rootfs.squashfs"), &r[..]);
        assert_eq!(file("install.sh"), INSTALL_SH);
        let sums = String::from_utf8(file("SHA256SUMS").to_vec()).unwrap();
        assert_eq!(sums.lines().count(), 7);
        assert!(sums.contains(&format!("{}  kernel.img", crate::hash::sha256(file("kernel.img")))));
        // for the reference unit
        assert_eq!(file("gpt-tail.bin"), crate::aio_gpt::STOCK_TAIL);
        assert_eq!(file("gpt0.sha256"), format!("{}\n", crate::hash::sha256(crate::aio_gpt::STOCK_RECORD0)).as_bytes());
    }

    #[test]
    fn a_bundle_is_made_for_the_unit_plugged_in() {
        let made = from_fwu(fwu([&vec![1u8; 5000], &[2u8; 300], &[3u8; 8192]], "2026.12.test")).unwrap();
        use crate::aio_gpt::{Read, Unit, RECORD0_SIZE, STOCK1_HEAD, STOCK1_TAIL, STOCK_RECORD0, TAIL_SIZE};
        let on0 = |record0: &[u8]| Unit::of(&Read { stock_bank: 0, record0: record0.to_vec(), tail: vec![0xff; TAIL_SIZE] });
        let for_unit = |tar: &[u8], record0: &[u8]| on0(record0).and_then(|u| super::for_unit(tar, &u));
        // the reference unit's record: the same bundle
        assert!(for_unit(&made.tar, STOCK_RECORD0).unwrap() == made.tar);
        // another unit's: its boot record and record's SHA-256, all else the same
        let unit2 = include_bytes!("../assets/p1-aio-installer/tests/stock-2.1.2-gpt-primary-unit2.bin");
        let tar = for_unit(&made.tar, unit2).unwrap();
        crate::aio::check_bundle(&tar).unwrap();
        assert_eq!(tar.len(), made.tar.len());
        let (file, base) = (|n: &str| crate::aio_ram::tar_file(&tar, n).unwrap(), |n: &str| crate::aio_ram::tar_file(&made.tar, n).unwrap());
        assert_eq!(file("gpt-tail.bin"), &include_bytes!("../assets/p1-aio-installer/tests/gpt-tail-unit2.bin")[..]);
        assert_eq!(file("gpt0.sha256"), format!("{}\n", crate::hash::sha256(unit2)).as_bytes());
        for n in ["kernel.img", "betafpv-p1-aio.dtb", "rootfs.squashfs", "install.sh", "README.txt", "proc-mtd.expected"] {
            assert_eq!(file(n), base(n), "{n}");
        }
        let sums = String::from_utf8(file("SHA256SUMS").to_vec()).unwrap();
        for n in ["gpt-tail.bin", "gpt0.sha256", "kernel.img"] {
            assert!(sums.contains(&format!("{}  {n}\n", crate::hash::sha256(file(n)))), "{n}");
        }
        // a record that is not stock's: nothing made
        assert!(for_unit(&made.tar, &[0xff; RECORD0_SIZE]).is_err());
        // a unit whose stock runs from bank 1: record 0 for bank 0, and the
        // SHA-256 of the flash's end it was made from, in place of the others
        let unit = Unit::of(&Read { stock_bank: 1, record0: vec![0xff; RECORD0_SIZE], tail: STOCK1_TAIL.to_vec() }).unwrap();
        let tar = super::for_unit(&made.tar, &unit).unwrap();
        crate::aio::check_bundle(&tar).unwrap();
        let file = |n: &str| crate::aio_ram::tar_file(&tar, n);
        assert_eq!(file("gpt-head.bin").unwrap(), STOCK1_HEAD);
        assert_eq!(file("gpt1.sha256").unwrap(), format!("{}\n", crate::hash::sha256(STOCK1_TAIL)).as_bytes());
        assert!(file("gpt-tail.bin").is_none() && file("gpt0.sha256").is_none());
        let sums = String::from_utf8(file("SHA256SUMS").unwrap().to_vec()).unwrap();
        assert_eq!(sums.lines().count(), 7);
        for n in ["gpt-head.bin", "gpt1.sha256", "kernel.img", "install.sh"] {
            assert!(sums.contains(&format!("{}  {n}\n", crate::hash::sha256(file(n).unwrap()))), "{n}");
        }
        for n in ["kernel.img", "betafpv-p1-aio.dtb", "rootfs.squashfs", "install.sh", "README.txt", "proc-mtd.expected"] {
            assert_eq!(file(n).unwrap(), base(n), "{n}");
        }
    }

    #[test]
    fn another_boards_fwu_is_refused() {
        let mut f = fwu([&[1; 10], &[2; 10], &[3; 10]], "x");
        f[12] ^= 1;
        assert!(from_fwu(f).is_err());
        let mut f = fwu([&[1; 10], &[2; 10], &[3; 10]], "x");
        let last = f.len() - 1;
        f[last] ^= 1;
        assert!(from_fwu(f).unwrap_err().contains("damaged"));
    }

    /// The bundle this app makes from a build's .fwu is byte for byte the
    /// build's own install bundle: FPVOS_AIO_FWU and FPVOS_AIO_TAR, the
    /// same build's (output/p1-aio/images).
    #[test]
    #[ignore]
    fn the_bundle_is_the_builds_own() {
        let fwu = std::fs::read(std::env::var("FPVOS_AIO_FWU").unwrap()).unwrap();
        let tar = std::fs::read(std::env::var("FPVOS_AIO_TAR").unwrap()).unwrap();
        let made = from_fwu(fwu).unwrap();
        assert_eq!(made.tar.len(), tar.len());
        assert!(made.tar == tar, "differs first at byte {}", made.tar.iter().zip(&tar).position(|(a, b)| a != b).unwrap());
    }

    /// The page's way: the newest fpvos-p1-aio release in a flasher page's
    /// catalog (FPVOS_AIO_PAGE, ending in '/': its firmware/catalog.json, as
    /// tools/make-catalog.mjs writes it), downloaded, checked and made into
    /// the bundle, byte for byte FPVOS_AIO_TAR (the same build's).
    #[test]
    #[ignore]
    fn the_catalogs_release_makes_the_builds_bundle() {
        let page = std::env::var("FPVOS_AIO_PAGE").unwrap();
        let tar = std::fs::read(std::env::var("FPVOS_AIO_TAR").unwrap()).unwrap();
        let plan = install::Plan { target: &TARGET, unit: None, file: None, flasher: Some(page) };
        let report = |u: install::Update| {
            if let install::Update::Log(l) = u {
                println!("{l}");
            }
        };
        let b = install::firmware(&plan, &report, &AtomicBool::new(false)).unwrap();
        assert!(tar_from_fwu(&b.bytes) == tar);
    }
}
