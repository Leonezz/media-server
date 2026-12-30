//! H.266 Annex B. Keep prefix validation, AU assembly and DPB output in the codec.
use std::io::Seek;

use bytes::BytesMut;
use codec_common::video::{VideoConfig, VideoFrameUnit};
use codec_vvc::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcAnnexBStream, VvcConfig,
    access::{VvcHrdClock, VvcHrdInput, VvcHrdTime},
    output::{VvcOutputOrder, VvcPictureOutput},
};
use media_core::MediaFrame;
use mpegts_adapter::{MpegTsMuxConfig, MpegTsMuxer};
use rtp_adapter::RtpEgressTrackEngine;
use rtsp_client::{engine::RtspClientEngineConfig, errors::RtspClientError};
use wire_codec::nalu::AnnexBScanner;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::{Cycle, Destination, Grid, Input, Mode, Pass, clock_error, invalid};
use crate::{
    cli::FileOutputFormat,
    errors::{ClientError, ClientResult},
    target::Endpoint,
};

#[derive(Clone, Copy, Default)]
pub(super) struct Outputs {
    recording: bool,
    transport_stream: bool,
    rtsp: bool,
    rtsps: bool,
}
impl Outputs {
    pub(super) fn plan<'a>(
        destinations: impl Iterator<Item = Destination<'a>>,
    ) -> ClientResult<Self> {
        let mut out = Self::default();
        for dest in destinations {
            match dest {
                Destination::File(FileOutputFormat::Ts) => out.recording = true,
                Destination::Push(Endpoint::Srt(_) | Endpoint::Rist(_)) => {
                    out.transport_stream = true
                }
                Destination::Push(Endpoint::Rtsp(target)) if target.is_tls() => out.rtsps = true,
                Destination::Push(Endpoint::Rtsp(_)) => out.rtsp = true,
                _ => {
                    return Err(invalid(
                        "VVC output requires MPEG-TS, RTSP, SRT, RIST, stats or discard",
                    ));
                }
            }
        }
        Ok(out)
    }
    pub(super) fn needs_mux(self) -> bool {
        self.recording || self.transport_stream || self.rtsp || self.rtsps
    }
    pub(super) fn preflight(self) -> ClientResult<Preflight> {
        Ok(Preflight {
            recording: self.recording,
            ts: (self.recording || self.transport_stream)
                .then(|| MpegTsMuxer::new(MpegTsMuxConfig::default()))
                .transpose()?,
            buf: BytesMut::new(),
            rtsp: [(false, self.rtsp), (true, self.rtsps)]
                .into_iter()
                .filter_map(|(tls, selected)| selected.then_some(RtspCheck { tls, sender: None }))
                .collect(),
        })
    }
}

struct RtspCheck {
    tls: bool,
    sender: Option<RtpEgressTrackEngine>,
}

impl RtspCheck {
    fn check(&mut self, frame: &MediaFrame) -> ClientResult<()> {
        let sender = match &mut self.sender {
            Some(sender) => sender,
            slot @ None => {
                let MediaFrame::VideoConfig { config, .. } = frame else {
                    return Err(invalid(
                        "expected a VVC configuration before the first access unit",
                    ));
                };
                slot.insert(
                    RtspClientEngineConfig::default().video_publish_egress(config, self.tls)?,
                )
            }
        };
        // Follow the announced binding across in-band parameter changes.
        // Draining every batch advances the packetizer's actual sent sets.
        sender
            .begin_frame(frame.clone())
            .map_err(RtspClientError::from)?;
        while sender.has_pending() {
            sender
                .take_transport_batch()
                .map_err(RtspClientError::from)?;
        }
        Ok(())
    }
}

pub(super) struct Preflight {
    recording: bool,
    ts: Option<MpegTsMuxer>,
    buf: BytesMut,
    rtsp: Vec<RtspCheck>,
}

impl Preflight {
    pub(super) fn check(&mut self, frame: &MediaFrame) -> ClientResult<()> {
        if self.recording {
            crate::pipeline::output::check_recording_frame(frame)?;
        }
        for track in &mut self.rtsp {
            track.check(frame)?;
        }
        if let Some(mux) = &mut self.ts {
            self.buf.clear();
            mux.push_frame(frame, &mut self.buf)?;
            if matches!(frame, MediaFrame::Video { .. }) && self.buf.is_empty() {
                return Err(invalid("VVC access unit cannot be scheduled in MPEG-TS"));
            }
        }
        Ok(())
    }
}

