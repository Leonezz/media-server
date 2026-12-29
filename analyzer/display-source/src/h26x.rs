//! A length-prefixed hardware access unit needs the exact active description,
//! coded sampling and visible dimensions. Keep the codec lookups here.
use analyzer_core::{AnalysisSession, FrameId, FrameKind, PictureDetails};
use analyzer_inputs::{DecoderParameters, codecs};

use bytes::Bytes;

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

/// Original avcC or hvcC record and the visible 4:2:0 sample layout.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct H26x420 {
    pub initialization: Bytes,
    pub size: [u32; 2],
    pub depth: u8,
    pub profile: H26xProfile,
}

struct Picture {
    size: [u32; 2],
    independent: bool,
    planar_depth: Option<u8>,
    profile: H26xProfile,
}

impl Picture {
    fn at(session: &AnalysisSession, id: FrameId) -> Option<Self> {
        let frame = session.frame(id)?;
        let picture = session.picture_references(id)?;
        match frame.codec.id()? {
            codecs::AVC_ID => {
                let first = picture.slices.first()?.sub_unit_id;
                let range = &session.sub_unit(first)?.byte_range;
                if range.len() > MAX_SAMPLE {
                    return None;
                }
                let nal = session.source.slice_bytes(range.clone()).ok()?;
                let (header, sps) = session.avc_parameter_sets(first)?.parse_slice(&nal).ok()?;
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
                    planar_depth: (sps.frame_mbs_only()
                        && luma == chroma
                        && sps.effective_chroma_format().subsampling() == Some((1, 1)))
                    .then_some(depth),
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
                    planar_depth: (sps.chroma_format_idc.as_u8() == 1
                        && sps.bit_depth_luma == sps.bit_depth_chroma)
                        .then_some(sps.bit_depth_luma.get()),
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
        let config = self.session.frame(self.key.binding.configuration?)?;
        let initialization = self.session.sample_bytes(config, MAX_ENTRY).ok()?;
        let picture = Picture::at(self.session, self.target)?;
        let [w, h] = picture.size;
        let depth = picture.planar_depth?;
        if initialization.is_empty() || !valid_size(w.try_into().ok()?, h.try_into().ok()?) {
            return None;
        }
        Some(H26x420 {
            initialization,
            size: picture.size,
            depth,
            profile: picture.profile,
        })
    }
}
