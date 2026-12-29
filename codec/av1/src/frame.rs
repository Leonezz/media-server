//! AV1 §5.9.2. Only the presentation and reference update prefix is
//! decoded here. A valid prefix is not proof of a complete coded frame.

use wire_codec::{
    BitCursor, ByteCursor, ByteReader, MsbBitReader, StructSchema, WireInspectWith, WireSchema,
};

use crate::{
    errors::{Av1CodecError, Av1CodecResult},
    obu::{Av1Obu, Av1ObuExtensionHeader, Av1ObuType, trailing_bits},
    seq::{Av1SequenceHeader, Av1ToolChoice},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::InspectLabel)]
#[inspect(table = "av1.frame_type", spec = media_standards::AV1, clause = "6.8.2")]
pub enum Av1FrameType {
    /// Intra-coded key frame. A shown key frame refreshes every reference slot.
    #[inspect(value = 0, label = "KEY_FRAME")]
    Key,
    /// Frame that can use prediction from previously decoded frames.
    #[inspect(value = 1, label = "INTER_FRAME")]
    Inter,
    /// Intra-coded frame that cannot refresh every reference slot.
    #[inspect(value = 2, label = "INTRA_ONLY_FRAME")]
    IntraOnly,
    /// Error-resilient switching frame that refreshes every reference slot.
    #[inspect(value = 3, label = "SWITCH_FRAME")]
    Switch,
}

