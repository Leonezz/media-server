//! Extended pixel information as used by AV2-ISOBMFF §3.2.3.2. The
//! referenced MPEG proposal puts *all* depths before the channel records.

use bytes::Buf;
use codec_av2::{
    assembly::{Av2CodedFrame, Av2TemporalUnit},
    content::Av2ChromaPosition,
    lcr::{Av2LcrAuxiliaryType, Av2LcrLayerType},
    seq::{Av2BitDepth, Av2ChromaFormat, Av2SequenceHeaderPrefix},
};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode,
    WireEncode, WireInspect, WireSchema,
};

use super::{Av2CodecConfiguration, Av2SampleEntryKind};
use crate::{
    boxes::{ColourType, VisualSampleExtensions, stsd::read_cstr},
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::FullBoxHeader,
};

const PIXI_VERSION: u8 = 0;
const EXTENDED_CHANNELS: u32 = 1;
const OTHER_FLAG_BITS: u32 = 23;
const UNSIGNED_INTEGER: u8 = 0;
const CHANNEL_IDC_BITS: u32 = 3;
const COMPONENT_FORMAT_BITS: u32 = 2;
const SUBSAMPLING_BITS: u32 = 4;

fn invalid(field: &'static str, reason: &'static str) -> Mp4FormatError {
    Mp4FormatError::InvalidField {
        box_type: FourCC::PIXI,
        field,
        reason: reason.into(),
    }
}

/// Channel identity, independent of its position in the array.
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "mp4.pixi.channel_idc", spec = media_standards::MPEG_W25891, clause = "12.1.10.3")]
#[repr(u8)]
pub enum PixelChannelId {
    #[inspect(value = 0)]
    Unused = 0,
    #[inspect(value = 1, status = unspecified)]
    Unspecified = 1,
    #[inspect(value = 2)]
    FirstColour = 2,
    #[inspect(value = 3)]
    SecondColour = 3,
    #[inspect(value = 4)]
    ThirdColour = 4,
    #[inspect(value = 5)]
    Alpha = 5,
    #[inspect(value = 6)]
    Depth = 6,
    #[inspect(value = 7)]
    FourthColour = 7,
}

impl PixelChannelId {
    const ALL: [Self; 1 << CHANNEL_IDC_BITS] = [
        Self::Unused,
        Self::Unspecified,
        Self::FirstColour,
        Self::SecondColour,
        Self::ThirdColour,
        Self::Alpha,
        Self::Depth,
        Self::FourthColour,
    ];

    pub(crate) fn is_colour(self) -> bool {
        matches!(
            self,
            Self::FirstColour | Self::SecondColour | Self::ThirdColour | Self::FourthColour
        )
    }

    fn check_alpha(self, has_alpha: bool) -> Mp4FormatResult<Self> {
        if self == Self::Alpha && has_alpha {
            return Err(invalid("channel_idc", "duplicate alpha channel"));
        }
        Ok(self)
    }
}

// MPEG w25891 delegates the component representation to ISO/IEC
// 23001-17:2024 Table 2. The AV2 binding further requires code zero.
wire_codec::value_table! {
    PixelComponentFormat, "mp4.pixi.component_format", media_standards::MPEG_W25891, "12.1.10.3",
    [
        (Exact(UNSIGNED_INTEGER as u64), Assigned, "UnsignedInteger", "Unsigned samples with the declared channel depth, required for AV2."),
        (Exact(1), Assigned, "BinaryFloat", "IEEE 754 binary floating-point component, excluded by AV2."),
        (Exact(2), Assigned, "Complex", "Equal-width real and imaginary floating-point components, excluded by AV2."),
        (Exact(3), Reserved, "Reserved", "Reserved in ISO/IEC 23001-17:2024 Table 2 and excluded by AV2."),
    ]
}

