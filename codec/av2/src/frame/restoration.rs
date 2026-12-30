//! Frame-level loop restoration and Wiener NS coding (§§5.18.7.11, 5.20.10.6).
use wire_codec::{BitCursor, InspectLabel, WireSchema};

use super::{
    FrameToolsInput,
    codes::{Av2Subexp, index},
};
use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    seq::Av2ChromaFormat,
};

// The decoder and the wire table use the same Decode_Num_Filter_Classes rows.
macro_rules! filter_classes {
    ($($code:literal => $count:literal),+ $(,)?) => {
        const FILTER_CLASSES: [u8; 8] = [$($count),+];
        wire_codec::value_table! {
            WienerClassCount, "av2.num_filter_classes_idx", media_standards::AV2, "5.18.7.11",
            [$( (Exact($code), Assigned, stringify!($count), "Number of luma Wiener filter classes.") ),+]
        }
    };
}
filter_classes! { 0 => 1, 1 => 2, 2 => 3, 3 => 4, 4 => 6, 5 => 8, 6 => 12, 7 => 16 }

const RESTORATION_TILESIZE_MAX: u32 = 512;
const WIENER_NS_SHORT_COEFFS: usize = 6;
const WIENER_NS_CHROMA_COEFFS: usize = 18;
const WIENER_NS_LUMA_COEFFS: usize = 16;

