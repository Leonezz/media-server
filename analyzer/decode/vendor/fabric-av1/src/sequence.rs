//! The sequence header OBU (section 5.5): the stream's profile, size limits, tools and colour format.

use crate::Av1Error;
use crate::bits::BitReader;

/// How a stream's colours are described, from its sequence header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct ColorConfig {
    pub bit_depth: u8,
    pub mono_chrome: bool,
    pub color_primaries: u8,
    pub transfer_characteristics: u8,
    pub matrix_coefficients: u8,
    /// Full range (0 to 255) when true, limited (16 to 235) when false.
    pub color_range: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub separate_uv_delta_q: bool,
}

impl ColorConfig {
    pub fn num_planes(&self) -> usize {
        if self.mono_chrome { 1 } else { 3 }
    }
}

pub const MC_IDENTITY: u8 = 0;
pub const MC_BT_709: u8 = 1;
const CP_BT_709: u8 = 1;
const TC_SRGB: u8 = 13;
pub const SELECT: u8 = 2;

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SequenceHeader {
    pub profile: u8,
    pub still_picture: bool,
    pub reduced_still_picture_header: bool,
    pub operating_point_idc: u32,
    pub level_idx: u8,
    pub decoder_model_info_present: bool,
    pub equal_picture_interval: bool,
    pub buffer_removal_time_length: u32,
    pub frame_presentation_time_length: u32,
    /// Per operating point: whether it has a decoder model, and its idc.
    pub op_decoder_model: Vec<(bool, u32)>,
    pub frame_width_bits: u32,
    pub frame_height_bits: u32,
    pub max_frame_width: u32,
    pub max_frame_height: u32,
    pub frame_id_numbers_present: bool,
    pub delta_frame_id_length: u32,
    pub additional_frame_id_length: u32,
    pub use_128x128_superblock: bool,
    pub enable_filter_intra: bool,
    pub enable_intra_edge_filter: bool,
    pub enable_interintra_compound: bool,
    pub enable_masked_compound: bool,
    pub enable_warped_motion: bool,
    pub enable_dual_filter: bool,
    pub enable_order_hint: bool,
    pub enable_jnt_comp: bool,
    pub enable_ref_frame_mvs: bool,
    pub seq_force_screen_content_tools: u8,
    pub seq_force_integer_mv: u8,
    pub order_hint_bits: u32,
    pub enable_superres: bool,
    pub enable_cdef: bool,
    pub enable_restoration: bool,
    pub color: ColorConfig,
    pub film_grain_params_present: bool,
}

/// The largest picture each level allows: samples, width and height (Annex A), or `None` for levels without
/// limits (31) or not yet defined.
fn level_limits(level_idx: u8) -> Option<(u64, u32, u32)> {
    Some(match level_idx {
        0 => (147_456, 2048, 1152),
        1 => (278_784, 2816, 1584),
        4 => (665_856, 4352, 2448),
        5 => (1_065_024, 5504, 3096),
        8 | 9 => (2_359_296, 6144, 3456),
        12..=15 => (8_912_896, 8192, 4352),
        16..=19 => (35_651_584, 16384, 8704),
        _ => return None,
    })
}

/// The largest frame this decoder makes, either way.
pub const MAX_DIMENSION: u32 = 16384;

