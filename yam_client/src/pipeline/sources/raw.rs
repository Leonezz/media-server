//! Local, explicitly timed elementary video. Validate the display permutation,
//! then exercise the actual destinations before opening any sink. Only the
//! decode-to-display index survives a pass. No picture payloads are spooled.
mod av2;
mod vvc;

use std::{
    fs::{self, File},
    io::{Read, Seek},
    num::NonZeroU128,
    time::SystemTime,
};

use bytes::{Buf, Bytes, BytesMut};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use media_core::MediaFrame;
use mp4_adapter::mux::VideoSourceClock;
use tokio_util::sync::CancellationToken;

use super::{
    Destination,
    av2::Outputs as Av2Outputs,
    invalid,
    pacing::{FileSummary, spawn_reader},
};
use crate::{
    cli::{FrameRate, PaceMode},
    errors::{ClientError, ClientResult},
    pipeline::{MediaSourceHandle, SingleTrack, join_result},
};

#[derive(Clone, Copy)]
enum Target {
    Av2(Av2Outputs),
    Vvc(vvc::Outputs),
}

#[derive(Clone, Copy)]
pub(super) struct Plan {
    rate: FrameRate,
    target: Target,
}

impl Plan {
    pub(super) fn vvc<'a>(
        rate: FrameRate,
        destinations: impl Iterator<Item = Destination<'a>>,
    ) -> ClientResult<Self> {
        Ok(Self {
            rate,
            target: Target::Vvc(vvc::Outputs::plan(destinations)?),
        })
    }

    pub(super) fn av2(rate: FrameRate, outputs: Av2Outputs) -> Self {
        Self {
            rate,
            target: Target::Av2(outputs),
        }
    }

    pub(super) async fn spawn(
        self,
        path: String,
        loop_input: bool,
        pace: PaceMode,
        cancel: CancellationToken,
    ) -> ClientResult<MediaSourceHandle> {
        let stop = cancel.clone();
        let input = path.clone();
        let mut file = join_result(
            tokio::task::spawn_blocking(move || {
                let mut file = Playback::open(self, &path, loop_input, &stop)?;
                match self.target {
                    Target::Av2(outputs) if outputs.needs_mux() => {
                        let mut check = outputs.preflight()?;
                        let count =
                            file.preflight(loop_input, &stop, |frame| check.check(frame))?;
                        check.finish(count)?;
                    }
                    Target::Vvc(outputs) if outputs.needs_mux() => {
                        let mut check = outputs.preflight()?;
                        file.preflight(loop_input, &stop, |frame| check.check(frame))?;
                    }
                    _ => {}
                }
                Ok(file)
            })
            .await,
        )?;
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let mut handle = spawn_reader(input, pace, cancel, 1, move |tx, stop| {
            let mut base = 0;
            while !stop.is_cancelled() {
                match file.replay(base, &stop, |frame| Ok(tx.blocking_send(frame).is_ok())) {
                    Err(ClientError::ClientUtils(
                        client_utils::errors::ClientUtilsError::Cancelled,
                    )) if stop.is_cancelled() => break,
                    Ok(true) if loop_input => {}
                    Ok(_) => break,
                    Err(e) => return Err(e),
                }
                base = base
                    .checked_add(file.display.len() as u128)
                    .ok_or_else(clock_error)?;
            }
            let (kind, codec) = match self.target {
                Target::Av2(_) => ("av2", VideoCodecCommon::AV2),
                Target::Vvc(_) => ("vvc", VideoCodecCommon::VVC),
            };
            Ok(FileSummary {
                kind,
                bytes_received: file.len as u64,
                detail: serde_json::json!({
                    "video_codec":codec.get_codec_name(),
                    "total_video_samples":file.display.len(),
                    "input_rate_numerator":self.rate.numerator.get(),
                    "input_rate_denominator":self.rate.denominator.get(),
                }),
            })
        });
        handle.capabilities.single_track = Some(SingleTrack::Video);
        Ok(handle)
    }
}

fn cancelled() -> ClientError {
    client_utils::errors::ClientUtilsError::Cancelled.into()
}
fn clock_error() -> ClientError {
    invalid("elementary video timestamp exceeds the media clock")
}
fn changed() -> ClientError {
    invalid("elementary video file changed during validation or playback")
}

struct Playback {
    file: File,
    len: usize,
    modified: Option<SystemTime>,
    plan: Plan,
    display: Vec<u32>,
    presentation_delay: usize,
    clock: VideoSourceClock,
}

