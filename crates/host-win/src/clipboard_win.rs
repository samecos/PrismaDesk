//! Real Win32 OS Clipboard Synchronization Engine (`WinClipboardManager`):
//! - `CF_UNICODETEXT` <-> `ClipboardPayload::PlainText(String)` (UTF-16LE + NUL, CRLF/LF preserved)
//! - Registered `"HTML Format"` (`CF_HTML`) <-> `ClipboardPayload::Html(String)`
//! - Registered `"PNG"` format AND `CF_DIB` (32-bit / 24-bit BMP DIB <-> pure-Rust RFC-compliant
//!   PNG encoder/decoder using `crc32fast` + Adler-32 + RFC 1951 DEFLATE) <-> `ClipboardPayload::ImagePng(Vec<u8>)`
//! - Short retry backoff on `OpenClipboard(None)` when another process briefly holds the clipboard lock
//! - `GetClipboardSequenceNumber()` + `last_written_seq` + SHA-256 content digest echo-suppression so
//!   writing remote clipboard data to the local OS clipboard NEVER triggers an echo-back loop!

use crc32fast::Hasher as Crc32Hasher;
use prismadesk_proto::{ClipboardFormatKind, ClipboardPayload};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Maximum clipboard payload size synchronized automatically (16 MiB).
pub const MAX_CLIPBOARD_SYNC_BYTES: usize = 16 * 1024 * 1024;

const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

#[derive(Debug, Error)]
pub enum ClipboardError {
    #[error("Win32 OpenClipboard failed after retries (clipboard locked by another process)")]
    OpenBusy,
    #[error("clipboard payload exceeds {MAX_CLIPBOARD_SYNC_BYTES} byte safety limit ({0} bytes)")]
    PayloadTooLarge(usize),
    #[error("invalid PNG/DIB image data: {0}")]
    InvalidImage(String),
    #[error("Win32 clipboard API error: {0}")]
    Platform(String),
}

/// Snapshot emitted when the local user copies new data onto the host OS clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardChange {
    pub sequence: u64,
    pub formats: Vec<ClipboardFormatKind>,
    pub byte_len: u64,
    pub payload: ClipboardPayload,
}

/// Computes a domain-separated SHA-256 digest of a `ClipboardPayload` for echo-loop suppression.
pub fn hash_clipboard_payload(payload: &ClipboardPayload) -> [u8; 32] {
    let mut hasher = Sha256::new();
    match payload {
        ClipboardPayload::PlainText(s) => {
            hasher.update([0x01]);
            hasher.update(s.as_bytes());
        }
        ClipboardPayload::Html(h) => {
            hasher.update([0x02]);
            hasher.update(h.as_bytes());
        }
        ClipboardPayload::ImagePng(png) => {
            hasher.update([0x03]);
            hasher.update(png);
        }
        ClipboardPayload::FileDropOffer { transfer_id, files } => {
            hasher.update([0x04]);
            hasher.update(transfer_id.to_be_bytes());
            for f in files {
                hasher.update(f.relative_path.as_bytes());
                hasher.update(f.size_bytes.to_be_bytes());
            }
        }
    }
    hasher.finalize().into()
}

pub fn clipboard_payload_byte_len(payload: &ClipboardPayload) -> usize {
    match payload {
        ClipboardPayload::PlainText(s) => s.len(),
        ClipboardPayload::Html(h) => h.len(),
        ClipboardPayload::ImagePng(b) => b.len(),
        ClipboardPayload::FileDropOffer { files, .. } => {
            files.iter().map(|f| f.relative_path.len() + 8).sum()
        }
    }
}

// ============================================================================
// Windows `"HTML Format"` (`CF_HTML`) Envelope Codec
// ============================================================================

/// Wraps an HTML fragment in a standard Win32 `CF_HTML` (`"HTML Format"`) UTF-8 header + NUL byte
/// so browsers, Office, and rich editors on Windows paste formatted HTML natively.
pub fn wrap_cf_html_fragment(html: &str) -> Vec<u8> {
    if html.starts_with("Version:") && html.contains("StartHTML:") {
        let mut out = html.as_bytes().to_vec();
        if !out.ends_with(&[0]) {
            out.push(0);
        }
        return out;
    }

    const HEADER_TEMPLATE: &str = "Version:0.9\r\nStartHTML:0000000000\r\nEndHTML:0000000000\r\nStartFragment:0000000000\r\nEndFragment:0000000000\r\n";
    const PREFIX: &str = "<html><body><!--StartFragment-->";
    const SUFFIX: &str = "<!--EndFragment--></body></html>";

    let start_html = HEADER_TEMPLATE.len();
    let start_fragment = start_html + PREFIX.len();
    let end_fragment = start_fragment + html.len();
    let end_html = end_fragment + SUFFIX.len();

    let formatted = format!(
        "Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_fragment:010}\r\nEndFragment:{end_fragment:010}\r\n{PREFIX}{html}{SUFFIX}\0"
    );
    formatted.into_bytes()
}

