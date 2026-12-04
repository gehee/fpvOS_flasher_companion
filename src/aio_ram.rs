//! The P1 AIO through stock's U-Boot USB loader (1d6b:0100): start the fpvOS
//! that is on its spare bank from RAM, read the kernel log after a failed
//! start, and erase fpvOS's boot record so stock boots again.
//!
//! A port of the AIO RAM kit's `aio-ram.py` (its `diagnose --dtb flash --root
//! flash --go`, `crashlog` and `stock`), which has run on a unit: the same
//! frames, the same U-Boot commands in the same order. The RAM start sends no
//! flash command; back-to-stock sends `sf probe`, two `sf read`s and one `sf
//! erase`, of the 64 KiB that hold fpvOS's record and nothing else: the
//! flash's last, or the gpt partition on a unit whose stock runs from bank 1
//! (there the flash's end holds stock's record, which is never erased).
//!
//! The sequences are written against `Uboot`, so a small U-Boot stand-in
//! (tests) checks every command line they build.

use crate::loader::{DTB_ADDR, KERNEL_ADDR, SCRATCH};

/// What the sequences need of the loader.
pub trait Uboot {
    /// One U-Boot command, at most 15 characters.
    fn command(&mut self, text: &str) -> Result<(), String>;
    fn read(&mut self, addr: u64, size: usize) -> Result<Vec<u8>, String>;
    /// Set the four-byte scratch word results are fetched through.
    fn poke(&mut self, word: [u8; 4]) -> Result<(), String>;
    /// Put an image in RAM and check it there (U-Boot's crc32).
    fn load(&mut self, name: &str, addr: u64, data: &[u8]) -> Result<(), String>;
}

type Log<'a> = &'a dyn Fn(String);

/// The installed unit's kernel line (its device tree's, as the SPL completes
/// it), less `mtdparts=`, which this kernel does not use: no initrd, the root
/// is the squashfs on fpvOS's bank, userapp1 (mtdblock17), or userapp0
/// (mtdblock16) on a unit whose stock runs from bank 1.
pub fn flash_root_args(fpvos_bank: u8) -> String {
    format!(
        "console=ttyS0,1152000 earlycon loglevel=4 mem=128M clk_ignore_unused root=/dev/mtdblock{} rootfstype=squashfs rootwait ro",
        16 + u32::from(fpvos_bank == 1)
    )
}

/// The boot-request word (0x0a106138): 3 asks the SPL for this loader. The
/// kernel's boot guard counts failed boots in it and sends the third in a row
/// here; presetting 0x202 makes a first crash or hang come back to the loader,
/// where the dead kernel's log is still in RAM. A power cycle clears it.
const BOOT_WORD: &str = "a106138";
const TRAP: &str = "mw a106138 202";

/// Where `bootm loados` unpacks the kernel.
const IMAGE_ADDR: u64 = 0x2020_0000;
/// printk's buffer (`__log_buf`), 128 KiB.
const LOG_LEN: usize = 0x2_0000;

/// The kernel being started, as `bootm loados` must leave it at IMAGE_ADDR:
/// its length and CRC-32, worked out from the kernel itself (its LZ4 frame).
pub struct Unpacked {
    pub len: usize,
    pub crc: u32,
    /// The arm64 Image header's size in memory, bss included.
    pub image_size: u64,
}

impl Unpacked {
    pub fn of(kernel: &[u8]) -> Result<Unpacked, String> {
        let payload = u32::from_be_bytes([kernel[0x4c], kernel[0x4d], kernel[0x4e], kernel[0x4f]]) as usize;
        let lz4 = kernel.get(0x80..0x80 + payload).ok_or("The kernel is truncated.")?;
        let image = crate::lz4::unframe(lz4).map_err(|e| format!("The kernel cannot be unpacked: {e}."))?;
        if image.len() < 64 || &image[56..60] != b"ARM\x64" {
            return Err("The kernel is not an arm64 Linux image.".into());
        }
        let image_size = u64::from_le_bytes(image[16..24].try_into().unwrap());
        Ok(Unpacked { len: image.len(), crc: crate::hash::crc32(&image), image_size })
    }

    /// Where its printk buffer is, for the kernels whose System.map this app
    /// has seen: kernels alike in length and size in memory have the same
    /// layout (a new build of the same source differs only in its version
    /// string). Reading the wrong place only shows no log.
    pub fn log_addr(&self) -> Option<u64> {
        KNOWN_LOGS.iter().find(|k| (k.0, k.1) == (self.len, self.image_size)).map(|k| IMAGE_ADDR + k.2)
    }
}

/// (Image length, Image size in memory, `__log_buf` - `_text`) from
/// System.map: fpvOS's p1-aio kernel 6.18.36 of 2026-11-30 and 2026-12-01
/// (the p1-aio branch at 172ae455).
const KNOWN_LOGS: &[(usize, u64, u64)] = &[(7_780_452, 0x7c_0000, 0x77_68f8)];

/// The two places a GPT record is in, each read whole as its 64 KiB: record 1
/// in the flash's last 0x5000 bytes, record 0 at the start of the gpt
/// partition. One is stock's and the other fpvOS's, and the 64 KiB around
/// fpvOS's hold nothing else: a 64 KiB erase suits either sector size U-Boot
/// may use for this NOR.
const TAIL_OFF: u64 = 0x1ff_0000;
const TAIL_LEN: usize = 0x1_0000;
const TAIL_RAM: u64 = 0x24c0_0000;
const RECORD_OFF: usize = 0xb000;
const HEAD_OFF: u64 = 0x9_0000;
const HEAD_RAM: u64 = TAIL_RAM + 0x2_0000;

fn run(u: &mut dyn Uboot, list: &[&str]) -> Result<(), String> {
    list.iter().try_for_each(|c| u.command(c))
}

/// A long value, built up in 15-character commands.
fn set_words(u: &mut dyn Uboot, var: &str, text: &str) -> Result<(), String> {
    let mut first = true;
    for word in text.split_whitespace() {
        let mut pieces = vec![&word[..word.len().min(6)]];
        let mut i = 6;
        while i < word.len() {
            pieces.push(&word[i..(i + 5).min(word.len())]);
            i += 5;
        }
        for (n, piece) in pieces.iter().enumerate() {
            if first {
                u.command(&format!("set {var} {piece}"))?;
                first = false;
            } else if n == 0 {
                u.command(&format!("set {var} ${var} {piece}"))?;
            } else {
                u.command(&format!("set {var} ${{{var}}}{piece}"))?;
            }
        }
    }
    Ok(())
}

