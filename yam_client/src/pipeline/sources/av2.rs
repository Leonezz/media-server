//! Shared AV2 transport and destination checks for local elementary inputs.
use super::{Destination, invalid};
use crate::{cli::FileOutputFormat, errors::ClientResult, target::Endpoint};
use codec_av2::{
    assembly::{Av2FrameConfig, Av2PresentationAnchors, Av2TemporalUnit},
    content::Av2TimingInfo,
};
use codec_common::video::{VideoConfig, VideoFrameUnit};
use media_core::MediaFrame;
use mp4_adapter::{
    live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine},
    mux::Av2VideoValidator,
    track::av2_transport_config,
};
use mp4_formats::boxes::Av2SampleEntryKind;
use std::num::NonZeroU32;

/// Any subset is valid. Stats and discard require no container checks.
#[derive(Default, Clone, Copy)]
pub(super) struct Outputs {
    file: bool,
    fragmented: bool,
    cmaf: bool,
}
impl Outputs {
    pub(super) fn plan<'a>(
        destinations: impl Iterator<Item = Destination<'a>>,
    ) -> ClientResult<Self> {
        let mut plan = Self::default();
        for dest in destinations {
            match dest {
                Destination::File(FileOutputFormat::Mp4) => plan.file = true,
                Destination::File(FileOutputFormat::Fmp4) => plan.fragmented = true,
                Destination::Push(Endpoint::Cmaf(_)) => plan.cmaf = true,
                _ => {
                    return Err(invalid(
                        "AV2 output requires MP4, fMP4, CMAF, stats or discard",
                    ));
                }
            }
        }
        Ok(plan)
    }
    pub(super) fn needs_mux(self) -> bool {
        self.file || self.fragmented || self.cmaf
    }
    pub(super) fn preflight(self) -> ClientResult<Preflight> {
        let config = || Fmp4StreamMuxConfig {
            expect_audio: false,
            ..Default::default()
        };
        let mut streams = Vec::new();
        if self.fragmented {
            streams.push(Fmp4StreamMuxEngine::new(config())?);
        }
        if self.cmaf {
            streams.push(Fmp4StreamMuxEngine::new_cmaf(config())?);
        }
        Ok(Preflight {
            recording: self.file || self.fragmented,
            file: self
                .file
                .then(|| Av2VideoValidator::new(Av2SampleEntryKind::Av02)),
            streams,
        })
    }
}
pub(super) struct Preflight {
    recording: bool,
    file: Option<Av2VideoValidator>,
    streams: Vec<Fmp4StreamMuxEngine>,
}
impl Preflight {
    pub(super) fn check(&mut self, frame: &MediaFrame) -> ClientResult<()> {
        if self.recording {
            crate::pipeline::output::check_recording_frame(frame)?;
        }
        for mux in &mut self.streams {
            mux.push_frame_traced(frame)?;
        }
        if let Some(file) = &mut self.file {
            match frame {
                MediaFrame::VideoConfig { config, .. } => {
                    let VideoConfig::Av2(config) = config.as_ref() else {
                        return Err(invalid("expected AV2 configuration"));
                    };
                    file.configure(config)?;
                }
                MediaFrame::Video {
                    frame_info,
                    payload: VideoFrameUnit::Av2 { unit },
                } => {
                    file.sample(frame_info, unit)?;
                }
                _ => return Err(invalid("expected AV2 picture")),
            }
        }
        Ok(())
    }
    pub(super) fn finish(self, count: u64) -> ClientResult<()> {
        if let Some(file) = self.file {
            file.finish()?;
        }
        for mut mux in self.streams {
            mux.finish_eof_traced()?;
            if mux.stats().video_frames != count {
                return Err(invalid("not all AV2 pictures are representable in MP4"));
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Pictures {
    config: Option<Av2FrameConfig>,
    anchors: Av2PresentationAnchors<u128>,
}

/// Exact presentation instant before conversion to a delivery clock.
pub(super) struct Presentation {
    pub at: u128,
    pub tick_num: NonZeroU32,
    pub tick_den: NonZeroU32,
    pub allow_initial: bool,
}

pub(super) fn is_layered(config: &Av2FrameConfig) -> bool {
    let seq = &config.syntax().prefix;
    seq.max_mlayer_id != 0 || seq.max_tlayer_id != 0
}

impl Pictures {
    pub(super) fn configure(
        &mut self,
        unit: &Av2TemporalUnit,
        presentation: Option<Presentation>,
    ) -> ClientResult<Option<VideoConfig>> {
        let config = av2_transport_config(unit)?;
        let seq = &config.syntax().prefix;
        let configure = match self.config.as_ref() {
            None if !unit.is_closed_random_access() => {
                return Err(invalid(
                    "AV2 must begin with a closed random access picture",
                ));
            }
            Some(old) if old.same_decoder_config(config) => false,
            Some(old)
                if old.sequence().header().xlayer_id()
                    != config.sequence().header().xlayer_id() =>
            {
                return Err(invalid("AV2 requires a stable extended layer"));
            }
            Some(old) if is_layered(old) || is_layered(config) => {
                return Err(invalid("layered AV2 requires a stable configuration"));
            }
            _ => true,
        };
        if seq.decoder_model.is_some()
            || unit
                .frames()
                .iter()
                .any(|f| !f.removal_timings().is_empty())
            || unit
                .obus()
                .iter()
                .any(|record| record.obu.has_ops_decoder_model())
        {
            return Err(invalid(
                "cannot override the AV2 decoder model with a file clock",
            ));
        }
        if let Some(time) = presentation {
            // Carry the RAP even through TUs with no time metadata. The
            // provisional raw index pass has no presentation instants yet.
            let anchors = if unit.ends_previous_multistream() {
                Av2PresentationAnchors::default()
            } else {
                self.anchors
            };
            let x = config.sequence().header().xlayer_id();
            let (next, outputs) = anchors
                .advance(unit, x, time.at)
                .ok_or_else(|| invalid("cannot establish AV2 temporal point references"))?;
            for (frame, reference) in outputs {
                let elapsed = match reference {
                    Some(at) => time.at.checked_sub(at),
                    // §E.5.7. No preceding RAP is known at the initial
                    // presentation. Only a zero offset can be established.
                    None if self.config.is_none() && time.allow_initial => Some(0),
                    None => None,
                };
                if frame
                    .temporal_point_conflict(elapsed, time.tick_num, time.tick_den)
                    .is_some()
                {
                    return Err(invalid("file clock cannot verify the AV2 temporal point"));
                }
            }
            self.anchors = next;
        }
        Ok(configure.then(|| {
            self.config = Some(config.clone());
            VideoConfig::from(config.clone())
        }))
    }
}

pub(super) fn check_duration(
    duration: u64,
    tick_num: NonZeroU32,
    tick_den: NonZeroU32,
    ci: Av2TimingInfo,
) -> ClientResult<()> {
    if let Some(minus_one) = ci.num_ticks_per_picture_minus_1 {
        let supplied =
            u128::from(duration) * u128::from(tick_num.get()) * u128::from(ci.time_scale.get());
        let declared = (u128::from(minus_one) + 1)
            * u128::from(ci.num_units_in_display_tick.get())
            * u128::from(tick_den.get());
        if supplied != declared {
            return Err(invalid(
                "picture duration conflicts with AV2 equal_picture_interval",
            ));
        }
    }
    Ok(())
}