// AV2 v1.0.0 §5.20.10.6, get_translated_pc_wiener(m, j). Rows are
// Pc_Wiener_Filters[0][Shuffled_Index[m]] clipped to the per-tap
// ranges in §5.20.2.1. Both precisions are 7. Taps 12..16 are zero.
#[cfg(feature = "decode")]
const TRANSLATED_PC_WIENER: [[i8; 12]; 64] = [
    [13, 13, -4, -5, 3, -7, -2, 1, -1, 2, 1, 1],
    [16, 16, -7, -6, 11, -6, -3, 1, -3, 2, 2, 1],
    [28, 0, -9, 9, -10, 14, 2, -1, -1, -8, 2, 0],
    [-2, 17, 4, -3, 7, -6, -3, 2, -3, 0, -1, 1],
    [5, 7, -2, -4, -3, -1, 1, 0, 1, 0, 0, 1],
    [39, 32, -9, 3, -6, 12, -1, -5, -6, -8, 2, 1],
    [18, 39, -5, -10, -11, -9, 5, 3, -2, -1, -1, 3],
    [1, 1, 0, -1, -2, -3, 0, 1, 1, 1, 0, 0],
    [8, 33, 0, -13, -10, 1, 2, -2, 2, -1, 0, 3],
    [3, 3, 0, 1, -2, 13, 0, -4, -1, -4, 1, 1],
    [17, 18, -7, -8, -8, -3, 1, 0, 2, 0, 2, 2],
    [8, 12, -1, -4, 3, -5, -2, -1, -2, 2, 1, 1],
    [33, 26, -8, -4, 7, -12, -4, 0, -5, 0, 2, 2],
    [14, 12, -4, -5, -8, -7, 1, 0, 3, 3, 1, 0],
    [1, 1, 0, -1, -3, -2, 1, 0, 1, 1, 0, 0],
    [5, 4, -2, -1, -4, -4, 1, 1, 1, 1, 0, 0],
    [28, 39, -9, -13, -13, -16, 3, 6, 1, 2, 0, 3],
    [39, 2, -10, 8, 15, 15, -8, -8, -7, -8, 6, 1],
    [7, 15, -3, -6, -5, -5, 2, 2, 0, 0, 0, 2],
    [36, -1, -12, 4, 15, 15, -8, -8, -5, -6, 7, 1],
    [4, 7, -1, -3, -5, -4, 1, 1, 2, 1, 0, 0],
    [17, 17, -5, -1, 2, 5, -1, -2, -3, -4, 1, 1],
    [13, 16, -7, -5, 15, -3, -3, 2, -6, 1, 1, 1],
    [16, 18, -6, -7, -9, -9, 2, 2, 2, 2, 1, 1],
    [5, 12, -1, -2, -4, 15, 1, -5, -1, -7, 1, 2],
    [8, 10, -4, -5, -4, -4, 1, 1, 1, 1, 1, 1],
    [17, 0, -4, 2, 15, -5, -5, 0, -5, 2, 1, 0],
    [4, 3, 2, 2, -4, 15, 0, -6, 1, -6, 0, 0],
    [36, 12, -12, -3, -11, 5, 1, -1, 3, -3, 2, 1],
    [21, 26, -6, -8, -10, 7, 1, -4, 1, -3, 2, 2],
    [32, 20, 1, 9, 15, 15, -7, -7, -7, -7, -2, -2],
    [-2, -1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [10, 11, -3, -3, -7, 8, 1, -3, 2, -4, 1, 1],
    [5, 7, -2, -3, -2, -3, 1, 1, 0, 0, 0, 1],
    [30, 15, -7, 0, -5, -13, 0, 1, -1, 2, 1, 0],
    [16, 14, -6, -5, -2, -8, 0, 2, -1, 1, 1, 2],
    [25, 25, -8, -8, -7, -5, 1, 0, 0, 0, 1, 2],
    [23, 24, -8, -8, -1, -9, -1, 1, -1, 1, 2, 2],
    [8, 14, -3, -4, -4, -8, 1, 3, 0, 1, 0, 1],
    [-3, 6, 2, -2, 1, -2, 0, 1, -1, 0, -1, 1],
    [-1, 3, 1, -1, -2, -1, 0, 0, 1, 0, 0, 0],
    [2, 2, -1, -1, -2, -1, 1, 0, 1, 0, 0, 0],
    [39, 39, -14, -14, -16, -16, 7, 7, -1, -3, 1, 7],
    [12, 9, -5, -3, -8, -5, 2, 1, 2, 1, 1, 0],
    [5, 7, -3, -4, -3, -1, 1, 0, 1, 0, 1, 1],
    [18, 7, -4, 1, -10, 2, 1, -2, 2, -2, 1, 0],
    [5, 6, -1, -2, -4, 4, 0, -2, 1, -2, 1, 1],
    [18, 39, -3, -14, 3, -16, -2, 5, -4, 1, 0, 4],
    [8, 8, -3, -3, -2, -4, 0, 2, 0, 0, 0, 1],
    [39, 18, -14, -3, -5, -14, 1, 1, -1, 4, 3, 0],
    [16, 4, -6, -1, -1, -6, 0, 1, 0, 2, 1, 0],
    [4, 8, -2, -2, -5, -3, 2, 1, 1, 0, 0, 0],
    [39, 39, -13, -14, -16, -16, 6, 5, 6, 4, 1, 3],
    [-5, 11, 6, -3, 15, -3, -6, 1, -3, 0, -1, 1],
    [25, 17, -6, -4, -12, -9, 1, 0, 3, 2, 1, 0],
    [12, 14, -5, -6, -6, 2, 1, -1, 2, -1, 1, 1],
    [14, 15, -6, -5, -4, -4, 1, 1, 0, 0, 1, 1],
    [9, 10, -4, -4, -6, 0, 1, 0, 2, -1, 1, 1],
    [24, 22, -7, -5, 15, -6, -5, -2, -6, 0, 2, 2],
    [11, 8, -4, -1, -5, -6, 1, 1, 0, 1, 1, 0],
    [39, 23, -7, -6, -12, -7, -2, -3, 3, 2, 2, 1],
    [11, 11, -5, -5, -4, -5, 1, 1, 1, 1, 1, 1],
    [11, 11, -5, -5, -1, -4, 0, 1, 0, 1, 1, 1],
    [-7, 11, 7, -3, -2, 11, 0, -5, 0, -3, -1, 1],
];

/// Effective restoration type after mapping through sequence tool enables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "av2.frame_restoration_type", spec = media_standards::AV2, clause = "6.17.7.7")]
#[repr(u8)]
pub enum Av2RestorationType {
    #[inspect(label = "RESTORE_NONE")]
    None = 0,
    #[inspect(label = "RESTORE_PC_WIENER")]
    PcWiener = 1,
    #[inspect(label = "RESTORE_WIENER_NONSEP")]
    WienerNonsep = 2,
    #[inspect(label = "RESTORE_SWITCHABLE")]
    Switchable = 3,
}

impl From<Av2RestorationType> for u8 {
    fn from(value: Av2RestorationType) -> u8 {
        value as u8
    }
}

impl TryFrom<u8> for Av2RestorationType {
    type Error = Av2CodecError;
    fn try_from(value: u8) -> Av2CodecResult<Self> {
        match value {
            0 => Ok(Self::None),
            1 => Ok(Self::PcWiener),
            2 => Ok(Self::WienerNonsep),
            3 => Ok(Self::Switchable),
            _ => Err(Av2CodecError::invalid("frame_restoration_type", value)),
        }
    }
}

/// Predictor choice for one frame-level filter class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_wiener_match", spec = media_standards::AV2, syntax = "5.20.10.6", semantics = "6.19.10.6")]
pub struct Av2WienerMatch {
    /// Select a different group than the predicted one.
    #[wire(domain = Flag)]
    pub use_alt_group: bool,
    /// Disambiguate the two alternative groups.
    #[wire(domain = Contextual)]
    pub group_bit: Option<bool>,
    /// Position in the selected group before recentering, absent for a singleton.
    #[wire(domain = Structure)]
    pub position: Option<Av2Subexp>,
    #[wire(skip)]
    pub match_index: u8,
}

impl Av2WienerMatch {
    fn parse<B: BitCursor>(
        b: &mut B,
        counts: [u8; 3],
        bases: [u8; 3],
        hits: &mut [u8; 3],
        first: bool,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let predicted = if first && counts[1] > 2 {
            1
        } else {
            let scores = if first { &counts } else { &*hits };
            (1..3).fold(0, |best, i| if scores[i] > scores[best] { i } else { best })
        };
        let mut alt = (0..3).filter(|&i| i != predicted && counts[i] != 0);
        let a = alt.next();
        let use_alt_group = a.is_some() && b.bit(f.use_alt_group)?;
        let mut group_bit = None;
        let group = if use_alt_group {
            let a = a.expect("alternative present");
            if let Some(other) = alt.next() {
                let bit = b.bit(f.group_bit)?;
                group_bit = Some(bit);
                if bit { other } else { a }
            } else {
                a
            }
        } else {
            predicted
        };
        hits[group] += 1;
        let n = counts[group];
        let position = (n > 1)
            .then(|| b.scope(f.position, |b| Av2Subexp::parse(b, u32::from(n), 4)))
            .transpose()?;
        let match_index =
            bases[group] + position.map_or(0, |v| v.recenter(i32::from(n), i32::from(n / 2)) as u8);
        Ok(Self {
            use_alt_group,
            group_bit,
            position,
            match_index,
        })
    }
}

/// Coded differences for a Wiener class. Symbols precede recentering on
/// the actual filter predictor. They do not claim reconstructed coefficients.
#[derive(Debug, Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_wiener_class", spec = media_standards::AV2, syntax = "5.20.10.6", semantics = "6.19.10.6")]
#[wire_scope(length, doc = "One subset-selection bit.")]
#[wire_transient(wiener_ns_length, domain = Flag, doc = "Advance to the next Wiener tap subset.")]
pub struct Av2WienerClass {
    /// Use the matched filter without transmitting differences.
    #[wire(domain = Flag)]
    pub merged_param: bool,
    /// Selected tap subset, omitted on a merge.
    #[wire(domain = Structure)]
    pub subset: Option<u8>,
    /// Mirror long chroma taps in pairs.
    #[wire(domain = Flag)]
    pub wiener_ns_uv_sym: bool,
    /// Per-tap subexponential symbols, absent for omitted or mirrored taps.
    #[wire(domain = Structure)]
    pub coefficients: [Option<Av2Subexp>; WIENER_NS_CHROMA_COEFFS],
}

impl Av2WienerClass {
    /// Wiener_Ns_Taps_K and Wiener_Ns_Taps_Min (§5.20.2.1).
    pub(crate) fn tap_domain(chroma: bool, j: usize) -> (u32, i32) {
        match j {
            0..=1 => (6, -24),
            2..=3 => (5, -14),
            4..=5 => (5, -16),
            6..=9 if chroma => (5, -16),
            _ => (4, -8),
        }
    }

    fn read_taps<B: BitCursor>(&mut self, b: &mut B, chroma: bool) -> Av2CodecResult<()> {
        let f = Self::F;
        let subset = b.scope(f.subset, |b| {
            let mut subset = 0;
            let last = if chroma { 2 } else { 3 };
            while subset < last
                && b.scope_indexed(f.length, u32::from(subset), |b| b.bit(f.wiener_ns_length))?
            {
                subset += 1;
            }
            Ok::<_, Av2CodecError>(subset)
        })?;
        self.subset = Some(subset);
        self.wiener_ns_uv_sym = chroma && subset > 0 && b.bit(f.wiener_ns_uv_sym)?;
        // Wiener_Ns_Taps_Present (§5.20.10.6) and Wiener_Ns_Taps_K (§5.20.2.1).
        let count = match (chroma, subset) {
            (_, 0) => WIENER_NS_SHORT_COEFFS,
            (true, 1) => 10,
            (true, _) => WIENER_NS_CHROMA_COEFFS,
            (false, 1 | 2) => 12,
            (false, _) => WIENER_NS_LUMA_COEFFS,
        };
        for j in 0..count {
            if (!chroma && subset == 1 && (2..6).contains(&j))
                || (self.wiener_ns_uv_sym && j >= WIENER_NS_SHORT_COEFFS && j % 2 == 1)
            {
                continue;
            }
            let (k, _) = Self::tap_domain(chroma, j);
            self.coefficients[j] = Some(b.scope_indexed(f.coefficients, j as u32, |b| {
                Av2Subexp::parse(b, 1 << k, k - 3)
            })?);
        }
        Ok(())
    }
}

/// Per-plane restoration selection and frame filter bank.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_restoration_plane", spec = media_standards::AV2, syntax = "5.18.7.11", semantics = "6.17.7.7")]
#[wire_transient(
    temporal_pred_flag,
    domain = Flag,
    doc = "Inherit the frame-level Wiener filter bank."
)]
#[wire_scope(merge, syntax = "5.20.10.6", doc = "One filter merge decision.")]
pub struct Av2RestorationPlane {
    /// Index in the sequence-dependent list of tools.
    #[wire(domain = Contextual)]
    pub tool_index: u8,
    #[wire(skip)]
    pub restoration_type: Av2RestorationType,
    /// Use frame-level non-separable filters.
    #[wire(domain = Flag)]
    pub frame_filters_on: bool,
    /// Reference list index providing the filter bank.
    #[wire(domain = Numeric)]
    pub rst_ref_pic_idx: Option<u8>,
    /// Index of the number of luma filter classes.
    #[wire(values = WienerClassCount)]
    pub num_filter_classes_idx: Option<u8>,
    /// Match indices preceding the per-class differences.
    #[wire(syntax = "5.20.10.6", semantics = "6.19.10.6", domain = Structure)]
    pub matches: Vec<Av2WienerMatch>,
    /// Merges and tap symbols in class order.
    #[wire(syntax = "5.20.10.6", semantics = "6.19.10.6", domain = Structure)]
    pub classes: Vec<Av2WienerClass>,
    #[wire(skip)]
    pub(super) class_count: u8,
}

