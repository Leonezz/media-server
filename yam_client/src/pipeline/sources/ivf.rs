//! Experimental, explicitly timed AV02 files. IVF identifies a PTS for a
//! record, not a decode time, temporal-unit boundary or output count.
use std::{
    fs::{self, File},
    io::{BufReader, Read, Seek, SeekFrom},
    num::{NonZeroU64, NonZeroU128},
    time::SystemTime,
};

use bytes::Bytes;
use codec_av2::{
    assembly::{Av2FrameConfig, Av2Output, Av2OutputOrder, Av2TemporalAssembler, Av2TemporalUnit},
    content::Av2TimingInfo,
    obu::{Av2Obu, Av2ObuType},
};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use ivf_formats::{AV2_FOURCC, IVF_FRAME_HEADER_LEN, IvfFrameHeader, IvfHeader, IvfTimeBase};
use media_core::MediaFrame;
use mp4_adapter::{
    live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine},
    mux::{Av2VideoValidator, VideoSourceClock},
    track::av2_transport_config,
};
use mp4_formats::boxes::Av2SampleEntryKind;
use tokio_util::sync::CancellationToken;
use wire_codec::{ByteReader, WireDecode};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::pacing::{FileSummary, spawn_reader};
use crate::{
    cli::PaceMode,
    errors::{ClientError, ClientResult},
    pipeline::{MediaSourceHandle, SingleTrack, join_result},
};

fn invalid(message: &'static str) -> ClientError {
    ClientError::InvalidArgument(message.into())
}

fn clock_error() -> ClientError {
    invalid("AV2 IVF timestamps or final duration overflow the media clock")
}

/// The selected destination defines the applicable AV2 profile checks.
#[derive(Clone, Copy)]
pub(crate) enum IvfInput {
    Inspect(NonZeroU64),
    File(NonZeroU64),
    Fragmented(NonZeroU64),
    Cmaf { ticks: NonZeroU64, recording: bool },
}

impl IvfInput {
    fn last_duration(self) -> NonZeroU64 {
        match self {
            Self::Inspect(ticks)
            | Self::File(ticks)
            | Self::Fragmented(ticks)
            | Self::Cmaf { ticks, .. } => ticks,
        }
    }

    /// The suffix only guards against silently publishing a synthetic or
    /// FLV source. Enabling the IVF clock always needs explicit options.
    pub(crate) fn has_extension(path: &str) -> bool {
        std::path::Path::new(path)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("ivf"))
    }
}

