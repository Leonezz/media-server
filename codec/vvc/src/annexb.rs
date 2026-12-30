//! H.266 Annex B.2. Input is a bounded byte stream starting at an AU
//! boundary. The independent NAL grammar remains available for excerpts.

use crate::{
    VvcCodecError, VvcCodecResult, VvcLayerId, VvcNalUnit, VvcNaluHeader, VvcNaluType, VvcSyntax,
    access::{VvcInspectedNal, VvcInspectedSyntax, VvcNalContext},
};
use bytes::{Buf, Bytes};
use std::ops::Range;
use wire_codec::nalu::{find_annexb_nalu_ranges, has_annexb_prefix};
use wire_codec::{
    BitPos, ByteCursor, ByteReader, ByteWriter, InspectOptions, InspectReport, StructSchema,
    WireCodecError, WireDecode, WireEncode, WireInspect, WireInspectWith, WireSchema,
    nalu::write_annexb_start_code,
};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

// The inspection model uses u32 logical bit lengths.
const MAX_RECORD_BYTES: usize = (u32::MAX / 8) as usize;
const START_CODE_LEN: usize = 3;

/// Per-record indexing limit. Streaming consumers can use the lazy shared
/// Annex B scanner and decode each bounded NAL independently.
pub const MAX_ANNEX_B_UNITS: usize = 16_384;

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "byte_stream_nal_unit", spec = media_standards::H266_V4, syntax = "Annex B.2.1", semantics = "Annex B.2.2")]
#[wire_transient(
    zero_byte,
    doc = "Required before the first NAL in an AU and selected non-VCL units."
)]
#[wire_transient(
    start_code_prefix_one_3bytes,
    hex,
    doc = "Fixed three-byte start code."
)]
#[wire_transient(
    trailing_zero_8bits,
    doc = "Zero-valued padding before the next start code or end of stream."
)]
pub struct VvcAnnexBUnit {
    /// Start code, NAL and trailing zeros. Leading zeros precede the first packet.
    #[wire(skip)]
    pub packet: Range<usize>,
    /// NAL in byte-stream coordinates, excluding both start code and padding.
    #[wire(skip)]
    pub nal_range: Range<usize>,
    /// NAL unit carried between the start code and any trailing zero bytes.
    pub nal: VvcNalUnit,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "vvc_annex_b", spec = media_standards::H266_V4, syntax = "Annex B.2.1", semantics = "Annex B.2.2")]
pub struct VvcAnnexB {
    /// Number of leading zero bytes before the first start code.
    leading_zero_8bits: usize,
    #[wire(skip)]
    units: Vec<VvcAnnexBUnit>,
}

// Both entry points pair the cursor with the same immutable source. Keeping
// the context private prevents a caller from supplying mismatched boundaries.
struct Boundaries<'a> {
    data: &'a [u8],
    first_in_stream: bool,
}

impl VvcNaluType {
    /// H.266 §B.2.2. Set `first_in_au` when the record starts at an
    /// access-unit boundary. An AUD is always the first NAL of its AU.
    /// Other AU boundaries require additional sequence context.
    pub const fn requires_zero_byte(self, first_in_au: bool) -> bool {
        first_in_au
            || self.is_parameter_set()
            || matches!(self, Self::DciNut | Self::OpiNut | Self::AudNut)
    }
}

impl VvcNaluHeader {
    /// A discarded header with the type code of an AUD or parameter set
    /// does not establish a delimiter in the byte stream (§7.4.2.2).
    pub const fn requires_zero_byte(self, first_in_au: bool) -> bool {
        first_in_au || (!self.must_discard() && self.nal_unit_type.requires_zero_byte(false))
    }
}

/// §§7.4.2.4.3–4. A picture header in the same or a lower layer than
/// the preceding VCL proves an AU boundary. For an increasing layer ID
/// the POC would also be needed. A prefix SEI or application NAL can
/// instead be between two slices, so defer its check until the next PH.
#[derive(Default)]
struct AuPrefixes {
    previous_vcl: Option<VvcLayerId>,
    candidate: Option<Range<usize>>,
}

impl AuPrefixes {
    fn missing_zero_byte(
        &mut self,
        header: VvcNaluHeader,
        has_ph: bool,
        prefix: Range<usize>,
        first: bool,
    ) -> Option<usize> {
        let kind = header.nal_unit_type;
        let short = |p: &Range<usize>| p.len() < VvcAnnexB::START_CODE_WITH_ZERO_BYTE_LEN;
        if short(&prefix) && header.requires_zero_byte(first) {
            return Some(prefix.start);
        }
        if header.must_discard() {
            return None;
        }
        if kind.is_vcl() || kind == VvcNaluType::PhNut {
            let previous = self.previous_vcl;
            self.previous_vcl = kind.is_vcl().then_some(header.nuh_layer_id);
            let first = self.candidate.take().unwrap_or(prefix);
            if has_ph
                && previous.is_some_and(|id| header.nuh_layer_id.get() <= id.get())
                && short(&first)
            {
                return Some(first.start);
            }
        } else if self.previous_vcl.is_some() && kind.is_au_prefix(true) {
            self.candidate.get_or_insert(prefix);
        }
        None
    }
}

