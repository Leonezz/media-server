//! Rehydrate the parameter slots selected by the assembler. Each lookup is
//! bounded by the active snapshot, independent of the preceding GOP length.
use super::{IndexedUnit, SubUnit, SubUnitId, SubUnitKind, Trace, codecs, t, trace, u};
use crate::{
    AnalysisSession, MediaFrame,
    ingest::{
        elementary::{FrameSyntax, VvcProjection, VvcRestartParameter, assemblies},
        mpegts::vvc_source,
    },
};
use codec_vvc::{
    VvcAccessUnitAssembler, VvcConfig, VvcLayerId, VvcNalUnit, VvcNaluType, VvcSyntax,
    access::{VvcInspectedNal, VvcInspectedSyntax, VvcNalContext, VvcPictureHeader},
    annexb::VvcInspectedAnnexB,
};
use std::ops::Range;
use tokio_util::bytes::Bytes;
use wire_codec::{ByteReader, WireDecode, WireInspectWith};

fn nal_type(unit: &SubUnit) -> Option<VvcNaluType> {
    match unit.kind {
        SubUnitKind::Tagged {
            schema: u::VVC_NALU,
            code,
        } => VvcNaluType::try_from(code).ok(),
        _ => None,
    }
}

fn needed(unit: &SubUnit) -> bool {
    nal_type(unit)
        .is_some_and(|ty| ty.is_vcl() || matches!(ty, VvcNaluType::PhNut | VvcNaluType::PpsNut))
}

struct Picture {
    group: Range<usize>,
    config: VvcConfig,
    pps: Option<SubUnitId>,
    header: Option<Box<VvcPictureHeader>>,
}

impl Picture {
    fn load(ctx: IndexedUnit<'_>, for_slice: bool) -> Result<Option<Self>, String> {
        let IndexedUnit {
            session,
            frame,
            unit,
        } = ctx;
        let Some(index) = assemblies(session) else {
            return Ok(None);
        };
        if index.vvc_projection(unit.id) == VvcProjection::Excluded {
            // A physically adjacent, unselected picture has its own PH and
            // parameter history. Do not bind the projected layer's PPS to it.
            return Ok(None);
        }
        // All PUs in an OLS share one physical AU, but only one owns a
        // particular slice or PH. A preceding PPS must be an actual source.
        let Some(picture) = index.for_unit(unit.id).find(|candidate| {
            if nal_type(unit) == Some(VvcNaluType::PpsNut) {
                index
                    .vvc_active_parameters(candidate)
                    .any(|source| matches!(source,VvcRestartParameter::Unit(id) if id == unit.id))
            } else {
                candidate.coded.contains(&(unit.id.0 as usize))
            }
        }) else {
            return Ok(None);
        };
        let mut sources = index.vvc_active_parameters(picture).peekable();
        if sources.peek().is_none() {
            return Ok(None);
        }
        let invalid = || "VVC parameter origin disagrees with the indexed picture".to_owned();
        let first_vcl = session
            .sub_units
            .range(picture.coded.clone())
            .find(|u| !index.vvc_discarded(u.id) && nal_type(u).is_some_and(VvcNaluType::is_vcl))
            .ok_or_else(invalid)?
            .id;
        let read = |id: SubUnitId, limit: usize| {
            let sub = session.sub_unit(id).ok_or_else(invalid)?;
            let owner = session.frame(sub.frame_id).ok_or_else(invalid)?;
            if id >= first_vcl
                || owner.track_id != frame.track_id
                || owner.codec != codecs::VVC
                || sub.inspect_target != t::VVC_NALU
                || !owner.sub_units.contains(&id)
            {
                return Err(invalid());
            }
            session
                .source
                .gather_bytes(session.unit_ranges(sub), limit)
                .map_err(|e| e.to_string())
        };
        let mut nals = Vec::new();
        let mut pps = None;
        let mut remaining = VvcConfig::MAX_PARAMETER_BYTES;
        for source in sources {
            let nal = match source {
                VvcRestartParameter::Unit(id) => {
                    let nal = VvcNalUnit::decode_exact(read(id, remaining)?)
                        .map_err(|e| e.to_string())?;
                    if matches!(nal.syntax(), VvcSyntax::Pps(_)) {
                        pps = Some(id);
                    }
                    nal
                }
                VvcRestartParameter::Declared { record, nal } => {
                    if record >= picture.record
                        || session
                            .frame(record)
                            .is_none_or(|f| f.track_id != frame.track_id)
                    {
                        return Err(invalid());
                    }
                    nal.clone()
                }
            };
            remaining = remaining
                .checked_sub(nal.encoded_len())
                .ok_or_else(invalid)?;
            nals.push(nal);
        }
        let FrameSyntax::Vvc { layer, .. } = &picture.syntax else {
            return Err(invalid());
        };
        let id = VvcLayerId::try_from(layer.spatial).map_err(|e| e.to_string())?;
        let config = VvcConfig::try_from_active_parameter_sets_in_layer(&nals, id)
            .map_err(|e| e.to_string())?;
        let header = if for_slice && picture.coded.start < first_vcl.0 as usize {
            let bytes = read(
                SubUnitId(picture.coded.start as u32),
                VvcAccessUnitAssembler::<()>::MAX_UNIT_BYTES,
            )?;
            let ph = VvcInspectedNal::decode_wire_with(
                &mut ByteReader::from_bytes(bytes),
                VvcNalContext::Picture {
                    config: &config,
                    picture_header: None,
                },
            )
            .map_err(|e| e.to_string())?;
            let VvcInspectedSyntax::PictureHeader(ph) = ph.syntax else {
                return Err(invalid());
            };
            Some(ph)
        } else {
            None
        };
        Ok(Some(Self {
            group: picture.group.clone(),
            config,
            pps,
            header,
        }))
    }