/// U-Boot's return code of the command just run (`$?`), fetched through RAM.
fn status(u: &mut dyn Uboot) -> Result<u32, String> {
    u.poke([0xee; 4])?;
    u.command(&format!("mw {SCRATCH:x} $?"))?;
    let b = u.read(SCRATCH, 4)?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn boot_word(u: &mut dyn Uboot) -> Result<u32, String> {
    u.poke([0xee; 4])?;
    run(u, &[&format!("set b {BOOT_WORD}"), &format!("set c {SCRATCH:x}"), "cp.l $b $c 1"])?;
    let b = u.read(SCRATCH, 4)?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// U-Boot's crc32 of `len` bytes at `$<var>` (already set), big-endian as it
/// stores it. The scratch word is zeroed first so an earlier value cannot pass.
fn crc_at(u: &mut dyn Uboot, var: &str, len: usize) -> Result<u32, String> {
    u.poke([0; 4])?;
    run(u, &[&format!("set s {len:x}"), &format!("set c {SCRATCH:x}"), &format!("crc32 ${var} $s $c")])?;
    let b = u.read(SCRATCH, 4)?;
    Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn checked(u: &mut dyn Uboot, cmd: &str, what: &str, log: Log) -> Result<(), String> {
    log(format!("U-Boot: {what}"));
    u.command(cmd)?;
    let rc = status(u)?;
    if rc != 0 {
        let silent = if rc == 0xeeee_eeee { " (the command channel did not answer)" } else { "" };
        return Err(format!("\"{what}\" failed in U-Boot (return code {rc:#x}){silent}. Nothing was written to the flash. Unplug the AIO for five seconds: it starts stock."));
    }
    Ok(())
}

/// Load the kernel and device tree, set the installed unit's kernel line, and
/// run `bootm` one stage at a time, checking each; then set the crash trap
/// and start the kernel. Sends no flash command.
pub fn start_from_ram(u: &mut dyn Uboot, kernel: &[u8], dtb: &[u8], fpvos_bank: u8, log: Log) -> Result<(), String> {
    let unpacked = Unpacked::of(kernel)?;
    u.load("kernel", KERNEL_ADDR, kernel)?;
    u.load("device tree", DTB_ADDR, dtb)?;
    // The kernel line, then fdt_high, initrd_high and bootm_boot_mode, then
    // the addresses: kernel, no initrd ("-"), device tree.
    set_words(u, "x", &flash_root_args(fpvos_bank))?;
    run(
        u,
        &[
            "set bootargs $x",
            "set H ffffffff", "set H $H$H", "set fdt_high $H",
            "set A setenv", "set i initrd_hi", "set c $A $i", "set c ${c}gh $H", "run c",
            "set B bootm_", "set C boot_", "set D mode", "set E nosec",
            "set c $A $B$C", "set c $c$D $E", "run c",
            "set a 24400000", "set r -", "set f 22080000",
        ],
    )?;
    log(format!("boot-request word before bootm: {:#x}", boot_word(u)?));
    // "bootm start <kernel> <initrd> <dtb>" is over the 15-character frame:
    // built in a variable and run. Every bootm call on this U-Boot checks the
    // "OTRA" word at its first address, sub-commands too.
    run(u, &["set k bootm", "set k $k start", "set k $k $a $r", "set k $k $f", "set i ramdisk", "set j bootm $i", "set j $j $a"])?;
    checked(u, "run k", "bootm start $a $r $f", log)?;
    checked(u, "bootm loados $a", "bootm loados $a", log)?;
    u.command(&format!("set d {IMAGE_ADDR:x}"))?;
    let got = crc_at(u, "d", unpacked.len)?;
    if got != unpacked.crc {
        return Err(format!("The kernel did not unpack correctly in RAM (checksum {got:08x}, expected {:08x}).", unpacked.crc) + concat!(" Nothing was started. Unplug the AIO for five seconds: it starts stock."));
    }
    log(format!("the kernel unpacked correctly at {IMAGE_ADDR:#x}"));
    checked(u, "run j", "bootm ramdisk $a", log)?;
    checked(u, "bootm fdt $a", "bootm fdt $a", log)?;
    checked(u, "bootm prep $a", "bootm prep $a", log)?;
    if u.read(DTB_ADDR, 4)? != [0xd0, 0x0d, 0xfe, 0xed] {
        return Err("No device tree at its address after \"bootm prep\". Nothing was started. Unplug the AIO for five seconds: it starts stock.".into());
    }
    log(format!("boot-request word after prep: {:#x}", boot_word(u)?));
    u.command(TRAP)?;
    log(format!("crash trap set; boot-request word now {:#x} (0x202 expected)", boot_word(u)?));
    log("starting the kernel (bootm go)".into());
    u.command("bootm go $a")
}

/// What 64 KiB of the flash hold, read into RAM.
#[derive(Debug, PartialEq, Clone)]
pub enum Area {
    Blank,
    /// A GPT record's place with 13 entries in use: for the flash's end, its
    /// last 0x5000 bytes; for the gpt partition, its first 0x5000 (a stamp
    /// left out). Rebuilt from a few reads and U-Boot's checksums of the rest.
    /// `alone`: the 64 KiB hold nothing else but fpvOS's stamp, so erasing
    /// them erases that record and nothing more.
    Record { image: Vec<u8>, alone: bool },
    Other,
}

const USED: usize = 13 * 128;
const ENTRIES: usize = 128 * 128;
const AREA: usize = crate::aio_gpt::TAIL_SIZE;
const RECORD0: usize = crate::aio_gpt::RECORD0_SIZE;

fn ones(n: usize) -> u32 {
    crate::hash::crc32(&vec![0xff; n])
}

/// U-Boot's crc32 of `len` bytes of RAM at `addr`.
fn crc_of(u: &mut dyn Uboot, addr: u64, len: usize) -> Result<u32, String> {
    u.command(&format!("set e {addr:x}"))?;
    crc_at(u, "e", len)
}

/// Read 64 KiB of the flash at `off` to RAM at `ram` with U-Boot's `sf read`.
/// Needs `sf probe` first.
fn read_area(u: &mut dyn Uboot, off: u64, ram: u64) -> Result<(), String> {
    run(
        u,
        &[
            &format!("set d {ram:x}"), "mw.l $d 0 4000", &format!("set o {off:x}"), &format!("set l {TAIL_LEN:x}"),
            "set k sf read", "set k $k $d $o", "set k $k $l", "run k",
        ],
    )?;
    let rc = status(u)?;
    if rc != 0 {
        return Err(format!("\"sf read\" failed in U-Boot (return code {rc:#x}). Nothing was erased."));
    }
    Ok(())
}

/// The 128 entries at `addr`: the 13 in use, read, and the rest zero, which
/// U-Boot's checksum of all of them confirms. None if they are anything else.
fn entries_at(u: &mut dyn Uboot, addr: u64) -> Result<Option<Vec<u8>>, String> {
    let mut entries = u.read(addr, USED)?;
    entries.resize(ENTRIES, 0);
    Ok((crc_of(u, addr, ENTRIES)? == crate::hash::crc32(&entries)).then_some(entries))
}

fn stamp_or_blank(s: &[u8]) -> bool {
    s.iter().all(|&b| b == 0xff) || stamped(s)
}

/// The flash's last 64 KiB: blank, or a record in the last 0x5000 bytes.
/// Alone: nothing before those; in them, nothing or the stamp fpvOS's updater
/// leaves with an update (STAMP bytes: what is installed), then nothing up to
/// the record. (A stock unit that boots by this record may hold other things
/// earlier in these 64 KiB: they are then not erased.)
fn tail_area(u: &mut dyn Uboot) -> Result<Area, String> {
    read_area(u, TAIL_OFF, TAIL_RAM)?;
    if crc_of(u, TAIL_RAM, TAIL_LEN)? == ones(TAIL_LEN) {
        return Ok(Area::Blank);
    }
    let at = TAIL_RAM + RECORD_OFF as u64;
    let stamp = u.read(at, STAMP)?;
    let gap = crc_of(u, at + STAMP as u64, 0xe00 - STAMP)? == ones(0xe00 - STAMP);
    let alone = crc_of(u, TAIL_RAM, RECORD_OFF)? == ones(RECORD_OFF) && stamp_or_blank(&stamp) && gap;
    let Some(entries) = entries_at(u, at + 0xe00)? else { return Ok(Area::Other) };
    let mut image = stamp;
    // what is between the stamp and the record: erased, or marked as not
    image.resize(0xe00, if gap { 0xff } else { 0 });
    image.extend(entries);
    image.extend(u.read(TAIL_RAM + TAIL_LEN as u64 - 0x200, 0x200)?);
    Ok(Area::Record { image, alone })
}

/// The gpt partition (64 KiB): blank, or record 0 at its start (a sector, the
/// header's sector, the entries). Alone: after it nothing or fpvOS's stamp,
/// then nothing. (Stock's own record 0 may be followed by other things: they
/// are then not erased.)
fn head_area(u: &mut dyn Uboot) -> Result<Area, String> {
    read_area(u, HEAD_OFF, HEAD_RAM)?;
    if crc_of(u, HEAD_RAM, TAIL_LEN)? == ones(TAIL_LEN) {
        return Ok(Area::Blank);
    }
    let stamp = u.read(HEAD_RAM + RECORD0 as u64, STAMP)?;
    let after = RECORD0 + STAMP;
    let alone = stamp_or_blank(&stamp) && crc_of(u, HEAD_RAM + after as u64, TAIL_LEN - after)? == ones(TAIL_LEN - after);
    let Some(entries) = entries_at(u, HEAD_RAM + 0x400)? else { return Ok(Area::Other) };
    let mut image = u.read(HEAD_RAM, 0x400)?;
    image.extend(entries);
    image.resize(AREA, 0xff);
    Ok(Area::Record { image, alone })
}

/// The stamp fpvOS's updater (nor.c) writes beside its record with an update:
/// "FPVOSHA1", the installed bundle's SHA-256 in hex, and a CRC-32 of both.
const STAMP: usize = 76;

fn stamped(s: &[u8]) -> bool {
    s.len() == STAMP
        && s.starts_with(b"FPVOSHA1")
        && s[8..72].iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && s[72..] == crate::hash::crc32(&s[..72]).to_le_bytes()
}

/// Which record is fpvOS's, if the unit starts fpvOS.
#[derive(Debug, PartialEq, Clone, Copy)]
enum Fpvos {
    /// Record 1 at the flash's end: stock is on bank 0, by record 0.
    Tail,
    /// Record 0 in the gpt partition: stock is on bank 1, by record 1.
    Head,
}

/// What the two areas say, as stock's SPL would read them. Ok(Some): fpvOS is
/// selected, by that record, which is exactly the one made from the unit's
/// own stock record (aio_gpt) while the stock record is whole, and is alone
/// in its 64 KiB; erasing those leaves stock's, valid, to boot. Ok(None): stock is selected, by a valid
/// record, and the other place is blank. Err: anything else; nothing is to
/// be erased.
fn fpvos_record(head: &Area, tail: &Area) -> Result<Option<Fpvos>, &'static str> {
    use crate::aio_gpt::{generation, head_for, spl_valid, tail_for};
    let (r0, head_alone, t, tail_alone) = match (head, tail) {
        (Area::Other, _) => return Err("The gpt partition holds something other than a boot record"),
        (_, Area::Other) => return Err("The end of the flash holds something other than a boot record"),
        (Area::Blank, Area::Blank) => return Err("The AIO has no boot record at all"),
        (Area::Record { image: r0, .. }, Area::Blank) => {
            return if spl_valid(&r0[0x200..0x400], &r0[0x400..RECORD0], false) { Ok(None) } else { Err("GPT record 0 is not whole, and there is no other") };
        }
        (Area::Blank, Area::Record { image: t, .. }) => {
            return if spl_valid(&t[AREA - 0x200..], &t[0xe00..AREA - 0x200], true) { Ok(None) } else { Err("GPT record 1 is not whole, and there is no other") };
        }
        (Area::Record { image: r0, alone: a0 }, Area::Record { image: t, alone: a1 }) => (r0, *a0, t, *a1),
    };
    let (h0, h1) = (&r0[0x200..0x400], &t[AREA - 0x200..]);
    if !spl_valid(h0, &r0[0x400..RECORD0], false) || !spl_valid(h1, &t[0xe00..AREA - 0x200], true) {
        return Err("One of the AIO's two boot records is not whole");
    }
    // fpvOS's is the newer one, made from the other, which must be stock's.
    if tail_alone && generation(h1) > generation(h0) && tail_for(&r0[..RECORD0]).is_ok_and(|made| made[0xe00..] == t[0xe00..]) {
        return Ok(Some(Fpvos::Tail));
    }
    if head_alone && generation(h0) > generation(h1) && head_for(t).is_ok_and(|made| made[..RECORD0] == r0[..RECORD0]) {
        return Ok(Some(Fpvos::Head));
    }
    Err("The AIO's two boot records are not stock's and the one fpvOS makes from it")
}

/// From the loader: erase fpvOS's boot record, so the SPL boots stock's bank.
/// `check` only reports. Ok: what is now true, for the user.
pub fn back_to_stock(u: &mut dyn Uboot, check: bool, log: Log) -> Result<&'static str, String> {
    u.command("sf probe")?;
    let rc = status(u)?;
    if rc != 0 {
        return Err(format!("\"sf probe\" failed in U-Boot (return code {rc:#x}). Nothing was erased."));
    }
    let (head, tail) = (head_area(u)?, tail_area(u)?);
    let which = match fpvos_record(&head, &tail) {
        Ok(None) => {
            log("one whole boot record, stock's, and the other place erased: no fpvOS boot record".into());
            return Ok("The AIO has no fpvOS boot record: it already starts stock. Unplug it for five seconds.");
        }
        Ok(Some(which)) => which,
        Err(why) => return Err(format!("{why}: not erasing anything. Send the log.")),
    };
    let (off, what) = match which {
        Fpvos::Tail => (TAIL_OFF, "the last 64 KiB of the flash"),
        Fpvos::Head => (HEAD_OFF, "the gpt partition"),
    };
    log(format!(
        "found fpvOS's boot record in {what} (the AIO starts fpvOS); stock's is {}, whole",
        if which == Fpvos::Tail { "GPT record 0, in the gpt partition" } else { "GPT record 1, at the end of the flash" }
    ));
    if check {
        return Ok("The AIO has fpvOS's boot record: it starts fpvOS. Nothing was erased.");
    }
    log(format!("erasing {what} ({off:#x}, {TAIL_LEN:#x})"));
    run(u, &[&format!("set o {off:x}"), &format!("set l {TAIL_LEN:x}")])?;
    u.command("sf erase $o $l")?;
    std::thread::sleep(ERASE_WAIT);
    let rc = status(u)?;
    if rc != 0 {
        return Err(format!("\"sf erase\" failed in U-Boot (return code {rc:#x}). Run it again; the log says what the flash holds."));
    }
    // Read back: fpvOS's record gone, stock's as it was.
    let (head_now, tail_now) = (head_area(u)?, tail_area(u)?);
    let (erased, kept, was) = if which == Fpvos::Tail { (&tail_now, &head_now, &head) } else { (&head_now, &tail_now, &tail) };
    if *erased != Area::Blank {
        return Err("fpvOS's boot record does not read back erased. Run it again.".into());
    }
    if kept != was || fpvos_record(&head_now, &tail_now) != Ok(None) {
        return Err("Stock's boot record does not read back as it was. Do not unplug the AIO: save the log and send it.".into());
    }
    log("erased and read back blank; stock's boot record reads back whole".into());
    Ok("fpvOS's boot record is erased. Unplug the AIO for five seconds: it starts stock.")
}

#[cfg(not(test))]
const ERASE_WAIT: std::time::Duration = std::time::Duration::from_secs(3);
#[cfg(test)]
const ERASE_WAIT: std::time::Duration = std::time::Duration::from_millis(0);

/// printk's buffer is records of text between binary ids: the printable runs.
fn text_of(raw: &[u8]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut run = Vec::new();
    for &b in raw.iter().chain(std::iter::once(&0)) {
        if (32..127).contains(&b) || b == 9 {
            run.push(b);
        } else {
            if run.len() >= 4 {
                lines.push(String::from_utf8_lossy(&run).into_owned());
            }
            run.clear();
        }
    }
    lines
}

/// After a failed start caught by the trap: the dead kernel's log, still in
/// RAM. `progress(done, total)` as it is read (128 KiB, slowly).
pub fn crash_log(u: &mut dyn Uboot, log_addr: u64, mut progress: impl FnMut(usize, usize)) -> Result<Vec<String>, String> {
    let mut raw = Vec::with_capacity(LOG_LEN);
    while raw.len() < LOG_LEN {
        let n = (LOG_LEN - raw.len()).min(15 * 256);
        raw.extend(u.read(log_addr + raw.len() as u64, n)?);
        progress(raw.len(), LOG_LEN);
    }
    Ok(text_of(&raw))
}

/// A file of the install bundle (a ustar archive), by its name's end.
pub(crate) fn tar_file<'a>(tar: &'a [u8], name: &str) -> Option<&'a [u8]> {
    let mut at = 0;
    while at + 512 <= tar.len() {
        let h = &tar[at..at + 512];
        if h.iter().all(|&b| b == 0) {
            break;
        }
        let entry = std::str::from_utf8(&h[..100]).ok()?.trim_end_matches('\0');
        let size = usize::from_str_radix(std::str::from_utf8(&h[124..135]).ok()?.trim_matches(|c| c == '\0' || c == ' '), 8).ok()?;
        let data = tar.get(at + 512..at + 512 + size)?;
        if entry.ends_with(&format!("/{name}")) && h[156] == b'0' {
            return Some(data);
        }
        at += 512 + size.div_ceil(512) * 512;
    }
    None
}

