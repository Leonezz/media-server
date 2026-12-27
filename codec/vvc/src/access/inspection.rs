//! Inspect a bounded NAL at its original location. Parameter-set resolution
//! belongs to the caller. The syntax is shared with access-unit assembly.
use super::{
    VvcAdaptationParameters, VvcConfig, VvcPictureHeader, VvcPictureParameters, VvcSequenceHeader,
    VvcSliceContext, VvcSliceHeader, VvcVideoParameters,
};
use crate::{
    VvcApsPrefix, VvcApsType, VvcCodecError, VvcCodecResult, VvcNalUnit, VvcNaluHeader,
    VvcNaluType, VvcSyntax,
};
use wire_codec::{BitCursor, ByteCursor, StructSchema, SyntaxValue, WireInspect, WireInspectWith};

/// Supply only prerequisites known to belong to this NAL. In a committed
/// picture, a missing standalone PH means the slice must carry its own PH.
#[derive(Debug, Clone, Copy, Default)]
pub enum VvcNalContext<'a> {
    #[default]
    Unresolved,
    Sequence(&'a VvcSequenceHeader),
    Picture {
        config: &'a VvcConfig,
        picture_header: Option<&'a VvcPictureHeader>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VvcMissingContext {
    SequenceParameterSet(u8),
    PictureParameterSet(u8),
    PictureHeader,
}

impl VvcMissingContext {
    fn describe(self) -> SyntaxValue {
        SyntaxValue::Text(match self {
            Self::SequenceParameterSet(id) => format!("SPS {id}").into(),
            Self::PictureParameterSet(id) => format!("PPS {id} and active parameter sets").into(),
            Self::PictureHeader => "Standalone picture header and active parameter sets".into(),
        })
    }
}

/// Full headers are separate from transport NALs so a stream reader need
/// not allocate or resolve reference state for every inspected field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VvcInspectedSyntax {
    Vps(Box<VvcVideoParameters>),
    Sps(Box<VvcSequenceHeader>),
    Pps(Box<VvcPictureParameters>),
    Aps(Box<VvcAdaptationParameters>),
    PictureHeader(Box<VvcPictureHeader>),
    Slice(Box<VvcSliceHeader>),
    /// Context-free NALs, reserved extensions or a prefix awaiting context.
    Basic {
        syntax: VvcSyntax,
        unparsed_rbsp_bits: u32,
        missing: Option<VvcMissingContext>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VvcInspectedNal {
    pub header: VvcNaluHeader,
    pub syntax: VvcInspectedSyntax,
}

impl VvcInspectedSyntax {
    fn decode<C: ByteCursor>(
        c: &mut C,
        header: VvcNaluHeader,
        ctx: VvcNalContext<'_>,
    ) -> VvcCodecResult<Self> {
        use VvcNaluType::*;
        if !header.must_discard() {
            let kind = header.nal_unit_type;
            match kind {
                VpsNut => {
                    return VvcVideoParameters::decode_wire(c)
                        .map(Box::new)
                        .map(Self::Vps);
                }
                SpsNut => {
                    return VvcSequenceHeader::decode_wire(c)
                        .map(Box::new)
                        .map(Self::Sps);
                }
                PrefixApsNut | SuffixApsNut => {
                    return c.rbsp_bits(VvcAdaptationParameters::F.rbsp, c.remaining(), |b| {
                        let prefix = b.scope(VvcApsPrefix::SCHEMA.root, VvcApsPrefix::decode)?;
                        if matches!(prefix.aps_params_type, VvcApsType::Reserved(_)) {
                            let (syntax, unparsed_rbsp_bits) =
                                VvcNalUnit::finish_prefix(b, VvcSyntax::Aps(prefix))?;
                            return Ok(Self::Basic {
                                syntax,
                                unparsed_rbsp_bits,
                                missing: None,
                            });
                        }
                        VvcAdaptationParameters::decode_tail(b, prefix)
                            .map(Box::new)
                            .map(Self::Aps)
                    });
                }
                _ => (),
            }
            let sequence = match ctx {
                VvcNalContext::Unresolved => None,
                VvcNalContext::Sequence(sequence) => Some(sequence),
                VvcNalContext::Picture {
                    config,
                    picture_header,
                } => {
                    if kind == PhNut || kind.is_vcl() {
                        config.validate_picture_nal(header)?;
                        if kind == PhNut {
                            return VvcPictureHeader::decode_wire_with(c, config)
                                .map(Box::new)
                                .map(Self::PictureHeader);
                        }
                        let slice = VvcSliceContext {
                            config,
                            picture_header,
                            kind,
                            temporal_id: header.temporal_id(),
                        };
                        return VvcSliceHeader::decode_wire_with(c, slice)
                            .map(Box::new)
                            .map(Self::Slice);
                    }
                    Some(config.sequence())
                }
            };
            if kind == PpsNut
                && let Some(sequence) = sequence
            {
                return VvcPictureParameters::decode_wire_with(c, sequence)
                    .map(Box::new)
                    .map(Self::Pps);
            }
        }
        let (syntax, unparsed_rbsp_bits) = VvcNalUnit::payload_syntax(c, header)?;
        let missing = match &syntax {
            VvcSyntax::Pps(p) => Some(VvcMissingContext::SequenceParameterSet(
                p.pps_seq_parameter_set_id,
            )),
            VvcSyntax::PictureHeader(p) => Some(VvcMissingContext::PictureParameterSet(
                p.ph_pic_parameter_set_id,
            )),
            VvcSyntax::Slice(slice) => Some(
                slice
                    .picture_header
                    .map_or(VvcMissingContext::PictureHeader, |p| {
                        VvcMissingContext::PictureParameterSet(p.ph_pic_parameter_set_id)
                    }),
            ),
            _ => None,
        };
        if let Some(reason) = missing {
            c.computed(VvcNalUnit::F.missing_context, || (reason.describe(), None));
        }
        Ok(Self::Basic {
            syntax,
            unparsed_rbsp_bits,
            missing,
        })
    }
}

impl WireInspectWith<VvcNalContext<'_>> for VvcInspectedNal {
    type Error = VvcCodecError;
    const SCHEMA: &'static StructSchema = &VvcNalUnit::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        context: VvcNalContext<'_>,
    ) -> VvcCodecResult<Self> {
        let header = VvcNaluHeader::decode_wire(c)?;
        let (_, syntax) =
            VvcNalUnit::bounded_payload(c, |sub| VvcInspectedSyntax::decode(sub, header, context))?;
        Ok(Self { header, syntax })
    }
}
