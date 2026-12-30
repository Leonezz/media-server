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

#[derive(Clone, Debug, WireSchema)]
#[wire(name = "byte_stream_nal_unit", spec = media_standards::H266_V4, syntax = "Annex B.2.1", semantics = "Annex B.2.2")]
#[wire_transient(
    zero_byte,
    domain = Fixed,
    doc = "A 0x00 byte required before the first NAL in an AU and selected non-VCL units."
)]
#[wire_transient(
    start_code_prefix_one_3bytes,
    domain = Fixed,
    hex,
    doc = "Fixed start code 0x000001."
)]
#[wire_transient(
    trailing_zero_8bits,
    domain = Reserved,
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
    #[wire(domain = Structure)]
    pub nal: VvcNalUnit,
    // Record the physical extent separately from the caller-visible ranges.
    #[wire(skip)]
    origin: Option<Origin>,
}

// A packet has the same wire value in isolation and inside a larger
// recording. The unconsumed suffix is evidence about its source only.
impl PartialEq for VvcAnnexBUnit {
    fn eq(&self, other: &Self) -> bool {
        self.packet == other.packet && self.nal_range == other.nal_range && self.nal == other.nal
    }
}
impl Eq for VvcAnnexBUnit {}

#[derive(Clone, Copy, Debug)]
struct Origin {
    offset: usize,
    bytes: u32,
    nal_bytes: u32,
    more: bool,
}

impl VvcAnnexBUnit {
    /// Bind an already decoded NAL to one complete byte-stream packet.
    /// Ranges are local to the packet. The offset is its physical start in
    /// the stream. Include leading zeros in packet zero. The caller can
    /// check a newly discovered AU boundary before binding this packet.
    pub fn from_record(packet: &[u8], offset: usize, nal: VvcNalUnit) -> VvcCodecResult<Self> {
        let max = MAX_RECORD_BYTES.min(usize::MAX - offset);
        if packet.len() > max {
            return Err(WireCodecError::LengthOverflow {
                value: packet.len(),
                max,
            }
            .into());
        }
        let invalid = |reason| VvcCodecError::AnnexB { offset, reason };
        if !has_annexb_prefix(packet) {
            return Err(invalid(VvcCodecError::EXPECTED_START_CODE));
        }
        let (range, nal_range) = find_annexb_nalu_ranges(packet)
            .next()
            .ok_or_else(|| invalid(VvcCodecError::EXPECTED_START_CODE))?;
        if range.end != packet.len() || (offset != 0 && range.start != 0) {
            return Err(invalid("expected one complete Annex B packet"));
        }
        if nal.header().requires_zero_byte(offset == 0)
            && nal_range.start - range.start < VvcAnnexB::START_CODE_WITH_ZERO_BYTE_LEN
        {
            return Err(invalid(VvcCodecError::MISSING_REQUIRED_ZERO_BYTE));
        }
        let bytes = &packet[nal_range.clone()];
        if bytes.strip_prefix(&nal.header().to_bytes()?) != Some(nal.payload().as_ref()) {
            return Err(invalid("Annex B packet does not match the decoded NAL"));
        }
        Ok(Self::new(range, nal_range, nal, Some(offset), true, false))
    }

    fn new(
        packet: Range<usize>,
        nal_range: Range<usize>,
        nal: VvcNalUnit,
        base: Option<usize>,
        first: bool,
        more: bool,
    ) -> Self {
        // B.2.2 associates the complete byte-stream NAL unit, including
        // any leading and trailing zeros, with its AU. All local sizes
        // fit in u32 after the MAX_RECORD_BYTES check.
        let start = if first { 0 } else { packet.start };
        let origin = base.map(|base| Origin {
            offset: base + start,
            bytes: (packet.end - start) as u32,
            nal_bytes: nal_range.len() as u32,
            more,
        });
        Self {
            packet,
            nal_range,
            nal,
            origin,
        }
    }

    pub(crate) fn extent(&self) -> Option<(Range<usize>, bool)> {
        let origin = self.origin?;
        let bytes = if origin.offset == 0 {
            self.packet.end
        } else {
            self.packet.end.checked_sub(self.packet.start)?
        };
        let prefix = self.nal_range.start.checked_sub(self.packet.start)?;
        if !matches!(
            prefix,
            START_CODE_LEN | VvcAnnexB::START_CODE_WITH_ZERO_BYTE_LEN
        ) || self.nal_range.end > self.packet.end
            || bytes != origin.bytes as usize
            || self.nal_range.len() != origin.nal_bytes as usize
            || self.nal.encoded_len() != self.nal_range.len()
        {
            return None;
        }
        Some((origin.offset..origin.offset + bytes, origin.more))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "vvc_annex_b", spec = media_standards::H266_V4, syntax = "Annex B.2.1", semantics = "Annex B.2.2")]
pub struct VvcAnnexB {
    /// Zero-valued padding before the first byte-stream NAL unit.
    #[wire(domain = Reserved)]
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
#[derive(Clone, Default)]
struct AuPrefixes {
    consumed: usize,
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
        Self::decode_part(c, boundaries, &mut AuPrefixes::default())
    }
}

/// Strict Annex B parsing for a continuous sequence of complete byte-stream
/// NAL packets. Keeps deferred AU prefix checks across packet boundaries.
/// Use [wire_codec::nalu::AnnexBScanner] to delimit growing input.
#[derive(Default)]
pub struct VvcAnnexBStream {
    prefixes: AuPrefixes,
}