impl Av2RestorationPlane {
    /// Check the reconstructed frame bank in class order. §5.20.10.6 excludes all prior pictures on SWITCH_FRAME.
    #[cfg(feature = "decode")]
    pub(crate) fn switch_filters(
        &self,
        chroma: bool,
    ) -> Option<[[i8; WIENER_NS_CHROMA_COEFFS]; 16]> {
        let mut bank = [[0; WIENER_NS_CHROMA_COEFFS]; 16];
        let count = self.classes.len();
        if count != usize::from(self.class_count) || count != self.matches.len() {
            return None;
        }
        for (i, (class, m)) in self.classes.iter().zip(&self.matches).enumerate() {
            let index = usize::from(m.match_index);
            let mut taps = [0; WIENER_NS_CHROMA_COEFFS];
            if index >= count && !chroma {
                taps[..12].copy_from_slice(TRANSLATED_PC_WIENER.get(index - count)?);
            } else if index > 0 {
                taps = *bank.get(..i)?.get(index - 1)?;
            }
            if !class.merged_param {
                for (j, &symbol) in class.coefficients.iter().enumerate() {
                    taps[j] = if let Some(symbol) = symbol {
                        let (k, min) = Av2WienerClass::tap_domain(chroma, j);
                        let prediction = i32::from(taps[j]) - min;
                        i8::try_from(min + symbol.recenter(1 << k, prediction)).ok()?
                    } else if class.wiener_ns_uv_sym && j >= WIENER_NS_SHORT_COEFFS && j % 2 == 1 {
                        taps[j - 1]
                    } else {
                        0
                    };
                }
            }
            *bank.get_mut(i)? = taps;
        }
        Some(bank)
    }