impl VvcAnnexB {
    /// Length of zero_byte followed by start_code_prefix_one_3bytes.
    pub const START_CODE_WITH_ZERO_BYTE_LEN: usize = START_CODE_LEN + 1;

    pub fn units(&self) -> &[VvcAnnexBUnit] {
        &self.units
    }
    pub const fn leading_zero_bytes(&self) -> usize {
        self.leading_zero_8bits
    }
    pub fn inspect_bytes(data: Bytes) -> InspectReport<Self, VvcCodecError> {
        Self::inspect_fragment(data, true)
    }

    /// Inspect selected Annex B packets in their original stream context.
    /// A noninitial slice may use a three-byte prefix. Parameter sets and
    /// AUD, DCI and OPI still require zero_byte in a fragment.
    pub fn inspect_fragment(
        data: Bytes,
        first_in_stream: bool,
    ) -> InspectReport<Self, VvcCodecError> {
        Self::inspect_bytes_with(
            data.clone(),
            Boundaries {
                data: &data,
                first_in_stream,
            },
        )
    }

    pub fn inspect_bytes_with_options(
        data: Bytes,
        options: InspectOptions,
    ) -> InspectReport<Self, VvcCodecError> {
        <Self as WireInspectWith<_>>::inspect_bytes_with_options(
            data.clone(),
            Boundaries {
                data: &data,
                first_in_stream: true,
            },
            options,
        )
    }
}

impl WireInspectWith<Boundaries<'_>> for VvcAnnexB {
    type Error = VvcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        boundaries: Boundaries<'_>,
    ) -> VvcCodecResult<Self> {
        let (leading_zero_8bits, units) =
            Self::read_stream(c, boundaries, |sub, _, packet, nal_range| {
                let nal = VvcNalUnit::decode_wire(sub)?;
                Ok((
                    nal.header(),
                    nal.picture_header().is_some(),
                    VvcAnnexBUnit {
                        packet,
                        nal_range,
                        nal,
                    },
                ))
            })?;
        Ok(Self {
            leading_zero_8bits,
            units,
        })
    }
}

/// Contextual counterpart of `VvcAnnexB`. The resolver receives physical
/// packet indices and NAL ranges, excluding start codes and padding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VvcInspectedAnnexB {
    pub units: Vec<VvcInspectedNal>,
}

struct Inspection<'a, 'b, 'ctx> {
    bounds: Boundaries<'a>,
    resolve: &'b mut dyn FnMut(usize, Range<usize>) -> VvcNalContext<'ctx>,
}

impl VvcInspectedAnnexB {
    pub fn inspect_fragment<'ctx>(
        data: Bytes,
        first_in_stream: bool,
        mut resolve: impl FnMut(usize, Range<usize>) -> VvcNalContext<'ctx>,
    ) -> InspectReport<Self, VvcCodecError> {
        Self::inspect_bytes_with(
            data.clone(),
            Inspection {
                bounds: Boundaries {
                    data: &data,
                    first_in_stream,
                },
                resolve: &mut resolve,
            },
        )
    }
}

impl WireInspectWith<Inspection<'_, '_, '_>> for VvcInspectedAnnexB {
    type Error = VvcCodecError;
    const SCHEMA: &'static StructSchema = &VvcAnnexB::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        ctx: Inspection<'_, '_, '_>,
    ) -> VvcCodecResult<Self> {
        let (_, units) = VvcAnnexB::read_stream(c, ctx.bounds, |sub, index, _, range| {
            let nal = VvcInspectedNal::decode_wire_with(sub, (ctx.resolve)(index, range))?;
            let has_ph = match &nal.syntax {
                VvcInspectedSyntax::PictureHeader(_) => true,
                VvcInspectedSyntax::Slice(sh) => sh.picture_header.is_some(),
                VvcInspectedSyntax::Basic { syntax, .. } => {
                    matches!(syntax, VvcSyntax::PictureHeader(_))
                        || matches!(syntax, VvcSyntax::Slice(sh) if sh.picture_header.is_some())
                }
                _ => false,
            };
            Ok((nal.header, has_ph, nal))
        })?;
        Ok(Self { units })
    }
}

