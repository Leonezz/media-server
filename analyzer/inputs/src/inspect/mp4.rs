//! An MP4 box owns its wire syntax. The session index supplies the sample
//! boundaries from stbl / trun, which cannot be read from mdat in isolation.
use crate::Movie;
use crate::MovieInventory;
use crate::SampleFraming;
use crate::index::parameters::SampleContext;
use std::{borrow::Cow, collections::HashMap, ops::Range};

use mp4_adapter::cenc::CencScheme;
use mp4_formats::{
    boxes::{SampleDescriptionBox, TrackBox, cenc::SchemeTypeBox},
    errors::Mp4FormatError,
    fourcc::FourCC,
    header::BoxHeader,
    inspect::{self as mp4_inspect, PathExpandError, TableQueryError},
    mp4_box::Mp4Box,
};
use tokio_util::bytes::Bytes;
use wire_codec::{
    BitCoding, BitSpan, ByteCursor, ByteReader, FieldSpec, InspectValues, NodeId, NodeStatus,
    RefRole, ScopeTarget, StructSchema, SyntaxNode, SyntaxTree, SyntaxValue, ValueInfo, ValueKey,
    ValueTable, WireCodecError, WireDecode, WireInspect, WireInspectWith, WireSchema,
};

use yams_diagnostics::{Diagnostic, Reason, reason};

use super::{Expansion, ExpansionError, InspectView, NodeExpansion, inspect_target_bytes};
use crate::{
    AnalysisSession, ByteBacking, FrameId, FrameKind, MediaFrame,
    ingest::mp4::{Mp4DescriptionStatus, Mp4Record},
};

#[derive(WireSchema)]
#[wire(
    name = "media_samples",
    local,
    doc = "Byte-indexed view of samples within a media data box."
)]
#[wire_transient(
    sample,
    domain = Structure,
    spec = media_standards::ISO_14496_12_2026,
    semantics = "8.1.1.3",
    semantics = "8.5.1.1",
    doc = "Media bytes of one sample located by its track's sample table or fragment run."
)]
#[wire_transient(
    sample_group,
    local,
    doc = "Page of adjacent sample descriptors in source byte order."
)]
struct Samples;

/// Media sample with its track, timing and description from the sample table or fragment run.
#[derive(WireSchema)]
#[wire(name = "mp4_sample", spec = media_standards::ISO_14496_12_2026, semantics = "8.5.1.1")]
#[wire_computed(
    track_id,
    domain = Identifier,
    direct_only,
    semantics = "8.3.2.3",
    semantics = "8.8.7.3",
    doc = "Identifier of the track containing this sample."
)]
#[wire_computed(
    sample_description_index,
    domain = Numeric,
    direct_only,
    semantics = "8.7.4.3",
    semantics = "8.8.7.3",
    semantics = "8.8.3.3",
    doc = "One-based index of the sample entry describing this sample."
)]
#[wire_computed(
    configuration_generation,
    local,
    doc = "Track configuration revision in effect for this sample, including in-band updates."
)]
#[wire_computed(
    container_sync,
    domain = Flag,
    direct_only,
    semantics = "8.6.2.1",
    semantics = "8.8.3.1",
    doc = "True for a sync sample according to the container's sync table or fragment flags and defaults."
)]
#[wire_computed(
    sync_explicit,
    local,
    doc = "Whether a sync table or sample flags supplied the sync status explicitly."
)]
#[wire_computed(
    delivered,
    local,
    doc = "Whether delivery of this sample has been observed."
)]
#[wire_computed(
    discontinuity_sequence,
    domain = Numeric,
    direct_only,
    spec = media_standards::RFC8216,
    semantics = "6.2.1",
    doc = "HLS discontinuity sequence number of the media segment containing the sample."
)]
#[wire_computed(
    timescale,
    domain = Numeric,
    unit = "ticks/s",
    direct_only,
    semantics = "8.4.2.3",
    doc = "Number of media time units that elapse in one second for this track."
)]
#[wire_computed(
    source_dts,
    domain = Numeric,
    unit = "ticks",
    direct_only,
    semantics = "8.6.1.2.3",
    semantics = "8.8.12.3",
    semantics = "8.8.8.3",
    doc = "Decode time on the original media timeline before presentation edits."
)]
#[wire_computed(
    composition_offset,
    domain = Numeric,
    unit = "ticks",
    direct_only,
    semantics = "8.6.1.3.3",
    semantics = "8.8.8.3",
    doc = "Offset added to the sample decode time to obtain its composition time."
)]
#[wire_computed(
    sample_duration,
    domain = Numeric,
    unit = "ticks",
    direct_only,
    semantics = "8.6.1.2.3",
    semantics = "8.8.8.3",
    semantics = "8.8.7.3",
    semantics = "8.8.3.3",
    doc = "Duration of the sample in the track's media time units."
)]
#[wire_computed(
    decode_time_ns,
    unit = "ns",
    local,
    doc = "Decode time mapped to the session timeline in nanoseconds."
)]
#[wire_computed(
    presentation_time_ns,
    unit = "ns",
    local,
    doc = "Presentation time mapped to the session timeline in nanoseconds."
)]
#[wire_transient(
    sample_data,
    domain = Contextual,
    direct_only,
    semantics = "8.1.1.3",
    doc = "Sample bytes interpreted using the selected sample description and its protection scheme, excluding the box header."
)]
struct Sample;

impl WireInspectWith<(&Mp4Record, Option<i128>)> for Sample {
    type Error = WireCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        (r, pts): (&Mp4Record, Option<i128>),
    ) -> Result<Self, Self::Error> {
        let clock = r
            .clock()
            .ok_or(WireCodecError::InvalidData("MP4 sample clock missing"))?;
        let f = &Self::F;
        c.computed(f.track_id, || {
            (SyntaxValue::UInt(r.source.track_id.into()), None)
        });
        c.computed(f.sample_description_index, || {
            (SyntaxValue::UInt(r.source.description_index.into()), None)
        });
        if r.config.is_some() {
            c.computed(f.configuration_generation, || {
                (SyntaxValue::UInt(r.source.generation), None)
            });
        }
        if let Some(sync) = r.sync {
            c.computed(f.container_sync, || (SyntaxValue::Bool(sync.is_sync), None));
            c.computed(f.sync_explicit, || (SyntaxValue::Bool(sync.explicit), None));
        }
        c.computed(f.delivered, || (SyntaxValue::Bool(r.delivered), None));
        if let Some(sequence) = r.discontinuity_sequence {
            c.computed(f.discontinuity_sequence, || {
                (SyntaxValue::UInt(sequence), None)
            });
        }
        c.computed(f.timescale, || {
            (SyntaxValue::UInt(clock.timescale.get().into()), None)
        });
        c.computed(f.source_dts, || (SyntaxValue::UInt(clock.dts), None));
        c.computed(f.composition_offset, || {
            (SyntaxValue::Int(clock.composition_offset), None)
        });
        c.computed(f.sample_duration, || {
            (SyntaxValue::UInt(clock.duration.into()), None)
        });
        c.computed(f.decode_time_ns, || (SyntaxValue::UInt(r.dts_ns), None));
        if let Some(pts) = pts {
            c.computed(f.presentation_time_ns, || {
                let value = match (u64::try_from(pts), i64::try_from(pts)) {
                    (Ok(value), _) => SyntaxValue::UInt(value),
                    (_, Ok(value)) => SyntaxValue::Int(value),
                    _ => SyntaxValue::Text(Cow::Owned(pts.to_string())),
                };
                (value, None)
            });
        }
        c.remaining_bytes(f.sample_data);
        Ok(Self)
    }
}

