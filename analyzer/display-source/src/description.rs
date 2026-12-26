//! Prepare a platform description from indexed input. Preserve original
//! sample entries and codec records, including configuration changes.
use analyzer_core::{AnalysisSession, FrameId, FrameKind, MediaFrame, SampleBinding, VideoColor};
use analyzer_inputs::{
    MatroskaSession, Movie, MovieInventory, codecs, ingest::mp4::Mp4DescriptionStatus,
};

use bytes::Bytes;
use codec_prores::{Alpha, Chroma, Framing, ProResFrame};

/// A fixed plane layout also fixes the visible extent. Reject a backend
/// that drops alpha or silently changes the expected chroma sampling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequiredOutput {
    Native,
    Yuv422([u16; 2]),
    Yuv444([u16; 2]),
    Yuva444([u16; 2]),
}

pub(super) const MAX_ENTRY: usize = 1 << 20;

fn configuration<'a>(
    session: &'a AnalysisSession,
    frame: &MediaFrame,
    binding: SampleBinding,
) -> Option<&'a MediaFrame> {
    let config = session.frame(binding.configuration?)?;
    (config.track_id == frame.track_id
        && config.kind == FrameKind::Config
        && config.codec == frame.codec
        && !config.is_corrupted
        && !config.is_error_propagated)
        .then_some(config)
}

/// A display backend receives an ISO sample entry or a codec-specific
/// initialization record and dimensions. Keep the original declaration
/// intact in each case. Matroska has no ISO sample-entry header.
pub enum Description {
    Iso(Bytes),
    /// Matroska VP8 and ProRes have no initialization atom.
    Bare {
        width: i32,
        height: i32,
    },
    Private {
        atom: &'static str,
        data: Bytes,
        derived: Option<FrameId>,
        width: i32,
        height: i32,
    },
}

/// The coded picture can change opacity without changing its FourCC.
/// Keep its colour and input envelope local to this record. Only the
/// output contract affects reuse of the hardware session.
#[derive(Clone, Copy)]
pub(super) struct ProRes {
    pub output: RequiredOutput,
    pub prefix: Option<[u8; 8]>,
    pub color: VideoColor,
}

impl Description {
    pub(super) fn resolve(
        session: &AnalysisSession,
        frame: &MediaFrame,
        binding: SampleBinding,
        anchor: FrameId,
    ) -> Option<([u8; 4], Self)> {
        if let Some(description) = session.mp4_description(frame.id) {
            if description.status != Mp4DescriptionStatus::Supported
                || description.codec != frame.codec
                || !(1..=MAX_ENTRY).contains(&description.range.len())
                || (frame.codec != codecs::PRORES
                    && description.record.as_ref()?
                        != &configuration(session, frame, binding)?.payload_range)
            {
                return None;
            }
            let entry = session.source.slice_bytes(description.range.clone()).ok()?;
            return Some((description.format, Self::Iso(entry)));
        }
        let sample = session.matroska_sample(frame.id)?;
        let video = session.matroska_track(frame.track_id)?.video?;
        let width = i32::try_from(video.width).ok()?;
        let height = i32::try_from(video.height).ok()?;
        if video.alpha_mode != 0 || !super::valid_size(width, height) {
            return None;
        }
        if frame.codec == codecs::PRORES {
            return Some((sample.prores_format()?, Self::Bare { width, height }));
        }
        // WebM VP8 has no private initialization. Its VP9 feature
        // list is not a vpcC box. Validate both against the indexed restart.
        if matches!(frame.codec.id()?, codecs::VP8_ID | codecs::VP9_ID)
            && binding.configuration.is_none()
        {
            let key = session.frame(anchor)?;
            if key.track_id != frame.track_id
                || key.kind != FrameKind::VideoKey
                || session.sample_binding(key) != binding
                || !super::intact(key)
            {
                return None;
            }
            let bytes = session.sample_bytes(key, super::MAX_SAMPLE).ok()?;
            if frame.codec == codecs::VP8 {
                use codec_vp8::frame::{Vp8FrameHeader, Vp8UpscaleFactor};
                let header = Vp8FrameHeader::inspect(&bytes).ok()?;
                let key = header.keyframe()?;
                return (key.horizontal_scale == Vp8UpscaleFactor::None
                    && key.vertical_scale == Vp8UpscaleFactor::None
                    && i32::from(key.width.get()) == width
                    && i32::from(key.height.get()) == height)
                    .then_some((*b"vp08", Self::Bare { width, height }));
            }
            let init = analyzer_inputs::Vp9Restart::from_keyframe(&bytes)?;
            if init.width != width as u32 || init.height != height as u32 {
                return None;
            }
            return Some((
                *b"vp09",
                Self::Private {
                    atom: "vpcC",
                    data: init.vpcc.into(),
                    width,
                    height,
                    derived: Some(anchor),
                },
            ));
        }
        let config = configuration(session, frame, binding)?;
        if !(1..=MAX_ENTRY).contains(&config.payload_range.len()) {
            return None;
        }
        let (format, atom) = match frame.codec.id()? {
            codecs::AVC_ID if sample.length_size.is_some() => (*b"avc1", "avcC"),
            codecs::HEVC_ID if sample.length_size.is_some() => (*b"hvc1", "hvcC"),
            codecs::AV1_ID => (*b"av01", "av1C"),
            _ => return None,
        };
        let data = session
            .source
            .slice_bytes(config.payload_range.clone())
            .ok()?;
        Some((
            format,
            Self::Private {
                atom,
                data,
                derived: None,
                width,
                height,
            },
        ))
    }