impl VvcAnnexBStream {
    /// A failure leaves the preceding packet history unchanged. Positions in
    /// the returned unit refer to the supplied packet, including its prefix.
    pub fn decode_packet(&mut self, packet: Bytes) -> VvcCodecResult<VvcAnnexBUnit> {
        let mut next = self.prefixes.clone();
        let end =
            next.consumed
                .checked_add(packet.len())
                .ok_or(WireCodecError::LengthOverflow {
                    value: packet.len(),
                    max: usize::MAX - next.consumed,
                })?;
        let bounds = Boundaries {
            data: &packet,
            first_in_stream: next.consumed == 0,
        };
        let part = VvcAnnexB::decode_part(&mut ByteReader::new(packet.clone()), bounds, &mut next)?;
        let [unit]: [VvcAnnexBUnit; 1] =
            part.units
                .try_into()
                .map_err(|units: Vec<VvcAnnexBUnit>| VvcCodecError::AnnexB {
                    offset: units.get(1).map_or(0, |u| u.packet.start),
                    reason: "expected one Annex B packet",
                })?;
        next.consumed = end;
        self.prefixes = next;
        Ok(unit)
    }
}

impl VvcAnnexB {
    fn decode_part<C: ByteCursor>(
        c: &mut C,
        boundaries: Boundaries<'_>,
        prefixes: &mut AuPrefixes,
    ) -> VvcCodecResult<Self> {
        let base = prefixes.consumed;
        let length = boundaries.data.len();
        let measured = boundaries.first_in_stream || base != 0;
        let (leading_zero_8bits, units) =
            Self::read_stream(c, boundaries, prefixes, |sub, index, packet, nal_range| {
                let nal = VvcNalUnit::decode_wire(sub)?;
                let first = index == 0;
                let more = packet.end < length;
                // Only the beginning of a stream can have leading zeros.
                let known = measured && !(first && base != 0 && packet.start != 0);
                let unit =
                    VvcAnnexBUnit::new(packet, nal_range, nal, known.then_some(base), first, more);
                Ok((unit.nal.header(), unit.nal.picture_header().is_some(), unit))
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
        let (_, units) = VvcAnnexB::read_stream(
            c,
            ctx.bounds,
            &mut AuPrefixes::default(),
            |sub, index, _, range| {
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
            },
        )?;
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
        prefixes: &mut AuPrefixes,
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
                prefixes.consumed + packet.start..prefixes.consumed + nal_range.start,
                first_in_stream && index == 0,
            ) {
                return Err(c.field_error_at(
                    VvcAnnexBUnit::F.start_code_prefix_one_3bytes,
                    BitPos::new((base + offset.saturating_sub(prefixes.consumed)) as u32, 0),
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

#[cfg(test)]
mod stream_tests {
    use super::*;
    use wire_codec::nalu::AnnexBScanner;

    const VTM: &[u8] = include_bytes!("../../../analyzer/inputs/tests/vtm.vvc");

    #[test]
    fn incremental_annex_b_observes_the_same_packets_and_retries_after_bad_input() {
        let bytes = Bytes::from_static(VTM);
        let full = VvcAnnexB::decode_exact(bytes.clone()).unwrap();
        let mut scanner = AnnexBScanner::default();
        let mut stream = VvcAnnexBStream::default();
        let mut start = 0;
        for entry in full.units() {
            let len = scanner.packet_len(&bytes[start..], true).unwrap();
            let packet = bytes.slice(start..start + len);
            let unit = stream.decode_packet(packet).unwrap();
            assert_eq!(entry.nal, unit.nal);
            assert_eq!(unit.nal_range.start + start, entry.nal_range.start);
            assert_eq!(unit.nal_range.end + start, entry.nal_range.end);
            start += len;
        }
        assert_eq!(start, bytes.len());
        let mut stream = VvcAnnexBStream::default();
        assert!(stream.decode_packet(bytes.clone()).is_err());
        assert!(
            stream
                .decode_packet(bytes.slice(1..full.units()[0].packet.end))
                .is_err()
        );
        assert!(
            stream
                .decode_packet(bytes.slice(full.units()[0].packet.clone()))
                .is_ok()
        );
    }
    #[test]
    fn the_next_picture_can_prove_a_previous_packet_lacked_its_zero_byte() {
        let bytes = Bytes::from_static(VTM);
        let mut stream = VvcAnnexBStream::default();
        for (p, _) in find_annexb_nalu_ranges(&bytes[..364]) {
            stream.decode_packet(bytes.slice(p)).unwrap();
        }
        // A short prefix on a prefix SEI is not by itself conclusive.
        let prefix = Bytes::from_static(&[
            0, 0, 1, 0, 0xb9, 5, 16, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 0x80,
        ]);
        stream.decode_packet(prefix.clone()).unwrap();
        let following = bytes.slice(371..404);
        let data = [&VTM[..364], prefix.as_ref(), following.as_ref()].concat();
        let expected = VvcAnnexB::inspect_bytes(data.into()).parsed.unwrap_err();
        let error = stream.decode_packet(following).unwrap_err();
        assert!(matches!(
            error,
            VvcCodecError::AnnexB {
                offset: 364,
                reason: VvcCodecError::MISSING_REQUIRED_ZERO_BYTE
            }
        ));
        assert_eq!(error.to_string(), expected.to_string());
    }
}
