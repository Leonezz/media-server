//! A length-prefixed hardware access unit needs the exact active description,
//! coded sampling and visible dimensions. Keep the codec lookups here.
use analyzer_core::{
    AnalysisSession, FieldParity, FrameId, FrameKind, PictureDetails, PictureReferences,
};
use analyzer_inputs::{DecoderParameters, Movie, codecs};
use analyzer_playback::PlaneLayout;
use bytes::Bytes;
use codec_h264::{
    nalu::NalUnit,
    slice::AvcParameterSets,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use codec_hevc::params::HevcChromaFormatIdc;
use wire_codec::WireEncode;

use crate::{Request, RequiredOutput, description::MAX_ENTRY, valid_size};

mod fields;

/// Profile syntax of the active SPS. A hardware backend can negotiate its
/// own profile names without reading bytes from the container again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H26xProfile {
    Avc { idc: u8, constraints: [bool; 6] },
    Hevc(codec_hevc::ptl::HevcProfileTierLevel),
}

/// How the coded picture maps to the rows of a full-size surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameScan {
    Progressive,
    /// The AVC sequence permits fields, but the selected slices code an
    /// ordinary frame without adaptive field-coded macroblock pairs.
    AvcFrameInFieldSequence,
    /// Each field has its own chroma grid. Only paired submission can
    /// produce this surface, never a single-sample plan.
    AvcFieldPair(FieldParity),
}

/// Original avcC or hvcC record and the visible sample layout.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct H26xLayout {
    pub initialization: Bytes,
    pub size: [u32; 2],
    pub sampling: PlaneLayout,
    pub depth: u8,
    pub profile: H26xProfile,
    pub scan: FrameScan,
}

/// Original EBSPs in decoder order, with NAL headers but no length prefixes.
/// A missing VPS cannot be substituted with another layer's VPS.
#[derive(PartialEq, Eq)]
pub enum ParameterSets {
    Avc([Bytes; 2]),
    Hevc([Bytes; 3]),
}

/// One slice-selected chain from the bound configuration. The length width
/// continues to describe the original samples, including in-band updates.
pub struct ActiveParameters {
    pub(super) revision: analyzer_inputs::ParameterRevision,
    pub(super) pps_id: u8,
    length_size: u8,
    sets: ParameterSets,
}

// The tracker validated the first primary slice and its picture boundaries.
// Resolve that exact PPS at the slice's offset, even if the same ID was
// replaced later. Never fetch or concatenate VCL bytes to plan a replay.
fn avc_parameters<'a>(
    session: &'a AnalysisSession,
    picture: &PictureReferences,
) -> Option<(u8, &'a AvcParameterSets)> {
    let PictureDetails::FrameNumber { pps_id, .. } = picture.details else {
        return None;
    };
    let first = picture.slices.first()?.sub_unit_id;
    Some((pps_id, session.avc_parameter_sets(first)?))
}

fn avc_sps<'a>(session: &'a AnalysisSession, picture: &PictureReferences) -> Option<&'a Sps> {
    let (pps_id, sets) = avc_parameters(session, picture)?;
    sets.decoder_sps(pps_id)
}

fn avc_scan(picture: &PictureReferences, sps: &Sps) -> Option<FrameScan> {
    use analyzer_core::model::SampleRows;
    if picture.slices.iter().any(|s| s.colour_plane_id.is_some()) {
        return None;
    }
    if let Some(field) = &picture.slices.first()?.field {
        return Some(FrameScan::AvcFieldPair(match field.rows {
            SampleRows::TopField => FieldParity::Top,
            SampleRows::BottomField => FieldParity::Bottom,
            SampleRows::Frame => return None,
        }));
    }
    // MBAFF frames need a per-macroblock-pair chroma map.
    match (sps.frame_mbs_only(), sps.mb_adaptive_frame_field_flag) {
        (true, None) => Some(FrameScan::Progressive),
        (false, Some(false)) => Some(FrameScan::AvcFrameInFieldSequence),
        _ => None,
    }
}

pub(super) fn check_avc_frame(
    session: &AnalysisSession,
    picture: &PictureReferences,
) -> Option<FrameScan> {
    avc_scan(picture, avc_sps(session, picture)?)
        .filter(|scan| !matches!(scan, FrameScan::AvcFieldPair(_)))
}

