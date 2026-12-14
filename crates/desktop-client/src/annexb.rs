//! Annex-B (start-code delimited) and AVCC (length-prefixed) NAL unit conversions.
//!
//! VideoToolbox hands out and expects AVCC, while the PrismaDesk wire format and both decoders
//! speak Annex-B. These helpers are pure byte manipulation so they are unit-tested on every
//! platform, including the macOS-only encoder and decoder paths.

// Only the macOS backend uses these outside the tests; on Windows they are exercised by the
// unit tests alone.
#![allow(dead_code)]

use bytes::{BufMut, Bytes, BytesMut};
use prismadesk_proto::VideoCodec;

/// Finds the next start code at or after `from`; returns `(start, length)` where `start` is the
/// first byte of the code (3 or 4 bytes).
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
pub struct NalUnits<'a> {
    data: &'a [u8],
    next: usize,
}

impl<'a> Iterator for NalUnits<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (code_start, code_len) = find_start_code(self.data, self.next)?;
            let nal_start = code_start + code_len;
            let nal_end = find_start_code(self.data, nal_start).map_or(self.data.len(), |(start, _)| start);
            self.next = nal_start.max(nal_end);
            if nal_end > nal_start {
                return Some(&self.data[nal_start..nal_end]);
            }
        }
    }
}

/// Iterates the NAL units of an Annex-B byte stream.
pub fn nal_units(data: &[u8]) -> NalUnits<'_> {
    NalUnits { data, next: 0 }
}

/// NAL unit type of a NAL (first byte after the start code).
pub fn nal_type(nal: &[u8], codec: VideoCodec) -> u8 {
    let Some(first) = nal.first() else {
        return 0;
    };
    match codec {
        VideoCodec::Hevc => (first >> 1) & 0x3F,
        VideoCodec::H264 | VideoCodec::Av1 => first & 0x1F,
    }
}

/// True for VPS / SPS / PPS NAL units.
pub fn is_parameter_set(nal_type: u8, codec: VideoCodec) -> bool {
    match codec {
        VideoCodec::Hevc => matches!(nal_type, 32..=34),
        VideoCodec::H264 | VideoCodec::Av1 => matches!(nal_type, 7 | 8),
    }
}

/// True for NAL units that start an intra-coded picture a decoder can begin on (HEVC IRAP
/// types 16..=21, H.264 IDR type 5).
pub fn is_irap(nal_type: u8, codec: VideoCodec) -> bool {
    match codec {
        VideoCodec::Hevc => (16..=21).contains(&nal_type),
        VideoCodec::H264 | VideoCodec::Av1 => nal_type == 5,
    }
}

/// True when an AVCC byte stream holds an intra-coded picture.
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
/// Returns `false` when the input is not well-formed AVCC.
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

/// Converts Annex-B into AVCC appended to `out`. NAL units for which `skip` returns true are
/// left out (VideoToolbox wants parameter sets in the format description, not in the samples).
/// Returns `false` when nothing was converted.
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
#[derive(Default)]
pub struct AccessUnitSplitter {
    buf: Vec<u8>,
    /// Offset to resume the start-code search from.
    scan: usize,
    /// Start offset of the last NAL whose header was examined (usize::MAX = none yet).
    examined: usize,
    /// Offset of the first NAL of the access unit being collected.
    au_start: usize,
    has_vcl: bool,
    keyframe: bool,
}

impl AccessUnitSplitter {
    /// Appends bytes read from the encoder and emits every access unit that became complete.
    pub fn push(&mut self, data: &[u8], out: &mut Vec<(Bytes, bool)>) {
        self.buf.extend_from_slice(data);
        self.parse(out, false);
    }

    /// Emits the access unit still being collected, if any, at the end of the stream.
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
        if self.au_start > 0 {
            self.buf.drain(..self.au_start);
            self.scan -= self.au_start;
            self.examined -= self.au_start;
            self.au_start = 0;
        }
    }

    /// Reacts to a NAL whose start code begins at start and whose header byte is at header. The
    /// first coded slice of a picture continues the current access unit, so the parameter sets
    /// that precede an IDR stay with it.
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
}