pub(super) async fn spawn_ivf_source(
    input: String,
    loop_input: bool,
    pace: PaceMode,
    plan: IvfInput,
    cancel: CancellationToken,
) -> ClientResult<MediaSourceHandle> {
    let stop = cancel.clone();
    let path = input.clone();
    // Check the entire stream before starting any output. A later record
    // can invalidate the presumed one-to-one timeline or the MP4 mapping.
    let (mut source, playback, span, count) = join_result(
        tokio::task::spawn_blocking(move || {
            let config = Fmp4StreamMuxConfig {
                expect_audio: false,
                ..Default::default()
            };
            let mut mux = match plan {
                IvfInput::Inspect(_) | IvfInput::File(_) => None,
                IvfInput::Fragmented(_) => Some(Fmp4StreamMuxEngine::new(config)?),
                IvfInput::Cmaf { .. } => Some(Fmp4StreamMuxEngine::new_cmaf(config)?),
            };
            let recording = matches!(
                plan,
                IvfInput::File(_)
                    | IvfInput::Fragmented(_)
                    | IvfInput::Cmaf {
                        recording: true,
                        ..
                    }
            );
            let mut file = matches!(plan, IvfInput::File(_))
                .then(|| Av2VideoValidator::new(Av2SampleEntryKind::Av02));
            let mut source = IvfFile::open(&path)?;
            let playback = source.prepare_clock(loop_input, plan, &stop)?;
            let Some((span, count)) = source.pass(0, playback, &stop, |frame| {
                if recording {
                    crate::pipeline::output::check_recording_frame(&frame)?;
                }
                if let Some(mux) = &mut mux {
                    mux.push_frame_traced(&frame)?;
                }
                if let Some(file) = &mut file {
                    match &frame {
                        MediaFrame::VideoConfig { config, .. } => {
                            let VideoConfig::Av2(config) = config.as_ref() else {
                                return Err(invalid("expected AV2 IVF configuration"));
                            };
                            file.configure(config)?;
                        }
                        MediaFrame::Video {
                            frame_info,
                            payload: VideoFrameUnit::Av2 { unit },
                        } => {
                            file.sample(frame_info, unit)?;
                        }
                        _ => return Err(invalid("expected AV2 IVF picture")),
                    }
                }
                Ok(true)
            })?
            else {
                return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
            };
            if let Some(file) = file {
                file.finish()?;
            }
            if let Some(mut mux) = mux {
                mux.finish_eof_traced()?;
                if mux.stats().video_frames != count {
                    return Err(invalid("not all AV2 IVF pictures are representable in MP4"));
                }
            }
            Ok((source, playback, span, count))
        })
        .await,
    )?;
    if cancel.is_cancelled() {
        return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
    }
    // A single record can be large. Keep at most one waiting in the
    // demux queue in addition to the current unit and pacing handoff.
    let mut handle = spawn_reader(input, pace, cancel, 1, move |tx, stop| {
        let mut offset = 0;
        while !stop.is_cancelled() {
            let pass = source.pass(offset, playback, &stop, |frame| {
                Ok(tx.blocking_send(frame).is_ok())
            })?;
            if pass.is_none() || !playback.looping {
                break;
            }
            offset = offset.checked_add(span).ok_or_else(clock_error)?;
        }
        Ok(FileSummary {
            kind: "ivf",
            bytes_received: source.len as u64,
            detail: serde_json::json!({
                "video_codec": VideoCodecCommon::AV2.get_codec_name(),
                "total_video_samples": count,
                "width": source.header.width,
                "height": source.header.height,
                "timebase_numerator": source.base.numerator.get(),
                "timebase_denominator": source.base.denominator.get(),
                "ivf_pts_as_dts": true,
                "last_duration_ticks": playback.plan.last_duration().get(),
            }),
        })
    });
    handle.capabilities.single_track = Some(SingleTrack::Video);
    Ok(handle)
}

struct IvfFile {
    reader: BufReader<File>,
    len: usize,
    modified: Option<SystemTime>,
    header: IvfHeader,
    base: IvfTimeBase,
}

#[derive(Clone, Copy)]
struct Playback {
    clock: VideoSourceClock,
    plan: IvfInput,
    looping: bool,
}

impl IvfFile {
    fn open(path: &str) -> ClientResult<Self> {
        let required =
            || invalid("AV2 IVF input requires a regular file for validation and replay");
        if path == "-" || path.contains("://") || !fs::metadata(path)?.is_file() {
            return Err(required());
        }
        let mut reader = BufReader::new(File::open(path)?);
        let metadata = reader.get_ref().metadata()?;
        if !metadata.is_file() {
            return Err(required());
        }
        let len = usize::try_from(metadata.len()).map_err(|_| invalid("IVF file is too large"))?;
        // header_size includes the version-0 extension. Let the shared
        // syntax consume it, even when its bytes resemble a frame header.
        let mut buf = Vec::new();
        reader
            .by_ref()
            .take(u64::from(u16::MAX))
            .read_to_end(&mut buf)?;
        let header = IvfHeader::decode(&mut ByteReader::from_slice(&buf))
            .ctx(ClientError::IvfInput, |err| {
                frame!("ivf.header").with_reason(err.diagnostic())
            })?;
        if header.version != 0 || header.reserved != 0 || &header.fourcc != AV2_FOURCC {
            return Err(invalid(
                "expected AV02 IVF version 0 with a zero reserved field",
            ));
        }
        let base = header
            .time_base()
            .ok_or_else(|| invalid("IVF requires a nonzero timebase"))?;
        Ok(Self {
            reader,
            len,
            modified: metadata.modified().ok(),
            header,
            base,
        })
    }