impl VvcAnnexB {
    fn read_stream<C: ByteCursor, T>(
        c: &mut C,
        Boundaries {
            data,
            first_in_stream,
        }: Boundaries<'_>,
        mut parse: impl FnMut(
            &mut C::Sub,
            usize,
            Range<usize>,
            Range<usize>,
        ) -> VvcCodecResult<(VvcNaluHeader, bool, T)>,
    ) -> VvcCodecResult<(usize, Vec<T>)> {
        if data.len() > MAX_RECORD_BYTES {
            return Err(WireCodecError::LengthOverflow {
                value: data.len(),
                max: MAX_RECORD_BYTES,
            }
            .into());
        }
        if !has_annexb_prefix(data) {
            // A run of zeros may still be followed by the terminating 0x01.
            // Keep its last two zeros for the prefix and the preceding one
            // for zero_byte, just as for a complete four-byte start code.
            let zeros = data.iter().take_while(|&&v| v == 0).count();
            if zeros > START_CODE_LEN {
                c.bytes(Self::F.leading_zero_8bits, zeros - START_CODE_LEN)?;
            }
            return c.scope_indexed(VvcAnnexBUnit::SCHEMA.root, 0, |c| {
                let f = &VvcAnnexBUnit::F;
                if zeros >= START_CODE_LEN {
                    c.u8(f.zero_byte)?;
                }
                let prefix = f.start_code_prefix_one_3bytes;
                let needed = if zeros == data.len() {
                    START_CODE_LEN
                } else {
                    (zeros + 1).min(START_CODE_LEN)
                };
                c.bytes(prefix, needed)?;
                Err(c.field_error(
                    prefix,
                    VvcCodecError::AnnexB {
                        offset: zeros,
                        reason: VvcCodecError::EXPECTED_START_CODE,
                    },
                ))
            });
        }
        let base = c.current_byte_offset();
        let mut prefixes = AuPrefixes::default();
        let mut units = Vec::new();
        let mut leading_zero_8bits = 0;
        for (index, (packet, nal_range)) in find_annexb_nalu_ranges(data).enumerate() {
            if index == MAX_ANNEX_B_UNITS {
                return Err(WireCodecError::LengthOverflow {
                    value: index + 1,
                    max: MAX_ANNEX_B_UNITS,
                }
                .into());
            }
            if index == 0 && packet.start != 0 {
                leading_zero_8bits = packet.start;
                c.bytes(Self::F.leading_zero_8bits, packet.start)?;
            }
            let (header, has_ph, nal) =
                c.scope_indexed(VvcAnnexBUnit::SCHEMA.root, index as u32, |c| {
                    let f = &VvcAnnexBUnit::F;
                    let has_zero_byte =
                        nal_range.start - packet.start == Self::START_CODE_WITH_ZERO_BYTE_LEN;
                    if has_zero_byte {
                        c.u8(f.zero_byte)?;
                    }
                    c.bytes(f.start_code_prefix_one_3bytes, START_CODE_LEN)?;
                    if nal_range.is_empty() {
                        return Err(VvcCodecError::AnnexB {
                            offset: nal_range.start,
                            reason: VvcCodecError::EMPTY_NAL_UNIT,
                        });
                    }
                    let parsed = c
                        .sub_bytes(f.nal, nal_range.len(), |sub| {
                            parse(sub, index, packet.clone(), nal_range.clone())
                        })
                        .ctx(VvcCodecError::StreamNal, |e| {
                            frame!("vvc.decode_nal", index, offset = nal_range.start)
                                .with_reason(e.diagnostic())
                        })?;
                    let padding = packet.end - nal_range.end;
                    if padding != 0 {
                        c.bytes(f.trailing_zero_8bits, padding)?;
                    }
                    Ok(parsed)
                })?;
            if let Some(offset) = prefixes.missing_zero_byte(
                header,
                has_ph,
                packet.start..nal_range.start,
                first_in_stream && index == 0,
            ) {
                return Err(c.field_error_at(
                    VvcAnnexBUnit::F.start_code_prefix_one_3bytes,
                    BitPos::new((base + offset) as u32, 0),
                    VvcCodecError::AnnexB {
                        offset,
                        reason: VvcCodecError::MISSING_REQUIRED_ZERO_BYTE,
                    },
                ));
            }
            units.push(nal);
        }
        Ok((leading_zero_8bits, units))
    }
}

impl WireDecode for VvcAnnexB {
    type Error = VvcCodecError;
    fn decode<B: Buf + Clone>(r: &mut ByteReader<B>) -> VvcCodecResult<Self> {
        let len = r.remaining();
        if len > MAX_RECORD_BYTES {
            return Err(WireCodecError::LengthOverflow {
                value: len,
                max: MAX_RECORD_BYTES,
            }
            .into());
        }
        // Delimiting the record must not consume past the failed packet.
        let data = r.clone().read_bytes(len)?;
        Self::decode_wire_with(
            r,
            Boundaries {
                data: &data,
                first_in_stream: true,
            },
        )
    }
}

impl WireEncode for VvcAnnexB {
    type Error = VvcCodecError;
    fn encode(&self, w: &mut ByteWriter<'_>) -> VvcCodecResult<()> {
        w.transaction(|w| {
            w.write_zeros(self.leading_zero_8bits);
            for unit in &self.units {
                write_annexb_start_code(
                    w,
                    unit.nal_range.start - unit.packet.start == Self::START_CODE_WITH_ZERO_BYTE_LEN,
                );
                unit.nal.encode(w)?;
                w.write_zeros(unit.packet.end - unit.nal_range.end);
            }
            Ok(())
        })
    }
    fn encoded_size_hint(&self) -> usize {
        self.units.last().map_or(0, |unit| unit.packet.end)
    }
}