// Logical indices in ref_frame_idx[], independent of the physical buffer slots.
wire_codec::value_table! {
    PrimaryReference, "av1.primary_ref_frame", media_standards::AV1, "6.8.2",
    [
        (Exact(0), Assigned, "LAST_FRAME", "Load state from the LAST reference."),
        (Exact(1), Assigned, "LAST2_FRAME", "Load state from the LAST2 reference."),
        (Exact(2), Assigned, "LAST3_FRAME", "Load state from the LAST3 reference."),
        (Exact(3), Assigned, "GOLDEN_FRAME", "Load state from the GOLDEN reference."),
        (Exact(4), Assigned, "BWDREF_FRAME", "Load state from the BWDREF reference."),
        (Exact(5), Assigned, "ALTREF2_FRAME", "Load state from the ALTREF2 reference."),
        (Exact(6), Assigned, "ALTREF_FRAME", "Load state from the ALTREF reference."),
        (Exact(7), Assigned, "PRIMARY_REF_NONE", "Initialize default state without loading a reference."),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av1FrameAction {
    ShowExisting {
        slot: u8,
        display_frame_id: Option<u16>,
    },
    Coded {
        kind: Av1FrameType,
        show_frame: bool,
        showable_frame: bool,
        error_resilient_mode: bool,
        current_frame_id: Option<u16>,
        order_hint: Option<u8>,
        refresh_frame_flags: u8,
        ref_order_hints: Option<[u8; 8]>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av1_frame_header_prefix", spec = media_standards::AV1, syntax = "5.9.2")]
#[wire_scope(
    uncompressed_header,
    doc = "Bit-level prefix of the AV1 uncompressed frame header covering presentation, timing, and reference-update fields."
)]
#[wire_scope(
    operating_point,
    doc = "Indexed operating-point entry carrying the frame's decoder buffer removal time when applicable to this OBU's temporal and spatial layer."
)]
#[wire_scope(
    reference,
    doc = "Indexed reference-slot entry (slots 0 to 7) carrying the expected order hint of a stored reference frame in error-resilient mode."
)]
#[wire_transient(
    show_existing_frame,
    domain = Flag,
    doc = "Outputs an existing reference frame without decoding a new one. This flag must be zero in a frame OBU."
)]
#[wire_transient(
    frame_to_show_map_idx,
    domain = Numeric,
    doc = "Three-bit reference slot index (0 to 7) selecting the previously decoded frame to output when show_existing_frame is set."
)]
#[wire_transient(
    display_frame_id,
    domain = Identifier,
    doc = "Expected frame identifier of the reference slot selected by frame_to_show_map_idx when frame IDs are enabled."
)]
#[wire_transient(
    frame_type,
    values = Av1FrameType,
    doc = "Two-bit coded frame type (0 KEY_FRAME, 1 INTER_FRAME, 2 INTRA_ONLY_FRAME, 3 SWITCH_FRAME)."
)]
#[wire_transient(
    show_frame,
    domain = Flag,
    doc = "Marks the decoded frame for immediate display. A hidden frame may still serve as a reference."
)]
#[wire_transient(
    showable_frame,
    domain = Flag,
    doc = "Flag present for hidden frames indicating whether the frame may later be output by a show_existing_frame header."
)]
#[wire_transient(
    error_resilient_mode,
    domain = Flag,
    doc = "Flag enabling error-resilient decoding without depending on prior frame probability updates, inferred true for switch frames and shown keyframes."
)]
#[wire_transient(
    disable_cdf_update,
    domain = Flag,
    doc = "Flag disabling adaptive CDF probability updates while decoding this frame's symbol stream."
)]
#[wire_transient(
    allow_screen_content_tools,
    domain = Flag,
    doc = "Per-frame flag enabling screen content coding tools such as palette mode and IntraBC when not fixed by the sequence header."
)]
#[wire_transient(
    force_integer_mv,
    domain = Flag,
    doc = "Per-frame flag restricting motion vectors to integer precision when screen content tools are allowed and not fixed by the sequence header."
)]
#[wire_transient(
    current_frame_id,
    domain = Identifier,
    doc = "Identifier assigned to this coded frame when frame IDs are enabled, advancing within half the modular ID range after non-resetting frames."
)]
#[wire_transient(
    frame_size_override_flag,
    domain = Flag,
    doc = "Flag indicating that the frame may override the sequence maximum dimensions, inferred true for switch frames and false for reduced still headers."
)]
#[wire_transient(
    order_hint,
    domain = Numeric,
    doc = "Modular picture order hint of width order_hint_bits used for temporal distance calculations when order hints are enabled."
)]
#[wire_transient(
    primary_ref_frame,
    values = PrimaryReference,
    doc = "Three-bit index selecting which of the 7 inter reference frames supplies initial CDF and state, or 7 for none."
)]
#[wire_transient(
    buffer_removal_time_present_flag,
    domain = Flag,
    doc = "Flag indicating that decoder buffer removal times follow for applicable operating points with a decoder model."
)]
#[wire_transient(
    buffer_removal_time,
    domain = Numeric,
    doc = "Decoder buffer removal timestamp in decoding ticks for the enclosing operating point."
)]
#[wire_transient(
    refresh_frame_flags,
    domain = Bitmask,
    hex,
    doc = "Each set bit i refreshes reference slot i with this frame, counting from bit 0 at the least significant end. Switch frames and shown keyframes imply 0xff."
)]
#[wire_transient(
    ref_order_hint,
    domain = Numeric,
    doc = "Expected order hint of the enclosing reference slot, signaled in error-resilient mode to detect missing or mismatched references."
)]
#[wire_transient(
    unparsed_header_bits,
    domain = Opaque,
    doc = "Uninterpreted continuation of the uncompressed header in the last prefix byte. These bits are not padding."
)]
#[wire_transient(
    trailing_one_bit,
    domain = Fixed,
    doc = "Required one bit after a standalone frame header, including a header that displays an existing frame."
)]
#[wire_transient(
    trailing_zero_bit,
    domain = Reserved,
    doc = "Zero padding following the frame header stop bit."
)]
#[wire_transient(
    trailing_zero_bytes,
    domain = Reserved,
    doc = "Whole bytes of zero padding after a standalone frame header."
)]
pub struct Av1FrameHeaderPrefix {
    #[wire(skip)]
    pub action: Av1FrameAction,
    /// Frame presentation timestamp in display ticks, present on shown frames when the decoder model is active without equal picture intervals.
    #[wire(domain = Numeric)]
    pub frame_presentation_time: Option<u32>,
}

#[derive(Clone, Copy)]
pub struct Av1FrameContext<'a> {
    pub sequence: &'a Av1SequenceHeader,
    pub obu_type: Av1ObuType,
    pub extension: Option<Av1ObuExtensionHeader>,
}

