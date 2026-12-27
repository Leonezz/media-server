//! Optional software reconstruction of committed single-layer access units.
//! Results follow coding order. A caller seeking to a presentation event
//! must replay its producer, including intervening suppressed pictures.

#[cfg(feature = "decode")]
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
};

#[cfg(feature = "decode")]
use oxideav_h266::{
    reconstruct::PictureBuffer,
    stream::{DecodedPicture, StreamDecoder},
};
#[cfg(feature = "decode")]
use wire_codec::WireEncode;

#[cfg(feature = "decode")]
mod blocks;
#[cfg(feature = "decode")]
mod hash;
#[cfg(feature = "decode")]
mod recovery;
#[cfg(feature = "decode")]
pub use blocks::{BlockMap, BlockMapError, CodingUnit, InterMotion, Mode, Rect, Translation};
#[cfg(feature = "decode")]
pub use hash::{HashCheck, HashError, HashMethod};

use crate::{
    VvcAccessUnit, VvcChromaFormat, VvcCodecError, VvcConfig, VvcNaluType, VvcRandomAccess,
    output::{
        VvcOutputBatch, VvcPictureOutput, VvcReferenceBinding, VvcReferenceSource,
        VvcReferenceTarget,
    },
};
#[cfg(feature = "decode")]
use crate::{VvcAssemblyPosition, VvcSuffixHistory, output::VvcOutputOrder};

// Keep the same per-image and retained-sample bounds as the HEVC path.
const MAX_LUMA_SAMPLES: u64 = 35_651_584;
const MAX_SIDE: u32 = 16_888;

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("VVC reconstruction requires a valid refresh picture and its parameters")]
    MissingReference,
    #[error("VVC reconstruction exceeds the picture or reference buffer limit")]
    Limit,
    #[error("unsupported VVC reconstruction feature: {0}")]
    Unsupported(&'static str),
    #[error("invalid VVC access unit or picture order")]
    Syntax(#[from] VvcCodecError),
    #[error("VVC reconstruction failed")]
    Backend(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("VVC reconstruction did not complete")]
    BackendFailure,
    #[error(
        "reconstructed VVC picture disagrees with the selected picture header or configuration"
    )]
    InconsistentPicture,
}

/// Evaluate the selected configuration without linking the pixel backend.
pub fn check_limits(config: &VvcConfig) -> Result<(), DecodeError> {
    if config.picture().prefix.pps_mixed_nalu_types_in_pic_flag {
        return Err(DecodeError::Unsupported(
            "mixed NAL unit types in one picture",
        ));
    }
    let seq = config.sequence();
    let sps = &seq.prefix;
    let (w, h) = (
        sps.sps_pic_width_max_in_luma_samples,
        sps.sps_pic_height_max_in_luma_samples,
    );
    let pixels = u64::from(w) * u64::from(h);
    if w > MAX_SIDE || h > MAX_SIDE || pixels > MAX_LUMA_SAMPLES {
        return Err(DecodeError::Limit);
    }
    let chroma = sps.sps_chroma_format_idc;
    let (sx, sy) = chroma.units();
    let per_plane = if chroma == VvcChromaFormat::Monochrome {
        0
    } else {
        u64::from(w.div_ceil(sx)) * u64::from(h.div_ceil(sy))
    };
    let retained = seq
        .dpb_parameters
        .last()
        .map_or(16, |p| u64::from(p.dpb_max_dec_pic_buffering_minus1) + 1);
    if pixels * retained > 6 * MAX_LUMA_SAMPLES
        || (pixels + 2 * per_plane) * retained > 9 * MAX_LUMA_SAMPLES
    {
        return Err(DecodeError::Limit);
    }
    Ok(())
}

