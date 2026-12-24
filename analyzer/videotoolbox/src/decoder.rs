//! One synchronous decompression session. The callback retains the result
//! for its submitter. It never touches the UI, a session index or a cache.
use std::{
    ffi::c_void,
    ptr::{self, NonNull},
    sync::{Mutex, Once},
};

use objc2_core_foundation::{CFBoolean, CFDictionary, CFRetained, CFString, CFType};
use objc2_core_media::{CMTime, CMVideoFormatDescription};
use objc2_core_video::{
    CVImageBuffer, kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
    kCVPixelBufferPixelFormatTypeKey,
};
use objc2_video_toolbox::{
    VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord,
    VTDecompressionSession, VTRegisterSupplementalVideoDecoderIfAvailable, VTSessionCopyProperty,
    kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
    kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder,
};

use analyzer_display_source::{Request, Sample};

use super::{
    Failure,
    media::{self, check, owned},
    surface,
};

pub(super) struct Decoder {
    session: CFRetained<VTDecompressionSession>,
    format: CFRetained<CMVideoFormatDescription>,
}

// SAFETY: A worker can move the session between threads but never shares
// it. All operations are serial and finish their callbacks before returning.
// The format is immutable and neither CF object has main-thread affinity.
unsafe impl Send for Decoder {}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: The exclusive owner has no outstanding submissions.
        unsafe { self.session.invalidate() }
    }
}

impl Decoder {
    pub fn open(request: &Request<'_>) -> Result<Self, Failure> {
        if &request.format() == b"vp09" {
            static REGISTER: Once = Once::new();
            // SAFETY: VP9 is a public CoreMedia codec identifier.
            REGISTER.call_once(|| unsafe {
                VTRegisterSupplementalVideoDecoderIfAvailable(u32::from_be_bytes(*b"vp09"))
            });
        }
        let format = media::format(request)?;
        let callback = VTDecompressionOutputCallbackRecord {
            decompressionOutputCallback: Some(output),
            decompressionOutputRefCon: ptr::null_mut(),
        };
        let mut raw = ptr::null_mut();
        // SAFETY: Use the SDK's documented key and value types. Both
        // dictionaries and the callback record stay alive through Create.
        let status = unsafe {
            let spec = CFDictionary::from_slices(
                &[kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder],
                &[CFBoolean::new(true)],
            );
            let pixel = surface::Output::from(request.required_output()).formats();
            let surface = CFDictionary::<CFString, CFType>::empty();
            let attrs = CFDictionary::<CFString, CFType>::from_slices(
                &[
                    kCVPixelBufferPixelFormatTypeKey,
                    kCVPixelBufferIOSurfacePropertiesKey,
                    kCVPixelBufferMetalCompatibilityKey,
                ],
                &[&pixel, &surface, CFBoolean::new(true)],
            );
            VTDecompressionSession::create(
                None,
                &format,
                Some(spec.as_opaque()),
                Some(attrs.as_opaque()),
                &callback,
                NonNull::from(&mut raw),
            )
        };
        check("open", status)?;
        // SAFETY: SessionCreate transferred its retained session reference.
        let decoder = Self {
            session: unsafe { owned(raw)? },
            format,
        };
        decoder.require_hardware()?;
        Ok(decoder)
    }

    fn require_hardware(&self) -> Result<(), Failure> {
        let mut value: *mut CFType = ptr::null_mut();
        // SAFETY: The session is valid. CopyProperty writes one retained
        // CFType reference, whose runtime type is checked below.
        let status = unsafe {
            VTSessionCopyProperty(
                &self.session,
                kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
                None,
                ptr::addr_of_mut!(value).cast(),
            )
        };
        check("hardware", status)?;
        // SAFETY: CopyProperty succeeded.
        let value = unsafe { owned(value)? };
        if !value
            .downcast_ref::<CFBoolean>()
            .is_some_and(CFBoolean::as_bool)
        {
            return Err(Failure::Software);
        }
        Ok(())
    }

    pub fn submit(
        &mut self,
        data: &Sample<'_>,
        show: bool,
    ) -> Result<Option<CFRetained<CVImageBuffer>>, Failure> {
        let (sample, pts) = media::sample(&self.format, data)?;
        let result = Mutex::new(Output {
            pts,
            received: false,
            value: Ok(None),
        });
        let flags = if show {
            VTDecodeFrameFlags::empty()
        } else {
            VTDecodeFrameFlags::Frame_DoNotOutputFrame
        };
        let mut info = VTDecodeInfoFlags::empty();
        // SAFETY: The asynchronous and temporal processing flags are both
        // clear. VideoToolbox guarantees all callbacks for this sample have
        // returned by the time DecodeFrame returns. The refcon is specific
        // to this call, even for B frames and repeated presentation times.
        let status = unsafe {
            self.session.decode_frame(
                &sample,
                flags,
                ptr::from_ref(&result).cast_mut().cast(),
                &mut info,
            )
        };
        check("decode", status)?;
        if info.contains(VTDecodeInfoFlags::FrameInterrupted)
            || (show && info.contains(VTDecodeInfoFlags::FrameDropped))
        {
            return Err(Failure::Dropped);
        }
        let output = result.into_inner().map_err(|_| Failure::Callback)?.value?;
        if show && output.is_none() {
            return Err(Failure::Dropped);
        }
        Ok(output)
    }
}

struct Output {
    pts: CMTime,
    received: bool,
    value: Result<Option<CFRetained<CVImageBuffer>>, Failure>,
}

unsafe extern "C-unwind" fn output(
    _: *mut c_void,
    token: *mut c_void,
    status: i32,
    flags: VTDecodeInfoFlags,
    image: *mut CVImageBuffer,
    pts: CMTime,
    _: CMTime,
) {
    // SAFETY: Only Decoder::submit can install the frame refcon. The stack
    // slot is live until all callbacks for this call have returned.
    let Some(slot) = (unsafe { token.cast::<Mutex<Output>>().as_ref() }) else {
        return;
    };
    let mut result = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if result.received {
        result.value = Err(Failure::Callback);
        return;
    }
    result.received = true;
    result.value = (|| {
        check("output", status)?;
        if flags.intersects(VTDecodeInfoFlags::FrameDropped | VTDecodeInfoFlags::FrameInterrupted) {
            return Err(Failure::Dropped);
        }
        let Some(image) = NonNull::new(image) else {
            return Ok(None);
        };
        // SAFETY: Both CMTime values are initialized. CoreVideo lends the
        // image for this callback, so retain it before returning.
        unsafe {
            if pts.compare(result.pts) != 0 {
                return Err(Failure::Callback);
            }
            Ok(Some(CFRetained::retain(image)))
        }
    })();
}
