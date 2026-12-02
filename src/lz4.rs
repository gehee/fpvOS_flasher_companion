//! Just enough LZ4 to unpack the P1 AIO's kernel: the LZ4 frame fpvOS's
//! post-image.sh makes (`lz4 -9 -B7 -BI`: independent blocks of up to 4 MiB),
//! inside the kernel's uImage. The RAM start checks the kernel U-Boot unpacks
//! against this one's length and CRC-32 (aio_ram).

const MAGIC: u32 = 0x184d_2204;

fn block(src: &[u8], out: &mut Vec<u8>, limit: usize) -> Result<(), String> {
    let bad = || "the kernel's LZ4 data is damaged".to_string();
    let start = out.len();
    let mut i = 0;
    let length = |i: &mut usize, mut n: usize| -> Result<usize, String> {
        if n == 15 {
            loop {
                let b = *src.get(*i).ok_or_else(bad)?;
                *i += 1;
                n += b as usize;
                if b != 255 {
                    break;
                }
            }
        }
        Ok(n)
    };
    loop {
        let token = *src.get(i).ok_or_else(bad)?;
        i += 1;
        let lit = length(&mut i, (token >> 4) as usize)?;
        out.extend_from_slice(src.get(i..i + lit).ok_or_else(bad)?);
        i += lit;
        if i == src.len() {
            break; // the last sequence has literals only
        }
        let off = u16::from_le_bytes([*src.get(i).ok_or_else(bad)?, *src.get(i + 1).ok_or_else(bad)?]) as usize;
        i += 2;
        let n = length(&mut i, (token & 15) as usize)? + 4;
        if off == 0 || off > out.len() - start {
            return Err(bad());
        }
        let from = out.len() - off;
        for k in 0..n {
            let b = out[from + k];
            out.push(b);
        }
        if out.len() - start > limit {
            return Err(bad());
        }
    }
    Ok(())
}

/// The data of an LZ4 frame.
pub fn unframe(src: &[u8]) -> Result<Vec<u8>, String> {
    let bad = |what: &str| format!("the kernel's LZ4 frame is damaged ({what})");
    let u32_at = |at: usize| src.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
    if u32_at(0) != Some(MAGIC) {
        return Err(bad("no LZ4 frame"));
    }
    let flg = *src.get(4).ok_or_else(|| bad("header"))?;
    let bd = *src.get(5).ok_or_else(|| bad("header"))?;
    if flg >> 6 != 1 || flg & 1 != 0 || bd & 0x8f != 0 {
        return Err(bad("an unsupported LZ4 frame"));
    }
    let max = 1usize << (8 + 2 * ((bd >> 4) & 7) as usize);
    let block_sums = flg & 0x10 != 0;
    let mut i = 6 + if flg & 0x08 != 0 { 8 } else { 0 } + 1; // content size, header checksum
    let mut out = Vec::new();
    loop {
        let word = u32_at(i).ok_or_else(|| bad("truncated"))?;
        i += 4;
        if word == 0 {
            break;
        }
        let n = (word & 0x7fff_ffff) as usize;
        let data = src.get(i..i + n).ok_or_else(|| bad("truncated"))?;
        if word & 0x8000_0000 != 0 {
            out.extend_from_slice(data);
        } else {
            block(data, &mut out, max)?;
        }
        i += n + if block_sums { 4 } else { 0 };
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(blocks: &[(bool, &[u8])]) -> Vec<u8> {
        // version 01, independent blocks; 4 MiB blocks; header checksum unchecked here
        let mut f = vec![0x04, 0x22, 0x4d, 0x18, 0x60, 0x70, 0x73];
        for (raw, b) in blocks {
            f.extend(((b.len() as u32) | if *raw { 0x8000_0000 } else { 0 }).to_le_bytes());
            f.extend(*b);
        }
        f.extend([0, 0, 0, 0]);
        f
    }

    #[test]
    fn stored_and_compressed_blocks_unpack() {
        // "abcabcabcabcX": literals "abc", a match of 9 at offset 3, then "X"
        let compressed = [0x35, b'a', b'b', b'c', 3, 0, 0x10, b'X'];
        let f = frame(&[(true, b"raw "), (false, &compressed)]);
        assert_eq!(unframe(&f).unwrap(), b"raw abcabcabcabcX");
    }

    #[test]
    fn long_runs_and_damage() {
        // 'z', then a match of 4+15+255+1 = 275 at offset 1
        let compressed = [0x1f, b'z', 1, 0, 255, 1, 0x00];
        let out = unframe(&frame(&[(false, &compressed)])).unwrap();
        assert_eq!(out.len(), 276);
        assert!(out.iter().all(|&b| b == b'z'));
        assert!(unframe(&frame(&[(false, &[0x1f, b'z', 9, 0, 0])])).is_err()); // offset past the start
        assert!(unframe(b"not lz4").is_err());
    }
}