pub(super) fn read(input: &mut Input<'_>, pass: &mut Pass<'_>) -> ClientResult<bool> {
    let mut stream = VvcAnnexBStream::default();
    let mut assembler = VvcAccessUnitAssembler::default();
    let mut state = Pictures::default();
    // A repeated Annex B file is delivered on one continuous bitstream.
    // Do not flush the DPB, reset BP predictors or forget constraints at
    // the seam. In particular a second BP does not reinitialize the HRD.
    loop {
        let repeat = matches!(
            pass.mode,
            Mode::Index {
                cycle: Cycle::CheckSeam,
                ..
            }
        );
        loop {
            let mut scanner = AnnexBScanner::default();
            let Some((offset, bytes)) = input.next_record(
                VvcAccessUnitAssembler::<()>::MAX_UNIT_BYTES + 4,
                |buf, eof| Ok(scanner.packet_len(buf, eof)),
            )?
            else {
                break;
            };
            let packet = stream
                .decode_packet(bytes)
                .ctx(ClientError::RawInput, |e| {
                    frame!("raw.vvc_nal", offset = offset).with_reason(e.diagnostic())
                })?;
            let nal_offset = offset + packet.nal_range.start;
            let mut at = nal_offset;
            let ready = assembler
                .push_input_tracked(VvcHrdInput::AnnexB(packet), nal_offset, |&source| {
                    at = source
                })
                .ctx(ClientError::RawInput, |e| {
                    frame!("raw.vvc_assemble", offset = at).with_reason(e.diagnostic())
                })?;
            if let Some(unit) = ready
                && !state.submit(pass, unit, false)?
            {
                return Ok(false);
            }
        }
        let mut end = input.offset;
        let last = if repeat {
            assembler.finish_access_unit_tracked(|&source| end = source, Err)
        } else {
            assembler.finish_tracked(|&source| end = source, Err, |_| {})
        }
        .ctx(ClientError::RawInput, |e| {
            frame!("raw.vvc_eof", offset = end).with_reason(e.diagnostic())
        })?;
        if let Some(unit) = last
            && !state.submit(pass, unit, !repeat)?
        {
            return Ok(false);
        }
        if let Mode::Index { cycle, .. } = &mut pass.mode
            && repeat
        {
            *cycle = Cycle::Repeated;
            input.file.rewind()?;
            input.offset = 0;
        } else {
            return Ok(true);
        }
    }
}

#[derive(Default)]
struct Pictures {
    order: VvcOutputOrder<Output>,
    hrd: VvcHrdClock,
    active: Option<VvcConfig>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Output {
    index: usize,
    time: Option<VvcHrdTime>,
}

impl Output {
    fn display(self, pass: &mut Pass<'_>) -> ClientResult<()> {
        if let Some(time) = self.time {
            let rate = pass.rate();
            let interval = u64::from(rate.denominator.get()) * u64::from(time.time_scale);
            let tick = u64::from(rate.numerator.get()) * u64::from(time.num_units_in_tick);
            if tick == 0 || interval == 0 || !interval.is_multiple_of(tick) {
                return Err(invalid("VVC file rate does not span whole HRD clock ticks"));
            }
            let step = interval / tick;
            let mismatch = || invalid("VVC removal or output time conflicts with the file clock");
            if step.checked_mul(self.index as u64) != Some(time.removal) {
                return Err(mismatch());
            }
            let delay = time
                .output
                .checked_sub(
                    step.checked_mul(u64::from(pass.shown))
                        .ok_or_else(clock_error)?,
                )
                .ok_or_else(mismatch)?;
            let grid = Grid {
                unit: std::num::NonZeroU32::new(time.num_units_in_tick).ok_or_else(clock_error)?,
                scale: std::num::NonZeroU32::new(time.time_scale).ok_or_else(clock_error)?,
                step,
                delay,
            };
            if *pass.schedule.get_or_insert(grid) != grid {
                return Err(mismatch());
            }
        }
        pass.display(self.index)
    }
}

impl Pictures {
    fn submit(
        &mut self,
        pass: &mut Pass<'_>,
        unit: VvcAccessUnit<usize>,
        last: bool,
    ) -> ClientResult<bool> {
        let index = pass.index();
        if index == 0 && !unit.can_start_stream() {
            return Err(invalid("VVC must start with an independent IDR picture"));
        }
        let config = unit.config();
        if !config.is_independent_layer()
            || config.sequence().sps_field_seq_flag
            || unit.field_info().is_some()
            || self
                .active
                .as_ref()
                .is_some_and(|v| v.layer_id() != config.layer_id())
        {
            return Err(invalid(
                "VVC file input requires one independent layer of complete frames",
            ));
        }
        if let Some((num, den)) = unit.fixed_frame_interval() {
            let rate = pass.rate();
            if u128::from(num) * u128::from(rate.numerator.get())
                != u128::from(den) * u128::from(rate.denominator.get())
            {
                return Err(invalid(
                    "picture duration conflicts with VVC fixed output interval",
                ));
            }
        }
        let mut crossing = None;
        let time = self
            .hrd
            .observe_tracked(&unit, |&source| crossing = Some(source))
            .ctx(ClientError::RawInput, |e| {
                if let Some(offset) = crossing {
                    frame!("raw.vvc_hrd", index = index, offset = offset)
                        .with_reason(e.diagnostic())
                } else {
                    frame!("raw.vvc_hrd", index = index).with_reason(e.diagnostic())
                }
            })?;
        let output = Output { index, time };
        let batch = if last {
            std::mem::take(&mut self.order).observe_final(&unit, output)
        } else {
            self.order.observe(&unit, output)
        }
        .ctx(ClientError::RawInput, |e| {
            frame!("raw.vvc_order", index = index).with_reason(e.diagnostic())
        })?;
        if batch.output == VvcPictureOutput::Hidden || !batch.discarded.is_empty() {
            return Err(invalid(
                "VVC file input requires one displayed picture per access unit",
            ));
        }
        let configure = (self.active.as_ref() != Some(config)).then(|| {
            self.active = Some(config.clone());
            VideoConfig::from(config.clone())
        });
        if !pass.submit(
            VideoFrameUnit::Vvc {
                unit: Box::new(unit.without_sources()),
            },
            configure,
        )? {
            return Ok(false);
        }
        for i in batch.before {
            i.display(pass)?;
        }
        if batch.output == VvcPictureOutput::Immediate {
            output.display(pass)?;
        }
        for i in batch.after {
            i.display(pass)?;
        }
        Ok(true)
    }
}
