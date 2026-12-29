use wire_codec::{BitEncode, BitWrite};

use crate::errors::AACCodecError;

use super::{ChannelElement, MatrixMixdownIdx, ProgramConfigElement, ValidCCElement};

impl BitEncode for MatrixMixdownIdx {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(2, self.matrix_mixdown_idx as u64)?;
        writer.write_bit(self.pseudo_surround_enable);
        Ok(())
    }
}

impl BitEncode for ChannelElement {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bit(self.is_cpe);
        writer.write_bits(4, self.tag_select as u64)?;
        Ok(())
    }
}

impl BitEncode for ValidCCElement {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bit(self.is_ind_sw);
        writer.write_bits(4, self.tag_select as u64)?;
        Ok(())
    }
}

impl BitEncode for ProgramConfigElement {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        for cc in &self.valid_cc_elements {
            self.object_type.check_coupling(cc.is_ind_sw)?;
        }
        let obj: u8 = self.object_type.into();
        let sfi: u8 = self.sampling_frequency_index.into();
        writer.write_bits(4, self.element_instance_tag as u64)?;
        writer.write_bits(2, obj as u64)?;
        writer.write_bits(4, sfi as u64)?;
        writer.write_bits(4, self.front_channel_elements.len() as u64)?;
        writer.write_bits(4, self.side_channel_elements.len() as u64)?;
        writer.write_bits(4, self.back_channel_elements.len() as u64)?;
        writer.write_bits(2, self.lfe_element_tag_select.len() as u64)?;
        writer.write_bits(3, self.assoc_data_element_tag_select.len() as u64)?;
        writer.write_bits(4, self.valid_cc_elements.len() as u64)?;

        if let Some(mono) = self.mono_mixdown_element_number {
            writer.write_bit(true);
            writer.write_bits(4, mono as u64)?;
        } else {
            writer.write_bit(false);
        }
        if let Some(stereo) = self.stereo_mixdown_element_number {
            writer.write_bit(true);
            writer.write_bits(4, stereo as u64)?;
        } else {
            writer.write_bit(false);
        }
        if let Some(matrix) = self.matrix_mix_down_idx {
            writer.write_bit(true);
            matrix.encode_bits(writer)?;
        } else {
            writer.write_bit(false);
        }

        for item in &self.front_channel_elements {
            item.encode_bits(writer)?;
        }
        for item in &self.side_channel_elements {
            item.encode_bits(writer)?;
        }
        for item in &self.back_channel_elements {
            item.encode_bits(writer)?;
        }
        for &item in &self.lfe_element_tag_select {
            writer.write_bits(4, item as u64)?;
        }
        for &item in &self.assoc_data_element_tag_select {
            writer.write_bits(4, item as u64)?;
        }
        for item in &self.valid_cc_elements {
            item.encode_bits(writer)?;
        }

        writer.byte_align_zero();
        writer.write_bits(8, self.comment_field_data.len() as u64)?;
        writer.write_bytes(&self.comment_field_data)?;
        Ok(())
    }
}
