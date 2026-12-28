//! Negotiate access units against the hardware decoder's sink template.
//! Codec data and coded geometry come from the same indexed description.
use analyzer_display_source::{FrameProfile, H26xProfile};
use codec_hevc::ptl::{HevcProfileIdc, HevcProfileSpace, HevcProfileTierLevel, HevcRangeProfile};
use gstreamer as gst;

use crate::window::{Batch, Input};

// Resolve the declared profile before any compatible profile, and prefer
// the base profiles over range extensions when both are signalled. Keep
// sink caps and preflight on the same profile even for ambiguous PTLs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HevcProfile {
    Main,
    Main10,
    MainStillPicture,
    Main12,
}

impl HevcProfile {
    fn resolve(ptl: HevcProfileTierLevel) -> Option<Self> {
        use HevcProfileIdc::{Main, Main10, MainStillPicture};
        if ptl.general_profile_space != HevcProfileSpace::General {
            return None;
        }
        let base = [
            (Main, Self::Main),
            (Main10, Self::Main10),
            (MainStillPicture, Self::MainStillPicture),
        ];
        base.iter()
            .find(|(idc, _)| *idc == ptl.general_profile_idc)
            .or_else(|| base.iter().find(|(idc, _)| ptl.indicates(*idc)))
            .map(|&(_, profile)| profile)
            .or_else(|| match ptl.range_profile()? {
                HevcRangeProfile::Main12 => Some(Self::Main12),
                _ => None,
            })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Main10 => "main-10",
            Self::MainStillPicture => "main-still-picture",
            Self::Main12 => "main-12",
        }
    }
}

/// This NVDEC route has been verified only for true 12-bit Main 12.
/// A shallower Main 12 stream is legal, but must not reach VA or D3D11
/// as Main/Main 10. Other 8/10-bit extensions keep their existing caps probe.
pub(super) fn matches_depth(value: H26xProfile, depth: u8) -> bool {
    match value {
        H26xProfile::Avc { .. } => matches!(depth, 8 | 10),
        H26xProfile::Hevc(ptl) => match HevcProfile::resolve(ptl) {
            Some(HevcProfile::Main12) => depth == 12,
            Some(HevcProfile::Main | HevcProfile::MainStillPicture) => depth == 8,
            Some(HevcProfile::Main10) | None => matches!(depth, 8 | 10),
        },
    }
}

// GstVideoDecoder may require input caps to be a subset of the decoder's
// template. D3D11 restricts the profile even for complete codec_data. Do not
// infer a profile from the bit depth, including for HEVC range extensions.
fn profile(value: H26xProfile) -> Option<&'static str> {
    match value {
        H26xProfile::Avc {
            idc,
            constraints: [_, c1, _, c3, c4, c5],
        } => Some(match idc {
            66 if c1 => "constrained-baseline",
            66 => "baseline",
            77 => "main",
            88 => "extended",
            100 if c4 && c5 => "constrained-high",
            100 if c4 => "progressive-high",
            100 => "high",
            110 if c3 => "high-10-intra",
            110 if c4 => "progressive-high-10",
            110 => "high-10",
            _ => return None,
        }),
        H26xProfile::Hevc(ptl) => HevcProfile::resolve(ptl).map(HevcProfile::name),
    }
}

// Without colorimetry on the encoded caps, VA may label a full-range
// surface as limited. Only advertise a complete, representable signal.
// The output mapping must still independently agree with the stored range.
fn colorimetry(signal: analyzer_core::VideoColor) -> Option<String> {
    use gstreamer_video::{
        VideoColorMatrix, VideoColorPrimaries, VideoColorRange, VideoColorimetry,
        VideoTransferFunction,
    };
    let range = if signal.full_range? {
        VideoColorRange::Range0_255
    } else {
        VideoColorRange::Range16_235
    };
    let matrix = VideoColorMatrix::from_iso(signal.matrix?.into());
    let transfer = VideoTransferFunction::from_iso(signal.transfer?.into());
    let primaries = VideoColorPrimaries::from_iso(signal.primaries?.into());
    if matches!(matrix, VideoColorMatrix::Unknown | VideoColorMatrix::Rgb)
        || transfer == VideoTransferFunction::Unknown
        || primaries == VideoColorPrimaries::Unknown
    {
        return None;
    }
    Some(VideoColorimetry::new(range, matrix, transfer, primaries).to_string())
}

