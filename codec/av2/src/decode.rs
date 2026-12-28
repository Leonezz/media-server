//! Software reconstruction of individual producers within a complete AV2 temporal unit. Output is in *coding* order, including delayed pictures. No
//! picture receives a display event merely because a byte stream ended.

#[cfg(feature = "decode")]
use std::panic::{AssertUnwindSafe, catch_unwind};

#[cfg(feature = "decode")]
use {
    crate::{assembly::Av2FrameConfig, film_grain::Av2FilmGrainObu, obu::Av2Obu},
    bridge::Reconstruction,
    projection::{annex_b, check_backend_references},
    rav2d::{Data, PixelLayout, Rav2dError, Settings},
};

use crate::{
    assembly::{Av2AssemblyPosition, Av2CodedFrame, Av2TemporalUnit},
    errors::Av2CodecError,
    obu::{Av2ObuType, GLOBAL_XLAYER_ID},
    seq::{Av2ChromaFormat, Av2Profile, Av2SequenceHeader},
};

use chroma::Subsampling;

const MAX_LUMA_SAMPLES: u32 = 35_651_584;
const MAX_SIDE: u32 = 16_888;
const MAX_REFERENCE_SAMPLES: u64 = 6 * MAX_LUMA_SAMPLES as u64;

// Keep the existing 4:2:0 reference budget. A 4:2:0 picture has three
// samples per two luma pixels. Round up after accounting for both chroma
// planes, including the final column of an odd-width 4:2:2 picture.
fn reference_samples(seq: &Av2SequenceHeader, width: u32, height: u32) -> u64 {
    let luma = u64::from(width) * u64::from(height);
    if chroma::keeps_reference_pixels(seq) {
        return luma;
    }
    let (w, h) = Subsampling::plane(seq.prefix.chroma_format_idc, 1).size((width, height));
    ((luma + 2 * u64::from(w) * u64::from(h)) * 2).div_ceil(3)
}

