//! An Annex F decoder view need not be a standalone AV2 bitstream.
//! Reassemble the retained physical records under the ordinary rules before
//! allowing the same streaming pass to write anything to a destination.
use std::io::Write;

use codec_av2::{
    assembly::{
        Av2DecodeStep, Av2OperatingPointAssembler, Av2OutputOrder, Av2RandomAccess,
        Av2TemporalAssembler, Av2TemporalUnit,
    },
    decode::ReconstructionHistory,
    frame::Av2FrameSources,
    obu::{Av2Obu, Av2ObuType},
};
use wire_codec::WireDecode;
use yams_diagnostics::ResultExt;

use crate::{
    AnalysisSession, AnalyzerError, AnalyzerResult, Av2OperatingPoint, FrameId, MediaFrame,
    ingest::elementary::{AssemblyIndex, FrameSyntax, assemblies, av2_frame_color},
    presentation::ActionKind,
};

use super::{ExportPlan, ExportRange, ExportRequest, ExportTarget, PreparedExport, plan::Layout};

pub(super) fn prepare(
    index: &AssemblyIndex,
    session: &AnalysisSession,
    request: ExportRequest,
    checkpoint: &mut dyn FnMut() -> AnalyzerResult<()>,
) -> AnalyzerResult<PreparedExport> {
    let ExportRequest { range, target } = request;
    let [video] = session.tracks.as_slice() else {
        return Err(AnalyzerError::InvalidTrackSelection);
    };
    if video.codec != crate::codecs::AV2 || target != ExportTarget::Av2AnnexB(video.id) {
        return Err(AnalyzerError::InvalidTrackSelection);
    }
    let Some(point) = index
        .requested_av2_operating_point()
        .filter(|_| index.av2_complete_stream())
    else {
        return Err(AnalyzerError::InvalidRange(
            "AV2 layer extraction requires an explicit operating point and a complete bitstream"
                .into(),
        ));
    };
    let start = range.start_frame;
    let first = if start == 0 {
        index
            .frames()
            .first()
            .ok_or(AnalyzerError::EmptyInput("AV2 operating point"))?
            .record
    } else {
        check_start(
            session,
            &session.frames[start],
            session.frames[range.end_frame].id,
            None,
            checkpoint,
        )?
    };
    let total_bytes = emit(session, point, range, &mut std::io::sink(), checkpoint)?;
    Ok(PreparedExport {
        plan: ExportPlan {
            requested_start: start,
            output: super::ExportRange {
                snap_to_gop_idr: false,
                ..range
            },
            total_bytes,
            config_count: 0,
            prefix_units: 0,
            damaged_records: 0,
            first_damaged: None,
            first_picture: Some(first),
            target,
            configurations: Vec::new(),
        },
        writer: Box::new(Layout::Av2Point(point)),
    })
}