pub(super) fn input(batch: &Batch) -> gst::Caps {
    let [w, h] = batch.input.size();
    let builder = match &batch.input {
        Input::Nalu(kind, shape) => {
            let (mime, format) = kind.stream();
            gst::Caps::builder(mime)
                .field("alignment", "au")
                .field_if_some("profile", profile(shape.profile))
                .field("stream-format", format)
                .field(
                    "codec_data",
                    gst::Buffer::from_slice(shape.initialization.clone()),
                )
        }
        Input::Frame(shape) => frame_caps(shape.profile)
            .field_if_some("colorimetry", batch.timeline.signal().and_then(colorimetry)),
    };
    builder
        .field("width", w as i32)
        .field("height", h as i32)
        .build()
}

// VPx inputs have no codec_data. AV1 initialization, when required, is
// carried as low-overhead OBUs on the first frame. Supplying both depth
// fields matters for D3D11 VP9 Profile 2 sink templates.
fn frame_caps(profile: FrameProfile) -> gst::caps::Builder<gst::caps::NoFeature> {
    use FrameProfile::*;
    match profile {
        Vp8 => gst::Caps::builder("video/x-vp8"),
        Vp9Profile0 | Vp9Profile2Ten | Vp9Profile2Twelve => gst::Caps::builder("video/x-vp9")
            .field("profile", if profile == Vp9Profile0 { "0" } else { "2" })
            .field("bit-depth-luma", u32::from(profile.depth()))
            .field("bit-depth-chroma", u32::from(profile.depth())),
        Av1Main8 | Av1Main10 => gst::Caps::builder("video/x-av1")
            .field("stream-format", "obu-stream")
            .field("profile", "main"),
    }
    .field("alignment", "frame")
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::FrameKind;
    use analyzer_display_source::Request;
    use analyzer_inputs::Inputs;
    use std::path::PathBuf;

    #[test]
    fn only_complete_colorimetry_is_passed_to_the_decoder() {
        use analyzer_core::VideoColor;
        use gstreamer_video::{VideoColorRange, VideoColorimetry};
        gst::init().unwrap();
        assert!(colorimetry(VideoColor::default()).is_none());
        assert!(colorimetry(VideoColor::new(1, 1, 2, true)).is_none());
        for (full, expected) in [
            (false, VideoColorRange::Range16_235),
            (true, VideoColorRange::Range0_255),
        ] {
            let value = colorimetry(VideoColor::new(1, 1, 1, full)).unwrap();
            let decoded: VideoColorimetry = value.parse().unwrap();
            assert_eq!(decoded.range(), expected);
            assert_eq!(decoded.primaries().to_iso(), 1);
            assert_eq!(decoded.matrix().to_iso(), 1);
            assert_eq!(decoded.transfer().to_iso(), 1);
        }
    }

    #[test]
    fn negotiated_profiles_preserve_constraints_and_hevc_compatibility() {
        let avc = |idc, constraint_bits: u8| H26xProfile::Avc {
            idc,
            constraints: std::array::from_fn(|i| constraint_bits & (0x80 >> i) != 0),
        };
        use codec_hevc::ptl::HevcConstraintFlags;
        let hevc = |idc, compatibility| {
            H26xProfile::Hevc(HevcProfileTierLevel {
                general_profile_idc: HevcProfileIdc::from_5bits(idc),
                general_profile_compatibility_flags: compatibility,
                ..Default::default()
            })
        };
        assert_eq!(profile(avc(66, 0x40)), Some("constrained-baseline"));
        assert_eq!(profile(avc(66, 0)), Some("baseline"));
        assert_eq!(profile(avc(100, 0x08)), Some("progressive-high"));
        assert_eq!(profile(avc(100, 0x0c)), Some("constrained-high"));
        assert_eq!(profile(avc(110, 0x10)), Some("high-10-intra"));
        assert_eq!(profile(hevc(1, 0)), Some("main"));
        assert_eq!(profile(hevc(2, 0x6000_0000)), Some("main-10"));
        assert_eq!(profile(hevc(4, 0x2000_0000)), Some("main-10"));
        assert_eq!(profile(hevc(4, 0x0800_0000)), None);
        let main12 = HevcProfileTierLevel {
            general_profile_idc: HevcProfileIdc::FormatRangeExtensions,
            general_profile_compatibility_flags: 0x0800_0000,
            general_constraint_indicator_flags: HevcConstraintFlags::from_u48(0x9988_0000_0000),
            ..Default::default()
        };
        assert_eq!(profile(H26xProfile::Hevc(main12)), Some("main-12"));
        for (idc, flags, name, depth) in [
            (HevcProfileIdc::Main, 0x4800_0000, "main", 8),
            (HevcProfileIdc::Main10, 0x2800_0000, "main-10", 10),
            (
                HevcProfileIdc::MainStillPicture,
                0x1800_0000,
                "main-still-picture",
                8,
            ),
            (
                HevcProfileIdc::FormatRangeExtensions,
                0x2800_0000,
                "main-10",
                10,
            ),
        ] {
            let profile_value = H26xProfile::Hevc(HevcProfileTierLevel {
                general_profile_idc: idc,
                general_profile_compatibility_flags: flags,
                ..main12
            });
            assert_eq!(profile(profile_value), Some(name));
            assert!(matches_depth(profile_value, depth));
            assert!(!matches_depth(profile_value, 12));
        }
        for depth in [8, 10] {
            assert!(!matches_depth(H26xProfile::Hevc(main12), depth));
        }
        assert_eq!(
            profile(H26xProfile::Hevc(HevcProfileTierLevel {
                general_profile_space: HevcProfileSpace::A,
                ..main12
            })),
            None
        );
    }

    #[test]
    fn frame_caps_match_the_platform_types_and_never_use_container_headers() {
        use FrameProfile::*;
        gst::init().unwrap();
        // D3D11 rejects signed integers here, even for the same bit depth.
        let sink: gst::Caps = "video/x-vp9,alignment=(string)frame,profile=(string)2,bit-depth-luma=(uint)10,bit-depth-chroma=(uint)10".parse().unwrap();
        assert!(frame_caps(Vp9Profile2Ten).build().is_subset(&sink));
        assert!(!frame_caps(Vp9Profile0).build().can_intersect(&sink));
        let twelve = frame_caps(Vp9Profile2Twelve).build();
        assert!(!twelve.can_intersect(&sink));
        let fields = twelve.structure(0).unwrap();
        assert_eq!(fields.get::<&str>("profile").unwrap(), "2");
        for key in ["bit-depth-luma", "bit-depth-chroma"] {
            assert_eq!(fields.get::<u32>(key).unwrap(), 12);
        }
        for profile in [
            Vp8,
            Vp9Profile0,
            Vp9Profile2Ten,
            Vp9Profile2Twelve,
            Av1Main8,
            Av1Main10,
        ] {
            let caps = frame_caps(profile).build();
            let fields = caps.structure(0).unwrap();
            assert_eq!(fields.get::<&str>("alignment").unwrap(), "frame");
            assert!(!fields.has_field("codec_data"));
            if matches!(profile, Av1Main8 | Av1Main10) {
                assert_eq!(fields.get::<&str>("stream-format").unwrap(), "obu-stream");
                assert_eq!(fields.get::<&str>("profile").unwrap(), "main");
            }
        }
    }

    #[test]
    fn avc_caps_are_a_subset_of_the_profile_restricted_d3d11_sink() {
        gst::init().unwrap();
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../landing/media/analyzer/gallery.mp4");
        let s = Inputs::open_file(&path).unwrap();
        let id = s
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .id;
        let request = Request::new(&s, id).unwrap();
        let batch = Batch::prepare(&s, &request, id, &mut || false).unwrap();
        let sink: gst::Caps = "video/x-h264,stream-format=(string){avc,avc3,byte-stream},alignment=(string)au,profile=(string){high,progressive-high,constrained-high,main,constrained-baseline,baseline}".parse().unwrap();
        let caps = input(&batch);
        assert!(caps.is_subset(&sink));
        assert_eq!(
            caps.structure(0).unwrap().get::<&str>("profile").unwrap(),
            "high"
        );
    }
}
