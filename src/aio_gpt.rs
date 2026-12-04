//! The P1 AIO's boot record for bank 1, made for the unit plugged in.
//!
//! The AIO's SPL boots the bank a GPT record marks active, from the record
//! with the higher generation: stock 2.1.2 keeps record 0 (bank 0,
//! generation 1) and leaves record 1, at the flash's end, erased. fpvOS is
//! selected by writing record 1: record 0's entries with the active bit moved
//! to the bank-1 partitions, and generation 2 (fpvOS's
//! board/p1-aio/mkgptbank.py, which made `gpt-tail.bin`).
//!
//! Every unit's record 0 is stock's but for its GUIDs (the disk's and each
//! partition's own, random per unit) and the two CRCs over them: a second
//! tester's unit (2026-12-03) differed from the first's in those bytes only.
//! Record 1 carries the unit's own GUIDs, so it is made here from the record
//! 0 read off the unit: `gpt-tail.bin` (the reference unit's) with the unit's
//! GUIDs and the CRCs over them. That is byte for byte what mkgptbank.py makes
//! from that record, and what fpvOS's updater (nor.c) makes on the unit.
//! Anything else in record 0 must be stock's exactly, and both its CRCs must
//! hold: otherwise nothing is made, and nothing is written.

use crate::hash::crc32;

/// Record 0 as stock installs it: a protective MBR, the header, 128 entries.
pub const RECORD0_SIZE: usize = 34 * 512;
/// Stock P1_SKY_AIO 2.1.2's record 0, read from the reference unit.
pub const STOCK_RECORD0: &[u8] = include_bytes!("../assets/p1-aio-installer/stock-2.1.2-gpt-primary.bin");
/// The flash's last 0x5000 bytes selecting bank 1, made from STOCK_RECORD0.
pub const STOCK_TAIL: &[u8] = include_bytes!("../assets/p1-aio-installer/gpt-tail.bin");

const ENTRIES: usize = 128;
const ENTRY: usize = 128;
/// The entries in use (vendor ... userapp1); the other 115 are all zero.
const USED: usize = 13;
/// In record 0: the header (sector 1) and the entries (sectors 2-33).
const R0_HDR: usize = 512;
const R0_ENTRIES: usize = 1024;
/// In the tail: 0xff up to the entries, then the header.
const RECORD_AT: usize = 0xe00;
const TAIL_HDR: usize = RECORD_AT + ENTRIES * ENTRY;
const TAIL_SIZE: usize = 0x5000;

/// What reads record 0 on stock (the gpt partition, mtd4) as text: `od`'s
/// hex, which folds runs of identical lines into "*" (`from_od` unfolds them).
pub const READ_COMMAND: &str =
    "PATH=/sbin:/usr/sbin:/bin:/usr/bin; dd if=/dev/mtd4 bs=512 count=34 2>/dev/null | od -A x -t x1";

/// What a refused unit is, for a bug report (read only): stock's version, the
/// kernel's command line and partition table, where in each partition a GPT
/// header is and how it starts, the whole gpt partition and the flash's last
/// 0x5000 bytes (where record 1 goes) in od's hex. One line, for stock's shell.
pub const DIAG_COMMAND: &str = "PATH=/sbin:/usr/sbin:/bin:/usr/bin; \
    echo '== version'; cat /usr/usrdata/sdk_version.json 2>&1; uname -a; \
    echo '== cmdline'; cat /proc/cmdline; \
    echo '== mtd'; cat /proc/mtd; \
    echo '== partitions: name, first 16 bytes, lines holding a GPT header'; \
    for d in /sys/class/mtd/mtd*[0-9]; do n=${d##*mtd}; [ $n != 0 ] || continue; \
    echo \"mtd$n $(cat $d/name) $(cat $d/offset 2>/dev/null) $(dd if=/dev/mtd$n bs=16 count=1 2>/dev/null | od -A n -t x1) efi=$(grep -c 'EFI PART' /dev/mtd$n 2>/dev/null)\"; done; \
    echo '== gpt partition (mtd4)'; dd if=/dev/mtd4 2>/dev/null | od -A x -t x1; \
    echo '== flash end (mtd0, last 0x5000 bytes)'; dd if=/dev/mtd0 bs=4096 skip=8187 count=5 2>/dev/null | od -A x -t x1; \
    echo '== end'";

