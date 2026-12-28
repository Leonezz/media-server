//! Negotiate access units against the hardware decoder's sink template.
//! Codec data and coded geometry come from the same indexed description.
use analyzer_display_source::{FrameProfile, H26xProfile};
use analyzer_playback::display::PlaneFormat;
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
    Main444,
    Main444Ten,
    Main444Twelve,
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
                HevcRangeProfile::Main444 => Some(Self::Main444),
                HevcRangeProfile::Main444Ten => Some(Self::Main444Ten),
                HevcRangeProfile::Main444Twelve => Some(Self::Main444Twelve),
                _ => None,
            })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Main10 => "main-10",
            Self::MainStillPicture => "main-still-picture",
            Self::Main12 => "main-12",
            Self::Main444 => "main-444",
            Self::Main444Ten => "main-444-10",
            Self::Main444Twelve => "main-444-12",
        }
    }
}

/// Only advertise a range-extension profile with its verified surface.
/// Shallower samples are legal, but must not reach VA or D3D11 under a
/// different profile. Other 4:2:0 extensions retain their existing caps probe.
pub(super) fn matches_output(value: H26xProfile, output: PlaneFormat) -> bool {
    use PlaneFormat::*;
    match value {
        H26xProfile::Avc { .. } => matches!(output, Nv12 | P010Le),
        H26xProfile::Hevc(ptl) => match HevcProfile::resolve(ptl) {
            Some(HevcProfile::Main12) => output == P012Le,
            Some(HevcProfile::Main444) => output == Y444,
            Some(HevcProfile::Main444Ten) => output == Y444TenLe,
            Some(HevcProfile::Main444Twelve) => output == Y444TwelveLe,
            Some(HevcProfile::Main | HevcProfile::MainStillPicture) => output == Nv12,
            Some(HevcProfile::Main10) | None => matches!(output, Nv12 | P010Le),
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
        use PlaneFormat::*;
        assert!(!matches_output(avc(110, 0), P012Le));
        assert!(!matches_output(avc(100, 0), Y444));
        assert!(!matches_output(hevc(1, 0), P010Le));
        for (idc, flags, name, output) in [
            (HevcProfileIdc::Main, 0x4800_0000, "main", Nv12),
            (HevcProfileIdc::Main10, 0x2800_0000, "main-10", P010Le),
            (
                HevcProfileIdc::MainStillPicture,
                0x1800_0000,
                "main-still-picture",
                Nv12,
            ),
            (
                HevcProfileIdc::FormatRangeExtensions,
                0x2800_0000,
                "main-10",
                P010Le,
            ),
        ] {
            let profile_value = H26xProfile::Hevc(HevcProfileTierLevel {
                general_profile_idc: idc,
                general_profile_compatibility_flags: flags,
                ..main12
            });
            assert_eq!(profile(profile_value), Some(name));
            assert!(matches_output(profile_value, output));
            assert!(!matches_output(profile_value, P012Le));
        }
        for output in [Nv12, P010Le] {
            assert!(!matches_output(H26xProfile::Hevc(main12), output));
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
    fn each_hevc_444_profile_only_negotiates_its_matching_three_plane_surface() {
        use PlaneFormat::*;
        use codec_hevc::ptl::HevcConstraintFlags;
        for (flags, name, expected) in [
            (0x9e08_0000_0000, "main-444", Y444),
            (0x9c08_0000_0000, "main-444-10", Y444TenLe),
            (0x9808_0000_0000, "main-444-12", Y444TwelveLe),
        ] {
            let value = H26xProfile::Hevc(HevcProfileTierLevel {
                general_profile_idc: HevcProfileIdc::FormatRangeExtensions,
                general_profile_compatibility_flags: 0x0800_0000,
                general_constraint_indicator_flags: HevcConstraintFlags::from_u48(flags),
                ..Default::default()
            });
            assert_eq!(profile(value), Some(name));
            for output in [Nv12, P010Le, P012Le, Y444, Y444TenLe, Y444TwelveLe] {
                assert_eq!(matches_output(value, output), expected == output);
            }
        }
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
