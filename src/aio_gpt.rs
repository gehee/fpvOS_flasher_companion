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
//!
//! A unit can run stock the other way round (a tester's, 2026-12-04): stock
//! 2.1.2 on bank 1, selected by record 1 (generation 1), with record 0
//! erased. fpvOS then takes bank 0, the bank stock is not on, and is selected
//! by record 0: record 1's entries with the active bit moved to the bank-0
//! partitions, generation 2, in a primary record's place (mkgptbank.py
//! --from-backup, which made `gpt-head.bin`). It is made here the same way
//! from the record 1 read off the unit, and stock's record 1 is never
//! written. `Unit` says which way round a unit is.

use crate::hash::crc32;

/// Record 0 as stock installs it: a protective MBR, the header, 128 entries.
pub const RECORD0_SIZE: usize = 34 * 512;
/// Stock P1_SKY_AIO 2.1.2's record 0, read from the reference unit.
pub const STOCK_RECORD0: &[u8] = include_bytes!("../assets/p1-aio-installer/stock-2.1.2-gpt-primary.bin");
/// The flash's last 0x5000 bytes selecting bank 1, made from STOCK_RECORD0.
pub const STOCK_TAIL: &[u8] = include_bytes!("../assets/p1-aio-installer/gpt-tail.bin");

/// Stock P1_SKY_AIO 2.1.2 on bank 1: the flash's last 0x5000 bytes of that
/// tester's unit (0xe00 of 0xff, record 1's entries, its header, 0xff).
pub const STOCK1_TAIL: &[u8] = include_bytes!("../assets/p1-aio-installer/stock-2.1.2-gpt-backup-bank1.bin");
/// The gpt partition's first 0x5000 bytes selecting bank 0, made from
/// STOCK1_TAIL: record 0 (RECORD0_SIZE), then 0xff.
pub const STOCK1_HEAD: &[u8] = include_bytes!("../assets/p1-aio-installer/gpt-head.bin");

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
pub const TAIL_SIZE: usize = 0x5000;

/// What reads, on stock, the bank it runs from (the kernel's command line),
/// record 0 (the gpt partition, mtd4) and the flash's last 0x5000 bytes
/// (record 1), as text: `od`'s hex, which folds runs of identical lines into
/// "*" (`from_od` unfolds them). `Read::of` takes it apart.
pub const READ_COMMAND: &str = "PATH=/sbin:/usr/sbin:/bin:/usr/bin; \
    echo '== cmdline'; cat /proc/cmdline; \
    echo '== gpt0'; dd if=/dev/mtd4 bs=512 count=34 2>/dev/null | od -A x -t x1; \
    echo '== tail'; dd if=/dev/mtd0 bs=4096 skip=8187 count=5 2>/dev/null | od -A x -t x1; \
    echo '== end'";

/// What READ_COMMAND printed.
pub struct Read {
    /// The bank stock runs from: its root is userapp0 (mtdblock16) or
    /// userapp1 (mtdblock17).
    pub stock_bank: u8,
    pub record0: Vec<u8>,
    pub tail: Vec<u8>,
}

impl Read {
    pub fn of(text: &str) -> Result<Read, String> {
        let section = |name: &str| -> Result<String, String> {
            let mut lines = text.lines().skip_while(|l| l.trim() != format!("== {name}"));
            lines.next().ok_or_else(|| format!("the unit's answer has no \"{name}\" part"))?;
            Ok(lines.take_while(|l| !l.trim_start().starts_with("== ")).map(|l| format!("{l}\n")).collect())
        };
        section("end").map_err(|_| "the unit's answer ends early".to_string())?;
        let cmdline = section("cmdline")?;
        let stock_bank = match (cmdline.contains("root=/dev/mtdblock16 "), cmdline.contains("root=/dev/mtdblock17 ")) {
            (true, false) => 0,
            (false, true) => 1,
            _ => return Err(format!("stock runs from neither bank 0 nor bank 1 (its command line: {})", cmdline.trim())),
        };
        let record0 = from_od(&section("gpt0")?).map_err(|e| format!("GPT record 0: {e}"))?;
        let tail = from_od(&section("tail")?).map_err(|e| format!("the flash's end: {e}"))?;
        if record0.len() != RECORD0_SIZE || tail.len() != TAIL_SIZE {
            return Err(format!("{} and {} bytes read, not {RECORD0_SIZE} and {TAIL_SIZE}", record0.len(), tail.len()));
        }
        Ok(Read { stock_bank, record0, tail })
    }
}

