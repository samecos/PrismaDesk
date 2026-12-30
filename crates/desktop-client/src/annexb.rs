//! Annex-B (start-code delimited) and AVCC (length-prefixed) NAL unit conversions.
//!
//! VideoToolbox hands out and expects AVCC, while the PrismaDesk wire format and both decoders
//! speak Annex-B. These helpers are pure byte manipulation so they are unit-tested on every
//! platform, including the macOS-only encoder and decoder paths.
//!
//! The main entry points are `nal_units` for iterating Annex-B NAL units, `annex_b_to_avcc`
//! and `avcc_to_annex_b` for converting between the two layouts, `parameter_sets` and
//! `avcc_parameter_sets_to_annex_b` for collecting VPS/SPS/PPS, `avcc_is_keyframe` and
//! `is_irap` for intra-picture detection, and `AccessUnitSplitter` for framing a continuous
//! H.264 Annex-B stream into access units.
//!
//! AVCC input is always 4-byte big-endian length-prefixed NAL units. `VideoCodec::Av1` takes the
//! same 5-bit NAL-type branch as H.264. Conversion helpers append to the caller's output buffer
//! and never clear it first; the splitter holds the final unit back until
//! `AccessUnitSplitter::finish` is called.

// Only the macOS backend uses these outside the tests; on Windows they are exercised by the
// unit tests alone.
#![allow(dead_code)]

use bytes::{BufMut, Bytes, BytesMut};
use prismadesk_proto::VideoCodec;

/// Finds the next Annex-B start code at or after `from`.
///
/// Returns `(start, length)` where `start` is the offset of the first byte of the code and
/// `length` is 3 (`00 00 01`) or 4 (`00 00 00 01`). A zero byte immediately before the
/// three-byte pattern is folded into the start code, so `start` can be one less than `from` when
/// the caller resumes inside a four-byte code. Returns `None` when no start code remains.
fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let start = if i > 0 && data[i - 1] == 0 { i - 1 } else { i };
            return Some((start, i + 3 - start));
        }
        i += 1;
    }
    None
}

/// Iterator over the NAL units of an Annex-B byte stream (start codes stripped).
///
/// Yields slices that borrow `data`; bytes before the first start code are ignored and empty NAL
/// units produced by adjacent start codes are skipped.
pub struct NalUnits<'a> {
    /// Complete Annex-B buffer being scanned.
    data: &'a [u8],
    /// Offset to resume the start-code search from on the next call.
    next: usize,
}

impl<'a> Iterator for NalUnits<'a> {
    type Item = &'a [u8];

    /// Returns the next non-empty NAL unit slice, or `None` when the buffer is exhausted.
    ///
    /// Trailing `0x00` bytes before the next start code or at the end of the buffer (Annex-B
    /// `zero_byte` / `trailing_zero_8bits` or GF(256) FEC shard zero padding) are stripped so a
    /// NAL unit never ends in `0x00` per H.264 §7.4.1 / H.265 §7.4.2.2.
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (code_start, code_len) = find_start_code(self.data, self.next)?;
            let nal_start = code_start + code_len;
            let raw_end =
                find_start_code(self.data, nal_start).map_or(self.data.len(), |(start, _)| start);
            self.next = nal_start.max(raw_end);
            let mut nal_end = raw_end;
            while nal_end > nal_start && self.data[nal_end - 1] == 0 {
                nal_end -= 1;
            }
            if nal_end > nal_start {
                return Some(&self.data[nal_start..nal_end]);
            }
        }
    }
}

/// Iterates the NAL units of an Annex-B byte stream.
///
/// The returned iterator yields each NAL unit without its start code, in stream order, and
/// ignores bytes that precede the first start code.
pub fn nal_units(data: &[u8]) -> NalUnits<'_> {
    NalUnits { data, next: 0 }
}

/// Reads the NAL unit type from a NAL header byte (the first byte after the start code).
///
/// HEVC exposes a 6-bit type in bits 1..=6 of its two-byte NAL header (`(byte >> 1) & 0x3F`);
/// H.264 — and `VideoCodec::Av1`, which shares this branch — uses the low 5 bits. Returns `0`
/// for an empty slice.
pub fn nal_type(nal: &[u8], codec: VideoCodec) -> u8 {
    let Some(first) = nal.first() else {
        return 0;
    };
    match codec {
        VideoCodec::Hevc => (first >> 1) & 0x3F,
        VideoCodec::H264 | VideoCodec::Av1 => first & 0x1F,
    }
}