    pub(super) fn prores(
        &self,
        session: &AnalysisSession,
        frame: &MediaFrame,
        format: [u8; 4],
    ) -> Option<ProRes> {
        let (framing, header) = analyzer_inputs::indexed_prores_header(session, frame.id)?;
        let size = [header.horizontal_size, header.vertical_size];
        let output = match (&format, header.chroma, header.alpha) {
            (b"apco" | b"apcs" | b"apcn" | b"apch", Chroma::Yuv422, Alpha::None) => {
                RequiredOutput::Yuv422(size)
            }
            (b"ap4h" | b"ap4x", Chroma::Yuv444, Alpha::None) => RequiredOutput::Yuv444(size),
            (b"ap4h" | b"ap4x", Chroma::Yuv444, _) => RequiredOutput::Yuva444(size),
            _ => return None,
        };
        let prefix = match self {
            Self::Iso(_) if framing == Framing::Frame => None,
            Self::Bare { width, height } if [*width, *height] == size.map(i32::from) => {
                match framing {
                    Framing::Frame => None,
                    Framing::Body => {
                        Some(ProResFrame::prefix_for_body(frame.payload_range.len()).ok()?)
                    }
                }
            }
            _ => return None,
        };
        Some(ProRes {
            output,
            prefix,
            color: analyzer_inputs::prores_signal(&header),
        })
    }

    pub(super) fn derived(&self) -> Option<FrameId> {
        match self {
            Self::Private { derived, .. } => *derived,
            Self::Iso(_) | Self::Bare { .. } => None,
        }
    }

    pub(super) fn timestamps(
        &self,
        session: &AnalysisSession,
        id: FrameId,
    ) -> Option<(i64, Option<i64>)> {
        match self {
            Self::Iso(_) => {
                let record = session.mp4_record(id)?;
                if record.status != Mp4DescriptionStatus::Supported || record.clock().is_none() {
                    return None;
                }
                Some((
                    i64::try_from(record.pts_ns).ok()?,
                    Some(i64::try_from(record.dts_ns).ok()?),
                ))
            }
            Self::Private { .. } | Self::Bare { .. } => {
                session.matroska_sample(id)?;
                let time = session.frame_time(id)?;
                if time.numerator != 1 || time.denominator != 1_000_000_000 {
                    return None;
                }
                Some((i64::try_from(time.elapsed_ticks).ok()?, None))
            }
        }
    }
}