// A closed key replaces the whole map. Open keys may coexist in every
// slot. Admission of ordinary pictures never depends on this extra cache.
fn can_keep_key(seq: &Av2SequenceHeader, kind: Av2ObuType) -> bool {
    let slots = u64::from(seq.reference_slots());
    let copies = match kind {
        Av2ObuType::ClosedLoopKey => 1,
        Av2ObuType::OpenLoopKey => slots,
        _ => return false,
    };
    let samples = reference_samples(
        seq,
        seq.prefix.max_frame_width(),
        seq.prefix.max_frame_height(),
    );
    !seq.prefix.single_picture_header_flag
        && samples * (slots + 1 + copies) <= MAX_REFERENCE_SAMPLES
}

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("AV2 reconstruction requires a closed-loop key and its parameters")]
    MissingReference,
    #[error("AV2 reconstruction exceeds the picture or reference buffer limit")]
    Limit,
    #[error("unsupported AV2 reconstruction feature: {0}")]
    Unsupported(&'static str),
    #[error("invalid AV2 input")]
    Syntax(#[from] Av2CodecError),
    #[cfg(feature = "decode")]
    #[error("AV2 reconstruction failed")]
    Backend(#[from] Rav2dError),
    #[error("AV2 reconstruction did not complete")]
    BackendFailure,
    #[error("reconstructed AV2 picture disagrees with the active sequence or frame")]
    InconsistentPicture,
    #[cfg(feature = "decode")]
    #[error("AV2 reconstruction disagrees with the raw decoded frame hash")]
    RawHashMismatch,
    #[cfg(feature = "decode")]
    #[error("AV2 reconstruction disagrees with the effective {0}")]
    MultiFrameMismatch(&'static str),
}

/// Check reconstruction limits without linking a pixel decoder. The caller
/// must independently establish continuity from a valid restart point.
pub fn check_unit(unit: &Av2TemporalUnit) -> Result<(), DecodeError> {
    ReconstructionHistory::check(None, unit, false).map(|_| ())
}

/// Feature-independent admission for an entire reconstruction chain. Each
/// §7.6 stream keeps its reservation even in temporal units where it is absent.
pub struct ReconstructionHistory {
    position: Av2AssemblyPosition,
    reservations: [u64; GLOBAL_XLAYER_ID as usize],
}

fn streams(unit: &Av2TemporalUnit) -> impl Iterator<Item = &[Av2CodedFrame]> {
    unit.frames()
        .chunk_by(|a, b| a.header().xlayer_id() == b.header().xlayer_id())
}

fn restarting_layers(unit: &Av2TemporalUnit) -> u32 {
    streams(unit)
        .map(|layer| &layer[0])
        .filter(|f| f.header().obu_type == Av2ObuType::ClosedLoopKey)
        .fold(0, |mask, f| mask | (1 << f.stream_id()))
}

impl ReconstructionHistory {
    /// Plan the next complete unit. On a discontinuity or an error discard
    /// the old history and start again at a closed access point.
    pub fn advance(previous: Option<&Self>, unit: &Av2TemporalUnit) -> Result<Self, DecodeError> {
        let previous = if unit.is_closed_random_access() {
            None
        } else {
            Some(
                previous
                    .filter(|h| unit.follows(&h.position))
                    .ok_or(DecodeError::MissingReference)?,
            )
        };
        Self::check(previous, unit, true)
    }

    fn check(
        previous: Option<&Self>,
        unit: &Av2TemporalUnit,
        require_start: bool,
    ) -> Result<Self, DecodeError> {
        let mut reservations = previous
            .filter(|_| !unit.ends_previous_multistream())
            .map(|h| h.reservations)
            .unwrap_or_default();
        if unit.frames().is_empty() {
            return Err(DecodeError::InconsistentPicture);
        }
        // The decoder releases every restarting layer before allocating
        // the first picture, even if a later layer shrinks considerably.
        let restart = restarting_layers(unit);
        for (x, reservation) in reservations.iter_mut().enumerate() {
            if restart & (1 << x) != 0 {
                *reservation = 0;
            }
        }
        for layer in streams(unit) {
            let first = &layer[0];
            let x = usize::from(first.stream_id());
            if require_start
                && reservations[x] == 0
                && first.header().obu_type != Av2ObuType::ClosedLoopKey
            {
                return Err(DecodeError::MissingReference);
            }
            let other = reservations.iter().sum::<u64>() - reservations[x];
            for frame in layer {
                if !first.config().same_stream_sequence(frame.config()) {
                    return Err(DecodeError::Unsupported(
                        "multiple sequences within an extended layer",
                    ));
                }
                reservations[x] = check_frame(frame, other)?;
            }
        }
        if reservations.iter().filter(|&&n| n != 0).count() > 1
            && unit.frames().iter().any(|f| {
                f.layer_selection()
                    .is_none_or(|s| s.msdo().is_none() && s.global().is_none())
            })
        {
            return Err(DecodeError::Unsupported("undeclared multistream"));
        }
        Ok(Self {
            position: unit.position(),
            reservations,
        })
    }
}

fn check_frame(frame: &Av2CodedFrame, other: u64) -> Result<u64, DecodeError> {
    let config = frame.config();
    let seq = config.syntax();
    let s = &seq.prefix;
    if s.max_mlayer_id != 0 {
        return Err(DecodeError::Unsupported("dependent layers"));
    }
    if matches!(s.seq_profile_idc, Av2Profile::Reserved(_)) {
        return Err(DecodeError::Unsupported("reserved sequence profile"));
    }
    if frame.info().missing_reference_history() {
        return Err(DecodeError::MissingReference);
    }
    switch::check(frame)?;
    // The backend only implements the default tables. A reset or an
    // unselected custom level does not change the decoded coefficients.
    if frame
        .quantization_matrix_levels()
        .any(|level| frame.quantization_matrix(level).is_some())
    {
        return Err(DecodeError::Unsupported("custom quantization matrix"));
    }
    quantization::deltas(frame)?;
    let info = frame.info();
    // rav2d derives only the rounded base index for TIP outputs.
    let local_tip = quantization::local_tip(frame);
    let tip_matches = local_tip || quantization::tip_matches(frame, [0; 2]);
    // §5.18.2 still selects a primary before returning from a TIP output.
    // A different base can be local only when the same primary is selected
    // and no reference slot will retain that base for later pictures.
    if let Some(explicit) = info.explicit_tip_q
        && (info.primary_reference() != explicit.inferred_primary
            || !tip_matches
            || (info.base_q_idx() != Some(explicit.inferred_base_q_idx)
                && !quantization::output_only(frame)))
    {
        return Err(DecodeError::Unsupported("explicit TIP quantization"));
    }
    // §7.16 uses the inherited chroma deltas only when deblocking. The
    // assembler keeps both deltas even across unfiltered TIP outputs.
    if !tip_matches {
        return Err(DecodeError::Unsupported(
            "TIP deblocking with chroma quantizer deltas",
        ));
    }
    if s.max_tlayer_id > 0 {
        // Switch/RAS carry explicit T0 references. The backend projection
        // also preserves the resolved order of ordinary temporal lists.
        // A bridge uses its original, layer-checked slot directly.
        if !matches!(
            frame.header().obu_type,
            Av2ObuType::ClosedLoopKey
                | Av2ObuType::RegularTileGroup
                | Av2ObuType::RegularSef
                | Av2ObuType::BridgeFrame
                | Av2ObuType::Switch
                | Av2ObuType::RasFrame
        ) {
            return Err(DecodeError::Unsupported(
                "temporal layers with special frame types",
            ));
        }
        if info.frame_is_inter == Some(true) {
            if seq.sequence_inter_config.enable_bru {
                return Err(DecodeError::Unsupported(
                    "temporal layers with BRU signalling",
                ));
            }
            if info.reference_slots().is_none_or(<[u8]>::is_empty)
                || info
                    .parameters
                    .as_ref()
                    .is_none_or(|p| p.reference_map_bit.is_none())
                || info.prediction.is_none()
            {
                return Err(DecodeError::Unsupported(
                    "unresolved temporal reference list",
                ));
            }
        }
    }
    if info
        .tile_groups
        .iter()
        .any(|g| !g.bru_tile_active.is_empty())
    {
        return Err(DecodeError::Unsupported("BRU tile activation"));
    }
    if info.tile_groups.len() > 1 && (!info.has_all_tiles() || info.tile_size_field_bit().is_none())
    {
        return Err(DecodeError::InconsistentPicture);
    }
    if seq.sequence_filter_config.disable_loopfilters_across_tiles && !local_tip {
        tile_filters::check(info, s.bit_depth())?;
    }
    mfh::check(frame)?;
    let (width, height) = (s.max_frame_width(), s.max_frame_height());
    let samples = reference_samples(seq, width, height);
    let retained = u64::from(seq.reference_slots()) + 1;
    if width > MAX_SIDE
        || height > MAX_SIDE
        || u64::from(width) * u64::from(height) > u64::from(MAX_LUMA_SAMPLES)
        || other + samples * retained > MAX_REFERENCE_SAMPLES
    {
        return Err(DecodeError::Limit);
    }
    if !matches!(s.bit_depth(), 8 | 10) {
        return Err(DecodeError::Unsupported("sample format"));
    }
    chroma::required(frame)?;
    // §5.18.3.1 clips a difference of expanded order hints. rav2d uses
    // signed modular subtraction on its u8 frame offsets. Within 127
    // steps both directions and equality are exact, including at wrap.
    if info.prediction_span > i8::MAX as u32 {
        return Err(DecodeError::Unsupported(
            "prediction order hints more than 127 steps apart",
        ));
    }
    if info.bridge_frame_ref_idx.is_some() {
        let source = frame
            .output_transition
            .and_then(|t| t.bridge_source)
            .ok_or(DecodeError::MissingReference)?;
        if matches!(
            source.kind,
            Av2ObuType::ClosedLoopKey | Av2ObuType::OpenLoopKey
        ) && !can_keep_key(seq, source.kind)
        {
            return Err(DecodeError::Limit);
        }
        let (w, h) = source.size;
        if source.kind != Av2ObuType::BridgeFrame && (w % 8 != 0 || h % 8 != 0) {
            // The public backend rows exclude reconstructed samples
            // between the coded edge and 4 * RefMiCols / RefMiRows.
            return Err(DecodeError::Unsupported(
                "bridge source requires unavailable reference padding",
            ));
        }
        let (w, h) = info
            .coded_size(seq, None)
            .ok_or(DecodeError::MissingReference)?;
        let extra = u64::from(w.next_multiple_of(8)) * u64::from(h.next_multiple_of(8));
        if other + samples * retained + source.retained_luma + extra > MAX_REFERENCE_SAMPLES {
            return Err(DecodeError::Limit);
        }
    } else if let Some(transition) = frame.output_transition
        && transition.bridge_slots != 0
        && !frame.header().obu_type.is_sef()
    {
        // Ordinary frames carry the assembler's exact list into the
        // backend, including when it was implicit on the original wire.
        // It is safe to overwrite a bridge slot without predicting from
        // it. No reference pixels or motion field can be injected there.
        let slots = info
            .reference_slots()
            .ok_or(DecodeError::MissingReference)?;
        if slots
            .iter()
            .any(|slot| transition.bridge_slots & (1 << slot) != 0)
        {
            return Err(DecodeError::Unsupported("prediction from a bridge picture"));
        }
        if frame.header().obu_type != Av2ObuType::RegularTileGroup
            || (info.frame_is_inter == Some(true)
                && info
                    .parameters
                    .as_ref()
                    .is_none_or(|p| p.reference_map_bit.is_none()))
        {
            return Err(DecodeError::Unsupported(
                "special frame with live bridge references",
            ));
        }
    }
    // Reserve the native map at the declared maximum. Separate key and
    // bridge copies are charged only for distinct live producers. A sole
    // stream can elect not to cache keys (can_keep_key).
    let extra = if chroma::keeps_reference_pixels(seq) {
        frame.output_transition.map_or(0, |t| t.retained_luma)
    } else {
        0
    };
    let reservation = samples * retained + extra;
    // A local TIP pass copies the unfiltered interpolation once. This
    // non-reference copy is charged here, never in the next layer's DPB.
    let scratch = if local_tip {
        let (w, h) = info
            .coded_size(seq, mfh::selected(frame))
            .ok_or(DecodeError::MissingReference)?;
        if w % 8 != 0 || h % 8 != 0 {
            // The backend does not expose padding up to 4 * MiCols/MiRows.
            return Err(DecodeError::Unsupported(
                "TIP filter requires unavailable reference padding",
            ));
        }
        reference_samples(seq, w, h)
    } else {
        0
    };
    if (other != 0 || local_tip) && other + reservation + scratch > MAX_REFERENCE_SAMPLES {
        return Err(DecodeError::Limit);
    }
    Ok(reservation)
}

#[cfg(test)]
fn assembled_units(input: &[u8]) -> Vec<Av2TemporalUnit> {
    use crate::{assembly::Av2TemporalAssembler, obu::Av2ObuStream};
    use wire_codec::WireDecode;

    let mut parser = Av2TemporalAssembler::default();
    let mut offset = 0;
    let mut units = Vec::new();
    for obu in Av2ObuStream::decode_exact(input).unwrap().obus {
        let size = obu.encoded_len();
        units.extend(parser.push(offset, obu).unwrap());
        offset += size;
    }
    units.extend(parser.finish().unwrap());
    units
}

#[test]
fn unrefreshed_tip_charges_a_temporary_copy_but_keeps_no_new_slot() {
    let units = assembled_units(include_bytes!("../tests/data/avm-tip-local-grid.obu"));
    let frame = &units[2].frames()[0];
    assert!(quantization::local_tip(frame));
    let reserved = check_frame(&units[1].frames()[0], 0).unwrap();
    let other = MAX_REFERENCE_SAMPLES - reserved - 128 * 128;
    assert_eq!(check_frame(frame, other).unwrap(), reserved);
    assert!(matches!(
        check_frame(frame, other + 1),
        Err(DecodeError::Limit)
    ));
}

#[test]
fn reservations_charge_absent_layers_but_count_shared_keys_only_once() {
    let units = assembled_units(include_bytes!("../tests/data/avm-x-restart.obu"));
    let mut history = ReconstructionHistory::advance(None, &units[0]).unwrap();
    let first = &units[0].frames()[0];
    let seq = first.config().syntax();
    let key = u64::from(seq.prefix.max_frame_width()) * u64::from(seq.prefix.max_frame_height());
    assert_eq!(first.output_transition.unwrap().retained_luma, key);
    let next = ReconstructionHistory::advance(Some(&history), &units[1]).unwrap();
    assert_eq!(next.reservations[1], history.reservations[1]);
    history.reservations[1] = MAX_REFERENCE_SAMPLES - next.reservations[0];
    ReconstructionHistory::advance(Some(&history), &units[1]).unwrap();
    history.reservations[1] += 1;
    assert!(matches!(
        ReconstructionHistory::advance(Some(&history), &units[1]),
        Err(DecodeError::Limit)
    ));
}

#[cfg(feature = "decode")]
mod bridge;
mod chroma;
#[cfg(feature = "decode")]
mod global_motion;
mod mfh;
#[cfg(feature = "decode")]
mod projection;
mod quantization;
mod switch;
mod tile_filters;
#[cfg(feature = "decode")]
mod tip;

#[cfg(feature = "decode")]
mod grain;
#[cfg(feature = "decode")]
pub mod hash;

/// Which samples to return for a producer. Both modes emit in coding order
/// and use ungrained reference pictures for subsequent predictions.
#[cfg(feature = "decode")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OutputMode {
    /// Return the reconstructed planes before film grain synthesis.
    #[default]
    Reconstruction,
    /// Apply the producer's film grain, if signalled, after visible cropping.
    /// For a separate show-existing action use [`Picture::into_display`] on
    /// the selected producer's reconstruction instead.
    Display,
}

/// A picture owns its decoded storage. A visible row never includes allocation
/// padding or samples outside the signalled sequence cropping window.
#[cfg(feature = "decode")]
pub struct Picture {
    samples: Samples,
    crop: (u32, u32, u32, u32),
    chroma: Av2ChromaFormat,
    order_hint: Option<u16>,
}

// Keep the allocation-free backend path inline. When synthesis is needed,
// replace it with tightly packed visible planes and release the backend view.
#[cfg(feature = "decode")]
#[expect(clippy::large_enum_variant, reason = "avoid boxing ungrained pictures")]
enum Samples {
    Original(Reconstruction, OutputMode),
    Display8([Vec<u8>; 3]),
    Display10([Vec<u16>; 3]),
}

#[cfg(feature = "decode")]
impl Picture {
    fn checked(
        raw: rav2d::Picture,
        frame: &Av2CodedFrame,
        hint: u8,
        output_mode: OutputMode,
        bridges: &mut bridge::References,
    ) -> Result<Self, DecodeError> {
        mfh::verify(frame, &raw)?;
        check_backend_references(&raw, frame, hint)?;
        let config = frame.config();
        let seq = &config.syntax().prefix;
        let chroma = match raw.p.layout {
            PixelLayout::I400 => Av2ChromaFormat::Monochrome,
            PixelLayout::I420 => Av2ChromaFormat::Yuv420,
            PixelLayout::I422 => Av2ChromaFormat::Yuv422,
            PixelLayout::I444 => Av2ChromaFormat::Yuv444,
        };
        if raw.p.w <= 0
            || raw.p.h <= 0
            || raw
                .frame_hdr
                .as_ref()
                .is_none_or(|h| h.xlayer_id != frame.header().xlayer_id())
            || raw.p.bpc != i32::from(seq.bit_depth())
            || chroma != seq.chroma_format_idc
        {
            return Err(DecodeError::InconsistentPicture);
        }
        let crop = config
            .visible_rect(raw.p.w as u32, raw.p.h as u32)
            .map_err(|_| DecodeError::InconsistentPicture)?;
        let order_hint = frame.info().order_hint;
        let selected = frame.info().fgm_id.zip(frame.info().grain_seed);
        let backend = raw.frame_hdr.as_ref().and_then(|hdr| {
            let grain = &hdr.film_grain;
            (grain.present != 0).then_some((grain.id, grain.seed))
        });
        if frame.display_size().is_some_and(|s| s != (crop.2, crop.3))
            || backend != selected.map(|(slot, seed)| (slot, u32::from(seed)))
            || raw.fgm.is_some() != selected.is_some()
            || order_hint.is_some_and(|_| {
                raw.frame_hdr
                    .as_ref()
                    .is_none_or(|hdr| hdr.frame_offset != hint)
            })
        {
            return Err(DecodeError::InconsistentPicture);
        }
        let expected = chroma::required(frame)?;
        let samples = if quantization::local_tip(frame) {
            tip::filter(frame, raw)?
        } else if expected.is_some() {
            Reconstruction::Backend(raw)
        } else {
            bridges.observe(frame, raw)?
        };
        let picture = Self {
            samples: Samples::Original(samples, OutputMode::Reconstruction),
            crop,
            chroma,
            order_hint,
        };
        if let Some(expected) = expected {
            let actual = picture
                .frame_hashes(&mut || false)?
                .ok_or(DecodeError::InconsistentPicture)?;
            expected.verify(&actual)?;
            bridges.observe_verified(frame, actual)?;
        }
        if output_mode == OutputMode::Reconstruction {
            return Ok(picture);
        }
        let grain = match (
            frame.film_grain_obu().and_then(Av2Obu::film_grain),
            selected,
        ) {
            (Some(obu), Some((slot, seed))) => Some((obu, slot, seed)),
            (None, None) => None,
            _ => return Err(DecodeError::InconsistentPicture),
        };
        picture.into_display(grain)
    }

    /// Prepare one display from an ungrained reconstruction (§§7.21.1–2).
    /// Supply the original FGM OBU, slot and seed selected for this output
    /// (the SEF's selection for mixed output). `None` disables grain, even
    /// when the producer selected it. An existing display cannot be reused.
    pub fn into_display(
        mut self,
        grain: Option<(&Av2FilmGrainObu, u8, u16)>,
    ) -> Result<Self, DecodeError> {
        let Samples::Original(_, mode @ OutputMode::Reconstruction) = &mut self.samples else {
            return Err(DecodeError::InconsistentPicture);
        };
        *mode = OutputMode::Display;
        let Some((obu, slot, seed)) = grain else {
            return Ok(self);
        };
        let model = obu
            .model(slot)
            .filter(|_| obu.fgm_chroma_idc == self.chroma)
            .ok_or(DecodeError::InconsistentPicture)?;
        // §7.21.7.5 still clips both chroma planes when the inferred
        // luma scaling table is identically zero.
        let clip_chroma = model.chroma_scaling_from_luma && model.clip_to_restricted_range;
        if !clip_chroma
            && model.y_curve.is_none()
            && model.cb_curve.is_none()
            && model.cr_curve.is_none()
        {
            return Ok(self);
        }
        self.samples = match self.bit_depth() {
            8 => Samples::Display8(grain::synthesize(&self, model, seed, |c| self.rows_u8(c))?),
            10 => Samples::Display10(grain::synthesize(&self, model, seed, |c| self.rows_u16(c))?),
            _ => return Err(DecodeError::InconsistentPicture),
        };
        Ok(self)
    }

    /// The requested mode, including for pictures with no selected model.
    pub fn output_mode(&self) -> OutputMode {
        match self.samples {
            Samples::Original(_, mode) => mode,
            Samples::Display8(_) | Samples::Display10(_) => OutputMode::Display,
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.crop.2, self.crop.3)
    }

    /// The producer's original coded order hint. A bridge inherits display
    /// order from its source and has no order_hint field of its own.
    pub fn order_hint(&self) -> Option<u16> {
        self.order_hint
    }

    pub fn bit_depth(&self) -> u8 {
        match &self.samples {
            Samples::Original(raw, _) => raw.bit_depth(),
            Samples::Display8(_) => 8,
            Samples::Display10(_) => 10,
        }
    }

    pub fn chroma_format(&self) -> Av2ChromaFormat {
        self.chroma
    }

    fn rows<'a, T: 'a>(
        &'a self,
        component: usize,
        display: Option<&'a [Vec<T>; 3]>,
        row: impl Fn(&'a Reconstruction, usize, usize) -> Option<&'a [T]> + 'a,
    ) -> impl Iterator<Item = &'a [T]> {
        let (left, top, width, height) = self.crop;
        let sub = Subsampling::plane(self.chroma, component);
        let x = (left >> sub.x) as usize;
        let y = (top >> sub.y) as usize;
        let (w, h) = sub.size((width, height));
        let w = w as usize;
        let h = if component == 0 || (component <= 2 && self.chroma != Av2ChromaFormat::Monochrome)
        {
            h as usize
        } else {
            0
        };
        (0..h).map_while(move |i| match &self.samples {
            Samples::Original(raw, _) => row(raw, component, y + i)?.get(x..x + w),
            _ => display?.get(component)?.get(i * w..(i + 1) * w),
        })
    }

    /// Visible Y, Cb or Cr rows. Empty for high-bit-depth or absent planes.
    pub fn rows_u8(&self, component: usize) -> impl Iterator<Item = &[u8]> {
        let display = match &self.samples {
            Samples::Display8(planes) => Some(planes),
            _ => None,
        };
        self.rows(component, display, Reconstruction::row_u8)
    }

    /// Visible Y, Cb or Cr rows. Empty for eight-bit or absent planes.
    pub fn rows_u16(&self, component: usize) -> impl Iterator<Item = &[u16]> {
        let display = match &self.samples {
            Samples::Display10(planes) => Some(planes),
            _ => None,
        };
        self.rows(component, display, Reconstruction::row_u16)
    }
}

/// One assembler branch per decoder. A gap, a failed decode or a seek must
/// never reuse decoder state from an unrelated unit with the same byte offset.
#[cfg(feature = "decode")]
#[derive(Default)]
pub struct Decoder {
    layers: std::collections::BTreeMap<u8, LayerDecoder>,
    history: Option<ReconstructionHistory>,
    next: usize,
    output_mode: OutputMode,
}

// Each extracted stream is independently decodable (§7.3.1). A local
// CLK discards only this stream's native DPB and projected history.
#[cfg(feature = "decode")]
#[derive(Default)]
struct LayerDecoder {
    active: Option<Box<rav2d::Decoder>>,
    sequence: Option<Av2FrameConfig>,
    motion: Option<Box<global_motion::History>>,
    hints: projection::OrderHints,
    bridges: bridge::References,
}

#[cfg(feature = "decode")]
impl Decoder {
    pub fn new(output_mode: OutputMode) -> Self {
        Self {
            output_mode,
            ..Self::default()
        }
    }

    pub fn output_mode(&self) -> OutputMode {
        self.output_mode
    }

    /// Discard references and the coding-order cursor, keeping the output mode.
    pub fn reset(&mut self) {
        *self = Self::new(self.output_mode);
    }

    /// Consume exactly one frame instruction in decoding order. Use the
    /// index in `unit.frames()`. A show-existing instruction reuses a prior
    /// reconstruction and returns None in both modes. Its own grain selection
    /// belongs to [`Picture::into_display`]. An error invalidates all references.
    pub fn decode_frame(
        &mut self,
        unit: &Av2TemporalUnit,
        index: usize,
    ) -> Result<Option<Picture>, DecodeError> {
        let result = catch_unwind(AssertUnwindSafe(|| self.reconstruct(unit, index)))
            .unwrap_or(Err(DecodeError::BackendFailure));
        match result {
            Ok(pic) => {
                self.next = if index + 1 == unit.frames().len() {
                    0
                } else {
                    index + 1
                };
                Ok(pic)
            }
            Err(error) => {
                self.reset();
                Err(error)
            }
        }
    }

    fn reconstruct(
        &mut self,
        unit: &Av2TemporalUnit,
        index: usize,
    ) -> Result<Option<Picture>, DecodeError> {
        let frame = unit
            .frames()
            .get(index)
            .ok_or(DecodeError::InconsistentPicture)?;
        if index == 0 {
            if unit.is_closed_random_access() {
                self.reset();
            } else if self.next != 0 {
                return Err(DecodeError::MissingReference);
            }
            self.history = Some(ReconstructionHistory::advance(self.history.as_ref(), unit)?);
            if unit.ends_previous_multistream() {
                self.layers.clear();
            } else {
                let restart = restarting_layers(unit);
                self.layers.retain(|&x, _| restart & (1 << x) == 0);
            }
        } else if self.next != index
            || self
                .history
                .as_ref()
                .is_none_or(|h| h.position != unit.position())
        {
            return Err(DecodeError::MissingReference);
        }
        let x = frame.stream_id();
        self.layers
            .entry(x)
            .or_default()
            .reconstruct(unit, index, frame, self.output_mode)
    }
}

#[cfg(feature = "decode")]
fn starts_stream(unit: &Av2TemporalUnit, index: usize) -> bool {
    index == 0
        || unit.frames()[index - 1].header().xlayer_id()
            != unit.frames()[index].header().xlayer_id()
}

#[cfg(feature = "decode")]
impl LayerDecoder {
    fn reconstruct(
        &mut self,
        unit: &Av2TemporalUnit,
        index: usize,
        frame: &Av2CodedFrame,
        output_mode: OutputMode,
    ) -> Result<Option<Picture>, DecodeError> {
        if self.active.is_none() {
            if frame.header().obu_type != Av2ObuType::ClosedLoopKey {
                return Err(DecodeError::MissingReference);
            }
            let settings = Settings {
                n_threads: 1,
                max_frame_delay: 1,
                frame_size_limit: MAX_LUMA_SAMPLES,
                strict_std_compliance: true,
                // The presentation graph, not this pixel decoder, owns
                // deferred displays. Return the actual producer immediately.
                output_invisible_frames: true,
                // §7.21.2 crops before synthesis. The backend operates on
                // the full coded frame and only supplies reference samples.
                apply_grain: false,
                ..Settings::default()
            };
            self.active = Some(Box::new(rav2d::Decoder::open(&settings)?));
            self.sequence = Some(frame.config().clone());
            let seq = frame.config().syntax();
            // Coincident display hints also occur within T0 (e.g. a
            // hidden key and its overlay). Track the producer even when
            // the reference list is already native to the backend.
            if seq.sequence_inter_config.enable_global_motion {
                self.motion = Some(Box::default());
            }
        } else if !self
            .sequence
            .as_ref()
            .is_some_and(|s| s.same_stream_sequence(frame.config()))
        {
            return Err(DecodeError::Unsupported(
                "sequence change without a closed key",
            ));
        }
        self.bridges.prepare(
            frame
                .output_transition
                .ok_or(DecodeError::MissingReference)?,
        );
        if let Some(slot) = frame.info().frame_to_show_map_idx {
            // Section 6.17 permits a new explicit presentation hint. A SEF
            // does not reconstruct or refresh reference samples.
            if let Some(expected) = chroma::required(frame)? {
                expected.verify(self.bridges.verified(slot)?)?;
            }
            return Ok(None);
        }
        if let Some(slot) = frame.info().bridge_frame_ref_idx {
            let decoder = self
                .active
                .as_deref_mut()
                .ok_or(DecodeError::MissingReference)?;
            return self
                .bridges
                .reconstruct(decoder, frame, slot, output_mode)
                .map(Some);
        }
        let motion = self
            .motion
            .as_deref_mut()
            .map(|history| history.prepare(frame))
            .transpose()?;
        let adjustments = motion.as_ref().map(|m| m.adjustments).unwrap_or_default();
        let mut hints = self.hints;
        let hint = hints.project(frame)?;
        let data = annex_b(unit, index, frame, hint, adjustments)?;
        let decoder = self.active.as_mut().ok_or(DecodeError::MissingReference)?;
        let picture = backend_picture(decoder, data)?;
        if let Some(prepared) = motion {
            prepared.verify(&picture)?;
        }
        let result = Picture::checked(picture, frame, hint, output_mode, &mut self.bridges)?;
        self.hints = hints;
        Ok(Some(result))
    }
}

#[cfg(feature = "decode")]
fn backend_picture(
    decoder: &mut rav2d::Decoder,
    data: Vec<u8>,
) -> Result<rav2d::Picture, DecodeError> {
    decoder.send_data(Some(Data::wrap(data)))?;
    let picture = decoder.get_picture()?;
    match decoder.get_picture() {
        Err(Rav2dError::Again) => Ok(picture),
        Err(error) => Err(error.into()),
        Ok(_) => Err(DecodeError::InconsistentPicture),
    }
}
