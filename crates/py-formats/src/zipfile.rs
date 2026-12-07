//! `zipfile.ZipFile` of CPython 3.13 over bytes: the end of central
//! directory record (also after a comment or before appended data), the central directory,
//! `namelist()`, `infolist()` sizes and `read(name)` of stored and deflated members with their
//! CRC-32. Errors keep the original's classes and texts (`BadZipFile`, `NotImplementedError`,
//! `RuntimeError` for an encrypted member, zlib's `error`, `EOFError`, `UnicodeDecodeError`).
//! Not reproduced: ZIP64 records and extra fields, the Info-ZIP Unicode path field, and bzip2
//! and LZMA members (`NotImplementedError` here, decompressed by CPython).

use flate2::{Decompress, FlushDecompress, Status};

use py_value::PyError as Error;

const END: &[u8; 4] = b"PK\x05\x06";
const CENTRAL: &[u8; 4] = b"PK\x01\x02";
const LOCAL: &[u8; 4] = b"PK\x03\x04";
const MAX_EXTRACT_VERSION: u8 = 63;

fn bad(message: &str) -> Error {
    Error::new("BadZipFile", message)
}

fn u16_at(b: &[u8], i: usize) -> usize {
    usize::from(u16::from_le_bytes([b[i], b[i + 1]]))
}

fn u32_at(b: &[u8], i: usize) -> u64 {
    u64::from(u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]))
}

/// One `ZipInfo`.
pub struct Info {
    pub name: String,
    orig_name: String,
    flags: usize,
    method: usize,
    crc: u64,
    compress_size: u64,
    pub file_size: u64,
    header_offset: u64,
}

pub struct Archive<'a> {
    data: &'a [u8],
    pub infos: Vec<Info>,
}

/// `bytes.decode("cp437")`.
fn cp437(bytes: &[u8]) -> String {
    const HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";
    let high: Vec<char> = HIGH.chars().collect();
    bytes
        .iter()
        .map(|&b| match b {
            0..0x80 => char::from(b),
            _ => high[usize::from(b - 0x80)],
        })
        .collect()
}

fn file_name(raw: &[u8], flags: usize) -> Result<String, Error> {
    if flags & 0x800 != 0 {
        crate::utf8(raw)
    } else {
        Ok(cp437(raw))
    }
}

/// `_EndRecData`: the record and where it starts.
fn end_record(data: &[u8]) -> Option<(&[u8], usize)> {
    if data.len() < 22 {
        return None;
    }
    let tail = &data[data.len() - 22..];
    if tail.starts_with(END) && tail.ends_with(&[0, 0]) {
        return Some((tail, data.len() - 22));
    }
    let from = data.len().saturating_sub((1 << 16) + 22);
    let window = &data[from..];
    let start = window.windows(4).rposition(|w| w == END)?;
    let record = window.get(start..start + 22)?;
    Some((record, from + start))
}

/// `ZipFile(io.BytesIO(data))`.
pub fn open(data: &[u8]) -> Result<Archive<'_>, Error> {
    let (record, location) = end_record(data).ok_or_else(|| bad("File is not a zip file"))?;
    let size_cd = u32_at(record, 12);
    let offset_cd = u32_at(record, 16);
    let concat = i128::from(location as u64) - i128::from(size_cd) - i128::from(offset_cd);
    if concat < 0 {
        return Err(bad("Bad offset for central directory"));
    }
    let start = usize::try_from(i128::from(offset_cd) + concat).unwrap_or(usize::MAX);
    let end = start.saturating_add(usize::try_from(size_cd).unwrap_or(usize::MAX));
    let dir = data.get(start..end.min(data.len())).unwrap_or_default();
    let mut infos = Vec::new();
    let mut at = 0usize;
    while (at as u64) < size_cd {
        let Some(head) = dir.get(at..at + 46) else {
            return Err(bad("Truncated central directory"));
        };
        if !head.starts_with(CENTRAL) {
            return Err(bad("Bad magic number for central directory"));
        }
        let (name_len, extra_len, comment_len) =
            (u16_at(head, 28), u16_at(head, 30), u16_at(head, 32));
        let raw_name = dir
            .get(at + 46..at + 46 + name_len)
            .unwrap_or_else(|| &dir[(at + 46).min(dir.len())..]);
        let flags = u16_at(head, 8);
        let mut name = file_name(raw_name, flags)?;
        if let Some(nul) = name.find('\0') {
            name.truncate(nul);
        }
        let orig_name = name.clone();
        if cfg!(windows) {
            name = name.replace('\\', "/");
        }
        if head[6] > MAX_EXTRACT_VERSION {
            return Err(Error::new(
                "NotImplementedError",
                format!("zip file version {:.1}", f64::from(head[6]) / 10.0),
            ));
        }
        let extra_at = at + 46 + name_len;
        let mut extra = dir
            .get(extra_at..extra_at + extra_len)
            .unwrap_or_else(|| &dir[extra_at.min(dir.len())..]);
        while extra.len() >= 4 {
            let (tp, ln) = (u16_at(extra, 0), u16_at(extra, 2));
            if ln + 4 > extra.len() {
                return Err(bad(&format!("Corrupt extra field {tp:04x} (size={ln})")));
            }
            extra = &extra[ln + 4..];
        }
        if infos.len() >= 65_536 {
            return Err(bad("Too many entries in central directory"));
        }
        infos.push(Info {
            name,
            orig_name,
            flags,
            method: u16_at(head, 10),
            crc: u32_at(head, 16),
            compress_size: u32_at(head, 20),
            file_size: u32_at(head, 24),
            header_offset: u64::try_from(i128::from(u32_at(head, 42)) + concat).unwrap_or(u64::MAX),
        });
        at += 46 + name_len + extra_len + comment_len;
    }
    Ok(Archive { data, infos })
}