    fn check_file(&self) -> ClientResult<()> {
        let meta = self.reader.get_ref().metadata()?;
        if meta.len() != self.len as u64 || meta.modified().ok() != self.modified {
            return Err(invalid(
                "AV2 IVF input changed during validation or playback",
            ));
        }
        Ok(())
    }

    fn frame_header(&mut self, at: usize) -> ClientResult<IvfFrameHeader> {
        if self.len - at < IVF_FRAME_HEADER_LEN {
            return Err(invalid("truncated IVF frame header or trailing bytes"));
        }
        let mut prefix = [0; IVF_FRAME_HEADER_LEN];
        self.reader.read_exact(&mut prefix)?;
        let record = IvfFrameHeader::decode_exact(prefix.as_slice())
            .ctx(ClientError::IvfInput, |err| {
                frame!("ivf.frame", offset = at).with_reason(err.diagnostic())
            })?;
        let size = record.frame_size as usize;
        if size == 0
            || size > Av2TemporalAssembler::MAX_UNIT_BYTES
            || size > self.len - at - IVF_FRAME_HEADER_LEN
        {
            return Err(invalid("empty, oversized or truncated AV2 IVF record"));
        }
        Ok(record)
    }

    // A loop needs its period before the first sample can be checked.
    // Walk only record headers and keep a fixed amount of state.
    fn prepare_clock(
        &mut self,
        looping: bool,
        plan: IvfInput,
        stop: &CancellationToken,
    ) -> ClientResult<Playback> {
        let mut at = self.header.header_size();
        let mut first = None;
        let mut last = 0;
        while at < self.len {
            if stop.is_cancelled() {
                return Err(client_utils::errors::ClientUtilsError::Cancelled.into());
            }
            self.reader.seek(SeekFrom::Start(at as u64))?;
            let record = self.frame_header(at)?;
            first.get_or_insert(record.timestamp);
            last = record.timestamp;
            if !looping {
                break;
            }
            at += IVF_FRAME_HEADER_LEN + record.frame_size as usize;
        }
        let first = first.ok_or_else(|| invalid("empty AV2 IVF file"))?;
        let repeat = if looping {
            let distance = last.checked_sub(first).ok_or_else(clock_error)?;
            NonZeroU128::new(u128::from(distance) + u128::from(plan.last_duration().get()))
        } else {
            None
        };
        let clock =
            VideoSourceClock::new(self.base.numerator, self.base.denominator, first, repeat)?;
        Ok(Playback {
            clock,
            plan,
            looping,
        })
    }