    fn context(&self, unit: &SubUnit) -> VvcNalContext<'_> {
        if !self.group.contains(&(unit.id.0 as usize)) {
            return VvcNalContext::Unresolved;
        }
        match nal_type(unit) {
            Some(VvcNaluType::PpsNut) if self.pps == Some(unit.id) => {
                VvcNalContext::Sequence(self.config.sequence())
            }
            Some(ty) if ty.is_vcl() || ty == VvcNaluType::PhNut => VvcNalContext::Picture {
                config: &self.config,
                picture_header: self.header.as_deref(),
            },
            _ => VvcNalContext::Unresolved,
        }
    }
}

pub(super) fn trace_unresolved(raw: Bytes) -> Trace {
    trace(VvcInspectedNal::inspect_bytes_with(
        raw,
        VvcNalContext::Unresolved,
    ))
}

fn timing_context<'a>(session: &'a AnalysisSession, unit: &SubUnit) -> Option<VvcNalContext<'a>> {
    if nal_type(unit) != Some(VvcNaluType::PrefixSeiNut) {
        return None;
    }
    assemblies(session)?
        .vvc_picture_timing(unit.id)
        .map(VvcNalContext::PictureTiming)
}

pub(super) fn trace_indexed(raw: Bytes, ctx: IndexedUnit<'_>) -> Trace {
    if let Some(context) = timing_context(ctx.session, ctx.unit) {
        return trace(VvcInspectedNal::inspect_bytes_with(raw, context));
    }
    if !needed(ctx.unit) {
        return trace_unresolved(raw);
    }
    let resolved = Picture::load(ctx, nal_type(ctx.unit).is_some_and(VvcNaluType::is_vcl));
    let context = resolved
        .as_ref()
        .ok()
        .and_then(Option::as_ref)
        .map_or(VvcNalContext::Unresolved, |picture| {
            picture.context(ctx.unit)
        });
    let (tree, error) = trace(VvcInspectedNal::inspect_bytes_with(raw, context));
    (tree, error.or_else(|| resolved.err()))
}

/// Elementary packets carry one NAL. For a transport stream the reader has
/// already recorded each NAL's range within the exact reassembled AU.
pub(crate) fn trace_vvc_annex_b(
    session: &AnalysisSession,
    frame: &MediaFrame,
    raw: Bytes,
    verified: bool,
) -> Trace {
    let source = vvc_source(session, frame.id);
    let mut units = frame
        .sub_units
        .iter()
        .filter_map(|id| session.sub_unit(*id))
        .filter(|unit| unit.inspect_target == t::VVC_NALU);
    let resolved = if verified && let Some(unit) = units.clone().find(|unit| needed(unit)) {
        let with_slice = units
            .clone()
            .any(|u| nal_type(u).is_some_and(VvcNaluType::is_vcl));
        Picture::load(
            IndexedUnit {
                session,
                frame,
                unit,
            },
            with_slice,
        )
    } else {
        Ok(None)
    };
    let picture = resolved.as_ref().ok().and_then(Option::as_ref);
    let first = frame.index == 0
        || (verified
            && (source.is_some()
                || assemblies(session).is_some_and(|index| index.vvc_missing_zero(frame.id))));
    let (tree, error) = trace(VvcInspectedAnnexB::inspect_fragment(
        raw,
        first,
        |i, range| {
            let Some(unit) = units.next() else {
                return VvcNalContext::Unresolved;
            };
            let matches = match source {
                Some(au) => au.nals.get(i).is_some_and(|n| n.nal_range == range),
                None => {
                    i == 0
                        && unit.byte_range
                            == (frame.byte_range.start + range.start
                                ..frame.byte_range.start + range.end)
                }
            };
            if !verified || !matches || unit.frame_id != frame.id {
                return VvcNalContext::Unresolved;
            }
            timing_context(session, unit)
                .unwrap_or_else(|| picture.map_or(VvcNalContext::Unresolved, |p| p.context(unit)))
        },
    ));
    (tree, error.or_else(|| resolved.err()))
}
