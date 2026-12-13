/// Channel display mode for Zone 3 video inspection canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ChannelView {
    #[default]
    Rgb,
    LumaY,
    ChromaU,
    ChromaV,
}

impl ChannelView {
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Rgb => "RGB",
            Self::LumaY => "Y (Luma)",
            Self::ChromaU => "U (Cb)",
            Self::ChromaV => "V (Cr)",
        }
    }
}

/// Exact pixel coordinates and YUV/RGB color components returned by pixel probing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelSample {
    pub x: u32,
    pub y: u32,
    pub luma_y: u8,
    pub chroma_u: u8,
    pub chroma_v: u8,
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

/// 64-bin Y/U/V channel value distribution for histogram overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YuvHistogram {
    pub y_bins: [u32; 64],
    pub u_bins: [u32; 64],
    pub v_bins: [u32; 64],
}

/// Decoded YUV 4:2:0 planar video frame ready for channel isolation, pixel probe, and GPU upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedVideoFrame {
    /// Captured with the selected picture only. Coordinates match the cropped preview.
    pub blocks: Option<std::sync::Arc<crate::VideoBlockMap>>,
    /// A failed optional inspection does not invalidate a decoded preview.
    pub block_error: Option<String>,
    /// Precision before the conversion to 8-bit preview planes, including probes.
    pub source_bit_depth: u8,
    pub width: u32,
    pub height: u32,
    pub y_plane: Vec<u8>,
    pub u_plane: Vec<u8>,
    pub v_plane: Vec<u8>,
    pub pts_ms: i64,
    pub label: String,
}

impl DecodedVideoFrame {
    pub fn avc_blocks(&self) -> Option<&crate::AvcBlockMap> {
        match self.blocks.as_deref()? {
            crate::VideoBlockMap::Avc(map) => Some(map),
            crate::VideoBlockMap::Hevc(_) => None,
        }
    }

    pub fn hevc_blocks(&self) -> Option<&crate::HevcBlockMap> {
        match self.blocks.as_deref()? {
            crate::VideoBlockMap::Hevc(map) => Some(map),
            crate::VideoBlockMap::Avc(_) => None,
        }
    }

    pub(crate) fn yuv_at(&self, x: u32, y: u32) -> Option<[u8; 3]> {
        if x >= self.width || y >= self.height || self.width == 0 || self.height == 0 {
            return None;
        }
        let w = self.width as usize;
        let uv_w = w.div_ceil(2);
        let px = x as usize;
        let py = y as usize;

        let luma_y = *self.y_plane.get(py * w + px)?;
        let chroma_u = *self.u_plane.get((py / 2) * uv_w + (px / 2))?;
        let chroma_v = *self.v_plane.get((py / 2) * uv_w + (px / 2))?;
        Some([luma_y, chroma_u, chroma_v])
    }

    pub fn probe_pixel(&self, x: u32, y: u32) -> Option<PixelSample> {
        let [luma_y, chroma_u, chroma_v] = self.yuv_at(x, y)?;
        let (r, g, b) = yuv_bt709_to_rgb(luma_y, chroma_u, chroma_v);
        Some(PixelSample {
            x,
            y,
            luma_y,
            chroma_u,
            chroma_v,
            r,
            g,
            b,
        })
    }

    /// Convert to tightly-packed RGBA8 bytes (length `width * height * 4`).
    pub fn to_rgba(&self, channel: ChannelView) -> Vec<u8> {
        self.convert_packed::<false>(channel)
    }

    /// Convert to tightly-packed BGRA8 bytes (`[b, g, r, a]`, matching `gpui::RenderImage`).
    pub fn to_bgra(&self, channel: ChannelView) -> Vec<u8> {
        self.convert_packed::<true>(channel)
    }

    fn convert_packed<const BGRA: bool>(&self, channel: ChannelView) -> Vec<u8> {
        let w = self.width as usize;
        let h = self.height as usize;
        let uv_w = w.div_ceil(2);
        let mut out = vec![0u8; w * h * 4];

        for py in 0..h {
            let y_row = py * w;
            let uv_row = (py / 2) * uv_w;
            for px in 0..w {
                let y_idx = y_row + px;
                let uv_idx = uv_row + (px / 2);
                let luma = self.y_plane.get(y_idx).copied().unwrap_or(16);
                let cb = self.u_plane.get(uv_idx).copied().unwrap_or(128);
                let cr = self.v_plane.get(uv_idx).copied().unwrap_or(128);

                let (r, g, b) = match channel {
                    ChannelView::Rgb => yuv_bt709_to_rgb(luma, cb, cr),
                    ChannelView::LumaY => (luma, luma, luma),
                    ChannelView::ChromaU => (
                        128u8.saturating_sub(cb / 2),
                        255u8.saturating_sub((cb as i16 - 128).unsigned_abs() as u8 / 2),
                        cb,
                    ),
                    ChannelView::ChromaV => (
                        cr,
                        255u8.saturating_sub((cr as i16 - 128).unsigned_abs() as u8 / 2),
                        128u8.saturating_sub(cr / 2),
                    ),
                };

                let dst = y_idx * 4;
                if BGRA {
                    out[dst] = b;
                    out[dst + 1] = g;
                    out[dst + 2] = r;
                    out[dst + 3] = 255;
                } else {
                    out[dst] = r;
                    out[dst + 1] = g;
                    out[dst + 2] = b;
                    out[dst + 3] = 255;
                }
            }
        }
        out
    }

