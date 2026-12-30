//! AV2-ISOBMFF §§3.2.3 and 3.4.1. Direct visual properties describe
//! only the lowest embedded layer in the lowest extended layer.

use super::*;
use codec_av2::{lcr::Av2LayerConfigurationRecord, obu::GLOBAL_XLAYER_ID};

pub(super) fn check_entry(
    config: &Av2CodecConfiguration,
    pixi: Option<&Av2PixelInformationBox>,
) -> Mp4AdapterResult<()> {
    av2::validate_sequence_bank(config)?;
    av2::check_transport_channels(pixi)?;
    // §3.4.1 step 2 is a prefix, not a licence to interleave declarations
    // with sample data. AV2 §§7.3.6–7 require at least one output in X
    // before the first local declaration of a later X. See also Issue 2.
    let mut local = config
        .obus()
        .iter()
        .map(|o| o.header().xlayer_id())
        .filter(|&x| x != GLOBAL_XLAYER_ID);
    if let Some(first) = local.next()
        && local.any(|x| x != first)
    {
        return Err(Mp4AdapterError::UnsupportedCodec(
            "av2C local headers for multiple extended layers cannot form one Annex B prefix".into(),
        ));
    }
    Ok(())
}

/// §7.6 permits X labels to be reassigned. The decoder context follows
/// the sub-stream index, even when that stream is absent from a TU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2DirectLayer {
    stream: u8,
    embedded: u8,
}

/// Binding of the sample entry's direct properties (§3.2.3). Reset at a
/// discontinuity or description change. The first MSDO changes the namespace
/// even if this particular TU cannot use the properties.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Av2DirectBinding {
    #[default]
    Pending,
    Bound(Av2DirectLayer),
    /// The first MSDO omitted the previously bound physical X layer.
    Unlisted,
}

impl Av2DirectBinding {
    /// AV2-ISOBMFF §3.2.3. Visual properties on the entry need the
    /// same direct layer even on samples without a visual group.
    pub fn required_by_entry(entry: &SampleEntry) -> bool {
        let entry = match entry {
            SampleEntry::PreservedAv2(source) => source.entry(),
            other => other,
        };
        matches!(entry, SampleEntry::Av2 { pixi, pasp, visual_ext, additional_colr, .. }
            if pixi.is_some() || pasp.is_some() || !visual_ext.is_empty() || !additional_colr.is_empty())
    }

    pub(crate) fn for_file(
        &mut self,
        unit: &Av2TemporalUnit,
        has_properties: bool,
    ) -> Mp4AdapterResult<Option<Av2DirectLayer>> {
        // §7.3.1. Assembly can retain evidence from a partial join,
        // but a complete multistream TU needs a common declaration.
        if unit.extended_layers().nth(1).is_some() && !unit.has_multistream_declaration() {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 multistream output requires an active MSDO or global LCR".into(),
            ));
        }
        // A per-sample visual group may be absent between two assignments.
        // Keep following the logical stream even on ungrouped samples.
        let direct = self.observe(unit);
        if has_properties {
            direct.map(Some)
        } else {
            Ok(None)
        }
    }

    /// Observe each assembled TU in decoding order. For a transactional
    /// export, observe on a copy until the entire sample has been accepted.
    pub fn observe(&mut self, unit: &Av2TemporalUnit) -> Mp4AdapterResult<Av2DirectLayer> {
        if let Self::Bound(mut layer) = *self
            && unit.initial_stream_assignment().is_some()
        {
            *self = match unit.successor_stream_id(layer.stream) {
                Some(index) => {
                    layer.stream = index;
                    Self::Bound(layer)
                }
                None => Self::Unlisted,
            };
        }
        let previous = match *self {
            Self::Pending => None,
            Self::Bound(layer) => Some(layer),
            Self::Unlisted => return Err(unsupported()),
        };
        let layer = Av2DirectLayer::resolve(previous, unit)?;
        *self = Self::Bound(layer);
        Ok(layer)
    }
}

fn unsupported() -> Mp4AdapterError {
    Mp4AdapterError::UnsupportedCodec(
        "AV2 direct sample-entry properties require an unambiguous first layer".into(),
    )
}

impl Av2DirectLayer {
    fn of(frame: &Av2CodedFrame) -> Self {
        Self {
            stream: frame.stream_id(),
            embedded: frame.header().mlayer_id(),
        }
    }

    fn resolve(previous: Option<Self>, unit: &Av2TemporalUnit) -> Mp4AdapterResult<Self> {
        let first = &unit.frames()[0];
        let selection = first.layer_selection();
        // The first picture of a sparse TU can belong to another stream.
        // A non-output long-term prefix can also precede a lower M (§7.3.9).
        let stream = previous.map_or_else(|| first.stream_id(), |d| d.stream);
        let base = unit
            .frames()
            .iter()
            .filter(|f| f.stream_id() == stream)
            .min_by_key(|f| f.header().mlayer_id());
        let direct = previous
            .or_else(|| base.map(Av2DirectLayer::of))
            .ok_or_else(unsupported)?;
        if let Some(msdo) = selection
            .and_then(|s| s.msdo())
            .and_then(|s| s.obu().msdo())
        {
            let lowest = msdo
                .sub_streams
                .iter()
                .enumerate()
                .min_by_key(|(_, s)| s.sub_xlayer_id);
            if lowest.map(|(i, _)| i) != Some(usize::from(direct.stream)) {
                return Err(unsupported());
            }
        } else if let Some(Av2LayerConfigurationRecord::Global(global)) = selection
            .and_then(|s| s.global())
            .and_then(|s| s.obu().layer_configuration_record())
        {
            if global.xlayer_ids().next() != Some(direct.stream) {
                return Err(unsupported());
            }
        } else if direct.stream != first.stream_id() {
            return Err(unsupported());
        }
        if let Some(base) = base {
            let h = base.header();
            if h.mlayer_id() < direct.embedded {
                return Err(unsupported());
            }
            if let Some(selection) = base.layer_selection() {
                for source in selection.local().into_iter().chain(selection.global()) {
                    if let Some(info) = source
                        .xlayer_info(h.xlayer_id())
                        .and_then(|x| x.lcr_embedded_layer_info.as_ref())
                        && info.lcr_mlayer_map.trailing_zeros() != u32::from(direct.embedded)
                    {
                        return Err(unsupported());
                    }
                }
            }
        }
        Ok(direct)
    }