wire_codec::value_table! {
    SubsamplingType, "mp4.pixi.subsampling_type", media_standards::MPEG_W25891, "12.1.10.3",
    [
        (Exact(PixelSubsampling::FULL as u64), Assigned, "Full", "Full horizontal and vertical resolution (4:4:4)."),
        (Exact(PixelSubsampling::YUV422 as u64), Assigned, "HalfHorizontal", "Half horizontal resolution (4:2:2)."),
        (Exact(PixelSubsampling::YUV420 as u64), Assigned, "HalfBoth", "Half horizontal and vertical resolution (4:2:0)."),
        (Exact(3), Assigned, "QuarterHorizontal", "Quarter horizontal resolution (4:1:1)."),
        (Exact(4), Assigned, "HalfVertical", "Half vertical resolution (4:4:0)."),
        (Range(5, 15), Reserved, "Reserved", "Reserved sampling factors."),
    ]
}

/// Both four-bit code points are preserved, including reserved combinations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "pixel_subsampling", spec = media_standards::MPEG_W25891, syntax = "12.1.10.2", semantics = "12.1.10.3")]
pub struct PixelSubsampling {
    /// Horizontal and vertical sampling factors relative to the reference grid.
    #[wire(values = SubsamplingType)]
    pub subsampling_type: u8,
    /// Sample centre from the row selected by subsampling_type in Table XX2. For 4:2:0, codes 0 to 5 mean left, centre, top left, top, bottom left and bottom. Codes 6 to 15 are reserved.
    #[wire(domain = Contextual)]
    pub subsampling_location: u8,
}

impl PixelSubsampling {
    const FULL: u8 = 0;
    const YUV422: u8 = 1;
    const YUV420: u8 = 2;

    /// MPEG w25891 Table XX2 and AV2 §6.14 use the same six offsets for
    /// 4:2:0. Only the two horizontal positions have AV2 codes for 4:2:2.
    pub fn for_av2_chroma(
        format: Av2ChromaFormat,
        position: Av2ChromaPosition,
    ) -> Mp4FormatResult<Self> {
        use Av2ChromaPosition::{Center, Left, Unspecified};
        let subsampling_type = match (format, position) {
            (Av2ChromaFormat::Yuv422, Left | Center) => Self::YUV422,
            (Av2ChromaFormat::Yuv420, p) if p != Unspecified => Self::YUV420,
            _ => {
                return Err(invalid(
                    "subsampling_location",
                    "AV2 chroma location does not apply to this sampling grid",
                ));
            }
        };
        Ok(Self {
            subsampling_type,
            subsampling_location: position.as_u8(),
        })
    }

    /// MPEG w25891 Table XX2 maps all six defined positions of type 0
    /// to the same (0, 0) offset. Reserved positions do not establish a grid.
    pub fn is_full_resolution(self) -> bool {
        self.subsampling_type == Self::FULL
            && self.subsampling_location <= Av2ChromaPosition::Bottom.as_u8()
    }

    fn av2_chroma_position(self) -> Mp4FormatResult<Option<Av2ChromaPosition>> {
        use Av2ChromaPosition::{Bottom, BottomLeft, Center, Left, Top, TopLeft};
        if self.is_full_resolution() {
            return Ok(None);
        }
        let pos = Av2ChromaPosition::try_from(self.subsampling_location).ok();
        // The vertical location digits have no effect on the 4:2:2 grid.
        match (self.subsampling_type, pos) {
            (Self::YUV422, Some(Left | TopLeft | BottomLeft)) => Ok(Some(Left)),
            (Self::YUV422, Some(Center | Top | Bottom)) => Ok(Some(Center)),
            (Self::YUV420, Some(p)) if p != Av2ChromaPosition::Unspecified => Ok(Some(p)),
            _ => Err(invalid(
                "subsampling_location",
                "no AV2 chroma location for this pixel grid",
            )),
        }
    }
}

