//! Prepare a platform description from indexed input. Preserve original
//! sample entries and codec records, including configuration changes.
use analyzer_core::{AnalysisSession, FrameId, FrameKind, MediaFrame, SampleBinding, VideoColor};
use analyzer_inputs::{
    MatroskaSession, Movie, MovieInventory, codecs, ingest::mp4::Mp4DescriptionStatus,
};
use analyzer_playback::PlaneLayout;
use bytes::Bytes;
use codec_prores::{Alpha, Chroma, Framing, ProResFrame};
use wire_codec::cicp::CicpMatrixCoefficients;

use super::ActiveParameters;

/// A fixed plane layout also fixes the visible extent. Reject a backend
/// that drops alpha or silently changes the expected chroma sampling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequiredOutput {
    Native,
    /// The active picture, including its visible crop, fixes the sample grid.
    CodedYuv {
        size: [u16; 2],
        sampling: PlaneLayout,
        depth: u8,
    },
    /// Eight-bit full-range G and interleaved B, R at the coded sampling.
    Gbr8([u16; 2]),
    Yuv422([u16; 2]),
    Yuv444([u16; 2]),
    Yuva444([u16; 2]),
}

impl Description {
    pub(super) fn output(
        &self,
        session: &AnalysisSession,
        frame: &MediaFrame,
        color: analyzer_playback::ColorConversion,
        prores: Option<ProRes>,
    ) -> Option<(Initialization, RequiredOutput)> {
        let output = prores.map_or(RequiredOutput::Native, |p| p.output);
        let initialization = self.initialization();
        if !output.accepts_color(color) {
            if frame.codec != codecs::AVC {
                return None;
            }
            let gbr = RequiredOutput::Gbr8(super::h26x::avc_gbr8_size(session, frame.id)?);
            return gbr.accepts_color(color).then_some((initialization, gbr));
        }
        match frame.codec.id()? {
            codecs::AVC_ID | codecs::HEVC_ID => {
                Some((initialization, super::h26x::yuv_output(session, frame.id)?))
            }
            codecs::AV1_ID => super::framed::av1_target(session, frame.id),
            codecs::VP9_ID => {
                let picture = session
                    .presentation()
                    .displays_for_record(frame.id)
                    .next()?
                    .target
                    .ok()?;
                let format = analyzer_inputs::indexed_vp9_picture(session, picture)?;
                Some((initialization, super::framed::vp9_output(format)?))
            }
            _ => Some((initialization, output)),
        }
    }
}

impl RequiredOutput {
    /// A sample entry or a backend pixel format alone cannot establish
    /// the component order. Enforce the same rule at both boundaries.
    pub fn accepts_color(self, color: analyzer_playback::ColorConversion) -> bool {
        let identity = Some(u16::from(CicpMatrixCoefficients::Identity.as_u8()));
        let coded = color.coded();
        match self {
            Self::Gbr8(_) => {
                coded.matrix == identity && coded.full_range == Some(true) && !color.conflicting()
            }
            _ => coded.matrix != identity && color.container().is_none_or(|v| v.matrix != identity),
        }
    }
}

pub(super) const MAX_ENTRY: usize = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Initialization {
    Declared,
    Av1(analyzer_core::presentation::ConfigurationId),
    Restart(FrameId),
    ActivePps {
        revision: analyzer_inputs::ParameterRevision,
        pps_id: u8,
    },
}

/// Some backends accept the original sample entry, others need a single
/// active parameter chain. Only avc3 and hev1 allow the latter substitution.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InBand {
    SampleEntry,
    Active,
}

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
    /// MP4 decoder initialization selected at the first slice of the target.
    Parameters(ActiveParameters),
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
        in_band: InBand,
    ) -> Option<([u8; 4], Self)> {
        if let Some(description) = session.mp4_description(frame.id) {
            if description.status != Mp4DescriptionStatus::Supported
                || description.codec != frame.codec
                || !(1..=MAX_ENTRY).contains(&description.range.len())
            {
                return None;
            }
            if frame.codec != codecs::PRORES {
                let config = configuration(session, frame, binding)?;
                let declared = description.record.as_ref()? == &config.payload_range;
                if in_band == InBand::Active && matches!(&description.format, b"avc3" | b"hev1") {
                    let record = session.mp4_record(config.id)?;
                    let valid_source = if record.is_in_band_configuration() {
                        config.payload_range.is_empty()
                    } else {
                        declared
                    };
                    let mut origin = session.sample_binding(config);
                    // A CMAF init may have no HLS sequence until the first
                    // media resource. Never relax a numbered or derived config.
                    if declared
                        && !record.is_in_band_configuration()
                        && origin.generation == Some(0)
                        && origin.discontinuity.is_none()
                    {
                        origin.discontinuity = binding.discontinuity;
                    }
                    if !valid_source
                        || record.init != session.mp4_record(frame.id)?.init
                        || origin != binding
                        || record.status != Mp4DescriptionStatus::Supported
                    {
                        return None;
                    }
                    return Some((
                        description.format,
                        Self::Parameters(ActiveParameters::resolve(session, frame.id)?),
                    ));
                }
                if !declared {
                    return None;
                }
            }
            let entry = session.source.slice_bytes(description.range.clone()).ok()?;
            return Some((description.format, Self::Iso(entry)));
        }
        let sample = session.matroska_sample(frame.id)?;
        let video = session.matroska_track(frame.track_id)?.video?;
        let width = i32::try_from(video.width).ok()?;
        let height = i32::try_from(video.height).ok()?;
        if !video.alpha_mode.is_none() || !super::valid_size(width, height) {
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
            if frame.codec == codecs::VP8 {
                use codec_vp8::frame::{Vp8FrameHeader, Vp8UpscaleFactor};
                let bytes = session.sample_bytes(key, super::MAX_SAMPLE).ok()?;
                let header = Vp8FrameHeader::inspect(&bytes).ok()?;
                let key = header.keyframe()?;
                return (key.horizontal_scale == Vp8UpscaleFactor::None
                    && key.vertical_scale == Vp8UpscaleFactor::None
                    && i32::from(key.width.get()) == width
                    && i32::from(key.height.get()) == height)
                    .then_some((*b"vp08", Self::Bare { width, height }));
            }
            let init = analyzer_inputs::Vp9Restart::from_keyframe(session, anchor)?;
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

    fn initialization(&self) -> Initialization {
        match self {
            Self::Private {
                derived: Some(id), ..
            } => Initialization::Restart(*id),
            Self::Parameters(parameters) => Initialization::ActivePps {
                revision: parameters.revision,
                pps_id: parameters.pps_id,
            },
            _ => Initialization::Declared,
        }
    }

    pub(super) fn timestamps(
        &self,
        session: &AnalysisSession,
        id: FrameId,
    ) -> Option<(i64, Option<i64>)> {
        match self {
            Self::Iso(_) | Self::Parameters(_) => {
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
