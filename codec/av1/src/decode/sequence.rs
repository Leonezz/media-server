//! Decoder limits applied to the same sequence definition as av1C and OBU indexing.
use super::Av1Error;
pub(super) use crate::seq::Av1SequenceHeader as SequenceHeader;
use crate::seq::{Av1ColorConfig, Av1Profile};

impl Av1ColorConfig {
    pub(super) fn num_planes(&self) -> usize {
        if self.mono_chrome { 1 } else { 3 }
    }
}

pub const MC_IDENTITY: u8 = 0;
pub const MC_BT_709: u8 = 1;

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
    pub(super) fn validate_decode(&self) -> Result<(), Av1Error> {
        if self.seq_profile == Av1Profile::Professional || self.color_config.bit_depth.as_u8() == 12
        {
            return Err(Av1Error::Unsupported(
                "it uses the professional profile (12-bit or 4:2:2)",
            ));
        }
        self.check_size(self.max_frame_width.get(), self.max_frame_height.get())
    }

    /// Refuses a frame size beyond what this decoder makes, or what the stream's level allows.
    pub(super) fn check_size(&self, width: u32, height: u32) -> Result<(), Av1Error> {
        if width > MAX_DIMENSION
            || height > MAX_DIMENSION
            || u64::from(width) * u64::from(height) > crate::decode::MOST_PIXELS as u64
        {
            return Err(Av1Error::TooLarge { width, height });
        }
        if let Some((samples, max_w, max_h)) = level_limits(self.seq_level_idx_0.get())
            && (u64::from(width) * u64::from(height) > samples || width > max_w || height > max_h)
        {
            return Err(Av1Error::TooLarge { width, height });
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) fn test_sequence() -> SequenceHeader {
    // libaom, Main 4:2:0, 16x16. Tests opt into individual coding tools.
    let mut seq =
        SequenceHeader::parse_payload(&[0, 0, 0, 1, 0x9f, 0xf9, 0xb5, 0xf3, 0, 0x80]).unwrap();
    seq.tools = Default::default();
    seq
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(data: &[u8]) -> Result<SequenceHeader, Av1Error> {
        let seq = SequenceHeader::parse_payload(data)?;
        seq.validate_decode()?;
        Ok(seq)
    }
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
        w.put(1, 1); // trailing_one_bit
        w.bytes
    }

    #[test]
    fn a_still_picture_header_is_read() {
        let s = parse(&still_header(75, 51, 31)).unwrap();
        assert_eq!(
            (s.max_frame_width.get(), s.max_frame_height.get()),
            (75, 51)
        );
        assert!(
            s.reduced_still_picture_header && s.tools.enable_filter_intra && s.tools.enable_cdef
        );
        assert_eq!(s.color_config.bit_depth.as_u8(), 8);
        assert!(
            s.color_config.subsampling_x
                && s.color_config.subsampling_y
                && !s.color_config.mono_chrome
        );
        assert_eq!(s.color_config.num_planes(), 3);
        assert_eq!(s.frame_size_bits(), (16, 16));
        assert_eq!(
            s.to_obu().unwrap().payload.as_ref(),
            still_header(75, 51, 31)
        );
    }

    #[test]
    fn sizes_beyond_the_limits_are_refused() {
        assert!(matches!(
            parse(&still_header(20000, 64, 31)),
            Err(Av1Error::TooLarge {
                width: 20000,
                height: 64
            })
        ));
        // A level that sets no limits (31) still can't ask for more pixels than this decoder makes
        assert!(matches!(
            parse(&still_header(16384, 8192, 31)),
            Err(Av1Error::TooLarge {
                width: 16384,
                height: 8192
            })
        ));
        assert!(parse(&still_header(8192, 8192, 31)).is_ok());
        // Level 2.0 allows 2048 across at most
        assert!(parse(&still_header(4000, 16, 0)).is_err());
        assert!(parse(&still_header(640, 200, 0)).is_ok());
    }

    #[test]
    fn short_headers_are_truncated() {
        let full = still_header(64, 48, 31);
        for n in 0..full.len() - 1 {
            assert!(parse(&full[..n]).is_err(), "{n} bytes");
        }
    }
}
