//! The P1 AIO's install bundle, made by this app from the flasher catalog's
//! fpvOS release, as every other board's firmware comes.
//!
//! The catalog lists the AIO's `.fwu` (kernel, device tree, squashfs root: the
//! same file the web flasher updates an AIO already on fpvOS with). The stock
//! side of the install is not firmware and is carried here, as the other
//! boards' RAM updaters are: `install.sh`, the boot record that selects bank 1
//! (`gpt-tail.bin`), stock 2.1.2's `/proc/mtd` and the README, from fpvOS's
//! board/p1-aio (assets/p1-aio-installer/README.md has the commit). The images
//! are padded to whole 4 KiB sectors with 0xff and packed with a SHA256SUMS
//! into `fpvos-p1-aio-install.tar`, exactly as fpvOS's post-image.sh packs it:
//! the same bytes, which `install.sh` checks before it writes anything.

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
const GPT_TAIL: &[u8] = include_bytes!("../assets/p1-aio-installer/gpt-tail.bin");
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

/// The install bundle for a checked AIO .fwu.
pub fn tar_from_fwu(fwu: &[u8]) -> Vec<u8> {
    let [kernel, dtb, root] = images(fwu);
    let (kernel, dtb, root) = (pad(kernel), pad(dtb), pad(root));
    let sums: String = [
        ("kernel.img", &kernel[..]),
        ("betafpv-p1-aio.dtb", &dtb[..]),
        ("rootfs.squashfs", &root[..]),
        ("gpt-tail.bin", GPT_TAIL),
        ("install.sh", INSTALL_SH),
        ("proc-mtd.expected", PROC_MTD),
    ]
    .iter()
    .map(|(n, b)| format!("{}  {n}\n", crate::hash::sha256(b)))
    .collect();
    // sorted by name, as --sort=name; the modes are the build's files'
    let files: [(&str, u32, &[u8]); 8] = [
        ("README.txt", 0o644, README),
        ("SHA256SUMS", 0o644, sums.as_bytes()),
        ("betafpv-p1-aio.dtb", 0o755, &dtb),
        ("gpt-tail.bin", 0o644, GPT_TAIL),
        ("install.sh", 0o755, INSTALL_SH),
        ("kernel.img", 0o644, &kernel),
        ("proc-mtd.expected", 0o644, PROC_MTD),
        ("rootfs.squashfs", 0o644, &root),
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
pub fn get(report: install::Report, cancel: &AtomicBool) -> Result<Arc<Made>, String> {
    if let Some(m) = MADE.lock().unwrap().clone() {
        return Ok(m);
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
        assert_eq!(sums.lines().count(), 6);
        assert!(sums.contains(&format!("{}  kernel.img", crate::hash::sha256(file("kernel.img")))));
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
