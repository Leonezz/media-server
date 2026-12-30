//! Software reconstruction of individual producers within a complete AV2 temporal unit. Output is in *coding* order, including delayed pictures. No
//! picture receives a display event merely because a byte stream ended.

#[cfg(feature = "decode")]
use std::panic::{AssertUnwindSafe, catch_unwind};

#[cfg(feature = "decode")]
pub use rav2d::block_map;

#[cfg(feature = "decode")]
use {
    crate::{assembly::Av2FrameConfig, film_grain::Av2FilmGrainObu, obu::Av2Obu, seq::Subsampling},
    bridge::Reconstruction,
    projection::{annex_b, check_backend_references},
    rav2d::{Data, PixelLayout, Rav2dError, Settings},
};

use crate::{
    assembly::{Av2AssemblyPosition, Av2CodedFrame, Av2DecodeStep, Av2TemporalUnit},
    errors::Av2CodecError,
    obu::{Av2ObuType, GLOBAL_XLAYER_ID},
    seq::{Av2ChromaFormat, Av2Profile, Av2SequenceHeader},
};

const MAX_LUMA_SAMPLES: u32 = 35_651_584;
const MAX_SIDE: u32 = 16_888;
const MAX_REFERENCE_SAMPLES: u64 = 6 * MAX_LUMA_SAMPLES as u64;