    fn parse<B: BitCursor>(
        b: &mut B,
        ctx: &FrameToolsInput<'_>,
        plane: usize,
    ) -> Av2CodecResult<Self> {
        use Av2RestorationType as Tool;
        let f = Self::F;
        let cfg = ctx
            .seq
            .sequence_filter_config
            .lr_tools_disable
            .expect("restoration enabled");
        let pc = plane == 0 && !cfg.luma_pc_wiener_disabled;
        let ns = if plane == 0 {
            !cfg.luma_nonsep_disabled
        } else {
            !cfg.chroma_nonsep_disabled
        };
        let n = 1 + u32::from(pc) + u32::from(ns) + u32::from(pc && ns);
        let tool_index = if n == 1 {
            0
        } else {
            b.ns(f.tool_index, n)? as u8
        };
        let restoration_type = match tool_index {
            0 => Tool::None,
            1 if pc => Tool::PcWiener,
            1 | 2 => Tool::WienerNonsep,
            _ => Tool::Switchable,
        };
        let frame_filters_on = matches!(restoration_type, Tool::WienerNonsep | Tool::Switchable)
            && b.bit(f.frame_filters_on)?;
        let mut num_filter_classes_idx = None;
        let mut rst_ref_pic_idx = None;
        let class_count = if !frame_filters_on {
            0
        } else if ctx.is_inter() && !ctx.references.is_empty() && b.bit(f.temporal_pred_flag)? {
            let idx = index(b, f.rst_ref_pic_idx, ctx.references.len())?;
            let prev = ctx.references[usize::from(idx)].filter_classes;
            let count = if plane != 0 && prev[plane] == 0 {
                prev[3 - plane]
            } else {
                prev[plane]
            };
            if count == 0 {
                let field = if ctx.references.len() == 1 {
                    f.temporal_pred_flag
                } else {
                    f.rst_ref_pic_idx
                };
                return Err(b.field_error(field, Av2CodecError::invalid("rst_ref_pic_idx", idx)));
            }
            rst_ref_pic_idx = Some(idx);
            count
        } else if plane == 0 {
            let idx = b.u8_bits(f.num_filter_classes_idx, 3)?;
            num_filter_classes_idx = Some(idx);
            FILTER_CLASSES[usize::from(idx)]
        } else {
            1
        };
        Ok(Self {
            tool_index,
            restoration_type,
            frame_filters_on,
            rst_ref_pic_idx,
            num_filter_classes_idx,
            matches: Vec::new(),
            classes: Vec::new(),
            class_count,
        })
    }

