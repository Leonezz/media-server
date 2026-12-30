//! Bounded raw NALs. The header and EBSP remain inseparable after validation.

use crate::{
    VvcApsPrefix, VvcApsType, VvcAud, VvcCodecError, VvcCodecResult, VvcDci, VvcNaluHeader,
    VvcNaluType, VvcOpi, VvcPictureHeaderPrefix, VvcPpsPrefix, VvcSlicePrefix, VvcSpsPrefix,
    VvcSyntax, VvcVpsPrefix, syntax::trailing_bits,
};
use bytes::{Buf, Bytes};
use std::fmt;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, RbspBitCursor, StructSchema, WireCodecError, WireDecode,
    WireEncode, WireInspect, WireSchema,
};

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "vvc_nalu", spec = media_standards::H266_V4, syntax = "7.3.1.1", semantics = "7.4.2.1")]
#[wire_opaque(
    unparsed_rbsp_bits,
    doc = "Unparsed syntax following the context-free prefix, including trailing bits."
)]
#[wire_computed(
    missing_context,
    local,
    doc = "The prerequisite for parsing beyond this NAL prefix is unavailable."
)]
#[wire_scope(rbsp, doc = "RBSP syntax after removing emulation prevention bytes.")]
#[wire_opaque(
    discarded_payload,
    doc = "Reserved syntax ignored by a conforming V4 decoder."
)]
#[wire_opaque(
    unspecified_payload,
    doc = "Application-defined payload with no H.266 semantics."
)]
#[wire_transient(
    fd_ff_byte,
    domain = Fixed,
    doc = "Filler byte equal to 0xff.",
    syntax = "7.3.2.13",
    semantics = "7.4.3.13"
)]
pub struct VvcNalUnit {
    /// Two-byte H.266 header.
    #[wire(skip)]
    header: VvcNaluHeader,
    /// Escaped bytes carrying the syntax selected by the NAL header, including emulation prevention bytes.
    #[wire(rename = "ebsp_payload", domain = Structure)]
    payload: Bytes,
    #[wire(skip)]
    syntax: VvcSyntax,
    /// Logical suffix beyond the context-free syntax prefix, including any
    /// trailing bits. The original bytes are retained without copying.
    #[wire(skip)]
    unparsed_rbsp_bits: u32,
}

impl fmt::Debug for VvcNalUnit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VvcNalUnit")
            .field("header", &self.header)
            .field("payload_len", &self.payload.len())
            .field("unparsed_rbsp_bits", &self.unparsed_rbsp_bits)
            .finish_non_exhaustive()
    }
}

impl VvcNalUnit {
    pub fn try_new(header: VvcNaluHeader, payload: Bytes) -> VvcCodecResult<Self> {
        Self::decode_payload(&mut ByteReader::from_bytes(payload), header)
    }

    /// Decode the entire bounded EBSP when a transport has separated the
    /// NAL header from the payload (for example, RFC 9328 §4.3.1 with DONL).
    /// Only the EBSP consumes bytes in this cursor and its inspection tree.
    pub fn decode_payload<C: ByteCursor>(c: &mut C, header: VvcNaluHeader) -> VvcCodecResult<Self> {
        header.to_bytes()?;
        Self::read_payload(c, header)
    }
    /// Avoid retaining an entire source buffer for a long-lived parameter set.
    pub(crate) fn detached(&self) -> Self {
        Self {
            payload: Bytes::copy_from_slice(&self.payload),
            ..self.clone()
        }
    }

    pub const fn header(&self) -> VvcNaluHeader {
        self.header
    }
    pub const fn syntax(&self) -> &VvcSyntax {
        &self.syntax
    }
    pub const fn payload(&self) -> &Bytes {
        &self.payload
    }
    pub fn encoded_len(&self) -> usize {
        VvcNaluHeader::LEN + self.payload.len()
    }
    pub const fn unparsed_rbsp_bits(&self) -> u32 {
        self.unparsed_rbsp_bits
    }

    /// H.266 §§7.4.2.2 and 7.4.3.6. Keep the physical NAL inspectable,
    /// but remove these units before interpreting access-unit syntax.
    /// Application-defined UNSPEC NALs are still part of the ordered AU.
    pub fn must_discard(&self) -> bool {
        matches!(self.syntax(), VvcSyntax::Discarded)
            || matches!(self.syntax(), VvcSyntax::Aps(a) if matches!(a.aps_params_type, VvcApsType::Reserved(_)))
    }

    /// H.266 V4 §D.2.2, Note 5 and §C.6 step 3. Direct BP, PT, DUI and SLI
    /// messages can apply to the entire OLS regardless of their NAL layer.
    pub(crate) fn unconstrained_layer(&self) -> bool {
        use VvcNaluType::*;
        matches!(
            self.header.nal_unit_type,
            OpiNut | DciNut | VpsNut | AudNut | EobNut
        ) || matches!(self.syntax(), VvcSyntax::Sei(messages) if messages.has_ols_timing())
    }

