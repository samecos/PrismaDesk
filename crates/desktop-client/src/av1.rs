//! Pure-Rust AV1 Open Bitstream Unit (OBU) parser, sequence header extractor, and bitstream
//! sanitizers for hardware and software decoders.
//!
//! PrismaDesk carries AV1 frames as low-overhead OBU streams (`obu_has_size_field == 1`). After
//! GF(256) FEC shard reconstruction, a frame buffer may have trailing `0x00` padding bytes; the
//! OBU iterator recognises these cleanly once at least one valid OBU has been parsed.
//!
//! Entry points:
//! - `obus` iterates OBUs lazily without allocating; `ObuIter::had_error` distinguishes
//!   malformed framing from clean end-of-stream.
//! - `parse_sequence_header` extracts `Av1SequenceInfo` together with a complete `av1C`
//!   (`AV1CodecConfigurationRecord`) for VideoToolbox and container muxers.
//! - `sanitize_sample_for_vt` and `sanitize_stream_for_ffmpeg` copy a cleaned access unit into
//!   a caller-provided buffer, while `is_av1_obu_stream` validates framing without copying.
//!
//! The module is platform-independent; the controller runs it on Windows and macOS before handing
//! the sanitized bitstream to the VideoToolbox or FFmpeg/dav1d decoder.

// Only some backends consume every helper on a given platform; keep cross-platform builds warning-free.
#![allow(dead_code)]

use crate::pixel::{ColorMatrix, ColorRange};

/// AV1 OBU type identifier for `OBU_SEQUENCE_HEADER` (type `1`).
pub const OBU_SEQUENCE_HEADER: u8 = 1;
/// AV1 OBU type identifier for `OBU_TEMPORAL_DELIMITER` (type `2`); its payload must be empty.
pub const OBU_TEMPORAL_DELIMITER: u8 = 2;
/// AV1 OBU type identifier for `OBU_FRAME_HEADER` (type `3`).
pub const OBU_FRAME_HEADER: u8 = 3;
/// AV1 OBU type identifier for `OBU_TILE_GROUP` (type `4`).
pub const OBU_TILE_GROUP: u8 = 4;
/// AV1 OBU type identifier for `OBU_METADATA` (type `5`).
pub const OBU_METADATA: u8 = 5;
/// AV1 OBU type identifier for `OBU_FRAME` (type `6`), which combines frame header and tile data.
pub const OBU_FRAME: u8 = 6;
/// AV1 OBU type identifier for `OBU_REDUNDANT_FRAME_HEADER` (type `7`).
pub const OBU_REDUNDANT_FRAME_HEADER: u8 = 7;
/// AV1 OBU type identifier for `OBU_TILE_LIST` (type `8`).
pub const OBU_TILE_LIST: u8 = 8;
/// AV1 OBU type identifier for `OBU_PADDING` (type `15`).
pub const OBU_PADDING: u8 = 15;

/// CICP / AV1 `color_primaries`: BT.709 / sRGB.
const CP_BT_709: u8 = 1;
/// CICP / AV1 `color_primaries`: Unspecified.
const CP_UNSPECIFIED: u8 = 2;
/// CICP / AV1 `transfer_characteristics`: Unspecified.
const TC_UNSPECIFIED: u8 = 2;
/// CICP / AV1 `transfer_characteristics`: sRGB.
const TC_SRGB: u8 = 13;
/// CICP / AV1 `matrix_coefficients`: Identity (RGB).
const MC_IDENTITY: u8 = 0;
/// CICP / AV1 `matrix_coefficients`: Unspecified.
const MC_UNSPECIFIED: u8 = 2;

/// Parsed fields from an AV1 `OBU_SEQUENCE_HEADER` together with an ISO/IEC 14496-15 / AV1-ISOBMFF
/// `av1C` (`AV1CodecConfigurationRecord`) ready for VideoToolbox and container muxers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Av1SequenceInfo {
    /// `seq_profile` (`0` = Main, `1` = High, `2` = Professional).
    pub seq_profile: u8,
    /// `seq_level_idx[0]` of the first operating point.
    pub seq_level_idx_0: u8,
    /// `seq_tier[0]`: `0` = Main, `1` = High; always `0` when the level index is `<= 7`.
    pub seq_tier_0: u8,
    /// `max_frame_width` in pixels, already incremented from the minus-one bitstream field.
    pub max_frame_width: u32,
    /// `max_frame_height` in pixels, already incremented from the minus-one bitstream field.
    pub max_frame_height: u32,
    /// Effective bit depth: `8`, `10` or `12`.
    pub bit_depth: u8,
    /// Whether the stream is monochrome (profile `1` forces `false`).
    pub monochrome: bool,
    /// Horizontal chroma subsampling flag (`1` = chroma subsampled horizontally).
    pub subsampling_x: u8,
    /// Vertical chroma subsampling flag (`1` = chroma subsampled vertically).
    pub subsampling_y: u8,
    /// `chroma_sample_position` in `0..=3`; only read from the bitstream when both subsampling
    /// flags are `1`.
    pub chroma_sample_position: u8,
    /// CICP `color_primaries` code point (`2` when unspecified).
    pub color_primaries: u8,
    /// CICP `transfer_characteristics` code point (`2` when unspecified).
    pub transfer_characteristics: u8,
    /// CICP `matrix_coefficients` code point (`2` when unspecified).
    pub matrix_coefficients: u8,
    /// `color_range` flag: `true` = full range, `false` = limited range.
    pub full_range: bool,
    /// Complete ISO/IEC 14496-15 / AV1-ISOBMFF `av1C` (`AV1CodecConfigurationRecord`) bytes:
    /// 4-byte av1C header + raw `OBU_SEQUENCE_HEADER` OBU (header + size + payload).
    pub av1c: Vec<u8>,
}