/// Cold reassembly alone cannot detect a lost inherited declaration or
/// an old picture released by the new CLK (§7.4.3). Check the original
/// selected instructions before projecting an interval into a fresh history.
pub(super) fn check_start(
    session: &AnalysisSession,
    first: &MediaFrame,
    last: FrameId,
    declaration: Option<FrameId>,
    checkpoint: &mut dyn FnMut() -> AnalyzerResult<()>,
) -> AnalyzerResult<FrameId> {
    let invalid = || {
        AnalyzerError::InvalidRange(format!(
            "AV2 record #{} must start an independent closed temporal unit for the selected operating point",
            first.id.0,
        ))
    };
    let index = assemblies(session).ok_or_else(invalid)?;
    let &start = first.sub_units.first().ok_or_else(invalid)?;
    let key = index.for_unit(start).next().ok_or_else(invalid)?;
    let binding = index.av2_point_binding(start).ok_or_else(invalid)?;
    if key.group.start != start.0 as usize {
        return Err(invalid());
    }
    // A playback restart covers all active streams. §§7.3.1, 7.4.6 and
    // AV2-ISOBMFF §3.3.5 allow the absent streams to join on later keys.
    // Check the first retained instruction in each *present* X. Cold
    // assembly still has to establish a closed entry from the full TU.
    match key.syntax {
        FrameSyntax::Av2 {
            access: Av2RandomAccess::Closed,
            step: Av2DecodeStep::Restart,
            ..
        } => {}
        FrameSyntax::Av2 {
            access: Av2RandomAccess::RequiresContext,
            step: Av2DecodeStep::Continue,
            ..
        } if matches!(
            index.requested_av2_operating_point(),
            Some(Av2OperatingPoint::Global(_))
        ) =>
        {
            let mut previous = None;
            for instruction in index.for_unit(start) {
                let FrameSyntax::Av2 { header, .. } = instruction.syntax else {
                    return Err(invalid());
                };
                if previous.replace(header.xlayer_id()) != Some(header.xlayer_id())
                    && header.obu_type != Av2ObuType::ClosedLoopKey
                {
                    return Err(invalid());
                }
            }
        }
        _ => return Err(invalid()),
    }
    // Only the exact sample description can supply earlier physical OBUs.
    // A moov at the end of the source can have larger byte offsets than mdat.
    let retained = |id| {
        id >= start
            || declaration.is_some_and(|d| session.sub_unit(id).is_some_and(|u| u.frame_id == d))
    };
    // §6.10.1 allows unrelated OPS to persist across a CLK. The replay
    // cursor conservatively keeps the whole bank; extraction requires the
    // actual OPS and each instruction's resolved HLS and picture sources.
    if !retained(binding.source) {
        return Err(invalid());
    }
    let graph = session.presentation();
    let records = session.track_frames(first.track_id);
    let begin = records.partition_point(|&id| id < first.id);
    let end = records.partition_point(|&id| id <= last);
    for &record in records.range(begin..end) {
        checkpoint()?;
        for action in graph.actions_for_record(record).filter(|a| {
            matches!(
                a.kind,
                ActionKind::Reconstruct(_) | ActionKind::ShowExisting { .. }
            )
        }) {
            if !action
                .configuration
                .and_then(|id| graph.configuration(id))
                .is_some_and(|c| c.units.iter().copied().all(retained))
            {
                return Err(AnalyzerError::InvalidRange(format!(
                    "AV2 record #{} requires a parameter from before the requested range",
                    record.0
                )));
            }
            let sources = action.units.first().and_then(|&id| index.av2_sources(id));
            let independent = match sources {
                Some(Av2FrameSources::References(refs)) => {
                    refs.iter().all(|r| r.is_some_and(|id| id >= start))
                }
                Some(Av2FrameSources::ShowExisting(id)) => *id >= start,
                None => false,
            };
            if !independent
                || graph.displays_for_action(action.id).any(|event| {
                    event
                        .target
                        .ok()
                        .and_then(|id| graph.picture(id))
                        .and_then(|p| graph.action(p.producer))
                        .is_none_or(|producer| producer.record < first.id)
                })
            {
                return Err(AnalyzerError::InvalidRange(format!(
                    "AV2 reference or display at record #{} requires a picture from before the requested range",
                    record.0
                )));
            }
        }
    }
    Ok(key.record)
}

pub(super) fn emit(
    session: &AnalysisSession,
    point: Av2OperatingPoint,
    range: ExportRange,
    output: &mut dyn Write,
    checkpoint: &mut dyn FnMut() -> AnalyzerResult<()>,
) -> AnalyzerResult<usize> {
    let mut projection = Projection::new(point);
    let mut written = 0usize;
    let mut visit = |unit: Av2TemporalUnit| -> AnalyzerResult<()> {
        written = written.checked_add(unit.encoded_len()).ok_or_else(|| {
            AnalyzerError::InvalidRange("AV2 output exceeds platform limits".into())
        })?;
        // Offsets are in the original byte domain, including the actual
        // Annex B length width. An IVF record boundary need not be a TU.
        for record in unit.obus() {
            output.write_all(&session.source.slice_bytes(record.range())?)?;
        }
        Ok(())
    };
    let first = session.frames[range.start_frame]
        .sub_units
        .first()
        .ok_or(AnalyzerError::EmptyInput("AV2 temporal unit"))?;
    // The next physical record must start a new TU. An unselected OBU
    // can still belong to the preceding TU, even across an IVF boundary.
    let next = session.frames.get(range.end_frame + 1);
    let end = if let Some(record) = next {
        let boundary = record
            .sub_units
            .first()
            .filter(|&&id| {
                assemblies(session)
                    .and_then(|index| index.av2_point_binding(id))
                    .is_some()
            })
            .ok_or_else(|| {
                AnalyzerError::InvalidRange(
                    "AV2 layer extraction must end at a complete temporal unit".into(),
                )
            })?;
        boundary.0 as usize
    } else {
        session.sub_units.len()
    };
    for unit in session.sub_units.range(first.0 as usize..end) {
        checkpoint()?;
        let obu = Av2Obu::decode_exact(session.source.slice_bytes(unit.byte_range.clone())?)
            .diagnose(AnalyzerError::InvalidRecord)?;
        if let Some(unit) = projection.push(unit.byte_range.start, obu)? {
            visit(unit)?;
        }
    }
    if let Some(last) = projection.finish_unit()? {
        visit(last)?;
    }
    projection.finish(next.is_none())?;
    Ok(written)
}

