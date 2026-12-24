//! One hardware-only decoder, with no autoplugging or implicit conversion.
//! Drain before publishing any output. Only the copied BGRA images survive.
use std::time::Instant;

use analyzer_display_source::{MAX_REPLAY_BYTES, REPLAY_TIMEOUT};
use analyzer_playback::{
    MAX_ANALYSIS_RECORDS,
    display::{DisplayBounds, PlaneFormat},
};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::{AppSink, AppSrc};
use yams_diagnostics::{Diagnostic, log_failure};

use super::{
    Failure, Images, output,
    window::{Batch, Codec, Unit},
};

const POLL: gst::ClockTime = gst::ClockTime::from_mseconds(5);

fn factory(os: &str, codec: Codec) -> Option<&'static str> {
    Some(match (os, codec) {
        ("linux", Codec::Avc | Codec::Avc3) => "vah264dec",
        ("linux", Codec::Hvc1 | Codec::Hev1) => "vah265dec",
        ("windows", Codec::Avc | Codec::Avc3) => "d3d11h264dec",
        ("windows", Codec::Hvc1 | Codec::Hev1) => "d3d11h265dec",
        // Used by the opt-in device tests. The macOS desktop installs
        // VideoToolbox directly and never links this plugin.
        ("macos", _) => "vtdec_hw",
        _ => return None,
    })
}

struct Pipeline {
    pipeline: gst::Pipeline,
    src: AppSrc,
    sink: AppSink,
    tag: gst::Caps,
    bus: gst::Bus,
}

impl Pipeline {
    fn new(batch: &Batch<'_>, name: &str) -> Result<Self, Failure> {
        gst::init().map_err(Failure::Init)?;
        let decoder = gst::ElementFactory::make(name)
            .build()
            .map_err(Failure::Factory)?;
        let caps = super::caps::input(batch);
        let pixel = match batch.output {
            PlaneFormat::Nv12 => "NV12",
            PlaneFormat::P010Le => "P010_10LE",
        };
        let raw = gst::Caps::builder("video/x-raw")
            .field("format", pixel)
            .build();
        // The planner bounds every complete batch. Nonblocking pushes keep
        // cancellation responsive even when the sink queue is full.
        let src = AppSrc::builder()
            .caps(&caps)
            .format(gst::Format::Time)
            .block(false)
            .max_buffers(MAX_ANALYSIS_RECORDS as u64)
            .max_bytes(MAX_REPLAY_BYTES as u64)
            .build();
        let sink = AppSink::builder()
            .caps(&raw)
            .sync(false)
            .enable_last_sample(false)
            .wait_on_eos(false)
            .max_buffers(2)
            .build();
        let pipeline = gst::Pipeline::new();
        let elements = [src.upcast_ref(), &decoder, sink.upcast_ref()];
        pipeline.add_many(elements).map_err(Failure::Link)?;
        gst::Element::link_many(elements).map_err(Failure::Link)?;
        let bus = pipeline.bus().ok_or(Failure::Missing)?;
        let tag = gst::Caps::builder("timestamp/x-original-pts").build();
        Ok(Self {
            pipeline,
            src,
            sink,
            tag,
            bus,
        })
    }

    fn push(&self, unit: Unit<'_>) -> Result<(), Failure> {
        // The driver can keep the input beyond push_buffer. Do not borrow
        // the source mapping, even if the eventual render is cancelled.
        let mut buffer = gst::Buffer::from_slice(unit.bytes.to_vec());
        let b = buffer.get_mut().ok_or(Failure::Missing)?;
        let pts = gst::ClockTime::from_nseconds(unit.pts);
        b.set_pts(pts);
        b.set_dts(unit.dts.map(gst::ClockTime::from_nseconds));
        if !unit.key {
            b.set_flags(gst::BufferFlags::DELTA_UNIT);
        }
        // GstVideoDecoder can repair decreasing timestamps during drain.
        // Preserve the original presentation clock separately from buffer PTS.
        gst::meta::ReferenceTimestampMeta::add(b, &self.tag, pts, None);
        self.src.push_buffer(buffer).map_err(Failure::Push)?;
        Ok(())
    }