// The computed scheme is a string, whereas schm carries an integer FourCC.
// Project the Clause 10 subset of the container registry once at compile time.
struct ProtectionScheme;

impl InspectValues for ProtectionScheme {
    const TABLE: &'static ValueTable = {
        const fn entry(code: &'static FourCC) -> ValueInfo {
            let Some(table) = SchemeTypeBox::F.scheme_type.descriptor().semantics.values else {
                panic!("missing scheme_type registry")
            };
            let Ok(name) = str::from_utf8(code.as_bytes()) else {
                panic!("non-UTF-8 protection scheme")
            };
            let rows = table.entries();
            let mut i = 0;
            while i < rows.len() {
                if let ValueKey::Exact(raw) = rows[i].key
                    && raw == code.to_be_u32() as u64
                {
                    return ValueInfo {
                        key: ValueKey::Text(name),
                        ..rows[i]
                    };
                }
                i += 1;
            }
            panic!("CENC scheme missing from scheme_type registry")
        }
        const SVE1: FourCC = FourCC(*b"sve1");
        static ENTRIES: [ValueInfo; 5] = [
            entry(&FourCC::CBC1),
            entry(&CencScheme::Cbcs.fourcc()),
            entry(&CencScheme::Cenc.fourcc()),
            entry(&FourCC::CENS),
            entry(&SVE1),
        ];
        static TABLE: ValueTable = ValueTable::new(
            "mp4.cenc.scheme",
            &[media_standards::ISO_23001_7_2023.reference(RefRole::ValueTable, Some("10"))],
            &ENTRIES,
        );
        &TABLE
    };
}

#[derive(WireSchema)]
#[wire(name = "cenc_sample_layout", spec = media_standards::ISO_23001_7_2023, semantics = "7.2")]
#[wire_computed(
    scheme,
    values = ProtectionScheme,
    direct_only,
    spec = media_standards::ISO_14496_12_2026,
    semantics = "13.4.6.3",
    doc = "Four-character identifier of the protection scheme applied to the sample entry."
)]
#[wire_computed(
    iv,
    domain = Bytes,
    semantics = "8.2",
    doc = "Initialization vector for this sample, supplied per sample or as a constant for the track."
)]
#[wire_scope(
    subsamples,
    doc = "One pair of clear and protected regions in sample byte order."
)]
#[wire_transient(clear_bytes, domain = Opaque, doc = "Bytes left clear at the start of this subsample.")]
#[wire_transient(
    protected_bytes,
    domain = Opaque,
    doc = "Region subject to the protection scheme, including any blocks skipped by its encryption pattern."
)]
struct CencSampleLayout;

struct CencSampleInspectCtx<'a> {
    info: Option<&'a mp4_adapter::cenc::CencTrackInfo>,
    entry: Option<&'a mp4_formats::boxes::cenc::SampleEncryptionEntry>,
}

fn format_hex_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(2 + bytes.len() * 2);
    out.push_str("0x");
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

impl WireInspectWith<CencSampleInspectCtx<'_>> for CencSampleLayout {
    type Error = WireCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        ctx: CencSampleInspectCtx<'_>,
    ) -> Result<Self, Self::Error> {
        let f = &Self::F;
        if let Some(info) = ctx.info {
            let scheme = info.scheme.dash_value_str();
            c.computed(f.scheme, || {
                (SyntaxValue::Text(Cow::Borrowed(scheme)), None)
            });
        }
        let iv_bytes = ctx
            .entry
            .filter(|e| !e.iv.is_empty())
            .map(|e| e.iv.as_ref())
            .or_else(|| ctx.info.and_then(|i| i.constant_iv.as_deref()));
        if let Some(iv) = iv_bytes {
            let hex = format_hex_bytes(iv);
            c.computed(f.iv, || (SyntaxValue::Text(Cow::Owned(hex)), None));
        }
        if let Some(entry) = ctx.entry
            && !entry.subsamples.is_empty()
        {
            for (idx, sub) in entry.subsamples.iter().enumerate() {
                c.scope_indexed(f.subsamples, idx as u32, |sc| {
                    let clear_len = usize::from(sub.bytes_of_clear_data).min(sc.remaining());
                    if clear_len > 0 {
                        let _ = sc.bytes(f.clear_bytes, clear_len)?;
                    }
                    let prot_len = (sub.bytes_of_protected_data as usize).min(sc.remaining());
                    if prot_len > 0 {
                        let _ = sc.bytes(f.protected_bytes, prot_len)?;
                    }
                    Ok::<_, WireCodecError>(())
                })?;
            }
        }
        if c.has_remaining() {
            c.remaining_bytes(f.protected_bytes);
        }
        Ok(Self)
    }
}

pub(super) fn inspect_av2_config(
    session: &AnalysisSession,
    frame: Option<FrameId>,
    slice: &Bytes,
) -> (Bytes, SyntaxTree, Option<String>) {
    let Some(config) = frame
        .and_then(|id| session.mp4_description(id))
        .and_then(|desc| desc.av2_config())
    else {
        return super::from_report(slice, super::Raw::inspect_bytes(slice.clone()));
    };
    super::from_report(
        slice,
        mp4_formats::boxes::Av2CodecConfiguration::inspect_bytes_with(slice.clone(), config.kind()),
    )
}