/// One continuous Annex B history. A raw reader supplies physical OBU
/// positions, an MP4 reader positions in the reconstructed elementary stream.
pub(super) struct Projection {
    full: Av2TemporalAssembler,
    selector: Av2OperatingPointAssembler,
    standalone: Standalone,
}

impl Projection {
    pub(super) fn new(point: Av2OperatingPoint) -> Self {
        Self {
            full: Av2TemporalAssembler::default(),
            selector: Av2OperatingPointAssembler::new(point),
            standalone: Standalone::default(),
        }
    }

    fn select(&mut self, original: Av2TemporalUnit) -> AnalyzerResult<Av2TemporalUnit> {
        let selection = self
            .selector
            .select(&self.full, &original)
            .diagnose(AnalyzerError::InvalidRecord)?;
        // Annex F.3.2 preserves every TD. A TU left with just that delimiter
        // or HLS (even a metadata cancellation) fails §§7.3.1 and 7.3.6.
        let unit = selection.unit.ok_or_else(|| {
            AnalyzerError::InvalidRange(format!(
                "AV2 operating point {} leaves an empty temporal unit at byte {}",
                self.selector.choice(),
                original.obus()[0].offset
            ))
        })?;
        // Both selected assemblers omit the same OBUs. A declaration or
        // cancellation on a removed layer can still affect a kept picture
        // in the source (§6.16), so compare it before checking standalone use.
        for (&i, kept) in selection.frame_indices.iter().zip(unit.frames()) {
            let source = &original.frames()[i];
            if !source.same_metadata(kept) {
                return Err(AnalyzerError::InvalidRange(format!(
                    "AV2 layer extraction changes effective metadata at byte {}",
                    original.obus()[source.obu_range().start].offset
                )));
            }
        }
        self.standalone.check(&unit)?;
        Ok(unit)
    }

    fn push(&mut self, offset: usize, obu: Av2Obu) -> AnalyzerResult<Option<Av2TemporalUnit>> {
        self.full
            .push(offset, obu)
            .diagnose(AnalyzerError::InvalidRecord)?
            .map(|tu| self.select(tu))
            .transpose()
    }

    fn finish_unit(&mut self) -> AnalyzerResult<Option<Av2TemporalUnit>> {
        self.full
            .finish()
            .diagnose(AnalyzerError::InvalidRecord)?
            .map(|tu| self.select(tu))
            .transpose()
    }

    /// The adapter has already validated and delimited exactly one TU.
    pub(super) fn sample(
        &mut self,
        base: usize,
        mut bytes: tokio_util::bytes::Bytes,
    ) -> AnalyzerResult<Av2TemporalUnit> {
        let invalid =
            || AnalyzerError::InvalidRange("expected one reconstructed AV2 temporal unit".into());
        let mut offset = base;
        while !bytes.is_empty() {
            let (obu, rest) =
                Av2Obu::decode_prefix(bytes).diagnose(AnalyzerError::InvalidRecord)?;
            let len = obu.encoded_len();
            if self.push(offset, obu)?.is_some() {
                return Err(invalid());
            }
            offset += len; // already checked by push()
            bytes = rest;
        }
        self.finish_unit()?.ok_or_else(invalid)
    }

    pub(super) fn finish(self, source_end: bool) -> AnalyzerResult<()> {
        self.full
            .finish_bitstream()
            .diagnose(AnalyzerError::InvalidRecord)?;
        self.selector
            .finish_bitstream()
            .diagnose(AnalyzerError::InvalidRecord)?;
        self.standalone.finish(source_end)
    }
}

#[derive(Default)]
struct Standalone {
    assembler: Av2TemporalAssembler,
    reconstruction: Option<ReconstructionHistory>,
    projected: Av2OutputOrder<usize>,
    delivered: Av2OutputOrder<usize>,
    // Physical X IDs present in the current multistream sequence (§7.3.1).
    xlayers: u32,
}