    pub(crate) fn validate_ols_count(&self, count: usize) -> VvcCodecResult<()> {
        match self.syntax() {
            VvcSyntax::Opi(opi) if opi.opi_ols_idx.is_some_and(|i| i as usize >= count) => {
                return Err(VvcCodecError::picture("unknown VPS output layer set"));
            }
            VvcSyntax::Sei(messages) => messages.validate_ols_count(count)?,
            _ => (),
        }
        Ok(())
    }

    /// Returns the declared ID in the namespace of this parameter set type.
    /// An APS ID is meaningful only together with its APS type.
    pub fn parameter_set_id(&self) -> Option<u8> {
        match &self.syntax {
            VvcSyntax::Vps(v) => Some(v.vps_video_parameter_set_id),
            VvcSyntax::Sps(v) => Some(v.sps_seq_parameter_set_id),
            VvcSyntax::Pps(v) => Some(v.pps_pic_parameter_set_id),
            VvcSyntax::Aps(v) if !matches!(v.aps_params_type, VvcApsType::Reserved(_)) => {
                Some(v.aps_adaptation_parameter_set_id)
            }
            _ => None,
        }
    }
    pub fn picture_header(&self) -> Option<&VvcPictureHeaderPrefix> {
        match &self.syntax {
            VvcSyntax::PictureHeader(v) => Some(v),
            VvcSyntax::Slice(v) => v.picture_header.as_ref(),
            _ => None,
        }
    }

    fn read_rbsp(
        b: &mut impl wire_codec::RbspByteCursor,
        kind: VvcNaluType,
    ) -> VvcCodecResult<(VvcSyntax, u32)> {
        use VvcNaluType::*;
        let prefix = match kind {
            VpsNut => VvcSyntax::Vps(b.scope(VvcVpsPrefix::SCHEMA.root, VvcVpsPrefix::decode)?),
            SpsNut => VvcSyntax::Sps(b.scope(VvcSpsPrefix::SCHEMA.root, VvcSpsPrefix::decode)?),
            PpsNut => VvcSyntax::Pps(b.scope(VvcPpsPrefix::SCHEMA.root, VvcPpsPrefix::decode)?),
            PrefixApsNut | SuffixApsNut => {
                VvcSyntax::Aps(b.scope(VvcApsPrefix::SCHEMA.root, VvcApsPrefix::decode)?)
            }
            PhNut => {
                VvcSyntax::PictureHeader(b.scope(VvcPictureHeaderPrefix::SCHEMA.root, |b| {
                    VvcPictureHeaderPrefix::decode(b, None)
                })?)
            }
            TrailNut | StsaNut | RadlNut | RaslNut | IdrWRadl | IdrNLp | CraNut | GdrNut => {
                VvcSyntax::Slice(b.scope(VvcSlicePrefix::SCHEMA.root, |b| {
                    VvcSlicePrefix::decode(b, kind)
                })?)
            }
            AudNut => {
                return Ok((
                    VvcSyntax::Aud(b.scope(VvcAud::SCHEMA.root, VvcAud::decode)?),
                    0,
                ));
            }
            OpiNut => {
                let opi = b.scope(VvcOpi::SCHEMA.root, VvcOpi::decode)?;
                if !opi.opi_extension_flag {
                    return Ok((VvcSyntax::Opi(opi), 0));
                }
                VvcSyntax::Opi(opi)
            }
            DciNut => {
                let dci = b.scope(VvcDci::SCHEMA.root, VvcDci::decode)?;
                if !dci.dci_extension_flag {
                    return Ok((VvcSyntax::Dci(dci), 0));
                }
                VvcSyntax::Dci(dci)
            }
            _ => {
                return Err(WireCodecError::InvalidData("no VVC RBSP grammar for NAL type").into());
            }
        };
        Self::finish_prefix(b, prefix)
    }

    pub(crate) fn finish_prefix(
        b: &mut impl RbspBitCursor,
        prefix: VvcSyntax,
    ) -> VvcCodecResult<(VvcSyntax, u32)> {
        // §7.4.2.1: even an opaque suffix needs a logical one. An escape
        // protecting a final cabac_zero_word cannot supply the stop bit.
        let has_stop = b.has_rbsp_stop_bit();
        let remaining = b.rbsp_remainder(Self::F.unparsed_rbsp_bits)?;
        if !has_stop {
            // Keep the available suffix and locate the missing stop at EOF.
            trailing_bits(b)?;
        }
        Ok((prefix, remaining))
    }