pub(super) fn inspect_sample(
    session: &AnalysisSession,
    frame: Option<FrameId>,
    slice: &Bytes,
    parameters: SampleContext<'_>,
) -> (Bytes, SyntaxTree, Option<String>) {
    let Some((frame, record)) =
        frame.and_then(|id| Some((session.frame(id)?, session.mp4_record(id)?)))
    else {
        return super::from_report(slice, super::Raw::inspect_bytes(slice.clone()));
    };
    let pts = session.frame_time(frame.id).map(|time| time.elapsed_ticks);
    let (raw, mut tree, error) = super::from_report(
        slice,
        Sample::inspect_bytes_with(slice.clone(), (record, pts)),
    );
    let Some(parent) = tree.find_by_path("sample_data").map(|n| n.id) else {
        return (raw, tree, error);
    };
    if record.status == Mp4DescriptionStatus::Encrypted {
        let ctx = CencSampleInspectCtx {
            info: crate::ingest::mp4::cenc_track(session, record.init, record.source.track_id),
            entry: crate::ingest::mp4::cenc_sample(session, frame.id),
        };
        let (subtree, layout_err) =
            super::trace(CencSampleLayout::inspect_bytes_with(slice.clone(), ctx));
        tree.mount_subtree(parent, 0, subtree);
        return (raw, tree, error.or(layout_err));
    }
    if session
        .mp4_description(frame.id)
        .is_some_and(|d| &d.format == b"wvtt")
    {
        let (subtree, vtt_err) = super::trace(
            mp4_formats::boxes::subtitle::WebVttSample::inspect_bytes(slice.clone()),
        );
        tree.mount_subtree(parent, 0, subtree);
        return (raw, tree, error.or(vtt_err));
    }
    if frame.kind == FrameKind::Unit && record.status != Mp4DescriptionStatus::Supported {
        return (raw, tree, error);
    }
    let parsed = if let Some(config) = session
        .mp4_description(frame.id)
        .and_then(|desc| desc.av2_config())
    {
        Some(super::trace(
            mp4_formats::boxes::Av2Sample::inspect_bytes_with(slice.clone(), config),
        ))
    } else if let Some(audio) = crate::audio::binding(&frame.codec) {
        audio
            .mp4_syntax(frame.kind, session.mp4_config(frame.id))
            .map(|syntax| {
                (syntax.trace)(
                    slice.clone(),
                    crate::audio::PacketLayout::for_frame(session, Some(frame.id)),
                )
            })
    } else {
        // An absent AVC/HEVC configuration must never imply a four-byte length.
        let width = session.sample_nalu_length_size(frame.id);
        crate::video::Bindings::from_session(session)
            .get(&frame.codec)
            .map(|b| {
                (b.sample)(
                    slice.clone(),
                    crate::video::Framing::Sample(width),
                    parameters,
                )
            })
    };
    if let Some((subtree, codec_error)) = parsed {
        tree.mount_subtree(parent, 0, subtree);
        return (raw, tree, error.or(codec_error));
    }
    (raw, tree, error)
}

fn inspect_frame(session: &AnalysisSession, frame: &MediaFrame) -> Option<InspectView> {
    let backing = ByteBacking::StreamSlice {
        outer_range: frame.byte_range.clone(),
        layer_range: frame.byte_range.clone(),
    };
    inspect_target_bytes(
        session,
        session.mp4_inspect_target(frame),
        &frame.summary,
        backing,
        Some(frame.id),
    )
    .ok()
}

#[derive(WireSchema)]
#[wire(name = "stsd_box", spec = media_standards::ISO_14496_12_2026, syntax = "8.5.2.2")]
#[wire_scope(
    box_header,
    direct_only,
    syntax = "4.2.2",
    doc = "Box size and type preceding the sample description box payload."
)]
#[wire_scope(
    box_payload,
    doc = "Full box fields and sample entries describing the formats used by this track."
)]
#[wire_transient(
    trailing_bytes,
    local,
    doc = "Uninterpreted bytes remaining inside the declared stsd box boundary."
)]
struct StsdBoxFrame;

impl WireInspect for StsdBoxFrame {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        inspect_child_box_frame(
            c,
            f.box_header,
            f.box_payload,
            f.trailing_bytes,
            SampleDescriptionBox::decode_wire,
        )?;
        Ok(Self)
    }
}

#[derive(WireSchema)]
#[wire(name = "trak_box", spec = media_standards::ISO_14496_12_2026, syntax = "8.3.1.2")]
#[wire_scope(
    box_header,
    direct_only,
    syntax = "4.2.2",
    doc = "Box size and type preceding the track box payload."
)]
#[wire_scope(box_payload, doc = "Child boxes defining a track and its media.")]
#[wire_transient(
    trailing_bytes,
    local,
    doc = "Uninterpreted bytes remaining inside the declared trak box boundary."
)]
struct TrakBoxFrame;

impl WireInspect for TrakBoxFrame {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        inspect_child_box_frame(
            c,
            f.box_header,
            f.box_payload,
            f.trailing_bytes,
            TrackBox::decode_wire,
        )?;
        Ok(Self)
    }
}

fn inspect_child_box_frame<C: ByteCursor, T>(
    c: &mut C,
    header_scope: impl ScopeTarget,
    payload_scope: impl ScopeTarget,
    trailing_field: FieldSpec,
    decode_body: impl FnOnce(&mut C::Sub) -> Result<T, Mp4FormatError>,
) -> Result<(), Mp4FormatError> {
    let header = c.scope(header_scope, BoxHeader::decode_child)?;
    let payload_len = header.child_payload_len()?;
    if c.remaining() < payload_len {
        return Err(Mp4FormatError::BoxTruncated {
            box_type: header.box_type,
            expected: payload_len as u64,
            actual: c.remaining() as u64,
        });
    }
    c.sub_bytes(payload_scope, payload_len, |sub| {
        let _ = decode_body(sub)?;
        if sub.has_remaining() {
            sub.advance(trailing_field, sub.remaining())?;
        }
        Ok(())
    })
}