impl Av1SequenceInfo {
    /// Maps AV1 `matrix_coefficients` to [`ColorMatrix`].
    ///
    /// Values 5 (`BT.470BG`) and 6 (`BT.601` / SMPTE 170M) map to [`ColorMatrix::Bt601`]; all
    /// other values (including `BT.709` and unspecified) default to [`ColorMatrix::Bt709`].
    pub fn color_matrix(&self) -> ColorMatrix {
        match self.matrix_coefficients {
            5 | 6 => ColorMatrix::Bt601,
            _ => ColorMatrix::Bt709,
        }
    }

    /// Maps AV1 `color_range` (`full_range`) to [`ColorRange`].
    pub fn color_range(&self) -> ColorRange {
        if self.full_range {
            ColorRange::Full
        } else {
            ColorRange::Limited
        }
    }
}

/// A parsed AV1 Open Bitstream Unit (OBU) borrowing directly from the input slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Obu<'a> {
    /// 4-bit `obu_type` from the OBU header.
    pub obu_type: u8,
    /// Whether the optional 1-byte `obu_extension_header` was present.
    pub has_extension: bool,
    /// `temporal_id` from the extension header (`0` when absent).
    pub temporal_id: u8,
    /// `spatial_id` from the extension header (`0` when absent).
    pub spatial_id: u8,
    /// Whether `obu_has_size_field` was set in the OBU header.
    pub has_size_field: bool,
    /// Complete raw OBU bytes (header, optional extension header, optional LEB128 size, payload).
    pub raw: &'a [u8],
    /// Payload bytes of the OBU (after header, extension header, and optional LEB128 size).
    pub payload: &'a [u8],
}

/// Zero-allocation iterator over AV1 OBUs in a low-overhead bitstream.
///
/// Supports `obu_has_size_field == 1` as well as a final OBU with `obu_has_size_field == 0`.
/// Stops cleanly without error if trailing `0x00` FEC zero-padding bytes follow at least one valid
/// OBU.
pub struct ObuIter<'a> {
    /// Input bitstream buffer being scanned.
    data: &'a [u8],
    /// Byte offset of the next OBU to parse.
    offset: usize,
    /// Whether at least one valid OBU has been yielded; enabling trailing FEC zero-padding
    /// detection.
    parsed_any: bool,
    /// Latched once framing becomes malformed; iteration stops immediately afterwards.
    had_error: bool,
}

impl<'a> ObuIter<'a> {
    /// Creates an iterator starting at the beginning of `data`.
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            offset: 0,
            parsed_any: false,
            had_error: false,
        }
    }

    /// Returns `true` if iteration terminated due to malformed OBU framing rather than clean EOF
    /// or trailing `0x00` FEC padding.
    pub fn had_error(&self) -> bool {
        self.had_error
    }

    /// Current byte offset within the input slice.
    pub fn offset(&self) -> usize {
        self.offset
    }
}

impl<'a> Iterator for ObuIter<'a> {
    type Item = Obu<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.had_error || self.offset >= self.data.len() {
            return None;
        }

        let start = self.offset;
        let header = self.data[start];

        // AV1 spec Section 5.3.2: `obu_forbidden_bit` must be 0.
        if (header & 0x80) != 0 {
            self.had_error = true;
            return None;
        }

        let obu_type = (header >> 3) & 0x0F;
        let has_extension = (header & 0x04) != 0;
        let has_size_field = (header & 0x02) != 0;

        // `obu_type == 0` is reserved in AV1. Encountering trailing `0x00` bytes after at least one
        // valid OBU indicates GF(256) FEC shard zero-padding and terminates iteration cleanly.
        if obu_type == 0 {
            if self.parsed_any && self.data[start..].iter().all(|&b| b == 0) {
                self.offset = self.data.len();
                return None;
            }
            self.had_error = true;
            return None;
        }

        let mut pos = start + 1;
        let (temporal_id, spatial_id) = if has_extension {
            let Some(&ext) = self.data.get(pos) else {
                self.had_error = true;
                return None;
            };
            pos += 1;
            // Extension header: 3-bit temporal_id, 2-bit spatial_id, then reserved bits.
            ((ext >> 5) & 0x07, (ext >> 3) & 0x03)
        } else {
            (0, 0)
        };

        let (payload_start, end) = if has_size_field {
            let Some((obu_size, consumed)) = read_leb128(&self.data[pos..]) else {
                self.had_error = true;
                return None;
            };
            pos += consumed;
            let Some(end) = pos.checked_add(obu_size) else {
                self.had_error = true;
                return None;
            };
            if end > self.data.len() {
                self.had_error = true;
                return None;
            }
            (pos, end)
        } else {
            // Graceful handling when the final OBU omits `obu_size`.
            (pos, self.data.len())
        };

        self.offset = end;
        self.parsed_any = true;
        Some(Obu {
            obu_type,
            has_extension,
            temporal_id,
            spatial_id,
            has_size_field,
            raw: &self.data[start..end],
            payload: &self.data[payload_start..end],
        })
    }
}

/// Iterates the OBUs in an AV1 low-overhead bitstream.
pub fn obus(data: &[u8]) -> ObuIter<'_> {
    ObuIter::new(data)
}

/// Parses an AV1 LEB128 unsigned integer (1 to 8 bytes, value `<= u32::MAX`) per AV1 spec
/// Section 4.10.5. Returns `(value, bytes_consumed)`.
fn read_leb128(data: &[u8]) -> Option<(usize, usize)> {
    let mut value: u64 = 0;
    for i in 0..8 {
        let byte = *data.get(i)?;
        value |= u64::from(byte & 0x7F) << (i * 7);
        if (byte & 0x80) == 0 {
            if value > u64::from(u32::MAX) {
                return None;
            }
            let size = usize::try_from(value).ok()?;
            return Some((size, i + 1));
        }
    }
    None
}