impl SequenceHeader {
    pub fn parse(data: &[u8]) -> Result<SequenceHeader, Av1Error> {
        let mut r = BitReader::new(data);
        let mut s = SequenceHeader {
            profile: r.f(3) as u8,
            ..Default::default()
        };
        if s.profile > 2 {
            return Err(Av1Error::Unsupported(
                "its profile is one this decoder doesn't know",
            ));
        }
        s.still_picture = r.flag();
        s.reduced_still_picture_header = r.flag();
        if s.reduced_still_picture_header {
            s.level_idx = r.f(5) as u8;
            s.op_decoder_model = vec![(false, 0)];
        } else {
            let timing_info_present = r.flag();
            if timing_info_present {
                r.f(32); // num_units_in_display_tick
                r.f(32); // time_scale
                s.equal_picture_interval = r.flag();
                if s.equal_picture_interval {
                    r.uvlc();
                }
                s.decoder_model_info_present = r.flag();
            }
            let mut buffer_delay_length = 0;
            if s.decoder_model_info_present {
                buffer_delay_length = r.f(5) + 1;
                r.f(32); // num_units_in_decoding_tick
                s.buffer_removal_time_length = r.f(5) + 1;
                s.frame_presentation_time_length = r.f(5) + 1;
            }
            let initial_display_delay_present = r.flag();
            let count = r.f(5) + 1;
            for i in 0..count {
                let idc = r.f(12);
                let level = r.f(5) as u8;
                if level > 7 {
                    r.f(1); // seq_tier
                }
                let mut model = false;
                if s.decoder_model_info_present {
                    model = r.flag();
                    if model {
                        r.f(buffer_delay_length); // decoder_buffer_delay
                        r.f(buffer_delay_length); // encoder_buffer_delay
                        r.f(1); // low_delay_mode_flag
                    }
                }
                if initial_display_delay_present && r.flag() {
                    r.f(4);
                }
                s.op_decoder_model.push((model, idc));
                if i == 0 {
                    // Operating point 0, the whole stream as its encoder meant it
                    s.operating_point_idc = idc;
                    s.level_idx = level;
                }
            }
        }
        s.frame_width_bits = r.f(4) + 1;
        s.frame_height_bits = r.f(4) + 1;
        s.max_frame_width = r.f(s.frame_width_bits) + 1;
        s.max_frame_height = r.f(s.frame_height_bits) + 1;
        if !s.reduced_still_picture_header {
            s.frame_id_numbers_present = r.flag();
        }
        if s.frame_id_numbers_present {
            s.delta_frame_id_length = r.f(4) + 2;
            s.additional_frame_id_length = r.f(3) + 1;
            if s.additional_frame_id_length + s.delta_frame_id_length > 16 {
                return Err(Av1Error::Corrupt("frame IDs exceed 16 bits"));
            }
        }
        s.use_128x128_superblock = r.flag();
        s.enable_filter_intra = r.flag();
        s.enable_intra_edge_filter = r.flag();
        if s.reduced_still_picture_header {
            s.seq_force_screen_content_tools = SELECT;
            s.seq_force_integer_mv = SELECT;
        } else {
            s.enable_interintra_compound = r.flag();
            s.enable_masked_compound = r.flag();
            s.enable_warped_motion = r.flag();
            s.enable_dual_filter = r.flag();
            s.enable_order_hint = r.flag();
            if s.enable_order_hint {
                s.enable_jnt_comp = r.flag();
                s.enable_ref_frame_mvs = r.flag();
            }
            s.seq_force_screen_content_tools = if r.flag() { SELECT } else { r.f(1) as u8 };
            s.seq_force_integer_mv = if s.seq_force_screen_content_tools > 0 {
                if r.flag() { SELECT } else { r.f(1) as u8 }
            } else {
                SELECT
            };
            if s.enable_order_hint {
                s.order_hint_bits = r.f(3) + 1;
            }
        }
        s.enable_superres = r.flag();
        s.enable_cdef = r.flag();
        s.enable_restoration = r.flag();
        s.color = color_config(&mut r, s.profile)?;
        s.film_grain_params_present = r.flag();
        if r.overrun() {
            return Err(Av1Error::Truncated);
        }
        s.check_size(s.max_frame_width, s.max_frame_height)?;
        Ok(s)
    }

    /// Refuses a frame size beyond what this decoder makes, or what the stream's level allows.
    pub fn check_size(&self, width: u32, height: u32) -> Result<(), Av1Error> {
        if width > MAX_DIMENSION
            || height > MAX_DIMENSION
            || u64::from(width) * u64::from(height) > crate::MOST_PIXELS as u64
        {
            return Err(Av1Error::TooLarge { width, height });
        }
        if let Some((samples, max_w, max_h)) = level_limits(self.level_idx)
            && (u64::from(width) * u64::from(height) > samples || width > max_w || height > max_h)
        {
            return Err(Av1Error::TooLarge { width, height });
        }
        Ok(())
    }
}