    fn read_payload<C: ByteCursor>(c: &mut C, header: VvcNaluHeader) -> VvcCodecResult<Self> {
        let (payload, (syntax, unparsed_rbsp_bits)) = Self::bounded_payload(c, |sub| {
            Self::payload_syntax(sub, header, |_| None, |_| None)
        })?;
        Ok(Self {
            header,
            payload,
            syntax,
            unparsed_rbsp_bits,
        })
    }

    pub(crate) fn bounded_payload<C: ByteCursor, T>(
        c: &mut C,
        parse: impl FnOnce(&mut C::Sub) -> VvcCodecResult<T>,
    ) -> VvcCodecResult<(Bytes, T)> {
        // Enforce the shared H.26x byte budget before coalescing a
        // segmented EBSP into a contiguous buffer.
        codec_h26x::check_ebsp_len(c.remaining())?;
        let (payload, value) = c.sub_bytes_with_raw(Self::F.payload, c.remaining(), parse)?;
        // §7.4.2.1 constrains the original NAL bytes, independently of which
        // prefix was parsed. A terminal 00 00 03 can protect a cabac_zero_word.
        if let Some(offset) = wire_codec::ebsp::invalid_nal_ebsp_byte(&payload) {
            return Err(c.field_error(
                Self::F.payload,
                VvcCodecError::InvalidEbsp {
                    offset: VvcNaluHeader::LEN + offset,
                },
            ));
        }
        Ok((payload, value))
    }

    pub(crate) fn payload_syntax<C: ByteCursor>(
        c: &mut C,
        header: VvcNaluHeader,
        timing: impl Fn(u32) -> Option<codec_h26x::VvcTimingLayout>,
        face: impl Fn(
            u32,
        ) -> Option<(
            codec_h26x::VvcFaceVideoSignal,
            codec_h26x::VvcFaceVideoPredictor,
        )>,
    ) -> VvcCodecResult<(VvcSyntax, u32)> {
        let f = &Self::F;
        let len = c.remaining();
        if header.must_discard() {
            c.remaining_bytes(f.discarded_payload);
            return Ok((VvcSyntax::Discarded, 0));
        }
        let kind = header.nal_unit_type;
        match kind {
            VvcNaluType::EosNut | VvcNaluType::EobNut => {
                if len != 0 {
                    return Err(WireCodecError::TrailingBytes(len).into());
                }
                let syntax = if kind == VvcNaluType::EosNut {
                    VvcSyntax::EndOfSequence
                } else {
                    VvcSyntax::EndOfBitstream
                };
                Ok((syntax, 0))
            }
            VvcNaluType::FdNut => {
                let bytes = len.saturating_sub(1);
                if bytes != 0 {
                    c.try_map_bytes(f.fd_ff_byte, bytes, |data| {
                        if let Some(&v) = data.iter().find(|&&v| v != u8::MAX) {
                            return Err(VvcCodecError::invalid(f.fd_ff_byte, v));
                        }
                        Ok(())
                    })?;
                }
                c.rbsp_bits(f.rbsp, c.remaining(), trailing_bits)?;
                Ok((VvcSyntax::Filler { bytes }, 0))
            }
            VvcNaluType::PrefixSeiNut | VvcNaluType::SuffixSeiNut => {
                let placement = if kind == VvcNaluType::PrefixSeiNut {
                    codec_h26x::VvcSei::Prefix
                } else {
                    codec_h26x::VvcSei::Suffix
                };
                let messages = placement.read_in_layer_with_layouts(
                    c,
                    f.payload,
                    header.nuh_layer_id.get(),
                    header.temporal_id(),
                    timing,
                    face,
                )?;
                Ok((VvcSyntax::Sei(messages.into()), 0))
            }
            t if t.is_unspecified() => {
                c.remaining_bytes(f.unspecified_payload);
                Ok((VvcSyntax::Unspecified, 0))
            }
            _ => c.rbsp_bits(f.rbsp, len, |b| Self::read_rbsp(b, kind)),
        }
    }
}

impl WireInspect for VvcNalUnit {
    type Error = VvcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> VvcCodecResult<Self> {
        let header = VvcNaluHeader::decode_wire(c)?;
        Self::read_payload(c, header)
    }
}

impl WireDecode for VvcNalUnit {
    type Error = VvcCodecError;
    fn decode<B: Buf + Clone>(r: &mut ByteReader<B>) -> VvcCodecResult<Self> {
        Self::decode_wire(r)
    }
}

impl WireEncode for VvcNalUnit {
    type Error = VvcCodecError;
    fn encode(&self, w: &mut ByteWriter<'_>) -> VvcCodecResult<()> {
        w.transaction(|w| {
            self.header.encode(w)?;
            w.write_slice(&self.payload);
            Ok(())
        })
    }
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
