//! Construct a new CI from typed properties (§§5.2.1, 5.15, 5.4.12).
//! Physical OBUs always use their original bytes via `Av2Obu::encode`.

use wire_codec::{BitWrite, MsbBitWriter};

use super::{Av2AspectRatioIdc, Av2ColorDescription, Av2ContentInterpretation, Av2ScanType};
use crate::{
    errors::Av2CodecResult,
    obu::{Av2Obu, Av2ObuHeader, Av2ObuType},
};

impl Av2ColorDescription {
    fn write(&self, b: &mut MsbBitWriter) -> Av2CodecResult<()> {
        let id = self.ci_color_description_idc.as_u8();
        // §4.11.10 rg(2). The largest allowed selector (127) terminates
        // on the last of the 32 permitted unary decisions.
        for _ in 0..(id >> Self::REMAINDER_BITS) {
            b.write_bit(true);
        }
        b.write_bit(false);
        b.write_bits(
            Self::REMAINDER_BITS,
            u64::from(id) & ((1 << Self::REMAINDER_BITS) - 1),
        )?;
        if let Some(value) = self.explicit {
            b.write_bytes(&[
                value.ci_color_primaries.as_u8(),
                value.ci_transfer_characteristics.as_u8(),
                value.ci_matrix_coefficients.as_u8(),
            ])?;
        }
        b.write_bit(self.ci_full_range_flag);
        Ok(())
    }
}

impl Av2ContentInterpretation {
    /// Build a canonical CI for the same temporal and optional (embedded,
    /// extended) layer as the first picture of its frame unit (§7.3.8.10).
    /// The caller must also check placement and persistence in the stream.
    pub fn to_obu(&self, tlayer_id: u8, extension: Option<(u8, u8)>) -> Av2CodecResult<Av2Obu> {
        let header =
            Av2ObuHeader::try_new(Av2ObuType::ContentInterpretation, tlayer_id, extension)?;
        self.validate_external()?;
        let mut b = MsbBitWriter::new();
        b.write_bits(2, self.ci_scan_type_idc.as_u8().into())?;
        b.write_bit(self.color_description.is_some());
        b.write_bit(self.chroma_positions.is_some());
        b.write_bit(self.aspect_ratio.is_some());
        b.write_bit(self.timing_info.is_some());
        b.write_bits(2, 0)?; // ci_reserved_2bit
        if let Some(color) = self.color_description {
            color.write(&mut b)?;
        }
        if let Some(grid) = self.chroma_positions {
            b.write_uvlc(grid.ci_chroma_sample_position_top.as_u8().into())?;
            if self.ci_scan_type_idc != Av2ScanType::Progressive {
                b.write_uvlc(grid.ci_chroma_sample_position_bottom.as_u8().into())?;
            }
        }
        if let Some(ratio) = self.aspect_ratio {
            b.write_bits(8, ratio.ci_aspect_ratio_idc.as_u8().into())?;
            if ratio.ci_aspect_ratio_idc == Av2AspectRatioIdc::Extended {
                b.write_uvlc(ratio.ci_sar_width)?;
                b.write_uvlc(ratio.ci_sar_height)?;
            }
        }
        if let Some(clock) = self.timing_info {
            b.write_bits(32, clock.num_units_in_display_tick.get().into())?;
            b.write_bits(32, clock.time_scale.get().into())?;
            b.write_bit(clock.num_ticks_per_picture_minus_1.is_some());
            if let Some(ticks) = clock.num_ticks_per_picture_minus_1 {
                b.write_uvlc(ticks)?;
            }
        }
        b.write_bit(false); // obu_extension_flag
        b.write_bit(true); // trailing_one_bit, followed by zero alignment
        Av2Obu::try_new(header, b.into_bytes())
    }
}