/// Returns `true` for VPS / SPS / PPS NAL units of `codec`.
///
/// HEVC parameter sets are types 32 (VPS), 33 (SPS) and 34 (PPS); H.264 (and the shared AV1
/// branch) uses 7 (SPS) and 8 (PPS).
pub fn is_parameter_set(nal_type: u8, codec: VideoCodec) -> bool {
    match codec {
        VideoCodec::Hevc => matches!(nal_type, 32..=34),
        VideoCodec::H264 | VideoCodec::Av1 => matches!(nal_type, 7 | 8),
    }
}

/// Returns `true` for access-unit delimiter (AUD) and filler-data NAL units that VideoToolbox
/// rejects or does not need in length-prefixed AVCC/HVCC samples.
///
/// H.264 uses types 9 (AUD) and 12 (Filler Data); HEVC uses types 35 (AUD) and 38 (Filler Data).
pub fn is_aud_or_filler(nal_type: u8, codec: VideoCodec) -> bool {
    match codec {
        VideoCodec::Hevc => matches!(nal_type, 35 | 38),
        VideoCodec::H264 => matches!(nal_type, 9 | 12),
        VideoCodec::Av1 => false,
    }
}

/// Returns `true` for NAL units that start an intra-coded picture a decoder can begin on.
///
/// HEVC IRAP types are 16..=21 (BLA, IDR and CRA pictures); H.264 (and the shared AV1 branch)
/// only accepts IDR slices, type 5.
pub fn is_irap(nal_type: u8, codec: VideoCodec) -> bool {
    match codec {
        VideoCodec::Hevc => (16..=21).contains(&nal_type),
        VideoCodec::H264 | VideoCodec::Av1 => nal_type == 5,
    }
}

/// Returns `true` when an AVCC byte stream holds an intra-coded picture.
///
/// Walks the 4-byte big-endian length prefixes and checks each NAL unit with [`is_irap`].
/// Returns `false` as soon as a zero length or a length running past the end of `avcc` is seen;
/// trailing bytes shorter than a length prefix are ignored.
pub fn avcc_is_keyframe(avcc: &[u8], codec: VideoCodec) -> bool {
    let mut i = 0;
    while i + 4 <= avcc.len() {
        let len = u32::from_be_bytes([avcc[i], avcc[i + 1], avcc[i + 2], avcc[i + 3]]) as usize;
        if len == 0 || i + 4 + len > avcc.len() {
            return false;
        }
        if is_irap(nal_type(&avcc[i + 4..i + 4 + len], codec), codec) {
            return true;
        }
        i += 4 + len;
    }
    false
}

/// Extracts the SPS / PPS of an AVCDecoderConfigurationRecord (`avcC`, as carried by
/// `MF_MT_MPEG_SEQUENCE_HEADER` and MP4 `avc1`) and returns them as Annex-B NAL units.
///
/// The record layout read here is: five fixed bytes (`configurationVersion`, profile,
/// compatibility, level, `lengthSizeMinusOne`), a byte whose low 5 bits hold the SPS count, that
/// many 2-byte big-endian length-prefixed SPS NAL units, a 1-byte PPS count and that many PPS NAL
/// units. Each parameter set is emitted with a four-byte `00 00 00 01` start code.
///
/// A record shorter than 7 bytes yields an empty vector. Truncated input stops parsing and returns
/// whatever complete parameter sets were collected before the truncation point, so the result may
/// contain only the SPS list. A zero-length entry also ends parsing.
pub fn avcc_parameter_sets_to_annex_b(avcc: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    // version, profile, compatibility, level, lengthSizeMinusOne, then the SPS list.
    if avcc.len() < 7 {
        return out;
    }
    let mut i = 6;
    let sps_count = usize::from(avcc[5] & 0x1F);
    for _ in 0..sps_count {
        if i + 2 > avcc.len() {
            return out;
        }
        let len = usize::from(u16::from_be_bytes([avcc[i], avcc[i + 1]]));
        i += 2;
        if len == 0 || i + len > avcc.len() {
            return out;
        }
        out.put_slice(&[0, 0, 0, 1]);
        out.put_slice(&avcc[i..i + len]);
        i += len;
    }
    if i >= avcc.len() {
        return out;
    }
    let pps_count = usize::from(avcc[i]);
    i += 1;
    for _ in 0..pps_count {
        if i + 2 > avcc.len() {
            return out;
        }
        let len = usize::from(u16::from_be_bytes([avcc[i], avcc[i + 1]]));
        i += 2;
        if len == 0 || i + len > avcc.len() {
            return out;
        }
        out.put_slice(&[0, 0, 0, 1]);
        out.put_slice(&avcc[i..i + len]);
        i += len;
    }
    out
}