    fn read_filters<B: BitCursor>(
        &mut self,
        b: &mut B,
        ctx: &FrameToolsInput<'_>,
        plane: usize,
    ) -> Av2CodecResult<()> {
        let cfg = ctx
            .seq
            .sequence_filter_config
            .lr_tools_disable
            .expect("restoration enabled");
        let classes = self.class_count;
        let has_pc = !cfg.luma_pc_wiener_disabled;
        let has_pc_group = has_pc && plane == 0;
        let bank_limit = if has_pc { 64 } else { 16 };
        let max_refs = bank_limit - classes - if has_pc_group { 16 } else { 0 };
        let num_refs = if ctx.is_inter() {
            Self::reference_classes(ctx, plane)
        } else {
            0
        };
        let n = num_refs.min(max_refs);
        let pc = if has_pc_group { 64 - classes - n } else { 0 };
        let bases = [0, classes, classes + n];
        let mut hits = [0; 3];
        let f = Self::F;
        self.matches.reserve_exact(usize::from(classes));
        for i in 0..classes {
            let counts = [i + 1, n, pc];
            let m = b.scope_indexed(f.matches, u32::from(i), |b| {
                Av2WienerMatch::parse(b, counts, bases, &mut hits, i == 0)
            })?;
            self.matches.push(m);
        }
        self.classes.reserve_exact(usize::from(classes));
        for i in 0..classes {
            let merged_param = b.scope_indexed(f.merge, u32::from(i), |b| {
                b.bit(Av2WienerClass::F.merged_param)
            })?;
            self.classes.push(Av2WienerClass {
                merged_param,
                ..Default::default()
            });
        }
        for (i, class) in self.classes.iter_mut().enumerate() {
            if !class.merged_param {
                b.scope_indexed(f.classes, i as u32, |b| class.read_taps(b, plane != 0))?;
            }
        }
        Ok(())
    }