pub(super) fn avc_gbr8_size(session: &AnalysisSession, id: FrameId) -> Option<[u16; 2]> {
    gbr8_size(avc_sps(session, session.picture_references(id)?)?)
}

fn gbr8_size(sps: &Sps) -> Option<[u16; 2]> {
    if !sps.frame_mbs_only()
        || sps.get_chroma_format_idc()? != ChromaFormatIdc::Chroma444
        || sps.separate_colour_planes()
        || sps.get_bit_depth_luma_minus8()? != 0
        || sps.get_bit_depth_chroma_minus8()? != 0
    {
        return None;
    }
    let width: u16 = sps.get_video_width().try_into().ok()?;
    let height: u16 = sps.get_video_height().try_into().ok()?;
    valid_size(width.into(), height.into()).then_some([width, height])
}

fn hevc_pps_id(session: &AnalysisSession, id: FrameId) -> Option<u8> {
    match session.picture_references(id)?.details {
        PictureDetails::ReferenceSet { pps_id, .. } => Some(pps_id),
        _ => None,
    }
}

impl ActiveParameters {
    pub fn length_size(&self) -> u8 {
        self.length_size
    }

    pub fn sets(&self) -> &ParameterSets {
        &self.sets
    }

    pub(super) fn resolve(session: &AnalysisSession, id: FrameId) -> Option<Self> {
        let length_size = session.mp4_nalu_length_size(id)?;
        if !matches!(length_size, 1 | 2 | 4) {
            return None;
        }
        let (pps_id, sets) = match session.frame(id)?.codec.id()? {
            codecs::AVC_ID => {
                let (pps_id, parameters) =
                    avc_parameters(session, session.picture_references(id)?)?;
                let [sps, pps] = parameters.decoder_nalus(pps_id)?;
                if sps.encoded_len().checked_add(pps.encoded_len())? > MAX_ENTRY {
                    return None;
                }
                (
                    pps_id,
                    ParameterSets::Avc([sps.encode_to_bytes().ok()?, pps.encode_to_bytes().ok()?]),
                )
            }
            codecs::HEVC_ID => {
                let pps_id = hevc_pps_id(session, id)?;
                let selected = session.hevc_decoder_parameters(id)?;
                if !selected.single_layer_configuration {
                    return None;
                }
                let vps = selected.vps?;
                if vps
                    .encoded_len()
                    .checked_add(selected.sps.encoded_len())?
                    .checked_add(selected.pps.encoded_len())?
                    > MAX_ENTRY
                {
                    return None;
                }
                (
                    pps_id,
                    ParameterSets::Hevc([
                        vps.encode_to_bytes().ok()?,
                        selected.sps.encode_to_bytes().ok()?,
                        selected.pps.encode_to_bytes().ok()?,
                    ]),
                )
            }
            _ => return None,
        };
        Some(Self {
            revision: session.parameter_revision(id)?,
            pps_id,
            length_size,
            sets,
        })
    }

    // A pending, unrelated parameter can delay publication of a new
    // configuration. Across snapshots compare the borrowed, selected EBSPs.
    // Re-encoding the full set for every pre-roll sample would repeatedly
    // allocate up to MAX_ENTRY bytes outside the sample budget.
    pub(super) fn covers(&self, session: &AnalysisSession, id: FrameId) -> bool {
        if session.mp4_nalu_length_size(id) != Some(self.length_size) {
            return false;
        }
        let unchanged = session.parameter_revision(id) == Some(self.revision);
        match &self.sets {
            ParameterSets::Avc([sps, pps]) => {
                let Some((pps_id, parameters)) = session
                    .picture_references(id)
                    .and_then(|picture| avc_parameters(session, picture))
                else {
                    return false;
                };
                // decoder_nalus always prepends the same canonical AVC headers.
                pps_id == self.pps_id
                    && (unchanged
                        || parameters.decoder_ebsp(self.pps_id).is_some_and(|(s, p)| {
                            sps.get(NalUnit::HEADER_LEN..) == Some(s)
                                && pps.get(NalUnit::HEADER_LEN..) == Some(p)
                        }))
            }
            ParameterSets::Hevc(expected) => {
                if hevc_pps_id(session, id) != Some(self.pps_id) {
                    return false;
                }
                if unchanged {
                    return true;
                }
                let Some(active) = session.hevc_decoder_parameters(id) else {
                    return false;
                };
                let Some(vps) = active.vps else {
                    return false;
                };
                active.single_layer_configuration
                    && [vps, active.sps, active.pps].into_iter().zip(expected).all(
                        |(nal, bytes)| {
                            bytes.strip_prefix(&nal.header.to_bytes()) == Some(nal.payload.as_ref())
                        },
                    )
            }
        }
    }
}