/// The unique parameter sets of an Annex-B byte stream, in first-seen stream order.
///
/// Deduplicating prevents `CMVideoFormatDescriptionCreateFrom*ParameterSets` from failing with
/// `-12712` when an encoder repeats identical VPS/SPS/PPS NAL units within one access unit.
/// Returns an empty vector when the stream contains no parameter sets.
pub fn parameter_sets(annex_b: &[u8], codec: VideoCodec) -> Vec<Vec<u8>> {
    let mut sets: Vec<Vec<u8>> = Vec::new();
    for nal in nal_units(annex_b).filter(|nal| is_parameter_set(nal_type(nal, codec), codec)) {
        if !sets.iter().any(|existing| existing.as_slice() == nal) {
            sets.push(nal.to_vec());
        }
    }
    sets
}

/// Converts AVCC (4-byte big-endian length prefixed NAL units) into Annex-B appended to `out`.
///
/// Each NAL unit is emitted with a four-byte `00 00 00 01` start code. Returns `true` only
/// when at least one NAL unit was converted and the input was consumed exactly; otherwise returns
/// `false`. On malformed input (zero length, a length running past the end, or leftover trailing
/// bytes) units converted before the error have already been appended to `out`, so `out` is
/// not rolled back.
pub fn avcc_to_annex_b(avcc: &[u8], out: &mut BytesMut) -> bool {
    let mut i = 0;
    let mut converted = 0usize;
    while i + 4 <= avcc.len() {
        let len = u32::from_be_bytes([avcc[i], avcc[i + 1], avcc[i + 2], avcc[i + 3]]) as usize;
        if len == 0 || i + 4 + len > avcc.len() {
            return false;
        }
        out.put_slice(&[0, 0, 0, 1]);
        out.put_slice(&avcc[i + 4..i + 4 + len]);
        i += 4 + len;
        converted += 1;
    }
    converted > 0 && i == avcc.len()
}

/// Converts Annex-B into AVCC appended to `out`.
///
/// NAL units for which `skip` returns `true` are left out (VideoToolbox wants parameter sets
/// in the format description, not in the samples); empty NAL units are always dropped. Each kept
/// NAL unit is written as a 4-byte big-endian length followed by the NAL bytes, with no
/// separator. Returns `false` when nothing was converted, in which case `out` is unchanged.
pub fn annex_b_to_avcc(annex_b: &[u8], out: &mut Vec<u8>, skip: impl Fn(&[u8]) -> bool) -> bool {
    let mut converted = 0usize;
    for nal in nal_units(annex_b) {
        if skip(nal) || nal.is_empty() {
            continue;
        }
        out.put_u32(nal.len() as u32);
        out.put_slice(nal);
        converted += 1;
    }
    converted > 0
}

