//! One worker owns the texture cache, pipeline and at most one reusable
//! output buffer. No Core Video handle crosses the display backend boundary.
use std::{
    ptr::{self, NonNull},
    slice,
};

use objc2::{
    rc::{Retained, autoreleasepool},
    runtime::ProtocolObject,
};
use objc2_core_foundation::CFRetained;
use objc2_core_video::{
    CVMetalTexture, CVMetalTextureCache, CVMetalTextureGetTexture, CVPixelBuffer,
};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBuffer, MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder, MTLCommandQueue,
    MTLComputeCommandEncoder, MTLComputePipelineState, MTLCreateSystemDefaultDevice, MTLDevice,
    MTLLibrary, MTLResourceOptions, MTLSize, MTLTexture,
};

use analyzer_core::FrameId;
use analyzer_playback::display::DisplaySurface;

use super::{
    Failure,
    media::{check, owned},
    surface::{Plane, Surface},
};

type Object<T> = Retained<ProtocolObject<T>>;

pub(super) struct Converter {
    device: Object<dyn MTLDevice>,
    queue: Object<dyn MTLCommandQueue>,
    pipeline: Object<dyn MTLComputePipelineState>,
    cache: CFRetained<CVMetalTextureCache>,
    output: Option<Object<dyn MTLBuffer>>,
}

// SAFETY: The worker may move between threads. The cache and buffer are
// exclusively owned. Every submission completes before any borrow ends.
unsafe impl Send for Converter {}

impl Converter {
    pub fn new() -> Result<Self, Failure> {
        autoreleasepool(|_| {
            let device = MTLCreateSystemDefaultDevice().ok_or(Failure::Gpu("device"))?;
            let queue = device.newCommandQueue().ok_or(Failure::Gpu("queue"))?;
            let source = NSString::from_str(include_str!("preview.metal"));
            let library = device
                .newLibraryWithSource_options_error(&source, None)
                .map_err(|source| Failure::Metal {
                    operation: "library",
                    source,
                })?;
            let function = library
                .newFunctionWithName(&NSString::from_str("preview"))
                .ok_or(Failure::Gpu("kernel"))?;
            let pipeline = device
                .newComputePipelineStateWithFunction_error(&function)
                .map_err(|source| Failure::Metal {
                    operation: "pipeline",
                    source,
                })?;
            if pipeline.maxTotalThreadsPerThreadgroup() < 64 {
                return Err(Failure::Gpu("threadgroup"));
            }
            let mut raw = ptr::null_mut();
            // SAFETY: This live device owns all subsequent commands and
            // textures. A successful Create returns a retained reference.
            let cache = unsafe {
                check(
                    "texture_cache",
                    CVMetalTextureCache::create(None, None, &device, None, NonNull::from(&mut raw)),
                )?;
                owned(raw)?
            };
            Ok(Self {
                device,
                queue,
                pipeline,
                cache,
                output: None,
            })
        })
    }

    fn bind(&self, image: &CVPixelBuffer, plane: Plane, index: usize) -> Result<Texture, Failure> {
        let mut raw = ptr::null_mut();
        // SAFETY: Surface validated the format, dimensions and both plane
        // indices for this image. Core Video owns the backing allocation.
        let view = unsafe {
            check(
                "texture",
                CVMetalTextureCache::create_texture_from_image(
                    None,
                    &self.cache,
                    image,
                    None,
                    plane.format,
                    plane.width,
                    plane.height,
                    index,
                    NonNull::from(&mut raw),
                ),
            )?;
            owned(raw)?
        };
        let texture = CVMetalTextureGetTexture(&view).ok_or(Failure::Gpu("texture"))?;
        Ok(Texture {
            texture,
            _view: view,
        })
    }

    pub fn render(
        &mut self,
        image: &CVPixelBuffer,
        surface: Surface,
        record: FrameId,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<DisplaySurface, Failure> {
        autoreleasepool(|_| {
            let [width, height, ..] = surface.program.output;
            // Surface limits the number of output pixels before allocation.
            let size = width as usize * height as usize * 4;
            if self.output.as_ref().is_none_or(|b| b.length() < size) {
                self.output = self
                    .device
                    .newBufferWithLength_options(size, MTLResourceOptions::StorageModeShared);
            }
            let output = self.output.as_ref().ok_or(Failure::Gpu("output"))?;
            let y = self.bind(image, surface.planes[0], 0)?;
            let uv = self.bind(image, surface.planes[1], 1)?;
            let alpha = surface
                .alpha
                .map(|plane| self.bind(image, plane, 2))
                .transpose()?;
            if cancelled() {
                return Err(Failure::Cancelled);
            }
            let commands = self.queue.commandBuffer().ok_or(Failure::Gpu("commands"))?;
            let encoder = commands
                .computeCommandEncoder()
                .ok_or(Failure::Gpu("encoder"))?;
            encoder.setComputePipelineState(&self.pipeline);
            // SAFETY: Indices and layouts agree with preview.metal. The
            // parameter vectors are copied inline. All texture views and
            // the exclusive output buffer live through completion.
            unsafe {
                encoder.setTexture_atIndex(Some(&y.texture), 0);
                encoder.setTexture_atIndex(Some(&uv.texture), 1);
                // A valid read-only binding is required even on opaque images.
                let a = alpha.as_ref().unwrap_or(&y);
                encoder.setTexture_atIndex(Some(&a.texture), 2);
                encoder.setBuffer_offset_atIndex(Some(output), 0, 0);
                encoder.setBytes_length_atIndex(
                    NonNull::from(&surface.program).cast(),
                    size_of_val(&surface.program),
                    1,
                );
            }
            encoder.dispatchThreadgroups_threadsPerThreadgroup(
                MTLSize {
                    width: width.div_ceil(8) as usize,
                    height: height.div_ceil(8) as usize,
                    depth: 1,
                },
                MTLSize {
                    width: 8,
                    height: 8,
                    depth: 1,
                },
            );
            encoder.endEncoding();
            commands.commit();
            commands.waitUntilCompleted();
            if commands.status() != MTLCommandBufferStatus::Completed {
                return Err(match commands.error() {
                    Some(source) => Failure::Metal {
                        operation: "convert",
                        source,
                    },
                    None => Failure::Gpu("completion"),
                });
            }
            if cancelled() {
                return Err(Failure::Cancelled);
            }
            // SAFETY: The completed grid wrote one uchar4 per output pixel.
            // Shared storage is CPU-visible and no subsequent GPU writes
            // can be submitted until this copy returns.
            let bytes =
                unsafe { slice::from_raw_parts(output.contents().cast::<u8>().as_ptr(), size) }
                    .to_vec();
            DisplaySurface::from_bgra(record, width, height, bytes).ok_or(Failure::Dimensions)
        })
    }
}

/// Core Video requires the view itself to remain alive while the GPU
/// accesses its underlying Metal texture.
struct Texture {
    texture: Object<dyn MTLTexture>,
    _view: CFRetained<CVMetalTexture>,
}
