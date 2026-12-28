//! One hardware-only decoder, with no autoplugging or implicit conversion.
//! Drain before publishing any output. Only the copied BGRA images survive.
use std::time::Instant;

use analyzer_display_source::{FrameProfile, MAX_REPLAY_BYTES, REPLAY_TIMEOUT};
use analyzer_playback::{
    MAX_ANALYSIS_RECORDS,
    display::{DisplayBounds, PlaneFormat},
};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::{AppSink, AppSrc};
use yams_diagnostics::{Diagnostic, log_failure};

use super::{
    DisplayResult, Failure, Images, output,
    window::{Batch, Input, NalFormat, Unit},
};

const POLL: gst::ClockTime = gst::ClockTime::from_mseconds(5);

fn nal_factory(os: &str, codec: NalFormat, output: PlaneFormat) -> Option<&'static str> {
    use NalFormat::*;
    // NVDEC preserves these additional surfaces on verified hardware.
    if !matches!(output, PlaneFormat::Nv12 | PlaneFormat::P010Le) {
        return matches!((os, codec), ("windows", Hvc1 | Hev1)).then_some("nvh265dec");
    }
    Some(match (os, codec) {
        ("linux", Avc | Avc3) => "vah264dec",
        ("linux", Hvc1 | Hev1) => "vah265dec",
        ("windows", Avc | Avc3) => "d3d11h264dec",
        ("windows", Hvc1 | Hev1) => "d3d11h265dec",
        // Used by opt-in tests only. The macOS desktop uses VideoToolbox.
        ("macos", _) => "vtdec_hw",
        _ => return None,
    })
}

fn frame_factory(os: &str, profile: FrameProfile) -> Option<&'static str> {
    use FrameProfile::*;
    Some(match (os, profile) {
        ("linux", Vp8) => "vavp8dec",
        ("linux", Vp9Profile0 | Vp9Profile2Ten) => "vavp9dec",
        ("linux", Av1Main8 | Av1Main10) => "vaav1dec",
        ("windows", Vp8) => "nvvp8dec",
        ("windows", Vp9Profile2Twelve) => "nvvp9dec",
        ("windows", Vp9Profile0 | Vp9Profile2Ten) => "d3d11vp9dec",
        ("windows", Av1Main8 | Av1Main10) => "d3d11av1dec",
        _ => return None,
    })
}

pub(super) fn factory(input: &Input) -> Option<&'static str> {
    let os = std::env::consts::OS;
    match input {
        Input::Nalu(format, shape) => {
            let output = input.output()?;
            if !super::caps::matches_output(shape.profile, output) {
                return None;
            }
            nal_factory(os, *format, output)
        }
        Input::Frame(shape) => frame_factory(os, shape.profile),
    }
}

struct Pipeline {
    pipeline: gst::Pipeline,
    src: AppSrc,
    sink: AppSink,
    tag: gst::Caps,
    bus: gst::Bus,
}

/// AppSink can become empty before a streaming thread posts its error.
/// Conversely, wait_on_eos(false) lets bus EOS precede the last pull.
#[derive(Debug, Default)]
struct Drain {
    bus_eos: bool,
}

impl Drain {
    fn complete(&mut self, bus: &gst::Bus, sink_ended: bool) -> Result<bool, Failure> {
        let terminal = &[gst::MessageType::Error, gst::MessageType::Eos];
        let mut next = if sink_ended && !self.bus_eos {
            bus.timed_pop_filtered(POLL, terminal)
        } else {
            bus.pop_filtered(terminal)
        };
        while let Some(message) = next {
            match message.view() {
                gst::MessageView::Error(error) => return Err(Failure::Decode(error.error())),
                gst::MessageView::Eos(_) => self.bus_eos = true,
                _ => unreachable!("only terminal messages are selected"),
            }
            next = bus.pop_filtered(terminal);
        }
        Ok(self.bus_eos && sink_ended)
    }
}

