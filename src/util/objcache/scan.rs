//! Finding out which directories an object file names.
//!
//! An object is shared between checkouts only if it doesn't contain the
//! directories that differ between them (see the module docs of
//! [`super`]). Compilers put paths in debug info (`DW_AT_comp_dir`, line
//! tables, CodeView `S_OBJNAME`/`LF_BUILDINFO`) and in string literals
//! (`__FILE__`). All of these are stored as plain bytes, except that ELF
//! debug sections can be compressed (`SHF_COMPRESSED`, which some
//! toolchains do by default), so those are inflated before searching.
//!
//! If an object can't be searched completely (zstd-compressed or legacy
//! `.zdebug` sections, a malformed ELF file), the scan reports it as
//! [`Scan::Opaque`] and the caller treats every directory as named.

use std::borrow::Cow;
use std::io::Read;

/// The searchable contents of an object file.
pub enum Scan<'a> {
    /// The bytes to search: the file itself and any decompressed sections.
    Haystacks(Vec<Cow<'a, [u8]>>),
    /// Parts of the file can't be searched.
    Opaque,
}

/// Largest decompressed section we inflate; larger ones make the object opaque.
const MAX_SECTION: u64 = 1 << 30;

pub fn scan(obj: &[u8]) -> Scan<'_> {
    let mut haystacks = vec![Cow::Borrowed(obj)];
    if obj.starts_with(b"\x7fELF") {
        match elf_compressed_sections(obj) {
            Some(sections) => haystacks.extend(sections.into_iter().map(Cow::Owned)),
            None => return Scan::Opaque,
        }
    }
    Scan::Haystacks(haystacks)
}

/// Whether any haystack contains `needle`, optionally ignoring ASCII case.
pub fn contains(scan: &Scan<'_>, needle: &[u8], ignore_case: bool) -> bool {
    let Scan::Haystacks(haystacks) = scan else {
        return true;
    };
    if needle.is_empty() {
        return false;
    }
    if ignore_case {
        let needle = needle.to_ascii_lowercase();
        let finder = memchr::memmem::Finder::new(&needle);
        haystacks
            .iter()
            .any(|h| finder.find(&h.to_ascii_lowercase()).is_some())
    } else {
        let finder = memchr::memmem::Finder::new(needle);
        haystacks.iter().any(|h| finder.find(h).is_some())
    }
}