    /// Return the repeat interval in the original clock and the number of
    /// temporal units. A cancelled read must never flush a partial unit as EOF.
    fn pass(
        &mut self,
        offset_ticks: u128,
        playback: Playback,
        stop: &CancellationToken,
        mut emit: impl FnMut(MediaFrame) -> ClientResult<bool>,
    ) -> ClientResult<Option<(u128, u64)>> {
        self.check_file()?;
        let mut at = self.header.header_size();
        self.reader.seek(SeekFrom::Start(at as u64))?;
        let mut assembler = Av2TemporalAssembler::default();
        let mut pictures = Pictures {
            playback,
            order: Av2OutputOrder::default(),
            config: None,
        };
        let mut previous = None;
        let mut first = None;
        let mut count = 0;
        while at < self.len {
            if stop.is_cancelled() {
                return Ok(None);
            }
            let record = self.frame_header(at)?;
            at += IVF_FRAME_HEADER_LEN;
            let size = record.frame_size as usize;
            let pts = offset_ticks
                .checked_add(u128::from(record.timestamp))
                .ok_or_else(clock_error)?;
            if previous.is_some_and(|last| pts <= last) {
                return Err(invalid("AV2 IVF requires strictly increasing PTS"));
            }
            first.get_or_insert(pts);
            let mut payload = vec![0; size];
            self.reader.read_exact(&mut payload)?;
            let mut body = ByteReader::from_bytes(Bytes::from(payload));
            let end = at + size;
            while !body.is_empty() {
                if stop.is_cancelled() {
                    return Ok(None);
                }
                let pos = end - body.remaining();
                let obu = Av2Obu::decode(&mut body).ctx(ClientError::IvfInput, |err| {
                    frame!("ivf.av2_obu", offset = pos).with_reason(err.diagnostic())
                })?;
                if (pos == at) != (obu.header().obu_type == Av2ObuType::TemporalDelimiter) {
                    return Err(invalid(
                        "AV2 IVF requires exactly one leading temporal delimiter per record",
                    ));
                }
                let unit = assembler.push(pos, obu).ctx(ClientError::IvfInput, |err| {
                    frame!("ivf.av2_assemble", offset = pos).with_reason(err.diagnostic())
                })?;
                if let Some(unit) = unit {
                    let start = previous.ok_or_else(|| invalid("unexpected AV2 IVF unit"))?;
                    if !pictures.send(self, unit, start, Boundary::NextPicture(pts), &mut emit)? {
                        return Ok(None);
                    }
                }
            }
            previous = Some(pts);
            at = end;
            count += 1;
        }
        self.check_file()?;
        if stop.is_cancelled() {
            return Ok(None);
        }
        if self.header.frame_count != 0 && u64::from(self.header.frame_count) != count {
            return Err(invalid(
                "IVF frame count disagrees with the number of records",
            ));
        }
        let (Some(first), Some(last)) = (first, previous) else {
            return Err(invalid("empty AV2 IVF file"));
        };
        let unit = assembler
            .finish()
            .ctx(ClientError::IvfInput, |err| {
                frame!("ivf.av2_eof", offset = at).with_reason(err.diagnostic())
            })?
            .ok_or_else(|| invalid("incomplete AV2 IVF temporal unit"))?;
        let end = last
            .checked_add(u128::from(playback.plan.last_duration().get()))
            .ok_or_else(clock_error)?;
        let boundary = if playback.looping {
            Boundary::NextPicture(end)
        } else {
            Boundary::EndOfFile(end)
        };
        if !pictures.send(self, unit, last, boundary, &mut emit)? {
            return Ok(None);
        }
        if !pictures.order.finish().is_empty() {
            return Err(invalid("AV2 IVF delayed output at EOF"));
        }
        Ok(Some((end - first, count)))
    }
}

// AV2 §§6.4.12 and E.5.7. With equal_picture_interval, outputs in
// one TU share a presentation time. Check the interval only across TUs,
// including the user-supplied tail when playback repeats.
enum Boundary {
    NextPicture(u128),
    EndOfFile(u128),
}

struct Pictures {
    playback: Playback,
    order: Av2OutputOrder<()>,
    config: Option<Av2FrameConfig>,
}

fn is_layered(config: &Av2FrameConfig) -> bool {
    let seq = &config.syntax().prefix;
    seq.max_mlayer_id != 0 || seq.max_tlayer_id != 0
}