enum FrameStart {
    Existing,
    Coded(Av1FrameType, bool),
}

/// Additional choices required when continuing past the lightweight index.
#[derive(Default)]
pub(crate) struct PrefixFlags {
    pub disable_cdf_update: bool,
    pub allow_screen_content_tools: bool,
    pub force_integer_mv: bool,
    pub frame_size_override_flag: bool,
    pub primary_ref_frame: u8,
}

fn start<C: BitCursor>(
    b: &mut C,
    reduced: bool,
    allow_existing: bool,
) -> Av1CodecResult<FrameStart> {
    let f = &Av1FrameHeaderPrefix::F;
    if reduced {
        return Ok(FrameStart::Coded(Av1FrameType::Key, true));
    }
    if b.try_map_bit(f.show_existing_frame, |show| {
        if show && !allow_existing {
            Err(Av1CodecError::ShowExistingInFrame)
        } else {
            Ok(show)
        }
    })? {
        return Ok(FrameStart::Existing);
    }
    let kind = match b.u8_bits(f.frame_type, 2)? {
        0 => Av1FrameType::Key,
        1 => Av1FrameType::Inter,
        2 => Av1FrameType::IntraOnly,
        _ => Av1FrameType::Switch,
    };
    Ok(FrameStart::Coded(kind, b.bit(f.show_frame)?))
}

pub(crate) fn is_shown_key(payload: &[u8], reduced: bool) -> bool {
    !payload.is_empty()
        && matches!(
            start(&mut MsbBitReader::new(payload), reduced, true),
            Ok(FrameStart::Coded(Av1FrameType::Key, true))
        )
}

impl Av1FrameHeaderPrefix {
    pub fn from_obu(obu: &Av1Obu, sequence: &Av1SequenceHeader) -> Av1CodecResult<Self> {
        Self::decode_wire_with(
            &mut ByteReader::from_slice(&obu.payload),
            Av1FrameContext {
                sequence,
                obu_type: obu.header.obu_type,
                extension: obu.header.extension,
            },
        )
    }