impl Standalone {
    fn check(&mut self, selected: &Av2TemporalUnit) -> AnalyzerResult<()> {
        let start = selected.obus()[0].offset;
        let changed = || {
            AnalyzerError::InvalidRange(format!(
                "AV2 standalone assembly changes the selected stream at byte {start}"
            ))
        };
        // The selector uses the original access points and leading-picture
        // boundaries. A new consumer sees only the surviving OBUs. In
        // particular, §7.3.6 still applies to *all* declared points.
        for record in selected.obus() {
            self.assembler
                .push(record.offset, record.obu.clone())
                .diagnose(AnalyzerError::InvalidRecord)?;
        }
        let actual = self
            .assembler
            .finish()
            .diagnose(AnalyzerError::InvalidRecord)?
            .ok_or_else(changed)?;
        if self.reconstruction.is_none() || actual.ends_previous_multistream() {
            self.check_multistream()?;
            self.xlayers = 0;
            if !actual.is_closed_random_access() {
                return Err(changed());
            }
        }
        if actual.has_multistream_declaration() {
            for group in actual.extended_layers() {
                self.xlayers |= 1 << group[0].header().xlayer_id();
            }
        }
        self.reconstruction = Some(
            ReconstructionHistory::advance(self.reconstruction.as_ref(), &actual).map_err(|e| {
                AnalyzerError::InvalidRange(format!("AV2 reconstruction at byte {start}: {e}"))
            })?,
        );
        if selected.frames().len() != actual.frames().len()
            || selected.decode_step() != actual.decode_step()
            || selected.ends_previous_multistream() != actual.ends_previous_multistream()
        {
            return Err(changed());
        }
        for (a, b) in selected.frames().iter().zip(actual.frames()) {
            let same_layers = match (a.layer_selection(), b.layer_selection()) {
                (Some(x), Some(y)) => x.same_parameters(y),
                (None, None) => true,
                _ => false,
            };
            if !same_layers
                || a.stream_id() != b.stream_id()
                || a.header() != b.header()
                || a.info() != b.info()
                || a.is_discarded() != b.is_discarded()
                || !a.config().same_decoder_config(b.config())
                || !a.same_metadata(b)
                || a.film_grain_offset() != b.film_grain_offset()
                || !a
                    .quantization_matrix_levels()
                    .eq(b.quantization_matrix_levels())
                || a.quantization_matrix_levels().any(|level| {
                    a.quantization_matrix_offset(level) != b.quantization_matrix_offset(level)
                })
            {
                return Err(changed());
            }
            if av2_frame_color(a, selected) != av2_frame_color(b, &actual) {
                return Err(AnalyzerError::InvalidRange(format!(
                    "AV2 standalone output changes the selected colour at byte {}",
                    selected.obus()[a.obu_range().start].offset
                )));
            }
        }
        // Compare implicit releases by the original producer, not just
        // equal display hints. Explicit redisplays are covered by frame info.
        let releases = |order: &mut Av2OutputOrder<usize>, unit: &Av2TemporalUnit| {
            order.observe_unit(unit, |i| {
                unit.obus()[unit.frames()[i].obu_range().start].offset
            })
        };
        if releases(&mut self.projected, selected) != releases(&mut self.delivered, &actual) {
            return Err(changed());
        }
        Ok(())
    }

    fn check_multistream(&self) -> AnalyzerResult<()> {
        if self.xlayers.count_ones() == 1 {
            return Err(AnalyzerError::InvalidRange(
                "AV2 extraction leaves only one X layer under a multistream declaration".into(),
            ));
        }
        Ok(())
    }

    fn finish(self, source_end: bool) -> AnalyzerResult<()> {
        self.check_multistream()?;
        self.assembler
            .finish_bitstream()
            .diagnose(AnalyzerError::InvalidRecord)?;
        let pending = self.projected.finish();
        if pending != self.delivered.finish() {
            return Err(AnalyzerError::InvalidRange(
                "AV2 standalone output changes the final display order".into(),
            ));
        }
        // §§7.1, 7.4.3 and 7.21.5. A later instruction (even a new CLK)
        // can release the very same pictures as EOF. Do not move that
        // release to the cut. Check all selected streams, including absent Xs.
        if !source_end && !pending.is_empty() {
            return Err(AnalyzerError::InvalidRange(
                "AV2 interval ends with pictures still pending display".into(),
            ));
        }
        Ok(())
    }
}