/// Record 0 with what differs between units zeroed: the header's CRC, disk
/// GUID and entries' CRC, and the unique GUID of each entry in use
/// (mkgptbank.py's masked()).
fn masked(record: &[u8]) -> Vec<u8> {
    let mut m = record.to_vec();
    for (at, n) in [(R0_HDR + 16, 4), (R0_HDR + 56, 16), (R0_HDR + 88, 4)] {
        m[at..at + n].fill(0);
    }
    for i in 0..USED {
        let at = R0_ENTRIES + i * ENTRY + 16;
        m[at..at + 16].fill(0);
    }
    m
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

/// A GPT header's CRC-32: over its 92 bytes with the CRC field as zero.
fn header_crc(h: &[u8]) -> u32 {
    let mut c = h[..92].to_vec();
    c[16..20].fill(0);
    crc32(&c)
}

/// The flash's last 0x5000 bytes that select bank 1 on the unit whose record
/// 0 is `record`: Err (and nothing to write) unless that record is stock
/// 2.1.2's, GUIDs aside, and whole.
pub fn tail_for(record: &[u8]) -> Result<Vec<u8>, String> {
    if record.len() != RECORD0_SIZE {
        return Err(format!("{} bytes read, not {RECORD0_SIZE}", record.len()));
    }
    let (got, stock) = (masked(record), masked(STOCK_RECORD0));
    if let Some(at) = got.iter().zip(&stock).position(|(a, b)| a != b) {
        return Err(format!("it is not stock 2.1.2's layout: it differs at byte 0x{at:x} (GUIDs aside)"));
    }
    if header_crc(&record[R0_HDR..]) != le32(record, R0_HDR + 16) {
        return Err("its header's CRC does not hold".into());
    }
    if crc32(&record[R0_ENTRIES..R0_ENTRIES + ENTRIES * ENTRY]) != le32(record, R0_HDR + 88) {
        return Err("its entries' CRC does not hold".into());
    }
    let mut tail = STOCK_TAIL.to_vec();
    assert_eq!(tail.len(), TAIL_SIZE);
    tail[TAIL_HDR + 56..TAIL_HDR + 72].copy_from_slice(&record[R0_HDR + 56..R0_HDR + 72]);
    for i in 0..USED {
        let (t, r) = (RECORD_AT + i * ENTRY + 16, R0_ENTRIES + i * ENTRY + 16);
        tail[t..t + 16].copy_from_slice(&record[r..r + 16]);
    }
    let entries = crc32(&tail[RECORD_AT..TAIL_HDR]);
    tail[TAIL_HDR + 88..TAIL_HDR + 92].copy_from_slice(&entries.to_le_bytes());
    let header = header_crc(&tail[TAIL_HDR..]);
    tail[TAIL_HDR + 16..TAIL_HDR + 20].copy_from_slice(&header.to_le_bytes());
    Ok(tail)
}

/// The bytes `od -A x -t x1` printed (busybox's or GNU's): lines of an offset
/// and up to 16 bytes, "*" for lines repeating the one before, and the end
/// offset alone last. Anything else is refused, as is a gap or a short read.
pub fn from_od(text: &str) -> Result<Vec<u8>, String> {
    let hex = |s: &str| usize::from_str_radix(s, 16).ok();
    let mut out: Vec<u8> = Vec::new();
    let mut last: Vec<u8> = Vec::new();
    let mut folded = false;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line == "*" {
            folded = true;
            continue;
        }
        let mut fields = line.split_whitespace();
        let offset = fields.next().and_then(hex).ok_or_else(|| format!("unexpected output: \"{line}\""))?;
        let bytes: Vec<u8> = fields
            .map(|f| if f.len() == 2 { hex(f).map(|b| b as u8) } else { None })
            .collect::<Option<_>>()
            .ok_or_else(|| format!("unexpected output: \"{line}\""))?;
        if folded {
            if last.is_empty() || offset < out.len() || (offset - out.len()) % last.len() != 0 {
                return Err(format!("the output skips to offset 0x{offset:x}"));
            }
            while out.len() < offset {
                out.extend_from_slice(&last);
            }
            folded = false;
        }
        if offset != out.len() {
            return Err(format!("the output skips to offset 0x{offset:x}"));
        }
        if bytes.is_empty() {
            return Ok(out);
        }
        out.extend_from_slice(&bytes);
        last = bytes;
    }
    Err(format!("the output ends early, after {} bytes", out.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNIT2: &[u8] = include_bytes!("../assets/p1-aio-installer/tests/stock-2.1.2-gpt-primary-unit2.bin");
    /// mkgptbank.py's tail from UNIT2.
    const UNIT2_TAIL: &[u8] = include_bytes!("../assets/p1-aio-installer/tests/gpt-tail-unit2.bin");
    /// UNIT2 as its unit's installer printed it (`od -A x -t x1` on stock).
    const UNIT2_OD: &str = include_str!("../assets/p1-aio-installer/tests/unit2-od.txt");

    #[test]
    fn the_reference_units_record_makes_the_builds_tail() {
        assert_eq!(tail_for(STOCK_RECORD0).unwrap(), STOCK_TAIL);
    }

    #[test]
    fn another_units_record_makes_its_own_tail_as_mkgptbank_does() {
        assert_ne!(UNIT2, STOCK_RECORD0);
        let tail = tail_for(UNIT2).unwrap();
        assert!(tail == UNIT2_TAIL);
        // only GUIDs and CRCs differ from the reference unit's
        let differ = tail.iter().zip(STOCK_TAIL).filter(|(a, b)| a != b).count();
        assert!(differ > 0 && differ <= (USED + 1) * 16 + 8, "{differ}");
    }

    #[test]
    fn a_record_not_stocks_or_not_whole_is_refused() {
        // a GUID changed without its CRCs, a CRC changed alone (the header's
        // CRC covers the entries' CRC field: that is caught there)
        for (at, why) in [(R0_HDR + 56, "header"), (R0_ENTRIES + 16, "entries"), (R0_HDR + 16, "header"), (R0_HDR + 88, "header")] {
            let mut r = STOCK_RECORD0.to_vec();
            r[at] ^= 0x55;
            let e = tail_for(&r).unwrap_err();
            assert!(e.contains(why) && e.contains("CRC"), "{at:x}: {e}");
        }
        // the layout changed (kernel1 one sector longer), its CRCs made to hold
        let mut r = STOCK_RECORD0.to_vec();
        r[R0_ENTRIES + 8 * ENTRY + 40] ^= 1;
        let entries = crc32(&r[R0_ENTRIES..R0_ENTRIES + ENTRIES * ENTRY]);
        r[R0_HDR + 88..R0_HDR + 92].copy_from_slice(&entries.to_le_bytes());
        let header = header_crc(&r[R0_HDR..]);
        r[R0_HDR + 16..R0_HDR + 20].copy_from_slice(&header.to_le_bytes());
        assert!(tail_for(&r).unwrap_err().contains("layout"));
        // a GUID in an unused entry, its CRCs made to hold
        let mut r = STOCK_RECORD0.to_vec();
        r[R0_ENTRIES + 100 * ENTRY + 16] = 0x55;
        let entries = crc32(&r[R0_ENTRIES..R0_ENTRIES + ENTRIES * ENTRY]);
        r[R0_HDR + 88..R0_HDR + 92].copy_from_slice(&entries.to_le_bytes());
        let header = header_crc(&r[R0_HDR..]);
        r[R0_HDR + 16..R0_HDR + 20].copy_from_slice(&header.to_le_bytes());
        assert!(tail_for(&r).unwrap_err().contains("layout"));
        // erased, or short
        assert!(tail_for(&[0xff; RECORD0_SIZE]).unwrap_err().contains("layout"));
        assert!(tail_for(&STOCK_RECORD0[..512]).is_err());
    }

    #[test]
    fn od_output_is_read_back_exactly() {
        assert!(from_od(UNIT2_OD).unwrap() == UNIT2);
        // cut short, a line missing, or stray text: refused
        let cut: String = UNIT2_OD.lines().take(40).map(|l| format!("{l}\n")).collect();
        assert!(from_od(&cut).unwrap_err().contains("ends early"));
        let gap: String = UNIT2_OD.lines().enumerate().filter(|(i, _)| *i != 8).map(|(_, l)| format!("{l}\n")).collect();
        assert!(from_od(&gap).unwrap_err().contains("skips"));
        assert!(from_od(&format!("sh: od: not found\n{UNIT2_OD}")).is_err());
    }

    /// The host's own od (BSD or GNU: other offset widths) reads back too.
    #[cfg(unix)]
    #[test]
    fn the_hosts_od_reads_back() {
        use std::io::Write;
        let mut child = std::process::Command::new("od")
            .args(["-A", "x", "-t", "x1"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(UNIT2).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(from_od(&String::from_utf8(out.stdout).unwrap()).unwrap() == UNIT2);
    }
}
