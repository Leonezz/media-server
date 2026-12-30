//! H.266 Annex B. Keep prefix validation, AU assembly and DPB output in the codec.
use bytes::BytesMut;
use codec_common::video::{VideoConfig, VideoFrameUnit};
use codec_vvc::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcAnnexBStream, VvcConfig,
    output::{VvcOutputOrder, VvcPictureOutput},
};
use media_core::MediaFrame;
use mpegts_adapter::{MpegTsMuxConfig, MpegTsMuxer};
use rtp_adapter::RtpEgressTrackEngine;
use rtsp_client::{engine::RtspClientEngineConfig, errors::RtspClientError};
use wire_codec::nalu::AnnexBScanner;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::{Destination, Input, Pass, invalid};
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
        let ready = assembler
            .push(packet.nal, ())
            .ctx(ClientError::RawInput, |e| {
                frame!("raw.vvc_assemble", offset = offset).with_reason(e.diagnostic())
            })?;
        if let Some(unit) = ready
            && !state.submit(pass, unit, false)?
        {
            return Ok(false);
        }
    }
    let end = input.offset;
    let last = assembler.finish().ctx(ClientError::RawInput, |e| {
        frame!("raw.vvc_eof", offset = end).with_reason(e.diagnostic())
    })?;
    if let Some(unit) = last {
        return state.submit(pass, unit, true);
    }
    Ok(true)
}

#[derive(Default)]
struct Pictures {
    order: VvcOutputOrder<usize>,
    active: Option<VvcConfig>,
}

impl Pictures {
    fn submit(
        &mut self,
        pass: &mut Pass<'_>,
        unit: VvcAccessUnit<()>,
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
        let batch = if last {
            std::mem::take(&mut self.order).observe_final(&unit, index)
        } else {
            self.order.observe(&unit, index)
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
                unit: Box::new(unit),
            },
            configure,
        )? {
            return Ok(false);
        }
        for i in batch.before {
            pass.display(i)?;
        }
        if batch.output == VvcPictureOutput::Immediate {
            pass.display(index)?;
        }
        for i in batch.after {
            pass.display(i)?;
        }
        Ok(true)
    }
}