/// Splits an Annex-B H.264 byte stream into access units.
///
/// A NAL's type is known from its header byte, so an access unit is closed as soon as the first
/// NAL of the next one shows up (or the stream ends). With one slice per frame that costs one
/// frame interval of delay; in exchange the encoder needs no container around its bitstream.
///
/// Type 9 access unit delimiters and type 1 non-IDR slices with `first_mb_in_slice == 0` start a
/// new access unit, and a type 5 IDR slice closes any previous one. Each emitted unit carries the
/// access unit's original Annex-B bytes (including its delimiter and parameter set NALs) and a
/// boolean that is `true` when the unit contains an IDR slice. Feed chunks with [`Self::push`]
/// and call [`Self::finish`] at end of stream.
#[derive(Default)]
pub struct AccessUnitSplitter {
    /// Bytes buffered from the encoder that have not been emitted yet.
    buf: Vec<u8>,
    /// Offset to resume the start-code search from.
    scan: usize,
    /// Offset of the `00 00 01` pattern of the last NAL whose header was examined.
    ///
    /// `Default` starts at `0` and [`Self::finish`] resets it to `usize::MAX`; the check
    /// only avoids re-examining the same start code on consecutive pushes.
    examined: usize,
    /// Offset of the first NAL of the access unit being collected.
    au_start: usize,
    /// `true` once the access unit being collected contains a coded slice.
    has_vcl: bool,
    /// `true` when the access unit being collected contains an IDR slice.
    keyframe: bool,
}

impl AccessUnitSplitter {
    /// Appends bytes read from the encoder and emits every access unit that became complete.
    ///
    /// Incomplete trailing bytes stay buffered; emitted units are appended to `out` as
    /// `(bytes, is_keyframe)` pairs. Chunk boundaries may fall anywhere, including inside a start
    /// code or after a NAL header whose second byte has not arrived yet.
    pub fn push(&mut self, data: &[u8], out: &mut Vec<(Bytes, bool)>) {
        self.buf.extend_from_slice(data);
        self.parse(out, false);
    }

    /// Emits the access unit still being collected, if any, at the end of the stream.
    ///
    /// A unit is only emitted when it contains a coded slice. The splitter is reset afterwards
    /// (`buf`, `scan`, `au_start`, flags and `examined`) so the same instance can be reused
    /// for a new stream.
    pub fn finish(&mut self, out: &mut Vec<(Bytes, bool)>) {
        self.parse(out, true);
        if self.has_vcl && self.au_start < self.buf.len() {
            out.push((Bytes::copy_from_slice(&self.buf[self.au_start..]), self.keyframe));
        }
        self.buf.clear();
        self.scan = 0;
        self.examined = usize::MAX;
        self.au_start = 0;
        self.has_vcl = false;
        self.keyframe = false;
    }

    /// Scans buffered bytes for start codes and feeds new NAL headers to [`Self::examine`].
    ///
    /// The search resumes from `scan`; when a chunk ends with fewer than two following bytes the
    /// last two bytes are kept for the next call so a start code split across reads is still
    /// found. Bytes before `au_start` are dropped once the access unit is closed. With `flush`
    /// set, no buffered bytes are discarded and no scan position is updated, because
    /// [`Self::finish`] emits the remaining bytes directly.
    fn parse(&mut self, out: &mut Vec<(Bytes, bool)>, flush: bool) {
        let mut i = self.scan;
        // Keep the last two bytes when nothing was found: a start code may straddle two reads.
        let mut resume = self.buf.len().saturating_sub(2);
        while i + 3 <= self.buf.len() {
            if self.buf[i] == 0 && self.buf[i + 1] == 0 && self.buf[i + 2] == 1 {
                // The NAL header byte and the byte after it (first bit of a slice header) must
                // both be here before the NAL can be classified.
                if i + 4 < self.buf.len() {
                    if i != self.examined {
                        // A 4-byte start code has one more leading zero that belongs to it.
                        let start = if i > 0 && self.buf[i - 1] == 0 { i - 1 } else { i };
                        self.examine(start, i + 3, out);
                        self.examined = i;
                    }
                    // No start code can begin inside the three bytes just matched.
                    resume = i + 3;
                } else {
                    resume = i;
                }
                i += 3;
            } else {
                i += 1;
            }
        }
        if flush {
            return;
        }
        self.scan = resume;
        // Drop emitted bytes and shift the tracked offsets by the same amount.
        if self.au_start > 0 {
            self.buf.drain(..self.au_start);
            self.scan -= self.au_start;
            self.examined -= self.au_start;
            self.au_start = 0;
        }
    }