/// An AV2 channel always carries unsigned integers.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "pixel_channel", spec = media_standards::MPEG_W25891, syntax = "12.1.10.2", semantics = "12.1.10.3", reference(spec = media_standards::AV2_ISOBMFF_20261221, role = constraint, clause = "3.2.3.2"))]
#[wire_scope(descriptor, doc = "Packed channel descriptor.")]
#[wire_transient(reserved, domain = Reserved, doc = "Reserved zero bit.")]
#[wire_transient(component_format, values = PixelComponentFormat, doc = "Component representation for this channel. AV2 requires code 0 (unsigned integer).")]
#[wire_transient(subsampling_flag, domain = Flag, doc = "One includes sampling factors and a location. Zero omits both fields.")]
#[wire_transient(channel_label_flag, domain = Flag, doc = "One adds a NUL-terminated channel label. Zero omits the label.")]
pub struct Av2PixelChannel {
    /// Meaning of this component.
    #[wire(values = PixelChannelId)]
    pub channel_idc: PixelChannelId,
    /// Explicit sampling pattern, when signalled.
    #[wire(domain = Structure)]
    pub subsampling: Option<PixelSubsampling>,
    /// NUL-terminated UTF-8 description, without the terminator.
    #[wire(domain = Text)]
    pub channel_label: Option<String>,
}

impl Av2PixelChannel {
    fn read(c: &mut impl ByteCursor, has_alpha: bool) -> Mp4FormatResult<Self> {
        let f = Self::F;
        let (channel_idc, subsampled, labelled) =
            c.msb_fields::<1, _, _, Mp4FormatError, _>(f.descriptor, |b| {
                let id = b.try_map_bits(f.channel_idc, CHANNEL_IDC_BITS, |code| {
                    PixelChannelId::ALL[code as usize].check_alpha(has_alpha)
                })?;
                if b.bit(f.reserved)? {
                    return Err(b.field_error(f.reserved, invalid("reserved", "expected zero")));
                }
                if b.u8_bits(f.component_format, COMPONENT_FORMAT_BITS)? != UNSIGNED_INTEGER {
                    return Err(b.field_error(
                        f.component_format,
                        invalid("component_format", "expected unsigned integers"),
                    ));
                }
                Ok((id, b.bit(f.subsampling_flag)?, b.bit(f.channel_label_flag)?))
            })?;
        let subsampling = if subsampled {
            let sf = PixelSubsampling::F;
            Some(
                c.msb_fields::<1, _, _, Mp4FormatError, _>(f.subsampling, |b| {
                    Ok(PixelSubsampling {
                        subsampling_type: b.u8_bits(sf.subsampling_type, SUBSAMPLING_BITS)?,
                        subsampling_location: b
                            .u8_bits(sf.subsampling_location, SUBSAMPLING_BITS)?,
                    })
                })?,
            )
        } else {
            None
        };
        let channel_label = if labelled {
            Some(
                read_cstr(c, f.channel_label, FourCC::PIXI, "channel_label")
                    .map_err(|err| c.field_error(f.channel_label, err))?,
            )
        } else {
            None
        };
        Ok(Self {
            channel_idc,
            subsampling,
            channel_label,
        })
    }

    fn write(&self, w: &mut ByteWriter<'_>) {
        w.write_u8(
            ((self.channel_idc as u8) << (u8::BITS - CHANNEL_IDC_BITS))
                | (u8::from(self.subsampling.is_some()) << 1)
                | u8::from(self.channel_label.is_some()),
        );
        if let Some(s) = self.subsampling {
            w.write_u8((s.subsampling_type << SUBSAMPLING_BITS) | s.subsampling_location);
        }
        if let Some(label) = &self.channel_label {
            w.write_slice(label.as_bytes());
            w.write_u8(0);
        }
    }
}

/// The direct, extended pixi child of an AV2 sample entry. All channels
/// describe one layer, hence share a single AV2 depth.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "pixi", spec = media_standards::MPEG_W25891, syntax = "12.1.10.2", semantics = "12.1.10.3", reference(spec = media_standards::AV2_ISOBMFF_20261221, role = constraint, clause = "3.2.3.2"))]
#[wire_transient(version, domain = Fixed, doc = "Version zero of the PixelInformationBox FullBox.")]
#[wire_scope(px_flags, doc = "Pixel information flags in the FullBox header.")]
#[wire_transient(extended_channels, domain = Fixed, doc = "The low flag bit is always set for AV2.")]
#[wire_transient(
    num_channels,
    domain = Numeric,
    doc = "Number of depths followed by the same number of channel records."
)]
pub struct Av2PixelInformationBox {
    /// Bits 1 to 23 of px_flags, preserved independently of the required extended_channels bit.
    #[wire(domain = Bitmask)]
    other_flags: u32,
    /// Component depth in bits, repeated for each channel.
    #[wire(domain = Numeric)]
    bits_per_channel: Av2BitDepth,
    /// Extended channel descriptors, in the same order as the depths.
    #[wire(domain = Structure, rename = "channel")]
    channels: Vec<Av2PixelChannel>,
}

