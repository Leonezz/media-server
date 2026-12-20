//! AV1 §5.9.2. Only the presentation and reference update prefix is
//! decoded here. A valid prefix is not proof of a complete coded frame.

use std::ops::Range;

use tokio_util::bytes::Bytes;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, Graft, MsbBitReader, NodeStatus, StructSchema, SyntaxTree,
    WireCodecError, WireDecode, WireInspectWith, WireSchema,
};

use crate::{
    errors::{Av1CodecError, Av1CodecResult},
    obu::{Av1Obu, Av1ObuExtensionHeader, Av1ObuHeader, Av1ObuStream, Av1ObuType, trailing_bits},
    seq::{Av1SequenceHeader, Av1ToolChoice},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av1FrameType {
    Key,
    Inter,
    IntraOnly,
    Switch,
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
        disable_cdf_update: bool,
        allow_screen_content_tools: bool,
        force_integer_mv: bool,
        frame_size_override_flag: bool,
        primary_ref_frame: Option<u8>,
        current_frame_id: Option<u16>,
        order_hint: Option<u8>,
        refresh_frame_flags: u8,
        ref_order_hints: Option<[u8; 8]>,
    },
}

impl Av1FrameAction {
    /// mark_ref_frames and error-resilient order-hint invalidation (§5.9.2).
    /// Both the index and the decoder evaluate this before refreshing slots.
    pub fn retains_reference(
        &self,
        seq: &Av1SequenceHeader,
        slot: usize,
        frame_id: Option<u16>,
        order_hint: Option<u8>,
    ) -> bool {
        let Self::Coded {
            kind,
            show_frame,
            current_frame_id,
            ref_order_hints,
            ..
        } = self
        else {
            return true;
        };
        if *kind == Av1FrameType::Key && *show_frame {
            return false;
        }
        if let (Some(current), Some(id), Some(lengths)) =
            (current_frame_id, frame_id, seq.tools.frame_id_lengths)
        {
            let bits = u32::from(lengths.delta) + u32::from(lengths.additional);
            if !(3..=16).contains(&bits) {
                return false;
            }
            let distance = u32::from(current.wrapping_sub(id)) & ((1u32 << bits) - 1);
            if distance > 1u32 << lengths.delta {
                return false;
            }
        }
        ref_order_hints
            .as_ref()
            .is_none_or(|hints| hints.get(slot).copied() == order_hint)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av1_frame_header_prefix")]
#[wire_scope(header_bits)]
#[wire_scope(operating_point)]
#[wire_scope(reference)]
#[wire_transient(show_existing_frame)]
#[wire_transient(frame_to_show_map_idx)]
#[wire_transient(display_frame_id)]
#[wire_transient(frame_type)]
#[wire_transient(show_frame)]
#[wire_transient(showable_frame)]
#[wire_transient(error_resilient_mode)]
#[wire_transient(disable_cdf_update)]
#[wire_transient(allow_screen_content_tools)]
#[wire_transient(force_integer_mv)]
#[wire_transient(current_frame_id)]
#[wire_transient(frame_size_override_flag)]
#[wire_transient(order_hint)]
#[wire_transient(primary_ref_frame)]
#[wire_transient(buffer_removal_time_present_flag)]
#[wire_transient(buffer_removal_time)]
#[wire_transient(refresh_frame_flags, hex)]
#[wire_transient(ref_order_hint)]
#[wire_transient(unparsed_header_bits)]
#[wire_transient(trailing_one_bit)]
#[wire_transient(trailing_zero_bytes)]
pub struct Av1FrameHeaderPrefix {
    #[wire(skip)]
    pub action: Av1FrameAction,
    pub frame_presentation_time: Option<u32>,
}

#[derive(Clone, Copy)]
pub struct Av1FrameContext<'a> {
    pub sequence: &'a Av1SequenceHeader,
    pub obu_type: Av1ObuType,
    pub extension: Option<Av1ObuExtensionHeader>,
}

impl<'a> Av1FrameContext<'a> {
    pub(crate) fn new(sequence: &'a Av1SequenceHeader, header: Av1ObuHeader) -> Self {
        Self {
            sequence,
            obu_type: header.obu_type,
            extension: header.extension,
        }
    }
}

enum FrameStart {
    Existing,
    Coded(Av1FrameType, bool),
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
            Av1FrameContext::new(sequence, obu.header),
        )
    }

    /// Enrich an existing OBU or sample trace. Only the caller knows
    /// which sequence was active for each OBU in a containing record.
    /// The record and the tree must have the same byte origin.
    pub fn mount_in_obus<'a>(
        bytes: &Bytes,
        tree: &mut SyntaxTree,
        mut sequence_at: impl FnMut(Range<usize>) -> Option<&'a Av1SequenceHeader>,
    ) -> Av1CodecResult<()> {
        let mut failure = None;
        for index in 0..tree.nodes.len() {
            let field = &tree.nodes[index];
            if field.desc != Av1Obu::F.payload.descriptor() || field.status != NodeStatus::Ok {
                continue;
            }
            let Some(parent) = field.parent.and_then(|id| tree.get(id)) else {
                continue;
            };
            if parent.desc != Av1ObuStream::F.obu.descriptor()
                && parent.desc != Av1Obu::SCHEMA.root.descriptor()
            {
                continue;
            }
            let range = parent.span.byte_range();
            let Some(sequence) = sequence_at(range.clone()) else {
                continue;
            };
            let payload = field.span.byte_range();
            if range.end > bytes.len() || payload.start < range.start || payload.end != range.end {
                return Err(WireCodecError::InvalidData("OBU trace outside its record").into());
            }
            let obu = Av1Obu::decode_exact(bytes.slice(range))?;
            if obu.payload.len() != payload.len() {
                return Err(WireCodecError::InvalidData("OBU payload does not match trace").into());
            }
            if !obu.header.obu_type.starts_frame() {
                continue;
            }
            let (report, _) =
                Self::inspect_prefix_with(obu.payload, Av1FrameContext::new(sequence, obu.header));
            if let Err(error) = report.parsed {
                failure.get_or_insert(error);
            }
            let root = report.tree.root().expect("a wire inspection has a root").id;
            tree.try_graft(
                field.id,
                Graft::Selected {
                    tree: &report.tree,
                    roots: &[root],
                    byte_shift: field.span.start.byte,
                },
            )?;
        }
        failure.map_or(Ok(()), Err)
    }

    pub(crate) fn trailing_bytes(c: &mut impl ByteCursor) -> Av1CodecResult<()> {
        if c.has_remaining() {
            c.try_map_bytes(Self::F.trailing_zero_bytes, c.remaining(), |bytes| {
                bytes.iter().all(|&v| v == 0).then_some(true).ok_or(
                    Av1CodecError::InvalidTrailingBits {
                        field: "trailing_zero_bytes",
                    },
                )
            })?;
        }
        Ok(())
    }

    pub(crate) fn decode_bits<C: BitCursor>(
        b: &mut C,
        ctx: Av1FrameContext<'_>,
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
            trailing_bits(b, f.trailing_one_bit)?;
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
        let disable_cdf_update = b.bit(f.disable_cdf_update)?;
        // In reduced still-picture sequences both tools are SELECT (§5.5.1).
        let choose = |setting| {
            if seq.reduced_still_picture_header {
                Av1ToolChoice::PerFrame
            } else {
                setting
            }
        };
        let allow_screen_content_tools = match choose(tools.screen_content_tools) {
            Av1ToolChoice::Disabled => false,
            Av1ToolChoice::Enabled => true,
            Av1ToolChoice::PerFrame => b.bit(f.allow_screen_content_tools)?,
        };
        let integer = if allow_screen_content_tools {
            match choose(tools.integer_mv) {
                Av1ToolChoice::Disabled => false,
                Av1ToolChoice::Enabled => true,
                Av1ToolChoice::PerFrame => b.bit(f.force_integer_mv)?,
            }
        } else {
            false
        };
        let current_frame_id = id_bits
            .map(|n| b.u16_bits(f.current_frame_id, n))
            .transpose()?;
        let frame_size_override_flag = kind == Switch
            || (!seq.reduced_still_picture_header && b.bit(f.frame_size_override_flag)?);
        let order_hint = (hint_bits > 0)
            .then(|| b.u8_bits(f.order_hint, hint_bits))
            .transpose()?;
        let intra = matches!(kind, Key | IntraOnly);
        let primary_ref_frame = (!intra && !error_resilient_mode)
            .then(|| b.u8_bits(f.primary_ref_frame, 3))
            .transpose()?;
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
                disable_cdf_update,
                allow_screen_content_tools,
                force_integer_mv: intra || integer,
                frame_size_override_flag,
                primary_ref_frame,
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
        if !ctx.obu_type.starts_frame() {
            return Err(Av1CodecError::UnexpectedObuType {
                expected: Av1ObuType::FrameHeader,
                actual: ctx.obu_type,
            });
        }
        let result = c.msb_prefix::<160, _, _, Av1CodecError, _>(Self::F.header_bits, |b| {
            let result = Self::decode_bits(b, ctx)?;
            if matches!(result.action, Av1FrameAction::Coded { .. }) {
                b.align_byte(Self::F.unparsed_header_bits);
            }
            Ok(result)
        })?;
        // A show instruction ends the header. Even padding beyond the
        // fixed lookahead window must be zero in this bounded OBU.
        if matches!(result.action, Av1FrameAction::ShowExisting { .. }) && c.has_remaining() {
            Self::trailing_bytes(c)?;
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seq::{Av1BufferDelay, Av1DecoderModel, Av1TimingInfo};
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
            .find_by_path("header_bits.refresh_frame_flags")
            .unwrap();
        assert_eq!(flags.value, SyntaxValue::UInt(128));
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
        assert_eq!(
            existing.parsed.unwrap().action,
            Av1FrameAction::ShowExisting {
                slot: 7,
                display_frame_id: None
            }
        );
        assert_eq!(
            existing
                .tree
                .find_by_path("header_bits.frame_to_show_map_idx")
                .unwrap()
                .value,
            SyntaxValue::UInt(7)
        );
        assert!(
            existing
                .tree
                .find_by_path("header_bits.refresh_frame_flags")
                .is_none()
        );
    }

    #[test]
    fn mounted_prefixes_use_the_owning_obu_and_keep_failed_field_offsets() {
        use wire_codec::WireInspect;

        let seq = sequence();
        let bytes = Bytes::from_static(&[0x12, 0, 0x1a, 1, 0xf8, 0x1a, 1, 0xf0]);
        let mut trace = Av1ObuStream::inspect_bytes(bytes.clone());
        trace.parsed.unwrap();
        let res = Av1FrameHeaderPrefix::mount_in_obus(&bytes, &mut trace.tree, |range| {
            (range.start >= 2).then_some(&seq)
        });
        assert!(matches!(
            res,
            Err(Av1CodecError::InvalidTrailingBits { .. })
        ));
        let slot = trace
            .tree
            .find_by_path(
                "obu[1].payload.av1_frame_header_prefix.header_bits.frame_to_show_map_idx",
            )
            .unwrap();
        assert_eq!(slot.value, SyntaxValue::UInt(7));
        assert_eq!(slot.span.byte_range(), 4..5);
        assert_eq!(
            trace.tree.node_at_bit(slot.span.start),
            BitHit::Node(slot.id)
        );
        let bad = trace
            .tree
            .nodes
            .iter()
            .find(|n| n.name() == "trailing_one_bit" && n.status == NodeStatus::Invalid)
            .unwrap();
        assert_eq!(bad.span.byte_range(), 7..8);
        assert!(
            trace
                .tree
                .diagnostics
                .iter()
                .any(|d| d.node_id == bad.id && d.span == bad.span)
        );

        let single = bytes.slice(2..5);
        let mut one = Av1Obu::inspect_bytes(single.clone());
        one.parsed.unwrap();
        Av1FrameHeaderPrefix::mount_in_obus(&single, &mut one.tree, |range| {
            assert_eq!(range, 0..3);
            Some(&seq)
        })
        .unwrap();
        assert_eq!(
            one.tree
                .find_by_path("frame_to_show_map_idx")
                .unwrap()
                .span
                .byte_range(),
            2..3
        );
    }

    #[test]
    fn show_existing_requires_a_standalone_header_and_exact_trailing_bits() {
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
            if payload == 0xf9 {
                let zero = traced
                    .tree
                    .find_by_path("trailing_padding[2].trailing_zero_bit")
                    .unwrap();
                assert_eq!(zero.status, NodeStatus::Invalid);
                assert_eq!(zero.value, SyntaxValue::UInt(1));
                assert_eq!(zero.span.start, BitPos::new(0, 7));
                assert_eq!(traced.tree.diagnostics[0].node_id, zero.id);
                assert_eq!(
                    traced.tree.node_at_bit(zero.span.start),
                    BitHit::Node(zero.id)
                );
            }
        }
        let ctx = Av1FrameContext {
            sequence: &seq,
            obu_type: Av1ObuType::FrameHeader,
            extension: None,
        };
        let mut padded = vec![0u8; 167];
        padded[0] = 0xf8;
        let report = Av1FrameHeaderPrefix::inspect_bytes_with(Bytes::copy_from_slice(&padded), ctx);
        assert!(report.is_ok());
        let chunk = report
            .tree
            .find_by_path("trailing_padding[3].trailing_zero_bytes")
            .unwrap();
        assert_eq!(chunk.span.byte_range(), 1..9);
        assert_eq!(
            report.tree.node_at_bit(BitPos::new(8, 7)),
            BitHit::Node(chunk.id)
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
                .find_by_path("header_bits.operating_point[0]")
                .is_none()
        );
        assert_eq!(
            report
                .tree
                .find_by_path("header_bits.operating_point[1].buffer_removal_time")
                .unwrap()
                .value,
            SyntaxValue::UInt(9)
        );
    }
}