/// The kernel and device tree the install bundle carries, without the 0xff
/// padding the flash install adds: `kernel.img` as the build makes it (an
/// "OTRA" header, a uImage, rounded up to 512 bytes) and the tree at its own
/// length.
pub fn images(bundle: &[u8]) -> Result<(&[u8], &[u8]), String> {
    let bad = |what: &str| format!("The install bundle has no usable {what}.");
    let k = tar_file(bundle, "kernel.img").ok_or_else(|| bad("kernel"))?;
    if k.len() < 0x80 || &k[..4] != b"OTRA" || k[0x40..0x44] != [0x27, 0x05, 0x19, 0x56] {
        return Err(bad("kernel"));
    }
    let payload = u32::from_be_bytes([k[0x4c], k[0x4d], k[0x4e], k[0x4f]]) as usize;
    let len = (0x80 + payload).div_ceil(512) * 512;
    let kernel = k.get(..len).ok_or_else(|| bad("kernel"))?;
    let d = tar_file(bundle, "betafpv-p1-aio.dtb").ok_or_else(|| bad("device tree"))?;
    if d.len() < 8 || d[..4] != [0xd0, 0x0d, 0xfe, 0xed] {
        return Err(bad("device tree"));
    }
    let len = u32::from_be_bytes([d[4], d[5], d[6], d[7]]) as usize;
    let dtb = d.get(..len).ok_or_else(|| bad("device tree"))?;
    Ok((kernel, dtb))
}

