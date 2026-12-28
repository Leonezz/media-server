//! QuickTime image descriptions for JPEG and the six conventional ProRes
//! formats. Motion JPEG A/B and ProRes RAW have different sample layouts.
use crate::{
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{encode_raw_box, finish_exact_sub},
};
use bytes::Bytes;
use wire_codec::{ByteCursor, ByteWriter, InspectLabel, WireSchema};

/// Entries with an ImageDescription and no required decoder-record box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuickTimeVideoKind {
    Jpeg,
    ProRes(ProResSampleEntryKind),
}

impl QuickTimeVideoKind {
    pub fn from_fourcc(format: FourCC) -> Option<Self> {
        match format {
            FourCC::JPEG => Some(Self::Jpeg),
            _ => ProResSampleEntryKind::from_fourcc(format).map(Self::ProRes),
        }
    }

    pub const fn fourcc(self) -> FourCC {
        match self {
            Self::Jpeg => FourCC::JPEG,
            Self::ProRes(kind) => kind.fourcc(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
pub enum ProResSampleEntryKind {
    Apco,
    Apcs,
    Apcn,
    Apch,
    Ap4h,
    Ap4x,
}

impl ProResSampleEntryKind {
    pub const fn from_fourcc(format: FourCC) -> Option<Self> {
        match format {
            FourCC::APCO => Some(Self::Apco),
            FourCC::APCS => Some(Self::Apcs),
            FourCC::APCN => Some(Self::Apcn),
            FourCC::APCH => Some(Self::Apch),
            FourCC::AP4H => Some(Self::Ap4h),
            FourCC::AP4X => Some(Self::Ap4x),
            _ => None,
        }
    }

    pub const fn fourcc(self) -> FourCC {
        match self {
            Self::Apco => FourCC::APCO,
            Self::Apcs => FourCC::APCS,
            Self::Apcn => FourCC::APCN,
            Self::Apch => FourCC::APCH,
            Self::Ap4h => FourCC::AP4H,
            Self::Ap4x => FourCC::AP4X,
        }
    }
}

/// Supplementary fields in a QuickTime image description. ISO visual
/// sample entries reserve the same header positions. The optional global
/// header is preserved without assuming a particular codec grammar.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::QTFF)]
pub struct QuickTimeImageDescription {
    /// Version of the image description format.
    pub version: u16,
    /// Revision level of the image description, normally zero.
    pub revision_level: u16,
    /// Four-byte identifier of the vendor that compressed the image.
    pub vendor: [u8; 4],
    /// Requested quality of temporal compression, on a scale from 0 to 1023.
    pub temporal_quality: u32,
    /// Requested quality of spatial compression, on a scale from 0 to 1024.
    pub spatial_quality: u32,
    /// Compressed image size in bytes, set to zero for a movie sample description.
    pub data_size: u32,
    /// Identifier of the colour table, with minus one selecting the default and zero indicating an appended table.
    pub color_table_id: i16,
    /// QuickTime alpha interpretation code, including straight and premultiplied alpha modes.
    #[wire(direct_only, spec = media_standards::QT_CONSTANTS)]
    pub alpha_mode: Option<u32>,
    /// Codec initialization bytes in the glbl extension, shared by samples using the description.
    #[wire(direct_only, spec = media_standards::FFMPEG_MOVENC_8)]
    pub global_header: Option<Bytes>,
    #[wire(skip)]
    pub terminated: bool,
}

impl Default for QuickTimeImageDescription {
    fn default() -> Self {
        Self {
            version: 0,
            revision_level: 0,
            vendor: [0; 4],
            temporal_quality: 0,
            spatial_quality: 0,
            data_size: 0,
            color_table_id: -1,
            alpha_mode: None,
            global_header: None,
            terminated: false,
        }
    }
}

impl QuickTimeImageDescription {
    pub(super) fn read_prefix(&mut self, c: &mut impl ByteCursor) -> Mp4FormatResult<()> {
        let f = Self::F;
        self.version = c.u16_be(f.version)?;
        self.revision_level = c.u16_be(f.revision_level)?;
        self.vendor = c.array::<4>(f.vendor)?;
        self.temporal_quality = c.u32_be(f.temporal_quality)?;
        self.spatial_quality = c.u32_be(f.spatial_quality)?;
        Ok(())
    }

    pub(super) fn write_prefix(&self, w: &mut ByteWriter<'_>) {
        w.write_u16_be(self.version);
        w.write_u16_be(self.revision_level);
        w.write_slice(&self.vendor);
        w.write_u32_be(self.temporal_quality);
        w.write_u32_be(self.spatial_quality);
    }

    pub(super) fn read_extension(
        &mut self,
        parent: FourCC,
        t: FourCC,
        sub: &mut impl ByteCursor,
    ) -> Mp4FormatResult<()> {
        let fields = Self::F;
        match t {
            FourCC::ALMO if self.alpha_mode.is_none() => {
                self.alpha_mode = Some(sub.u32_be(fields.alpha_mode)?);
                finish_exact_sub(sub)?;
            }
            FourCC::GLBL if self.global_header.is_none() => {
                self.global_header = Some(sub.remaining_bytes(fields.global_header));
            }
            FourCC::GLBL | FourCC::ALMO => {
                return Err(Mp4FormatError::InvalidField {
                    box_type: parent,
                    field: "extension",
                    reason: format!("duplicate {t} box"),
                });
            }
            _ => sub.advance(super::SampleEntry::F.unknown_box, sub.remaining())?,
        }

        Ok(())
    }
    pub(super) fn write_extensions(&self, w: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        if let Some(mode) = self.alpha_mode {
            w.write_slice(&encode_raw_box(FourCC::ALMO, &mode.to_be_bytes())?);
        }
        if let Some(bytes) = &self.global_header {
            w.write_slice(&encode_raw_box(FourCC::GLBL, bytes)?);
        }
        if self.terminated {
            w.write_u32_be(0);
        }

        Ok(())
    }
}