/// Encodes `value` as minimal LEB128 into `out`.
fn write_leb128(mut value: usize, out: &mut Vec<u8>) {
    loop {
        let mut byte = (value & 0x7F) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

/// MSB-first bit reader for AV1 syntax elements.
///
/// Every reader returns `None` on end-of-data rather than panicking, so truncated payloads simply
/// make the sequence-header parser fail.
struct BitReader<'a> {
    /// Payload bytes being parsed.
    data: &'a [u8],
    /// Absolute bit position from the start of `data`, counted most-significant bit first.
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    /// Creates a reader positioned at the first bit of `data`.
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    /// Returns the number of unread bits remaining in `data`.
    fn remaining_bits(&self) -> usize {
        self.data.len().saturating_mul(8).saturating_sub(self.bit_pos)
    }

    /// Reads one MSB-first bit, returning `None` at end-of-data.
    fn read_bit(&mut self) -> Option<bool> {
        let byte_idx = self.bit_pos / 8;
        let bit_idx = 7 - (self.bit_pos % 8);
        let byte = *self.data.get(byte_idx)?;
        self.bit_pos += 1;
        Some(((byte >> bit_idx) & 1) != 0)
    }

    /// Reads `n` bits (at most 32) as an unsigned value in bitstream order, returning `None` if
    /// fewer than `n` bits remain.
    fn read_bits(&mut self, n: u8) -> Option<u32> {
        debug_assert!(n <= 32);
        if usize::from(n) > self.remaining_bits() {
            return None;
        }
        let mut val: u32 = 0;
        for _ in 0..n {
            let bit = self.read_bit()?;
            val = (val << 1) | u32::from(bit);
        }
        Some(val)
    }

    /// Advances past `n` bits, returning `None` if they are not all present.
    fn skip_bits(&mut self, n: usize) -> Option<()> {
        if n > self.remaining_bits() {
            return None;
        }
        self.bit_pos += n;
        Some(())
    }

    /// Reads an AV1 unsigned variable-length code `uvlc()` (AV1 spec Section 4.10.3).
    ///
    /// A leading-zero count of 32 or more clamps to `u32::MAX`, matching the spec's `uvlc()`
    /// overflow value.
    fn read_uvlc(&mut self) -> Option<u32> {
        let mut leading_zeros: u32 = 0;
        loop {
            if self.read_bit()? {
                break;
            }
            leading_zeros = leading_zeros.saturating_add(1);
        }
        if leading_zeros >= 32 {
            return Some(u32::MAX);
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let value = self.read_bits(leading_zeros as u8)?;
        Some(value + ((1u32 << leading_zeros) - 1))
    }
}

/// Parses a single `OBU_SEQUENCE_HEADER` OBU according to AV1 spec Sections 5.5.1 and 5.5.2.
fn parse_sequence_header_obu(obu: Obu<'_>) -> Option<Av1SequenceInfo> {
    let mut r = BitReader::new(obu.payload);

    let seq_profile = r.read_bits(3)? as u8;
    // Only profiles 0..=2 are defined by AV1; any other value indicates a corrupt OBU.
    if seq_profile > 2 {
        return None;
    }
    let _still_picture = r.read_bit()?;
    let reduced_still_picture_header = r.read_bit()?;

    let mut seq_level_idx_0: u8 = 0;
    let mut seq_tier_0: u8 = 0;

    if reduced_still_picture_header {
        seq_level_idx_0 = r.read_bits(5)? as u8;
    } else {
        let timing_info_present_flag = r.read_bit()?;
        let mut decoder_model_info_present_flag = false;
        let mut buffer_delay_length: usize = 0;

        if timing_info_present_flag {
            // timing_info() (Section 5.5.3)
            r.skip_bits(32)?; // num_units_in_display_tick
            r.skip_bits(32)?; // time_scale
            let equal_picture_interval = r.read_bit()?;
            if equal_picture_interval {
                let _num_ticks_per_picture_minus_1 = r.read_uvlc()?;
            }

            decoder_model_info_present_flag = r.read_bit()?;
            if decoder_model_info_present_flag {
                // decoder_model_info() (Section 5.5.4)
                let buffer_delay_length_minus_1 = r.read_bits(5)? as usize;
                buffer_delay_length = buffer_delay_length_minus_1 + 1;
                r.skip_bits(32)?; // num_units_in_decoding_tick
                r.skip_bits(5)?; // buffer_removal_time_length_minus_1
                r.skip_bits(5)?; // frame_presentation_time_length_minus_1
            }
        }

        let initial_display_delay_present_flag = r.read_bit()?;
        let operating_points_cnt_minus_1 = r.read_bits(5)?;

        for i in 0..=operating_points_cnt_minus_1 {
            r.skip_bits(12)?; // operating_point_idc
            let level_idx = r.read_bits(5)? as u8;
            // `seq_tier` syntax exists only for operating points above level index 7.
            let tier = if level_idx > 7 { u8::from(r.read_bit()?) } else { 0 };
            if i == 0 {
                seq_level_idx_0 = level_idx;
                seq_tier_0 = tier;
            }

            if decoder_model_info_present_flag {
                let decoder_model_present_for_this_op = r.read_bit()?;
                if decoder_model_present_for_this_op {
                    // operating_parameters_info() (Section 5.5.5)
                    r.skip_bits(buffer_delay_length)?; // decoder_buffer_delay
                    r.skip_bits(buffer_delay_length)?; // encoder_buffer_delay
                    r.skip_bits(1)?; // low_delay_mode_flag
                }
            }

            if initial_display_delay_present_flag {
                let initial_display_delay_present_for_this_op = r.read_bit()?;
                if initial_display_delay_present_for_this_op {
                    r.skip_bits(4)?; // initial_display_delay_minus_1
                }
            }
        }
    }

    let frame_width_bits_minus_1 = r.read_bits(4)? as u8;
    let frame_height_bits_minus_1 = r.read_bits(4)? as u8;
    // Both dimensions are stored minus one on the wire; expose the decoded pixel counts.
    let max_frame_width = r.read_bits(frame_width_bits_minus_1 + 1)? + 1;
    let max_frame_height = r.read_bits(frame_height_bits_minus_1 + 1)? + 1;

    if !reduced_still_picture_header {
        let frame_id_numbers_present_flag = r.read_bit()?;
        if frame_id_numbers_present_flag {
            r.skip_bits(4)?; // delta_frame_id_length_minus_2
            r.skip_bits(3)?; // additional_frame_id_length_minus_1
        }
    }

    r.skip_bits(1)?; // use_128x128_superblock
    r.skip_bits(1)?; // enable_filter_intra
    r.skip_bits(1)?; // enable_intra_edge_filter

    if !reduced_still_picture_header {
        r.skip_bits(1)?; // enable_interintra_compound
        r.skip_bits(1)?; // enable_masked_compound
        r.skip_bits(1)?; // enable_warped_motion
        r.skip_bits(1)?; // enable_dual_filter
        let enable_order_hint = r.read_bit()?;
        if enable_order_hint {
            r.skip_bits(1)?; // enable_jnt_comp
            r.skip_bits(1)?; // enable_ref_frame_mvs
        }

        let seq_choose_screen_content_tools = r.read_bit()?;
        let seq_force_screen_content_tools = if seq_choose_screen_content_tools {
            2
        } else {
            u8::from(r.read_bit()?)
        };
        if seq_force_screen_content_tools > 0 {
            let seq_choose_integer_mv = r.read_bit()?;
            if !seq_choose_integer_mv {
                r.skip_bits(1)?; // seq_force_integer_mv
            }
        }

        if enable_order_hint {
            r.skip_bits(3)?; // order_hint_bits_minus_1
        }
    }

    r.skip_bits(1)?; // enable_superres
    r.skip_bits(1)?; // enable_cdef
    r.skip_bits(1)?; // enable_restoration

    // color_config() (Section 5.5.2)
    let high_bitdepth = r.read_bit()?;
    let twelve_bit = if seq_profile == 2 && high_bitdepth {
        r.read_bit()?
    } else {
        false
    };
    let bit_depth = if twelve_bit {
        12
    } else if high_bitdepth {
        10
    } else {
        8
    };

    let monochrome = if seq_profile == 1 { false } else { r.read_bit()? };

    let color_description_present_flag = r.read_bit()?;
    let (color_primaries, transfer_characteristics, matrix_coefficients) = if color_description_present_flag {
        (r.read_bits(8)? as u8, r.read_bits(8)? as u8, r.read_bits(8)? as u8)
    } else {
        (CP_UNSPECIFIED, TC_UNSPECIFIED, MC_UNSPECIFIED)
    };

    let (full_range, subsampling_x, subsampling_y, chroma_sample_position) = if monochrome {
        // Monochrome streams still code `color_range` but imply 4:2:0 chroma sampling flags of 1.
        let color_range = r.read_bit()?;
        (color_range, 1u8, 1u8, 0u8)
    } else if color_primaries == CP_BT_709
        && transfer_characteristics == TC_SRGB
        && matrix_coefficients == MC_IDENTITY
    {
        // sRGB identity (BT.709 primaries, sRGB transfer, identity matrix) implies full-range
        // 4:4:4 and omits `color_range` and the subsampling bits from the bitstream.
        (true, 0u8, 0u8, 0u8)
    } else {
        let color_range = r.read_bit()?;
        let (sx, sy) = match seq_profile {
            0 => (1u8, 1u8),
            1 => (0u8, 0u8),
            _ => {
                if bit_depth == 12 {
                    let sx = u8::from(r.read_bit()?);
                    let sy = if sx != 0 { u8::from(r.read_bit()?) } else { 0 };
                    (sx, sy)
                } else {
                    (1u8, 0u8)
                }
            }
        };
        let csp = if sx == 1 && sy == 1 {
            r.read_bits(2)? as u8
        } else {
            0
        };
        (color_range, sx, sy, csp)
    };

    if !monochrome {
        r.skip_bits(1)?; // separate_uv_delta_q
    }
    r.skip_bits(1)?; // film_grain_params_present

    // Build ISO/IEC 14496-15 / AV1-ISOBMFF `av1C` (`AV1CodecConfigurationRecord`).
    // byte0: marker bit 1, version 1 (0x81).
    let byte0 = 0x81u8;
    // byte1: 3-bit seq_profile, 5-bit seq_level_idx_0.
    let byte1 = ((seq_profile & 0x07) << 5) | (seq_level_idx_0 & 0x1F);
    // byte2: seq_tier_0, high_bitdepth, twelve_bit, monochrome, subsampling_x,
    // subsampling_y, 2-bit chroma_sample_position.
    let byte2 = ((seq_tier_0 & 1) << 7)
        | (u8::from(high_bitdepth) << 6)
        | (u8::from(twelve_bit) << 5)
        | (u8::from(monochrome) << 4)
        | ((subsampling_x & 1) << 3)
        | ((subsampling_y & 1) << 2)
        | (chroma_sample_position & 0x03);
    // byte3: reserved zero bits, no initial_presentation_delay.
    let byte3 = 0x00u8;

    let mut av1c = Vec::with_capacity(4 + obu.raw.len() + 8);
    av1c.extend_from_slice(&[byte0, byte1, byte2, byte3]);
    if obu.has_size_field {
        av1c.extend_from_slice(obu.raw);
    } else {
        // Ensure `configOBUs` in `av1C` always has `obu_has_size_field == 1`.
        av1c.push(obu.raw[0] | 0x02);
        if obu.has_extension {
            av1c.push(obu.raw[1]);
        }
        write_leb128(obu.payload.len(), &mut av1c);
        av1c.extend_from_slice(obu.payload);
    }

    Some(Av1SequenceInfo {
        seq_profile,
        seq_level_idx_0,
        seq_tier_0,
        max_frame_width,
        max_frame_height,
        bit_depth,
        monochrome,
        subsampling_x,
        subsampling_y,
        chroma_sample_position,
        color_primaries,
        transfer_characteristics,
        matrix_coefficients,
        full_range,
        av1c,
    })
}

/// Searches `bitstream` for the first `OBU_SEQUENCE_HEADER` and parses its metadata and `av1C`
/// configuration record.
pub fn parse_sequence_header(bitstream: &[u8]) -> Option<Av1SequenceInfo> {
    for obu in obus(bitstream) {
        if obu.obu_type == OBU_SEQUENCE_HEADER {
            return parse_sequence_header_obu(obu);
        }
    }
    None
}

/// Sanitizes an AV1 access unit for VideoToolbox (`av01` sample format) into `out`.
///
/// Strips `OBU_TEMPORAL_DELIMITER` (`2`), `OBU_PADDING` (`15`), and trailing GF(256) FEC `0x00`
/// zero-padding bytes, while preserving `OBU_SEQUENCE_HEADER`, `OBU_FRAME`, `OBU_FRAME_HEADER`,
/// `OBU_TILE_GROUP`, `OBU_METADATA`, etc. Returns `true` when `bitstream` parsed cleanly and `out`
/// is non-empty and contains frame or tile data.
pub fn sanitize_sample_for_vt(bitstream: &[u8], out: &mut Vec<u8>) -> bool {
    out.clear();
    let mut iter = obus(bitstream);
    let mut has_frame_data = false;

    for obu in &mut iter {
        match obu.obu_type {
            OBU_TEMPORAL_DELIMITER | OBU_PADDING => continue,
            OBU_FRAME | OBU_FRAME_HEADER | OBU_TILE_GROUP | OBU_REDUNDANT_FRAME_HEADER | OBU_TILE_LIST => {
                has_frame_data = true;
                out.extend_from_slice(obu.raw);
            }
            _ => {
                out.extend_from_slice(obu.raw);
            }
        }
    }

    if iter.had_error() || !has_frame_data || out.is_empty() {
        out.clear();
        return false;
    }
    true
}

/// Sanitizes an AV1 OBU stream for FFmpeg / dav1d into `out`.
///
/// Preserves `OBU_TEMPORAL_DELIMITER` and all other valid OBUs while stripping trailing GF(256)
/// FEC `0x00` zero-padding bytes. Returns `true` when `bitstream` parsed cleanly and at least one
/// valid OBU was copied.
pub fn sanitize_stream_for_ffmpeg(bitstream: &[u8], out: &mut Vec<u8>) -> bool {
    out.clear();
    let mut iter = obus(bitstream);
    let mut count = 0usize;
    let mut valid_end = 0usize;

    for obu in &mut iter {
        count += 1;
        valid_end += obu.raw.len();
    }

    if iter.had_error() || count == 0 {
        return false;
    }

    out.extend_from_slice(&bitstream[..valid_end]);
    true
}

/// Returns `true` if `bitstream` is a well-formed AV1 OBU stream (optionally followed by trailing
/// `0x00` FEC zero-padding bytes).
pub fn is_av1_obu_stream(bitstream: &[u8]) -> bool {
    if bitstream.is_empty() {
        return false;
    }

    let mut iter = obus(bitstream);
    let mut has_known_obu = false;

    for obu in &mut iter {
        match obu.obu_type {
            OBU_SEQUENCE_HEADER
            | OBU_TEMPORAL_DELIMITER
            | OBU_FRAME_HEADER
            | OBU_TILE_GROUP
            | OBU_METADATA
            | OBU_FRAME
            | OBU_REDUNDANT_FRAME_HEADER
            | OBU_TILE_LIST => {
                if obu.obu_type == OBU_TEMPORAL_DELIMITER && !obu.payload.is_empty() {
                    return false;
                }
                has_known_obu = true;
            }
            OBU_PADDING => {}
            _ => return false,
        }
    }

    has_known_obu && !iter.had_error()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real SVT-AV1 `OBU_SEQUENCE_HEADER` for 320x240, profile 0, level 0, 8-bit 4:2:0.
    const SVT_AV1_SEQ_HDR: &[u8] = &[
        0x0a, 0x0b, 0x02, 0x00, 0x00, 0x05, 0x61, 0xe7, 0xfd, 0xe0, 0x17, 0xc0, 0x02,
    ];

    struct BitWriter {
        buf: Vec<u8>,
        cur: u8,
        used: u8,
    }

    impl BitWriter {
        fn new() -> Self {
            Self {
                buf: Vec::new(),
                cur: 0,
                used: 0,
            }
        }

        fn write_bit(&mut self, bit: bool) {
            self.cur = (self.cur << 1) | u8::from(bit);
            self.used += 1;
            if self.used == 8 {
                self.buf.push(self.cur);
                self.cur = 0;
                self.used = 0;
            }
        }

        fn write_bits(&mut self, value: u32, n: u8) {
            for shift in (0..n).rev() {
                self.write_bit(((value >> shift) & 1) != 0);
            }
        }

        fn write_uvlc(&mut self, value: u32) {
            if value == 0 {
                self.write_bit(true);
                return;
            }
            let v = u64::from(value) + 1;
            let leading_zeros = (63 - v.leading_zeros()) as u8;
            for _ in 0..leading_zeros {
                self.write_bit(false);
            }
            self.write_bit(true);
            let rem = (v - (1u64 << leading_zeros)) as u32;
            self.write_bits(rem, leading_zeros);
        }

        fn finish_with_trailing_bits(mut self) -> Vec<u8> {
            // AV1 trailing_bits(): one `1` bit followed by zero padding to byte boundary.
            self.write_bit(true);
            if self.used > 0 {
                self.cur <<= 8 - self.used;
                self.buf.push(self.cur);
            }
            self.buf
        }
    }

    fn wrap_obu(obu_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![(obu_type << 3) | 0x02];
        write_leb128(payload.len(), &mut out);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn parses_svt_av1_sequence_header_and_builds_av1c() {
        let info = parse_sequence_header(SVT_AV1_SEQ_HDR).expect("valid SVT-AV1 sequence header");
        assert_eq!(info.seq_profile, 0);
        assert_eq!(info.seq_level_idx_0, 0);
        assert_eq!(info.seq_tier_0, 0);
        assert_eq!(info.max_frame_width, 320);
        assert_eq!(info.max_frame_height, 240);
        assert_eq!(info.bit_depth, 8);
        assert!(!info.monochrome);
        assert_eq!(info.subsampling_x, 1);
        assert_eq!(info.subsampling_y, 1);
        assert_eq!(info.chroma_sample_position, 0);
        assert_eq!(info.color_primaries, 2);
        assert_eq!(info.transfer_characteristics, 2);
        assert_eq!(info.matrix_coefficients, 2);
        assert!(!info.full_range);
        assert_eq!(info.color_matrix(), ColorMatrix::Bt709);
        assert_eq!(info.color_range(), ColorRange::Limited);

        assert_eq!(info.av1c.len(), 4 + SVT_AV1_SEQ_HDR.len());
        assert_eq!(&info.av1c[..6], &[0x81, 0x00, 0x0c, 0x00, 0x0a, 0x0b]);
        assert_eq!(&info.av1c[4..], SVT_AV1_SEQ_HDR);
    }

    #[test]
    fn parses_sequence_header_with_timing_decoder_model_and_bt601_full_range() {
        let mut w = BitWriter::new();
        w.write_bits(1, 3); // seq_profile = 1 (High / 4:4:4)
        w.write_bit(false); // still_picture
        w.write_bit(false); // reduced_still_picture_header
        w.write_bit(true); // timing_info_present_flag
        w.write_bits(1, 32); // num_units_in_display_tick
        w.write_bits(60, 32); // time_scale
        w.write_bit(true); // equal_picture_interval
        w.write_uvlc(4); // num_ticks_per_picture_minus_1
        w.write_bit(true); // decoder_model_info_present_flag
        w.write_bits(9, 5); // buffer_delay_length_minus_1 -> 10 bits
        w.write_bits(1, 32); // num_units_in_decoding_tick
        w.write_bits(7, 5); // buffer_removal_time_length_minus_1
        w.write_bits(7, 5); // frame_presentation_time_length_minus_1
        w.write_bit(true); // initial_display_delay_present_flag
        w.write_bits(1, 5); // operating_points_cnt_minus_1 -> 2 operating points
        // Operating point 0:
        w.write_bits(0, 12); // operating_point_idc[0]
        w.write_bits(12, 5); // seq_level_idx[0] = 12 (> 7)
        w.write_bit(true); // seq_tier[0] = 1
        w.write_bit(true); // decoder_model_present_for_this_op[0]
        w.write_bits(100, 10); // decoder_buffer_delay
        w.write_bits(50, 10); // encoder_buffer_delay
        w.write_bit(true); // low_delay_mode_flag
        w.write_bit(true); // initial_display_delay_present_for_this_op[0]
        w.write_bits(3, 4); // initial_display_delay_minus_1[0]
        // Operating point 1:
        w.write_bits(0x101, 12); // operating_point_idc[1]
        w.write_bits(4, 5); // seq_level_idx[1] = 4 (<= 7, no tier bit)
        w.write_bit(false); // decoder_model_present_for_this_op[1]
        w.write_bit(false); // initial_display_delay_present_for_this_op[1]
        // Dimensions: 1920x1080 (11 bits each)
        w.write_bits(10, 4); // frame_width_bits_minus_1
        w.write_bits(10, 4); // frame_height_bits_minus_1
        w.write_bits(1919, 11); // max_frame_width_minus_1
        w.write_bits(1079, 11); // max_frame_height_minus_1
        w.write_bit(true); // frame_id_numbers_present_flag
        w.write_bits(4, 4); // delta_frame_id_length_minus_2
        w.write_bits(2, 3); // additional_frame_id_length_minus_1
        w.write_bit(true); // use_128x128_superblock
        w.write_bit(true); // enable_filter_intra
        w.write_bit(true); // enable_intra_edge_filter
        w.write_bit(true); // enable_interintra_compound
        w.write_bit(true); // enable_masked_compound
        w.write_bit(true); // enable_warped_motion
        w.write_bit(true); // enable_dual_filter
        w.write_bit(true); // enable_order_hint
        w.write_bit(true); // enable_jnt_comp
        w.write_bit(true); // enable_ref_frame_mvs
        w.write_bit(false); // seq_choose_screen_content_tools
        w.write_bit(true); // seq_force_screen_content_tools = 1 (> 0)
        w.write_bit(false); // seq_choose_integer_mv
        w.write_bit(true); // seq_force_integer_mv = 1
        w.write_bits(6, 3); // order_hint_bits_minus_1
        w.write_bit(false); // enable_superres
        w.write_bit(true); // enable_cdef
        w.write_bit(true); // enable_restoration
        // color_config():
        w.write_bit(true); // high_bitdepth -> 10-bit (seq_profile == 1, no monochrome bit)
        w.write_bit(true); // color_description_present_flag
        w.write_bits(6, 8); // color_primaries (BT.601)
        w.write_bits(6, 8); // transfer_characteristics
        w.write_bits(6, 8); // matrix_coefficients (BT.601)
        w.write_bit(true); // color_range = full
        w.write_bit(false); // separate_uv_delta_q
        w.write_bit(false); // film_grain_params_present

        let obu = wrap_obu(OBU_SEQUENCE_HEADER, &w.finish_with_trailing_bits());
        let info = parse_sequence_header(&obu).expect("valid profile-1 sequence header");
        assert_eq!(info.seq_profile, 1);
        assert_eq!(info.seq_level_idx_0, 12);
        assert_eq!(info.seq_tier_0, 1);
        assert_eq!(info.max_frame_width, 1920);
        assert_eq!(info.max_frame_height, 1080);
        assert_eq!(info.bit_depth, 10);
        assert!(!info.monochrome);
        assert_eq!(info.subsampling_x, 0);
        assert_eq!(info.subsampling_y, 0);
        assert_eq!(info.chroma_sample_position, 0);
        assert_eq!(info.matrix_coefficients, 6);
        assert!(info.full_range);
        assert_eq!(info.color_matrix(), ColorMatrix::Bt601);
        assert_eq!(info.color_range(), ColorRange::Full);

        // byte1: (1 << 5) | 12 = 0x2C
        // byte2: tier(1)<<7 | high_bitdepth(1)<<6 | twelve(0)<<5 | mono(0)<<4 | sx(0)<<3 | sy(0)<<2 | csp(0) = 0xC0
        assert_eq!(&info.av1c[..4], &[0x81, 0x2C, 0xC0, 0x00]);
        assert_eq!(&info.av1c[4..], &obu[..]);
    }

    #[test]
    fn parses_reduced_still_picture_profile2_12bit_and_srgb() {
        // Profile 2, reduced still picture header, 12-bit 4:2:2, BT.470BG (mc=5 -> Bt601).
        let mut w = BitWriter::new();
        w.write_bits(2, 3); // seq_profile = 2
        w.write_bit(true); // still_picture
        w.write_bit(true); // reduced_still_picture_header
        w.write_bits(8, 5); // seq_level_idx[0]
        w.write_bits(7, 4); // width_bits = 8
        w.write_bits(7, 4); // height_bits = 8
        w.write_bits(255, 8); // 256
        w.write_bits(127, 8); // 128
        w.write_bit(false); // use_128x128_superblock
        w.write_bit(false); // enable_filter_intra
        w.write_bit(false); // enable_intra_edge_filter
        w.write_bit(false); // enable_superres
        w.write_bit(false); // enable_cdef
        w.write_bit(false); // enable_restoration
        w.write_bit(true); // high_bitdepth
        w.write_bit(true); // twelve_bit -> 12-bit
        w.write_bit(false); // monochrome
        w.write_bit(true); // color_description_present_flag
        w.write_bits(5, 8); // cp
        w.write_bits(5, 8); // tc
        w.write_bits(5, 8); // mc (BT.470BG -> Bt601)
        w.write_bit(false); // color_range = limited
        w.write_bit(true); // subsampling_x = 1
        w.write_bit(false); // subsampling_y = 0 (4:2:2)
        w.write_bit(false); // separate_uv_delta_q
        w.write_bit(false); // film_grain_params_present

        let obu = wrap_obu(OBU_SEQUENCE_HEADER, &w.finish_with_trailing_bits());
        let info = parse_sequence_header(&obu).expect("valid profile-2 12-bit header");
        assert_eq!(info.seq_profile, 2);
        assert_eq!(info.seq_level_idx_0, 8);
        assert_eq!(info.seq_tier_0, 0);
        assert_eq!(info.max_frame_width, 256);
        assert_eq!(info.max_frame_height, 128);
        assert_eq!(info.bit_depth, 12);
        assert_eq!(info.subsampling_x, 1);
        assert_eq!(info.subsampling_y, 0);
        assert_eq!(info.color_matrix(), ColorMatrix::Bt601);
        assert_eq!(info.color_range(), ColorRange::Limited);
        // byte2: tier(0) | high(1)<<6 | twelve(1)<<5 | mono(0) | sx(1)<<3 | sy(0) | csp(0) = 0x68
        assert_eq!(&info.av1c[..4], &[0x81, 0x48, 0x68, 0x00]);

        // Profile 1 sRGB identity (CP=1, TC=13, MC=0): implies full range 4:4:4 with no range bit.
        let mut srgb = BitWriter::new();
        srgb.write_bits(1, 3); // seq_profile = 1
        srgb.write_bit(true); // still_picture
        srgb.write_bit(true); // reduced_still_picture_header
        srgb.write_bits(4, 5); // seq_level_idx[0]
        srgb.write_bits(7, 4); // width_bits = 8
        srgb.write_bits(7, 4); // height_bits = 8
        srgb.write_bits(63, 8); // 64
        srgb.write_bits(63, 8); // 64
        srgb.write_bit(false); // use_128x128_superblock
        srgb.write_bit(false); // enable_filter_intra
        srgb.write_bit(false); // enable_intra_edge_filter
        srgb.write_bit(false); // enable_superres
        srgb.write_bit(false); // enable_cdef
        srgb.write_bit(false); // enable_restoration
        srgb.write_bit(false); // high_bitdepth (8-bit; profile 1 skips monochrome bit)
        srgb.write_bit(true); // color_description_present_flag
        srgb.write_bits(1, 8); // CP_BT_709
        srgb.write_bits(13, 8); // TC_SRGB
        srgb.write_bits(0, 8); // MC_IDENTITY
        srgb.write_bit(false); // separate_uv_delta_q
        srgb.write_bit(false); // film_grain_params_present

        let srgb_obu = wrap_obu(OBU_SEQUENCE_HEADER, &srgb.finish_with_trailing_bits());
        let srgb_info = parse_sequence_header(&srgb_obu).expect("valid sRGB sequence header");
        assert_eq!(srgb_info.max_frame_width, 64);
        assert_eq!(srgb_info.max_frame_height, 64);
        assert!(srgb_info.full_range);
        assert_eq!(srgb_info.subsampling_x, 0);
        assert_eq!(srgb_info.subsampling_y, 0);
        assert_eq!(srgb_info.color_range(), ColorRange::Full);
        assert_eq!(srgb_info.color_matrix(), ColorMatrix::Bt709);
    }

    #[test]
    fn sanitizes_for_vt_and_ffmpeg_stripping_td_padding_and_fec_zeros() {
        let td: &[u8] = &[0x12, 0x00];
        let padding: &[u8] = &[0x7a, 0x02, 0x00, 0x00];
        let frame: &[u8] = &[0x32, 0x04, 0xde, 0xad, 0xbe, 0xef];
        let fec_zeros: &[u8] = &[0x00, 0x00, 0x00, 0x00, 0x00];

        let mut stream = Vec::new();
        stream.extend_from_slice(td);
        stream.extend_from_slice(SVT_AV1_SEQ_HDR);
        stream.extend_from_slice(padding);
        stream.extend_from_slice(frame);
        stream.extend_from_slice(fec_zeros);

        assert!(is_av1_obu_stream(&stream));
        assert!(parse_sequence_header(&stream).is_some());

        // VideoToolbox sanitizer strips TD, OBU_PADDING, and trailing FEC zeros.
        let mut vt_out = vec![0xFF]; // pre-filled to verify clearing
        assert!(sanitize_sample_for_vt(&stream, &mut vt_out));
        let mut expected_vt = Vec::new();
        expected_vt.extend_from_slice(SVT_AV1_SEQ_HDR);
        expected_vt.extend_from_slice(frame);
        assert_eq!(vt_out, expected_vt);

        // FFmpeg sanitizer preserves TD and all valid OBUs while stripping trailing FEC zeros.
        let mut ff_out = vec![0xFF];
        assert!(sanitize_stream_for_ffmpeg(&stream, &mut ff_out));
        let expected_ff = &stream[..stream.len() - fec_zeros.len()];
        assert_eq!(ff_out.as_slice(), expected_ff);

        // Sequence header + TD + padding without frame/tile OBUs is rejected by VT sanitizer.
        let mut no_frame = Vec::new();
        no_frame.extend_from_slice(td);
        no_frame.extend_from_slice(SVT_AV1_SEQ_HDR);
        no_frame.extend_from_slice(padding);
        no_frame.extend_from_slice(fec_zeros);
        assert!(!sanitize_sample_for_vt(&no_frame, &mut vt_out));
        assert!(vt_out.is_empty());
        assert!(sanitize_stream_for_ffmpeg(&no_frame, &mut ff_out));
        assert_eq!(ff_out.as_slice(), &no_frame[..no_frame.len() - fec_zeros.len()]);
    }

    #[test]
    fn handles_extension_header_multibyte_leb128_and_sizeless_final_obu() {
        // OBU_METADATA (5) with extension header (temporal_id=3, spatial_id=1) and 128-byte payload.
        let mut stream = Vec::new();
        let meta_hdr = (OBU_METADATA << 3) | 0x04 | 0x02; // ext=1, has_size=1
        let ext_byte = (3 << 5) | (1 << 3);
        stream.push(meta_hdr);
        stream.push(ext_byte);
        stream.extend_from_slice(&[0x80, 0x01]); // LEB128(128)
        stream.resize(stream.len() + 128, 0x5A);

        // Final OBU_FRAME (6) with obu_has_size_field == 0.
        let sizeless_frame = [OBU_FRAME << 3, 0x11, 0x22, 0x33];
        stream.extend_from_slice(&sizeless_frame);

        let mut iter = obus(&stream);
        let first = iter.next().expect("metadata OBU");
        assert_eq!(first.obu_type, OBU_METADATA);
        assert!(first.has_extension);
        assert_eq!(first.temporal_id, 3);
        assert_eq!(first.spatial_id, 1);
        assert!(first.has_size_field);
        assert_eq!(first.payload.len(), 128);

        let second = iter.next().expect("sizeless final frame OBU");
        assert_eq!(second.obu_type, OBU_FRAME);
        assert!(!second.has_extension);
        assert!(!second.has_size_field);
        assert_eq!(second.payload, &[0x11, 0x22, 0x33]);
        assert_eq!(second.raw, &sizeless_frame);

        assert!(iter.next().is_none());
        assert!(!iter.had_error());
        assert!(is_av1_obu_stream(&stream));
    }

    #[test]
    fn rejects_malformed_and_annex_b_streams() {
        // Annex-B H.264 / HEVC start codes begin with 0x00 (obu_type == 0 before any valid OBU).
        let annex_b = [0x00, 0x00, 0x00, 0x01, 0x67];
        assert!(!is_av1_obu_stream(&annex_b));
        assert!(parse_sequence_header(&annex_b).is_none());
        let mut out = Vec::new();
        assert!(!sanitize_sample_for_vt(&annex_b, &mut out));
        assert!(!sanitize_stream_for_ffmpeg(&annex_b, &mut out));

        // Empty stream.
        assert!(!is_av1_obu_stream(&[]));

        // Forbidden bit set.
        assert!(!is_av1_obu_stream(&[0x8a, 0x00]));

        // Declared LEB128 size exceeds remaining bytes.
        assert!(!is_av1_obu_stream(&[0x32, 0x10, 0x01, 0x02]));

        // Non-zero garbage after a 0x00 byte following a valid OBU is not valid FEC zero-padding.
        assert!(!is_av1_obu_stream(&[0x12, 0x00, 0x00, 0xFF]));

        // Overlong LEB128 (all 8 bytes have continuation bit set).
        assert!(!is_av1_obu_stream(&[
            0x32, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80
        ]));
    }
}