struct Picture {
    size: [u32; 2],
    independent: bool,
    // Sampling is still known when the scan cannot be replayed (e.g. MBAFF).
    components: Option<(PlaneLayout, u8)>,
    scan: Option<FrameScan>,
    profile: H26xProfile,
}

impl Picture {
    fn at(session: &AnalysisSession, id: FrameId) -> Option<Self> {
        let frame = session.frame(id)?;
        let picture = session.picture_references(id)?;
        match frame.codec.id()? {
            codecs::AVC_ID => {
                let sps = avc_sps(session, picture)?;
                // With no high-profile fields AVC infers 4:2:0 at eight bits.
                let luma = sps.get_bit_depth_luma_minus8().unwrap_or(0);
                let chroma = sps.get_bit_depth_chroma_minus8().unwrap_or(0);
                let depth = u8::try_from(luma.checked_add(8)?).ok()?;
                Some(Self {
                    size: [
                        sps.get_video_width().try_into().ok()?,
                        sps.get_video_height().try_into().ok()?,
                    ],
                    independent: picture.dpb.marking.is_random_access_reset(),
                    profile: H26xProfile::Avc {
                        idc: sps.profile_idc,
                        constraints: [
                            sps.constraint_set0_flag,
                            sps.constraint_set1_flag,
                            sps.constraint_set2_flag,
                            sps.constraint_set3_flag,
                            sps.constraint_set4_flag,
                            sps.constraint_set5_flag,
                        ],
                    },
                    components: match sps
                        .get_chroma_format_idc()
                        .unwrap_or(ChromaFormatIdc::Chroma420)
                    {
                        _ if luma != chroma || sps.separate_colour_planes() => None,
                        ChromaFormatIdc::Chroma420 => Some((PlaneLayout::Yuv420, depth)),
                        ChromaFormatIdc::Chroma422 => Some((PlaneLayout::Yuv422, depth)),
                        ChromaFormatIdc::Chroma444 => Some((PlaneLayout::Yuv444, depth)),
                        ChromaFormatIdc::Monochrome => None,
                    },
                    scan: avc_scan(picture, sps),
                })
            }
            codecs::HEVC_ID => {
                let PictureDetails::ReferenceSet { decode_start, .. } = picture.details else {
                    return None;
                };
                let sps = session.hevc_decoder_parameters(id)?.sequence;
                Some(Self {
                    size: [sps.cropped_width(), sps.cropped_height()],
                    independent: decode_start == Some(id),
                    profile: H26xProfile::Hevc(sps.profile_tier_level.general),
                    components: match sps.chroma_format_idc {
                        HevcChromaFormatIdc::Chroma420 => Some(PlaneLayout::Yuv420),
                        HevcChromaFormatIdc::Chroma422 => Some(PlaneLayout::Yuv422),
                        HevcChromaFormatIdc::Chroma444 if !sps.separate_colour_plane_flag => {
                            Some(PlaneLayout::Yuv444)
                        }
                        _ => None,
                    }
                    .filter(|_| sps.bit_depth_luma == sps.bit_depth_chroma)
                    .map(|sampling| (sampling, sps.bit_depth_luma.get())),
                    scan: Some(FrameScan::Progressive),
                })
            }
            _ => None,
        }
    }
}

/// A sample entry may be stale for avc3/hev1. Bind the output to the
/// actual slice even when the original codec record cannot initialize it.
pub(super) fn yuv_output(session: &AnalysisSession, id: FrameId) -> Option<RequiredOutput> {
    let picture = Picture::at(session, id)?;
    let (sampling, depth) = picture.components?;
    let [w, h] = picture.size;
    let size = [u16::try_from(w).ok()?, u16::try_from(h).ok()?];
    valid_size(size[0].into(), size[1].into()).then_some(RequiredOutput::CodedYuv {
        size,
        sampling,
        depth,
    })
}