impl Av2PixelInformationBox {
    pub fn try_new(
        bits_per_channel: Av2BitDepth,
        channels: Vec<Av2PixelChannel>,
    ) -> Mp4FormatResult<Self> {
        if channels.is_empty() || channels.len() > u8::MAX as usize {
            return Err(invalid("num_channels", "expected 1 to 255 channels"));
        }
        let mut has_alpha = false;
        for channel in &channels {
            channel.channel_idc.check_alpha(has_alpha)?;
            has_alpha |= channel.channel_idc == PixelChannelId::Alpha;
            if channel
                .channel_label
                .as_ref()
                .is_some_and(|s| s.contains('\0'))
            {
                return Err(invalid("channel_label", "embedded NUL"));
            }
            if let Some(s) = channel.subsampling {
                if s.subsampling_type >= 1 << SUBSAMPLING_BITS {
                    return Err(invalid("subsampling_type", "not a four-bit code"));
                }
                if s.subsampling_location >= 1 << SUBSAMPLING_BITS {
                    return Err(invalid("subsampling_location", "not a four-bit code"));
                }
            }
        }
        Ok(Self {
            other_flags: 0,
            bits_per_channel,
            channels,
        })
    }

    pub fn bits_per_channel(&self) -> u8 {
        self.bits_per_channel.bits()
    }

    pub fn channels(&self) -> &[Av2PixelChannel] {
        &self.channels
    }

    /// Check only the physical (X, M) selected for this entry (§3.2.3).
    /// The lowest layer present in a sparse TU can belong to another stream.
    pub fn validate_direct(&self, unit: &Av2TemporalUnit, direct: (u8, u8)) -> Mp4FormatResult<()> {
        for frame in unit.frames() {
            let h = frame.header();
            if (h.xlayer_id(), h.mlayer_id()) == direct {
                self.validate_layer(frame)?;
            }
        }
        Ok(())
    }