pub(super) fn inspect_box(
    session: &AnalysisSession,
    backing: &ByteBacking,
    slice: &Bytes,
) -> (Bytes, SyntaxTree, Option<String>) {
    let mut header_reader = ByteReader::from_bytes(slice.clone());
    if let Ok(hdr) = BoxHeader::decode(&mut header_reader) {
        if hdr.box_type == FourCC::STSD {
            return super::from_report(slice, StsdBoxFrame::inspect_bytes(slice.clone()));
        }
        if hdr.box_type == FourCC::TRAK {
            return super::from_report(slice, TrakBoxFrame::inspect_bytes(slice.clone()));
        }
    }
    let strict = Mp4Box::inspect_bytes(slice.clone());
    let (parsed, mut tree, error) = match strict.parsed {
        Ok(parsed) => (parsed, strict.tree, None),
        Err(e) => {
            let error = Some(e.to_string());
            if slice.get(4..8) != Some(b"moov") {
                return (slice.clone(), strict.tree, error);
            }
            let recovered = Mp4Box::inspect_inventory(slice.clone());
            let Ok(parsed) = recovered.parsed else {
                return (slice.clone(), strict.tree, error);
            };
            (parsed, recovered.tree, error)
        }
    };
    if let ByteBacking::StreamSlice { layer_range, .. } = backing {
        match parsed {
            Mp4Box::Mdat(_) => {
                if let Some(data) = tree.nodes.iter().find(|n| n.name() == "data") {
                    let span = data.span.byte_range();
                    let source = layer_range.start + span.start..layer_range.start + span.end;
                    let id = data.id;
                    if append_samples(&mut tree, id, session, source).is_err() {
                        tree.output_budget_exhausted = true;
                    }
                }
            }
            Mp4Box::Moov(moov) => {
                // Match exact recorded spans, including the descriptor inside esds.
                // Re-selecting a description does not create another copy in moov.
                let mut fields: HashMap<_, _> = tree
                    .nodes
                    .iter()
                    .filter(|n| matches!(n.name(), "codec_config" | "decoder_specific_info"))
                    .map(|n| (n.span.byte_range(), n.id))
                    .collect();
                for frame in session.frames_in_bytes(layer_range.clone()) {
                    let local = frame.byte_range.start - layer_range.start
                        ..frame.byte_range.end - layer_range.start;
                    if frame.kind == FrameKind::Config
                        && let Some(parent) = fields.remove(&local)
                        && let Some(view) = inspect_frame(session, frame)
                    {
                        tree.mount_subtree(parent, local.start as u32, view.tree);
                    }
                }
                let track_ids: Vec<u32> = moov
                    .tracks
                    .iter()
                    .filter(|t| t.mdia.minf.stbl.senc.is_some())
                    .map(|t| t.tkhd.track_id)
                    .collect();
                enrich_senc_nodes(&mut tree, slice, session, layer_range, &track_ids);
            }
            Mp4Box::Moof(moof) => {
                let track_ids: Vec<u32> = moof
                    .trafs
                    .iter()
                    .filter(|t| t.senc.is_some())
                    .map(|t| t.tfhd.track_id)
                    .collect();
                enrich_senc_nodes(&mut tree, slice, session, layer_range, &track_ids);
            }
            Mp4Box::Emsg(emsg) => {
                if emsg.scheme_id_uri == scte35_formats::SCTE35_SCHEME_ID_URI
                    && !emsg.message_data.is_empty()
                    && let Some(node) = tree
                        .nodes
                        .iter()
                        .find(|n| n.name() == "message_data" && !n.span.byte_range().is_empty())
                {
                    let parent = node.id;
                    let start = node.span.byte_range().start;
                    let report =
                        scte35_formats::SpliceInfoSection::inspect_bytes(emsg.message_data);
                    let _ = tree.mount_subtree(parent, start as u32, report.tree);
                }
            }
            _ => {}
        }
    }
    (slice.clone(), tree, error)
}

fn enrich_senc_nodes(
    tree: &mut SyntaxTree,
    slice: &Bytes,
    session: &AnalysisSession,
    layer_range: &Range<usize>,
    track_ids: &[u32],
) {
    if track_ids.is_empty() {
        return;
    }
    let init_id = session
        .packets
        .iter()
        .find(|p| p.byte_range == *layer_range)
        .and_then(|p| {
            session
                .mp4_box_position(p.id)
                .and_then(|pos| pos.init)
                .or(Some(p.id))
        });
    let senc_nodes: Vec<(NodeId, Range<usize>)> = tree
        .nodes
        .iter()
        .filter(|n| n.name() == "senc")
        .map(|n| (n.id, n.span.byte_range()))
        .collect();
    for ((senc_id, senc_range), &track_id) in senc_nodes.into_iter().zip(track_ids.iter()) {
        if senc_range.end > slice.len() {
            continue;
        }
        let Some(payload_id) = tree
            .nodes
            .iter()
            .find(|n| n.parent == Some(senc_id) && n.name() == "payload")
            .map(|n| n.id)
        else {
            continue;
        };
        let iv_size = init_id
            .and_then(|init| crate::ingest::mp4::cenc_track(session, init, track_id))
            .map_or(8, |c| c.per_sample_iv_size);
        let report = mp4_formats::boxes::cenc::SampleEncryptionBox::inspect_bytes_with(
            slice.slice(senc_range.clone()),
            iv_size,
        );
        let Some(report_payload_id) = report
            .tree
            .nodes
            .iter()
            .find(|n| n.name() == "payload")
            .map(|n| n.id)
        else {
            continue;
        };
        let entry_roots: Vec<NodeId> = report
            .tree
            .nodes
            .iter()
            .filter(|n| n.parent == Some(report_payload_id))
            .map(|n| n.id)
            .collect();
        if !entry_roots.is_empty() {
            let _ = tree.try_graft(
                payload_id,
                wire_codec::Graft::Selected {
                    tree: &report.tree,
                    roots: &entry_roots,
                    byte_shift: senc_range.start as u32,
                },
            );
        }
    }
}

// One page of sample descriptors, never the full set of access-unit syntax.
// Group boundaries come from the byte index, not decode order or a mean size.
const PAGE: usize = 128;

