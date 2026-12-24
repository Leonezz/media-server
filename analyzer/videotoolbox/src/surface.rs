//! Copy only visible BGRA pixels. The CVPixelBuffer always returns to its
//! pool before playback queues a surface or the user begins another seek.
use std::{ptr::NonNull, slice};

use analyzer_core::FrameId;
use analyzer_playback::display::{DisplayBounds, DisplaySurface};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetDataSize, CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_32BGRA,
};

use super::{
    Failure,
    media::{check, valid_size},
};

pub(super) fn read(
    buffer: &CVPixelBuffer,
    id: FrameId,
    bounds: DisplayBounds,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<DisplaySurface, Failure> {
    if CVPixelBufferGetPixelFormatType(buffer) != kCVPixelFormatType_32BGRA {
        return Err(Failure::PixelFormat);
    }
    let width = CVPixelBufferGetWidth(buffer);
    let height = CVPixelBufferGetHeight(buffer);
    if width > 8192 || height > 8192 || !valid_size(width as i32, height as i32) {
        return Err(Failure::Dimensions);
    }
    let (w, h) = bounds
        .fit(width as u32, height as u32)
        .ok_or(Failure::Dimensions)?;
    let mut pixels = Vec::with_capacity(w as usize * h as usize * 4);
    let flags = CVPixelBufferLockFlags::ReadOnly;
    // SAFETY: The retained buffer is immutable. The matching unlock below
    // runs for errors and cancellation as well as successful copies.
    check("lock", unsafe {
        CVPixelBufferLockBaseAddress(buffer, flags)
    })?;
    let result = (|| {
        let base =
            NonNull::new(CVPixelBufferGetBaseAddress(buffer).cast::<u8>()).ok_or(Failure::Empty)?;
        let stride = CVPixelBufferGetBytesPerRow(buffer);
        let size = CVPixelBufferGetDataSize(buffer);
        if stride < width * 4
            || size > isize::MAX as usize
            || stride.checked_mul(height).is_none_or(|len| len > size)
        {
            return Err(Failure::Dimensions);
        }
        for y in 0..h as usize {
            if y.is_multiple_of(16) && cancelled() {
                return Err(Failure::Cancelled);
            }
            let sy = (2 * y + 1) * height / (2 * h as usize);
            // SAFETY: sy < height, the stride spans a complete visible row,
            // and the checked storage extent contains all rows. Do not read
            // into possibly uninitialized alignment padding.
            let row = unsafe { slice::from_raw_parts(base.as_ptr().add(sy * stride), width * 4) };
            if w as usize == width {
                pixels.extend_from_slice(row);
            } else {
                for x in 0..w as usize {
                    let sx = (2 * x + 1) * width / (2 * w as usize);
                    pixels.extend_from_slice(&row[4 * sx..4 * sx + 4]);
                }
            }
        }
        Ok(())
    })();
    // SAFETY: The lock succeeded and every row borrow has ended.
    let unlock = check("unlock", unsafe {
        CVPixelBufferUnlockBaseAddress(buffer, flags)
    });
    if let Err(primary) = result {
        if let Err(error) = unlock {
            yams_diagnostics::log_failure!(
                WARN,
                "analyzer.display.unlock",
                &error,
                yams_diagnostics::reason!("video.hardware.unlock"),
                "Failed to unlock discarded display surface"
            );
        }
        return Err(primary);
    }
    unlock?;
    DisplaySurface::from_bgra(id, w, h, pixels).ok_or(Failure::Dimensions)
}