// ---- the real loader --------------------------------------------------------

use crate::aio::Mode;
use crate::engine::{Detected, Report, Step, Update};
use crate::loader::Loader;
use std::time::{Duration, Instant};

struct Real<'a> {
    link: &'a Loader,
    report: &'a Report<'a>,
}

impl Uboot for Real<'_> {
    fn command(&mut self, text: &str) -> Result<(), String> {
        self.link.commands(&[text])
    }
    fn read(&mut self, addr: u64, size: usize) -> Result<Vec<u8>, String> {
        self.link.peek(addr, size)
    }
    fn poke(&mut self, word: [u8; 4]) -> Result<(), String> {
        self.link.poke_scratch(word)
    }
    fn load(&mut self, name: &str, addr: u64, data: &[u8]) -> Result<(), String> {
        let report = self.report;
        report(Update::Status(format!("Loading the {name} into RAM ({} bytes)…", data.len())));
        let crc = crate::hash::crc32(data);
        let progress = |done: usize, total: usize| report(Update::Progress { name: name.to_string(), done, total });
        match self.link.load_image(addr, data, crc, progress) {
            // Several frames in flight is the fast way; one at a time is the
            // way the RAM kit has loaded this unit. RAM only: trying again is free.
            Err(e) if e.to_lowercase().contains("checksum mismatch") => {
                report(Update::Status(format!("{name}: {e} Loading it again, one frame at a time…")));
                self.link.load_image_sync(addr, data, crc, progress)?;
            }
            other => other?,
        }
        report(Update::Status(format!("{name}: verified on-device (CRC32 {crc:08x}).")));
        Ok(())
    }
}

/// Wait for the AIO's USB loader, open it and verify it is stock 2.1.2's.
fn open_loader(reboot_sent: bool, report: &Report) -> Result<Loader, String> {
    let mut link = Loader::new()?;
    // 15 bytes a frame both ways, as the RAM kit drives this loader
    link.set_chunks(15, Some(15));
    link.set_candidates(&[&crate::loader::AIO]);
    report(Update::Status("Waiting for the AIO's USB loader (1d6b:0100)…".into()));
    crate::engine::loader_ready(&mut link, reboot_sent, report)?;
    report(Update::Step(Step::Verify));
    report(Update::Status("Verifying the loader…".into()));
    link.verify(crate::hash::sha256).map_err(|e| format!("{e} (Only a P1 AIO's stock 2.1.2 loader is driven here; nothing was written.)"))?;
    report(Update::Status(format!("Loader verified: the {} one (4 fingerprints + dispatch table).", link.layout().family)));
    Ok(link)
}

/// How a RAM start ended, from what USB shows afterwards.
enum Seen {
    Fpvos,
    Loader,
    Stock,
    Nothing,
}

/// How long fpvOS gets to appear on USB after the kernel is started.
const START_WAIT: Duration = Duration::from_secs(180);

