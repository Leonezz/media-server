//! An Annex F decoder view need not be a standalone AV2 bitstream.
//! Reassemble the retained physical records under the ordinary rules before
//! allowing the same streaming pass to write anything to a destination.
use std::io::Write;

use codec_av2::{
    assembly::{Av2OperatingPointAssembler, Av2OutputOrder, Av2TemporalAssembler, Av2TemporalUnit},
    decode::ReconstructionHistory,
    obu::Av2Obu,
};
use wire_codec::WireDecode;
use yams_diagnostics::ResultExt;

use crate::{
    AnalysisSession, AnalyzerError, AnalyzerResult, Av2OperatingPoint,
    ingest::elementary::{AssemblyIndex, av2_frame_color},
};

use super::{ExportPlan, ExportRequest, ExportTarget, PreparedExport, plan::Layout};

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
    if range.start_frame != 0 || range.end_frame + 1 != session.frames.len() {
        return Err(AnalyzerError::InvalidRange(
            "AV2 layer extraction requires the entire source record range".into(),
        ));
    }
    let first = index
        .frames()
        .first()
        .ok_or(AnalyzerError::EmptyInput("AV2 operating point"))?;
    let total_bytes = emit(session, point, &mut std::io::sink(), checkpoint)?;
    Ok(PreparedExport {
        plan: ExportPlan {
            requested_start: 0,
            output: super::ExportRange {
                snap_to_gop_idr: false,
                ..range
            },
            total_bytes,
            config_count: 0,
            prefix_units: 0,
            damaged_records: 0,
            first_damaged: None,
            first_picture: Some(first.record),
            target,
            configurations: Vec::new(),
        },
        writer: Box::new(Layout::Av2Point(point)),
    })
}

pub(super) fn emit(
    session: &AnalysisSession,
    point: Av2OperatingPoint,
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
    for unit in &session.sub_units {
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
    projection.finish()?;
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

    pub(super) fn finish(self) -> AnalyzerResult<()> {
        self.full
            .finish_bitstream()
            .diagnose(AnalyzerError::InvalidRecord)?;
        self.selector
            .finish_bitstream()
            .diagnose(AnalyzerError::InvalidRecord)?;
        self.standalone.finish()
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

    fn finish(self) -> AnalyzerResult<()> {
        self.check_multistream()?;
        self.assembler
            .finish_bitstream()
            .diagnose(AnalyzerError::InvalidRecord)?;
        if self.projected.finish() != self.delivered.finish() {
            return Err(AnalyzerError::InvalidRange(
                "AV2 standalone output changes the final display order".into(),
            ));
        }
        Ok(())
    }
}
