//! Optional software reconstruction of committed access units.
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
mod blocks;
mod deblocking;
mod layered;
use deblocking::FilterPlan;
pub use layered::LayeredDecodeSupport;
#[cfg(feature = "decode")]
pub use layered::{LayeredDecodeError, LayeredDecoder};
#[cfg(feature = "decode")]
mod hash;
#[cfg(feature = "decode")]
mod headers;
#[cfg(feature = "decode")]
mod recovery;
#[cfg(feature = "decode")]
mod rpr;
#[cfg(feature = "decode")]
pub use blocks::{
    BlockMap, BlockMapError, CodingUnit, FilteredSample, InterMotion, Mode, Rect, Translation,
    UniMode, UniPlane, UniPrediction, UniSample, UniTap, UniWeight,
};
#[cfg(feature = "decode")]
pub use hash::{HashCheck, HashError, HashMethod};

use crate::{
    VvcAccessUnit, VvcChromaFormat, VvcCodecError, VvcConfig, VvcNaluType, VvcRandomAccess,
    access::{CodedPicture, MAX_DPB_PICTURES},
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

// H.266 §8.3.1 (208). Each DiffPicOrderCnt used for prediction
// must fit in a signed 16-bit value, including across a POC wrap.
fn diff_pic_order_cnt(poc: i32, reference: i32) -> Result<i32, DecodeError> {
    i16::try_from(i64::from(poc) - i64::from(reference))
        .map(i32::from)
        .map_err(|_| DecodeError::InconsistentPicture)
}

/// Evaluate the selected configuration without linking the pixel backend.
pub fn check_limits(config: &VvcConfig) -> Result<(), DecodeError> {
    if config.picture().prefix.pps_mixed_nalu_types_in_pic_flag {
        return Err(DecodeError::Unsupported(
            "mixed NAL unit types in one picture",
        ));
    }
    check_buffers(config, &[], FilterPlan::Picture)
}

fn check_buffers(
    config: &VvcConfig,
    shifts: &[ReferenceShift],
    plan: FilterPlan,
) -> Result<(), DecodeError> {
    let retained = config
        .sequence()
        .dpb_parameters
        .last()
        .map_or(u64::from(MAX_DPB_PICTURES), |p| {
            u64::from(p.dpb_max_dec_pic_buffering_minus1) + 1
        });
    SampleCount::maximum(config)?.check(retained, config, shifts, plan)
}

#[derive(Debug, Clone, Copy, Default)]
struct SampleCount {
    luma: u64,
    total: u64,
}

impl SampleCount {
    fn maximum(config: &VvcConfig) -> Result<Self, DecodeError> {
        let sps = &config.sequence().prefix;
        Self::surface(
            config,
            (
                sps.sps_pic_width_max_in_luma_samples,
                sps.sps_pic_height_max_in_luma_samples,
            ),
        )
    }

    fn surface(config: &VvcConfig, (w, h): (u32, u32)) -> Result<Self, DecodeError> {
        let luma = u64::from(w) * u64::from(h);
        if w > MAX_SIDE || h > MAX_SIDE || luma > MAX_LUMA_SAMPLES {
            return Err(DecodeError::Limit);
        }
        // The backend allocates two unused 4:2:0 planes for monochrome.
        let (sx, sy) = match config.sequence().prefix.sps_chroma_format_idc {
            VvcChromaFormat::Monochrome => (2, 2),
            chroma => chroma.units(),
        };
        let per_plane = u64::from(w.div_ceil(sx)) * u64::from(h.div_ceil(sy));
        Ok(Self {
            luma,
            total: luma + 2 * per_plane,
        })
    }

    // The DPB and PU counts are bounded by the selected parameter sets.
    // Only one PU's translations and separate filter surface coexist.
    fn check(
        self,
        count: u64,
        config: &VvcConfig,
        shifts: &[ReferenceShift],
        plan: FilterPlan,
    ) -> Result<(), DecodeError> {
        let (mut luma, mut total) = (self.luma * count, self.total * count);
        let mut add = |size| {
            let extra = Self::surface(config, size)?;
            luma += extra.luma;
            total += extra.total;
            Ok::<_, DecodeError>(())
        };
        let (width, height) = config.reference_geometry().coded_size();
        if plan.separate() {
            add((width, height))?;
        }
        for shift in shifts {
            add(shift.dimensions(width, height)?)?;
        }
        if luma > 6 * MAX_LUMA_SAMPLES || total > 9 * MAX_LUMA_SAMPLES {
            return Err(DecodeError::Limit);
        }
        Ok(())
    }
}

/// Reference capabilities of one continuous software replay. This mirrors
/// backend selection without retaining pictures or linking the decoder.
/// Parameter availability and the suffix APS origins belong to the caller.
/// Decisions requiring decoded coefficients, motion or filter results
/// remain with the pixel decoder.
#[derive(Debug, Clone, Copy, Default)]
pub struct DecodeSupport(Option<DecodePath>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecodePath {
    Stream,
    Walker(WalkerMode),
}

// A PPS can start using tiles after refresh. A walker selected solely
// to observe CUs cannot impose extra syntax or reference checks then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WalkerMode {
    Required,
    Observation,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ReferenceShift {
    poc: i32,
    left: u32,
    top: u32,
}

impl ReferenceShift {
    fn dimensions(self, width: u32, height: u32) -> Result<(u32, u32), DecodeError> {
        Ok((
            width.checked_add(self.left).ok_or(DecodeError::Limit)?,
            height.checked_add(self.top).ok_or(DecodeError::Limit)?,
        ))
    }
}

struct DecodePlan {
    path: DecodePath,
    sampling: Sampling,
    filters: FilterPlan,
}

enum Sampling {
    Uniform(Vec<ReferenceShift>),
    PerSample(RowSyntax),
    // Read the same subset boundaries, preserving native PH refinements.
    NativeSubsets,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RowSyntax {
    Walker,
    Subsets,
}

impl RowSyntax {
    // The subset reader retains all CTU decisions until the post-SAO pass.
    fn reads_alf(self) -> bool {
        self == Self::Subsets
    }
}

impl Sampling {
    // Only unscaled pictures use the native subblock dispatch. An RPR
    // operation keeps its own restrictions and interpolation strategy.
    fn native_subblocks<S>(&self, au: &CodedPicture<'_, S>) -> bool {
        matches!(self, Self::Uniform(shifts) if shifts.is_empty())
            && parallel_sbtmvp(au.config())
            && au.picture_header().ph_temporal_mvp_enabled_flag == Some(true)
            && au
                .slices()
                .iter()
                .any(|s| s.slice_type() == crate::access::VvcSliceType::B)
    }

    fn syntax_for<S>(&self, au: &CodedPicture<'_, S>) -> RowSyntax {
        match self {
            Self::Uniform(shifts) if shifts.is_empty() && native_filter_rows(au) => {
                RowSyntax::Subsets
            }
            _ => self.rows(),
        }
    }

    fn checks_colpic<S>(&self, au: &CodedPicture<'_, S>) -> bool {
        (self.resamples() && au.slices().len() > 1)
            || self.syntax_for(au) == RowSyntax::Subsets
                && au
                    .config()
                    .sequence()
                    .prefix
                    .sample_format
                    .is_some_and(|f| f.sps_entropy_coding_sync_enabled_flag)
    }

    fn resamples(&self) -> bool {
        matches!(self, Self::PerSample(_))
    }

    #[cfg(feature = "decode")]
    fn per_cu(&self) -> bool {
        !matches!(self, Self::Uniform(_))
    }

    fn rows(&self) -> RowSyntax {
        match self {
            Self::Uniform(_) => RowSyntax::Walker,
            Self::PerSample(rows) => *rows,
            Self::NativeSubsets => RowSyntax::Subsets,
        }
    }

    fn shifts(&self) -> &[ReferenceShift] {
        match self {
            Self::Uniform(shifts) => shifts,
            Self::PerSample(_) | Self::NativeSubsets => &[],
        }
    }
}

enum Prediction {
    Native,
    Shift(ReferenceShift),
    Resample,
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
        self.0 = Some(DecodePath::select(previous, &au.coded_picture(), batch, false)?.path);
        Ok(())
    }
}

/// Pick the DPB owner at refresh, before the first request
/// for block evidence or a reference under a different scaling window.
fn walker_sequence(config: &VvcConfig) -> Result<(), &'static str> {
    let seq = config.sequence();
    if seq.sps_long_term_ref_pics_flag {
        Err("long-term reference marking")
    } else if config.is_independent_layer()
        && seq.sps_inter_layer_prediction_enabled_flag == Some(true)
    {
        Err("inter-layer prediction")
    } else if seq.subpictures.is_some() {
        Err("subpicture boundaries")
    } else {
        Ok(())
    }
}

// §8.5.5.2. The walker can take a temporal displacement from A1 even
// when it is in the same parallel merge region as the current CU.
// Keep the motion-field owner across the CLVS, with or without CU maps.
fn parallel_sbtmvp(config: &VvcConfig) -> bool {
    let seq = config.sequence();
    config.is_independent_layer()
        && seq.sps_sbtmvp_enabled_flag == Some(true)
        && !seq.sps_affine_enabled_flag
        // A1 is on the bottom row of a CU at least eight samples
        // high. A 4×4 region can never contain it and the CU origin.
        && seq.sps_log2_parallel_merge_level_minus2 != 0
}

fn chroma_bdpcm(config: &VvcConfig) -> bool {
    let seq = config.sequence();
    seq.sps_bdpcm_enabled_flag == Some(true)
        && seq.prefix.sps_chroma_format_idc != VvcChromaFormat::Monochrome
}

#[cfg(feature = "decode")]
fn picture_hashes<T>(au: &CodedPicture<'_, T>) -> codec_h26x::VvcPictureHashes {
    au.units().iter().fold(
        codec_h26x::VvcPictureHashes::default(),
        |hashes, (nal, _)| match nal.syntax() {
            crate::VvcSyntax::Sei(messages) => hashes.merge(messages.picture_hashes()),
            _ => hashes,
        },
    )
}

// §6.5.1 repeats the final explicit tile height up to the picture
// boundary. One CTU row per tile means no WPP context restoration
// and no above-row SAO merge, even in a taller coded picture.
fn single_row_tiles(config: &VvcConfig) -> bool {
    config
        .picture()
        .grid
        .as_ref()
        .is_some_and(|grid| grid.pps_tile_row_height_minus1.iter().all(|&h| h == 0))
}

fn slice_alf<S>(au: &CodedPicture<'_, S>, slice: &crate::access::VvcSliceHeader) -> bool {
    slice
        .sh_alf_enabled_flag
        .or(au.picture_header().ph_alf_enabled_flag)
        == Some(true)
}

fn slice_lmcs<S>(au: &CodedPicture<'_, S>, slice: &crate::access::VvcSliceHeader) -> bool {
    slice
        .sh_lmcs_used_flag
        .unwrap_or(au.picture_header().ph_lmcs_aps_id.is_some())
}

fn slice_sao<S>(au: &CodedPicture<'_, S>, slice: &crate::access::VvcSliceHeader) -> bool {
    slice_sao_components(au, slice).contains(&true)
}

fn slice_sao_components<S>(
    au: &CodedPicture<'_, S>,
    slice: &crate::access::VvcSliceHeader,
) -> [bool; 2] {
    let ph = au.picture_header();
    let controls = &slice.controls;
    [
        controls
            .sh_sao_luma_used_flag
            .or(ph.ph_sao_luma_enabled_flag)
            == Some(true),
        controls
            .sh_sao_chroma_used_flag
            .or(ph.ph_sao_chroma_enabled_flag)
            == Some(true),
    ]
}

// H.266 §§7.3.2.4, 7.4.3.4 (54)–(56). At CTU size 32 the
// transform flag is absent and no CU can exceed MaxTbSizeY. For
// larger CTUs, an explicit zero requires 32-sample transform splits
// even for a single CABAC subset without SAO or ALF.
fn tiled_transforms(config: &VvcConfig) -> bool {
    config.sequence().sps_max_luma_transform_size_64_flag == Some(false)
}

// §§7.3.11.3, 7.3.11.9. Joint-tree CUs may span four 64x64
// transform blocks. Even a dual-tree I picture may be followed by
// a P or B slice using an intra CU of that size.
fn large_intra_tree(config: &VvcConfig) -> bool {
    let sps = config.sequence();
    row_tools_supported(config)
        && sps.prefix.sps_chroma_format_idc == VvcChromaFormat::Yuv420
        && sps.prefix.sps_log2_ctu_size_minus5 == 2
        && sps.sps_max_luma_transform_size_64_flag == Some(true)
        && sps.sps_act_enabled_flag != Some(true)
}

fn row_tools_supported(config: &VvcConfig) -> bool {
    config.is_independent_layer() && !config.sequence().sps_palette_enabled_flag
}

// Fix the DPB owner at refresh. A later PPS or slice can change the
// active tile grid, QP controls, SAO and ALF flags within this sequence.
fn intra_row_sequence(config: &VvcConfig) -> bool {
    let seq = config.sequence();
    let ctu = 1 << (5 + seq.prefix.sps_log2_ctu_size_minus5);
    let wpp = seq
        .prefix
        .sample_format
        .is_some_and(|f| f.sps_entropy_coding_sync_enabled_flag);
    (tiled_transforms(config)
        || seq.sps_alf_enabled_flag
        || ((wpp || seq.sps_sao_enabled_flag)
            && seq.prefix.sps_pic_height_max_in_luma_samples > ctu))
        && native_row_tools(config)
}

fn native_row_tools(config: &VvcConfig) -> bool {
    let seq = config.sequence();
    row_tools_supported(config)
        && !seq.sps_ibc_enabled_flag
        && seq.sps_bdpcm_enabled_flag != Some(true)
}

fn inter_row_tools(config: &VvcConfig) -> bool {
    let seq = config.sequence();
    !seq.sps_affine_enabled_flag && seq.sps_sbtmvp_enabled_flag != Some(true)
}

fn multirow_syntax<S>(au: &CodedPicture<'_, S>, slice: &crate::access::VvcSliceHeader) -> bool {
    let config = au.config();
    let seq = config.sequence();
    let (_, height) = config.reference_geometry().coded_size();
    let ctu = 1 << (5 + seq.prefix.sps_log2_ctu_size_minus5);
    let wpp = seq
        .prefix
        .sample_format
        .is_some_and(|f| f.sps_entropy_coding_sync_enabled_flag);
    (wpp || slice_sao(au, slice)) && height > ctu && !single_row_tiles(config)
}

// §§7.3.11.1, 7.3.11.9. WPP restarts CABAC inside each tile.
// With 4:4:4, keep the single-tree walk bounded to at most four
// implicit 32×32 transform blocks per component of a coding unit.
fn subset_layout(config: &VvcConfig) -> bool {
    let seq = config.sequence();
    match seq.prefix.sps_chroma_format_idc {
        VvcChromaFormat::Yuv420 => true,
        VvcChromaFormat::Yuv444 => {
            single_tree_tb32(config)
                && seq
                    .prefix
                    .sample_format
                    .is_some_and(|f| f.sps_entropy_coding_sync_enabled_flag)
        }
        _ => false,
    }
}

fn single_tree_tb32(config: &VvcConfig) -> bool {
    let seq = config.sequence();
    seq.prefix.sps_log2_ctu_size_minus5 <= 1
        && seq.sps_max_luma_transform_size_64_flag != Some(true)
        && seq.sps_qtbtt_dual_tree_intra_flag != Some(true)
}

fn use_subset_reader<S>(au: &CodedPicture<'_, S>) -> bool {
    let [slice] = au.slices() else { return false };
    let config = au.config();
    if subset_layout(config) {
        return row_tools_supported(config)
            && inter_row_tools(config)
            && (multirow_syntax(au, slice) || tiled_transforms(config));
    }
    // §7.3.11.3. SAO can merge with the preceding CTU row even
    // without WPP. A single tile keeps one arithmetic stream.
    config.sequence().prefix.sps_chroma_format_idc == VvcChromaFormat::Yuv444
        && config.picture().tile_count() == 1
        && supports_region_tools(au, slice.slice_type())
        && slice.collocated_reference(au.picture_header()).is_none()
        && !slice_lmcs(au, slice)
        && !slice_alf(au, slice)
        && multirow_syntax(au, slice)
}

// The subset reader owns the entropy and filter syntax. Native prediction
// applies the same §6.4.4 availability limits for intra, merge and AMVP.
fn native_filter_rows<S>(au: &CodedPicture<'_, S>) -> bool {
    let [slice] = au.slices() else { return false };
    let config = au.config();
    let seq = config.sequence();
    let intra = slice.slice_type() == crate::access::VvcSliceType::I;
    let multirow = multirow_syntax(au, slice);
    let tiled = tiled_transforms(config);
    config.picture().tile_count() == 1
        && row_tools_supported(config)
        && (intra || walker_sequence(config).is_ok())
        && (tiled
            || slice_alf(au, slice)
            || multirow
            || (intra && seq.sps_qtbtt_dual_tree_intra_flag == Some(true)))
}

fn native_inter_tools<S>(au: &CodedPicture<'_, S>) -> bool {
    native_motion_tools(au) && !au.config().sequence().sps_ciip_enabled_flag
}

fn native_motion_tools<S>(au: &CodedPicture<'_, S>) -> bool {
    let seq = au.config().sequence();
    inter_row_tools(au.config())
        && seq.sps_gpm_enabled_flag != Some(true)
        && wraparound_and_prof_disabled(au)
}

fn check_rows<S>(au: &CodedPicture<'_, S>, sao: bool, rows: RowSyntax) -> Result<(), DecodeError> {
    let config = au.config();
    let (_, height) = config.reference_geometry().coded_size();
    let ctu = 1 << (5 + config.sequence().prefix.sps_log2_ctu_size_minus5);
    if height <= ctu || single_row_tiles(config) || rows == RowSyntax::Subsets {
        return Ok(());
    }
    // With one CTU row there is no following entropy subset even if
    // synchronization is enabled for other sizes in the same sequence.
    if config
        .sequence()
        .prefix
        .sample_format
        .is_some_and(|f| f.sps_entropy_coding_sync_enabled_flag)
    {
        return Err(DecodeError::Unsupported("wavefront parallel processing"));
    }
    // The backend's CTU-at-a-time entry cannot clear FirstCtbRowInSlice.
    if sao {
        return Err(DecodeError::Unsupported("multi-row SAO CTU syntax"));
    }
    Ok(())
}

impl DecodePath {
    const REQUIRED_WALKER: Self = Self::Walker(WalkerMode::Required);

    fn select<S, T>(
        previous: Option<Self>,
        au: &CodedPicture<'_, S>,
        batch: &VvcOutputBatch<T>,
        observe: bool,
    ) -> Result<DecodePlan, DecodeError> {
        let entries = || {
            batch
                .references
                .iter()
                .flat_map(|s| s.lists.iter().flatten())
        };
        let plan_partitions =
            !batch.skipped_rasl && (batch.reset || previous == Some(Self::REQUIRED_WALKER));
        let slice_regions =
            plan_partitions && au.slices().len() > 1 && supports_slice_regions(au, batch);
        let tiles = if plan_partitions {
            native_tile_plan(au, batch, slice_regions)?
        } else {
            None
        };
        let rpr = au
            .config()
            .sequence()
            .prefix
            .sps_ref_pic_resampling_enabled_flag;
        let path = if batch.reset {
            // An inactive §8.3.4 generated entry can become active later.
            // Keep the walker for the whole CLVS, including real pictures
            // referenced after the recovery point.
            let generated = au.random_access() == VvcRandomAccess::Gdr
                && entries().any(|e| matches!(e.source, VvcReferenceSource::Generated { .. }));
            // A fresh stream decoder would have missed this suffix APS.
            let suffix = previous.filter(|p| {
                matches!(p, Self::Walker(_))
                    && au
                        .config()
                        .aps()
                        .iter()
                        .any(|n| n.header().nal_unit_type == VvcNaluType::SuffixApsNut)
            });
            // StreamDecoder cannot change the reference window. Only
            // opt into the walker for a sequence it can safely retain.
            let leaves = rpr
                || tiles.is_some()
                || intra_row_sequence(au.config())
                // §7.4.3.5 permits a later PPS to split either an
                // implicit or an explicit tile without resetting the DPB.
                // Keep the CABAC owner even for the initial single subset.
                || (au.config().picture().tile_count() == 1
                    && (native_row_tools(au.config()) || large_intra_tree(au.config())))
                || parallel_sbtmvp(au.config())
                || au.slices().len() > 1
                || chroma_bdpcm(au.config())
                || au.config().sequence().sps_explicit_mts_inter_enabled_flag == Some(true);
            let supported = walker_sequence(au.config()).is_ok();
            if generated || (leaves && supported) {
                Self::REQUIRED_WALKER
            } else if let Some(previous) = suffix {
                previous
            } else if observe && supported {
                Self::Walker(WalkerMode::Observation)
            } else {
                Self::Stream
            }
        } else {
            previous.ok_or(DecodeError::MissingReference)?
        };
        let mut sampling = Sampling::Uniform(Vec::new());
        let mut native = false;
        let mut filters = FilterPlan::Picture;
        if !batch.skipped_rasl {
            for entry in entries().filter(|e| e.active) {
                match entry.source {
                    VvcReferenceSource::Picture { .. } => {}
                    VvcReferenceSource::Generated { .. }
                        if path != Self::Stream && batch.output == VvcPictureOutput::Hidden => {}
                    VvcReferenceSource::Generated { .. } | VvcReferenceSource::Missing => {
                        return Err(DecodeError::MissingReference);
                    }
                }
                // §§7.4.3.4 and 8.3.2. An active RPR constraint needs
                // SPS permission. StreamDecoder cannot bind a change
                // in dimensions or scaling window even if permitted.
                if (!rpr || path == Self::Stream)
                    && entry.scale.is_some_and(|scale| scale.constraints_active)
                {
                    return Err(DecodeError::Unsupported(
                        "stream reference picture resampling",
                    ));
                }
                if path != Self::Stream {
                    match check_walker_reference(entry, !au.config().is_independent_layer())? {
                        Prediction::Native => native = true,
                        Prediction::Resample => {
                            if !sampling.resamples() {
                                sampling = Sampling::PerSample(if use_subset_reader(au) {
                                    RowSyntax::Subsets
                                } else {
                                    RowSyntax::Walker
                                });
                            }
                        }
                        Prediction::Shift(shift) => {
                            if let Sampling::Uniform(shifts) = &mut sampling
                                && !shifts.contains(&shift)
                            {
                                if shifts.len() == usize::from(MAX_DPB_PICTURES) {
                                    return Err(DecodeError::Limit);
                                }
                                shifts.push(shift);
                            }
                        }
                    }
                }
            }
            filters = deblocking::plan(
                au,
                batch,
                path != Self::Stream,
                tiles,
                slice_regions && sampling.resamples(),
            )?;
        }
        let subblocks = !batch.skipped_rasl && sampling.native_subblocks(au);
        if subblocks {
            let reason = "parallel SbTMVP traversal";
            let seq = au.config().sequence();
            if path == Self::Stream
                || au.config().picture().tile_count() != 1
                || au.config().picture().pps_ref_wraparound_enabled_flag
                || seq.sps_ibc_enabled_flag
                || seq.sps_act_enabled_flag == Some(true)
            {
                return Err(DecodeError::Unsupported(reason));
            }
            check_inter_traversal(au, reason, sampling.syntax_for(au))?;
        }
        if !matches!(&sampling, Sampling::Uniform(shifts) if shifts.is_empty()) {
            // The walker's wraparound and optical-flow gates apply to
            // all active references. Never suppress a native entry's tools.
            if au.config().sequence().subpictures.is_some()
                || (native && !mixed_references_supported(au))
            {
                return Err(DecodeError::Unsupported("mixed or subpicture RPR"));
            }
            if let Sampling::Uniform(shifts) = &sampling {
                check_buffers(au.config(), shifts, filters)?;
            } else if slice_regions {
                // The native fallback for a surface or work limit cannot
                // interpolate a scaled reference (§8.5.6.3).
                filters = tiles.ok_or(DecodeError::Limit)?;
                sampling = Sampling::PerSample(RowSyntax::Subsets);
            } else {
                filters = check_resampling(au, sampling.rows())?;
            }
        } else if let Some(plan) = tiles {
            // The sampler validates motion in full-picture coordinates.
            // Native references retain the walker's prediction samples.
            filters = plan;
            sampling = Sampling::NativeSubsets;
        } else if filters == FilterPlan::Strips {
            check_buffers(au.config(), &[], filters)?;
            sampling = Sampling::NativeSubsets;
        } else if filters.separate() {
            check_buffers(au.config(), &[], filters)?;
        }
        if !batch.skipped_rasl && (sampling.checks_colpic(au) || subblocks) {
            check_independent_references(au, batch)?;
        }
        Ok(DecodePlan {
            path,
            sampling,
            filters,
        })
    }
}

// §§7.4.8, 8.3.6 and 8.5.2.12. The active list and index are local
// to each slice. All non-I slices must select the same unscaled ColPic.
fn check_independent_references<S, T>(
    au: &CodedPicture<'_, S>,
    batch: &VvcOutputBatch<T>,
) -> Result<(), DecodeError> {
    if au.slices().len() != batch.references.len() {
        return Err(DecodeError::InconsistentPicture);
    }
    let mut col_poc = None;
    for (slice, refs) in au.slices().iter().zip(&batch.references) {
        let slot = slice.collocated_reference(au.picture_header());
        if let Some(poc) = check_collocated_reference(slice, slot, refs, batch.poc)?
            && col_poc.replace(poc).is_some_and(|previous| previous != poc)
        {
            return Err(DecodeError::InconsistentPicture);
        }
    }
    Ok(())
}

fn check_collocated_reference<T>(
    slice: &crate::access::VvcSliceHeader,
    slot: Option<(usize, usize)>,
    refs: &crate::output::VvcSliceReferences<T>,
    poc: i32,
) -> Result<Option<i32>, DecodeError> {
    let (list, index) = match (slot, &refs.collocated) {
        (None, None) => return Ok(None),
        (Some(slot), Some(_)) => slot,
        _ => return Err(DecodeError::MissingReference),
    };
    let col = refs.lists[list]
        .get(index)
        .filter(|r| r.active)
        .ok_or(DecodeError::MissingReference)?;
    if col.scale.is_none_or(|s| s.constraints_active) {
        return Err(DecodeError::InconsistentPicture);
    }
    // The decoder's same-layer DPB is keyed by full POC. Generated
    // references have no stored field and must retain their marking.
    let col_poc = match (&col.source, &refs.collocated) {
        (
            VvcReferenceSource::Picture { poc, .. },
            Some(VvcReferenceSource::Picture { poc: p, .. }),
        )
        | (VvcReferenceSource::Generated { poc }, Some(VvcReferenceSource::Generated { poc: p }))
            if p == poc =>
        {
            *poc
        }
        _ => return Err(DecodeError::MissingReference),
    };
    for (bindings, count) in refs.lists.iter().zip(slice.active_counts()) {
        for binding in active_bindings(bindings, count)? {
            short_term_poc(poc, binding)?;
        }
    }
    Ok(Some(col_poc))
}

fn active_bindings<T>(
    list: &[VvcReferenceBinding<T>],
    count: u8,
) -> Result<&[VvcReferenceBinding<T>], DecodeError> {
    let (active, inactive) = list
        .split_at_checked(usize::from(count))
        .ok_or(DecodeError::MissingReference)?;
    if active.iter().any(|r| !r.active) || inactive.iter().any(|r| r.active) {
        return Err(DecodeError::MissingReference);
    }
    Ok(active)
}

fn short_term_poc<T>(current: i32, binding: &VvcReferenceBinding<T>) -> Result<i32, DecodeError> {
    let poc = match binding.source {
        VvcReferenceSource::Picture { poc, .. } | VvcReferenceSource::Generated { poc } => poc,
        VvcReferenceSource::Missing => return Err(DecodeError::MissingReference),
    };
    if binding.target != VvcReferenceTarget::ShortTerm(poc) || poc == current {
        return Err(DecodeError::MissingReference);
    }
    // NoBackwardPredFlag and currPocDiff have opposite signs.
    diff_pic_order_cnt(poc, current)?;
    diff_pic_order_cnt(current, poc)?;
    Ok(poc)
}

fn check_inter_traversal<S>(
    au: &CodedPicture<'_, S>,
    reason: &'static str,
    rows: RowSyntax,
) -> Result<(), DecodeError> {
    let config = au.config();
    let [slice] = au.slices() else {
        return Err(DecodeError::Unsupported(
            "multi-slice coding-unit traversal",
        ));
    };
    let sao = slice_sao(au, slice);
    check_rows(au, sao, rows)?;
    if walker_sequence(config).is_err()
        || slice.slice_type() == crate::access::VvcSliceType::I
        || (slice_alf(au, slice) && !rows.reads_alf())
    {
        return Err(DecodeError::Unsupported(reason));
    }
    Ok(())
}

fn supports_region_tools<S>(au: &CodedPicture<'_, S>, kind: crate::access::VvcSliceType) -> bool {
    let config = au.config();
    single_tree_tb32(config)
        && walker_sequence(config).is_ok()
        && native_row_tools(config)
        && supports_local_filters(au)
        && (kind == crate::access::VvcSliceType::I
            || (native_inter_tools(au) && bdof_and_dmvr_disabled(au)))
}

// §§6.5.1, 7.3.11.1 and 9.3.2.1. Each slice owns a complete tile
// in tile order, or a full-width strip in a single tile. Even adjacent
// rows of the same tile restart their contexts at a slice boundary.
// Without WPP there is one arithmetic stream per slice (§7.4.8 (141)).
fn supports_slice_regions<S, T>(au: &CodedPicture<'_, S>, batch: &VvcOutputBatch<T>) -> bool {
    let config = au.config();
    let Some(grid) = &config.picture().grid else {
        return false;
    };
    let slices = au.slices();
    let count = config.picture().tile_count() as usize;
    let kind = slices[0].slice_type();
    if !matches!(
        config.sequence().prefix.sps_chroma_format_idc,
        VvcChromaFormat::Yuv420 | VvcChromaFormat::Yuv444
    ) || !supports_region_tools(au, kind)
        || (count != 1 && count != slices.len())
        || grid.rectangular_slices().len() != slices.len()
        || batch.references.len() != slices.len()
    {
        return false;
    }
    let crossing = !deblocking::independent(au);
    let offsets = deblocking::effective(au, &slices[0]);
    let sao = slice_sao_components(au, &slices[0]);
    // Only actual resampling needs the region path for TMVP or a
    // picture-wide deblocking/SAO pass (§§8.8.3–4). The PH and shared
    // slice type determine use of TMVP. Each slice owns its selector.
    let temporal = slices[0]
        .collocated_reference(au.picture_header())
        .is_some();
    if (temporal || (crossing && (offsets.is_some() || sao.contains(&true))))
        && !batch.references.iter().any(|refs| {
            refs.lists.iter().flatten().any(|entry| {
                entry.active
                    && matches!(
                        check_walker_reference(entry, false),
                        Ok(Prediction::Resample)
                    )
            })
        })
    {
        return false;
    }
    for (i, ((slice, rect), refs)) in slices
        .iter()
        .zip(grid.rectangular_slices())
        .zip(&batch.references)
        .enumerate()
    {
        if slice.picture_address() != i as u32
            || (count > 1 && rect.first_tile != i as u32)
            || rect.width_in_tiles != 1
            || rect.height_in_tiles != 1
            || slice.slice_type() != kind
            || slice_lmcs(au, slice)
            || slice_alf(au, slice)
            || (crossing
                && (deblocking::effective(au, slice) != offsets
                    || slice_sao_components(au, slice) != sao))
            || (!temporal && refs.collocated.is_some())
            || !local_references(slice, refs, batch.poc, true)
        {
            return false;
        }
    }
    true
}

// §8.3.2. Each slice binds its own active slots and scale factors.
fn local_references<T>(
    slice: &crate::access::VvcSliceHeader,
    refs: &crate::output::VvcSliceReferences<T>,
    poc: i32,
    allow_scaled: bool,
) -> bool {
    refs.lists
        .iter()
        .zip(slice.active_counts())
        .all(|(list, count)| {
            active_bindings(list, count).is_ok_and(|active| {
                active.iter().all(|entry| {
                    matches!(entry.source, VvcReferenceSource::Picture { .. })
                        && entry
                            .scale
                            .is_some_and(|s| allow_scaled || !s.constraints_active)
                        && short_term_poc(poc, entry).is_ok()
                })
            })
        })
}

fn supports_local_filters<S>(au: &CodedPicture<'_, S>) -> bool {
    let ph = au.picture_header();
    !au.config().sequence().virtual_boundaries_present()
        && ph.ph_virtual_boundary_pos_x_minus1.is_empty()
        && ph.ph_virtual_boundary_pos_y_minus1.is_empty()
}

// §§7.3.11.1, 7.3.11.9. Tile boundaries restart entropy decoding
// independently of the transform limit. Select the same subset reader
// even without a block map, for sequences with a shared DPB owner.
fn native_tile_plan<S, T>(
    au: &CodedPicture<'_, S>,
    batch: &VvcOutputBatch<T>,
    slice_regions: bool,
) -> Result<Option<FilterPlan>, DecodeError> {
    let config = au.config();
    let seq = config.sequence();
    if !slice_regions
        && (config.picture().tile_count() == 1
            || walker_sequence(config).is_err()
            || !native_row_tools(config))
    {
        return Ok(None);
    }
    let first = &au.slices()[0];
    let intra = first.slice_type() == crate::access::VvcSliceType::I;
    // A joint 128x128 intra CU is legal even in P and B slices.
    let joint = seq.prefix.sps_chroma_format_idc == VvcChromaFormat::Yuv420
        && seq.prefix.sps_log2_ctu_size_minus5 == 2
        && (!intra || seq.sps_qtbtt_dual_tree_intra_flag != Some(true));
    let plan = if let [slice] = au.slices() {
        if !subset_layout(config)
            || !supports_tile_filters(au)
            || (!intra
                && (!native_inter_tools(au)
                    || (!bdof_and_dmvr_disabled(au)
                        && !native_tile_refinements(config, slice, batch))))
        {
            return Ok(None);
        }
        FilterPlan::Separate
    } else if slice_regions {
        FilterPlan::Separate
    } else if let Some(plan) = native_slice_tiles(au, batch, joint)? {
        plan
    } else {
        return Ok(None);
    };
    // Direct intra columns do not retain picture-wide records or build
    // a motion grid per slice, including when all filters are disabled.
    let capacity = if intra
        && deblocking::within_intra_column_work_limit(
            plan,
            config.reference_geometry().coded_size(),
            au.slices().len(),
        ) {
        check_buffers(config, &[], plan)
    } else {
        separate_regions(au).map(|_| ())
    };
    let needs_intra_transforms =
        (intra && tiled_transforms(config)) || (joint && (intra || au.slices().len() > 1));
    match capacity {
        Ok(()) => Ok(Some(plan)),
        // The native path cannot preserve the reconstructed neighbours
        // between implicit intra transforms. Never route an oversized
        // joint 128 tree there when a work or surface limit is reached.
        Err(DecodeError::Limit) if !needs_intra_transforms => Ok(None),
        Err(err) => Err(err),
    }
}

// §§6.5.1, 7.3.11.1. In tile raster order, each slice owns exactly
// one complete one-CTU-wide tile. Without WPP its CTU rows all
// share one arithmetic stream. WPP restarts only inside the tile.
// Do not project multiple slice-specific filters onto one picture.
fn native_slice_tiles<S, T>(
    au: &CodedPicture<'_, S>,
    batch: &VvcOutputBatch<T>,
    joint: bool,
) -> Result<Option<FilterPlan>, DecodeError> {
    let config = au.config();
    let Some(grid) = &config.picture().grid else {
        return Ok(None);
    };
    let ph = au.picture_header();
    let slices = au.slices();
    let first = &slices[0];
    let rectangles = grid.rectangular_slices();
    let seq = config.sequence();
    let wpp = seq
        .prefix
        .sample_format
        .ok_or(DecodeError::InconsistentPicture)?
        .sps_entropy_coding_sync_enabled_flag;
    let intra = first.slice_type() == crate::access::VvcSliceType::I;
    if !matches!(
        seq.prefix.sps_chroma_format_idc,
        VvcChromaFormat::Monochrome | VvcChromaFormat::Yuv420
    ) || slices.len() != config.picture().tile_count() as usize
        || rectangles.len() != slices.len()
        || batch.references.len() != slices.len()
        || grid.pps_tile_column_width_minus1.iter().any(|&v| v != 0)
        || (!joint
            && (!wpp
                || !rectangles.iter().any(|r| r.height_in_ctus > 1)
                || first.slice_type() == crate::access::VvcSliceType::B))
        || ((!intra || !joint) && (!native_inter_tools(au) || !bdof_and_dmvr_disabled(au)))
    {
        return Ok(None);
    }
    let filter = deblocking::effective(au, first);
    for (i, ((slice, rect), refs)) in slices
        .iter()
        .zip(rectangles)
        .zip(&batch.references)
        .enumerate()
    {
        if rect.first_tile != i as u32
            || rect.width_in_tiles != 1
            || rect.height_in_tiles != 1
            || slice.picture_address() != rect.first_tile
            || slice.slice_type() != first.slice_type()
            || slice.collocated_reference(ph).is_some()
            || refs.collocated.is_some()
            || !local_references(slice, refs, batch.poc, false)
            || (!joint && (slice_sao(au, slice) || slice_alf(au, slice)))
            || deblocking::effective(au, slice) != filter
        {
            return Ok(None);
        }
    }
    // The native reconstruction path cannot carry intra predictors
    // between implicit TBs. For joint P/B use the actual bounded CU
    // records, even when the picture dimensions and bit count cannot
    // prove a sparse projection. On overflow only independently proven
    // zero-strength tile boundaries may skip picture-wide filtering.
    let isolated = deblocking::independent(au);
    let postfilters = || {
        slices
            .iter()
            .any(|slice| slice_sao(au, slice) || slice_alf(au, slice))
    };
    // One-CTU-wide tiles are full-height only if the last explicit
    // tile row height did not repeat (§6.5.1).
    let (width, _) = config.reference_geometry().coded_size();
    let ctu = 1 << (5 + seq.prefix.sps_log2_ctu_size_minus5);
    let columns = joint && intra && config.picture().tile_count() == width.div_ceil(ctu);
    // §§7.4.3.4 and 7.4.3.8. Permissions to filter across tiles or
    // slices have no effect when all three loop filters are disabled.
    if columns && filter.is_none() && !postfilters() {
        return Ok(Some(FilterPlan::DirectColumns));
    }
    if slices.iter().any(|slice| slice_lmcs(au, slice)) {
        // Native intra prediction across implicit TBs can silently
        // corrupt samples before the inverse map and loop filters.
        if columns {
            if supports_local_filters(au) {
                // §§8.8.4–5 run on the completed picture after the
                // inverse map and optional rolling deblocking pass.
                if filter.is_none() {
                    return Ok(Some(FilterPlan::DirectColumns));
                }
                let plan = deblocking::columns(au).ok_or(DecodeError::Limit)?;
                if plan.intra_columns() {
                    return Ok(Some(plan));
                }
            }
            return Err(DecodeError::Unsupported("filtered intra LMCS columns"));
        }
        return Ok(None);
    }
    if !supports_local_filters(au) {
        if columns && isolated {
            return Err(DecodeError::Unsupported(
                "virtual boundaries in intra tile columns",
            ));
        }
        return Ok(None);
    }
    if (joint && !intra) || filter.is_none() {
        return Ok(Some(FilterPlan::Separate));
    }
    let needs_window = joint
        && !deblocking::within_work_limit(config.reference_geometry().coded_size(), slices.len());
    // For isolated tiles the native filter pass builds a full-picture
    // motion grid per slice. Only replace it when the column window
    // can perform every required step without an SAO or ALF pass.
    if isolated && (!needs_window || postfilters()) {
        return Ok(Some(FilterPlan::Separate));
    }
    // A sparse bitstream only bounds the CU storage. Full-picture
    // passes can exceed their work allowance even on a flat I picture.
    // In that case try the direct intra window and its own work bound.
    if !needs_window
        && deblocking::fits_subsets(
            intra,
            config,
            slices.iter().zip(rectangles).map(|(slice, rect)| {
                (
                    slice.unparsed_rbsp_bits,
                    if wpp { rect.height_in_ctus } else { 1 },
                )
            }),
        )
    {
        return Ok(Some(FilterPlan::Separate));
    }
    let plan = deblocking::columns(au);
    if joint && intra && plan.is_none() {
        return Err(DecodeError::Limit);
    }
    Ok(plan)
}

fn supports_tile_filters<S>(au: &CodedPicture<'_, S>) -> bool {
    au.config()
        .picture()
        .grid
        .as_ref()
        .is_some_and(|grid| grid.rectangular_slices().len() == 1)
        && !slice_lmcs(au, &au.slices()[0])
        && supports_local_filters(au)
}

fn check_resampling<S>(
    au: &CodedPicture<'_, S>,
    rows: RowSyntax,
) -> Result<FilterPlan, DecodeError> {
    let config = au.config();
    let seq = config.sequence();
    check_inter_traversal(au, "reference picture resampling", rows)?;
    if seq.sps_ibc_enabled_flag {
        return Err(DecodeError::Unsupported("reference picture resampling"));
    }
    if config.picture().tile_count() == 1 {
        return Ok(FilterPlan::Picture);
    }
    if !supports_tile_filters(au) {
        return Err(DecodeError::Unsupported("RPR tile filters or layout"));
    }
    separate_regions(au)
}

// One syntax walker per local region and one full-picture scratch surface.
// The cross-tile DBF case additionally requires a per-edge proof
// from the reconstructed motion and coded flags (§8.8.3.5).
fn separate_regions<S>(au: &CodedPicture<'_, S>) -> Result<FilterPlan, DecodeError> {
    let config = au.config();
    // A single slice can contain several tiles. Conversely, one tile
    // may contain several full-width slices (§6.5.1).
    let count = (config.picture().tile_count() as usize).max(au.slices().len());
    if !deblocking::within_work_limit(config.reference_geometry().coded_size(), count) {
        return Err(DecodeError::Limit);
    }
    check_buffers(config, &[], FilterPlan::Separate)?;
    Ok(FilterPlan::Separate)
}

fn mixed_references_supported<S>(au: &CodedPicture<'_, S>) -> bool {
    wraparound_and_prof_disabled(au) && bdof_and_dmvr_disabled(au)
}

fn wraparound_and_prof_disabled<S>(au: &CodedPicture<'_, S>) -> bool {
    !au.config().picture().pps_ref_wraparound_enabled_flag
        && (au.config().sequence().sps_affine_prof_enabled_flag != Some(true)
            || au.picture_header().ph_prof_disabled_flag == Some(true))
}

fn bdof_and_dmvr_disabled<S>(au: &CodedPicture<'_, S>) -> bool {
    let sps = au.config().sequence();
    let ph = au.picture_header();
    (!sps.sps_bdof_enabled_flag || ph.ph_bdof_disabled_flag == Some(true))
        && (!sps.sps_dmvr_enabled_flag || ph.ph_dmvr_disabled_flag == Some(true))
}

// §§8.5.1 and 8.5.6.1. Both DMVR and BDOF need equidistant short-term
// pictures on opposite sides of the current POC. With all active slots
// strictly on one side the PH flags cannot change any prediction.
fn native_tile_refinements<T>(
    config: &VvcConfig,
    slice: &crate::access::VvcSliceHeader,
    batch: &VvcOutputBatch<T>,
) -> bool {
    let [refs] = batch.references.as_slice() else {
        return false;
    };
    if slice.slice_type() != crate::access::VvcSliceType::B {
        return false;
    }
    let mut past = false;
    let mut future = false;
    for (list, count) in refs.lists.iter().zip(slice.active_counts()) {
        let Ok(active) = active_bindings(list, count) else {
            return false;
        };
        if active.is_empty() {
            return false;
        }
        for entry in active {
            if !matches!(entry.source, VvcReferenceSource::Picture { .. })
                || entry.scale.is_none_or(|s| s.constraints_active)
            {
                return false;
            }
            let Ok(poc) = short_term_poc(batch.poc, entry) else {
                return false;
            };
            past |= poc < batch.poc;
            future |= poc > batch.poc;
        }
    }
    // With a single CTU per tile there is no previous WPP row
    // whose B0 exclusion could require changing a native predictor.
    // The walker publishes the refined field for subsequent TMVP
    // while retaining the original spatial vectors for this picture.
    !past
        || !future
        || (single_row_tiles(config)
            && config
                .picture()
                .grid
                .as_ref()
                .is_some_and(|grid| grid.pps_tile_column_width_minus1.iter().all(|&w| w == 0))
            && deblocking::within_cu_limit(config))
}

fn check_walker_reference<T>(
    entry: &VvcReferenceBinding<T>,
    layered: bool,
) -> Result<Prediction, DecodeError> {
    match entry.target {
        VvcReferenceTarget::ShortTerm(_) => {}
        VvcReferenceTarget::InterLayer { .. } if layered => {}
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
    let Some(scale) = entry.scale else {
        return Err(DecodeError::MissingReference);
    };
    if !scale.constraints_active {
        return Ok(Prediction::Native);
    }
    let VvcReferenceSource::Picture { poc, .. } = &entry.source else {
        return Err(DecodeError::Unsupported("reference picture resampling"));
    };
    let Some([x, y]) = scale.translation else {
        return Ok(Prediction::Resample);
    };
    if [x, y] == [0, 0] || [scale.x, scale.y] != [1 << 14; 2] {
        return Err(DecodeError::Unsupported("reference picture resampling"));
    }
    if x > 0 || y > 0 {
        return Ok(Prediction::Resample);
    }
    Ok(Prediction::Shift(ReferenceShift {
        poc: *poc,
        left: x.unsigned_abs(),
        top: y.unsigned_abs(),
    }))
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
        au: &CodedPicture<'_, T>,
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
            hashes: picture_hashes(au),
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
    Walker(WalkerMode, recovery::Recovery),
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
        let au = &au.coded_picture();
        let previous = self.active.as_ref().map(|backend| match backend {
            Backend::Stream(_) => DecodePath::Stream,
            Backend::Walker(mode, _) => DecodePath::Walker(*mode),
        });
        let observe = self.block_budget.is_some_and(|budget| budget != 0);
        let plan = DecodePath::select(previous, au, &batch, observe)?;
        if batch.reset {
            match plan.path {
                DecodePath::Walker(mode) => {
                    self.active = Some(Backend::Walker(mode, recovery::Recovery::default()))
                }
                DecodePath::Stream if matches!(previous, Some(DecodePath::Walker(_))) => {
                    self.active = None
                }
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
            Backend::Walker(_, recovery) => {
                if batch.skipped_rasl {
                    return Ok(None);
                }
                return recovery.decode(au, &batch, None, &plan, budget).map(Some);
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
        let mut slice = 0;
        for nal in sets.chain(remaining) {
            let data = headers::encode(au, nal, slice)?;
            slice += usize::from(nal.header().nal_unit_type.is_vcl());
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
                        BlockMapError::Unsupported(
                            walker_sequence(config)
                                .err()
                                .unwrap_or("stream backend selected at refresh"),
                        )
                    });
                }
                Picture::checked(picture, au, batch.poc).map(Some)
            }
            _ => Err(DecodeError::InconsistentPicture),
        }
    }
}
