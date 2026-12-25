//! Bind original source time to the actual decoded buffer. Never infer it
//! from output order or a timestamp the device decoder may have repaired.
use analyzer_core::FrameId;
use analyzer_playback::{
    ColorConversion,
    display::{BiPlanar420, DisplayBounds, DisplaySurface, PlaneFormat},
};
use gstreamer as gst;
use gstreamer_video::{self as video, prelude::*};

use super::{Failure, pipeline::Deadline};

pub(super) fn original_time(buffer: &gst::BufferRef, tag: &gst::CapsRef) -> Result<u64, Failure> {
    if buffer.flags().intersects(
        gst::BufferFlags::CORRUPTED | gst::BufferFlags::DECODE_ONLY | gst::BufferFlags::GAP,
    ) {
        return Err(Failure::Identity);
    }
    let mut tags = buffer
        .iter_meta::<gst::meta::ReferenceTimestampMeta>()
        .filter(|meta| meta.reference() == tag);
    let stamp = tags.next().ok_or(Failure::Identity)?.timestamp();
    if tags.next().is_some() {
        return Err(Failure::Identity);
    }
    Ok(stamp.nseconds())
}

pub(super) fn convert(
    sample: &gst::SampleRef,
    size: [u32; 2],
    output: PlaneFormat,
    id: FrameId,
    color: ColorConversion,
    bounds: DisplayBounds,
    limit: &mut Deadline<'_>,
) -> Result<DisplaySurface, Failure> {
    let buffer = sample.buffer().ok_or(Failure::Missing)?;
    let caps = sample.caps().ok_or(Failure::Missing)?;
    let info = video::VideoInfo::from_caps(caps).map_err(Failure::Mapping)?;
    let expected = match output {
        PlaneFormat::Nv12 => video::VideoFormat::Nv12,
        PlaneFormat::P010Le => video::VideoFormat::P01010le,
    };
    if !info.is_valid()
        || info.format() != expected
        || [info.width(), info.height()] != size
        || info.is_interlaced()
        || info.n_planes() != 2
        || buffer
            .meta::<video::VideoCropMeta>()
            .is_some_and(|m| m.rect() != (0, 0, size[0], size[1]))
    {
        return Err(Failure::Layout);
    }
    let mapped =
        video::VideoFrameRef::from_buffer_ref_readable(buffer, &info).map_err(Failure::Mapping)?;
    if mapped.is_interlaced()
        || mapped.is_onefield()
        || [mapped.width(), mapped.height()] != size
        || mapped.format() != expected
        || mapped.n_planes() != 2
    {
        return Err(Failure::Layout);
    }
    let plane = |index: u32| {
        let stride =
            usize::try_from(mapped.plane_stride()[index as usize]).map_err(|_| Failure::Layout)?;
        let data = mapped.plane_data(index).map_err(Failure::Mapping)?;
        Ok::<_, Failure>((data, stride))
    };
    let full = match info.colorimetry().range() {
        video::VideoColorRange::Range0_255 => Some(true),
        video::VideoColorRange::Range16_235 => Some(false),
        _ => None,
    };
    let frame = BiPlanar420::new(output, size, plane(0)?, plane(1)?)
        .ok_or(Failure::Layout)?
        .with_range(full);
    let mut stop = None;
    let image = frame.render(id, color, bounds, &mut || {
        stop = limit.check().err();
        stop.is_some()
    });
    image.ok_or_else(|| stop.unwrap_or(Failure::Layout))
}