    pub(crate) fn decode_bits<C: BitCursor>(
        b: &mut C,
        ctx: Av1FrameContext<'_>,
        previous_frame_id: Option<u16>,
        flags: &mut PrefixFlags,
    ) -> Av1CodecResult<Self> {
        use Av1FrameType::{IntraOnly, Key, Switch};
        let f = &Self::F;
        let seq = ctx.sequence;
        let tools = &seq.tools;
        let model = tools.timing.and_then(|t| t.decoder_model);
        let id_bits = tools
            .frame_id_lengths
            .map(|v| u32::from(v.delta) + u32::from(v.additional));
        let hint_bits = u32::from(tools.order_hint_bits);
        // Public callers can also construct a sequence directly.
        if hint_bits > 8
            || id_bits.is_some_and(|v| !(3..=16).contains(&v))
            || tools
                .frame_id_lengths
                .is_some_and(|l| l.delta < 2 || l.additional == 0)
            || tools.additional_operating_points.len() > 31
            || model.is_some_and(|m| {
                !(1..=32).contains(&m.buffer_removal_time_length)
                    || !(1..=32).contains(&m.frame_presentation_time_length)
            })
        {
            return Err(Av1CodecError::InvalidSequenceHeader {
                context: "frame_header",
                reason: "invalid field lengths or operating point count".into(),
            });
        }
        let presentation = |b: &mut C| -> Av1CodecResult<Option<u32>> {
            if let Some(model) = model
                && tools
                    .timing
                    .is_some_and(|t| t.num_ticks_per_picture_minus_1.is_none())
            {
                return Ok(Some(b.u32_bits(
                    f.frame_presentation_time,
                    model.frame_presentation_time_length.into(),
                )?));
            }
            Ok(None)
        };
        let FrameStart::Coded(kind, show_frame) = start(
            b,
            seq.reduced_still_picture_header,
            ctx.obu_type == Av1ObuType::FrameHeader,
        )?
        else {
            let slot = b.u8_bits(f.frame_to_show_map_idx, 3)?;
            let frame_presentation_time = presentation(b)?;
            let display_frame_id = id_bits
                .map(|n| b.u16_bits(f.display_frame_id, n))
                .transpose()?;
            trailing_bits(b, f.trailing_one_bit, f.trailing_zero_bit)?;
            return Ok(Self {
                action: Av1FrameAction::ShowExisting {
                    slot,
                    display_frame_id,
                },
                frame_presentation_time,
            });
        };
        let frame_presentation_time = if show_frame { presentation(b)? } else { None };
        let showable_frame = if show_frame {
            kind != Key
        } else {
            b.bit(f.showable_frame)?
        };
        let refresh_all = kind == Switch || (kind == Key && show_frame);
        let error_resilient_mode = refresh_all || b.bit(f.error_resilient_mode)?;
        flags.disable_cdf_update = b.bit(f.disable_cdf_update)?;
        // Reduced still-picture headers omit both sequence choices. §5.5.1
        // infers SELECT_SCREEN_CONTENT_TOOLS and SELECT_INTEGER_MV.
        let choice = |v| {
            if seq.reduced_still_picture_header {
                Av1ToolChoice::PerFrame
            } else {
                v
            }
        };
        flags.allow_screen_content_tools = match choice(tools.screen_content_tools) {
            Av1ToolChoice::Disabled => false,
            Av1ToolChoice::Enabled => true,
            Av1ToolChoice::PerFrame => b.bit(f.allow_screen_content_tools)?,
        };
        let intra = matches!(kind, Key | IntraOnly);
        let integer_mv = flags.allow_screen_content_tools
            && match choice(tools.integer_mv) {
                Av1ToolChoice::Disabled => false,
                Av1ToolChoice::Enabled => true,
                Av1ToolChoice::PerFrame => b.bit(f.force_integer_mv)?,
            };
        flags.force_integer_mv = intra || integer_mv;
        let current_frame_id = id_bits
            .map(|n| {
                b.try_map_bits(f.current_frame_id, n, |id| {
                    // §§6.8.2, 7.6. This half-range test is independent of
                    // mark_ref_frames and applies even to non-reference frames.
                    if !(kind == Key && show_frame)
                        && let Some(previous) = previous_frame_id
                    {
                        let range = 1u32 << n;
                        let delta = (id as u32).wrapping_sub(u32::from(previous)) & (range - 1);
                        if delta == 0 || delta >= range / 2 {
                            return Err(Av1CodecError::InvalidFrameHeader {
                                field: "current_frame_id",
                                reason: "frame ID must advance by less than half the ID range",
                            });
                        }
                    }
                    Ok(id as u16)
                })
            })
            .transpose()?;
        flags.frame_size_override_flag = kind == Switch
            || (!seq.reduced_still_picture_header && b.bit(f.frame_size_override_flag)?);
        let order_hint = (hint_bits > 0)
            .then(|| b.u8_bits(f.order_hint, hint_bits))
            .transpose()?;
        flags.primary_ref_frame = if !intra && !error_resilient_mode {
            b.u8_bits(f.primary_ref_frame, 3)?
        } else {
            7
        };
        if let Some(model) = model
            && b.bit(f.buffer_removal_time_present_flag)?
        {
            let (temporal, spatial) = ctx
                .extension
                .map_or((0, 0), |e| (e.temporal_id.get(), e.spatial_id.get()));
            for (index, op) in seq.operating_points().enumerate() {
                let applies = op.idc == 0
                    || (op.idc & (1 << temporal) != 0 && op.idc & (1 << (spatial + 8)) != 0);
                if applies && op.buffer_delay.is_some() {
                    b.scope_indexed(f.operating_point, index as u32, |b| {
                        b.u32_bits(
                            f.buffer_removal_time,
                            model.buffer_removal_time_length.into(),
                        )
                    })?;
                }
            }
        }
        let refresh_frame_flags = if refresh_all {
            0xff
        } else {
            b.u8_bits(f.refresh_frame_flags, 8)?
        };
        let ref_order_hints =
            if (!intra || refresh_frame_flags != 0xff) && error_resilient_mode && hint_bits > 0 {
                let mut hints = [0; 8];
                for (index, hint) in hints.iter_mut().enumerate() {
                    *hint = b.scope_indexed(f.reference, index as u32, |b| {
                        b.u8_bits(f.ref_order_hint, hint_bits)
                    })?;
                }
                Some(hints)
            } else {
                None
            };
        Ok(Self {
            action: Av1FrameAction::Coded {
                kind,
                show_frame,
                showable_frame,
                error_resilient_mode,
                current_frame_id,
                order_hint,
                refresh_frame_flags,
                ref_order_hints,
            },
            frame_presentation_time,
        })
    }
}