impl Pictures {
    fn send(
        &mut self,
        source: &IvfFile,
        unit: Av2TemporalUnit,
        start: u128,
        boundary: Boundary,
        emit: &mut impl FnMut(MediaFrame) -> ClientResult<bool>,
    ) -> ClientResult<bool> {
        let config = av2_transport_config(&unit)?;
        let seq = &config.syntax().prefix;
        let configure = match self.config.as_ref() {
            None if !unit.is_closed_random_access() => {
                return Err(invalid(
                    "AV2 IVF must begin with a closed random access picture",
                ));
            }
            Some(old) if old.same_decoder_config(config) => false,
            Some(old)
                if old.sequence().header().xlayer_id()
                    != config.sequence().header().xlayer_id() =>
            {
                return Err(invalid("AV2 IVF requires a stable extended layer"));
            }
            Some(old) if is_layered(old) || is_layered(config) => {
                return Err(invalid("layered AV2 IVF requires a stable configuration"));
            }
            _ => true,
        };
        // IVF carries just one width/height pair. For scalable input
        // require the sequence maximum, even in a TU with only a lower M.
        let width = u32::from(source.header.width);
        let height = u32::from(source.header.height);
        let dimensions_match = if is_layered(config) {
            (seq.max_frame_width(), seq.max_frame_height()) == (width, height)
                && unit.frames().iter().all(|f| {
                    f.display_size()
                        .is_some_and(|(w, h)| w <= width && h <= height)
                })
        } else {
            unit.display_size() == Some((width, height))
        };
        if !dimensions_match {
            return Err(invalid("AV2 dimensions disagree with the IVF header"));
        }
        let immediate = self.order.observe_unit(&unit, |_| ()).is_some_and(|out| {
            out.iter()
                .all(|batch| batch.before.is_empty() && batch.after.is_empty())
        });
        if !immediate
            || unit
                .frames()
                .iter()
                .any(|f| f.is_discarded() || f.output() != Av2Output::Immediate)
        {
            return Err(invalid(
                "AV2 IVF requires one immediate output per present layer and no reordered or hidden pictures",
            ));
        }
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
                "cannot override the AV2 decoder model with IVF PTS",
            ));
        }
        let end = match boundary {
            Boundary::NextPicture(next) => {
                if let Some(timing) = config
                    .content_interpretation()
                    .and_then(|ci| ci.timing_info)
                {
                    let duration = u64::try_from(next - start).map_err(|_| clock_error())?;
                    validate_interval(source.base, duration, timing)?;
                }
                next
            }
            Boundary::EndOfFile(end) => end,
        };
        let clock = self.playback.clock;
        let (dts, duration) = match self.playback.plan {
            IvfInput::Inspect(_) => clock.nanosecond_interval(start, end).map_err(|_| {
                invalid("AV2 IVF duration collapses to zero or exceeds the nanosecond clock")
            })?,
            IvfInput::Cmaf { .. } | IvfInput::File(_) | IvfInput::Fragmented(_) => {
                clock.interval(start, end)?
            }
        };
        if configure {
            self.config = Some(config.clone());
            if !emit(MediaFrame::VideoConfig {
                timestamp_nano: dts,
                config: Box::new(VideoConfig::from(config.clone())),
                layer_id: None,
            })? {
                return Ok(false);
            }
        }
        let kind = if unit.is_closed_random_access() {
            FrameType::KeyFrame
        } else {
            FrameType::CodedFrames
        };
        emit(MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AV2,
                kind,
                MediaFrameTimestamp::new(dts, dts).with_decode_duration_ns(Some(duration)),
            ),
            payload: VideoFrameUnit::Av2 {
                unit: Box::new(unit),
            },
        })
    }
}