    /// Reacts to a NAL whose start code begins at `start` and whose header byte is at `header`.
    ///
    /// The first coded slice of a picture continues the current access unit, so the parameter sets
    /// that precede an IDR stay with it. Only the low 5 bits of the header byte (H.264 NAL type)
    /// are inspected: type 9 (access unit delimiter) closes the current unit, type 5 (IDR slice)
    /// closes any previous unit and marks the current one as a keyframe, and type 1 (non-IDR
    /// slice) closes the previous unit when the top bit of the next byte — the leading bit of
    /// `first_mb_in_slice` — is set. All other NAL types stay in place and leave the current unit
    /// open.
    fn examine(&mut self, start: usize, header: usize, out: &mut Vec<(Bytes, bool)>) {
        let nal = self.buf[header];
        match nal & 0x1F {
            // Access unit delimiter: the previous access unit is complete.
            9 => {
                self.close(start, out);
                self.au_start = start;
            }
            // IDR slice.
            5 => {
                if self.has_vcl {
                    self.close(start, out);
                    self.au_start = start;
                }
                self.keyframe = true;
                self.has_vcl = true;
            }
            // Non-IDR slice; first_mb_in_slice == 0 (the top bit of the next byte) means a new
            // picture starts here.
            1 => {
                if self.has_vcl && self.buf[header + 1] & 0x80 != 0 {
                    self.close(start, out);
                    self.au_start = start;
                }
                self.has_vcl = true;
            }
            _ => {}
        }
    }

    /// Emits the access unit collected so far when it holds at least one coded slice.
    ///
    /// Copies bytes from `au_start` up to (excluding) `end` and clears the slice/keyframe
    /// flags; `au_start` is left for the caller to move to the next unit.
    fn close(&mut self, end: usize, out: &mut Vec<(Bytes, bool)>) {
        if self.has_vcl && end > self.au_start {
            out.push((Bytes::copy_from_slice(&self.buf[self.au_start..end]), self.keyframe));
        }
        self.has_vcl = false;
        self.keyframe = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nal(nal_type: u8, first_mb_zero: bool, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0, 0, 0, 1, nal_type | 0x60];
        out.push(if first_mb_zero { 0x80 } else { 0x40 });
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn access_units_split_on_idr_and_picture_boundaries() {
        let mut stream = Vec::new();
        stream.extend(nal(9, false, &[1])); // AUD
        stream.extend(nal(7, false, &[2])); // SPS
        stream.extend(nal(8, false, &[3])); // PPS
        stream.extend(nal(5, true, &[4, 4, 4])); // IDR
        stream.extend(nal(9, false, &[5])); // AUD
        stream.extend(nal(1, true, &[6, 6])); // P
        stream.extend(nal(1, true, &[7, 7])); // P

        let mut splitter = AccessUnitSplitter::default();
        let mut out = Vec::new();
        // Feed in small pieces to exercise start codes that straddle reads.
        for piece in stream.chunks(3) {
            splitter.push(piece, &mut out);
        }
        splitter.finish(&mut out);

        assert_eq!(out.len(), 3, "IDR + two P pictures");
        assert!(out[0].1, "first access unit is the IDR");
        assert!(!out[1].1 && !out[2].1);
        // Parameter sets travel with the IDR so a decoder can start on it.
        assert_eq!(&out[0].0[..5], &[0, 0, 0, 1, 9 | 0x60]);
        assert!(out[0].0.windows(5).any(|w| w == [0, 0, 0, 1, 7 | 0x60]));
        assert!(out[0].0.ends_with(&[4, 4, 4]));
        assert!(out[1].0.ends_with(&[6, 6]));
        assert!(out[2].0.ends_with(&[7, 7]));
    }

    #[test]
    fn a_frame_is_closed_by_the_start_of_the_next_access_unit() {
        let mut first = nal(9, false, &[1]);
        first.extend(nal(5, true, &[9, 9]));
        let mut second = nal(9, false, &[2]);
        second.extend(nal(1, true, &[8]));

        let mut splitter = AccessUnitSplitter::default();
        let mut out = Vec::new();
        splitter.push(&first, &mut out);
        assert!(out.is_empty(), "the IDR is still being collected");
        splitter.push(&second, &mut out);
        assert_eq!(out.len(), 1);
        assert!(out[0].1);
        assert!(out[0].0.ends_with(&[9, 9]));
        splitter.finish(&mut out);
        assert_eq!(out.len(), 2);
        assert!(!out[1].1);
        assert!(out[1].0.ends_with(&[8]));
    }

    fn annex_b(nals: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for nal in nals {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
        out
    }

    #[test]
    fn nal_units_are_found_with_three_and_four_byte_start_codes() {
        let mut stream = vec![0, 0, 1];
        stream.extend_from_slice(&[0x40, 0x01, 0x02]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x03]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x42]);
        let units: Vec<&[u8]> = nal_units(&stream).collect();
        assert_eq!(units, vec![&[0x40, 0x01, 0x02][..], &[0x41, 0x03][..], &[0x42][..]]);
        assert!(nal_units(&[0, 0, 0]).next().is_none());
    }