// Keep the existing key ceiling for a single embedded layer. With
// multiple layers even closed keys can coexist. Charge distinct live
// producers at bridge admission using the assembler's reference map.
fn can_keep_key(seq: &Av2SequenceHeader, kind: Av2ObuType) -> bool {
    let slots = u64::from(seq.reference_slots());
    let copies = match kind {
        Av2ObuType::ClosedLoopKey => 1,
        Av2ObuType::OpenLoopKey => slots,
        _ => return false,
    };
    let samples =
        seq.reference_samples(seq.prefix.max_frame_width(), seq.prefix.max_frame_height());
    !seq.prefix.single_picture_header_flag
        && (seq.prefix.max_mlayer_id != 0
            || samples * (slots + 1 + copies) <= MAX_REFERENCE_SAMPLES)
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

fn restarting_layers(unit: &Av2TemporalUnit) -> u32 {
    unit.extended_layers()
        .map(|layer| &layer[0])
        .filter(|f| f.starts_reconstruction())
        .fold(0, |mask, f| mask | (1 << f.stream_id()))
}

impl ReconstructionHistory {
    // In §7.6 mode 0 a single-X CLK is a valid cold entry for that
    // stream, but it does not end an absent sibling's CVS. Retain the
    // sibling only for consecutive units on this exact assembler branch.
    fn carries_into(&self, unit: &Av2TemporalUnit) -> bool {
        unit.follows(&self.position)
            && (unit.decode_step() != Av2DecodeStep::Restart || !unit.has_multistream_declaration())
    }

    /// Plan the next complete unit. On a discontinuity or an error discard
    /// the old history and require a new assembler-proven restart.
    pub fn advance(previous: Option<&Self>, unit: &Av2TemporalUnit) -> Result<Self, DecodeError> {
        let previous = previous.filter(|h| h.carries_into(unit));
        if previous.is_none() && unit.decode_step() != Av2DecodeStep::Restart {
            return Err(DecodeError::MissingReference);
        }
        Self::check(previous, unit, true)
    }

    fn check(
        previous: Option<&Self>,
        unit: &Av2TemporalUnit,
        require_start: bool,
    ) -> Result<Self, DecodeError> {
        let mut reservations = previous.map(|h| h.reservations).unwrap_or_default();
        if unit.ends_previous_multistream() {
            reservations.fill(0);
        } else if let Some(first) = unit.initial_stream_assignment() {
            let physical = std::mem::take(&mut reservations);
            for (stream, sub) in first.sub_streams.iter().enumerate() {
                reservations[stream] = physical[usize::from(sub.sub_xlayer_id)];
            }
        }
        if unit.frames().is_empty() {
            // A waiting-only TU preserves all reservations. Its global
            // updates first affect reconstruction at the next picture.
            return Ok(Self {
                position: unit.position(),
                reservations,
            });
        }
        // The decoder releases every restarting layer before allocating
        // the first picture, even if a later layer shrinks considerably.
        let restart = restarting_layers(unit);
        for (x, reservation) in reservations.iter_mut().enumerate() {
            if restart & (1 << x) != 0 {
                *reservation = 0;
            }
        }
        for layer in unit.extended_layers() {
            let first = &layer[0];
            let x = usize::from(first.stream_id());
            if require_start && reservations[x] == 0 && !first.starts_reconstruction() {
                return Err(DecodeError::MissingReference);
            }
            if first.is_discarded() {
                continue;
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
        if unit.extended_layers().nth(1).is_some() && !unit.has_multistream_declaration() {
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
    if matches!(s.seq_profile_idc, Av2Profile::Reserved(_)) {
        return Err(DecodeError::Unsupported("reserved sequence profile"));
    }
    if frame.info().missing_reference_history() {
        return Err(DecodeError::MissingReference);
    }
    let info = frame.info();
    // Switch pictures may contain only intra blocks (§6.19.7.10–11).
    // A resolved empty list is valid until a block needs a reference.
    if info.restricted_prediction_switch.is_some()
        && (info.reference_slots().is_none() || info.refresh_mask().is_none())
    {
        return Err(DecodeError::Unsupported(
            "switch frames without resolved reference slots",
        ));
    }
    mlayer::check(frame)?;
    if info.tile_groups.len() > 1 && (!info.has_all_tiles() || info.tile_size_field_bit().is_none())
    {
        return Err(DecodeError::InconsistentPicture);
    }
    mfh::check(frame)?;
    let (width, height) = (s.max_frame_width(), s.max_frame_height());
    let samples = seq.reference_samples(width, height);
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
    chroma::raw_hashes(frame)?;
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
        let (w, h) = info
            .coded_size(seq, None)
            .ok_or(DecodeError::MissingReference)?;
        if w > source.size.0 || h > source.size.1 {
            return Err(DecodeError::InconsistentPicture);
        }
        let extra = seq.reference_samples(w.next_multiple_of(8), h.next_multiple_of(8));
        if other + samples * retained + source.retained_samples + extra > MAX_REFERENCE_SAMPLES {
            return Err(DecodeError::Limit);
        }
    } else if let Some(transition) = frame.output_transition
        && transition.bridge_slots != 0
        && !frame.header().obu_type.is_sef()
    {
        // Inter and TIP projection preserve the resolved slot order,
        // including implicit maps. TIP also checks its chosen pair.
        let mapped = info
            .parameters
            .as_ref()
            .is_some_and(|p| p.reference_map_bit.is_some());
        let supported = match frame.header().obu_type {
            // A CLK clears the map only at FirstPictureInTU. Later embedded
            // keys use their refresh mask. Switch and RAS use explicit slots (§5.18.2).
            Av2ObuType::ClosedLoopKey
            | Av2ObuType::OpenLoopKey
            | Av2ObuType::Switch
            | Av2ObuType::RasFrame => true,
            Av2ObuType::RegularTileGroup | Av2ObuType::LeadingTileGroup => {
                info.frame_is_inter != Some(true) || mapped
            }
            Av2ObuType::RegularTip | Av2ObuType::LeadingTip => {
                mapped && info.prediction.and_then(|p| p.tip_reference_pair).is_some()
            }
            _ => false,
        };
        if !supported {
            return Err(DecodeError::Unsupported(
                "special frame with live bridge references",
            ));
        }
    }
    // Embedded layers share a single native map. Preserve the ordinary
    // reservation on bridge-free paths and release the extra charge on
    // the last overwrite. A later key can increase the live cost too.
    let has_bridge = frame.output_transition.is_some_and(|t| {
        t.bridge_source.is_some() || t.bridge_slots & !info.refresh_mask().unwrap_or_default() != 0
    });
    let extra = frame
        .output_transition
        .filter(|_| s.max_mlayer_id == 0 || has_bridge)
        .map_or(0, |t| t.retained_samples);
    let reservation = samples * retained + extra;
    if (other != 0 || has_bridge) && other + reservation > MAX_REFERENCE_SAMPLES {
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
fn x_restart_keeps_sibling_slots_only_on_the_same_assembly_branch() {
    let raw = include_bytes!("../tests/data/avm-x-closed.obu");
    let stream = [11..49, 49..89, 91..101, 101..112]
        .map(|r| [&raw[..2], &raw[r]].concat())
        .concat();
    let units = assembled_units(&stream);
    let [a, b, p, q] = units.as_slice() else {
        panic!()
    };
    assert_eq!(b.decode_step(), Av2DecodeStep::Restart);
    assert!(!b.has_multistream_declaration());
    let first = ReconstructionHistory::advance(None, a).unwrap();
    let both = ReconstructionHistory::advance(Some(&first), b).unwrap();
    assert!(both.reservations[0] > 0 && both.reservations[1] > 0);
    let continued = ReconstructionHistory::advance(Some(&both), p).unwrap();
    ReconstructionHistory::advance(Some(&continued), q).unwrap();

    // A fresh K1 is a valid entry, but neither a cold start there nor
    // equal bytes from another assembler supply the missing K0 slots.
    let clone = assembled_units(&stream);
    let other = ReconstructionHistory::advance(None, &clone[0]).unwrap();
    for prior in [None, Some(&other)] {
        let cold = ReconstructionHistory::advance(prior, b).unwrap();
        assert_eq!(cold.reservations[0], 0);
        assert!(matches!(
            ReconstructionHistory::advance(Some(&cold), p),
            Err(DecodeError::MissingReference)
        ));
    }

    #[cfg(feature = "decode")]
    {
        let mut decoder = Decoder::default();
        for (tu, y) in units.iter().zip([16, 191, 16, 191]) {
            let pic = decoder.decode_frame(tu, 0).unwrap().unwrap();
            assert_eq!(pic.rows_u8(0).next().unwrap()[0], y);
            assert!(pic.rows_u8(0).flatten().all(|&v| v == y));
        }
    }
}

#[test]
fn unrefreshed_tip_filters_in_place_without_retaining_an_extra_slot() {
    let units = assembled_units(include_bytes!("../tests/data/avm-tip-local-grid.obu"));
    let frame = &units[2].frames()[0];
    assert_eq!(frame.info().refresh_mask(), Some(0));
    assert!(frame.info().tip_filter.unwrap().apply_deblocking_filter_tip);
    let reserved = check_frame(&units[1].frames()[0], 0).unwrap();
    let other = MAX_REFERENCE_SAMPLES - reserved;
    assert_eq!(check_frame(frame, other).unwrap(), reserved);
    assert!(matches!(
        check_frame(frame, other + 1),
        Err(DecodeError::Limit)
    ));
}

#[test]
fn bridge_reservations_charge_live_keys_and_padded_chroma_once() {
    for (key, [x, y], key_samples, bridge_samples) in [
        // 4:2:2, 80x48 → 45x33, padded to 48x40.
        (
            &include_bytes!("../tests/data/avm-422-cdef-edge.obu")[..590],
            [0x2c, 0x82],
            5120,
            2560,
        ),
        // 4:4:4, 48x48 → 39x31, padded to 40x32.
        (
            &include_bytes!("../tests/data/avm-444-cdef-edge.obu")[..752],
            [0x4c, 0xf4],
            4608,
            2560,
        ),
    ] {
        for target in [0, 1] {
            let bridge = [
                1,
                8,
                4,
                0x4c,
                0x8c,
                x | (target << 7),
                y,
                3,
                0x30,
                0xc0 | (target << 3),
                0x0c,
            ];
            let units = assembled_units(&[key, &bridge].concat());
            let frame = &units[1].frames()[0];
            let transition = frame.output_transition.unwrap();
            assert_eq!(
                transition.bridge_source.unwrap().retained_samples,
                key_samples
            );
            // Overwriting slot 0 releases the key after the bridge is complete.
            let live = bridge_samples + if target == 0 { 0 } else { key_samples };
            assert_eq!(transition.retained_samples, live);
            let slots = u64::from(frame.config().syntax().reference_slots());
            let base = key_samples * (slots + 1);
            let other = MAX_REFERENCE_SAMPLES - base - key_samples - bridge_samples;
            assert_eq!(check_frame(frame, other).unwrap(), base + live);
            assert!(matches!(
                check_frame(frame, other + 1),
                Err(DecodeError::Limit)
            ));
        }
    }
}

#[test]
fn reservations_charge_absent_layers_but_count_shared_keys_only_once() {
    let units = assembled_units(include_bytes!("../tests/data/avm-x-restart.obu"));
    let mut history = ReconstructionHistory::advance(None, &units[0]).unwrap();
    let first = &units[0].frames()[0];
    let seq = first.config().syntax();
    let key = u64::from(seq.prefix.max_frame_width()) * u64::from(seq.prefix.max_frame_height());
    assert_eq!(first.output_transition.unwrap().retained_samples, key);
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
mod mlayer;
#[cfg(feature = "decode")]
mod projection;
#[cfg(feature = "decode")]
mod quantization;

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
    check_redisplay_hashes: bool,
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
        output_mode: OutputMode,
        bridges: &mut bridge::References,
    ) -> Result<Self, DecodeError> {
        mfh::verify(frame, &raw)?;
        check_backend_references(&raw, frame)?;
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
            || raw.frame_hdr.as_ref().is_none_or(|hdr| {
                order_hint.is_some_and(|hint| hdr.frame_offset != hint)
                    || Some(hdr.display_order_hint) != frame.info().display_order_hint()
            })
        {
            return Err(DecodeError::InconsistentPicture);
        }
        let picture = bridges.observe(
            frame,
            Reconstruction::Backend(raw),
            crop,
            OutputMode::Reconstruction,
        )?;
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

    /// Visible luma window (left, top, width, height) in coded coordinates.
    pub fn visible_rect(&self) -> (u32, u32, u32, u32) {
        self.crop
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
    /// belongs to [`Picture::into_display`]. At open entry, consume each
    /// discarded leading instruction in order. It returns None without
    /// changing reference pixels. An error invalidates all references.
    pub fn decode_frame(
        &mut self,
        unit: &Av2TemporalUnit,
        index: usize,
    ) -> Result<Option<Picture>, DecodeError> {
        self.decode(unit, index, None)
    }

    /// Decode one instruction and observe its producer's luma leaves. A map
    /// error never discards a valid picture or changes the reference history.
    /// A show-existing instruction has no new picture and no new blocks.
    pub fn decode_frame_with_blocks(
        &mut self,
        unit: &Av2TemporalUnit,
        index: usize,
        max_bytes: usize,
    ) -> Result<Option<ObservedPicture>, DecodeError> {
        let mut capture = Capture {
            max_bytes,
            result: Err(block_map::BlockMapError::Unsupported),
        };
        let picture = self.decode(unit, index, Some(&mut capture))?;
        Ok(picture.map(|picture| ObservedPicture {
            picture,
            blocks: capture.result,
        }))
    }

    fn decode(
        &mut self,
        unit: &Av2TemporalUnit,
        index: usize,
        capture: Option<&mut Capture>,
    ) -> Result<Option<Picture>, DecodeError> {
        let result = catch_unwind(AssertUnwindSafe(|| self.reconstruct(unit, index, capture)))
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
        capture: Option<&mut Capture>,
    ) -> Result<Option<Picture>, DecodeError> {
        let frame = unit
            .frames()
            .get(index)
            .ok_or(DecodeError::InconsistentPicture)?;
        if index == 0 {
            if self.next != 0 || !self.history.as_ref().is_some_and(|h| h.carries_into(unit)) {
                self.reset();
            }
            self.history = Some(ReconstructionHistory::advance(self.history.as_ref(), unit)?);
        } else if self.next != index
            || self
                .history
                .as_ref()
                .is_none_or(|h| h.position != unit.position())
        {
            return Err(DecodeError::MissingReference);
        }
        if index == 0 {
            if unit.ends_previous_multistream() {
                self.layers.clear();
            } else {
                if let Some(first) = unit.initial_stream_assignment() {
                    let mut physical = std::mem::take(&mut self.layers);
                    for (stream, sub) in first.sub_streams.iter().enumerate() {
                        if let Some(layer) = physical.remove(&sub.sub_xlayer_id) {
                            self.layers.insert(stream as u8, layer);
                        }
                    }
                }
                let restart = restarting_layers(unit);
                self.layers.retain(|&x, _| restart & (1 << x) == 0);
            }
        }
        if frame.is_discarded() {
            return Ok(None);
        }
        let x = frame.stream_id();
        self.layers
            .entry(x)
            .or_default()
            .reconstruct(unit, index, frame, self.output_mode, capture)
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
        capture: Option<&mut Capture>,
    ) -> Result<Option<Picture>, DecodeError> {
        if self.active.is_none() {
            if !frame.starts_reconstruction() {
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
            if let Some(expected) = chroma::raw_hashes(frame)? {
                expected.verify(self.bridges.hashes(slot)?)?;
            }
            // An explicit SEF also disambiguates a hidden entry key
            // (§7.3.9.1). Let the backend finish its prefix and update
            // its layer context; the presentation order owns the display.
            let data = annex_b(unit, index, frame, Default::default())?;
            let decoder = self.active.as_mut().ok_or(DecodeError::MissingReference)?;
            backend_picture(decoder, frame, Data::wrap(data), None)?;
            return Ok(None);
        }
        let motion = self
            .motion
            .as_deref_mut()
            .map(|history| history.prepare(frame))
            .transpose()?;
        let adjustments = motion.as_ref().map(|m| m.adjustments).unwrap_or_default();
        if let Some(slot) = frame.info().bridge_frame_ref_idx {
            let decoder = self
                .active
                .as_deref_mut()
                .ok_or(DecodeError::MissingReference)?;
            return self
                .bridges
                .reconstruct(
                    decoder,
                    frame,
                    slot,
                    starts_stream(unit, index),
                    output_mode,
                    motion,
                )
                .map(Some);
        }
        let data = annex_b(unit, index, frame, adjustments)?;
        let decoder = self.active.as_mut().ok_or(DecodeError::MissingReference)?;
        let picture = backend_picture(decoder, frame, quantization::packet(frame, data)?, capture)?;
        if let Some(prepared) = motion {
            prepared.verify(&picture)?;
        }
        Picture::checked(picture, frame, output_mode, &mut self.bridges).map(Some)
    }
}

/// A reconstruction and a separately budgeted observation, never stored in
/// the reference slots.
#[cfg(feature = "decode")]
pub struct ObservedPicture {
    pub picture: Picture,
    pub blocks: Result<block_map::BlockMap, block_map::BlockMapError>,
}

#[cfg(feature = "decode")]
struct Capture {
    max_bytes: usize,
    result: Result<block_map::BlockMap, block_map::BlockMapError>,
}

#[cfg(feature = "decode")]
fn backend_picture(
    decoder: &mut rav2d::Decoder,
    frame: &Av2CodedFrame,
    data: Data,
    capture: Option<&mut Capture>,
) -> Result<rav2d::Picture, DecodeError> {
    // §5.18.2 expands the coded hint against all eligible, showable
    // sources, including those outside the current prediction list. The
    // backend recomputes it from committed pictures before reconstruction.
    let seq = frame.config().syntax();
    let m = frame.header().mlayer_id();
    let t = frame.header().tlayer_id();
    let transition = frame
        .output_transition
        .ok_or(DecodeError::MissingReference)?;
    decoder.send_projected_frame(
        data,
        rav2d::OrderHintContext {
            valid_slots: transition.occupied,
            embedded_layers: seq.embedded_dependencies(m),
            temporal_layers: seq.temporal_dependencies(m, t),
            restricted_references: frame.info().restricted_references,
        },
    )?;
    let picture = match capture {
        None => decoder.get_picture()?,
        Some(capture) => {
            let (picture, blocks) = decoder.get_picture_with_blocks(capture.max_bytes)?;
            capture.result = blocks;
            picture
        }
    };
    match decoder.get_picture() {
        Err(Rav2dError::Again) => Ok(picture),
        Err(error) => Err(error.into()),
        Ok(_) => Err(DecodeError::InconsistentPicture),
    }
}