fn watch(report: &Report) -> Seen {
    let start = Instant::now();
    let mut gone = false;
    let mut last_said = 0;
    while start.elapsed() < START_WAIT {
        // the loader stays listed for a moment after "bootm go"
        let settled = gone || start.elapsed() > Duration::from_secs(10);
        match crate::engine::detect() {
            Detected::Fpvos => return Seen::Fpvos,
            Detected::Bootloader if settled => return Seen::Loader,
            Detected::Stock(_) | Detected::StockOneOf(_) if settled => return Seen::Stock,
            Detected::None => gone = true,
            _ => {}
        }
        let secs = start.elapsed().as_secs();
        if secs >= last_said + 15 {
            last_said = secs;
            report(Update::Status(format!("{secs} s: nothing on USB yet (fpvOS takes a while to start)")));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Seen::Nothing
}

/// Read the dead kernel's log from the loader into the app's log.
fn read_crash_log(link: &Loader, kernel: &Unpacked, report: &Report) -> Result<usize, String> {
    let at = kernel.log_addr().ok_or(
        "this app does not know where this fpvOS kernel keeps its log (a kernel newer than the app): \
         a newer Flasher Companion reads it",
    )?;
    report(Update::Status("Reading the kernel's log from RAM (128 KiB, about a minute)…".into()));
    let mut u = Real { link, report };
    let lines = crash_log(&mut u, at, |done, total| report(Update::Progress { name: "kernel log".into(), done, total }))?;
    if !lines.iter().any(|l| l.contains("Linux version") || l.contains("Booting Linux")) {
        report(Update::Status("No Linux boot messages in it: the kernel printed nothing, or RAM did not survive the reset.".into()));
    }
    for l in &lines {
        report(Update::Status(format!("kernel: {l}")));
    }
    Ok(lines.len())
}

const TO_STOCK: &str = "Unplug the AIO and its power for five seconds: it starts stock.";

fn ram_boot(password: &str, report: &Report) -> Result<String, String> {
    let made = crate::aio::session_bundle(report)?;
    let bundle = &made.tar[..];
    let (kernel, dtb) = images(bundle)?;
    let unpacked = Unpacked::of(kernel)?;
    let total = bundle.len();
    let fpvos_bank = crate::aio::enter_loader(password, bundle, &mut |n| crate::aio::report_note(n, total, report))?;
    report(Update::Step(Step::Reboot));
    let link = open_loader(true, report)?;
    report(Update::Step(Step::Load));
    let log = |s: String| report(Update::Status(s));
    start_from_ram(&mut Real { link: &link, report }, kernel, dtb, fpvos_bank, &log)
        .map_err(|e| if e.contains("Unplug") { e } else { format!("{e} Nothing was written to the flash. {TO_STOCK}") })?;
    drop(link);
    report(Update::Step(Step::Boot));
    report(Update::Status("The kernel is started. Watching USB for fpvOS (up to 3 minutes)…".into()));
    match watch(report) {
        Seen::Fpvos => {
            report(Update::Status("fpvOS is on USB (1d6b:0104).".into()));
            // its updater, on its serial port: the same one Return to stock uses
            let mut last = String::new();
            for _ in 0..15 {
                match crate::install::probe() {
                    Ok(unit) => {
                        report(Update::Status(format!("fpvOS's updater answers: {unit:?}")));
                        return Ok("fpvOS started from RAM with its files read from the spare bank. Stock is still selected: a power cycle starts stock.".into());
                    }
                    Err(e) => last = e,
                }
                std::thread::sleep(Duration::from_secs(2));
            }
            report(Update::Status(format!("fpvOS's updater did not answer on its serial port: {last}")));
            Ok("fpvOS started from RAM and is on USB, but its updater did not answer on its serial port (see the log). Stock is still selected: a power cycle starts stock.".into())
        }
        Seen::Loader => {
            report(Update::Status("The USB loader came back: fpvOS crashed or hung, and the trap caught it.".into()));
            let n = open_loader(false, report).and_then(|link| read_crash_log(&link, &unpacked, report));
            Err(match n {
                Ok(n) => format!("fpvOS did not start: its kernel log ({n} lines) is in this log. Save the log and send it. {TO_STOCK}"),
                Err(e) => format!("fpvOS did not start, and its kernel log could not be read ({e}). Save the log and send it. {TO_STOCK}"),
            })
        }
        Seen::Stock => Err("The AIO came back on stock: fpvOS's kernel reset without tripping the trap. Nothing was changed. Save the log and send it.".into()),
        Seen::Nothing => Err(format!("Nothing appeared on USB within 3 minutes of starting fpvOS. Nothing was written to the flash. Save the log and send it. {TO_STOCK}")),
    }
}

fn loader_stock(report: &Report) -> Result<String, String> {
    let link = open_loader(false, report)?;
    report(Update::Step(Step::Switch));
    let log = |s: String| report(Update::Status(s));
    back_to_stock(&mut Real { link: &link, report }, false, &log).map(String::from)
}

// ---- From fpvOS to the USB loader ---------------------------------------------
//
// fpvOS's updater does the return to stock itself, but an older one refuses a
// unit it does not know (the updater of 2026.11.beta1+gc22771b7, on a unit
// whose stock runs from bank 1). Such an fpvOS has no command that starts the
// USB loader, and no /dev/mem for the boot-request word. What it has is the
// boot guard (fpvOS boot/p1-bootguard.S): a kernel that crashes three times in
// a row starts the USB loader instead of fpvOS. So the app logs in to fpvOS
// over its USB network (its defaults: 192.168.2.1, root/root), checks it is
// fpvOS on a P1 AIO, and has the kernel crash (sysrq "c"; it restarts 5 s
// later) until the loader appears. A crash writes nothing: fpvOS runs from
// RAM, with nothing mounted from the flash for writing. A clean restart in
// between starts the count over, which only costs another round. Then the
// loader's own back to stock, which erases only fpvOS's record.

/// fpvOS on a P1 AIO, on its USB network: address and root's password.
const FPVOS_SSH: &str = "192.168.2.1:22";
const FPVOS_PASSWORD: &str = "root";
const SAYS_CRASHING: &str = "fpvOS P1 AIO: its kernel crashes now, on purpose";

/// What runs on fpvOS: only on a P1 AIO running fpvOS, the crash.
pub const CRASH_COMMAND: &str = "PATH=/sbin:/usr/sbin:/bin:/usr/bin; \
    tr '\\000' '\\n' < /proc/device-tree/compatible | grep -qx 'betafpv,p1-aio' && [ -s /etc/fpvos-version ] || \
    { echo 'not fpvOS on a P1 AIO: nothing done'; exit 3; }; \
    echo 'fpvOS P1 AIO: its kernel crashes now, on purpose'; sync; sleep 1; echo c > /proc/sysrq-trigger";

/// How long to give a crashed unit to restart, as fpvOS or as the loader.
const RESTART_WAIT: Duration = Duration::from_secs(150);
/// Crashes tried before giving up: three should do; one more for a count
/// started over by a clean restart.
const CRASHES: u32 = 4;

/// What fpvos_to_loader needs of the world (tests stand in for it).
pub trait Reach {
    /// Is the USB loader (1d6b:0100) on USB?
    fn loader(&mut self) -> bool;
    /// Run CRASH_COMMAND on fpvOS over SSH, once its SSH answers. Ok: the
    /// lines it printed, whether the session ended cleanly or was cut by the
    /// crash. Err: it could not be reached.
    fn crash(&mut self) -> Result<Vec<String>, String>;
    fn pause(&mut self, d: Duration);
}

/// Crash fpvOS until the USB loader appears. Ok when it is there.
pub fn fpvos_to_loader(r: &mut dyn Reach, log: Log) -> Result<(), String> {
    for round in 1..=CRASHES {
        if r.loader() {
            log("the USB loader is on USB".into());
            return Ok(());
        }
        log(format!("crash {round}: logging in to fpvOS at {FPVOS_SSH}"));
        let lines = r.crash().map_err(|e| {
            format!("fpvOS could not be reached over its USB network ({e}). Nothing was changed: the unit still runs fpvOS.")
        })?;
        for l in &lines {
            log(format!("fpvOS: {l}"));
        }
        if !lines.iter().any(|l| l.trim() == SAYS_CRASHING) {
            return Err("The unit at 192.168.2.1 did not say it is fpvOS on a P1 AIO: nothing was done to it. Send the log.".into());
        }
        log(format!("crash {round}: the kernel crashed; waiting for the unit to restart"));
        // the crash, the 5 s before the restart, then the SPL's choice
        r.pause(Duration::from_secs(10));
        let mut waited = Duration::from_secs(10);
        while waited < RESTART_WAIT {
            if r.loader() {
                log(format!("the USB loader is on USB, after {round} crash(es)"));
                return Ok(());
            }
            r.pause(Duration::from_secs(3));
            waited += Duration::from_secs(3);
            // fpvOS again once its SSH answers: the next round's login
            // waits for that itself
            if waited >= Duration::from_secs(25) {
                break;
            }
        }
    }
    if r.loader() {
        return Ok(());
    }
    Err(format!("The USB loader did not appear after {CRASHES} crashes. Nothing was written: the unit still starts fpvOS. Send the log."))
}

struct RealReach<'a> {
    report: &'a Report<'a>,
}

impl Reach for RealReach<'_> {
    fn loader(&mut self) -> bool {
        crate::loader::present().2
    }
    fn crash(&mut self) -> Result<Vec<String>, String> {
        use std::net::{SocketAddr, TcpStream};
        let addr: SocketAddr = FPVOS_SSH.parse().unwrap();
        // fpvOS starts its SSH some seconds after it is on USB
        let deadline = Instant::now() + RESTART_WAIT;
        let stream = loop {
            match TcpStream::connect_timeout(&addr, Duration::from_secs(3)) {
                Ok(s) => break s,
                Err(e) if Instant::now() >= deadline => return Err(format!("{FPVOS_SSH}: {e}")),
                Err(_) => {
                    if self.loader() {
                        return Ok(vec![SAYS_CRASHING.into()]);
                    }
                    std::thread::sleep(Duration::from_secs(2));
                }
            }
        };
        let mut lines = Vec::new();
        let result = crate::ssh::run(stream, "root", FPVOS_PASSWORD, CRASH_COMMAND, None, &mut |e| {
            match e {
                crate::ssh::Event::HostKey(k) => (self.report)(Update::Status(format!("fpvOS's SSH: host key SHA256 {k}"))),
                crate::ssh::Event::Line(l) => lines.push(l.to_string()),
                _ => {}
            }
        });
        match result {
            // the crash ends the session as it is: no clean end expected
            _ if lines.iter().any(|l| l.trim() == SAYS_CRASHING) => Ok(lines),
            Ok(_) => Ok(lines),
            Err(e) if lines.is_empty() => Err(e),
            Err(_) => Ok(lines),
        }
    }
    fn pause(&mut self, d: Duration) {
        std::thread::sleep(d);
    }
}

/// Into the USB loader from fpvOS: by the updater's own request where the
/// image has it (one clean restart), else by the crashes.
fn fpvos_loader_stock(report: &Report) -> Result<String, String> {
    report(Update::Step(Step::Connect));
    let log = |s: String| report(Update::Status(s));
    let mut reach = RealReach { report };
    match crate::install::ask_for_loader(&log) {
        Ok(()) => {
            log("asked fpvOS to restart into the USB loader; waiting for it".into());
            let deadline = Instant::now() + Duration::from_secs(90);
            while Instant::now() < deadline && !reach.loader() {
                std::thread::sleep(Duration::from_secs(2));
            }
            if !reach.loader() {
                log("the USB loader did not appear within 90 s; trying the crashes".into());
            }
        }
        Err(e) => log(format!("fpvOS has no USB loader restart ({e}); reaching it by crashes instead")),
    }
    fpvos_to_loader(&mut reach, &log)?;
    report(Update::Step(Step::Reboot));
    let link = open_loader(false, report)?;
    report(Update::Step(Step::Switch));
    back_to_stock(&mut Real { link: &link, report }, false, &log).map(String::from)
}

fn loader_log(report: &Report) -> Result<String, String> {
    // the kernel that was started: this session's bundle, else the release
    // the catalog offers (the one a RAM start from this app would have used)
    let made = crate::aio::session_bundle(report)?;
    let unpacked = Unpacked::of(images(&made.tar)?.0)?;
    let link = open_loader(false, report)?;
    report(Update::Step(Step::Load));
    let n = read_crash_log(&link, &unpacked, report)?;
    Ok(format!("The kernel's log ({n} lines) is in this log: save it and send it. {TO_STOCK}"))
}

