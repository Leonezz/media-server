//! Negotiate access units against the hardware decoder's sink template.
//! Codec data and coded geometry come from the same indexed description.
use analyzer_display_source::H26xProfile;
use gstreamer as gst;

use crate::window::Batch;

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
        H26xProfile::Hevc {
            space: 0,
            idc,
            compatibility,
        } => {
            let index = match idc {
                1..=3 => idc,
                _ => (1..=3).find(|&i| compatibility & (1u32 << (31 - i)) != 0)?,
            };
            Some(["main", "main-10", "main-still-picture"][usize::from(index - 1)])
        }
        H26xProfile::Hevc { .. } => None,
    }
}

pub(super) fn input(batch: &Batch<'_>) -> gst::Caps {
    let [w, h] = batch.source.size;
    let (mime, format) = batch.codec.stream();
    gst::Caps::builder(mime)
        .field("alignment", "au")
        .field_if_some("profile", profile(batch.source.profile))
        .field("stream-format", format)
        .field("width", w as i32)
        .field("height", h as i32)
        .field(
            "codec_data",
            gst::Buffer::from_slice(batch.source.initialization.to_vec()),
        )
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::FrameKind;
    use analyzer_display_source::Request;
    use analyzer_inputs::Inputs;
    use std::path::PathBuf;

    #[test]
    fn negotiated_profiles_preserve_constraints_and_hevc_compatibility() {
        let avc = |idc, constraint_bits: u8| H26xProfile::Avc {
            idc,
            constraints: std::array::from_fn(|i| constraint_bits & (0x80 >> i) != 0),
        };
        let hevc = |idc, compatibility| H26xProfile::Hevc {
            space: 0,
            idc,
            compatibility,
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
        assert_eq!(
            profile(H26xProfile::Hevc {
                space: 1,
                idc: 2,
                compatibility: 0
            }),
            None
        );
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