fn append_samples(
    tree: &mut SyntaxTree,
    parent: NodeId,
    session: &AnalysisSession,
    source: Range<usize>,
) -> Result<bool, wire_codec::GraftError> {
    let node = &tree.nodes[parent.index()];
    let base = node.span.byte_range().start;
    let mut frames = session.frames_in_bytes(source.clone()).peekable();
    let mut pending = Vec::new();
    let capacity = SyntaxTree::MAX_NODES.saturating_sub(tree.nodes.len());
    let mut add = |first: &MediaFrame, end: usize, count: Option<usize>| {
        if pending.len() == capacity {
            return Err(wire_codec::GraftError::Budget);
        }
        let start = base + (first.byte_range.start - source.start);
        let end = base + (end - source.start);
        let (desc, meaning) = if let Some(count) = count {
            (Samples::F.sample_group, format!("{count} samples"))
        } else {
            (Samples::F.sample, first.summary.clone())
        };
        pending.push(wire_codec::PendingNode {
            desc: desc.descriptor(),
            index: Some(first.id.0),
            span: BitSpan::from_byte_range(start, end),
            coding: BitCoding::Group,
            value: SyntaxValue::Group,
            meaning: Some(Cow::Owned(meaning)),
            status: NodeStatus::Ok,
        });
        Ok(())
    };
    if node.desc == Samples::F.sample_group.descriptor() {
        // Reopen exactly this run. Overlapping tracks may contribute other
        // samples in the same byte range, including at either endpoint.
        let mut next = source.start;
        for frame in frames.skip_while(|f| Some(f.id.0) != node.index).take(PAGE) {
            if frame.byte_range.start != next {
                return Ok(false);
            }
            next = frame.byte_range.end;
            add(frame, next, None)?;
            if next == source.end {
                break;
            }
        }
        if next != source.end {
            return Ok(false);
        }
    } else {
        let mut page = Vec::with_capacity(PAGE);
        let mut grouped = false;
        while frames.peek().is_some() {
            page.clear();
            page.extend(frames.by_ref().take(PAGE));
            grouped |= frames.peek().is_some();
            // Pagination only limits the number of descriptors. Every
            // physical span must stop at a gap or overlapping sample.
            for run in page.chunk_by(|a, b| grouped && a.byte_range.end == b.byte_range.start) {
                add(
                    run[0],
                    run[run.len() - 1].byte_range.end,
                    (run.len() > 1).then_some(run.len()),
                )?;
            }
        }
    }
    // Check all budgets once for the entire batch, including sparse inputs.
    tree.try_graft(parent, wire_codec::Graft::Nodes(&pending))
        .map(|ids| ids.start != ids.end)
}

fn is_sample_node(n: &SyntaxNode) -> bool {
    n.coding == BitCoding::Group
        && (n.desc == Samples::F.sample.descriptor()
            || n.desc == Samples::F.sample_group.descriptor())
}

/// Find the last matching unexpanded sample or group in one pass.
/// Grafted children always follow their parents in arena order.
fn pending_sample_in<'a>(
    nodes: impl DoubleEndedIterator<Item = &'a SyntaxNode> + ExactSizeIterator,
    matches: impl Fn(&SyntaxNode) -> bool,
) -> Option<NodeId> {
    let mut has_children = vec![false; nodes.len()];
    for node in nodes.rev() {
        if let Some(parent) = node.parent {
            has_children[parent.index()] = true;
        }
        if !has_children[node.id.index()] && is_sample_node(node) && matches(node) {
            return Some(node.id);
        }
    }
    None
}

#[derive(Debug)]
pub(super) struct BoxExpansion;

impl NodeExpansion for BoxExpansion {
    fn sample(&self, view: &InspectView, node: NodeId) -> Option<FrameId> {
        let n = view.tree.get(node)?;
        (n.desc == Samples::F.sample.descriptor()).then_some(FrameId(n.index?))
    }

    fn table_scope(&self, view: &InspectView, node: NodeId) -> Option<NodeId> {
        mp4_inspect::table_scope_of(&view.tree, node)
    }

    fn path_unambiguous(&self, view: &InspectView, path: &str) -> bool {
        !matches!(
            mp4_inspect::resolve_table_query(&view.tree, path),
            Err(TableQueryError::Ambiguous { .. })
        )
    }

    fn can_expand(&self, view: &InspectView, request: Expansion<'_>) -> bool {
        match request {
            Expansion::Node(node) => can_expand_node(view, node),
            Expansion::Byte(offset) => can_expand_byte(view, offset),
            Expansion::Path(path) | Expansion::Restore(path) => can_expand_path(view, path),
        }
    }

    fn expand(
        &self,
        view: &mut InspectView,
        session: &AnalysisSession,
        request: Expansion<'_>,
    ) -> Result<bool, ExpansionError> {
        let before = view.tree.nodes.len();
        match request {
            Expansion::Node(node) => expand_node(view, session, node),
            Expansion::Byte(offset) => expand_byte(view, session, offset),
            Expansion::Path(path) => {
                expand_path(view, session, path).map(|()| view.tree.nodes.len() > before)
            }
            Expansion::Restore(path) => {
                restore_path(view, session, path).map(|()| view.tree.nodes.len() > before)
            }
        }
        .map_err(|error| {
            let blocked = error.blocked_range();
            ExpansionError::rejected(error, blocked)
        })
    }
}

fn can_expand_node(view: &InspectView, node: NodeId) -> bool {
    let Some(n) = view.tree.get(node) else {
        return false;
    };
    if matches!(n.value, SyntaxValue::OmittedRange { .. }) {
        return !view.range_blocked(node)
            && mp4_inspect::can_expand_omitted_range(&view.tree, &view.raw_bytes, node);
    }
    is_sample_node(n) && !view.range_blocked(node)
}

fn can_expand_byte(view: &InspectView, byte_offset: usize) -> bool {
    (!view.byte_blocked(byte_offset)
        && mp4_inspect::can_expand_omitted_ranges_for_byte(
            &view.tree,
            &view.raw_bytes,
            byte_offset,
        ))
        || pending_sample_node(view, |n| n.span.byte_range().contains(&byte_offset)).is_some()
}

fn can_expand_path(view: &InspectView, path: &str) -> bool {
    mp4_inspect::resolve_table_query(&view.tree, path).is_ok_and(|query| {
        query
            .pending
            .first()
            .is_some_and(|&node| !view.range_blocked(node))
    }) || pending_sample_node(view, |n| sample_path_matches(view, n, path)).is_some()
}

fn pending_sample_node(
    view: &InspectView,
    matches: impl Fn(&SyntaxNode) -> bool,
) -> Option<NodeId> {
    pending_sample_in(view.tree.nodes.iter(), |n| {
        !view.range_blocked(n.id) && matches(n)
    })
}

fn sample_path_matches(view: &InspectView, n: &SyntaxNode, path: &str) -> bool {
    path.strip_prefix(&view.tree.node_path(n.id))
        .is_some_and(|rest| rest.starts_with('.'))
}

/// Read a single table page or sample at its original coordinates.
fn expand_node(
    view: &mut InspectView,
    session: &AnalysisSession,
    node: NodeId,
) -> Result<bool, Mp4ExpandError> {
    if view
        .tree
        .get(node)
        .is_some_and(|n| matches!(n.value, SyntaxValue::OmittedRange { .. }))
    {
        mp4_inspect::expand_omitted_range(
            &mut view.tree,
            &view.raw_bytes,
            node,
            mp4_inspect::DEFAULT_PAGE_SIZE,
        )?;
        return Ok(true);
    }
    expand_sample(view, session, node)
}

