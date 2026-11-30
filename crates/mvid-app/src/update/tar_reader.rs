//! Reads one regular file out of a tar stream (ustar / GNU / pax headers).
//!
//! Only the member with exactly the requested path is ever written, so an
//! archive cannot place files anywhere (no path traversal by construction).
//! Used for the Linux tarball (`mvid-app-<v>-linux-x86_64/mvid-app`).

use std::io::{Read, Write};

const BLOCK: usize = 512;
/// Longest GNU long-name / pax header we read.
const MAX_META: u64 = 64 << 10;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum TarError {
    #[error("archive is truncated")]
    Truncated,
    #[error("bad header checksum")]
    Checksum,
    #[error("bad header")]
    Header,
    #[error("{0} is not a regular file in the archive")]
    NotRegular(String),
    #[error("{0} is too large")]
    TooLarge(String),
    #[error("{0} is not in the archive")]
    NotFound(String),
    #[error("{0}")]
    Io(String),
}

fn io(e: std::io::Error) -> TarError {
    if e.kind() == std::io::ErrorKind::UnexpectedEof {
        TarError::Truncated
    } else {
        TarError::Io(e.to_string())
    }
}

fn octal(field: &[u8]) -> Result<u64, TarError> {
    if field.first().is_some_and(|b| b & 0x80 != 0) {
        // GNU base-256: big numbers only (far beyond our caps).
        let mut v: u64 = (field[0] & 0x7f) as u64;
        for b in &field[1..] {
            v = v.checked_mul(256).ok_or(TarError::Header)? | *b as u64;
        }
        return Ok(v);
    }
    let s: Vec<u8> = field
        .iter()
        .copied()
        .take_while(|b| *b != 0)
        .filter(|b| *b != b' ')
        .collect();
    if s.is_empty() {
        return Ok(0);
    }
    let s = std::str::from_utf8(&s).map_err(|_| TarError::Header)?;
    u64::from_str_radix(s, 8).map_err(|_| TarError::Header)
}

fn cstr(field: &[u8]) -> String {
    let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

fn padded(size: u64) -> u64 {
    size.div_ceil(BLOCK as u64) * BLOCK as u64
}

fn skip(r: &mut impl Read, n: u64) -> Result<(), TarError> {
    let copied = std::io::copy(&mut r.take(n), &mut std::io::sink()).map_err(io)?;
    if copied != n {
        return Err(TarError::Truncated);
    }
    Ok(())
}

fn read_meta(r: &mut impl Read, size: u64) -> Result<Vec<u8>, TarError> {
    if size > MAX_META {
        return Err(TarError::Header);
    }
    let mut v = vec![0u8; size as usize];
    r.read_exact(&mut v).map_err(io)?;
    skip(r, padded(size) - size)?;
    Ok(v)
}

/// The `path` record of a pax extended header, if any.
fn pax_path(data: &[u8]) -> Option<String> {
    let mut rest = data;
    while !rest.is_empty() {
        let sp = rest.iter().position(|b| *b == b' ')?;
        let len: usize = std::str::from_utf8(&rest[..sp]).ok()?.parse().ok()?;
        if len <= sp || len > rest.len() {
            return None;
        }
        let rec = &rest[sp + 1..len];
        let rec = rec.strip_suffix(b"\n").unwrap_or(rec);
        if let Some(v) = rec.strip_prefix(b"path=") {
            return Some(String::from_utf8_lossy(v).into_owned());
        }
        rest = &rest[len..];
    }
    None
}

/// Copy the regular file `member` from the tar stream `r` to `out` (at most
/// `max` bytes); returns its size. Other members are skipped, never written.
pub fn extract_one(
    mut r: impl Read,
    member: &str,
    max: u64,
    out: &mut impl Write,
) -> Result<u64, TarError> {
    let mut next_name: Option<String> = None;
    let mut h = [0u8; BLOCK];
    loop {
        match r.read_exact(&mut h) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Err(TarError::Truncated);
            }
            Err(e) => return Err(io(e)),
        }
        if h.iter().all(|b| *b == 0) {
            return Err(TarError::NotFound(member.into()));
        }
        let stored = octal(&h[148..156])?;
        let sum: u64 = h
            .iter()
            .enumerate()
            .map(|(i, b)| {
                if (148..156).contains(&i) {
                    b' ' as u64
                } else {
                    *b as u64
                }
            })
            .sum();
        if sum != stored {
            return Err(TarError::Checksum);
        }
        let size = octal(&h[124..136])?;
        let typeflag = h[156];
        let mut name = cstr(&h[0..100]);
        if &h[257..262] == b"ustar" {
            let prefix = cstr(&h[345..500]);
            if !prefix.is_empty() {
                name = format!("{prefix}/{name}");
            }
        }
        match typeflag {
            // GNU long name: the next header's real name.
            b'L' => {
                let data = read_meta(&mut r, size)?;
                next_name = Some(cstr(&data));
                continue;
            }
            // pax extended header: may rename the next member.
            b'x' => {
                let data = read_meta(&mut r, size)?;
                if let Some(p) = pax_path(&data) {
                    next_name = Some(p);
                }
                continue;
            }
            _ => {}
        }
        if let Some(n) = next_name.take() {
            name = n;
        }
        let name_matches = name == member || name.strip_prefix("./") == Some(member);
        if name_matches {
            if typeflag != b'0' && typeflag != 0 {
                return Err(TarError::NotRegular(member.into()));
            }
            if size > max {
                return Err(TarError::TooLarge(member.into()));
            }
            let copied = std::io::copy(&mut (&mut r).take(size), out).map_err(io)?;
            if copied != size {
                return Err(TarError::Truncated);
            }
            return Ok(size);
        }
        // Directories, links and other members carry no data or are skipped.
        let data_size = match typeflag {
            b'1' | b'2' | b'3' | b'4' | b'5' | b'6' => 0,
            _ => size,
        };
        skip(&mut r, padded(data_size))?;
    }
}