/// The window's run of one loader step, reported as `Update`s.
pub fn run_gui(password: &str, mode: Mode, report: &Report) -> bool {
    let result = match mode {
        Mode::RamBoot => ram_boot(password, report),
        Mode::LoaderStock => loader_stock(report),
        Mode::LoaderLog => loader_log(report),
        Mode::FpvosLoaderStock => fpvos_loader_stock(report),
        _ => Err("internal: not a loader step".into()),
    };
    match result {
        Ok(said) => {
            report(Update::Status(said));
            report(Update::Installed(mode));
            true
        }
        Err(e) => {
            report(Update::Failed(e));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A stand-in for the loader's U-Boot: its environment and `$` expansion,
    /// RAM, and the commands the sequences use. Every command is checked to
    /// fit the 15-character frame; an unknown one fails the test.
    struct Sim {
        env: HashMap<String, String>,
        ram: HashMap<u64, u8>,
        flash_tail: Vec<u8>,
        /// The gpt partition's 64 KiB.
        flash_head: Vec<u8>,
        last_rc: u32,
        boot_word: u32,
        log: Vec<String>,
        fail: Option<&'static str>,
        probed: bool,
        /// The kernel's unpacked length and CRC-32, as `bootm loados` leaves it.
        image: Option<(usize, u32)>,
    }

    impl Sim {
        fn new() -> Sim {
            Sim { env: HashMap::new(), ram: HashMap::new(), flash_tail: vec![0xff; TAIL_LEN], flash_head: vec![0xff; TAIL_LEN], last_rc: 0, boot_word: 0, log: Vec::new(), fail: None, probed: false, image: None }
        }
        fn expand(&self, s: &str) -> String {
            let (mut out, b, mut i) = (String::new(), s.as_bytes(), 0);
            while i < b.len() {
                if b[i] == b'$' && i + 1 < b.len() && b[i + 1] == b'{' {
                    let end = s[i..].find('}').unwrap() + i;
                    out += self.env.get(&s[i + 2..end]).map(String::as_str).unwrap_or("");
                    i = end + 1;
                } else if b[i] == b'$' && i + 1 < b.len() && b[i + 1] == b'?' {
                    out += &format!("{:x}", self.last_rc);
                    i += 2;
                } else if b[i] == b'$' {
                    let mut j = i + 1;
                    while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                        j += 1;
                    }
                    out += self.env.get(&s[i + 1..j]).map(String::as_str).unwrap_or("");
                    i = j;
                } else {
                    out.push(b[i] as char);
                    i += 1;
                }
            }
            out
        }
        fn bytes(&self, addr: u64, n: usize) -> Vec<u8> {
            (0..n as u64).map(|i| *self.ram.get(&(addr + i)).unwrap_or(&0)).collect()
        }
        fn store(&mut self, addr: u64, data: &[u8]) {
            for (i, b) in data.iter().enumerate() {
                self.ram.insert(addr + i as u64, *b);
            }
        }
        fn hex(s: &str) -> u64 {
            u64::from_str_radix(s, 16).unwrap_or_else(|_| panic!("not hex: {s:?}"))
        }
        fn exec(&mut self, line: &str) {
            let line = self.expand(line);
            self.log.push(line.clone());
            let w: Vec<&str> = line.split_whitespace().collect();
            let rc = match w.as_slice() {
                ["set", var] => {
                    self.env.remove(*var);
                    0
                }
                ["set" | "setenv", var, rest @ ..] => {
                    self.env.insert(var.to_string(), rest.join(" "));
                    0
                }
                ["run", var] => {
                    let body = self.env.get(*var).cloned().unwrap_or_else(|| panic!("run of unset {var}"));
                    self.exec(&body);
                    return;
                }
                ["crc32", a, n, to] => {
                    // the unpacked kernel is not modelled: its checksum is the
                    // kernel's own (Unpacked), unless the unpack is to fail
                    let crc = if Self::hex(a) == IMAGE_ADDR && self.image.is_some_and(|(len, _)| len == Self::hex(n) as usize) {
                        if self.fail == Some("unpack") { 1 } else { self.image.unwrap().1 }
                    } else {
                        crate::hash::crc32(&self.bytes(Self::hex(a), Self::hex(n) as usize))
                    };
                    self.store(Self::hex(to), &crc.to_be_bytes());
                    0
                }
                ["mw", a, v] => {
                    let (a, v) = (Self::hex(a), Self::hex(v) as u32);
                    if a == 0x0a10_6138 {
                        self.boot_word = v;
                    } else {
                        self.store(a, &v.to_le_bytes());
                    }
                    0
                }
                ["mw.l", a, v, n] => {
                    let (a, v) = (Self::hex(a), Self::hex(v) as u32);
                    for i in 0..Self::hex(n) {
                        self.store(a + 4 * i, &v.to_le_bytes());
                    }
                    0
                }
                ["cp.l", from, to, "1"] => {
                    assert_eq!(Self::hex(from), 0x0a10_6138);
                    let v = self.boot_word;
                    self.store(Self::hex(to), &v.to_le_bytes());
                    0
                }
                ["bootm", "loados", a] => {
                    assert_eq!(Self::hex(a), KERNEL_ADDR);
                    0
                }
                ["bootm", sub @ ("start" | "ramdisk" | "fdt" | "prep" | "go"), a, ..] => {
                    assert_eq!(Self::hex(a), KERNEL_ADDR, "{line}");
                    assert_eq!(&self.bytes(KERNEL_ADDR, 4), b"OTRA");
                    u32::from(self.fail == Some(*sub))
                }
                ["sf", "probe"] => {
                    self.probed = true;
                    0
                }
                ["sf", "read", to, off, len] => {
                    assert!(self.probed);
                    assert_eq!(Self::hex(len) as usize, TAIL_LEN);
                    let t = match Self::hex(off) {
                        TAIL_OFF => self.flash_tail.clone(),
                        HEAD_OFF => self.flash_head.clone(),
                        other => panic!("read of {other:#x}"),
                    };
                    self.store(Self::hex(to), &t);
                    0
                }
                ["sf", "erase", off, len] => {
                    assert!(self.probed);
                    assert_eq!(Self::hex(len) as usize, TAIL_LEN);
                    let area = match Self::hex(off) {
                        TAIL_OFF => &mut self.flash_tail,
                        HEAD_OFF => &mut self.flash_head,
                        other => panic!("erase of {other:#x}: only the two record areas exist here"),
                    };
                    if self.fail != Some("erase") {
                        *area = vec![0xff; TAIL_LEN];
                    }
                    u32::from(self.fail == Some("erase"))
                }
                other => panic!("the stand-in does not know {other:?}"),
            };
            self.last_rc = rc;
        }
    }

    impl Uboot for Sim {
        fn command(&mut self, text: &str) -> Result<(), String> {
            assert!(text.len() <= 15, "over the 15-character frame: {text:?}");
            self.exec(text);
            Ok(())
        }
        fn read(&mut self, addr: u64, size: usize) -> Result<Vec<u8>, String> {
            Ok(self.bytes(addr, size))
        }
        fn poke(&mut self, word: [u8; 4]) -> Result<(), String> {
            self.store(SCRATCH, &word);
            Ok(())
        }
        fn load(&mut self, _name: &str, addr: u64, data: &[u8]) -> Result<(), String> {
            self.store(addr, data);
            Ok(())
        }
    }

    fn quiet(_: String) {}

    /// A kernel file (OTRA, uImage, an LZ4 frame of an arm64 Image) and a
    /// tree, of the right shapes.
    fn fake_images() -> (Vec<u8>, Vec<u8>) {
        let mut image = vec![7u8; 300];
        image[16..24].copy_from_slice(&0x1000u64.to_le_bytes());
        image[56..60].copy_from_slice(b"ARM\x64");
        let mut lz4 = vec![0x04, 0x22, 0x4d, 0x18, 0x60, 0x70, 0x73];
        lz4.extend((image.len() as u32 | 0x8000_0000).to_le_bytes());
        lz4.extend(&image);
        lz4.extend([0; 4]);
        let mut k = vec![0u8; 0x80];
        k[..4].copy_from_slice(b"OTRA");
        k[0x40..0x44].copy_from_slice(&[0x27, 0x05, 0x19, 0x56]);
        k[0x4c..0x50].copy_from_slice(&(lz4.len() as u32).to_be_bytes());
        k.extend(lz4);
        k.resize(k.len().div_ceil(512) * 512, 0);
        let mut d = vec![0u8; 64];
        d[..4].copy_from_slice(&[0xd0, 0x0d, 0xfe, 0xed]);
        d[4..8].copy_from_slice(&64u32.to_be_bytes());
        (k, d)
    }

    #[test]
    fn the_ram_start_builds_the_installed_units_boot() {
        let (k, d) = fake_images();
        let mut sim = Sim::new();
        let u = Unpacked::of(&k).unwrap();
        assert_eq!((u.len, u.image_size), (300, 0x1000));
        sim.image = Some((u.len, u.crc));
        start_from_ram(&mut sim, &k, &d, 1, &quiet).unwrap();
        // the kernel line, word for word, and the settings bootm needs
        assert_eq!(sim.env["bootargs"], flash_root_args(1));
        assert!(flash_root_args(1).contains("root=/dev/mtdblock17 ") && flash_root_args(0).contains("root=/dev/mtdblock16 "));
        let mut sim0 = Sim::new();
        sim0.image = Some((u.len, u.crc));
        start_from_ram(&mut sim0, &k, &d, 0, &quiet).unwrap();
        assert_eq!(sim0.env["bootargs"], flash_root_args(0));
        assert_eq!(sim.env["fdt_high"], "ffffffffffffffff");
        assert_eq!(sim.env["initrd_high"], "ffffffffffffffff");
        assert_eq!(sim.env["bootm_boot_mode"], "nosec");
        // each bootm stage in order, on the kernel, no initrd, then go
        let bootm: Vec<&String> = sim.log.iter().filter(|l| l.starts_with("bootm")).collect();
        assert_eq!(
            bootm,
            ["bootm start 24400000 - 22080000", "bootm loados 24400000", "bootm ramdisk 24400000", "bootm fdt 24400000", "bootm prep 24400000", "bootm go 24400000"]
        );
        // the trap is set just before the start, and nothing touched the flash
        assert_eq!(sim.boot_word, 0x202);
        let go = sim.log.iter().position(|l| l.starts_with("bootm go")).unwrap();
        assert!(sim.log[..go].iter().rposition(|l| l == "mw a106138 202").is_some());
        assert!(!sim.log.iter().any(|l| l.starts_with("sf ")), "a RAM start sends no flash command");
    }

    #[test]
    fn a_failed_stage_or_a_bad_unpack_starts_nothing() {
        for fail in ["start", "ramdisk", "fdt", "prep", "unpack"] {
            let (k, d) = fake_images();
            let mut sim = Sim::new();
            let u = Unpacked::of(&k).unwrap();
            sim.image = Some((u.len, u.crc));
            sim.fail = Some(fail);
            let err = start_from_ram(&mut sim, &k, &d, 1, &quiet).unwrap_err();
            assert!(err.contains("Nothing was"), "{fail}: {err}");
            assert!(!sim.log.iter().any(|l| l.starts_with("bootm go")), "{fail}: started anyway");
            assert_eq!(sim.boot_word, 0, "{fail}: the trap was set");
        }
    }

    use crate::aio_gpt::{STOCK1_HEAD, STOCK1_TAIL, STOCK_RECORD0, STOCK_TAIL};

    /// 64 KiB with `image` at its start (the gpt partition) or its end (the
    /// flash's last).
    fn head_of(image: &[u8]) -> Vec<u8> {
        let mut a = image.to_vec();
        a.resize(TAIL_LEN, 0xff);
        a
    }
    fn tail_of(image: &[u8]) -> Vec<u8> {
        let mut a = vec![0xff; TAIL_LEN - image.len()];
        a.extend(image);
        a
    }
    /// A unit that starts fpvOS: the usual one (stock on bank 0 by record 0,
    /// fpvOS's record at the flash's end), or the other way round (stock on
    /// bank 1 by record 1, fpvOS's record 0 in the gpt partition).
    fn unit(stock_bank: u8) -> Sim {
        let mut sim = Sim::new();
        (sim.flash_head, sim.flash_tail) = if stock_bank == 0 { (head_of(STOCK_RECORD0), tail_of(STOCK_TAIL)) } else { (head_of(STOCK1_HEAD), tail_of(STOCK1_TAIL)) };
        sim
    }
    fn erases(sim: &Sim) -> Vec<&String> {
        sim.log.iter().filter(|l| l.starts_with("sf erase")).collect()
    }
    fn stamp() -> Vec<u8> {
        let mut stamp = b"FPVOSHA1".to_vec();
        stamp.extend(crate::hash::sha256(b"a bundle").as_bytes());
        let crc = crate::hash::crc32(&stamp);
        stamp.extend(crc.to_le_bytes());
        stamp
    }
    const BLANK: [u8; TAIL_LEN] = [0xff; TAIL_LEN];

    #[test]
    fn back_to_stock_erases_only_fpvos_boot_record() {
        // the usual unit: fpvOS's record is the flash's end; record 0 is stock's
        let mut sim = unit(0);
        let said = back_to_stock(&mut sim, false, &quiet).unwrap();
        assert!(said.contains("erased") && sim.flash_tail == BLANK);
        assert_eq!(erases(&sim), ["sf erase 1ff0000 10000"]);
        assert!(sim.flash_head == head_of(STOCK_RECORD0), "stock's record 0 is as it was");
        // the other way round: fpvOS's record is record 0, in the gpt
        // partition; the flash's end is stock's, and is never erased
        let mut sim = unit(1);
        let said = back_to_stock(&mut sim, false, &quiet).unwrap();
        assert!(said.contains("erased") && sim.flash_head == BLANK);
        assert_eq!(erases(&sim), ["sf erase 90000 10000"]);
        assert!(sim.flash_tail == tail_of(STOCK1_TAIL), "stock's record 1 is as it was");
        for bank in [0, 1] {
            // check only: reported, nothing erased
            let mut sim = unit(bank);
            let (head, tail) = (sim.flash_head.clone(), sim.flash_tail.clone());
            assert!(back_to_stock(&mut sim, true, &quiet).unwrap().contains("Nothing was erased"));
            assert!(erases(&sim).is_empty() && sim.flash_head == head && sim.flash_tail == tail);
            // stock already selected (fpvOS's place blank): nothing to do
            let mut sim = unit(bank);
            if bank == 0 { sim.flash_tail = BLANK.to_vec() } else { sim.flash_head = BLANK.to_vec() }
            assert!(back_to_stock(&mut sim, false, &quiet).unwrap().contains("already starts stock"));
            assert!(erases(&sim).is_empty());
            // the record as fpvOS's updater leaves it, with its stamp: erased too
            let mut sim = unit(bank);
            if bank == 0 { sim.flash_tail[RECORD_OFF..RECORD_OFF + STAMP].copy_from_slice(&stamp()) } else { sim.flash_head[RECORD0..RECORD0 + STAMP].copy_from_slice(&stamp()) }
            assert!(back_to_stock(&mut sim, false, &quiet).unwrap().contains("erased"));
            assert_eq!(erases(&sim).len(), 1);
            assert!(if bank == 0 { sim.flash_tail == BLANK && sim.flash_head == head_of(STOCK_RECORD0) } else { sim.flash_head == BLANK && sim.flash_tail == tail_of(STOCK1_TAIL) });
            // the erase fails: said so, not reported as done
            let mut sim = unit(bank);
            sim.fail = Some("erase");
            assert!(back_to_stock(&mut sim, false, &quiet).is_err());
        }
    }

    /// Nothing is erased unless one record is stock's, whole, and the other
    /// exactly the one fpvOS makes from it. Above all: never a unit's only
    /// whole record, and never stock's.
    #[test]
    fn back_to_stock_refuses_whatever_it_does_not_know() {
        let refused = |sim: &mut Sim, what: &str| {
            let (head, tail) = (sim.flash_head.clone(), sim.flash_tail.clone());
            let e = back_to_stock(sim, false, &quiet).expect_err(what);
            assert!(e.contains("not erasing anything"), "{what}: {e}");
            assert!(erases(sim).is_empty() && sim.flash_head == head && sim.flash_tail == tail, "{what}");
        };
        let tail_at = TAIL_LEN - AREA;
        // (in the gpt partition?, offset, value)
        let usual: &[(bool, usize, u8, &str)] = &[
            (false, RECORD_OFF + 3, b'x', "a stamp that is not one"),
            (false, RECORD_OFF + STAMP, 0, "something after the stamp"),
            (false, RECORD_OFF - 1, 0, "something before the last 0x5000 bytes"),
            (false, 0, 0, "something at the start of the last 64 KiB"),
            (false, tail_at + 0xe00 + 40, 0x55, "fpvOS's entries changed"),
            (false, tail_at + 0xe00 + 20 * 128, 0x55, "an unused entry of fpvOS's record"),
            (false, TAIL_LEN - 0x200 + 20, 3, "fpvOS's header changed"),
            (true, 0x200 + 56, 0x55, "stock's record 0 not whole: erasing fpvOS's would leave none"),
            (true, 0x400 + 16, 0x55, "stock's entries not whole"),
        ];
        for &(in_head, at, value, what) in usual {
            let mut sim = unit(0);
            if in_head { sim.flash_head[at] = value } else { sim.flash_tail[at] = value }
            refused(&mut sim, what);
        }
        let other: &[(bool, usize, u8, &str)] = &[
            (false, tail_at + 0xe00 + 16, 0x55, "stock's record 1 not whole: erasing fpvOS's would leave none"),
            (false, TAIL_LEN - 0x200 + 56, 0x55, "stock's header not whole"),
            (false, tail_at + 0x100, 0, "something before stock's record 1"),
            (true, 0x400 + 40, 0x55, "fpvOS's entries changed"),
            (true, 0x200 + 20, 3, "fpvOS's header changed"),
            (true, 0x400 + 20 * 128, 0x55, "an unused entry of fpvOS's record"),
            (true, RECORD0 + 3, b'x', "a stamp that is not one"),
            (true, RECORD0 + STAMP, 0, "something after the stamp"),
            (true, 0x8000, 0, "something later in the gpt partition"),
        ];
        for &(in_head, at, value, what) in other {
            let mut sim = unit(1);
            if in_head { sim.flash_head[at] = value } else { sim.flash_tail[at] = value }
            refused(&mut sim, what);
        }
        // Beside stock's own record, in the 64 KiB that are not erased,
        // other things may be: fpvOS's record is erased all the same.
        let mut sim = unit(0);
        sim.flash_head[RECORD0 + 5] = 0;
        sim.flash_head[0x8000] = 0x33;
        let head = sim.flash_head.clone();
        assert!(back_to_stock(&mut sim, false, &quiet).unwrap().contains("erased"));
        assert!(erases(&sim) == ["sf erase 1ff0000 10000"] && sim.flash_head == head && sim.flash_tail == BLANK);
        let mut sim = unit(1);
        sim.flash_tail[0x2000] = 0x33;
        let tail = sim.flash_tail.clone();
        assert!(back_to_stock(&mut sim, false, &quiet).unwrap().contains("erased"));
        assert!(erases(&sim) == ["sf erase 90000 10000"] && sim.flash_tail == tail && sim.flash_head == BLANK);
        // a record that is another unit's (its GUIDs), whole by its own CRCs
        let mut head = STOCK1_HEAD.to_vec();
        head[0x200 + 56] ^= 0x55;
        let crc = {
            let mut h = head[0x200..0x200 + 92].to_vec();
            h[16..20].fill(0);
            crate::hash::crc32(&h)
        };
        head[0x200 + 16..0x200 + 20].copy_from_slice(&crc.to_le_bytes());
        let mut sim = unit(1);
        sim.flash_head = head_of(&head);
        refused(&mut sim, "a whole record 0 that is not this unit's");
        // two stock records, no fpvOS; nothing at all; only noise
        let mut sim = unit(0);
        sim.flash_tail = tail_of(STOCK1_TAIL);
        refused(&mut sim, "both records stock's");
        refused(&mut Sim::new(), "no record at all");
        let mut sim = Sim::new();
        sim.flash_tail = vec![0x11; TAIL_LEN];
        refused(&mut sim, "noise at the end, nothing else");
        let mut sim = unit(1);
        sim.flash_head = vec![0x11; TAIL_LEN];
        refused(&mut sim, "noise in the gpt partition");
        // what an older version took for a record (its signature alone)
        let mut sim = unit(0);
        sim.flash_tail = vec![0xff; TAIL_LEN];
        sim.flash_tail[RECORD_OFF + 0xe00..].fill(0x5a);
        sim.flash_tail[TAIL_LEN - 0x200..TAIL_LEN - 0x200 + 8].copy_from_slice(b"EFI PART");
        refused(&mut sim, "something with a GPT signature");
    }

    /// The world as fpvos_to_loader sees it: the loader appears after
    /// `needed` crashes; `said` is what fpvOS prints.
    struct World {
        crashes: u32,
        needed: u32,
        said: Vec<String>,
        unreachable: bool,
    }
    impl Reach for World {
        fn loader(&mut self) -> bool {
            self.crashes >= self.needed
        }
        fn crash(&mut self) -> Result<Vec<String>, String> {
            if self.unreachable {
                return Err("no route".into());
            }
            if self.said.iter().any(|l| l == SAYS_CRASHING) {
                self.crashes += 1;
            }
            Ok(self.said.clone())
        }
        fn pause(&mut self, _: Duration) {}
    }

    #[test]
    fn fpvos_crashes_until_the_loader_appears() {
        let world = |needed, said: &[&str]| World { crashes: 0, needed, said: said.iter().map(|s| s.to_string()).collect(), unreachable: false };
        // three crashes, as the boot guard counts them
        let mut w = world(3, &[SAYS_CRASHING]);
        fpvos_to_loader(&mut w, &quiet).unwrap();
        assert_eq!(w.crashes, 3);
        // already in the loader: nothing done
        let mut w = world(0, &[SAYS_CRASHING]);
        fpvos_to_loader(&mut w, &quiet).unwrap();
        assert_eq!(w.crashes, 0);
        // a count started over: one more round, no more
        let mut w = world(4, &[SAYS_CRASHING]);
        fpvos_to_loader(&mut w, &quiet).unwrap();
        let mut w = world(5, &[SAYS_CRASHING]);
        assert!(fpvos_to_loader(&mut w, &quiet).unwrap_err().contains("did not appear"));
        assert_eq!(w.crashes, CRASHES);
        // not fpvOS on a P1 AIO: nothing done to it
        let mut w = world(3, &["not fpvOS on a P1 AIO: nothing done"]);
        assert!(fpvos_to_loader(&mut w, &quiet).unwrap_err().contains("did not say"));
        assert_eq!(w.crashes, 0);
        // not reachable: said so, nothing changed
        let mut w = world(3, &[]);
        w.unreachable = true;
        assert!(fpvos_to_loader(&mut w, &quiet).unwrap_err().contains("Nothing was changed"));
    }

    #[test]
    fn the_crash_command_stays_on_one_line_for_fpvos_shell() {
        assert!(!CRASH_COMMAND.contains('\n'));
        assert!(CRASH_COMMAND.contains(SAYS_CRASHING) && CRASH_COMMAND.ends_with("echo c > /proc/sysrq-trigger"));
        // the check comes before anything is done
        assert!(CRASH_COMMAND.find("betafpv,p1-aio").unwrap() < CRASH_COMMAND.find("sysrq").unwrap());
    }

    #[test]
    fn the_crash_log_is_the_printable_text() {
        let mut sim = Sim::new();
        let at = 0x2097_68f8;
        sim.store(at + 10, b"Linux version 6.18\0\x01\x02Kernel panic - not syncing\0ab\0");
        let lines = crash_log(&mut sim, at, |_, _| {}).unwrap();
        assert_eq!(lines, ["Linux version 6.18", "Kernel panic - not syncing"]);
    }

    #[test]
    fn the_log_is_found_only_for_a_kernel_this_app_knows() {
        let known = Unpacked { len: 7_780_452, crc: 0, image_size: 0x7c_0000 };
        assert_eq!(known.log_addr(), Some(0x2097_68f8));
        assert_eq!(Unpacked { len: 7_780_456, ..known }.log_addr(), None);
    }

    /// A build's .fwu (FPVOS_AIO_FWU): its kernel unpacks, the log of a
    /// kernel of this layout is known, and both fit the RAM windows.
    #[test]
    #[ignore]
    fn a_builds_kernel_unpacks_and_its_log_is_known() {
        let made = crate::aio_bundle::from_fwu(std::fs::read(std::env::var("FPVOS_AIO_FWU").unwrap()).unwrap()).unwrap();
        let (kernel, dtb) = images(&made.tar).unwrap();
        let u = Unpacked::of(kernel).unwrap();
        println!("{} bytes, crc {:08x}, {:#x} in memory", u.len, u.crc, u.image_size);
        assert!(u.log_addr().is_some(), "a new kernel layout: add it to KNOWN_LOGS from its System.map");
        assert_eq!(kernel.len() % 512, 0);
        assert!(kernel.len() <= 0x70_0000 && dtb.len() <= 0x6_0000, "the kit's RAM windows");
        assert_eq!(u32::from_be_bytes([dtb[4], dtb[5], dtb[6], dtb[7]]) as usize, dtb.len());
    }
}
