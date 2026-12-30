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
use codec_h26x::{VvcDecodingUnitLayout, VvcPictureTimingLayout, VvcTimingLayout};
use std::sync::Arc;
use wire_codec::{BitCursor, ByteCursor, StructSchema, SyntaxValue, WireInspect, WireInspectWith};

/// Supply only prerequisites known to belong to this NAL. In a committed
/// picture, a missing standalone PH means the slice must carry its own PH.
#[derive(Debug, Clone, Copy, Default)]
pub enum VvcNalContext<'a> {
    #[default]
    Unresolved,
    Sequence(&'a VvcSequenceHeader),
    /// Layouts proven for this exact SEI NAL in its committed AU.
    Timing(&'a VvcTimingContext),
    /// Direct suffix prediction from a same-layer base in decoding order.
    FaceVideo(&'a super::VvcFaceVideoContext),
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
                VvcNalContext::Unresolved
                | VvcNalContext::Timing(_)
                | VvcNalContext::FaceVideo(_) => None,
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
        let (syntax, unparsed_rbsp_bits) = VvcNalUnit::payload_syntax(
            c,
            header,
            |offset| match ctx {
                VvcNalContext::Timing(timing) => timing.resolve(offset),
                _ => None,
            },
            |offset| match ctx {
                VvcNalContext::FaceVideo(context) => context.resolve(header, offset),
                _ => None,
            },
        )?;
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

/// Only the scalar BP syntax selectors and exact logical offsets are
/// retained, never an OLS list, a DU table or an original media buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VvcTimingContext(Arc<[Binding]>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Binding {
    first: u32,
    last: u32,
    stride: u32,
    layout: VvcTimingLayout,
}

impl VvcTimingContext {
    /// Shared context storage, charged in full for a retained clone.
    pub fn retained_heap_bytes(&self) -> usize {
        size_of_val(&*self.0) + 2 * size_of::<usize>()
    }

    fn resolve(&self, offset: u32) -> Option<VvcTimingLayout> {
        let i = self.0.partition_point(|b| b.last < offset);
        let b = self.0.get(i)?;
        (offset >= b.first && (offset - b.first).is_multiple_of(b.stride)).then_some(b.layout)
    }
}

#[derive(Default)]
enum Resolution {
    #[default]
    Unseen,
    Known(VvcTimingLayout),
    Unknown,
}

impl Resolution {
    fn consider(&mut self, layout: Option<VvcTimingLayout>) {
        *self = match (&*self, layout) {
            (Self::Unseen, Some(value)) => Self::Known(value),
            (Self::Known(old), Some(value)) if *old == value => Self::Known(value),
            _ => Self::Unknown,
        };
    }

    fn append(&mut self, entries: &mut Vec<Binding>, offsets: impl Iterator<Item = u32>) {
        let Self::Known(layout) = std::mem::take(self) else {
            return;
        };
        for offset in offsets {
            // Compress only observed arithmetic runs. A gap or a target
            // switch cannot turn a missing layout into a known one.
            if let Some(b) = entries.last_mut()
                && b.layout == layout
                && b.last < offset
                && (b.first == b.last || offset - b.last == b.stride)
            {
                b.stride = offset - b.last;
                b.last = offset;
            } else {
                entries.push(Binding {
                    first: offset,
                    last: offset,
                    stride: 1,
                    layout,
                });
            }
        }
    }
}

/// One per physical SEI NAL. A PT and a DUI can have different sources
/// of ambiguity. Resolve only the fields that select each grammar.
#[derive(Default)]
pub(super) struct TimingBindings {
    pictures: Vec<u32>,
    pt: Resolution,
    dui: Resolution,
    entries: Vec<Binding>,
}

impl TimingBindings {
    pub(super) fn record_picture(&mut self, offset: u32) {
        self.pictures.push(offset);
    }

    pub(super) fn consider(
        &mut self,
        pt: Option<VvcPictureTimingLayout>,
        dui: Option<VvcDecodingUnitLayout>,
    ) {
        self.pt.consider(pt.map(VvcTimingLayout::Picture));
        self.dui.consider(dui.map(VvcTimingLayout::DecodingUnit));
    }

    pub(super) fn end_group(&mut self, duis: impl Iterator<Item = u32>) {
        // D.2.2 has already proved PT precedes DUI in this group. Each
        // physical offset is charged and stored once, regardless of OLS count.
        self.pt.append(&mut self.entries, self.pictures.drain(..));
        self.dui.append(&mut self.entries, duis);
    }

    pub(super) fn finish(self) -> Option<VvcTimingContext> {
        (!self.entries.is_empty()).then(|| VvcTimingContext(self.entries.into()))
    }
}

/// Sparse map, keyed by index within the same AU's units() array.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct TimingIndex(Vec<(usize, VvcTimingContext)>);

impl TimingIndex {
    pub(super) fn push(&mut self, index: usize, context: Option<VvcTimingContext>) {
        if let Some(context) = context {
            self.0.push((index, context));
        }
    }

    pub(super) fn get(&self, index: usize) -> Option<&VvcTimingContext> {
        let i = self.0.binary_search_by_key(&index, |entry| entry.0).ok()?;
        Some(&self.0[i].1)
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        super::config::allocation(&self.0)
            + self
                .0
                .iter()
                .map(|(_, c)| c.retained_heap_bytes())
                .sum::<usize>()
    }
}
