//! A length-prefixed hardware access unit needs the exact active description,
//! coded sampling and visible dimensions. Keep the codec lookups here.
use analyzer_core::{
    AnalysisSession, FrameId, FrameKind, PictureDetails, PictureReferences, SubUnitId,
};
use analyzer_inputs::{DecoderParameters, Movie, codecs};

use bytes::Bytes;
use codec_h264::{
    nalu::NalUnit,
    slice::{AvcParameterSets, SliceHeader},
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use wire_codec::WireEncode;

use crate::{Request, description::MAX_ENTRY, limits::MAX_SAMPLE, valid_size};

/// Profile syntax of the active SPS. A hardware backend can negotiate its
/// own profile names without reading bytes from the container again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H26xProfile {
    Avc {
        idc: u8,
        constraints: [bool; 6],
    },
    Hevc {
        space: u8,
        idc: u8,
        compatibility: u32,
    },
}

/// A whole frame whose 4:2:0 chroma rows follow the frame grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameScan {
    Progressive,
    /// The AVC sequence permits fields, but the selected slices code an
    /// ordinary frame without adaptive field-coded macroblock pairs.
    AvcFrameInFieldSequence,
}

/// Original avcC or hvcC record and the visible 4:2:0 sample layout.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct H26x420 {
    pub initialization: Bytes,
    pub size: [u32; 2],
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

fn avc_slice(
    session: &AnalysisSession,
    id: FrameId,
) -> Option<(SliceHeader, &Sps, &AvcParameterSets)> {
    let first = session.picture_references(id)?.slices.first()?.sub_unit_id;
    let parameters = session.avc_parameter_sets(first)?;
    let (header, sps) = avc_header(session, first, parameters)?;
    Some((header, sps, parameters))
}

fn avc_header<'a>(
    session: &AnalysisSession,
    first: SubUnitId,
    parameters: &'a AvcParameterSets,
) -> Option<(SliceHeader, &'a Sps)> {
    let range = &session.sub_unit(first)?.byte_range;
    if range.len() > MAX_SAMPLE {
        return None;
    }
    let nal = session.source.slice_bytes(range.clone()).ok()?;
    parameters.parse_slice(&nal).ok()
}

// The index already checked picture identity and SPS compatibility across
// slices. Use the SPS selected by the first slice.
fn avc_scan(header: &SliceHeader, sps: &Sps) -> Option<FrameScan> {
    match (
        sps.frame_mbs_only(),
        header.field_pic_flag,
        sps.mb_adaptive_frame_field_flag,
    ) {
        (true, None, None) => Some(FrameScan::Progressive),
        (false, Some(false), Some(false)) => Some(FrameScan::AvcFrameInFieldSequence),
        // Separate fields need weaving. MBAFF requires a per-pair chroma map.
        _ => None,
    }
}

pub(super) fn check_avc_frame(
    session: &AnalysisSession,
    picture: &PictureReferences,
) -> Option<()> {
    // Independent fields need weaving, and each independent colour plane
    // needs its own prediction state.
    if picture.field_pair() || picture.slices.iter().any(|s| s.colour_plane_id.is_some()) {
        return None;
    }
    let first = picture.slices.first()?.sub_unit_id;
    let parameters = session.avc_parameter_sets(first)?;
    if parameters.may_contain_fields() {
        let (header, sps) = avc_header(session, first, parameters)?;
        avc_scan(&header, sps)?;
    }
    Some(())
}

pub(super) fn avc_gbr8_size(session: &AnalysisSession, id: FrameId) -> Option<[u16; 2]> {
    let (_, sps, _) = avc_slice(session, id)?;
    gbr8_size(sps)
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
                let (header, _, parameters) = avc_slice(session, id)?;
                let pps_id = header.pic_parameter_set_id;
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
                let Some((header, _, parameters)) = avc_slice(session, id) else {
                    return false;
                };
                // decoder_nalus always prepends the same canonical AVC headers.
                header.pic_parameter_set_id == self.pps_id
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
    planar: Option<(u8, FrameScan)>,
    profile: H26xProfile,
}

impl Picture {
    fn at(session: &AnalysisSession, id: FrameId) -> Option<Self> {
        let frame = session.frame(id)?;
        let picture = session.picture_references(id)?;
        match frame.codec.id()? {
            codecs::AVC_ID => {
                let (header, sps, _) = avc_slice(session, id)?;
                // With no high-profile fields AVC infers 4:2:0 at eight bits.
                let luma = sps.get_bit_depth_luma_minus8().unwrap_or(0);
                let chroma = sps.get_bit_depth_chroma_minus8().unwrap_or(0);
                let depth = u8::try_from(luma.checked_add(8)?).ok()?;
                Some(Self {
                    size: [
                        sps.get_video_width().try_into().ok()?,
                        sps.get_video_height().try_into().ok()?,
                    ],
                    independent: header.idr_pic_id.is_some(),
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
                    planar: avc_scan(&header, sps)
                        .filter(|_| {
                            luma == chroma && sps.get_chroma_format_idc().map_or(1, u8::from) == 1
                        })
                        .map(|scan| (depth, scan)),
                })
            }
            codecs::HEVC_ID => {
                let PictureDetails::ReferenceSet { decode_start, .. } = picture.details else {
                    return None;
                };
                let sps = session.hevc_decoder_parameters(id)?.sequence;
                let ptl = &sps.profile_tier_level.general;
                Some(Self {
                    size: [sps.cropped_width(), sps.cropped_height()],
                    independent: decode_start == Some(id),
                    profile: H26xProfile::Hevc {
                        space: ptl.general_profile_space.as_u8(),
                        idc: ptl.general_profile_idc.as_u8(),
                        compatibility: ptl.general_profile_compatibility_flags,
                    },
                    planar: (sps.chroma_format_idc.as_u8() == 1
                        && sps.bit_depth_luma == sps.bit_depth_chroma)
                        .then_some((sps.bit_depth_luma.get(), FrameScan::Progressive)),
                })
            }
            _ => None,
        }
    }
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

impl Request<'_> {
    /// A decoder accepting a complete sample entry can use `description`
    /// directly. A decoder accepting codec data must use the bound record.
    pub fn h26x_420(&self) -> Option<H26x420> {
        // This accessor promises the original codec record. An in-band
        // request can be newer than that record even with the same binding.
        if matches!(self.description(), crate::Description::Parameters(_)) {
            return None;
        }
        let config = self.session.frame(self.key.binding.configuration?)?;
        let initialization = self.session.sample_bytes(config, MAX_ENTRY).ok()?;
        let picture = Picture::at(self.session, self.target)?;
        let [w, h] = picture.size;
        let (depth, scan) = picture.planar?;
        if initialization.is_empty() || !valid_size(w.try_into().ok()?, h.try_into().ok()?) {
            return None;
        }
        Some(H26x420 {
            initialization,
            size: picture.size,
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
        for (data, frame, depth_420) in [
            (
                include_bytes!("../../../codec/h264/tests/fixtures/paff-frame-cabac.264")
                    .as_slice(),
                true,
                Some(8),
            ),
            (
                include_bytes!("../../../codec/h264/tests/fixtures/paff-frame-cavlc.264")
                    .as_slice(),
                // This is a complete 10-bit 4:2:2 frame. Only the 4:2:0 path declines it.
                true,
                None,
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
                    shape.planar,
                    depth_420.map(|d| (d, FrameScan::AvcFrameInFieldSequence))
                );
                assert_eq!(check_avc_frame(&session, picture).is_some(), frame);
                count += 1;
            }
            assert!(count > 1);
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
        let (_, original, _) = avc_slice(&session, id).unwrap();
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