/// Extracts the inner HTML fragment from a Win32 `"HTML Format"` (`CF_HTML`) buffer.
pub fn unwrap_cf_html_fragment(raw: &[u8]) -> String {
    let trimmed = match raw.iter().position(|&b| b == 0) {
        Some(nul) => &raw[..nul],
        None => raw,
    };
    let text = String::from_utf8_lossy(trimmed);

    let parse_tag = |tag: &str| -> Option<usize> {
        let pos = text.find(tag)?;
        let rest = &text[pos + tag.len()..];
        let end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        rest[..end].parse::<usize>().ok()
    };

    if let (Some(sf), Some(ef)) = (parse_tag("StartFragment:"), parse_tag("EndFragment:"))
        && sf <= ef
        && ef <= trimmed.len()
        && let Ok(frag) = std::str::from_utf8(&trimmed[sf..ef])
    {
        return frag.to_string();
    }

    if let Some(s) = text.find("<!--StartFragment-->") {
        let content_start = s + "<!--StartFragment-->".len();
        if let Some(rel_end) = text[content_start..].find("<!--EndFragment-->") {
            return text[content_start..content_start + rel_end].to_string();
        }
    }

    text.into_owned()
}

// ============================================================================
// Pure-Rust PNG <-> RGBA8 <-> Win32 `CF_DIB` Codec (Zero Extra Dependencies)
// ============================================================================

fn adler32(data: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65_521;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for chunk in data.chunks(5550) {
        for &byte in chunk {
            a += byte as u32;
            b += a;
        }
        a %= MOD_ADLER;
        b %= MOD_ADLER;
    }
    (b << 16) | a
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let mut crc = Crc32Hasher::new();
    crc.update(chunk_type);
    crc.update(data);
    out.extend_from_slice(&crc.finalize().to_be_bytes());
}

/// Encodes top-down 8-bit RGBA pixels (`width * height * 4` bytes) into a standard-compliant PNG
/// using stored zlib/DEFLATE blocks (`CMF=0x78, FLG=0x01`), Adler-32, and `crc32fast` chunk CRCs.
pub fn encode_rgba_to_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, ClipboardError> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| ClipboardError::InvalidImage("RGBA dimensions overflow".into()))?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err(ClipboardError::InvalidImage(format!(
            "expected {expected} RGBA bytes for {width}x{height}, got {}",
            rgba.len()
        )));
    }

    let row_bytes = (width as usize) * 4;
    let mut raw_scanlines = Vec::with_capacity((row_bytes + 1) * (height as usize));
    for row in 0..(height as usize) {
        raw_scanlines.push(0u8); // Filter type 0 (None)
        let start = row * row_bytes;
        raw_scanlines.extend_from_slice(&rgba[start..start + row_bytes]);
    }

    // Zlib stream: 2-byte header (0x78, 0x01) + stored DEFLATE blocks (max 65535 bytes each) + Adler-32
    let num_blocks = raw_scanlines.len().div_ceil(65_535).max(1);
    let mut zlib = Vec::with_capacity(2 + raw_scanlines.len() + num_blocks * 5 + 4);
    zlib.extend_from_slice(&[0x78, 0x01]);

    if raw_scanlines.is_empty() {
        zlib.extend_from_slice(&[0x01, 0x00, 0x00, 0xFF, 0xFF]);
    } else {
        let chunks: Vec<&[u8]> = raw_scanlines.chunks(65_535).collect();
        for (idx, chunk) in chunks.iter().enumerate() {
            let bfinal = u8::from(idx + 1 == chunks.len());
            let len = chunk.len() as u16;
            let nlen = !len;
            zlib.push(bfinal); // BFINAL | (BTYPE=00 << 1)
            zlib.extend_from_slice(&len.to_le_bytes());
            zlib.extend_from_slice(&nlen.to_le_bytes());
            zlib.extend_from_slice(chunk);
        }
    }
    zlib.extend_from_slice(&adler32(&raw_scanlines).to_be_bytes());

    let mut png = Vec::with_capacity(64 + zlib.len());
    png.extend_from_slice(&PNG_SIGNATURE);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth = 8
    ihdr[9] = 6; // color type = 6 (RGBA)
    ihdr[10] = 0; // compression = deflate
    ihdr[11] = 0; // filter = adaptive
    ihdr[12] = 0; // interlace = none
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &zlib);
    write_png_chunk(&mut png, b"IEND", &[]);
    Ok(png)
}

/// Minimal RFC 1951 DEFLATE decompressor (supports stored `BTYPE=00`, fixed Huffman `BTYPE=01`,
/// and dynamic Huffman `BTYPE=10`) for decoding PNG `IDAT` streams into `CF_DIB`.
struct BitReader<'a> {
    data: &'a [u8],
    byte_pos: usize,
    bit_buf: u64,
    bit_cnt: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte_pos: 0,
            bit_buf: 0,
            bit_cnt: 0,
        }
    }

    fn ensure_bits(&mut self, n: u32) {
        while self.bit_cnt < n && self.byte_pos < self.data.len() {
            self.bit_buf |= (self.data[self.byte_pos] as u64) << self.bit_cnt;
            self.byte_pos += 1;
            self.bit_cnt += 8;
        }
    }

    fn read_bits(&mut self, n: u32) -> Option<u32> {
        if n == 0 {
            return Some(0);
        }
        self.ensure_bits(n);
        if self.bit_cnt < n {
            return None;
        }
        let val = (self.bit_buf & ((1u64 << n) - 1)) as u32;
        self.bit_buf >>= n;
        self.bit_cnt -= n;
        Some(val)
    }

    fn align_to_byte(&mut self) {
        let drop_bits = self.bit_cnt % 8;
        self.bit_buf >>= drop_bits;
        self.bit_cnt -= drop_bits;
    }

    fn read_u16_le(&mut self) -> Option<u16> {
        let lo = self.read_bits(8)? as u16;
        let hi = self.read_bits(8)? as u16;
        Some(lo | (hi << 8))
    }
}

