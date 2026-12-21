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

/// Conversion applied uniformly to preview, probes and thumbnails.
/// Matrix coefficients without a declaration fall back to BT.601.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YuvMatrix {
    Bt601,
    Bt709,
    Bt2020,
    Smpte240,
    Bt601Full,
    Bt709Full,
    Bt2020Full,
    Smpte240Full,
}

impl YuvMatrix {
    pub fn from_cicp(matrix: u8, full: bool) -> Self {
        match (matrix, full) {
            (1, false) => Self::Bt709,
            (1, true) => Self::Bt709Full,
            (9, false) => Self::Bt2020,
            (9, true) => Self::Bt2020Full,
            (7, false) => Self::Smpte240,
            (7, true) => Self::Smpte240Full,
            (_, true) => Self::Bt601Full,
            (_, false) => Self::Bt601,
        }
    }
    pub const fn label(self) -> &'static str {
        match self {
            Self::Bt601 | Self::Bt601Full => "BT.601",
            Self::Bt709 | Self::Bt709Full => "BT.709",
            Self::Bt2020 | Self::Bt2020Full => "BT.2020",
            Self::Smpte240 | Self::Smpte240Full => "SMPTE 240M",
        }
    }
    pub const fn full_range(self) -> bool {
        matches!(
            self,
            Self::Bt601Full | Self::Bt709Full | Self::Bt2020Full | Self::Smpte240Full
        )
    }
    #[inline]
    pub fn rgb(self, y: u8, u: u8, v: u8) -> (u8, u8, u8) {
        let c = if self.full_range() {
            256 * y as i32
        } else {
            298 * (y as i32 - 16).max(0)
        };
        let d = u as i32 - 128;
        let e = v as i32 - 128;
        let (rv, gu, gv, bu) = match self {
            Self::Bt601 => (409, 100, 208, 516),
            Self::Bt709 => (459, 55, 136, 541),
            Self::Bt2020 => (430, 48, 167, 548),
            Self::Smpte240 => (459, 66, 139, 532),
            Self::Bt601Full => (359, 88, 183, 454),
            Self::Bt709Full => (403, 48, 120, 475),
            Self::Bt2020Full => (377, 42, 146, 482),
            Self::Smpte240Full => (403, 58, 122, 467),
        };
        let channel = |delta: i32| ((c + delta + 128) >> 8).clamp(0, 255) as u8;
        (channel(rv * e), channel(-gu * d - gv * e), channel(bu * d))
    }
}

/// Decoded YUV 4:2:0 planar video frame ready for channel isolation, pixel probe, and GPU upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedVideoFrame {
    /// Captured with the selected picture only. Coordinates match the cropped preview.
    pub blocks: Option<crate::BlockMap>,
    /// A failed optional inspection does not invalidate a decoded preview.
    pub block_error: Option<crate::BlockError>,
    /// Precision before the conversion to 8-bit preview planes, including probes.
    pub source_bit_depth: u8,
    pub matrix: YuvMatrix,
    pub width: u32,
    pub height: u32,
    pub y_plane: Vec<u8>,
    pub u_plane: Vec<u8>,
    pub v_plane: Vec<u8>,
    pub pts_ms: i64,
    pub label: String,
}

impl DecodedVideoFrame {
    pub fn yuv_at(&self, x: u32, y: u32) -> Option<[u8; 3]> {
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
        let (r, g, b) = self.matrix.rgb(luma_y, chroma_u, chroma_v);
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
                    ChannelView::Rgb => self.matrix.rgb(luma, cb, cr),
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
    YuvMatrix::Bt709.rgb(y, u, v)
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecodedAudioChunk {
    pub sample_rate: u32,
    pub layout: crate::ChannelLayout,
    pub probe: Option<std::sync::Arc<crate::AudioProbe>>,
    /// Interleaved PCM, with 1.0 representing full scale.
    pub samples: Vec<f32>,
}

/// Measurements and addressable samples for one decoded access unit.
/// Windowed playback and the stream overview have independent budgets.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioAnalysis {
    pub sample_rate: u32,
    pub layout: crate::ChannelLayout,
    pub probe: Option<std::sync::Arc<crate::AudioProbe>>,
    pub samples_per_channel: usize,
    pub channels: Vec<ChannelAnalysis>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChannelAnalysis {
    /// Absolute sample peak and RMS, both linear relative to full scale.
    pub peak: f32,
    pub rms: f32,
    /// Unrounded, signed PCM in channel order. Only the selected frames keep
    /// these samples. A display envelope cannot identify an individual value.
    pub samples: std::sync::Arc<[f32]>,
    pub spectrum: crate::Spectrum,
}

impl DecodedAudioChunk {
    pub fn analysis(&self) -> AudioAnalysis {
        let stride = self.layout.len();
        let frames = self.samples.len().checked_div(stride).unwrap_or(0);
        let mut fft = crate::spectrum::SpectrumAnalyzer::new(frames);
        let channels = (0..stride)
            .map(|channel| {
                let mut peak = 0.0_f32;
                let mut power = 0.0_f64;
                let samples = (0..frames)
                    .map(|n| {
                        let sample = self.samples[n * stride + channel];
                        peak = peak.max(sample.abs());
                        power += f64::from(sample).powi(2);
                        sample
                    })
                    .collect();
                let rms = (power / frames.max(1) as f64).sqrt() as f32;
                ChannelAnalysis {
                    peak,
                    rms,
                    samples,
                    spectrum: fft.measure(self, channel),
                }
            })
            .collect();
        AudioAnalysis {
            sample_rate: self.sample_rate,
            layout: self.layout.clone(),
            probe: self.probe.clone(),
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