    #[test]
    fn parameter_sets_are_recognised_per_codec() {
        // HEVC: VPS 32, SPS 33, PPS 34; a slice is 1 (IDR_W_RADL) / 19 (IDR).
        let hevc = annex_b(&[&[0x40, 1], &[0x42, 1], &[0x44, 1], &[0x26, 1]]);
        assert_eq!(parameter_sets(&hevc, VideoCodec::Hevc).len(), 3);
        assert_eq!(nal_type(&[0x26, 1], VideoCodec::Hevc), 19);
        // H.264: SPS 7, PPS 8, IDR slice 5; duplicate SPS/PPS must be deduplicated in order.
        let h264 = annex_b(&[&[0x67, 1], &[0x68, 1], &[0x67, 1], &[0x68, 1], &[0x65, 1]]);
        assert_eq!(parameter_sets(&h264, VideoCodec::H264), vec![vec![0x67, 1], vec![0x68, 1]]);
        assert!(!is_parameter_set(nal_type(&[0x65], VideoCodec::H264), VideoCodec::H264));
    }

    #[test]
    fn keyframes_are_recognised_from_the_nal_types() {
        // HEVC: type 19 (IDR_W_RADL) is IRAP, type 1 (TRAIL_R) is not.
        let irap = [0u8, 0, 0, 3, 0x26, 1, 2];
        let inter = [0u8, 0, 0, 3, 0x02, 1, 2];
        assert!(avcc_is_keyframe(&irap, VideoCodec::Hevc));
        assert!(!avcc_is_keyframe(&inter, VideoCodec::Hevc));
        // H.264: type 5 (IDR) vs type 1 (non-IDR slice).
        assert!(avcc_is_keyframe(&[0, 0, 0, 2, 0x65, 1], VideoCodec::H264));
        assert!(!avcc_is_keyframe(&[0, 0, 0, 2, 0x41, 1], VideoCodec::H264));
        assert!(!avcc_is_keyframe(&[0, 0, 0, 9, 1], VideoCodec::Hevc));
    }

    #[test]
    fn avcc_decoder_configuration_yields_annex_b_parameter_sets() {
        // version 1, profile 100, compat 0, level 41, 4-byte NAL lengths, 1 SPS, 1 PPS.
        let avcc = [
            1, 100, 0, 41, 0xFF, 0xE1, 0, 3, 0x67, 0x64, 0x28, 1, 0, 2, 0x68, 0xEE,
        ];
        assert_eq!(
            avcc_parameter_sets_to_annex_b(&avcc),
            vec![0, 0, 0, 1, 0x67, 0x64, 0x28, 0, 0, 0, 1, 0x68, 0xEE]
        );
        assert!(avcc_parameter_sets_to_annex_b(&[1, 100, 0]).is_empty());
        // A truncated SPS length must not panic or emit a partial NAL.
        assert!(avcc_parameter_sets_to_annex_b(&[1, 100, 0, 41, 0xFF, 0xE1, 0, 9, 0x67]).is_empty());
    }

    #[test]
    fn avcc_and_annex_b_roundtrip() {
        let nals: [&[u8]; 3] = [&[0x40, 1, 2], &[0x41, 3], &[0x42]];
        let source = annex_b(&nals);

        let mut avcc = Vec::new();
        assert!(annex_b_to_avcc(&source, &mut avcc, |_| false));
        assert_eq!(&avcc[..5], &[0, 0, 0, 3, 0x40]);

        let mut back = BytesMut::new();
        assert!(avcc_to_annex_b(&avcc, &mut back));
        assert_eq!(&back[..], &source[..]);
    }