impl WireInspectWith<Av1FrameContext<'_>> for Av1FrameHeaderPrefix {
    type Error = Av1CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        ctx: Av1FrameContext<'_>,
    ) -> Av1CodecResult<Self> {
        // 32 operating points with 32-bit removal times, 8 reference hints
        // and all conditional fields fit in this fixed speculative window.
        if !matches!(ctx.obu_type, Av1ObuType::Frame | Av1ObuType::FrameHeader) {
            return Err(Av1CodecError::UnexpectedObuType {
                expected: Av1ObuType::FrameHeader,
                actual: ctx.obu_type,
            });
        }
        let result =
            c.msb_prefix::<160, _, _, Av1CodecError, _>(Self::F.uncompressed_header, |b| {
                let result = Self::decode_bits(b, ctx, None, &mut PrefixFlags::default())?;
                if matches!(result.action, Av1FrameAction::Coded { .. }) {
                    b.align_byte(Self::F.unparsed_header_bits);
                }
                Ok(result)
            })?;
        // A show instruction ends the header. Even padding beyond the
        // fixed lookahead window must be zero in this bounded OBU.
        if matches!(result.action, Av1FrameAction::ShowExisting { .. }) {
            trailing_bytes(c)?;
        }
        Ok(result)
    }
}

pub(crate) fn trailing_bytes<C: ByteCursor>(c: &mut C) -> Av1CodecResult<()> {
    if c.has_remaining() {
        c.try_map_bytes(
            Av1FrameHeaderPrefix::F.trailing_zero_bytes,
            c.remaining(),
            |bytes| {
                bytes.iter().all(|&v| v == 0).then_some(true).ok_or(
                    Av1CodecError::InvalidTrailingBits {
                        field: "trailing_zero_bytes",
                    },
                )
            },
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seq::{Av1BufferDelay, Av1DecoderModel, Av1TimingInfo};
    use bytes::Bytes;
    use std::collections::VecDeque;
    use wire_codec::{BitHit, BitPos, SyntaxValue};
    use yams_diagnostics::Diagnostic;

    fn sequence() -> Av1SequenceHeader {
        // SVT-AV1 256 x 144. These are sequence and frame payloads,
        // excluding the low-overhead OBU headers and length fields.
        Av1SequenceHeader::parse_payload(&[0x02, 0, 0, 5, 0x5d, 0xff, 0xe3, 0xc6, 0xaf, 0x98, 4])
            .unwrap()
    }

    #[test]
    fn hidden_refresh_and_show_existing_are_distinct_prefixes_at_every_cut() {
        let seq = sequence();
        let ctx = Av1FrameContext {
            sequence: &seq,
            obu_type: Av1ObuType::FrameHeader,
            extension: None,
        };
        let raw = [0x28, 0x02, 0x90, 0, 0, 0xd7];
        let (report, suffix) =
            Av1FrameHeaderPrefix::inspect_prefix_with(Bytes::copy_from_slice(&raw), ctx);
        assert_eq!(suffix.as_ref(), &raw[4..]);
        assert!(matches!(
            report.parsed.unwrap().action,
            Av1FrameAction::Coded {
                kind: Av1FrameType::Inter,
                show_frame: false,
                showable_frame: true,
                order_hint: Some(2),
                refresh_frame_flags: 0x80,
                ..
            }
        ));
        let flags = report
            .tree
            .find_by_path("uncompressed_header.refresh_frame_flags")
            .unwrap();
        assert_eq!(flags.value, SyntaxValue::UInt(128));
        assert_eq!(
            flags.desc.semantics.domain,
            Some(wire_codec::ValueDomain::Bitmask)
        );
        let kind = report
            .tree
            .find_by_path("uncompressed_header.frame_type")
            .unwrap();
        assert_eq!(kind.value_info().unwrap().label, "INTER_FRAME");
        let reference = report
            .tree
            .find_by_path("uncompressed_header.primary_ref_frame")
            .unwrap();
        assert_eq!(reference.value, SyntaxValue::UInt(4));
        assert_eq!(reference.value_info().unwrap().label, "BWDREF_FRAME");
        assert!(
            report
                .tree
                .find_by_path("unparsed_header_bits")
                .unwrap()
                .is_opaque()
        );
        assert_eq!(flags.span.start, BitPos::new(2, 3));
        assert_eq!(flags.span.end, BitPos::new(3, 3));
        assert_eq!(
            report.tree.node_at_bit(flags.span.start),
            BitHit::Node(flags.id)
        );
        let mut end = BitPos::new(0, 0);
        for node in report.tree.nodes.iter().skip(2) {
            assert_eq!(node.span.start, end, "{}", node.name());
            end = node.span.end;
        }
        assert_eq!(end, BitPos::new(4, 0));
        for cut in 0..=raw.len() {
            let (traced, rest) =
                Av1FrameHeaderPrefix::inspect_prefix_with(Bytes::copy_from_slice(&raw[..cut]), ctx);
            assert_eq!(traced.parsed.is_ok(), cut >= 4);
            assert_eq!(rest.as_ref(), &raw[if cut >= 4 { 4 } else { 0 }..cut]);
            for split in 0..=cut {
                let mut input = VecDeque::with_capacity(cut);
                for &byte in raw[..split].iter().rev() {
                    input.push_front(byte);
                }
                input.extend(&raw[split..cut]);
                let mut plain = ByteReader::new(input);
                let result = Av1FrameHeaderPrefix::decode_wire_with(&mut plain, ctx);
                assert_eq!(plain.remaining(), rest.len());
                match (result, &traced.parsed) {
                    (Ok(a), Ok(b)) => assert_eq!(&a, b),
                    (Err(a), Err(b)) => {
                        assert_eq!(
                            a.diagnostic().unwrap().code(),
                            b.diagnostic().unwrap().code()
                        );
                        assert!(!traced.tree.diagnostics.is_empty());
                    }
                    other => panic!("plain/trace divergence at {split}/{cut}: {other:?}"),
                }
            }
        }
        let (existing, remain) =
            Av1FrameHeaderPrefix::inspect_prefix_with(Bytes::from_static(&[0xf8]), ctx);
        assert!(remain.is_empty());
        let slot = existing
            .tree
            .find_by_path("uncompressed_header.frame_to_show_map_idx")
            .unwrap();
        assert_eq!(
            slot.desc.semantics.domain,
            Some(wire_codec::ValueDomain::Numeric)
        );
        assert!(slot.value_info().is_none());
        assert!(
            existing
                .tree
                .find_by_path("uncompressed_header.primary_ref_frame")
                .is_none()
        );
        assert_eq!(
            existing.parsed.unwrap().action,
            Av1FrameAction::ShowExisting {
                slot: 7,
                display_frame_id: None
            }
        );
        assert_eq!(slot.value, SyntaxValue::UInt(7));
        assert!(
            existing
                .tree
                .find_by_path("uncompressed_header.refresh_frame_flags")
                .is_none()
        );
    }

    #[test]
    fn show_existing_requires_a_standalone_header_and_exact_trailing_bits() {
        use wire_codec::WireDecode;
        let seq = sequence();
        for (kind, payload) in [
            (0x32, 0xf8), // OBU_FRAME cannot show an existing picture.
            (0x1a, 0xf0), // Missing trailing_one_bit.
            (0x1a, 0xf9), // Non-zero padding.
        ] {
            let obu = Av1Obu::decode_exact(Bytes::copy_from_slice(&[kind, 1, payload])).unwrap();
            let ctx = Av1FrameContext {
                sequence: &seq,
                obu_type: obu.header.obu_type,
                extension: None,
            };
            let err = Av1FrameHeaderPrefix::from_obu(&obu, &seq).unwrap_err();
            let (traced, suffix) =
                Av1FrameHeaderPrefix::inspect_prefix_with(obu.payload.clone(), ctx);
            assert_eq!(suffix, obu.payload);
            assert_eq!(
                traced.parsed.unwrap_err().diagnostic().unwrap().code(),
                err.diagnostic().unwrap().code()
            );
            let expected = match payload {
                0xf8 => "show_existing_frame",
                0xf0 => "trailing_one_bit",
                _ => "trailing_zero_bit",
            };
            assert_eq!(
                traced
                    .tree
                    .get(traced.tree.diagnostics[0].node_id)
                    .unwrap()
                    .name(),
                expected
            );
        }
        let ctx = Av1FrameContext {
            sequence: &seq,
            obu_type: Av1ObuType::FrameHeader,
            extension: None,
        };
        let mut padded = vec![0u8; 167];
        padded[0] = 0xf8;
        assert!(
            Av1FrameHeaderPrefix::inspect_bytes_with(Bytes::copy_from_slice(&padded), ctx).is_ok()
        );
        padded[166] = 1;
        let trace = Av1FrameHeaderPrefix::inspect_bytes_with(Bytes::from(padded), ctx);
        assert!(matches!(
            trace.parsed,
            Err(Av1CodecError::InvalidTrailingBits { .. })
        ));
        assert_eq!(
            trace
                .tree
                .find_by_path("trailing_zero_bytes")
                .unwrap()
                .span
                .byte_range(),
            160..167
        );
    }

    #[test]
    fn timing_and_operating_points_follow_the_selected_obu_layer() {
        let mut seq = sequence();
        seq.tools.timing = Some(Av1TimingInfo {
            num_units_in_display_tick: 1,
            time_scale: 30,
            num_ticks_per_picture_minus_1: None,
            decoder_model: Some(Av1DecoderModel {
                buffer_delay_length: 5,
                num_units_in_decoding_tick: 1,
                buffer_removal_time_length: 4,
                frame_presentation_time_length: 4,
            }),
        });
        seq.tools.buffer_delay_0 = Some(Av1BufferDelay {
            decoder: 1,
            encoder: 2,
            low_delay_mode: false,
        });
        seq.tools.operating_point_idc_0 = 0x101;
        let mut additional = seq.operating_points().next().unwrap();
        additional.idc = 0x202;
        seq.tools.additional_operating_points.push(additional);
        let seq = Av1SequenceHeader::from_obu(&seq.to_obu().unwrap()).unwrap();
        let ctx = Av1FrameContext {
            sequence: &seq,
            obu_type: Av1ObuType::FrameHeader,
            extension: Some(Av1ObuExtensionHeader::try_from_ids(1, 1).unwrap()),
        };
        let (report, _) =
            Av1FrameHeaderPrefix::inspect_prefix_with(Bytes::from_static(&[0xf5, 0x80]), ctx);
        assert_eq!(report.parsed.unwrap().frame_presentation_time, Some(5));
        // KEY, shown, presentation time 5, no CDF/screen/size override,
        // 7-bit order_hint 0, buffer_removal_time_present 1, removal time 9.
        let (report, _) =
            Av1FrameHeaderPrefix::inspect_prefix_with(Bytes::from_static(&[0x15, 0, 0x32]), ctx);
        let prefix = report.parsed.unwrap();
        assert_eq!(prefix.frame_presentation_time, Some(5));
        assert!(matches!(
            prefix.action,
            Av1FrameAction::Coded {
                refresh_frame_flags: 255,
                ..
            }
        ));
        assert!(
            report
                .tree
                .find_by_path("uncompressed_header.operating_point[0]")
                .is_none()
        );
        assert_eq!(
            report
                .tree
                .find_by_path("uncompressed_header.operating_point[1].buffer_removal_time")
                .unwrap()
                .value,
            SyntaxValue::UInt(9)
        );
    }
}