    fn run(
        &self,
        batch: Batch<'_>,
        bounds: DisplayBounds,
        limit: &mut Deadline<'_>,
    ) -> Result<Images, Failure> {
        limit.check()?;
        self.pipeline
            .set_state(gst::State::Playing)
            .map_err(Failure::Start)?;
        let mut pending = batch.timeline;
        for unit in batch.units {
            limit.check()?;
            self.push(unit)?;
        }
        self.src.end_of_stream().map_err(Failure::Push)?;
        let mut images = Images::new();
        loop {
            limit.check()?;
            if let Some(msg) = self.bus.pop_filtered(&[gst::MessageType::Error])
                && let gst::MessageView::Error(error) = msg.view()
            {
                return Err(Failure::Decode(error.error()));
            }
            if let Some(sample) = self.sink.try_pull_sample(POLL) {
                let buffer = sample.buffer().ok_or(Failure::Missing)?;
                let picture = pending.take(output::original_time(buffer, &self.tag)?)?;
                if let Some(color) = picture.color {
                    let frame = output::convert(
                        &sample,
                        batch.source.size,
                        batch.output,
                        picture.id,
                        color,
                        bounds,
                        limit,
                    )?;
                    images.insert(picture.id, frame);
                }
            } else if self.sink.is_eos() {
                pending.complete()?;
                return Ok(images);
            }
        }
    }
}

pub(super) struct Deadline<'a> {
    cancelled: &'a mut dyn FnMut() -> bool,
    until: Instant,
}

impl<'a> Deadline<'a> {
    pub(super) fn start(cancelled: &'a mut dyn FnMut() -> bool) -> Self {
        Self {
            cancelled,
            until: Instant::now() + REPLAY_TIMEOUT,
        }
    }

    pub fn check(&mut self) -> Result<(), Failure> {
        if (self.cancelled)() {
            Err(Failure::Cancelled)
        } else if Instant::now() >= self.until {
            Err(Failure::Timeout)
        } else {
            Ok(())
        }
    }
}

pub(super) fn decode(
    batch: Batch<'_>,
    bounds: DisplayBounds,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Images, Failure> {
    let mut deadline = Deadline::start(cancelled);
    deadline.check()?;
    let name = factory(std::env::consts::OS, batch.codec).ok_or(Failure::Missing)?;
    let pipeline = Pipeline::new(&batch, name)?;
    let result = pipeline.run(batch, bounds, &mut deadline);
    if let Err(source) = pipeline.pipeline.set_state(gst::State::Null) {
        let cleanup = Failure::Stop(source);
        if result.is_ok() {
            return Err(cleanup);
        }
        log_failure!(
            WARN,
            "analyzer.display.gstreamer.stop",
            &cleanup,
            cleanup.diagnostic_or("video.gstreamer.stop"),
            "Hardware display cleanup failed"
        );
    }
    let images = result?;
    deadline.check()?;
    Ok(images)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::clip;
    use analyzer_core::FrameId;
    use analyzer_display_source::Request;

    #[test]
    fn each_platform_selects_a_hardware_factory_without_autoplugging() {
        for (codec, stream, linux, windows) in [
            (
                Codec::Avc,
                ("video/x-h264", "avc"),
                "vah264dec",
                "d3d11h264dec",
            ),
            (
                Codec::Avc3,
                ("video/x-h264", "avc3"),
                "vah264dec",
                "d3d11h264dec",
            ),
            (
                Codec::Hvc1,
                ("video/x-h265", "hvc1"),
                "vah265dec",
                "d3d11h265dec",
            ),
            (
                Codec::Hev1,
                ("video/x-h265", "hev1"),
                "vah265dec",
                "d3d11h265dec",
            ),
        ] {
            assert_eq!(codec.stream(), stream);
            assert_eq!(factory("linux", codec), Some(linux));
            assert_eq!(factory("windows", codec), Some(windows));
            assert_eq!(factory("macos", codec), Some("vtdec_hw"));
            assert_eq!(factory("other", codec), None);
        }
    }

    #[test]
    fn missing_device_plugin_is_a_typed_error_before_startup() {
        let session = clip();
        let target = FrameId(1);
        let request = Request::new(&session, target).unwrap();
        let batch = Batch::prepare(&session, &request, target, &mut || false).unwrap();
        let Err(failure @ Failure::Factory(_)) = Pipeline::new(&batch, "yams-missing-hw-decoder")
        else {
            panic!("expected a missing decoder")
        };
        assert!(std::error::Error::source(&failure).is_some());
        assert!(failure.diagnostic().is_some());
    }

    #[test]
    fn deadline_and_cancellation_have_distinct_outcomes() {
        let mut expired = Deadline {
            cancelled: &mut || false,
            until: Instant::now(),
        };
        assert!(matches!(expired.check(), Err(Failure::Timeout)));
        let mut stopped = Deadline {
            cancelled: &mut || true,
            until: Instant::now(),
        };
        assert!(matches!(stopped.check(), Err(Failure::Cancelled)));
    }
}