    #[test]
    fn conversion_rejects_malformed_input_and_can_skip_nals() {
        let mut out = BytesMut::new();
        // Length prefix runs past the end.
        assert!(!avcc_to_annex_b(&[0, 0, 0, 9, 1, 2], &mut out));
        // A NAL with a zero length is not valid AVCC.
        assert!(!avcc_to_annex_b(&[0, 0, 0, 0], &mut out));
        assert!(out.is_empty());

        let source = annex_b(&[&[0x67, 1], &[0x68, 1], &[0x65, 9, 9]]);
        let mut avcc = Vec::new();
        let skip = |nal: &[u8]| is_parameter_set(nal_type(nal, VideoCodec::H264), VideoCodec::H264);
        assert!(annex_b_to_avcc(&source, &mut avcc, skip));
        assert_eq!(avcc, vec![0, 0, 0, 3, 0x65, 9, 9]);
        assert!(!annex_b_to_avcc(&[], &mut Vec::new(), |_| false));
    }

    #[test]
    fn nal_units_strip_trailing_zero_padding_between_nals_and_from_fec() {
        let mut stream = vec![0, 0, 0, 1, 0x40, 0x01];
        // Multi-zero gap before the next start code (Annex-B trailing_zero_8bits + zero_byte).
        stream.extend_from_slice(&[0, 0, 0, 0, 0, 1, 0x42, 0x02]);
        // Adjacent empty start code followed by a slice and 37-byte FEC zero padding.
        stream.extend_from_slice(&[0, 0, 1, 0, 0, 0, 1, 0x26, 0x01, 0xAA]);
        stream.extend_from_slice(&[0u8; 37]);

        let units: Vec<&[u8]> = nal_units(&stream).collect();
        assert_eq!(
            units,
            vec![&[0x40, 0x01][..], &[0x42, 0x02][..], &[0x26, 0x01, 0xAA][..]]
        );

        // Large FEC zero tail (1000+ bytes) must also be stripped cleanly when converting to AVCC.
        let mut big_padded = annex_b(&[&[0x26, 0x01, 0x55]]);
        big_padded.extend_from_slice(&[0u8; 1200]);
        let mut avcc = Vec::new();
        assert!(annex_b_to_avcc(&big_padded, &mut avcc, |_| false));
        assert_eq!(avcc, vec![0, 0, 0, 3, 0x26, 0x01, 0x55]);
    }

    #[test]
    fn aud_and_filler_nals_are_filtered_per_codec() {
        // H.264: AUD (9), Filler (12); SPS (7), PPS (8), IDR (5) kept.
        assert!(is_aud_or_filler(9, VideoCodec::H264));
        assert!(is_aud_or_filler(12, VideoCodec::H264));
        assert!(!is_aud_or_filler(5, VideoCodec::H264));
        assert!(!is_aud_or_filler(7, VideoCodec::H264));
        // HEVC: AUD (35 -> 0x46), Filler (38 -> 0x4C); IDR_W_RADL (19 -> 0x26) kept.
        assert!(is_aud_or_filler(35, VideoCodec::Hevc));
        assert!(is_aud_or_filler(38, VideoCodec::Hevc));
        assert!(!is_aud_or_filler(19, VideoCodec::Hevc));
        assert!(!is_aud_or_filler(32, VideoCodec::Hevc));
        assert!(!is_aud_or_filler(9, VideoCodec::Av1));

        let hevc = annex_b(&[
            &[0x46, 0x01, 0x50], // AUD (35)
            &[0x40, 0x01],       // VPS (32)
            &[0x4C, 0x01, 0xFF], // Filler (38)
            &[0x26, 0x01, 0x77], // IDR_W_RADL (19)
        ]);
        let mut avcc = Vec::new();
        let skip = |nal: &[u8]| {
            let nt = nal_type(nal, VideoCodec::Hevc);
            is_parameter_set(nt, VideoCodec::Hevc) || is_aud_or_filler(nt, VideoCodec::Hevc)
        };
        assert!(annex_b_to_avcc(&hevc, &mut avcc, skip));
        assert_eq!(avcc, vec![0, 0, 0, 3, 0x26, 0x01, 0x77]);
    }
}