    // At most seven pictures, each with at most sixteen luma classes or
    // one class on each chroma plane. Both chroma banks are searched.
    fn reference_classes(ctx: &FrameToolsInput<'_>, plane: usize) -> u8 {
        ctx.references
            .iter()
            .filter(|p| p.order_hint >= 0)
            .map(|p| {
                if plane == 0 {
                    p.filter_classes[0]
                } else {
                    p.filter_classes[1] + p.filter_classes[2]
                }
            })
            .sum()
    }
}

/// Loop restoration controls and unit sizes in Y, U, V order.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_lr_params", spec = media_standards::AV2, syntax = "5.18.7.11", semantics = "6.17.7.7")]
#[wire_scope(
    frame_filters,
    syntax = "5.20.10.6",
    doc = "Local Wiener filter bank for a plane."
)]
pub struct Av2Restoration {
    /// Enabled tools and filter storage by plane.
    #[wire(domain = Structure)]
    pub planes: Vec<Av2RestorationPlane>,
    /// Luma restoration units are half the maximum size.
    #[wire(domain = Flag)]
    pub lr_luma_use_half_size: Option<bool>,
    /// Luma restoration units use the maximum size.
    #[wire(domain = Flag)]
    pub lr_luma_use_max_size: Option<bool>,
    /// Luma restoration units use a quarter of the maximum size.
    #[wire(domain = Flag)]
    pub lr_luma_use_quarter_size: Option<bool>,
    /// Chroma restoration units are half the maximum size.
    #[wire(domain = Flag)]
    pub lr_chroma_use_half_size: Option<bool>,
    /// Chroma restoration units use the maximum size.
    #[wire(domain = Flag)]
    pub lr_chroma_use_max_size: Option<bool>,
    /// Chroma restoration units use a quarter of the maximum size.
    #[wire(domain = Flag)]
    pub lr_chroma_use_quarter_size: Option<bool>,
}