impl Playback {
    fn open(
        plan: Plan,
        path: &str,
        loop_input: bool,
        stop: &CancellationToken,
    ) -> ClientResult<Self> {
        let required = || {
            invalid(
                "elementary video input requires a local regular file for validation and replay",
            )
        };
        if path == "-" || path.contains("://") || !fs::metadata(path)?.is_file() {
            return Err(required());
        }
        let mut file = File::open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(required());
        }
        let modified = metadata.modified().ok();
        let len = usize::try_from(metadata.len())
            .map_err(|_| invalid("elementary video file is too large"))?;
        let mut display = Vec::new();
        let mut pass = Pass::new(plan.rate, Mode::Index(&mut display));
        if !pass.read(&mut file, len, plan.target, stop)? {
            return Err(cancelled());
        }
        // H.222.0 §2.4.3.7 and H.266 §C.3.3. For an untimed VVC stream,
        // choose the smallest constant delay that places every DPB output
        // at or after CPB removal. Compute it in frames before rounding.
        // AV2 in ISOBMFF uses its own signed composition offsets.
        let presentation_delay = match plan.target {
            Target::Vvc(_) => display
                .iter()
                .enumerate()
                .map(|(i, rank)| i.saturating_sub(*rank as usize))
                .max()
                .unwrap_or(0),
            Target::Av2(_) => 0,
        };
        let repeat = loop_input
            .then(|| NonZeroU128::new(display.len() as u128))
            .flatten();
        let clock = VideoSourceClock::new(plan.rate.denominator, plan.rate.numerator, 0, repeat)?;
        // Even a stats-only sink must not receive a partial zero-step clock.
        clock.nanosecond_interval(0, 1)?;
        let end = (display.len() + presentation_delay) as u128;
        clock.nanosecond_interval(end - 1, end)?;
        let file = Self {
            file,
            len,
            modified,
            plan,
            display,
            presentation_delay,
            clock,
        };
        file.check()?;
        Ok(file)
    }

    fn check(&self) -> ClientResult<()> {
        let metadata = self.file.metadata()?;
        if metadata.len() != self.len as u64 || metadata.modified().ok() != self.modified {
            return Err(changed());
        }
        Ok(())
    }

    fn preflight(
        &mut self,
        loop_input: bool,
        stop: &CancellationToken,
        mut check: impl FnMut(&MediaFrame) -> ClientResult<()>,
    ) -> ClientResult<u64> {
        // Include the transition back to the first random access point.
        let passes = if loop_input { 2 } else { 1 };
        for n in 0..passes {
            if !self.replay(n * self.display.len() as u128, stop, |frame| {
                check(&frame)?;
                Ok(true)
            })? {
                return Err(cancelled());
            }
        }
        Ok(passes as u64 * self.display.len() as u64)
    }

    fn replay(
        &mut self,
        base: u128,
        stop: &CancellationToken,
        mut emit: impl FnMut(MediaFrame) -> ClientResult<bool>,
    ) -> ClientResult<bool> {
        self.check()?;
        self.file.rewind()?;
        let mut pass = Pass::new(
            self.plan.rate,
            Mode::Replay {
                display: &self.display,
                presentation_delay: self.presentation_delay,
                base,
                clock: &self.clock,
                ticks: matches!(self.plan.target,Target::Av2(o) if o.needs_mux())
                    || matches!(self.plan.target,Target::Vvc(o) if o.needs_mux()),
                emit: &mut emit,
            },
        );
        let complete = pass.read(&mut self.file, self.len, self.plan.target, stop)?;
        self.check()?;
        Ok(complete)
    }
}

// One 32-bit display position per unit, capped at 64 MiB.
const MAX_UNITS: usize = (64 * 1024 * 1024) / size_of::<u32>();
const PENDING: u32 = u32::MAX;

enum Mode<'a> {
    Index(&'a mut Vec<u32>),
    Replay {
        display: &'a [u32],
        presentation_delay: usize,
        base: u128,
        clock: &'a VideoSourceClock,
        ticks: bool,
        emit: &'a mut dyn FnMut(MediaFrame) -> ClientResult<bool>,
    },
}

struct Pass<'a> {
    mode: Mode<'a>,
    rate: FrameRate,
    next: usize,
    shown: u32,
}
impl<'a> Pass<'a> {
    fn new(rate: FrameRate, mode: Mode<'a>) -> Self {
        Self {
            mode,
            rate,
            next: 0,
            shown: 0,
        }
    }
    fn index(&self) -> usize {
        self.next
    }
    fn rate(&self) -> FrameRate {
        self.rate
    }