/// A unit fpvOS can be installed on, and its boot record for fpvOS.
pub enum Unit {
    /// Stock on bank 0 by record 0 (`record0`): fpvOS on bank 1, selected by
    /// `tail`, the flash's last 0x5000 bytes.
    StockOn0 { record0: Vec<u8>, tail: Vec<u8> },
    /// Stock on bank 1 by record 1 (in `tail`, the flash's last 0x5000
    /// bytes): fpvOS on bank 0, selected by `head`, the gpt partition's first
    /// 0x5000 bytes.
    StockOn1 { tail: Vec<u8>, head: Vec<u8> },
}

impl Unit {
    /// From what was read off the unit: Err (and nothing to write) unless the
    /// record stock boots by is one this knows, whole, and the other record's
    /// place does not hold another stock record.
    pub fn of(read: &Read) -> Result<Unit, String> {
        if read.stock_bank == 0 {
            let tail = tail_for(&read.record0).map_err(|e| format!("GPT record 0 is not stock 2.1.2's: {e}"))?;
            Ok(Unit::StockOn0 { record0: read.record0.clone(), tail })
        } else {
            let head = head_for(&read.tail).map_err(|e| format!("GPT record 1 is not a bank-1 stock 2.1.2 unit's: {e}"))?;
            Ok(Unit::StockOn1 { tail: read.tail.clone(), head })
        }
    }
    /// The bank fpvOS goes to.
    pub fn fpvos_bank(&self) -> u8 {
        match self {
            Unit::StockOn0 { .. } => 1,
            Unit::StockOn1 { .. } => 0,
        }
    }
}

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

/// The same for a bank-1 stock unit's tail: its record's CRCs and GUIDs, and
/// each used entry's last 4 bytes, left over from whatever made it
/// (mkgptbank.py's BACKUP_MASK).
fn masked_tail(tail: &[u8]) -> Vec<u8> {
    let mut m = tail.to_vec();
    for (at, n) in [(TAIL_HDR + 16, 4), (TAIL_HDR + 56, 16), (TAIL_HDR + 88, 4)] {
        m[at..at + n].fill(0);
    }
    for i in 0..USED {
        let at = RECORD_AT + i * ENTRY;
        m[at + 16..at + 32].fill(0);
        m[at + 124..at + 128].fill(0);
    }
    m
}

/// The gpt partition's first 0x5000 bytes that select bank 0 on the unit
/// whose flash ends with `tail` (0x5000 bytes): Err (and nothing to write)
/// unless that is a bank-1 stock 2.1.2 unit's record 1, GUIDs aside, and whole.
pub fn head_for(tail: &[u8]) -> Result<Vec<u8>, String> {
    if tail.len() != TAIL_SIZE {
        return Err(format!("{} bytes read, not {TAIL_SIZE}", tail.len()));
    }
    let (got, stock) = (masked_tail(tail), masked_tail(STOCK1_TAIL));
    if let Some(at) = got.iter().zip(&stock).position(|(a, b)| a != b) {
        return Err(format!("it is not that layout: the flash's last 0x5000 bytes differ at byte 0x{at:x} (GUIDs aside)"));
    }
    if header_crc(&tail[TAIL_HDR..]) != le32(tail, TAIL_HDR + 16) {
        return Err("its header's CRC does not hold".into());
    }
    if crc32(&tail[RECORD_AT..TAIL_HDR]) != le32(tail, TAIL_HDR + 88) {
        return Err("its entries' CRC does not hold".into());
    }
    let mut head = STOCK1_HEAD.to_vec();
    assert_eq!(head.len(), TAIL_SIZE);
    head[R0_HDR + 56..R0_HDR + 72].copy_from_slice(&tail[TAIL_HDR + 56..TAIL_HDR + 72]);
    for i in 0..USED {
        let (h, t) = (R0_ENTRIES + i * ENTRY, RECORD_AT + i * ENTRY);
        head[h + 16..h + 32].copy_from_slice(&tail[t + 16..t + 32]);
        head[h + 124..h + 128].copy_from_slice(&tail[t + 124..t + 128]);
    }
    let entries = crc32(&head[R0_ENTRIES..R0_ENTRIES + ENTRIES * ENTRY]);
    head[R0_HDR + 88..R0_HDR + 92].copy_from_slice(&entries.to_le_bytes());
    let header = header_crc(&head[R0_HDR..]);
    head[R0_HDR + 16..R0_HDR + 20].copy_from_slice(&header.to_le_bytes());
    Ok(head)
}