// A downstream decoder can post its error before appsrc reports a
// flushing or negotiation failure on an unrelated, later sample.
fn feed_error(bus: &gst::Bus, fallback: Failure) -> Failure {
    if let Some(message) = bus.pop_filtered(&[gst::MessageType::Error])
        && let gst::MessageView::Error(error) = message.view()
    {
        return Failure::Decode(error.error());
    }
    fallback
}

impl Pipeline {
    fn new(batch: &Batch, name: &str) -> Result<Self, Failure> {
        gst::init().map_err(Failure::Init)?;
        let decoder = gst::ElementFactory::make(name)
            .build()
            .map_err(Failure::Factory)?;
        let caps = super::caps::input(batch);
        let input = decoder.static_pad("sink").ok_or(Failure::Missing)?;
        if !input.query_accept_caps(&caps) {
            return Err(Failure::InputCaps);
        }
        let raw = gst::Caps::builder("video/x-raw")
            .field(
                "format",
                output::pixel_format(batch.output).to_str().as_str(),
            )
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

    fn push(&self, unit: Unit) -> Result<(), Failure> {
        // GStreamer retains the bounded Bytes owner even if rendering is cancelled.
        let mut buffer = gst::Buffer::from_slice(unit.sample.bytes);
        let b = buffer.get_mut().ok_or(Failure::Missing)?;
        let pts = unit.pts.map(gst::ClockTime::from_nseconds);
        b.set_pts(pts);
        b.set_dts(unit.dts.map(gst::ClockTime::from_nseconds));
        if !unit.key {
            b.set_flags(gst::BufferFlags::DELTA_UNIT);
        }
        // GstVideoDecoder can repair decreasing timestamps during drain.
        // Preserve the original presentation clock separately from buffer PTS.
        if let Some(pts) = pts {
            gst::meta::ReferenceTimestampMeta::add(b, &self.tag, pts, None);
        }
        self.src.push_buffer(buffer).map_err(Failure::Push)?;
        Ok(())
    }

    fn run(
        &self,
        batch: Batch,
        bounds: DisplayBounds,
        limit: &mut Deadline<'_>,
    ) -> Result<Images, Failure> {
        limit.check()?;
        self.pipeline
            .set_state(gst::State::Playing)
            .map_err(Failure::Start)?;
        let layout = output::Layout::for_batch(&batch);
        let mut pending = batch.timeline;
        for unit in batch.units {
            limit.check()?;
            let id = unit.sample.id;
            self.push(unit)
                .map_err(|e| feed_error(&self.bus, e.on_sample(id, "gstreamer.push")))?;
        }
        self.src
            .end_of_stream()
            .map_err(|e| feed_error(&self.bus, Failure::Push(e)))?;
        let mut images = Images::new();
        let mut drain = Drain::default();
        loop {
            limit.check()?;
            let sample = self.sink.try_pull_sample(POLL);
            if drain.complete(&self.bus, sample.is_none() && self.sink.is_eos())? {
                pending.complete()?;
                return Ok(images);
            }
            if let Some(sample) = sample {
                let buffer = sample.buffer().ok_or(Failure::Missing)?;
                let picture = pending.take(output::original_time(buffer, &self.tag)?)?;
                if let Some(color) = picture.color {
                    let frame =
                        match output::convert(&sample, layout, picture.id, color, bounds, limit) {
                            Ok(frame) => DisplayResult::Rendered(frame),
                            Err(error @ Failure::UnverifiedLuma) => {
                                // A full-range black picture is indistinguishable
                                // from a failed VA readback. Omit only this image
                                // and still require exact identities through EOS.
                                log_failure!(
                                    DEBUG,
                                    "analyzer.display.gstreamer",
                                    &error,
                                    error.diagnostic_or("video.gstreamer.unverified_luma"),
                                    "Skipping unverifiable VA picture",
                                    record = picture.id.0
                                );
                                DisplayResult::NativeFallback
                            }
                            Err(error) => {
                                return Err(error.on_sample(picture.id, "gstreamer.convert"));
                            }
                        };
                    images.insert(picture.id, frame);
                }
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
    batch: Batch,
    bounds: DisplayBounds,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Images, Failure> {
    let mut deadline = Deadline::start(cancelled);
    deadline.check()?;
    let name = factory(&batch.input).ok_or(Failure::UnsupportedProfile)?;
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
                NalFormat::Avc,
                ("video/x-h264", "avc"),
                "vah264dec",
                "d3d11h264dec",
            ),
            (
                NalFormat::Avc3,
                ("video/x-h264", "avc3"),
                "vah264dec",
                "d3d11h264dec",
            ),
            (
                NalFormat::Hvc1,
                ("video/x-h265", "hvc1"),
                "vah265dec",
                "d3d11h265dec",
            ),
            (
                NalFormat::Hev1,
                ("video/x-h265", "hev1"),
                "vah265dec",
                "d3d11h265dec",
            ),
        ] {
            assert_eq!(codec.stream(), stream);
            for output in [PlaneFormat::Nv12, PlaneFormat::P010Le] {
                assert_eq!(nal_factory("linux", codec, output), Some(linux));
                assert_eq!(nal_factory("windows", codec, output), Some(windows));
                assert_eq!(nal_factory("macos", codec, output), Some("vtdec_hw"));
                assert_eq!(nal_factory("other", codec, output), None);
            }
            let expected =
                matches!(codec, NalFormat::Hvc1 | NalFormat::Hev1).then_some("nvh265dec");
            for output in [
                PlaneFormat::P012Le,
                PlaneFormat::Y444,
                PlaneFormat::Y444TenLe,
                PlaneFormat::Y444TwelveLe,
            ] {
                assert_eq!(nal_factory("windows", codec, output), expected);
                assert_eq!(nal_factory("linux", codec, output), None);
                assert_eq!(nal_factory("macos", codec, output), None);
            }
        }
    }

    #[test]
    fn framed_profiles_only_select_explicit_platform_decoders() {
        use FrameProfile::*;
        assert_eq!(
            frame_factory("windows", Vp9Profile2Twelve),
            Some("nvvp9dec")
        );
        assert_eq!(frame_factory("linux", Vp9Profile2Twelve), None);
        for (profile, linux, windows) in [
            (Vp8, "vavp8dec", "nvvp8dec"),
            (Vp9Profile0, "vavp9dec", "d3d11vp9dec"),
            (Vp9Profile2Ten, "vavp9dec", "d3d11vp9dec"),
            (Av1Main8, "vaav1dec", "d3d11av1dec"),
            (Av1Main10, "vaav1dec", "d3d11av1dec"),
        ] {
            assert_eq!(frame_factory("linux", profile), Some(linux));
            assert_eq!(frame_factory("windows", profile), Some(windows));
            assert_eq!(frame_factory("macos", profile), None);
            assert_eq!(frame_factory("other", profile), None);
        }
    }

    #[test]
    fn unsupported_profiles_fail_before_plugin_startup() {
        use analyzer_display_source::H26xProfile;
        use analyzer_inputs::Inputs;
        use codec_hevc::ptl::{HevcConstraintFlags, HevcProfileIdc, HevcProfileTierLevel};

        let data = include_bytes!("../../display-source/tests/support/hlg-main10.mp4").as_slice();
        let session = Inputs::from_bytes("main10.mp4", data.into(), None).unwrap();
        let id = FrameId(1);
        let request = Request::new(&session, id).unwrap();
        for (depth, flags, compat) in [
            (8, 0x9988_0000_0000, 0x0800_0000), // Main 12 tools, 8-bit samples
            (10, 0x9988_0000_0000, 0x0800_0000),
            (12, 0x9988_0000_0000, 0x2800_0000), // contradicts Main 10 compatibility
            (12, 0x99a8_0000_0000, 0x0800_0000), // Main 12 Intra
            (12, 0x9808_0000_0000, 0x0800_0000), // Main 4:4:4 12
            (12, 0x9980_0000_0000, 0x0800_0000), // reserved constraints
        ] {
            let mut batch = Batch::prepare(&session, &request, id, &mut || false).unwrap();
            let Input::Nalu(_, shape) = &mut batch.input else {
                unreachable!()
            };
            shape.depth = depth;
            shape.profile = H26xProfile::Hevc(HevcProfileTierLevel {
                general_profile_idc: HevcProfileIdc::FormatRangeExtensions,
                general_profile_compatibility_flags: compat,
                general_constraint_indicator_flags: HevcConstraintFlags::from_u48(flags),
                ..Default::default()
            });
            batch.output = batch.input.output().unwrap();
            let Err(failure @ Failure::UnsupportedProfile) =
                decode(batch, DisplayBounds::new(96, 54), &mut || false)
            else {
                panic!("unexpected decoder for {depth} bits, {flags:x}, {compat:x}")
            };
            assert_eq!(
                failure.diagnostic().unwrap().code(),
                "video.gstreamer.unsupported_profile"
            );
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
    fn drain_requires_both_ends_and_reports_late_errors_without_plugin_text() {
        use yams_diagnostics::DiagnosticReport;
        gst::init().unwrap();
        let bus = gst::Bus::new();
        let mut drain = Drain::default();
        assert!(!drain.complete(&bus, true).unwrap());
        bus.post(gst::message::Error::new(
            gst::StreamError::Decode,
            "PRIVATE media path",
        ))
        .unwrap();
        let failure = drain.complete(&bus, true).unwrap_err();
        assert!(matches!(failure, Failure::Decode(_)));
        let report =
            DiagnosticReport::capture(&failure).with_fallback(failure.diagnostic().unwrap());
        assert_eq!(report.code(), "video.gstreamer.decode");
        assert!(report.to_string().contains("domain=stream"));
        assert!(!report.to_string().contains("PRIVATE"));
        assert!(
            yams_diagnostics::find_source::<gst::glib::Error>(&failure)
                .unwrap()
                .matches(gst::StreamError::Decode)
        );

        let mut drain = Drain::default();
        bus.post(gst::message::Eos::new()).unwrap();
        assert!(!drain.complete(&bus, false).unwrap());
        assert!(drain.complete(&bus, true).unwrap());
    }

    #[test]
    fn downstream_error_precedes_secondary_feed_failure() {
        gst::init().unwrap();
        let bus = gst::Bus::new();
        let feed = || Failure::Push(gst::FlowError::Flushing);
        assert!(matches!(
            feed_error(&bus, feed()),
            Failure::Push(gst::FlowError::Flushing)
        ));
        bus.post(gst::message::Error::new(
            gst::StreamError::Decode,
            "PRIVATE input",
        ))
        .unwrap();
        let failure = feed_error(&bus, feed().on_sample(FrameId(7), "gstreamer.push"));
        assert!(
            matches!(failure, Failure::Decode(error) if error.matches(gst::StreamError::Decode))
        );
    }

    #[test]
    fn sample_failure_keeps_the_physical_record_and_cancellation_stays_silent() {
        let id = FrameId(12);
        let failure = Failure::Push(gst::FlowError::NotNegotiated).on_sample(id, "gstreamer.push");
        let report = yams_diagnostics::DiagnosticReport::capture(&failure);
        assert_eq!(report.code(), "video.gstreamer.push");
        assert_eq!(report.frames()[0].operation(), "gstreamer.push");
        assert!(report.to_string().contains("failed_record=12"));
        assert!(matches!(
            yams_diagnostics::find_source::<gst::FlowError>(&failure),
            Some(gst::FlowError::NotNegotiated)
        ));
        assert!(matches!(
            Failure::Cancelled.on_sample(id, "gstreamer.convert"),
            Failure::Cancelled
        ));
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