    fn read(
        &mut self,
        file: &mut File,
        len: usize,
        target: Target,
        stop: &CancellationToken,
    ) -> ClientResult<bool> {
        let mut input = Input {
            file,
            stop,
            len,
            offset: 0,
            buf: BytesMut::new(),
        };
        let complete = match target {
            Target::Av2(_) => av2::read(&mut input, self)?,
            Target::Vvc(_) => vvc::read(&mut input, self)?,
        };
        if !complete {
            return Ok(false);
        }
        if self.next == 0 || self.shown as usize != self.next {
            return Err(invalid(
                "elementary video requires exactly one display time per access or temporal unit",
            ));
        }
        if input.offset != len
            || matches!(self.mode,Mode::Replay{display,..} if display.len()!=self.next)
        {
            return Err(changed());
        }
        Ok(true)
    }

    fn submit(
        &mut self,
        payload: VideoFrameUnit,
        config: Option<VideoConfig>,
    ) -> ClientResult<bool> {
        let index = self.next;
        self.next += 1;
        match &mut self.mode {
            Mode::Index(display) => {
                if index >= MAX_UNITS {
                    return Err(invalid("elementary video display index exceeds 64 MiB"));
                }
                display.push(PENDING);
            }
            Mode::Replay {
                display,
                presentation_delay,
                base,
                clock,
                ticks,
                emit,
            } => {
                let pts = *display.get(index).ok_or_else(changed)?;
                let at = |position: usize| {
                    let start = base.checked_add(position as u128).ok_or_else(clock_error)?;
                    let end = start.checked_add(1).ok_or_else(clock_error)?;
                    Ok::<_, ClientError>(if *ticks {
                        clock.interval(start, end)?
                    } else {
                        clock.nanosecond_interval(start, end)?
                    })
                };
                let (dts, duration) = at(index)?;
                let (pts, _) = at(pts as usize + *presentation_delay)?;
                if let Some(config) = config
                    && !emit(MediaFrame::VideoConfig {
                        timestamp_nano: dts,
                        config: Box::new(config),
                        layer_id: None,
                    })?
                {
                    return Ok(false);
                }
                let kind = if payload.is_random_access() {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                };
                return emit(MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        payload.codec_id(),
                        kind,
                        MediaFrameTimestamp::new(pts, dts).with_decode_duration_ns(Some(duration)),
                    ),
                    payload,
                });
            }
        }
        Ok(true)
    }

    fn display(&mut self, index: usize) -> ClientResult<()> {
        match &mut self.mode {
            Mode::Index(display) => {
                let entry = display
                    .get_mut(index)
                    .filter(|v| **v == PENDING)
                    .ok_or_else(|| {
                        invalid("elementary video has a duplicate or missing display source")
                    })?;
                *entry = self.shown;
            }
            Mode::Replay { display, .. } => {
                if display.get(index) != Some(&self.shown) {
                    return Err(changed());
                }
            }
        }
        self.shown += 1;
        Ok(())
    }
}

struct Input<'a> {
    file: &'a mut File,
    stop: &'a CancellationToken,
    len: usize,
    offset: usize,
    buf: BytesMut,
}
impl Input<'_> {
    fn next_record(
        &mut self,
        limit: usize,
        mut peek: impl FnMut(&[u8], bool) -> ClientResult<Option<usize>>,
    ) -> ClientResult<Option<(usize, Bytes)>> {
        const CHUNK: usize = 64 * 1024;
        loop {
            if self.stop.is_cancelled() {
                return Err(cancelled());
            }
            let remaining = self.len - self.offset;
            if remaining == 0 {
                return Ok(None);
            }
            let eof = self.buf.len() == remaining;
            if !self.buf.is_empty()
                && let Some(size) = peek(&self.buf, eof)?
            {
                if size == 0 || size > limit {
                    return Err(invalid("invalid elementary video record length"));
                }
                if size <= self.buf.len() {
                    let offset = self.offset;
                    let packet = Bytes::copy_from_slice(&self.buf[..size]);
                    self.buf.advance(size);
                    self.offset += size;
                    return Ok(Some((offset, packet)));
                }
            }
            if eof {
                return Err(invalid("truncated elementary video record"));
            }
            // Annex B may need to see the next 4-byte start code.
            let old = self.buf.len();
            let end = remaining.min(limit + 4).min(old + CHUNK);
            if end == old {
                return Err(invalid("elementary video record exceeds the unit budget"));
            }
            self.buf.resize(end, 0);
            self.file.read_exact(&mut self.buf[old..])?;
        }
    }
}