    pub fn yuv_histogram(&self) -> YuvHistogram {
        let mut y_bins = [0u32; 64];
        let mut u_bins = [0u32; 64];
        let mut v_bins = [0u32; 64];

        for &v in &self.y_plane {
            y_bins[(v >> 2) as usize] += 1;
        }
        for &v in &self.u_plane {
            u_bins[(v >> 2) as usize] += 1;
        }
        for &v in &self.v_plane {
            v_bins[(v >> 2) as usize] += 1;
        }
        YuvHistogram {
            y_bins,
            u_bins,
            v_bins,
        }
    }
}

/// ITU-R BT.709 limited-range `[16..235]` / `[16..240]` YCbCr -> RGB8 conversion.
#[inline]
pub fn yuv_bt709_to_rgb(y: u8, u: u8, v: u8) -> (u8, u8, u8) {
    let c = (y as i32 - 16).max(0);
    let d = u as i32 - 128;
    let e = v as i32 - 128;

    let r = (298 * c + 459 * e + 128) >> 8;
    let g = (298 * c - 55 * d - 136 * e + 128) >> 8;
    let b = (298 * c + 541 * d + 128) >> 8;

    (
        r.clamp(0, 255) as u8,
        g.clamp(0, 255) as u8,
        b.clamp(0, 255) as u8,
    )
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecodedAudioChunk {
    pub sample_rate: u32,
    pub channels: u16,
    /// Interleaved PCM, with 1.0 representing full scale.
    pub samples: Vec<f32>,
}

/// Measurements for a single access unit. The UI never needs to scan the PCM.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioAnalysis {
    pub sample_rate: u32,
    pub samples_per_channel: usize,
    pub channels: Vec<ChannelAnalysis>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChannelAnalysis {
    /// Absolute sample peak and RMS, both linear relative to full scale.
    pub peak: f32,
    pub rms: f32,
    /// Signed min/max pairs over consecutive sample intervals.
    pub waveform: Vec<(f32, f32)>,
    pub spectrum: crate::Spectrum,
}

impl DecodedAudioChunk {
    pub fn analysis(&self) -> AudioAnalysis {
        let stride = usize::from(self.channels);
        let frames = self.samples.len().checked_div(stride).unwrap_or(0);
        let bins = frames.min(512);
        let mut fft = crate::spectrum::SpectrumAnalyzer::new(frames);
        let channels = (0..stride)
            .map(|channel| {
                let mut peak = 0.0_f32;
                let mut power = 0.0_f64;
                let waveform = (0..bins)
                    .map(|i| {
                        let mut min = f32::INFINITY;
                        let mut max = f32::NEG_INFINITY;
                        // Fractional boundaries keep the last samples of uneven windows.
                        for n in i * frames / bins..(i + 1) * frames / bins {
                            let sample = self.samples[n * stride + channel];
                            peak = peak.max(sample.abs());
                            power += f64::from(sample).powi(2);
                            min = min.min(sample);
                            max = max.max(sample);
                        }
                        (min, max)
                    })
                    .collect();
                let rms = (power / frames.max(1) as f64).sqrt() as f32;
                ChannelAnalysis {
                    peak,
                    rms,
                    waveform,
                    spectrum: fft.measure(self, channel),
                }
            })
            .collect();
        AudioAnalysis {
            sample_rate: self.sample_rate,
            samples_per_channel: frames,
            channels,
        }
    }

    pub fn peak_envelope(&self, buckets: usize) -> Vec<f32> {
        if buckets == 0 || self.samples.is_empty() {
            return vec![0.0; buckets];
        }
        (0..buckets)
            .map(|i| {
                let start = i * self.samples.len() / buckets;
                let end = (i + 1) * self.samples.len() / buckets;
                self.samples[start..end]
                    .iter()
                    .fold(0.0f32, |acc, s| acc.max(s.abs()))
            })
            .collect()
    }
}