/// The index and enclosing field must identify the same bytes before mounting.
fn expand_sample(
    view: &mut InspectView,
    session: &AnalysisSession,
    node: NodeId,
) -> Result<bool, Mp4ExpandError> {
    if !view.expandable(node) || view.tree.nodes.iter().any(|n| n.parent == Some(node)) {
        return Ok(false);
    }
    let local = view.tree.nodes[node.index()].span.byte_range();
    let start = match &view.backing {
        ByteBacking::StreamSlice { layer_range, .. } => layer_range.start + local.start,
        ByteBacking::Transport { transport_id, .. } => {
            let Some(offset) = session
                .transport_event(*transport_id)
                .and_then(|e| e.wire.as_ref())
                .and_then(|h| h.media_slice(local.clone()))
                .map(|span| span.start)
            else {
                return Ok(false);
            };
            offset
        }
        _ => return Ok(false),
    };
    let source = start..start + local.len();
    let result = if let Some(id) = view.sample_at(node) {
        let Some(frame) = session.frame(id).filter(|f| f.byte_range == source) else {
            return Ok(false);
        };
        let Some(child) = inspect_frame(session, frame) else {
            return Ok(false);
        };
        let Some(root) = child.tree.root() else {
            return Ok(false);
        };
        view.tree
            .try_graft(
                node,
                wire_codec::Graft::Selected {
                    tree: &child.tree,
                    roots: &[root.id],
                    byte_shift: local.start as u32,
                },
            )
            .map(|_| true)
    } else {
        append_samples(&mut view.tree, node, session, source)
    };
    result.map_err(|source| mp4_inspect::ExpandError::Graft { node, source }.into())
}

fn expand_byte(
    view: &mut InspectView,
    session: &AnalysisSession,
    byte_offset: usize,
) -> Result<bool, Mp4ExpandError> {
    let mut expanded = mp4_inspect::expand_omitted_ranges_for_byte(
        &mut view.tree,
        &view.raw_bytes,
        byte_offset,
        mp4_inspect::DEFAULT_PAGE_SIZE,
    )?;
    for _ in 0..8 {
        let Some(node) = pending_sample_node(view, |n| n.span.byte_range().contains(&byte_offset))
        else {
            break;
        };
        if !expand_sample(view, session, node)? {
            break;
        }
        expanded = true;
    }
    Ok(expanded)
}

/// Restoring a range row opens only its ancestors, not its entries.
fn restore_path(
    view: &mut InspectView,
    session: &AnalysisSession,
    path: &str,
) -> Result<(), Mp4ExpandError> {
    if !path
        .rsplit_once('[')
        .is_some_and(|(_, tail)| tail.ends_with(']') && tail.contains(".."))
    {
        return expand_path(view, session, path);
    }
    loop {
        if view
            .tree
            .find_by_path(path)
            .is_some_and(|n| view.tree.node_path(n.id) == path)
        {
            return Ok(());
        }
        let parent = view
            .tree
            .omitted_ranges()
            .into_iter()
            .find(|n| {
                matches!(n.value, SyntaxValue::OmittedRange { start_index, end_index, .. }
                    if (end_index - start_index) as usize > mp4_inspect::DEFAULT_PAGE_SIZE.get())
                    && path
                        .strip_prefix(&view.tree.node_path(n.id))
                        .is_some_and(|rest| rest.starts_with('.'))
            })
            .ok_or(Mp4ExpandError::NoMatch)?
            .id;
        expand_node(view, session, parent)?;
    }
}

/// Validate every entry and trailing field in an explicit path request.
fn expand_path(
    view: &mut InspectView,
    session: &AnalysisSession,
    path: &str,
) -> Result<(), Mp4ExpandError> {
    match mp4_inspect::expand_omitted_ranges_for_path(
        &mut view.tree,
        &view.raw_bytes,
        path,
        mp4_inspect::DEFAULT_PAGE_SIZE,
    ) {
        Ok(_) => return Ok(()),
        Err(PathExpandError::Query(TableQueryError::NotATableQuery)) => {}
        Err(err) => return Err(err.into()),
    }
    for _ in 0..8 {
        let Some(node) = pending_sample_node(view, |n| sample_path_matches(view, n, path)) else {
            break;
        };
        if !expand_sample(view, session, node)? {
            break;
        }
    }
    match view.tree.find_by_path(path) {
        Some(n) if !matches!(n.value, SyntaxValue::OmittedRange { .. }) => Ok(()),
        _ => Err(Mp4ExpandError::NoMatch),
    }
}