fn color_config(r: &mut BitReader, profile: u8) -> Result<ColorConfig, Av1Error> {
    let mut c = ColorConfig::default();
    let high_bitdepth = r.flag();
    c.bit_depth = if profile == 2 && high_bitdepth {
        if r.flag() { 12 } else { 10 }
    } else if high_bitdepth {
        10
    } else {
        8
    };
    c.mono_chrome = if profile == 1 { false } else { r.flag() };
    let description_present = r.flag();
    if description_present {
        c.color_primaries = r.f(8) as u8;
        c.transfer_characteristics = r.f(8) as u8;
        c.matrix_coefficients = r.f(8) as u8;
    } else {
        c.color_primaries = 2;
        c.transfer_characteristics = 2;
        c.matrix_coefficients = 2;
    }
    if c.mono_chrome {
        c.color_range = r.flag();
        c.subsampling_x = true;
        c.subsampling_y = true;
        return Ok(c);
    } else if c.color_primaries == CP_BT_709
        && c.transfer_characteristics == TC_SRGB
        && c.matrix_coefficients == MC_IDENTITY
    {
        c.color_range = true;
    } else {
        c.color_range = r.flag();
        match profile {
            0 => (c.subsampling_x, c.subsampling_y) = (true, true),
            1 => {}
            _ => {
                if c.bit_depth == 12 {
                    c.subsampling_x = r.flag();
                    if c.subsampling_x {
                        c.subsampling_y = r.flag();
                    }
                } else {
                    c.subsampling_x = true;
                }
            }
        }
        if c.subsampling_x && c.subsampling_y {
            r.f(2); // chroma_sample_position
        }
    }
    c.separate_uv_delta_q = r.flag();
    if profile == 2 || c.bit_depth == 12 {
        return Err(Av1Error::Unsupported(
            "it uses the professional profile (12-bit or 4:2:2)",
        ));
    }
    if profile == 1 && (c.subsampling_x || c.subsampling_y) {
        return Err(Av1Error::Corrupt(
            "its sequence header's colour format doesn't fit its profile",
        ));
    }
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes bits most significant first, for making headers by hand.
    pub struct BitWriter {
        pub bytes: Vec<u8>,
        bits: usize,
    }

    impl BitWriter {
        pub fn new() -> BitWriter {
            BitWriter {
                bytes: Vec::new(),
                bits: 0,
            }
        }

        pub fn put(&mut self, n: u32, value: u32) {
            for i in (0..n).rev() {
                if self.bits.is_multiple_of(8) {
                    self.bytes.push(0);
                }
                let bit = ((value >> i) & 1) as u8;
                let last = self.bytes.len() - 1;
                self.bytes[last] |= bit << (7 - self.bits % 8);
                self.bits += 1;
            }
        }
    }

    /// A reduced still-picture sequence header: profile 0, 8-bit 4:2:0, the given size.
    fn still_header(width: u32, height: u32, level: u32) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.put(3, 0); // profile
        w.put(1, 1); // still_picture
        w.put(1, 1); // reduced_still_picture_header
        w.put(5, level);
        w.put(4, 15); // frame_width_bits_minus_1
        w.put(4, 15);
        w.put(16, width - 1);
        w.put(16, height - 1);
        w.put(1, 0); // 64x64 superblocks
        w.put(1, 1); // enable_filter_intra
        w.put(1, 1); // enable_intra_edge_filter
        w.put(1, 0); // superres
        w.put(1, 1); // cdef
        w.put(1, 1); // restoration
        w.put(1, 0); // high_bitdepth
        w.put(1, 0); // mono_chrome
        w.put(1, 0); // color_description_present_flag
        w.put(1, 0); // color_range
        w.put(2, 0); // chroma_sample_position
        w.put(1, 0); // separate_uv_delta_q
        w.put(1, 0); // film_grain_params_present
        w.bytes
    }

    #[test]
    fn a_still_picture_header_is_read() {
        let s = SequenceHeader::parse(&still_header(75, 51, 31)).unwrap();
        assert_eq!((s.max_frame_width, s.max_frame_height), (75, 51));
        assert!(s.reduced_still_picture_header && s.enable_filter_intra && s.enable_cdef);
        assert_eq!(s.color.bit_depth, 8);
        assert!(s.color.subsampling_x && s.color.subsampling_y && !s.color.mono_chrome);
        assert_eq!(s.color.num_planes(), 3);
        assert_eq!(s.seq_force_screen_content_tools, SELECT);
    }

    #[test]
    fn sizes_beyond_the_limits_are_refused() {
        assert_eq!(
            SequenceHeader::parse(&still_header(20000, 64, 31)),
            Err(Av1Error::TooLarge {
                width: 20000,
                height: 64
            })
        );
        // A level that sets no limits (31) still can't ask for more pixels than this decoder makes
        assert_eq!(
            SequenceHeader::parse(&still_header(16384, 8192, 31)),
            Err(Av1Error::TooLarge {
                width: 16384,
                height: 8192
            })
        );
        assert!(SequenceHeader::parse(&still_header(8192, 8192, 31)).is_ok());
        // Level 2.0 allows 2048 across at most
        assert!(SequenceHeader::parse(&still_header(4000, 16, 0)).is_err());
        assert!(SequenceHeader::parse(&still_header(640, 200, 0)).is_ok());
    }

    #[test]
    fn short_headers_are_truncated() {
        let full = still_header(64, 48, 31);
        for n in 0..full.len() - 1 {
            assert!(SequenceHeader::parse(&full[..n]).is_err(), "{n} bytes");
        }
    }
}
