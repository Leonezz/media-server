//! Bind original source time to the actual decoded buffer. Never infer it
//! from output order or a timestamp the device decoder may have repaired.
use analyzer_core::FrameId;
use analyzer_display_source::FrameScan;
use analyzer_playback::{
    ColorConversion,
    display::{DisplayBounds, DisplaySurface, MappedYuv, PlaneFormat},
};
use gstreamer as gst;
use gstreamer_video::{self as video, prelude::*};

use super::{
    Failure,
    pipeline::Deadline,
    window::{Batch, Input},
};

pub(super) fn pixel_format(format: PlaneFormat) -> video::VideoFormat {
    match format {
        PlaneFormat::Nv12 => video::VideoFormat::Nv12,
        PlaneFormat::P010Le => video::VideoFormat::P01010le,
        PlaneFormat::P012Le => video::VideoFormat::P012Le,
        PlaneFormat::Y444 => video::VideoFormat::Y444,
        PlaneFormat::Y444TenLe | PlaneFormat::Y444TwelveLe => video::VideoFormat::Y44416le,
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Layout {
    pub size: [u32; 2],
    pub format: PlaneFormat,
    pub scan: FrameScan,
}

impl Layout {
    pub fn for_batch(batch: &Batch) -> Self {
        Self {
            size: batch.input.size(),
            format: batch.output,
            scan: match &batch.input {
                Input::Nalu(_, shape) => shape.scan,
                Input::Frame(_) => FrameScan::Progressive,
            },
        }
    }
}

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

// VA can expose a zero-filled luma plane alongside valid chroma without
// a corruption flag. Only inspect visible bytes, not driver padding.
fn empty_luma(
    data: &[u8],
    stride: usize,
    [width, height]: [u32; 2],
    format: PlaneFormat,
    limit: &mut Deadline<'_>,
) -> Result<bool, Failure> {
    let width = (width as usize)
        .checked_mul(format.bytes_per_code())
        .ok_or(Failure::Layout)?;
    if stride < width || width == 0 || height == 0 {
        return Err(Failure::Layout);
    }
    for row in 0..height as usize {
        limit.check()?;
        let offset = row.checked_mul(stride).ok_or(Failure::Layout)?;
        let pixels = data
            .get(offset..)
            .and_then(|bytes| bytes.get(..width))
            .ok_or(Failure::Layout)?;
        let nonzero = if format.bytes_per_code() == 1 {
            pixels.iter().any(|&x| x != 0)
        } else {
            pixels
                .as_chunks::<2>()
                .0
                .iter()
                .any(|&code| u16::from_le_bytes(code) >> format.padding_bits() != 0)
        };
        if nonzero {
            return Ok(false);
        }
    }
    Ok(true)
}

#[test]
fn va_readback_checks_visible_rows_not_stride_padding() {
    for (format, row) in [
        (PlaneFormat::Nv12, 2),
        (PlaneFormat::P010Le, 4),
        (PlaneFormat::P012Le, 4),
        (PlaneFormat::Y444, 2),
        (PlaneFormat::Y444TenLe, 4),
        (PlaneFormat::Y444TwelveLe, 4),
    ] {
        let size = [2, 2];
        let mut cancelled = || false;
        let mut limit = Deadline::start(&mut cancelled);
        let stride = row + 2;
        let mut data = vec![0; stride + row];
        data[row] = 1;
        assert!(empty_luma(&data, stride, size, format, &mut limit).unwrap());
        assert!(empty_luma(&data[..data.len() - 1], stride, size, format, &mut limit).is_err());
        assert!(empty_luma(&data, row - 1, size, format, &mut limit).is_err());
        if format.bytes_per_code() == 2 {
            data[0] = (1 << format.padding_bits()) - 1;
            assert!(empty_luma(&data, stride, size, format, &mut limit).unwrap());
            data[0] = 1 << format.padding_bits();
            assert!(!empty_luma(&data, stride, size, format, &mut limit).unwrap());
            data[0] = 0;
        }
        *data.last_mut().unwrap() = 0x10;
        assert!(!empty_luma(&data, stride, size, format, &mut limit).unwrap());
    }
}

pub(super) fn convert(
    sample: &gst::SampleRef,
    layout: Layout,
    id: FrameId,
    color: ColorConversion,
    bounds: DisplayBounds,
    limit: &mut Deadline<'_>,
) -> Result<DisplaySurface, Failure> {
    let buffer = sample.buffer().ok_or(Failure::Missing)?;
    let caps = sample.caps().ok_or(Failure::Missing)?;
    let info = video::VideoInfo::from_caps(caps).map_err(Failure::Mapping)?;
    let Layout {
        size,
        format: output,
        scan,
    } = layout;
    // TFF describes temporal presentation, not the address of the first
    // row. VA and D3D11 can set it for both orders. We present one woven
    // image at the first indexed clock and never reorder the stored lines.
    let accepts = |interlaced: bool| {
        use video::VideoInterlaceMode as Mode;
        match (scan, info.interlace_mode()) {
            (FrameScan::AvcFieldPair(_), Mode::Mixed) => interlaced,
            (FrameScan::AvcFieldPair(_), _) => false,
            (FrameScan::AvcFrameInFieldSequence, Mode::Mixed) => true,
            (_, Mode::Progressive) => !interlaced,
            _ => false,
        }
    };
    let flags = buffer.video_flags();
    let expected = pixel_format(output);
    if !info.is_valid()
        || info.format() != expected
        || [info.width(), info.height()] != size
        || flags.intersects(video::VideoBufferFlags::ONEFIELD | video::VideoBufferFlags::RFF)
        || !accepts(flags.contains(video::VideoBufferFlags::INTERLACED))
        || info.n_planes() != output.plane_count()
        || buffer
            .meta::<video::VideoCropMeta>()
            .is_some_and(|m| m.rect() != (0, 0, size[0], size[1]))
    {
        return Err(Failure::Layout);
    }
    let va_readback = (0..buffer.n_memory()).any(|i| buffer.peek_memory(i).is_type("VAMemory"));
    let map = |limit: &mut Deadline<'_>| {
        let frame = video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)
            .map_err(Failure::Mapping)?;
        if !accepts(frame.is_interlaced())
            || frame.is_onefield()
            || frame.is_rff()
            || [frame.width(), frame.height()] != size
            || frame.format() != expected
            || frame.n_planes() != output.plane_count()
        {
            return Err(Failure::Layout);
        }
        if va_readback
            && empty_luma(
                frame.plane_data(0).map_err(Failure::Mapping)?,
                usize::try_from(frame.plane_stride()[0]).map_err(|_| Failure::Layout)?,
                size,
                output,
                limit,
            )?
        {
            return Ok(None);
        }
        Ok(Some(frame))
    };
    let mapped = match map(limit)? {
        Some(frame) => frame,
        None => {
            limit.check()?;
            map(limit)?.ok_or(Failure::UnverifiedLuma)?
        }
    };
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
    let frame = match output.plane_count() {
        2 => MappedYuv::new(output, size, &[plane(0)?, plane(1)?]),
        3 => MappedYuv::new(output, size, &[plane(0)?, plane(1)?, plane(2)?]),
        _ => None,
    }
    .ok_or(Failure::Layout)?
    .with_range(full);
    let frame = match scan {
        FrameScan::AvcFieldPair(_) => frame.with_interleaved_fields().ok_or(Failure::Layout)?,
        _ => frame,
    };
    let mut stop = None;
    let image = frame.render(id, color, bounds, &mut || {
        stop = limit.check().err();
        stop.is_some()
    });
    image.ok_or_else(|| stop.unwrap_or(Failure::Layout))
}