/// Why an MP4 inspection view could not materialize a requested node, byte or path.
#[derive(Debug, thiserror::Error)]
enum Mp4ExpandError {
    #[error("could not expand omitted table range: {0}")]
    Range(#[from] mp4_inspect::ExpandError),
    #[error("could not expand table path: {0}")]
    Path(#[from] PathExpandError),
    #[error("path does not name a field in this box")]
    NoMatch,
}

impl Mp4ExpandError {
    fn blocked_range(&self) -> Option<NodeId> {
        let error = match self {
            Self::Range(err) | Self::Path(PathExpandError::Expand(err)) => err,
            _ => return None,
        };
        match error {
            mp4_inspect::ExpandError::Graft {
                node,
                source: wire_codec::GraftError::Depth | wire_codec::GraftError::Budget,
            } => Some(*node),
            _ => None,
        }
    }
}

impl Diagnostic for Mp4ExpandError {
    fn diagnostic(&self) -> Option<Reason> {
        match self {
            Self::Range(err) => err.diagnostic(),
            Self::Path(err) => err.diagnostic(),
            Self::NoMatch => Some(reason!("analyzer.mp4.no_match")),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::demo::build_three_track_large_ctts_mp4;
    use wire_codec::{BitHit, BitPos, SyntaxValue};

    use super::*;
    use crate::{EntityAnchor, PacketId, inspect::format_syntax_tree_text, inspect_lineage_node};

    #[test]
    fn mdat_coverage_tracks_sample_gaps_independently_of_page_boundaries() {
        #[derive(Debug, Clone, Copy)]
        enum Layout {
            Adjacent,
            Gap,
            Overlap,
        }
        for video_count in [128, 129] {
            for layout in [Layout::Adjacent, Layout::Gap, Layout::Overlap] {
                let (bytes, _) = crate::demo::build_three_track_mp4(video_count, 3);
                // One chunk per track, four bytes per sample, and four audio
                // samples following the video chunk (three on the first track).
                let mut bytes = bytes.to_vec();
                let mdat = bytes.len() - (8 + (video_count + 4) * 4);
                let offset = 8 + video_count * 4;
                let audio_offsets: Vec<_> = bytes[..mdat]
                    .windows(4)
                    .enumerate()
                    .filter(|(_, kind)| *kind == b"stco")
                    .skip(1)
                    .map(|(pos, _)| pos + 12)
                    .collect();
                assert_eq!(audio_offsets.len(), 2);
                let mut shift = |pos: usize, delta: i32| {
                    let field = &mut bytes[pos..pos + 4];
                    let value = u32::from_be_bytes(field[..].try_into().unwrap());
                    field.copy_from_slice(&value.checked_add_signed(delta).unwrap().to_be_bytes());
                };
                let hole = match layout {
                    Layout::Adjacent => None,
                    Layout::Gap => {
                        // Shift the two audio tracks past a single unclaimed byte.
                        for pos in [mdat].into_iter().chain(audio_offsets) {
                            shift(pos, 1);
                        }
                        bytes.insert(mdat + offset, 0xfa);
                        Some(offset)
                    }
                    Layout::Overlap => {
                        // Reuse the final video sample for the first audio
                        // sample, leaving one sample uncovered before track 3.
                        shift(audio_offsets[0], -4);
                        Some(offset + 8)
                    }
                };
                let session = crate::Inputs::from_bytes("samples.mp4", bytes.into(), None).unwrap();
                let stack = session.resolve_lineage(EntityAnchor::Packet(PacketId(2)));
                let mut view =
                    inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
                let data = view
                    .tree
                    .nodes
                    .iter()
                    .find(|n| n.name() == "data")
                    .unwrap()
                    .id;
                let check = |view: &InspectView| {
                    let cover = view.tree.coverage_map();
                    assert_eq!(
                        cover.summary.opaque_ranges,
                        usize::from(hole.is_some()),
                        "{video_count} video samples, {layout:?}"
                    );
                    assert_eq!(cover.is_opaque(data), hole.is_some());
                    if let Some(hole) = hole {
                        assert!(!can_expand_byte(view, hole));
                    }
                };
                check(&view);
                let groups: Vec<_> = view
                    .tree
                    .nodes
                    .iter()
                    .filter(|n| n.name() == "sample_group")
                    .map(|n| n.id)
                    .collect();
                assert!(!groups.is_empty());
                for group in groups {
                    let before = view.tree.nodes.len();
                    assert!(view.expand(&session, Expansion::Node(group)).unwrap());
                    assert!((2..=PAGE).contains(&(view.tree.nodes.len() - before)));
                    check(&view);
                }
                let mut samples: Vec<_> = view
                    .tree
                    .nodes
                    .iter()
                    .filter_map(|n| Some((view.sample_at(n.id)?.0, n.span.byte_range())))
                    .collect();
                samples.sort_unstable_by_key(|(id, _)| *id);
                let expected: Vec<_> = session
                    .frames
                    .iter()
                    .filter(|f| f.byte_range.start >= mdat + 8)
                    .map(|f| (f.id.0, f.byte_range.start - mdat..f.byte_range.end - mdat))
                    .collect();
                assert_eq!(expected.len(), video_count + 4);
                assert_eq!(samples, expected);
            }
        }
    }

    #[test]
    fn mdat_expansion_budget_rejection_blocks_only_the_failed_run() {
        let (bytes, _) = crate::demo::build_three_track_mp4(129, 3);
        let session = crate::Inputs::from_bytes("budget.mp4", bytes, None).unwrap();
        let stack = session.resolve_lineage(EntityAnchor::Packet(PacketId(2)));
        let mut view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        let groups: Vec<_> = view
            .tree
            .nodes
            .iter()
            .filter(|n| n.name() == "sample_group")
            .map(|n| n.id)
            .collect();
        let [first, second] = groups[..] else {
            panic!("expected exactly two pages")
        };
        let offset = view.tree.get(first).unwrap().span.byte_range().start;
        let before = view.tree.nodes.len();
        // Exercise the same rejection path as a full tree without allocating
        // MAX_NODES entries in the test.
        view.tree.nodes[first.index()].depth = u16::MAX;
        assert!(view.expand(&session, Expansion::Node(first)).is_err());
        assert_eq!(view.tree.nodes.len(), before);
        assert!(view.range_blocked(first));
        assert!(!view.expandable(first));
        assert!(!can_expand_byte(&view, offset));
        assert!(view.expand(&session, Expansion::Node(second)).unwrap());
    }

    #[test]
    fn mdat_lookup_skips_expanded_groups_and_finds_the_first_sample_in_one_pass() {
        use std::cell::Cell;
        let (bytes, _) = crate::demo::build_three_track_mp4(129, 16_243);
        let session = crate::Inputs::from_bytes("groups.mp4", bytes, None).unwrap();
        let stack = session.resolve_lineage(EntityAnchor::Packet(PacketId(2)));
        let mut view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        let first = view
            .tree
            .nodes
            .iter()
            .find(|n| n.name() == "sample_group")
            .expect("large mdat should be grouped");
        let group = first.id;
        let byte = first.span.byte_range().start;
        let total = view
            .tree
            .nodes
            .iter()
            .filter(|n| n.name() == "sample_group")
            .count();
        assert!(total > 100);
        let visits = Cell::new(0);
        let nodes = view
            .tree
            .nodes
            .iter()
            .inspect(|_| visits.set(visits.get() + 1));
        assert_eq!(
            pending_sample_in(nodes, |n| n.span.byte_range().contains(&byte)),
            Some(group)
        );
        assert_eq!(visits.get(), view.tree.nodes.len() - group.index());
        assert!(view.expand(&session, Expansion::Node(group)).unwrap());
        assert_eq!(pending_sample_node(&view, |n| n.id == group), None);
        let sample = pending_sample_node(&view, |n| n.span.byte_range().contains(&byte)).unwrap();
        assert!(view.sample_at(sample).is_some());
        assert_eq!(view.tree.get(sample).unwrap().parent, Some(group));
    }

    #[test]
    fn large_ctts_moov_shows_all_three_tracks_partial_coverage_and_expands_lazily() {
        let (mp4_bytes, last_offset_byte) = build_three_track_large_ctts_mp4(16_243);
        let session = crate::Inputs::from_bytes("large_ctts.mp4", mp4_bytes, None).unwrap();
        let moov_packet = session
            .packets
            .iter()
            .find(|p| p.summary.contains("moov"))
            .map(|p| p.id)
            .unwrap_or(PacketId(1));
        let stack = session.resolve_lineage(EntityAnchor::Packet(moov_packet));
        let mut view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();

        assert_eq!(view.error_message, None);
        assert!(!view.tree.output_budget_exhausted);
        assert!(view.tree.is_partial());
        assert_eq!(
            view.tree
                .nodes
                .iter()
                .filter(|n| n.name() == "tracks")
                .count(),
            3
        );
        let text = format_syntax_tree_text(&view.tree);
        assert!(text.contains("Coverage: partial"), "{text}");
        assert!(!text.contains("media corruption"), "{text}");

        // A query error retains its concrete parser cause across the host
        // boundary and must not disable a later request for a valid entry.
        let err = view
            .expand(&session, Expansion::Path("ctts.entries[16243]"))
            .unwrap_err();
        assert_eq!(err.diagnostic().unwrap().code(), "mp4.query.out_of_range");
        assert!(matches!(
            std::error::Error::source(&err)
                .unwrap()
                .downcast_ref::<Mp4ExpandError>(),
            Some(Mp4ExpandError::Path(PathExpandError::Query(
                TableQueryError::OutOfRange {
                    start: 16_243,
                    total: 16_243,
                    ..
                }
            )))
        ));
        assert!(!view.expansion_limited());
        assert!(view.can_expand(Expansion::Path("ctts.entries[16242]")));

        // Expand final entry via logical path.
        view.expand(&session, Expansion::Path("ctts.entries[16242]"))
            .unwrap();
        let entry = view
            .tree
            .find_by_path("ctts.entries[16242].sample_offset")
            .unwrap();
        assert_eq!(entry.value, SyntaxValue::Int(-777));
        assert!(entry.span.byte_range().contains(&last_offset_byte));

        // Fresh view: expand via byte offset drill-down.
        let mut by_byte = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        assert!(
            by_byte
                .expand(&session, Expansion::Byte(last_offset_byte))
                .unwrap()
        );
        let BitHit::Node(hit_id) = by_byte
            .tree
            .node_at_bit(BitPos::from_byte(last_offset_byte))
        else {
            panic!("expected hit on final ctts sample_offset");
        };
        assert_eq!(
            by_byte.tree.get(hit_id).unwrap().value,
            SyntaxValue::Int(-777)
        );
    }

    #[test]
    fn enrich_senc_nodes_handles_crafted_zero_iv_max_sample_count_without_hanging() {
        // 16-byte crafted `senc` box: 8-byte header + full_header(0) + sample_count(u32::MAX).
        let slice = Bytes::from_static(&[
            0, 0, 0, 16, b's', b'e', b'n', b'c', 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff,
        ]);
        let mut draft = crate::ingest::IngestDraft::default();
        let pkt_id = PacketId(0);
        draft.packets.push(analyzer_core::PacketRecord {
            id: pkt_id,
            index: 0,
            arrival_us: 0,
            protocol: "MP4".to_owned(),
            seq: None,
            byte_range: 0..16,
            frame_id: None,
            extra_frame_ids: Vec::new(),
            inspect_target: analyzer_core::InspectTarget::RawBytes,
            summary: "senc".to_owned(),
        });
        let cenc = mp4_adapter::cenc::CencTrackInfo {
            scheme: mp4_adapter::cenc::CencScheme::Cbcs,
            original_format: mp4_formats::fourcc::FourCC::AVC1,
            kid: [0x11; 16],
            is_protected: true,
            per_sample_iv_size: 0,
            crypt_byte_block: 1,
            skip_byte_block: 9,
            constant_iv: None,
        };
        draft
            .container_configs
            .mp4
            .cenc_tracks
            .insert((pkt_id, 1), cenc);
        let session = crate::builder::SessionBuilder::new(
            crate::formats::MP4,
            analyzer_core::SessionOrigin::Recording,
        )
        .finish(
            analyzer_core::ByteSource::from_bytes("crafted.mp4", slice.clone()),
            draft,
        )
        .unwrap();

        let mut tree = SyntaxTree::default();
        let root_id = NodeId(0);
        tree.nodes.push(SyntaxNode {
            id: root_id,
            parent: None,
            depth: 0,
            desc: &wire_codec::FieldDescriptor {
                name: "mp4_box",
                rust_name: "mp4_box",
                role: wire_codec::FieldRole::Scope,
                display: wire_codec::DisplayHint::Default,
                unit: None,
                key: "test.mp4_box",
                semantics: &wire_codec::Semantics::NONE,
                owner: None,
            },
            index: None,
            span: BitSpan::from_byte_range(0, slice.len()),
            coding: BitCoding::Group,
            value: SyntaxValue::Group,
            meaning: None,
            status: NodeStatus::Ok,
        });
        let senc_id = NodeId(1);
        tree.nodes.push(SyntaxNode {
            id: senc_id,
            parent: Some(root_id),
            depth: 1,
            desc: &wire_codec::FieldDescriptor {
                name: "senc",
                rust_name: "senc",
                role: wire_codec::FieldRole::Scope,
                display: wire_codec::DisplayHint::Default,
                unit: None,
                key: "test.senc",
                semantics: &wire_codec::Semantics::NONE,
                owner: None,
            },
            index: None,
            span: BitSpan::from_byte_range(8, 16),
            coding: BitCoding::Group,
            value: SyntaxValue::Group,
            meaning: None,
            status: NodeStatus::Ok,
        });
        let payload_id = NodeId(2);
        tree.nodes.push(SyntaxNode {
            id: payload_id,
            parent: Some(senc_id),
            depth: 2,
            desc: &wire_codec::FieldDescriptor {
                name: "payload",
                rust_name: "payload",
                role: wire_codec::FieldRole::Stored,
                display: wire_codec::DisplayHint::Default,
                unit: None,
                key: "test.senc.payload",
                semantics: &wire_codec::Semantics::NONE,
                owner: None,
            },
            index: None,
            span: BitSpan::from_byte_range(16, 16),
            coding: BitCoding::Blob,
            value: SyntaxValue::BytesRange { start: 16, len: 0 },
            meaning: None,
            status: NodeStatus::Ok,
        });
        assert_eq!(
            crate::ingest::mp4::cenc_track(&session, pkt_id, 1)
                .unwrap()
                .per_sample_iv_size,
            0
        );
        enrich_senc_nodes(&mut tree, &slice, &session, &(0..16), &[1]);
        assert!(
            !tree.nodes.iter().any(|n| n.parent == Some(payload_id)),
            "crafted zero-IV u32::MAX senc must not graft entries"
        );
    }
}
