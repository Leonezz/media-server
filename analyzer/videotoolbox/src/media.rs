//! Own the CoreMedia objects. No references into the source mapping may
//! escape a synchronous call, even if a decoder retains compressed samples.
use std::ptr::{self, NonNull};

use objc2_core_foundation::{CFData, CFDictionary, CFRetained, CFString, Type};
use objc2_core_media::{
    CMBlockBuffer, CMSampleBuffer, CMSampleTimingInfo, CMTime, CMVideoFormatDescription,
    CMVideoFormatDescriptionCreate,
    CMVideoFormatDescriptionCreateFromBigEndianImageDescriptionData,
    CMVideoFormatDescriptionGetDimensions,
    kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms,
    kCMImageDescriptionFlavor_ISOFamily, kCMTimeInvalid,
};

use super::{
    Failure,
    source::{Description, Request, Sample},
};

pub(super) fn check(operation: &'static str, status: i32) -> Result<(), Failure> {
    match status {
        0 => Ok(()),
        _ => Err(Failure::System { operation, status }),
    }
}

/// SAFETY: The pointer must come from a successful Create or Copy operation
/// that transfers exactly one retain count to its caller.
pub(super) unsafe fn owned<T: Type>(p: *mut T) -> Result<CFRetained<T>, Failure> {
    let ptr = NonNull::new(p).ok_or(Failure::Empty)?;
    // SAFETY: The caller transfers its retained reference to the wrapper.
    Ok(unsafe { CFRetained::from_raw(ptr) })
}

pub(super) fn format(
    request: &Request<'_>,
) -> Result<CFRetained<CMVideoFormatDescription>, Failure> {
    let mut raw = ptr::null();
    let status = match &request.description {
        Description::Iso(entry) => {
            // SAFETY: The nonempty stsd range lives through this call.
            // CoreMedia copies the immutable sample entry into its own description.
            unsafe {
                CMVideoFormatDescriptionCreateFromBigEndianImageDescriptionData(
                    None,
                    NonNull::from(&entry[0]),
                    entry.len(),
                    CFString::system_encoding(),
                    Some(kCMImageDescriptionFlavor_ISOFamily),
                    NonNull::from(&mut raw),
                )
            }
        }
        Description::Bare { width, height } => {
            // SAFETY: The validated FourCC and dimensions fully describe
            // this intraframe stream. No pointers into the track escape.
            unsafe {
                CMVideoFormatDescriptionCreate(
                    None,
                    u32::from_be_bytes(request.key.format),
                    *width,
                    *height,
                    None,
                    NonNull::from(&mut raw),
                )
            }
        }
        Description::Private {
            atom,
            data,
            width,
            height,
            ..
        } => {
            let name = CFString::from_str(atom);
            let bytes = CFData::from_bytes(data);
            let atoms = CFDictionary::<CFString, CFData>::from_slices(&[&name], &[&bytes]);
            // SAFETY: This key takes a CFDictionary of four-character names
            // to raw decoder configuration payloads. Both dictionaries retain
            // their contents and remain live until CoreMedia has returned.
            unsafe {
                let extensions = CFDictionary::from_slices(
                    &[kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms],
                    &[&*atoms],
                );
                CMVideoFormatDescriptionCreate(
                    None,
                    u32::from_be_bytes(request.key.format),
                    *width,
                    *height,
                    Some(extensions.as_opaque()),
                    NonNull::from(&mut raw),
                )
            }
        }
    };
    check("description", status)?;
    // SAFETY: Create returned a retained video description.
    let format = unsafe { owned(raw.cast_mut())? };
    // SAFETY: This is an immutable video format created by the bridge above.
    let dims = unsafe { CMVideoFormatDescriptionGetDimensions(&format) };
    if !valid_size(dims.width, dims.height)
        || !request.key.output.accepts_size(dims.width, dims.height)
    {
        return Err(Failure::Dimensions);
    }
    Ok(format)
}

pub(super) fn valid_size(width: i32, height: i32) -> bool {
    (1..=8192).contains(&width) && (1..=8192).contains(&height) && width * height <= 8192 * 4320
}

pub(super) fn sample(
    format: &CMVideoFormatDescription,
    data: &Sample<'_>,
) -> Result<(CFRetained<CMSampleBuffer>, CMTime), Failure> {
    let prefix = data.prefix.as_ref().map_or(&[][..], |p| p.as_slice());
    let len = prefix.len() + data.bytes.len();
    let mut block = ptr::null_mut();
    // SAFETY: Null storage selects a CoreMedia allocation of exactly len bytes.
    let status = unsafe {
        CMBlockBuffer::create_with_memory_block(
            None,
            ptr::null_mut(),
            len,
            None,
            ptr::null(),
            0,
            len,
            0,
            NonNull::from(&mut block),
        )
    };
    check("allocate", status)?;
    // SAFETY: The block comes from the successful Create call above.
    let block = unsafe { owned(block)? };
    // Complete a body-only sample directly in CoreMedia storage. The
    // stored payload and all of its physical ranges remain untouched.
    for (offset, bytes) in [(0, prefix), (prefix.len(), data.bytes)] {
        if let Some(first) = bytes.first() {
            // SAFETY: Each source lives through its synchronous copy. The
            // disjoint destination ranges exactly cover the allocation.
            let status = unsafe {
                CMBlockBuffer::replace_data_bytes(
                    NonNull::from(first).cast(),
                    &block,
                    offset,
                    bytes.len(),
                )
            };
            check("copy", status)?;
        }
    }
    let mut raw = ptr::null_mut();
    // SAFETY: PTS and any known DTS are finite nanoseconds. There is one
    // indexed sample and the timing and size arrays each have one element.
    let (status, pts) = unsafe {
        let pts = CMTime::new(data.pts, 1_000_000_000);
        let timing = CMSampleTimingInfo {
            duration: kCMTimeInvalid,
            presentationTimeStamp: pts,
            decodeTimeStamp: data
                .dts
                .map_or(kCMTimeInvalid, |dts| CMTime::new(dts, 1_000_000_000)),
        };
        let status = CMSampleBuffer::create_ready(
            None,
            Some(&block),
            Some(format),
            1,
            1,
            &timing,
            1,
            &len,
            NonNull::from(&mut raw),
        );
        (status, pts)
    };
    check("sample", status)?;
    // SAFETY: CreateReady succeeded. The sample retains its data block.
    Ok((unsafe { owned(raw)? }, pts))
}