    /// Check the declarations actually selected by this picture. An
    /// absent embedded-layer description does not imply a texture layer
    /// for AV2-ISOBMFF §3.2.3.2, which constrains signalled values.
    pub fn validate_layer(&self, frame: &Av2CodedFrame) -> Mp4FormatResult<()> {
        self.validate_sequence(&frame.config().syntax().prefix)?;
        let Some(selection) = frame.layer_selection() else {
            return Ok(());
        };
        for source in selection.local().into_iter().chain(selection.global()) {
            let Some(layer) = source
                .xlayer_info(frame.header().xlayer_id())
                .and_then(|x| x.lcr_embedded_layer_info.as_ref())
                .and_then(|layers| layers.layer(frame.header().mlayer_id()))
            else {
                continue;
            };
            for channel in &self.channels {
                let expected = match channel.channel_idc {
                    PixelChannelId::Alpha => Some(Av2LcrAuxiliaryType::Alpha),
                    PixelChannelId::Depth => Some(Av2LcrAuxiliaryType::Depth),
                    PixelChannelId::Unused | PixelChannelId::Unspecified => continue,
                    _ => None,
                };
                let kind = if expected.is_some() {
                    Av2LcrLayerType::Auxiliary
                } else {
                    Av2LcrLayerType::Texture
                };
                if layer.lcr_layer_type != kind || layer.lcr_auxiliary_type != expected {
                    return Err(invalid(
                        "channel_idc",
                        "conflicts with the selected AV2 layer configuration",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Resolve the single position that can be expressed by AV2 CI.
    /// Inspection alone preserves distinct or reserved channel locations.
    pub fn av2_chroma_position(&self) -> Mp4FormatResult<Option<Av2ChromaPosition>> {
        let mut position = None;
        for grid in self
            .channels
            .iter()
            .filter_map(|channel| match channel.channel_idc {
                PixelChannelId::SecondColour | PixelChannelId::ThirdColour => channel.subsampling,
                _ => None,
            })
        {
            let Some(next) = grid.av2_chroma_position()? else {
                continue;
            };
            if position.is_some_and(|prior| prior != next) {
                return Err(invalid(
                    "subsampling_location",
                    "AV2 requires the same position for both chroma channels",
                ));
            }
            position = Some(next);
        }
        Ok(position)
    }

    /// Check the sequence activated for the layer described by this box.
    /// The caller resolves that layer for in-band and multistream entries.
    pub fn validate_sequence(&self, seq: &Av2SequenceHeaderPrefix) -> Mp4FormatResult<()> {
        if seq.bit_depth_idc != self.bits_per_channel {
            return Err(invalid(
                "bits_per_channel",
                "does not match the AV2 sequence",
            ));
        }
        for channel in &self.channels {
            // MPEG w25891 Tables XX1–XX2 identify each channel separately.
            // AV2 Table 6.2 subsamples only chroma relative to plane zero.
            let expected = match channel.channel_idc {
                PixelChannelId::FirstColour => PixelSubsampling::FULL,
                PixelChannelId::SecondColour | PixelChannelId::ThirdColour => {
                    match seq.chroma_format_idc {
                        Av2ChromaFormat::Yuv420 => PixelSubsampling::YUV420,
                        Av2ChromaFormat::Yuv422 => PixelSubsampling::YUV422,
                        Av2ChromaFormat::Yuv444 => PixelSubsampling::FULL,
                        Av2ChromaFormat::Monochrome => {
                            return Err(invalid("channel_idc", "chroma in a monochrome sequence"));
                        }
                    }
                }
                // In 4:0:0 the sole plane is always on the reference grid,
                // regardless of its role. SubsamplingX/Y apply only to chroma.
                _ if seq.chroma_format_idc == Av2ChromaFormat::Monochrome => PixelSubsampling::FULL,
                _ => continue,
            };
            if channel
                .subsampling
                .is_some_and(|s| s.subsampling_type != expected)
            {
                return Err(invalid(
                    "subsampling_type",
                    "does not match the AV2 channel sampling grid",
                ));
            }
        }
        Ok(())
    }
}

impl WireInspect for Av2PixelInformationBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Mp4FormatResult<Self> {
        let f = Self::F;
        c.try_map_u8(f.version, |version| {
            if version != PIXI_VERSION {
                return Err(Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::PIXI,
                    version,
                });
            }
            Ok(version)
        })?;
        let other_flags = c.msb_fields::<3, _, _, Mp4FormatError, _>(f.px_flags, |b| {
            let other_flags = b.u32_bits(f.other_flags, OTHER_FLAG_BITS)?;
            if !b.bit(f.extended_channels)? {
                return Err(b.field_error(
                    f.extended_channels,
                    invalid("px_flags", "missing extended channel descriptors"),
                ));
            }
            Ok(other_flags)
        })?;
        let count = c.try_map_u8(f.num_channels, |v| {
            std::num::NonZeroU8::new(v)
                .ok_or_else(|| invalid("num_channels", "expected at least one channel"))
        })?;
        let count = u32::from(count.get());
        let first = c.u8_indexed(f.bits_per_channel, 0)?;
        let bits_per_channel = if first == Av2BitDepth::Eight.bits() {
            Av2BitDepth::Eight
        } else if first == Av2BitDepth::Ten.bits() {
            Av2BitDepth::Ten
        } else {
            return Err(c.field_error(
                f.bits_per_channel,
                invalid("bits_per_channel", "not an AV2 depth"),
            ));
        };
        for index in 1..count {
            if c.u8_indexed(f.bits_per_channel, index)? != first {
                return Err(c.field_error(
                    f.bits_per_channel,
                    invalid("bits_per_channel", "mixed channel depths"),
                ));
            }
        }
        let mut channels = Vec::with_capacity((count as usize).min(c.remaining()));
        let mut has_alpha = false;
        for index in 0..count {
            let channel =
                c.scope_indexed(f.channels, index, |c| Av2PixelChannel::read(c, has_alpha))?;
            has_alpha |= channel.channel_idc == PixelChannelId::Alpha;
            channels.push(channel);
        }
        Ok(Self {
            other_flags,
            bits_per_channel,
            channels,
        })
    }
}

impl WireDecode for Av2PixelInformationBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Mp4FormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Av2PixelInformationBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        writer.transaction(|w| {
            FullBoxHeader::new(PIXI_VERSION, (self.other_flags << 1) | EXTENDED_CHANNELS)
                .encode(w)?;
            w.write_u8(self.channels.len() as u8);
            for _ in &self.channels {
                w.write_u8(self.bits_per_channel());
            }
            for channel in &self.channels {
                channel.write(w);
            }
            Ok(())
        })
    }
}

impl Av2CodecConfiguration {
    /// Validate the direct pixel and colour descriptions. When several
    /// sequences are declared, also check the one selected by each sample.
    pub fn check_pixi(
        &self,
        pixi: Option<&Av2PixelInformationBox>,
        ext: &VisualSampleExtensions,
    ) -> Mp4FormatResult<()> {
        let Some(pixi) = pixi else {
            return if self.kind() == Av2SampleEntryKind::Av02 {
                Err(Mp4FormatError::MissingRequiredBox {
                    parent: FourCC::AV02,
                    child: FourCC::PIXI,
                })
            } else {
                Ok(())
            };
        };
        if pixi.channels.iter().any(|c| c.channel_idc.is_colour())
            && !ext
                .colr
                .as_ref()
                .is_some_and(|c| matches!(c.colour_type, ColourType::Nclx { .. }))
        {
            return Err(invalid(
                "channel_idc",
                "colour channels require an nclx colr box",
            ));
        }
        // A description alone cannot select an active sequence from several
        // candidates. Never project the first header onto unrelated layers.
        let mut sequences = self.obus().iter().filter_map(|obu| obu.sequence_header());
        if let (Some(seq), None) = (sequences.next(), sequences.next()) {
            pixi.validate_sequence(seq)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{NodeStatus, ValueDomain, ValueStatus};

    #[test]
    fn extended_channel_distinguishes_depth_format_and_sampling_grid() {
        let mut raw = [0, 0, 0, 1, 1, 10, 0x63, 0x23, b'U', 0];
        let report = Av2PixelInformationBox::inspect_slice(&raw);
        assert_eq!(report.parsed.unwrap().bits_per_channel(), 10);
        let depth = report.tree.find_by_path("bits_per_channel[0]").unwrap();
        assert_eq!(depth.desc.semantics.domain, Some(ValueDomain::Numeric));
        let format = "channel[0].descriptor.component_format";
        let sampling = "channel[0].subsampling.subsampling_type";
        for (path, label) in [
            ("channel[0].descriptor.channel_idc", "SecondColour"),
            (format, "UnsignedInteger"),
            (sampling, "HalfBoth"),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.value_info().unwrap().label, label);
        }
        let location = report
            .tree
            .find_by_path("channel[0].subsampling.subsampling_location")
            .unwrap();
        assert_eq!(
            location.desc.semantics.domain,
            Some(ValueDomain::Contextual)
        );
        assert!(location.value_info().is_none());

        raw[7] = 0x53;
        let reserved = Av2PixelInformationBox::inspect_slice(&raw);
        assert!(reserved.is_ok());
        let node = reserved.tree.find_by_path(sampling).unwrap();
        assert_eq!(node.value_info().unwrap().status, ValueStatus::Reserved);

        // The general representation is assigned, but AV2 excludes it.
        raw[6] |= 4;
        let invalid = Av2PixelInformationBox::inspect_slice(&raw);
        let node = invalid.tree.find_by_path(format).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.value_info().unwrap().label, "BinaryFloat");
    }
}