/// Would stock 2.1.2's SPL take this record (read from the SPL)? Its
/// signature, its header's CRC, its own LBA (1 for record 0; the last usable
/// LBA + 0x21 for record 1) and its entries' CRC. `header` is the record's
/// header sector, `entries` its 128 entries.
pub fn spl_valid(header: &[u8], entries: &[u8], backup: bool) -> bool {
    let le64 = |at: usize| u64::from_le_bytes(header[at..at + 8].try_into().unwrap());
    header.len() >= 92
        && entries.len() == ENTRIES * ENTRY
        && &header[..8] == b"EFI PART"
        && header_crc(header) == le32(header, 16)
        && le64(24) == if backup { le64(48).wrapping_add(0x21) } else { 1 }
        && (le32(header, 80), le32(header, 84)) == (ENTRIES as u32, ENTRY as u32)
        && crc32(entries) == le32(header, 88)
}

/// The generation the SPL compares two valid records by (the higher wins;
/// record 0 on a tie).
pub fn generation(header: &[u8]) -> u32 {
    le32(header, 20)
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
    fn a_bank_1_units_record_makes_the_head_as_mkgptbank_does() {
        assert_eq!(head_for(STOCK1_TAIL).unwrap(), STOCK1_HEAD);
        // another such unit: its own GUIDs and entry leftovers, CRCs holding
        let mut tail = STOCK1_TAIL.to_vec();
        tail[TAIL_HDR + 56..TAIL_HDR + 72].fill(0x5a);
        for i in 0..USED {
            tail[RECORD_AT + i * ENTRY + 16..RECORD_AT + i * ENTRY + 32].fill(i as u8 + 1);
            tail[RECORD_AT + i * ENTRY + 124..RECORD_AT + i * ENTRY + 128].fill(0xa0 + i as u8);
        }
        let fix = |t: &mut Vec<u8>| {
            let e = crc32(&t[RECORD_AT..TAIL_HDR]);
            t[TAIL_HDR + 88..TAIL_HDR + 92].copy_from_slice(&e.to_le_bytes());
            let h = header_crc(&t[TAIL_HDR..]);
            t[TAIL_HDR + 16..TAIL_HDR + 20].copy_from_slice(&h.to_le_bytes());
        };
        fix(&mut tail);
        let head = head_for(&tail).unwrap();
        // what the SPL needs of it, and what makes it this unit's
        let (h, e) = (&head[R0_HDR..R0_HDR + 512], &head[R0_ENTRIES..RECORD0_SIZE]);
        assert!(spl_valid(h, e, false) && generation(h) == 2);
        assert!(spl_valid(&tail[TAIL_HDR..], &tail[RECORD_AT..TAIL_HDR], true) && generation(&tail[TAIL_HDR..]) == 1);
        assert_eq!(h[56..72], tail[TAIL_HDR + 56..TAIL_HDR + 72]);
        // the entries are the unit's own, but for the active bit of kernel, dtb and userapp
        let moved: Vec<(usize, u8, u8)> = e.iter().zip(&tail[RECORD_AT..TAIL_HDR]).enumerate().filter(|(_, (a, b))| a != b).map(|(i, (a, b))| (i, *b, *a)).collect();
        assert_eq!(moved, [(949, 0, 0x80), (1077, 0x80, 0), (1205, 0, 0x80), (1333, 0x80, 0), (1461, 0, 0x80), (1589, 0x80, 0)]);
        assert!(head[RECORD0_SIZE..].iter().all(|&b| b == 0xff));
        // not such a unit's, or not whole: refused
        for (at, value, why) in [
            (RECORD_AT + 5 * ENTRY + 53, 0x80, "layout"),  // uboot0 active
            (TAIL_HDR + 20, 2, "layout"),                  // generation 2
            (RECORD_AT + 120, 0, "layout"),                // an entry's flag
            (0x100, 0, "layout"),                          // something before the record
        ] {
            let mut t = STOCK1_TAIL.to_vec();
            t[at] = value;
            fix(&mut t);
            assert!(head_for(&t).unwrap_err().contains(why), "{at:x}");
        }
        for at in [RECORD_AT + 16, TAIL_HDR + 16, TAIL_HDR + 88] {
            let mut t = STOCK1_TAIL.to_vec();
            t[at] ^= 0x55;
            assert!(head_for(&t).unwrap_err().contains("CRC"), "{at:x}");
        }
        assert!(head_for(&[0xff; TAIL_SIZE]).is_err() && head_for(STOCK_TAIL).is_err());
        // and a bank-0 unit's records are not taken for the other kind
        assert!(tail_for(&STOCK1_HEAD[..RECORD0_SIZE]).is_err());
    }

    fn od(data: &[u8]) -> String {
        let mut out = String::new();
        for (i, line) in data.chunks(16).enumerate() {
            out += &format!("{:06x}", i * 16);
            for b in line {
                out += &format!(" {b:02x}");
            }
            out.push('\n');
        }
        out + &format!("{:06x}\n", data.len())
    }

    fn answer(root: &str, record0: &[u8], tail: &[u8]) -> String {
        format!("== cmdline\nconsole=ttyS0 root=/dev/{root} rootfstype=squashfs\n== gpt0\n{}== tail\n{}== end\n", od(record0), od(tail))
    }

    #[test]
    fn the_units_answer_says_which_way_round_it_is() {
        let blank = |n: usize| vec![0xff; n];
        // the usual unit
        let r = Read::of(&answer("mtdblock16", STOCK_RECORD0, &blank(TAIL_SIZE))).unwrap();
        assert_eq!(r.stock_bank, 0);
        match Unit::of(&r).unwrap() {
            Unit::StockOn0 { record0, tail } => assert!(record0 == STOCK_RECORD0 && tail == STOCK_TAIL),
            _ => panic!("taken for a bank-1 unit"),
        }
        // the other way round
        let r = Read::of(&answer("mtdblock17", &blank(RECORD0_SIZE), STOCK1_TAIL)).unwrap();
        assert_eq!(r.stock_bank, 1);
        let unit = Unit::of(&r).unwrap();
        assert_eq!(unit.fpvos_bank(), 0);
        match unit {
            Unit::StockOn1 { tail, head } => assert!(tail == STOCK1_TAIL && head == STOCK1_HEAD),
            _ => panic!("taken for a bank-0 unit"),
        }
        // the bank stock runs from decides, and its record must be that kind's
        let e = Unit::of(&Read::of(&answer("mtdblock17", STOCK_RECORD0, &blank(TAIL_SIZE))).unwrap()).err().unwrap();
        assert!(e.contains("record 1 is not a bank-1"), "{e}");
        let e = Unit::of(&Read::of(&answer("mtdblock16", &blank(RECORD0_SIZE), STOCK1_TAIL)).unwrap()).err().unwrap();
        assert!(e.contains("record 0 is not stock"), "{e}");
        // another root, a part missing, a short read
        assert!(Read::of(&answer("mtdblock9", STOCK_RECORD0, &blank(TAIL_SIZE))).err().unwrap().contains("neither"));
        let whole = answer("mtdblock16", STOCK_RECORD0, &blank(TAIL_SIZE));
        assert!(Read::of(&whole.replace("== end\n", "")).is_err());
        assert!(Read::of(&whole.replace("== tail\n", "")).is_err());
        assert!(Read::of(&answer("mtdblock16", &STOCK_RECORD0[..512], &blank(TAIL_SIZE))).is_err());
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