impl Av2Restoration {
    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        ctx: &FrameToolsInput<'_>,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let mut planes = Vec::with_capacity(ctx.planes());
        for plane in 0..ctx.planes() {
            planes.push(b.scope_indexed(f.planes, plane as u32, |b| {
                Av2RestorationPlane::parse(b, ctx, plane)
            })?);
        }
        let enabled = |p: &Av2RestorationPlane| p.restoration_type != Av2RestorationType::None;
        let mut unit = |used: bool, half, max, quarter| -> Av2CodecResult<_> {
            if !used {
                return Ok((None, None, None));
            }
            let half = b.bit(half)?;
            let max = (!half && ctx.sb() != 256).then(|| b.bit(max)).transpose()?;
            let quarter = (max == Some(false) && ctx.sb() == 64)
                .then(|| b.bit(quarter))
                .transpose()?;
            Ok((Some(half), max, quarter))
        };
        let (lr_luma_use_half_size, lr_luma_use_max_size, lr_luma_use_quarter_size) = unit(
            enabled(&planes[0]),
            f.lr_luma_use_half_size,
            f.lr_luma_use_max_size,
            f.lr_luma_use_quarter_size,
        )?;
        let (lr_chroma_use_half_size, lr_chroma_use_max_size, lr_chroma_use_quarter_size) = unit(
            planes.iter().skip(1).any(enabled),
            f.lr_chroma_use_half_size,
            f.lr_chroma_use_max_size,
            f.lr_chroma_use_quarter_size,
        )?;
        let size = |half, max, quarter| {
            RESTORATION_TILESIZE_MAX
                >> match (half, max, quarter) {
                    (None, _, _) => 3,
                    (Some(true), _, _) => 1,
                    (_, Some(false), Some(false)) => 3,
                    (_, Some(false), _) => 2,
                    _ => 0,
                }
        };
        let luma = size(
            lr_luma_use_half_size,
            lr_luma_use_max_size,
            lr_luma_use_quarter_size,
        );
        let chroma = size(
            lr_chroma_use_half_size,
            lr_chroma_use_max_size,
            lr_chroma_use_quarter_size,
        );
        if lr_chroma_use_quarter_size == Some(false)
            && ctx.seq.prefix.chroma_format_idc == Av2ChromaFormat::Yuv422
        {
            return Err(b.field_error(
                f.lr_chroma_use_quarter_size,
                Av2CodecError::invalid("LoopRestorationSize", chroma / 2),
            ));
        }
        if !ctx.tiles.aligned_to(luma.max(chroma)) {
            return Err(Av2CodecError::invalid("check_ru_size", luma.max(chroma)));
        }
        for (plane, p) in planes.iter_mut().enumerate() {
            if p.frame_filters_on && p.rst_ref_pic_idx.is_none() {
                b.scope_indexed(f.frame_filters, plane as u32, |b| {
                    p.read_filters(b, ctx, plane)
                })?;
            }
        }
        Ok(Self {
            planes,
            lr_luma_use_half_size,
            lr_luma_use_max_size,
            lr_luma_use_quarter_size,
            lr_chroma_use_half_size,
            lr_chroma_use_max_size,
            lr_chroma_use_quarter_size,
        })
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        self.planes.capacity() * size_of::<Av2RestorationPlane>()
            + self
                .planes
                .iter()
                .map(|p| {
                    p.matches.capacity() * size_of::<Av2WienerMatch>()
                        + p.classes.capacity() * size_of::<Av2WienerClass>()
                })
                .sum::<usize>()
    }
}