/// A ustar header block (tests and fixtures; names up to 100 bytes).
pub fn header(name: &str, size: u64, typeflag: u8) -> [u8; BLOCK] {
    let mut h = [0u8; BLOCK];
    h[..name.len()].copy_from_slice(name.as_bytes());
    h[100..107].copy_from_slice(b"0000755");
    h[108..115].copy_from_slice(b"0000000");
    h[116..123].copy_from_slice(b"0000000");
    h[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
    h[136..147].copy_from_slice(b"00000000000");
    h[156] = typeflag;
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[148..156].copy_from_slice(b"        ");
    let sum: u64 = h.iter().map(|b| *b as u64).sum();
    h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
    h
}

/// A tar archive of `(name, typeflag, data)` members (tests and fixtures).
pub fn build(members: &[(&str, u8, &[u8])]) -> Vec<u8> {
    let mut v = Vec::new();
    for (name, t, data) in members {
        v.extend_from_slice(&header(name, data.len() as u64, *t));
        v.extend_from_slice(data);
        v.resize(v.len().div_ceil(BLOCK) * BLOCK, 0);
    }
    v.extend_from_slice(&[0u8; BLOCK * 2]);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: &str = "mvid-app-0.2.0-linux-x86_64/mvid-app";

    /// `<len> path=<p>\n`, where `<len>` counts the whole record.
    fn pax_record(p: &str) -> Vec<u8> {
        let rec = format!("path={p}\n");
        let n = (1..5)
            .map(|d| d + 1 + rec.len())
            .find(|t| t.to_string().len() + 1 + rec.len() == *t)
            .unwrap();
        format!("{n} {rec}").into_bytes()
    }

    fn get(tar: &[u8], max: u64) -> Result<Vec<u8>, TarError> {
        let mut out = Vec::new();
        extract_one(tar, M, max, &mut out)?;
        Ok(out)
    }

    #[test]
    fn finds_the_member_and_skips_others() {
        let tar = build(&[
            ("mvid-app-0.2.0-linux-x86_64/", b'5', b""),
            ("mvid-app-0.2.0-linux-x86_64/LICENSE", b'0', b"MIT ..."),
            ("mvid-app-0.2.0-linux-x86_64/link", b'2', b""),
            (M, b'0', b"\x7fELF binary"),
            ("mvid-app-0.2.0-linux-x86_64/after", b'0', b"x"),
        ]);
        assert_eq!(get(&tar, 1 << 20).unwrap(), b"\x7fELF binary");
        // "./" prefixes (tar -C dir .) are accepted.
        let dot = build(&[(&format!("./{M}"), b'0', b"bin")]);
        assert_eq!(get(&dot, 100).unwrap(), b"bin");
    }

    #[test]
    fn honours_pax_and_gnu_long_names() {
        // pax renames the next entry away from our name.
        let pax_other = pax_record("something/else/entirely");
        let tar = build(&[
            ("PaxHeader/x", b'x', &pax_other),
            (M, b'0', b"not this one"),
            (M, b'0', b"this one"),
        ]);
        assert_eq!(get(&tar, 100).unwrap(), b"this one");
        // ... or onto it.
        let pax = pax_record(M);
        let tar = build(&[("PaxHeader/x", b'x', &pax), ("short", b'0', b"renamed")]);
        assert_eq!(get(&tar, 100).unwrap(), b"renamed");
        let tar = build(&[
            ("././@LongLink", b'L', format!("{M}\0").as_bytes()),
            ("truncated", b'0', b"long"),
        ]);
        assert_eq!(get(&tar, 100).unwrap(), b"long");
    }

    #[test]
    fn refuses_bad_archives() {
        let link = build(&[(M, b'2', b"")]);
        assert!(matches!(get(&link, 100), Err(TarError::NotRegular(_))));
        let hard = build(&[(M, b'1', b"")]);
        assert!(matches!(get(&hard, 100), Err(TarError::NotRegular(_))));
        let big = build(&[(M, b'0', &[0u8; 2000])]);
        assert!(matches!(get(&big, 1000), Err(TarError::TooLarge(_))));
        let mut bad = build(&[(M, b'0', b"x")]);
        bad[0] ^= 1;
        assert_eq!(get(&bad, 100), Err(TarError::Checksum));
        let ok = build(&[(M, b'0', &[1u8; 1000])]);
        assert_eq!(get(&ok[..700], 2000), Err(TarError::Truncated));
        let none = build(&[("other", b'0', b"x")]);
        assert!(matches!(get(&none, 100), Err(TarError::NotFound(_))));
        assert_eq!(get(&[], 100), Err(TarError::Truncated));
    }

    #[test]
    fn never_writes_other_members() {
        let tar = build(&[("../../etc/passwd", b'0', b"evil"), (M, b'0', b"ok")]);
        assert_eq!(get(&tar, 100).unwrap(), b"ok");
    }
}