/// For a single small independent picture, opening a new hardware session
/// can cost more than native decoding. The caller knows whether it is cold.
pub fn prefer_native_cold_still(session: &AnalysisSession, id: FrameId) -> bool {
    const MAX_STILL_PIXELS: u64 = 640 * 360;
    if !session
        .frame(id)
        .is_some_and(|f| f.kind == FrameKind::VideoKey)
    {
        return false;
    }
    Picture::at(session, id).is_some_and(|picture| {
        let [w, h] = picture.size.map(u64::from);
        picture.independent && (1..=MAX_STILL_PIXELS).contains(&(w * h))
    })
}

impl H26xLayout {
    /// Check the active slice parameters of a replayed record without
    /// reading its payload or materializing another codec record.
    pub fn matches_picture(&self, session: &AnalysisSession, id: FrameId) -> bool {
        Picture::at(session, id).is_some_and(|p| {
            p.size == self.size
                && p.profile == self.profile
                && p.components == Some((self.sampling, self.depth))
                && p.scan == Some(self.scan)
        })
    }
}

impl Request<'_> {
    /// A decoder accepting a complete sample entry can use `description`
    /// directly. A decoder accepting codec data must use the bound record.
    pub fn h26x_layout(&self) -> Option<H26xLayout> {
        // This accessor promises the original codec record. An in-band
        // request can be newer than that record even with the same binding.
        if !matches!(self.required_output(), RequiredOutput::CodedYuv { .. })
            || matches!(self.description(), crate::Description::Parameters(_))
        {
            return None;
        }
        let config = self.session.frame(self.key.binding.configuration?)?;
        let initialization = self.session.sample_bytes(config, MAX_ENTRY).ok()?;
        let picture = Picture::at(self.session, self.target)?;
        let (sampling, depth) = picture.components?;
        let scan = picture.scan?;
        if initialization.is_empty() {
            return None;
        }
        Some(H26xLayout {
            initialization,
            size: picture.size,
            sampling,
            depth,
            profile: picture.profile,
            scan,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_inputs::Inputs;
    use codec_h264::sps::FrameCropping;

    #[test]
    fn replay_checks_each_active_sequence_before_submitting_the_preroll() {
        for (data, frame, sampling) in [
            (
                include_bytes!("../../../codec/h264/tests/fixtures/paff-frame-cabac.264")
                    .as_slice(),
                true,
                Some((PlaneLayout::Yuv420, 8)),
            ),
            (
                include_bytes!("../../../codec/h264/tests/fixtures/paff-frame-cavlc.264")
                    .as_slice(),
                true,
                Some((PlaneLayout::Yuv422, 10)),
            ),
            (
                include_bytes!("../../../codec/h264/tests/fixtures/mbaff-skip-cabac.264")
                    .as_slice(),
                false,
                None,
            ),
            (
                include_bytes!("../../../codec/h264/tests/fixtures/mbaff-skip-cavlc.264")
                    .as_slice(),
                false,
                None,
            ),
        ] {
            let session = Inputs::from_bytes("frames.h264", data.into(), None).unwrap();
            let mut count = 0;
            for f in session
                .frames
                .iter()
                .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            {
                let picture = session.picture_references(f.id).unwrap();
                assert!(!picture.field_pair());
                let shape = Picture::at(&session, f.id).unwrap();
                assert_eq!(
                    shape.scan,
                    frame.then_some(FrameScan::AvcFrameInFieldSequence)
                );
                if let Some(sampling) = sampling {
                    assert_eq!(shape.components, Some(sampling));
                }
                assert_eq!(check_avc_frame(&session, picture).is_some(), frame);
                count += 1;
            }
            assert!(count > 1);
        }
    }

    #[test]
    fn hevc_replay_checks_the_active_chroma_grid_and_depth_on_every_picture() {
        use analyzer_core::ByteSource;
        for (input, components) in [
            (
                include_bytes!("../../../codec/hevc/tests/fixtures/444-8.h265").as_slice(),
                Some((PlaneLayout::Yuv444, 8)),
            ),
            (
                include_bytes!("../../../codec/hevc/tests/fixtures/444-10.h265").as_slice(),
                Some((PlaneLayout::Yuv444, 10)),
            ),
            (
                include_bytes!("../../../codec/hevc/tests/fixtures/444-12.h265").as_slice(),
                Some((PlaneLayout::Yuv444, 12)),
            ),
            (
                include_bytes!("../../../codec/hevc/tests/fixtures/422-12.h265").as_slice(),
                Some((PlaneLayout::Yuv422, 12)),
            ),
            (
                include_bytes!("../../../codec/hevc/tests/fixtures/mono10.h265").as_slice(),
                None,
            ),
        ] {
            let source = ByteSource::from_bytes("sample.h265", input.into());
            let mut session =
                Inputs::from_source(source, analyzer_inputs::formats::HEVC_ANNEX_B).unwrap();
            session.source = ByteSource::from_bytes("absent", Bytes::new());
            let mut count = 0;
            for f in session
                .frames
                .iter()
                .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            {
                let picture = Picture::at(&session, f.id).unwrap();
                assert_eq!(picture.components, components);
                assert_eq!(picture.scan, Some(FrameScan::Progressive));
                count += 1;
                if let Some((sampling, depth)) = components {
                    let mut layout = H26xLayout {
                        initialization: Bytes::new(),
                        size: picture.size,
                        sampling,
                        depth,
                        profile: picture.profile,
                        scan: FrameScan::Progressive,
                    };
                    assert!(layout.matches_picture(&session, f.id));
                    layout.sampling = PlaneLayout::Yuv420;
                    assert!(!layout.matches_picture(&session, f.id));
                    layout.sampling = sampling;
                    layout.depth = if depth == 8 { 10 } else { 8 };
                    assert!(!layout.matches_picture(&session, f.id));
                }
            }
            assert!(count > 1);
        }
    }

    #[test]
    fn avc_layout_and_parameter_lookup_never_require_coded_payload_bytes() {
        use analyzer_core::ByteSource;
        for bytes in [
            include_bytes!("../tests/support/avc-frame.mp4").as_slice(),
            include_bytes!("../tests/support/avc3-changes.mp4").as_slice(),
        ] {
            let mut session = Inputs::from_bytes("frame.mp4", bytes.into(), None).unwrap();
            let id = session
                .frames
                .iter()
                .find(|f| f.kind == FrameKind::VideoKey)
                .unwrap()
                .id;
            let parameters = ActiveParameters::resolve(&session, id).unwrap();
            let layout = Picture::at(&session, id).unwrap().components;
            assert!(layout.is_some());

            // Only indexed metadata is available. In particular, a prefetch
            // must not join a split NAL before charging its sample.
            session.source = ByteSource::from_bytes("absent", Bytes::new());
            let picture = session.picture_references(id).unwrap();
            assert!(check_avc_frame(&session, picture).is_some());
            assert_eq!(Picture::at(&session, id).unwrap().components, layout);
            assert!(parameters.covers(&session, id));
            assert!(ActiveParameters::resolve(&session, id).is_some());
        }
    }

    #[test]
    fn gbr_rejects_unrenderable_coded_sizes_before_replay() {
        let bytes = include_bytes!("../tests/support/avc-gbr.mp4").as_slice();
        let session = Inputs::from_bytes("gbr.mp4", bytes.into(), None).unwrap();
        let id = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .id;
        let original = avc_sps(&session, session.picture_references(id).unwrap()).unwrap();
        assert_eq!(gbr8_size(original), Some([256, 128]));
        let mut sps = original.clone();
        sps.frame_cropping = Some(FrameCropping {
            frame_crop_left_offset: 0,
            frame_crop_right_offset: 256,
            frame_crop_top_offset: 0,
            frame_crop_bottom_offset: 0,
        });
        assert_eq!(gbr8_size(&sps), None);
        sps.frame_cropping = None;
        for (width, height) in [(8208, 128), (8192, 8192)] {
            sps.pic_width_in_mbs_minus1 = width / 16 - 1;
            sps.pic_height_in_map_units_minus1 = height / 16 - 1;
            assert_eq!(gbr8_size(&sps), None);
        }
    }
}