/// The decompressed contents of every `SHF_COMPRESSED` section, or `None`
/// if some section can't be decompressed or the file is malformed.
fn elf_compressed_sections(d: &[u8]) -> Option<Vec<Vec<u8>>> {
    const SHF_COMPRESSED: u64 = 0x800;
    const ELFCOMPRESS_ZLIB: u32 = 1;
    let class64 = match d.get(4)? {
        1 => false,
        2 => true,
        _ => return None,
    };
    let le = match d.get(5)? {
        1 => true,
        2 => false,
        _ => return None,
    };
    let u16_at = |off: usize| -> Option<u64> {
        let b: [u8; 2] = d.get(off..off + 2)?.try_into().ok()?;
        Some(if le {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        } as u64)
    };
    let u32_at = |off: usize| -> Option<u64> {
        let b: [u8; 4] = d.get(off..off + 4)?.try_into().ok()?;
        Some(if le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        } as u64)
    };
    let u64_at = |off: usize| -> Option<u64> {
        let b: [u8; 8] = d.get(off..off + 8)?.try_into().ok()?;
        Some(if le {
            u64::from_le_bytes(b)
        } else {
            u64::from_be_bytes(b)
        })
    };
    let (shoff, shentsize, shnum, shstrndx) = if class64 {
        (u64_at(0x28)?, u16_at(0x3a)?, u16_at(0x3c)?, u16_at(0x3e)?)
    } else {
        (u32_at(0x20)?, u16_at(0x2e)?, u16_at(0x30)?, u16_at(0x32)?)
    };
    if shoff == 0 {
        return Some(Vec::new());
    }
    // `e_shnum == 0` with sections means the count is in section 0's `sh_size`;
    // such huge objects aren't worth special-casing.
    if shnum == 0 || shentsize < if class64 { 64 } else { 40 } {
        return None;
    }
    struct Section {
        name: u64,
        flags: u64,
        offset: u64,
        size: u64,
    }
    let section = |i: u64| -> Option<Section> {
        let base = usize::try_from(shoff.checked_add(i.checked_mul(shentsize)?)?).ok()?;
        Some(if class64 {
            Section {
                name: u32_at(base)?,
                flags: u64_at(base + 8)?,
                offset: u64_at(base + 24)?,
                size: u64_at(base + 32)?,
            }
        } else {
            Section {
                name: u32_at(base)?,
                flags: u32_at(base + 8)?,
                offset: u32_at(base + 16)?,
                size: u32_at(base + 20)?,
            }
        })
    };
    let bytes_of = |s: &Section| -> Option<&[u8]> {
        let start = usize::try_from(s.offset).ok()?;
        let end = start.checked_add(usize::try_from(s.size).ok()?)?;
        d.get(start..end)
    };
    let names = bytes_of(&section(shstrndx)?)?;

    let mut out = Vec::new();
    for i in 0..shnum {
        let s = section(i)?;
        let name_start = usize::try_from(s.name).ok()?;
        if names.get(name_start..)?.starts_with(b".zdebug") {
            return None; // legacy GNU compression
        }
        if s.flags & SHF_COMPRESSED == 0 {
            continue;
        }
        let data = bytes_of(&s)?;
        let (ch_type, ch_size, header) = if class64 {
            let b = |o| -> Option<u64> {
                let v: [u8; 8] = data.get(o..o + 8)?.try_into().ok()?;
                Some(if le {
                    u64::from_le_bytes(v)
                } else {
                    u64::from_be_bytes(v)
                })
            };
            let t: [u8; 4] = data.get(0..4)?.try_into().ok()?;
            let t = if le {
                u32::from_le_bytes(t)
            } else {
                u32::from_be_bytes(t)
            };
            (t, b(8)?, 24)
        } else {
            let b = |o| -> Option<u64> {
                let v: [u8; 4] = data.get(o..o + 4)?.try_into().ok()?;
                Some(if le {
                    u32::from_le_bytes(v)
                } else {
                    u32::from_be_bytes(v)
                } as u64)
            };
            (b(0)? as u32, b(4)?, 12)
        };
        if ch_type != ELFCOMPRESS_ZLIB || ch_size > MAX_SECTION {
            return None; // zstd or unknown
        }
        let mut inflated = Vec::with_capacity(ch_size as usize);
        flate2::read::ZlibDecoder::new(data.get(header..)?)
            .take(MAX_SECTION)
            .read_to_end(&mut inflated)
            .ok()?;
        out.push(inflated);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A minimal little-endian ELF64 object with one zlib-compressed section.
    fn elf_with_compressed(payload: &[u8], ch_type: u32) -> Vec<u8> {
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(payload).unwrap();
        let compressed = z.finish().unwrap();
        let mut section = Vec::new();
        section.extend_from_slice(&ch_type.to_le_bytes());
        section.extend_from_slice(&0u32.to_le_bytes());
        section.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        section.extend_from_slice(&1u64.to_le_bytes());
        section.extend_from_slice(&compressed);
        let names = b"\0.shstrtab\0.debug_str\0";

        let mut d = vec![0u8; 64];
        d[..4].copy_from_slice(b"\x7fELF");
        d[4] = 2;
        d[5] = 1;
        let names_off = d.len() as u64;
        d.extend_from_slice(names);
        let sec_off = d.len() as u64;
        d.extend_from_slice(&section);
        let shoff = d.len() as u64;
        let mut sh = |name: u32, flags: u64, off: u64, size: u64| {
            let mut e = vec![0u8; 64];
            e[0..4].copy_from_slice(&name.to_le_bytes());
            e[8..16].copy_from_slice(&flags.to_le_bytes());
            e[24..32].copy_from_slice(&off.to_le_bytes());
            e[32..40].copy_from_slice(&size.to_le_bytes());
            d.extend_from_slice(&e);
        };
        sh(0, 0, 0, 0);
        sh(1, 0, names_off, names.len() as u64);
        sh(11, 0x800, sec_off, section.len() as u64);
        d[0x28..0x30].copy_from_slice(&shoff.to_le_bytes());
        d[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes());
        d[0x3c..0x3e].copy_from_slice(&3u16.to_le_bytes());
        d[0x3e..0x40].copy_from_slice(&1u16.to_le_bytes());
        d
    }

    #[test]
    fn finds_paths_in_compressed_sections() {
        let obj = elf_with_compressed(b"\0/work/a/target/debug/build/x/out/include\0", 1);
        assert!(memchr::memmem::find(&obj, b"/work/a/target").is_none());
        let s = scan(&obj);
        assert!(matches!(s, Scan::Haystacks(ref h) if h.len() == 2));
        assert!(contains(&s, b"/work/a/target", false));
        assert!(contains(&s, b"/WORK/A", true));
        assert!(!contains(&s, b"/work/b", false));
    }

    #[test]
    fn zstd_is_opaque() {
        let obj = elf_with_compressed(b"/x", 2);
        assert!(matches!(scan(&obj), Scan::Opaque));
        assert!(contains(&scan(&obj), b"/anything", false));
    }

    #[test]
    fn plain_bytes_and_truncated_elf() {
        assert!(contains(&scan(b"abc/home/x/y"), b"/home/x", false));
        assert!(!contains(&scan(b"abc"), b"/home/x", false));
        assert!(matches!(scan(b"\x7fELF\x02\x01"), Scan::Opaque));
    }
}