impl Archive<'_> {
    /// `namelist()`.
    pub fn names(&self) -> Vec<&str> {
        self.infos.iter().map(|i| i.name.as_str()).collect()
    }

    /// `read(name)` of a listed name (the last entry of that name, as `NameToInfo` keeps it).
    pub fn read(&self, name: &str) -> Result<Vec<u8>, Error> {
        self.read_bounded(name, usize::MAX)
    }

    /// [`Archive::read`] capped at `max_bytes` of uncompressed output so a spoofed or oversized
    /// DEFLATE stream cannot exhaust memory before `file_size` truncation.
    pub fn read_bounded(&self, name: &str, max_bytes: usize) -> Result<Vec<u8>, Error> {
        let Some(info) = self.infos.iter().rev().find(|i| i.name == name) else {
            return Err(Error::new(
                "KeyError",
                format!(
                    "\"There is no item named {} in the archive\"",
                    py_text::repr(name)
                ),
            ));
        };
        let at = usize::try_from(info.header_offset).unwrap_or(usize::MAX);
        let Some(head) = self.data.get(at..at.saturating_add(30)) else {
            return Err(bad("Truncated file header"));
        };
        if !head.starts_with(LOCAL) {
            return Err(bad("Bad magic number for file header"));
        }
        let (name_len, extra_len) = (u16_at(head, 26), u16_at(head, 28));
        let raw = self
            .data
            .get(at + 30..(at + 30 + name_len).min(self.data.len()))
            .unwrap_or_default();
        if info.flags & 0x20 != 0 {
            return Err(Error::new(
                "NotImplementedError",
                "compressed patched data (flag bit 5)",
            ));
        }
        if info.flags & 0x40 != 0 {
            return Err(Error::new(
                "NotImplementedError",
                "strong encryption (flag bit 6)",
            ));
        }
        let local_name = file_name(raw, u16_at(head, 6))?;
        if local_name != info.orig_name {
            return Err(bad(&format!(
                "File name in directory {} and header {} differ.",
                py_text::repr(&info.orig_name),
                bytes_repr(raw)
            )));
        }
        if info.flags & 0x1 != 0 {
            return Err(Error::new(
                "RuntimeError",
                format!(
                    "File {} is encrypted, password required for extraction",
                    py_text::repr(name)
                ),
            ));
        }
        if !matches!(info.method, 0 | 8) {
            return Err(Error::new(
                "NotImplementedError",
                "That compression method is not supported",
            ));
        }
        let start = (at + 30 + name_len + extra_len).min(self.data.len());
        let want = usize::try_from(info.compress_size).unwrap_or(usize::MAX);
        let body = &self.data[start..start.saturating_add(want).min(self.data.len())];
        let file_limit = usize::try_from(info.file_size).unwrap_or(usize::MAX);
        let limit = file_limit.min(max_bytes);
        let out = if info.method == 0 {
            if body.len() < want {
                return Err(Error::new("EOFError", ""));
            }
            let actual = body.len().min(file_limit);
            if actual > max_bytes {
                return Err(Error::new("ValueError", "ZIP entry exceeds maximum size"));
            }
            body[..actual].to_vec()
        } else {
            let mut inflate = Decompress::new(false);
            let mut out = Vec::new();
            loop {
                if out.len() >= file_limit {
                    break;
                }
                if out.len() >= max_bytes {
                    let mut probe = Vec::new();
                    probe.reserve_exact(1);
                    let at_in = usize::try_from(inflate.total_in())
                        .unwrap_or(usize::MAX)
                        .min(body.len());
                    let status = inflate
                        .decompress_vec(&body[at_in..], &mut probe, FlushDecompress::None)
                        .map_err(|e| {
                            Error::new(
                                "error",
                                format!(
                                    "Error -3 while decompressing data: {}",
                                    inflate_message(&e)
                                ),
                            )
                        })?;
                    if !probe.is_empty() {
                        return Err(Error::new("ValueError", "ZIP entry exceeds maximum size"));
                    }
                    if status != Status::StreamEnd && body.len() < want {
                        return Err(Error::new("EOFError", ""));
                    }
                    break;
                }
                let step = (limit - out.len()).min(64 * 1024);
                out.reserve_exact(step);
                let before = inflate.total_in();
                let before_out = out.len();
                let at_in = usize::try_from(before)
                    .unwrap_or(usize::MAX)
                    .min(body.len());
                let status = inflate
                    .decompress_vec(&body[at_in..], &mut out, FlushDecompress::None)
                    .map_err(|e| {
                        Error::new(
                            "error",
                            format!("Error -3 while decompressing data: {}", inflate_message(&e)),
                        )
                    })?;
                if status == Status::StreamEnd {
                    break;
                }
                if inflate.total_in() == before && out.len() == before_out {
                    if body.len() < want {
                        return Err(Error::new("EOFError", ""));
                    }
                    break;
                }
            }
            out
        };
        let mut out = out;
        // ZipExtFile reads at most file_size bytes; the CRC is of what it read.
        out.truncate(usize::try_from(info.file_size).unwrap_or(usize::MAX));
        if u64::from(crc32fast::hash(&out)) != info.crc {
            return Err(bad(&format!("Bad CRC-32 for file {}", py_text::repr(name))));
        }
        Ok(out)
    }
}

fn inflate_message(e: &flate2::DecompressError) -> String {
    e.message()
        .unwrap_or("invalid stored block lengths")
        .to_string()
}

/// `repr(bytes)`.
fn bytes_repr(raw: &[u8]) -> String {
    let mut out = String::from("b'");
    for &b in raw {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'\'' => out.push_str("\\'"),
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            0x20..0x7f => out.push(char::from(b)),
            _ => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    out.push('\'');
    out
}