/// Reference capabilities of one continuous software replay. This mirrors
/// backend selection without retaining pictures or linking the decoder.
/// Parameter availability and the suffix APS origins belong to the caller.
#[derive(Debug, Clone, Copy, Default)]
pub struct DecodeSupport(Option<DecodePath>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecodePath {
    Stream,
    Walker,
}

impl DecodeSupport {
    /// Advance in decoding order after the output-order transition. A failed
    /// replay cannot resume until a new CLVSS supplies a fresh reference set.
    pub fn advance<S, T>(
        &mut self,
        au: &VvcAccessUnit<S>,
        batch: &VvcOutputBatch<T>,
    ) -> Result<(), DecodeError> {
        let previous = self.0.take();
        self.0 = Some(DecodePath::select(previous, au, batch, false)?);
        Ok(())
    }
}

impl DecodePath {
    fn select<S, T>(
        previous: Option<Self>,
        au: &VvcAccessUnit<S>,
        batch: &VvcOutputBatch<T>,
        observe: bool,
    ) -> Result<Self, DecodeError> {
        let entries = || {
            batch
                .references
                .iter()
                .flat_map(|s| s.lists.iter().flatten())
        };
        let path = if batch.reset {
            // An inactive §8.3.4 generated entry can become active later.
            // Keep the walker for the whole CLVS, including real pictures
            // referenced after the recovery point.
            let generated = au.random_access() == VvcRandomAccess::Gdr
                && entries().any(|e| matches!(e.source, VvcReferenceSource::Generated { .. }));
            // A fresh stream decoder would have missed this suffix APS.
            let suffix = previous == Some(Self::Walker)
                && au
                    .config()
                    .aps()
                    .iter()
                    .any(|n| n.header().nal_unit_type == VvcNaluType::SuffixApsNut);
            if generated || suffix || observe {
                Self::Walker
            } else {
                Self::Stream
            }
        } else {
            previous.ok_or(DecodeError::MissingReference)?
        };
        if !batch.skipped_rasl {
            for entry in entries().filter(|e| e.active) {
                match entry.source {
                    VvcReferenceSource::Picture { .. } => {}
                    VvcReferenceSource::Generated { .. }
                        if path == Self::Walker && batch.output == VvcPictureOutput::Hidden => {}
                    VvcReferenceSource::Generated { .. } | VvcReferenceSource::Missing => {
                        return Err(DecodeError::MissingReference);
                    }
                }
                if path == Self::Walker {
                    check_recovery_reference(entry)?;
                }
            }
        }
        Ok(path)
    }
}

fn check_recovery_reference<T>(entry: &VvcReferenceBinding<T>) -> Result<(), DecodeError> {
    match entry.target {
        VvcReferenceTarget::ShortTerm(_) => {}
        VvcReferenceTarget::LongTerm(_) | VvcReferenceTarget::LongTermLsb(_) => {
            return Err(DecodeError::Unsupported(
                "GDR long-term reference prediction",
            ));
        }
        VvcReferenceTarget::InterLayer { .. } => {
            return Err(DecodeError::Unsupported(
                "GDR inter-layer reference prediction",
            ));
        }
    }
    if entry.scale.is_none_or(|s| s.constraints_active) {
        return Err(DecodeError::Unsupported("GDR reference picture resampling"));
    }
    Ok(())
}

#[cfg(feature = "decode")]
fn backend(error: impl std::error::Error + Send + Sync + 'static) -> DecodeError {
    DecodeError::Backend(Box::new(error))
}

#[cfg(feature = "decode")]
struct Reconstruction {
    poc: i32,
    bit_depth: u32,
    chroma_format_idc: u8,
    crop: (usize, usize, usize, usize),
    frame: Arc<PictureBuffer>,
    blocks: Result<BlockMap, BlockMapError>,
}

#[cfg(feature = "decode")]
impl From<DecodedPicture> for Reconstruction {
    fn from(pic: DecodedPicture) -> Self {
        Self {
            poc: pic.poc,
            bit_depth: pic.bit_depth,
            chroma_format_idc: pic.chroma_format_idc,
            crop: pic.crop,
            frame: Arc::new(pic.frame),
            blocks: Err(BlockMapError::Disabled),
        }
    }
}

/// Owned reconstruction with the conformance crop applied by the row views.
/// The backend's decoded picture buffer remains private to the decoder.
#[cfg(feature = "decode")]
pub struct Picture {
    decoded: Reconstruction,
    chroma: VvcChromaFormat,
    hashes: codec_h26x::VvcPictureHashes,
}

#[cfg(feature = "decode")]
impl Picture {
    fn checked<T>(
        decoded: Reconstruction,
        au: &VvcAccessUnit<T>,
        poc: i32,
    ) -> Result<Self, DecodeError> {
        let config = au.config();
        let sps = &config.sequence().prefix;
        let pps = &config.picture().prefix;
        let fmt = sps.sample_format.ok_or(DecodeError::InconsistentPicture)?;
        let chroma = sps.sps_chroma_format_idc;
        let (left, top, width, height) = decoded.crop;
        if decoded.poc != poc
            || decoded.bit_depth != 8 + u32::from(fmt.sps_bitdepth_minus8)
            || decoded.chroma_format_idc != chroma as u8
            || width != config.width() as usize
            || height != config.height() as usize
            || decoded.frame.luma.width != pps.pps_pic_width_in_luma_samples as usize
            || decoded.frame.luma.height != pps.pps_pic_height_in_luma_samples as usize
        {
            return Err(DecodeError::InconsistentPicture);
        }
        let (sx, sy) = chroma.units();
        let (sx, sy) = (sx as usize, sy as usize);
        let frame = &decoded.frame;
        for (i, plane) in [&frame.luma, &frame.cb, &frame.cr].into_iter().enumerate() {
            if i != 0 && chroma == VvcChromaFormat::Monochrome {
                break;
            }
            let (x, y) = if i == 0 { (1, 1) } else { (sx, sy) };
            if !left.is_multiple_of(x)
                || !top.is_multiple_of(y)
                || plane.width != frame.luma.width.div_ceil(x)
                || plane.height != frame.luma.height.div_ceil(y)
                || plane.stride < plane.width
                || plane.stride.checked_mul(plane.height) != Some(plane.samples.len())
                || (left / x)
                    .checked_add(width.div_ceil(x))
                    .is_none_or(|w| w > plane.width)
                || (top / y)
                    .checked_add(height.div_ceil(y))
                    .is_none_or(|h| h > plane.height)
            {
                return Err(DecodeError::InconsistentPicture);
            }
        }
        Ok(Self {
            decoded,
            chroma,
            hashes: hash::declarations(au),
        })
    }

    pub fn poc(&self) -> i32 {
        self.decoded.poc
    }

    /// Luma coding units from this reconstruction, in coded picture coordinates.
    /// Failure to retain a map never discards the reconstructed samples.
    pub fn block_map(&self) -> Result<&BlockMap, BlockMapError> {
        self.decoded.blocks.as_ref().map_err(|&err| err)
    }

    pub fn size(&self) -> (u32, u32) {
        (self.decoded.crop.2 as u32, self.decoded.crop.3 as u32)
    }

    pub fn bit_depth(&self) -> u8 {
        self.decoded.bit_depth as u8
    }

    pub fn chroma_format(&self) -> VvcChromaFormat {
        self.chroma
    }

    /// Visible Y, Cb or Cr rows. Absent planes yield no rows.
    pub fn rows(&self, component: usize) -> impl ExactSizeIterator<Item = &[u16]> {
        let (left, top, width, height) = self.decoded.crop;
        let frame = &self.decoded.frame;
        let (sx, sy) = self.chroma.units();
        let (plane, x, y, present) = match component {
            0 => (&frame.luma, 1, 1, true),
            1 | 2 if self.chroma != VvcChromaFormat::Monochrome => (
                if component == 1 { &frame.cb } else { &frame.cr },
                sx as usize,
                sy as usize,
                true,
            ),
            _ => (&frame.luma, 1, 1, false),
        };
        let start = left / x;
        plane
            .samples
            .chunks_exact(plane.stride)
            .skip(top / y)
            .take(if present { height.div_ceil(y) } else { 0 })
            .map(move |row| &row[start..start + width.div_ceil(x)])
    }
}

#[cfg(feature = "decode")]
enum Backend {
    Stream(Box<StreamDecoder>),
    Walker(recovery::Recovery),
}

/// One contiguous coded stream. Starting a different assembly branch drops
/// the previous pixel references even if the two sequences have identical IDs.
#[cfg(feature = "decode")]
#[derive(Default)]
pub struct Decoder {
    active: Option<Backend>,
    last: Option<VvcAssemblyPosition>,
    suffix: VvcSuffixHistory,
    order: VvcOutputOrder<()>,
    block_budget: Option<usize>,
}

#[cfg(feature = "decode")]
impl Decoder {
    /// Collect luma CU evidence while reconstructing, with a separate retained
    /// byte limit for each picture. The DPB never retains these maps.
    pub fn with_block_maps(max_bytes: usize) -> Self {
        Self {
            block_budget: Some(max_bytes),
            ..Self::default()
        }
    }

    pub fn reset(&mut self) {
        *self = Self {
            block_budget: self.block_budget,
            ..Self::default()
        };
    }

    /// Decode one committed AU in coding order. Only an associated RASL
    /// skipped at a cold CRA returns `None`. Reconstructed recovery pictures
    /// have samples even when PictureOutputFlag is zero. An error drops the
    /// entire DPB so that the next call must start independently.
    pub fn decode<T>(&mut self, au: &VvcAccessUnit<T>) -> Result<Option<Picture>, DecodeError> {
        self.decode_one(au, self.block_budget)
    }

    /// Replay a prerequisite picture without collecting its CU map.
    /// Later calls to `decode` still use the configured per-picture budget.
    pub fn decode_without_block_map<T>(
        &mut self,
        au: &VvcAccessUnit<T>,
    ) -> Result<Option<Picture>, DecodeError> {
        self.decode_one(au, None)
    }

    fn decode_one<T>(
        &mut self,
        au: &VvcAccessUnit<T>,
        budget: Option<usize>,
    ) -> Result<Option<Picture>, DecodeError> {
        if self.last.as_ref().is_some_and(|last| !au.follows(last)) {
            self.reset();
        }
        let result = catch_unwind(AssertUnwindSafe(|| self.reconstruct(au, budget)))
            .unwrap_or(Err(DecodeError::BackendFailure));
        match result {
            Ok(picture) => {
                self.last = Some(au.position());
                Ok(picture)
            }
            Err(error) => {
                self.reset();
                Err(error)
            }
        }
    }

    fn reconstruct<T>(
        &mut self,
        au: &VvcAccessUnit<T>,
        budget: Option<usize>,
    ) -> Result<Option<Picture>, DecodeError> {
        if (self.active.is_none() && !au.is_decoding_refresh()) || !self.suffix.advance(au) {
            return Err(DecodeError::MissingReference);
        }
        let config = au.config();
        check_limits(config)?;
        let batch = self.order.observe(au, ())?;
        let previous = self.active.as_ref().map(|backend| match backend {
            Backend::Stream(_) => DecodePath::Stream,
            Backend::Walker(_) => DecodePath::Walker,
        });
        let observe = batch.reset
            && self.block_budget.is_some_and(|budget| budget != 0)
            && blocks::supports_sequence(config).is_ok();
        let path = DecodePath::select(previous, au, &batch, observe)?;
        if batch.reset {
            match path {
                DecodePath::Walker => {
                    self.active = Some(Backend::Walker(recovery::Recovery::default()))
                }
                DecodePath::Stream if previous == Some(DecodePath::Walker) => self.active = None,
                DecodePath::Stream => {}
            }
        }
        let decoder = match self.active.get_or_insert_with(|| {
            let mut decoder = Box::new(StreamDecoder::new());
            decoder.set_max_pixels(Some(MAX_LUMA_SAMPLES));
            decoder.set_threads(1);
            Backend::Stream(decoder)
        }) {
            Backend::Stream(decoder) => decoder,
            Backend::Walker(recovery) => {
                if batch.skipped_rasl {
                    return Ok(None);
                }
                let picture = recovery.decode(au, &batch, budget)?;
                return Picture::checked(picture, au, batch.poc).map(Some);
            }
        };

        // Inject only the sets selected by the assembler. This also handles
        // out-of-band configuration and seeks whose original SPS precedes
        // the refresh. Suffix APS must stay after the picture they accompany.
        let sets = config
            .vps()
            .into_iter()
            .chain([config.sps(), config.pps()])
            .chain(config.aps().iter().filter(|n| {
                n.header().nal_unit_type == VvcNaluType::PrefixApsNut && au.references_aps(n)
            }));
        let remaining = au.units().iter().map(|(nal, _)| nal).filter(|nal| {
            let kind = nal.header().nal_unit_type;
            !kind.is_unspecified()
                && (!kind.is_parameter_set() || kind == VvcNaluType::SuffixApsNut)
        });
        let mut result = None;
        let mut multiple = false;
        let mut receive = |picture| {
            multiple |= result.replace(picture).is_some();
        };
        for nal in sets.chain(remaining) {
            let data = nal.encode_to_bytes()?;
            decoder.push_nal(&data, &mut receive).map_err(backend)?;
        }
        decoder.finish_picture(&mut receive).map_err(backend)?;
        if multiple {
            return Err(DecodeError::InconsistentPicture);
        }
        match result {
            None if batch.skipped_rasl => Ok(None),
            Some(picture) if !batch.skipped_rasl => {
                let mut picture = Reconstruction::from(picture);
                if let Some(budget) = budget {
                    picture.blocks = Err(if budget == 0 {
                        BlockMapError::BudgetExceeded
                    } else {
                        blocks::supports_sequence(config).err().unwrap_or(
                            BlockMapError::Unsupported("stream backend selected at refresh"),
                        )
                    });
                }
                Picture::checked(picture, au, batch.poc).map(Some)
            }
            _ => Err(DecodeError::InconsistentPicture),
        }
    }
}