struct HuffmanTable {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl HuffmanTable {
    fn build(lengths: &[u8]) -> Option<Self> {
        let mut counts = [0u16; 16];
        let mut total = 0usize;
        for &len in lengths {
            if len as usize >= 16 {
                return None;
            }
            if len > 0 {
                counts[len as usize] += 1;
                total += 1;
            }
        }
        let mut offsets = [0usize; 16];
        let mut sum = 0usize;
        for bits in 1..16 {
            offsets[bits] = sum;
            sum += counts[bits] as usize;
        }
        let mut symbols = vec![0u16; total];
        for (sym, &len) in lengths.iter().enumerate() {
            if len > 0 {
                let idx = offsets[len as usize];
                symbols[idx] = sym as u16;
                offsets[len as usize] += 1;
            }
        }
        Some(Self { counts, symbols })
    }

    fn decode(&self, br: &mut BitReader<'_>) -> Option<u16> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0usize;
        for bits in 1..16 {
            let bit = br.read_bits(1)? as i32;
            code = (code << 1) | bit;
            let count = self.counts[bits] as i32;
            if code - count < first {
                let sym_idx = index + (code - first) as usize;
                return self.symbols.get(sym_idx).copied();
            }
            index += count as usize;
            first = (first + count) << 1;
        }
        None
    }
}

fn inflate_zlib(zlib: &[u8], max_out: usize) -> Option<Vec<u8>> {
    if zlib.len() < 6 {
        return None;
    }
    let cmf = zlib[0];
    let flg = zlib[1];
    if (cmf & 0x0F) != 8 || !(cmf as u16 * 256 + flg as u16).is_multiple_of(31) {
        return None;
    }
    let fdict = (flg & 0x20) != 0;
    let start = if fdict { 6 } else { 2 };
    if zlib.len() < start + 4 {
        return None;
    }
    let deflate_slice = &zlib[start..zlib.len() - 4];

    const LEN_BASE: [u16; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];
    const LEN_EXTRA: [u8; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    const DIST_BASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
        2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DIST_EXTRA: [u8; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
        13, 13,
    ];
    const CL_ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];

    let mut br = BitReader::new(deflate_slice);
    let mut out = Vec::new();

    loop {
        let bfinal = br.read_bits(1)?;
        let btype = br.read_bits(2)?;
        match btype {
            0 => {
                br.align_to_byte();
                let len = br.read_u16_le()?;
                let nlen = br.read_u16_le()?;
                if len != !nlen || out.len() + (len as usize) > max_out {
                    return None;
                }
                for _ in 0..len {
                    out.push(br.read_bits(8)? as u8);
                }
            }
            1 | 2 => {
                let (lit_table, dist_table) = if btype == 1 {
                    let mut lit_lens = [0u8; 288];
                    lit_lens[0..144].fill(8);
                    lit_lens[144..256].fill(9);
                    lit_lens[256..280].fill(7);
                    lit_lens[280..288].fill(8);
                    let dist_lens = [5u8; 32];
                    (
                        HuffmanTable::build(&lit_lens)?,
                        HuffmanTable::build(&dist_lens)?,
                    )
                } else {
                    let hlit = br.read_bits(5)? as usize + 257;
                    let hdist = br.read_bits(5)? as usize + 1;
                    let hclen = br.read_bits(4)? as usize + 4;
                    let mut cl_lens = [0u8; 19];
                    for &idx in CL_ORDER.iter().take(hclen) {
                        cl_lens[idx] = br.read_bits(3)? as u8;
                    }
                    let cl_table = HuffmanTable::build(&cl_lens)?;
                    let mut all_lens = Vec::with_capacity(hlit + hdist);
                    while all_lens.len() < hlit + hdist {
                        let sym = cl_table.decode(&mut br)?;
                        match sym {
                            0..=15 => all_lens.push(sym as u8),
                            16 => {
                                let prev = *all_lens.last()?;
                                let rep = br.read_bits(2)? as usize + 3;
                                all_lens.extend(std::iter::repeat_n(prev, rep));
                            }
                            17 => {
                                let rep = br.read_bits(3)? as usize + 3;
                                all_lens.extend(std::iter::repeat_n(0u8, rep));
                            }
                            18 => {
                                let rep = br.read_bits(7)? as usize + 11;
                                all_lens.extend(std::iter::repeat_n(0u8, rep));
                            }
                            _ => return None,
                        }
                    }
                    if all_lens.len() != hlit + hdist {
                        return None;
                    }
                    (
                        HuffmanTable::build(&all_lens[..hlit])?,
                        HuffmanTable::build(&all_lens[hlit..])?,
                    )
                };

                loop {
                    let sym = lit_table.decode(&mut br)?;
                    if sym < 256 {
                        if out.len() >= max_out {
                            return None;
                        }
                        out.push(sym as u8);
                    } else if sym == 256 {
                        break;
                    } else {
                        let l_idx = (sym - 257) as usize;
                        if l_idx >= LEN_BASE.len() {
                            return None;
                        }
                        let length = LEN_BASE[l_idx] as usize
                            + br.read_bits(LEN_EXTRA[l_idx] as u32)? as usize;
                        let d_sym = dist_table.decode(&mut br)? as usize;
                        if d_sym >= DIST_BASE.len() {
                            return None;
                        }
                        let dist = DIST_BASE[d_sym] as usize
                            + br.read_bits(DIST_EXTRA[d_sym] as u32)? as usize;
                        if dist == 0 || dist > out.len() || out.len() + length > max_out {
                            return None;
                        }
                        for _ in 0..length {
                            let b = out[out.len() - dist];
                            out.push(b);
                        }
                    }
                }
            }
            _ => return None,
        }
        if bfinal == 1 {
            break;
        }
    }

    let expected_adler = u32::from_be_bytes(zlib[zlib.len() - 4..].try_into().ok()?);
    if adler32(&out) != expected_adler {
        return None;
    }
    Some(out)
}

fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let p = a as i32 + b as i32 - c as i32;
    let pa = (p - a as i32).abs();
    let pb = (p - b as i32).abs();
    let pc = (p - c as i32).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// Decodes an 8-bit non-interlaced RGBA (`color_type == 6`), RGB (`2`), GrayA (`4`), or Gray (`0`)
/// PNG into top-down RGBA8 (`(width, height, rgba_bytes)`).
pub fn decode_png_to_rgba(png: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if png.len() < 33 || png[..8] != PNG_SIGNATURE {
        return None;
    }
    let mut pos = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut color_type = 0u8;
    let mut saw_ihdr = false;
    let mut idat = Vec::new();

    while pos + 12 <= png.len() {
        let len = u32::from_be_bytes(png[pos..pos + 4].try_into().ok()?) as usize;
        let ctype = &png[pos + 4..pos + 8];
        if pos + 12 + len > png.len() {
            return None;
        }
        let data = &png[pos + 8..pos + 8 + len];
        match ctype {
            b"IHDR" => {
                if len != 13 {
                    return None;
                }
                width = u32::from_be_bytes(data[0..4].try_into().ok()?);
                height = u32::from_be_bytes(data[4..8].try_into().ok()?);
                let bit_depth = data[8];
                color_type = data[9];
                let compression = data[10];
                let filter = data[11];
                let interlace = data[12];
                if width == 0
                    || height == 0
                    || bit_depth != 8
                    || compression != 0
                    || filter != 0
                    || interlace != 0
                {
                    return None;
                }
                saw_ihdr = true;
            }
            b"IDAT" => idat.extend_from_slice(data),
            b"IEND" => break,
            _ => {}
        }
        pos += 12 + len;
    }

    if !saw_ihdr || idat.is_empty() {
        return None;
    }
    let bpp: usize = match color_type {
        6 => 4,
        2 => 3,
        4 => 2,
        0 => 1,
        _ => return None,
    };
    let stride = (width as usize).checked_mul(bpp)?;
    let expected_raw = (stride + 1).checked_mul(height as usize)?;
    if expected_raw > MAX_CLIPBOARD_SYNC_BYTES * 4 {
        return None;
    }
    let raw = inflate_zlib(&idat, expected_raw)?;
    if raw.len() != expected_raw {
        return None;
    }

    let mut prev_row = vec![0u8; stride];
    let mut curr_row = vec![0u8; stride];
    let mut rgba = Vec::with_capacity((width as usize) * (height as usize) * 4);

    for y in 0..(height as usize) {
        let row_offset = y * (stride + 1);
        let filter = raw[row_offset];
        let src = &raw[row_offset + 1..row_offset + 1 + stride];
        for i in 0..stride {
            let left = if i >= bpp { curr_row[i - bpp] } else { 0 };
            let up = prev_row[i];
            let up_left = if i >= bpp { prev_row[i - bpp] } else { 0 };
            curr_row[i] = match filter {
                0 => src[i],
                1 => src[i].wrapping_add(left),
                2 => src[i].wrapping_add(up),
                3 => src[i].wrapping_add(((left as u16 + up as u16) / 2) as u8),
                4 => src[i].wrapping_add(paeth_predictor(left, up, up_left)),
                _ => return None,
            };
        }
        match color_type {
            6 => rgba.extend_from_slice(&curr_row),
            2 => {
                for px in curr_row.chunks_exact(3) {
                    rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
            }
            4 => {
                for px in curr_row.chunks_exact(2) {
                    rgba.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
                }
            }
            0 => {
                for &g in &curr_row {
                    rgba.extend_from_slice(&[g, g, g, 255]);
                }
            }
            _ => return None,
        }
        std::mem::swap(&mut prev_row, &mut curr_row);
    }

    Some((width, height, rgba))
}

/// Converts top-down RGBA8 pixels into a Win32 `CF_DIB` buffer (40-byte `BITMAPINFOHEADER` +
/// bottom-up 32-bit BGRA rows).
pub fn rgba_to_cf_dib(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let px_bytes = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    if width == 0 || height == 0 || rgba.len() != px_bytes {
        return None;
    }
    let mut dib = Vec::with_capacity(40 + px_bytes);
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize = 40
    dib.extend_from_slice(&(width as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&(height as i32).to_le_bytes()); // biHeight (positive = bottom-up)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes = 1
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount = 32
    dib.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB (0)
    dib.extend_from_slice(&(px_bytes as u32).to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&3780i32.to_le_bytes()); // biXPelsPerMeter (~96 DPI)
    dib.extend_from_slice(&3780i32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    let row_bytes = (width as usize) * 4;
    for y in (0..(height as usize)).rev() {
        let row = &rgba[y * row_bytes..(y + 1) * row_bytes];
        for px in row.chunks_exact(4) {
            // RGBA -> BGRA
            dib.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
    }
    Some(dib)
}

/// Converts a Win32 `CF_DIB` buffer (24-bit or 32-bit, bottom-up or top-down, `BI_RGB` or `BI_BITFIELDS`)
/// into top-down RGBA8 pixels.
pub fn cf_dib_to_rgba(dib: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if dib.len() < 40 {
        return None;
    }
    let header_size = u32::from_le_bytes(dib[0..4].try_into().ok()?) as usize;
    if header_size < 40 || header_size > dib.len() {
        return None;
    }
    let raw_w = i32::from_le_bytes(dib[4..8].try_into().ok()?);
    let raw_h = i32::from_le_bytes(dib[8..12].try_into().ok()?);
    let bit_count = u16::from_le_bytes(dib[14..16].try_into().ok()?);
    let compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);

    if raw_w <= 0 || raw_h == 0 || (bit_count != 24 && bit_count != 32) {
        return None;
    }
    // BI_RGB = 0, BI_BITFIELDS = 3
    if compression != 0 && compression != 3 {
        return None;
    }

    let width = raw_w as u32;
    let top_down = raw_h < 0;
    let height = raw_h.unsigned_abs();

    let mut pixel_offset = header_size;
    if header_size == 40 && compression == 3 {
        pixel_offset += 12; // 3 DWORD color masks after standard BITMAPINFOHEADER
    }
    if pixel_offset > dib.len() {
        return None;
    }

    let bpp = (bit_count / 8) as usize;
    // DIB scanlines are padded to 4-byte DWORD boundaries
    let src_stride = ((width as usize) * bpp + 3) & !3;
    let needed = src_stride.checked_mul(height as usize)?;
    if pixel_offset + needed > dib.len() {
        return None;
    }

    let pixels = &dib[pixel_offset..pixel_offset + needed];
    let mut rgba = Vec::with_capacity((width as usize) * (height as usize) * 4);
    let mut any_nonzero_alpha = false;

    for out_y in 0..(height as usize) {
        let src_y = if top_down {
            out_y
        } else {
            (height as usize - 1) - out_y
        };
        let row = &pixels[src_y * src_stride..src_y * src_stride + (width as usize) * bpp];
        if bpp == 4 {
            for px in row.chunks_exact(4) {
                if px[3] != 0 {
                    any_nonzero_alpha = true;
                }
                rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
        } else {
            any_nonzero_alpha = true;
            for px in row.chunks_exact(3) {
                rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }
        }
    }

    // GDI BitBlt 32-bit DIBs frequently leave the 4th byte at 0x00 across the entire image;
    // normalize fully-zero alpha to opaque 0xFF so screenshots aren't invisible.
    if !any_nonzero_alpha {
        for px in rgba.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }

    Some((width, height, rgba))
}

// ============================================================================
// WinClipboardManager
// ============================================================================

/// Stateful Win32 OS clipboard manager with echo-loop suppression and optional `dry_run` isolation.
pub struct WinClipboardManager {
    dry_run: bool,
    last_observed_seq: u32,
    last_written_seq: Option<u32>,
    last_written_hash: Option<[u8; 32]>,
    dry_run_slot: Option<ClipboardPayload>,
    dry_run_seq: u32,
}

impl Default for WinClipboardManager {
    fn default() -> Self {
        Self::new()
    }
}

impl WinClipboardManager {
    pub fn new() -> Self {
        let initial_seq = Self::os_sequence_number();
        Self {
            dry_run: !cfg!(windows),
            // Baseline current OS sequence on startup so connecting doesn't immediately blast
            // pre-existing host clipboard secrets until the user actually copies something new
            // (explicit `ClipboardRequest` can still pull current contents on demand).
            last_observed_seq: initial_seq,
            last_written_seq: None,
            last_written_hash: None,
            dry_run_slot: None,
            dry_run_seq: 0,
        }
    }

    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run || !cfg!(windows);
        self
    }

    pub fn set_dry_run(&mut self, dry_run: bool) {
        self.dry_run = dry_run || !cfg!(windows);
        if !self.dry_run {
            self.last_observed_seq = Self::os_sequence_number();
        }
    }

    pub fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    pub fn last_written_seq(&self) -> Option<u32> {
        self.last_written_seq
    }

    fn os_sequence_number() -> u32 {
        #[cfg(windows)]
        unsafe {
            windows::Win32::System::DataExchange::GetClipboardSequenceNumber()
        }
        #[cfg(not(windows))]
        {
            0
        }
    }

    /// Simulates a local host clipboard copy in `dry_run` mode (for cross-platform unit tests).
    pub fn simulate_local_copy_dry_run(&mut self, payload: ClipboardPayload) {
        self.dry_run_seq = self.dry_run_seq.wrapping_add(1).max(1);
        self.dry_run_slot = Some(payload);
    }

    /// Writes a remote `ClipboardPayload` onto the local Windows OS clipboard and records its
    /// post-write sequence number + SHA-256 content hash so `poll_change()` will never echo it back.
    pub fn write_payload(&mut self, payload: &ClipboardPayload) -> Result<(), ClipboardError> {
        let len = clipboard_payload_byte_len(payload);
        if len > MAX_CLIPBOARD_SYNC_BYTES {
            return Err(ClipboardError::PayloadTooLarge(len));
        }

        let digest = hash_clipboard_payload(payload);

        if self.dry_run {
            self.dry_run_seq = self.dry_run_seq.wrapping_add(1).max(1);
            self.dry_run_slot = Some(payload.clone());
            self.last_observed_seq = self.dry_run_seq;
            self.last_written_seq = Some(self.dry_run_seq);
            self.last_written_hash = Some(digest);
            return Ok(());
        }

        #[cfg(windows)]
        {
            win32_clip::write_os_clipboard(payload)?;
            let seq = Self::os_sequence_number();
            self.last_observed_seq = seq;
            self.last_written_seq = Some(seq);
            self.last_written_hash = Some(digest);
        }

        Ok(())
    }

    /// Reads a specific requested `ClipboardFormatKind` from the current host clipboard.
    pub fn read_format(
        &self,
        format: ClipboardFormatKind,
    ) -> Result<Option<ClipboardPayload>, ClipboardError> {
        if self.dry_run {
            let matched = match (&self.dry_run_slot, format) {
                (Some(ClipboardPayload::PlainText(s)), ClipboardFormatKind::PlainText) => {
                    Some(ClipboardPayload::PlainText(s.clone()))
                }
                (Some(ClipboardPayload::Html(h)), ClipboardFormatKind::Html) => {
                    Some(ClipboardPayload::Html(h.clone()))
                }
                (Some(ClipboardPayload::ImagePng(b)), ClipboardFormatKind::ImagePng) => {
                    Some(ClipboardPayload::ImagePng(b.clone()))
                }
                _ => None,
            };
            return Ok(matched);
        }

        #[cfg(windows)]
        {
            win32_clip::read_os_clipboard_format(format)
        }
        #[cfg(not(windows))]
        {
            let _ = format;
            Ok(None)
        }
    }

    /// Polls `GetClipboardSequenceNumber()` in O(1) and returns `Some(ClipboardChange)` iff the
    /// local OS clipboard changed to new content NOT written by `write_payload`.
    pub fn poll_change(&mut self) -> Option<ClipboardChange> {
        if self.dry_run {
            if self.dry_run_seq == 0 || self.dry_run_seq == self.last_observed_seq {
                return None;
            }
            self.last_observed_seq = self.dry_run_seq;
            if Some(self.dry_run_seq) == self.last_written_seq {
                return None;
            }
            let payload = self.dry_run_slot.clone()?;
            let digest = hash_clipboard_payload(&payload);
            if Some(digest) == self.last_written_hash {
                return None;
            }
            self.last_written_hash = None;
            let fmt = match &payload {
                ClipboardPayload::PlainText(_) => ClipboardFormatKind::PlainText,
                ClipboardPayload::Html(_) => ClipboardFormatKind::Html,
                ClipboardPayload::ImagePng(_) => ClipboardFormatKind::ImagePng,
                ClipboardPayload::FileDropOffer { .. } => return None,
            };
            let byte_len = clipboard_payload_byte_len(&payload) as u64;
            return Some(ClipboardChange {
                sequence: self.dry_run_seq as u64,
                formats: vec![fmt],
                byte_len,
                payload,
            });
        }

        #[cfg(windows)]
        {
            let seq = Self::os_sequence_number();
            if seq == 0 || seq == self.last_observed_seq {
                return None;
            }
            self.last_observed_seq = seq;
            if Some(seq) == self.last_written_seq {
                return None;
            }

            let (formats, payload) = win32_clip::read_os_best_payload().ok()??;
            let byte_len = clipboard_payload_byte_len(&payload);
            if byte_len == 0 || byte_len > MAX_CLIPBOARD_SYNC_BYTES {
                return None;
            }

            let digest = hash_clipboard_payload(&payload);
            if Some(digest) == self.last_written_hash {
                return None;
            }
            // Genuine local clipboard edit: clear previous remote write hash so the user can later
            // re-copy that earlier text locally if they want.
            self.last_written_hash = None;

            Some(ClipboardChange {
                sequence: seq as u64,
                formats,
                byte_len: byte_len as u64,
                payload,
            })
        }

        #[cfg(not(windows))]
        {
            None
        }
    }
}

#[cfg(windows)]
mod win32_clip {
    use std::sync::OnceLock;
    use std::time::Duration;

    use prismadesk_proto::{ClipboardFormatKind, ClipboardPayload};
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable,
        OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
    };
    use windows::core::PCWSTR;

    use super::{
        ClipboardError, MAX_CLIPBOARD_SYNC_BYTES, PNG_SIGNATURE, cf_dib_to_rgba,
        decode_png_to_rgba, encode_rgba_to_png, rgba_to_cf_dib, unwrap_cf_html_fragment,
        wrap_cf_html_fragment,
    };

    const CF_DIB_FMT: u32 = 8;
    const CF_UNICODETEXT_FMT: u32 = 13;

    fn html_clipboard_format() -> u32 {
        static FMT: OnceLock<u32> = OnceLock::new();
        *FMT.get_or_init(|| {
            let wide: Vec<u16> = "HTML Format\0".encode_utf16().collect();
            unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) }
        })
    }

    fn png_clipboard_format() -> u32 {
        static FMT: OnceLock<u32> = OnceLock::new();
        *FMT.get_or_init(|| {
            let wide: Vec<u16> = "PNG\0".encode_utf16().collect();
            unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) }
        })
    }

    struct ClipboardLockGuard;

    impl ClipboardLockGuard {
        fn open_with_backoff() -> Result<Self, ClipboardError> {
            const BACKOFF_MS: [u64; 6] = [1, 2, 4, 8, 15, 25];
            for &wait_ms in &BACKOFF_MS {
                if unsafe { OpenClipboard(None) }.is_ok() {
                    return Ok(Self);
                }
                std::thread::sleep(Duration::from_millis(wait_ms));
            }
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Ok(Self);
            }
            Err(ClipboardError::OpenBusy)
        }
    }

    impl Drop for ClipboardLockGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    fn set_raw_clipboard_bytes(format: u32, bytes: &[u8]) -> Result<(), ClipboardError> {
        if format == 0 {
            return Err(ClipboardError::Platform(
                "invalid clipboard format id 0".into(),
            ));
        }
        unsafe {
            let hglobal = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))
                .map_err(|e| ClipboardError::Platform(format!("GlobalAlloc: {e}")))?;
            let ptr = GlobalLock(hglobal);
            if ptr.is_null() {
                let _ = GlobalFree(Some(hglobal));
                return Err(ClipboardError::Platform("GlobalLock returned null".into()));
            }
            if !bytes.is_empty() {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
            }
            let _ = GlobalUnlock(hglobal);

            if let Err(err) = SetClipboardData(format, Some(HANDLE(hglobal.0))) {
                let _ = GlobalFree(Some(hglobal));
                return Err(ClipboardError::Platform(format!(
                    "SetClipboardData(fmt={format}): {err}"
                )));
            }
        }
        Ok(())
    }

    fn get_raw_clipboard_bytes(format: u32) -> Result<Option<Vec<u8>>, ClipboardError> {
        if format == 0 || unsafe { IsClipboardFormatAvailable(format) }.is_err() {
            return Ok(None);
        }
        unsafe {
            let Ok(handle) = GetClipboardData(format) else {
                return Ok(None);
            };
            if handle.0.is_null() {
                return Ok(None);
            }
            let hglobal = HGLOBAL(handle.0);
            let size = GlobalSize(hglobal);
            if size == 0 {
                return Ok(None);
            }
            if size > MAX_CLIPBOARD_SYNC_BYTES * 4 {
                return Err(ClipboardError::PayloadTooLarge(size));
            }
            let ptr = GlobalLock(hglobal);
            if ptr.is_null() {
                return Ok(None);
            }
            let slice = std::slice::from_raw_parts(ptr as *const u8, size);
            let out = slice.to_vec();
            let _ = GlobalUnlock(hglobal);
            Ok(Some(out))
        }
    }

    pub fn write_os_clipboard(payload: &ClipboardPayload) -> Result<(), ClipboardError> {
        let _guard = ClipboardLockGuard::open_with_backoff()?;
        unsafe {
            EmptyClipboard()
                .map_err(|e| ClipboardError::Platform(format!("EmptyClipboard: {e}")))?;
        }

        match payload {
            ClipboardPayload::PlainText(text) => {
                let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0u16)).collect();
                let raw = unsafe {
                    std::slice::from_raw_parts(utf16.as_ptr() as *const u8, utf16.len() * 2)
                };
                set_raw_clipboard_bytes(CF_UNICODETEXT_FMT, raw)?;
            }
            ClipboardPayload::Html(html) => {
                let cf_html = wrap_cf_html_fragment(html);
                set_raw_clipboard_bytes(html_clipboard_format(), &cf_html)?;
                // Also expose plain UTF-16 fallback so plain-text editors can paste too
                let utf16: Vec<u16> = html.encode_utf16().chain(std::iter::once(0u16)).collect();
                let raw = unsafe {
                    std::slice::from_raw_parts(utf16.as_ptr() as *const u8, utf16.len() * 2)
                };
                let _ = set_raw_clipboard_bytes(CF_UNICODETEXT_FMT, raw);
            }
            ClipboardPayload::ImagePng(png_bytes) => {
                if png_bytes.len() < 8 || png_bytes[..8] != PNG_SIGNATURE {
                    return Err(ClipboardError::InvalidImage(
                        "missing 8-byte PNG signature".into(),
                    ));
                }
                set_raw_clipboard_bytes(png_clipboard_format(), png_bytes)?;
                // Also synthesize CF_DIB so legacy Win32 GDI applications paste seamlessly!
                if let Some((w, h, rgba)) = decode_png_to_rgba(png_bytes)
                    && let Some(dib) = rgba_to_cf_dib(w, h, &rgba)
                {
                    let _ = set_raw_clipboard_bytes(CF_DIB_FMT, &dib);
                }
            }
            ClipboardPayload::FileDropOffer { .. } => {}
        }

        Ok(())
    }

    fn decode_unicode_bytes(raw: &[u8]) -> String {
        let u16_len = raw.len() / 2;
        let mut units = Vec::with_capacity(u16_len);
        for chunk in raw.chunks_exact(2) {
            let ch = u16::from_le_bytes([chunk[0], chunk[1]]);
            if ch == 0 {
                break;
            }
            units.push(ch);
        }
        String::from_utf16_lossy(&units)
    }

    fn read_locked_format(
        format: ClipboardFormatKind,
    ) -> Result<Option<ClipboardPayload>, ClipboardError> {
        match format {
            ClipboardFormatKind::PlainText => {
                let Some(raw) = get_raw_clipboard_bytes(CF_UNICODETEXT_FMT)? else {
                    return Ok(None);
                };
                let s = decode_unicode_bytes(&raw);
                if s.len() > MAX_CLIPBOARD_SYNC_BYTES {
                    return Err(ClipboardError::PayloadTooLarge(s.len()));
                }
                Ok(Some(ClipboardPayload::PlainText(s)))
            }
            ClipboardFormatKind::Html => {
                let Some(raw) = get_raw_clipboard_bytes(html_clipboard_format())? else {
                    return Ok(None);
                };
                let frag = unwrap_cf_html_fragment(&raw);
                if frag.len() > MAX_CLIPBOARD_SYNC_BYTES {
                    return Err(ClipboardError::PayloadTooLarge(frag.len()));
                }
                Ok(Some(ClipboardPayload::Html(frag)))
            }
            ClipboardFormatKind::ImagePng => {
                if let Some(mut raw_png) = get_raw_clipboard_bytes(png_clipboard_format())?
                    && raw_png.len() >= 8
                    && raw_png[..8] == PNG_SIGNATURE
                {
                    // Trim any trailing GlobalAlloc zero-padding past IEND chunk
                    if let Some(iend_end) = find_png_iend_end(&raw_png) {
                        raw_png.truncate(iend_end);
                    }
                    if raw_png.len() > MAX_CLIPBOARD_SYNC_BYTES {
                        return Err(ClipboardError::PayloadTooLarge(raw_png.len()));
                    }
                    return Ok(Some(ClipboardPayload::ImagePng(raw_png)));
                }
                if let Some(raw_dib) = get_raw_clipboard_bytes(CF_DIB_FMT)?
                    && let Some((w, h, rgba)) = cf_dib_to_rgba(&raw_dib)
                {
                    let png = encode_rgba_to_png(w, h, &rgba)?;
                    if png.len() > MAX_CLIPBOARD_SYNC_BYTES {
                        return Err(ClipboardError::PayloadTooLarge(png.len()));
                    }
                    return Ok(Some(ClipboardPayload::ImagePng(png)));
                }
                Ok(None)
            }
        }
    }

    fn find_png_iend_end(png: &[u8]) -> Option<usize> {
        if png.len() < 8 || png[..8] != PNG_SIGNATURE {
            return None;
        }
        let mut pos = 8usize;
        while pos + 12 <= png.len() {
            let len = u32::from_be_bytes(png[pos..pos + 4].try_into().ok()?) as usize;
            let ctype = &png[pos + 4..pos + 8];
            let next = pos.checked_add(12)?.checked_add(len)?;
            if next > png.len() {
                return None;
            }
            if ctype == b"IEND" {
                return Some(next);
            }
            pos = next;
        }
        None
    }

    pub fn read_os_clipboard_format(
        format: ClipboardFormatKind,
    ) -> Result<Option<ClipboardPayload>, ClipboardError> {
        let _guard = ClipboardLockGuard::open_with_backoff()?;
        read_locked_format(format)
    }

    pub fn read_os_best_payload()
    -> Result<Option<(Vec<ClipboardFormatKind>, ClipboardPayload)>, ClipboardError> {
        let _guard = ClipboardLockGuard::open_with_backoff()?;
        let mut formats = Vec::new();
        let has_png = unsafe { IsClipboardFormatAvailable(png_clipboard_format()) }.is_ok()
            || unsafe { IsClipboardFormatAvailable(CF_DIB_FMT) }.is_ok();
        let has_html = unsafe { IsClipboardFormatAvailable(html_clipboard_format()) }.is_ok();
        let has_text = unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT_FMT) }.is_ok();

        if has_text {
            formats.push(ClipboardFormatKind::PlainText);
        }
        if has_html {
            formats.push(ClipboardFormatKind::Html);
        }
        if has_png {
            formats.push(ClipboardFormatKind::ImagePng);
        }
        if formats.is_empty() {
            return Ok(None);
        }

        // Prefer ImagePng if present (screenshots / copied images don't set CF_UNICODETEXT),
        // otherwise PlainText (universal across remote clients; client can request Html via ClipboardRequest).
        if has_png
            && !has_text
            && let Ok(Some(img)) = read_locked_format(ClipboardFormatKind::ImagePng)
        {
            return Ok(Some((formats, img)));
        }
        if has_text && let Ok(Some(txt)) = read_locked_format(ClipboardFormatKind::PlainText) {
            return Ok(Some((formats, txt)));
        }
        if has_html && let Ok(Some(html)) = read_locked_format(ClipboardFormatKind::Html) {
            return Ok(Some((formats, html)));
        }
        if has_png && let Ok(Some(img)) = read_locked_format(ClipboardFormatKind::ImagePng) {
            return Ok(Some((formats, img)));
        }
        Ok(None)
    }
}