    pub(crate) fn identity(self) -> av2::Av2EmbeddedLayer {
        av2::Av2EmbeddedLayer {
            stream_id: self.stream,
            mlayer_id: self.embedded,
        }
    }

    /// Physical (X, M) in this TU. A sparse TU may omit this layer.
    pub fn physical(self, unit: &Av2TemporalUnit) -> Option<(u8, u8)> {
        self.identity().physical(unit)
    }

    /// Match nclx against each represented T's selected LCR and OPS.
    pub fn validate_color(
        self,
        unit: &Av2TemporalUnit,
        color: codec_av2::content::Av2Color,
    ) -> Mp4AdapterResult<()> {
        let mut seen = 0u8;
        for frame in unit.frames().iter().filter(|f| Self::of(f) == self) {
            let bit = 1 << frame.header().tlayer_id();
            if seen & bit == 0 {
                av2::frame_color(unit, frame, Some(color))?;
                seen |= bit;
            }
        }
        Ok(())
    }

    pub(super) fn access_header(self, unit: &Av2TemporalUnit) -> Option<Av2ObuHeader> {
        if !unit.frames().iter().any(|f| {
            f.stream_id() == self.stream
                && matches!(
                    f.header().obu_type,
                    Kind::ClosedLoopKey | Kind::OpenLoopKey | Kind::RasFrame
                )
        }) {
            return None;
        }
        unit.frames()
            .iter()
            .find(|f| Self::of(f) == self)
            .map(Av2CodedFrame::header)
    }

    pub(crate) fn validate_properties(
        self,
        unit: &Av2TemporalUnit,
        pixi: Option<&Av2PixelInformationBox>,
        content: Option<Av2ContentInterpretation>,
        has_nclx: bool,
    ) -> Mp4AdapterResult<()> {
        if let (Some(pixi), Some(layer)) = (pixi, self.physical(unit)) {
            pixi.validate_direct(unit, layer)?;
        }
        if has_nclx {
            let color = content
                .and_then(|ci| ci.color())
                .unwrap_or(av2::DEFAULT_COLOR);
            self.validate_color(unit, color)?;
        }
        Ok(())
    }
}

impl Av2AnnexBExtractor {
    pub(super) fn has_direct_properties(&self) -> bool {
        self.pixi.is_some()
            || self.has_nclx
            || self.content.is_some()
            || self.clli.is_some()
            || self.mdcv.is_some()
    }

    pub(super) fn verify_properties(
        &self,
        input: &Av2TemporalUnit,
        output: &Av2TemporalUnit,
        direct: Option<Av2DirectLayer>,
        transport: bool,
    ) -> Mp4AdapterResult<()> {
        // Only single-M transport merges the sample-entry properties
        // into a common CI. With embedded layers, check the actual
        // direct layer and each other layer separately below.
        if transport && av2::active(input)?.syntax().prefix.max_mlayer_id == 0 {
            let signalled = av2::active(output)?.content_interpretation().copied();
            if signalled != self.content
                || av2::resolved_content(output, signalled, self.has_nclx)?
                    != av2::active(input)?.content_interpretation().copied()
            {
                return Err(Mp4AdapterError::Av2ConfigurationMismatch);
            }
            return output
                .frames()
                .iter()
                .try_for_each(|frame| self.verify_hdr(frame));
        }
        let Some(direct) = direct else {
            return Ok(());
        };
        direct.validate_properties(input, self.pixi.as_ref(), self.content, self.has_nclx)?;
        // Check each represented T once per M. Layer declarations and
        // applicable OPS colours are fixed within the assembled TU.
        let mut previous = None;
        let mut checked = 0u8;
        for (before, after) in input.frames().iter().zip(output.frames()) {
            let layer = Av2DirectLayer::of(before);
            let ci = after.config().content_interpretation().copied();
            if layer.stream != direct.stream {
                if ci.is_some() {
                    return Err(Mp4AdapterError::Av2ConfigurationMismatch);
                }
                continue;
            }
            if previous != Some(layer.embedded) {
                checked = 0;
                previous = Some(layer.embedded);
            }
            let bit = 1 << before.header().tlayer_id();
            if layer == direct {
                if ci != self.content {
                    return Err(Mp4AdapterError::Av2ConfigurationMismatch);
                }
                self.verify_hdr(after)?;
            } else if let Some(ci) = ci
                && (ci.chroma_positions.is_some()
                    || ci.aspect_ratio.is_some()
                    || (checked & bit == 0 && ci.color() != av2::frame_color(input, before, None)?))
            {
                // §7.3.8.11 can propagate CI to a dependent M. A property
                // of the base layer alone cannot change another picture.
                return Err(Mp4AdapterError::UnsupportedCodec(
                    "AV2 direct content interpretation would change another embedded layer".into(),
                ));
            }
            checked |= bit;
        }
        Ok(())
    }
}