fn validate_interval(base: IvfTimeBase, duration: u64, ci: Av2TimingInfo) -> ClientResult<()> {
    if let Some(minus_one) = ci.num_ticks_per_picture_minus_1 {
        let ivf = u128::from(duration)
            * u128::from(base.numerator.get())
            * u128::from(ci.time_scale.get());
        let declared = (u128::from(minus_one) + 1)
            * u128::from(ci.num_units_in_display_tick.get())
            * u128::from(base.denominator.get());
        if ivf != declared {
            return Err(invalid(
                "IVF picture duration conflicts with AV2 equal_picture_interval",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{num::NonZeroU32, time::Duration};
    use tokio::time::timeout;

    const TIP: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
    const SCALED: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-scaled.obu");
    const TEMPORAL: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-qm-temporal.obu");

    // One TD-led unit per record. Keep the nonzero PTS origin so a split
    // video sample, a lost duration or a synthesized offset is observable.
    fn read_records(size: u16, records: &[(u64, &[u8])], looping: bool) -> ClientResult<()> {
        use ivf_formats::{IVF_HEADER_LEN, IvfFrame};
        use wire_codec::WireEncode;

        let header = IvfHeader {
            version: 0,
            fourcc: *AV2_FOURCC,
            width: size,
            height: size,
            timebase_denominator: 30_000,
            timebase_numerator: 1001,
            frame_count: records.len() as u32,
            reserved: 0,
            extension: Bytes::new(),
        };
        let mut bytes = header.encode_to_vec().unwrap();
        for &(timestamp, data) in records {
            let record = IvfFrame {
                timestamp,
                payload: Bytes::copy_from_slice(data),
            };
            bytes.extend(record.encode_to_vec().unwrap());
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layers.ivf");
        fs::write(&path, bytes).unwrap();
        let mut file = IvfFile::open(path.to_str().unwrap())?;
        let stop = CancellationToken::new();
        let plan = IvfInput::Inspect(NonZeroU64::MIN);
        let playback = file.prepare_clock(looping, plan, &stop)?;
        let mut frames = Vec::new();
        let result = file.pass(0, playback, &stop, |frame| {
            frames.push(frame);
            Ok(true)
        })?;
        let span = records.last().unwrap().0 - records[0].0 + 1;
        assert_eq!(result, Some((span.into(), records.len() as u64)));
        assert_eq!(frames.len(), records.len() + 1);
        assert!(matches!(frames[0], MediaFrame::VideoConfig { .. }));
        let mut offset = IVF_HEADER_LEN;
        for (i, &(pts, data)) in records.iter().enumerate() {
            offset += IVF_FRAME_HEADER_LEN;
            let MediaFrame::Video {
                frame_info,
                payload,
            } = &frames[i + 1]
            else {
                panic!()
            };
            let VideoFrameUnit::Av2 { unit } = payload else {
                panic!()
            };
            assert_eq!(unit.obus()[0].offset, offset);
            assert_eq!(payload.encode_to_vec().unwrap(), data);
            let stamp = frame_info.timestamp;
            let ns = |v: u64| v * 1_001_000_000_000 / 30_000;
            let end = records.get(i + 1).map_or(pts + 1, |r| r.0);
            assert_eq!((stamp.pts(), stamp.dts()), (ns(pts), ns(pts)));
            assert_eq!(stamp.decode_duration_ns().unwrap().get(), ns(end) - ns(pts));
            assert_eq!(payload.is_random_access(), i == 0);
            offset += data.len();
        }
        Ok(())
    }

    #[test]
    fn ivf_keeps_one_clock_and_payload_per_layered_temporal_unit() {
        for (size, body, a, b) in [
            (64, TIP, 86, 113),
            (64, SCALED, 168, 278),
            (32, TEMPORAL, 384, 487),
        ] {
            let records = [(4, &body[..a]), (6, &body[a..b]), (9, &body[b..])];
            read_records(size, &records, false).unwrap();
        }
        // AVM 1.0.0 scaled. Move M1 into a separate TU at hint 1, then
        // return to M0/T1 at hint 2. Each still references the initial M0.
        let mut upper = [&SCALED[..2], &SCALED[85..168]].concat();
        upper[6] |= 8;
        let sparse = [(4, &SCALED[..85]), (6, &upper[..]), (9, &SCALED[168..204])];
        read_records(64, &sparse, false).unwrap();
        for size in [32, 96] {
            // Even a lower-only prefix still has a 64×64 sequence maximum.
            let err = read_records(size, &sparse[..1], false).unwrap_err();
            assert!(err.public_message().contains("dimensions"), "{err}");
        }
    }

    #[test]
    fn ivf_preserves_a_fixed_nonzero_x_and_rejects_a_change_at_a_closed_key() {
        use codec_av2::obu::{Av2ObuHeader, Av2ObuStream, GLOBAL_XLAYER_ID};
        use wire_codec::WireEncode;
        let gray = include_bytes!("../../../../codec/av2/tests/data/gray.obu");
        let mut key = Av2ObuStream::decode_exact(gray.as_slice()).unwrap();
        for obu in &mut key.obus {
            let h = obu.header();
            if h.xlayer_id() != GLOBAL_XLAYER_ID {
                let header =
                    Av2ObuHeader::try_new(h.obu_type, h.tlayer_id(), Some((h.mlayer_id(), 5)))
                        .unwrap();
                *obu = Av2Obu::try_new(header, obu.payload().clone()).unwrap();
            }
        }
        let first = key.encode_to_vec().unwrap();
        read_records(64, &[(0, &first)], false).unwrap();
        let e = read_records(64, &[(0, &first), (1, gray)], false).unwrap_err();
        assert!(e.public_message().contains("extended layer"), "{e}");
    }

    #[test]
    fn equal_interval_advances_between_temporal_units_only() {
        // §§6.4.12 and E.5.7. Two ticks of 1001/30000 per TU. In the
        // layered case both M0 and M1 inherit the same display instant.
        let ci = [11, 0x60, 4, 0, 0, 3, 0xe9, 0, 0, 0x75, 0x30, 0xa4];
        for (size, body, start, a, b) in [(64, TIP, 42, 86, 113), (32, TEMPORAL, 26, 384, 487)] {
            let key = [&body[..start], &ci, &body[start..a]].concat();
            let mut records = [(4, &key[..]), (6, &body[a..b]), (8, &body[b..])];
            read_records(size, &records, false).unwrap();
            let seam = read_records(size, &records, true).unwrap_err();
            assert!(
                seam.public_message().contains("equal_picture_interval"),
                "{seam}"
            );
            records[2].0 += 1;
            let gap = read_records(size, &records, false).unwrap_err();
            assert!(
                gap.public_message().contains("equal_picture_interval"),
                "{gap}"
            );
        }
    }

    #[test]
    fn layered_ivf_rejects_ambiguous_timing_and_non_texture_layers() {
        use codec_av2::lcr::Av2LcrAuxiliaryType::{Alpha, Depth, Segmentation};
        let key = &TIP[..86];
        let next = &TIP[86..113];
        assert!(read_records(64, &[(0, key), (0, next)], false).is_err());
        assert!(read_records(64, &[(0, &TIP[..74]), (1, &TIP[74..86])], false).is_err());
        // M0 displays immediately but M1 explicitly redisplays slot 1.
        // AVM decodes four pictures. Checking only M0 would miss the SEF.
        let sef = [&TIP[86..100], &[4, 0xb0, 0x20, 0xc8, 0x0c]].concat();
        let err = read_records(64, &[(0, key), (1, &sef)], false).unwrap_err();
        assert!(err.public_message().contains("immediate output"), "{err}");
        // The second TU is also a closed key with the same dimensions
        // but switches to a different sequence with two temporal layers.
        let err = read_records(64, &[(0, key), (1, &SCALED[..168])], false).unwrap_err();
        assert!(
            err.public_message().contains("stable configuration"),
            "{err}"
        );
        let msdo = include_bytes!("../../../../codec/av2/tests/data/avm-x-closed.obu");
        assert!(read_records(64, &[(0, &msdo[..89])], false).is_err());
        // Replace only the local LCR with M0 texture and M1 auxiliary.
        let mut lcr = [
            13, 0x40, 4, 0, 0x10, 3, 0x10, 0, 0x18, 0x10, 0x10, 0, 0x1c, 0x40,
        ];
        for role in [Alpha, Depth, Segmentation] {
            lcr[11] = role.as_u8() << 4;
            let body = [&key[..2], &lcr, &key[8..]].concat();
            assert!(read_records(64, &[(0, &body)], false).is_err());
        }
    }

    #[test]
    fn equal_picture_interval_uses_unrounded_clocks_and_wide_products() {
        let nz = |n| NonZeroU32::new(n).unwrap();
        let base = IvfTimeBase {
            numerator: nz(1),
            denominator: nz(30_000),
        };
        let timing = Av2TimingInfo {
            num_units_in_display_tick: nz(1001),
            time_scale: nz(60_000),
            num_ticks_per_picture_minus_1: Some(1),
        };
        validate_interval(base, 1001, timing).unwrap();
        assert!(validate_interval(base, 1000, timing).is_err());
        // Both intervals truncate to one second minus one ns. Their exact
        // rational forms still differ by one denominator unit.
        let large = IvfTimeBase {
            numerator: nz(1),
            denominator: NonZeroU32::MAX,
        };
        let timing = Av2TimingInfo {
            num_units_in_display_tick: nz(u32::MAX - 1),
            time_scale: NonZeroU32::MAX,
            num_ticks_per_picture_minus_1: Some(0),
        };
        let max = u64::from(u32::MAX);
        validate_interval(large, max - 1, timing).unwrap();
        assert!(validate_interval(large, max - 2, timing).is_err());
        assert!(
            validate_interval(
                IvfTimeBase {
                    numerator: NonZeroU32::MAX,
                    ..large
                },
                u64::MAX,
                timing
            )
            .is_err()
        );
    }

    #[test]
    fn every_pass_preserves_the_nonzero_origin_and_fractional_tick_phase() {
        use ivf_formats::IvfFrame;
        use wire_codec::WireEncode;

        let mut input = ByteReader::from_slice(include_bytes!(
            "../../../../codec/av2/tests/data/ten-bit.ivf"
        ));
        let mut header = IvfHeader::decode(&mut input).unwrap();
        header.timebase_numerator = 1001;
        header.timebase_denominator = 30_000;
        let mut record = IvfFrame::decode(&mut input).unwrap();
        record.timestamp = 2;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("one.ivf");
        std::fs::write(
            &path,
            [
                header.encode_to_vec().unwrap(),
                record.encode_to_vec().unwrap(),
            ]
            .concat(),
        )
        .unwrap();
        let mut source = IvfFile::open(path.to_str().unwrap()).unwrap();
        let playback = source
            .prepare_clock(
                true,
                IvfInput::File(NonZeroU64::MIN),
                &CancellationToken::new(),
            )
            .unwrap();
        let mut offset = 0;
        for (start, end) in [
            (66_733_333, 100_100_000),
            (100_100_000, 133_466_666),
            (133_466_666, 166_833_333),
        ] {
            let mut configured = false;
            let (span, count) = source
                .pass(offset, playback, &CancellationToken::new(), |frame| {
                    match frame {
                        MediaFrame::VideoConfig { timestamp_nano, .. } => {
                            assert_eq!(timestamp_nano, start);
                            configured = true;
                        }
                        MediaFrame::Video { frame_info, .. } => {
                            let t = frame_info.timestamp;
                            assert!(configured);
                            assert_eq!((t.dts(), t.pts()), (start, start));
                            assert_eq!(t.decode_duration_ns().unwrap().get(), end - start);
                        }
                        _ => panic!(),
                    }
                    Ok(true)
                })
                .unwrap()
                .unwrap();
            assert_eq!((span, count), (1, 1));
            offset += span;
        }
    }

    #[tokio::test]
    async fn cancellation_interrupts_preflight_full_queues_and_realtime_waits() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("slow.ivf");
        std::fs::write(
            &file,
            include_bytes!("../../../../codec/av2/tests/data/ten-bit.ivf"),
        )
        .unwrap();
        let open = |pace, stop| {
            spawn_ivf_source(
                file.to_str().unwrap().to_owned(),
                true,
                pace,
                IvfInput::File(NonZeroU64::new(3000).unwrap()),
                stop,
            )
        };
        let stop = CancellationToken::new();
        stop.cancel();
        assert!(matches!(
            open(PaceMode::Asap, stop).await,
            Err(ClientError::ClientUtils(
                client_utils::errors::ClientUtilsError::Cancelled
            ))
        ));
        for pace in [PaceMode::Asap, PaceMode::Realtime] {
            let mut source = open(pace, CancellationToken::new()).await.unwrap();
            assert!(matches!(
                source.rx.recv().await,
                Some(MediaFrame::VideoConfig { .. })
            ));
            assert!(matches!(
                source.rx.recv().await,
                Some(MediaFrame::Video { .. })
            ));
            timeout(Duration::from_secs(2), async {
                while source.rx.capacity() != 0 && pace == PaceMode::Asap {
                    tokio::task::yield_now().await;
                }
                source.stop.cancel();
                source.task.await.unwrap().unwrap();
            })
            .await
            .unwrap();
        }
    }
}
