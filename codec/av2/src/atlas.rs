//! AV2 v1.0.0 §§5.9 and 6.9. An atlas describes a canvas and labels its
//! segments. The OBU header supplies its extended layer. Matching a local
//! atlas to an LCR (§7.3.8.4) requires the parameter history at the reference,
//! including any out-of-band records, rather than just this payload.

mod enhanced;
mod streams;

pub use enhanced::{
    Av2AtlasCell, Av2AtlasGrid, Av2AtlasRegionGroup, Av2EnhancedAtlas, Av2ExplicitAtlasGrid,
};
pub use streams::{
    Av2AtlasBackground, Av2BasicAtlas, Av2BasicAtlasSegment, Av2MultistreamAtlas,
    Av2MultistreamAtlasSegment,
};

use std::fmt;

use wire_codec::{BitCursor, FieldSpec, InspectLabel, ScopeTarget, SyntaxValue, WireSchema};

use crate::{
    codes::byte_codes,
    errors::{Av2CodecError, Av2CodecResult},
    obu::{Av2ObuHeader, GLOBAL_XLAYER_ID},
    seq::bounded_uvlc,
};

const ATLAS_ID_BITS: u32 = 3;
const SEGMENT_ID_BITS: u32 = 8;
const MAX_NUM_ATLAS_SEGMENTS: usize = 1 << SEGMENT_ID_BITS;

byte_codes! {
    Av2AtlasMode, "ats_atlas_segment_mode_idc", "av2.atlas_segment_mode", "Table 6.11", {
        0 => Enhanced, "ENHANCED_ATLAS";
        1 => Basic, "BASIC_ATLAS";
        2 => Single, "SINGLE_ATLAS";
        3 => Multistream, "MULTISTREAM_ATLAS";
        4 => MultistreamAlpha, "MULTISTREAM_ALPHA_ATLAS";
    }
}

// The UVLC saturation value is forbidden even for fields with no smaller
// semantic bound. In particular, adding one to a coded dimension must be safe.
fn uvlc<B: BitCursor>(b: &mut B, field: FieldSpec) -> Av2CodecResult<u32> {
    bounded_uvlc(b, field, field.descriptor().name, u32::MAX - 1)
}

fn segment_count<B: BitCursor>(b: &mut B, field: FieldSpec) -> Av2CodecResult<usize> {
    let max = (MAX_NUM_ATLAS_SEGMENTS - 1) as u32;
    Ok(bounded_uvlc(b, field, field.descriptor().name, max)? as usize + 1)
}

// All tables have a checked count before allocation: at most 64 widths,
// 64 heights, 256 segment descriptors or 256 labels. Let the individual
// reads identify the first truncated field even when the table is incomplete.
fn entries<B: BitCursor, T>(
    b: &mut B,
    scope: impl ScopeTarget,
    count: usize,
    mut parse: impl FnMut(&mut B, usize) -> Av2CodecResult<T>,
) -> Av2CodecResult<Vec<T>> {
    debug_assert!(count <= MAX_NUM_ATLAS_SEGMENTS);
    let mut values = Vec::new();
    values
        .try_reserve_exact(count)
        .map_err(|source| Av2CodecError::Allocation { count, source })?;
    for i in 0..count {
        values.push(b.scope_indexed(scope, i as u32, |b| parse(b, i))?);
    }
    Ok(values)
}

fn storage<T>(items: &Vec<T>) -> usize {
    items.capacity() * size_of::<T>()
}

/// Atlas identifier and the complete representation selected by Table 6.11.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "atlas_segment_info_obu", spec = media_standards::AV2, syntax = "5.9", semantics = "6.9.1")]
#[wire_scope(
    ats_enhanced_atlas_info,
    syntax = "5.9.2",
    semantics = "6.9.3",
    doc = "Region grid and its mapping to segments."
)]
#[wire_scope(
    ats_basic_info,
    syntax = "5.9.5",
    semantics = "6.9.6",
    doc = "Directly placed rectangles, optionally associated with input streams."
)]
#[wire_scope(
    ats_multistream_info,
    syntax = "5.9.3",
    semantics = "6.9.4",
    doc = "Global composition of independent streams."
)]
#[wire_scope(
    ats_multistream_with_alpha_info,
    syntax = "5.9.4",
    semantics = "6.9.5",
    doc = "Global composition with optional alpha segments."
)]
#[wire_scope(
    ats_label_segment_info,
    syntax = "5.9.1",
    semantics = "6.9.2",
    doc = "Assignment of segment identifiers."
)]
#[wire_scope(
    label,
    syntax = "5.9.1",
    semantics = "6.9.2",
    doc = "Explicit label of one segment in signalling order."
)]
#[wire_transient(
    ats_signaled_atlas_segment_ids_flag,
    domain = Flag,
    syntax = "5.9.1",
    semantics = "6.9.2",
    doc = "Explicit labels replace the implicit segment indices."
)]
#[wire_computed(atlas_width, domain = Numeric, doc = "Width of the atlas canvas in samples.")]
#[wire_computed(atlas_height, domain = Numeric, doc = "Height of the atlas canvas in samples.")]
#[wire_computed(
    num_segments,
    domain = Numeric,
    doc = "Number of segments to label in the selected layout."
)]
pub struct Av2AtlasSegment {
    /// Three-bit identifier of this atlas within its extended layer.
    #[wire(domain = Identifier)]
    pub atlas_segment_id: u8,
    /// Mode code and its corresponding spatial layout.
    #[wire(rename = "ats_atlas_segment_mode_idc", values = Av2AtlasMode)]
    pub layout: Av2AtlasLayout,
    /// Explicit segment labels in order. Absent when each label equals its index.
    #[wire(rename = "ats_atlas_segment_id", syntax = "5.9.1", semantics = "6.9.2", domain = Identifier)]
    pub segment_ids: Option<Vec<u8>>,
}

/// The presence of the alpha signalling flag distinguishes the two multistream modes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Av2AtlasLayout {
    Enhanced(Av2EnhancedAtlas),
    Basic(Av2BasicAtlas),
    Single(Av2SingleAtlas),
    Multistream(Av2MultistreamAtlas),
}

/// A single segment filling the nominal canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_single_atlas", spec = media_standards::AV2, syntax = "5.9", semantics = "6.9.1")]
pub struct Av2SingleAtlas {
    /// Nominal canvas width minus one.
    #[wire(domain = Numeric)]
    pub ats_nominal_width_minus_1: u32,
    /// Nominal canvas height minus one.
    #[wire(domain = Numeric)]
    pub ats_nominal_height_minus_1: u32,
}

impl fmt::Debug for Av2AtlasSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Av2AtlasSegment")
            .field("atlas_segment_id", &self.atlas_segment_id)
            .field("mode", &self.mode())
            .field("dimensions", &self.dimensions())
            .field("segment_count", &self.segment_count())
            .field("explicit_ids", &self.segment_ids.is_some())
            .finish_non_exhaustive()
    }
}

impl Av2AtlasSegment {
    pub(crate) fn parse<B: BitCursor>(b: &mut B, header: Av2ObuHeader) -> Av2CodecResult<Self> {
        let f = Self::F;
        let atlas_segment_id = b.u8_bits(f.atlas_segment_id, ATLAS_ID_BITS)?;
        let code = bounded_uvlc(
            b,
            f.layout,
            f.layout.descriptor().name,
            u32::from(Av2AtlasMode::MultistreamAlpha.as_u8()),
        )?;
        let mode = Av2AtlasMode::try_from(code as u8)?;
        let layout = match mode {
            Av2AtlasMode::Enhanced => Av2AtlasLayout::Enhanced(
                b.scope(f.ats_enhanced_atlas_info, Av2EnhancedAtlas::parse)?,
            ),
            Av2AtlasMode::Basic => {
                Av2AtlasLayout::Basic(b.scope(f.ats_basic_info, Av2BasicAtlas::parse)?)
            }
            Av2AtlasMode::Single => {
                let single = Av2SingleAtlas::F;
                Av2AtlasLayout::Single(Av2SingleAtlas {
                    ats_nominal_width_minus_1: uvlc(b, single.ats_nominal_width_minus_1)?,
                    ats_nominal_height_minus_1: uvlc(b, single.ats_nominal_height_minus_1)?,
                })
            }
            Av2AtlasMode::Multistream | Av2AtlasMode::MultistreamAlpha => {
                if header.xlayer_id() != GLOBAL_XLAYER_ID {
                    return Err(b.field_error(
                        f.layout,
                        Av2CodecError::invalid(f.layout.descriptor().name, code),
                    ));
                }
                let alpha = mode == Av2AtlasMode::MultistreamAlpha;
                let scope = if alpha {
                    f.ats_multistream_with_alpha_info
                } else {
                    f.ats_multistream_info
                };
                Av2AtlasLayout::Multistream(
                    b.scope(scope, |b| Av2MultistreamAtlas::parse(b, alpha))?,
                )
            }
        };
        let mut atlas = Self {
            atlas_segment_id,
            layout,
            segment_ids: None,
        };
        let count = atlas.segment_count();
        if B::TRACING {
            let (width, height) = atlas.dimensions();
            b.computed(f.atlas_width, || (SyntaxValue::UInt(width), None));
            b.computed(f.atlas_height, || (SyntaxValue::UInt(height), None));
        }
        b.computed(f.num_segments, || (SyntaxValue::UInt(count as u64), None));
        atlas.segment_ids = b.scope(f.ats_label_segment_info, |b| {
            if !b.bit(f.ats_signaled_atlas_segment_ids_flag)? {
                return Ok(None);
            }
            entries(b, f.label, count, |b, _| {
                Ok(b.u8_bits(f.segment_ids, SEGMENT_ID_BITS)?)
            })
            .map(Some)
        })?;
        Ok(atlas)
    }

    pub fn mode(&self) -> Av2AtlasMode {
        match &self.layout {
            Av2AtlasLayout::Enhanced(_) => Av2AtlasMode::Enhanced,
            Av2AtlasLayout::Basic(_) => Av2AtlasMode::Basic,
            Av2AtlasLayout::Single(_) => Av2AtlasMode::Single,
            Av2AtlasLayout::Multistream(m) if m.ats_msi_alpha_segments_present_flag.is_some() => {
                Av2AtlasMode::MultistreamAlpha
            }
            Av2AtlasLayout::Multistream(_) => Av2AtlasMode::Multistream,
        }
    }

    /// An enhanced canvas can span up to 64 independently coded UVLC dimensions.
    pub fn dimensions(&self) -> (u64, u64) {
        match &self.layout {
            Av2AtlasLayout::Enhanced(e) => e.grid.dimensions(),
            Av2AtlasLayout::Basic(b) => (b.ats_width.into(), b.ats_height.into()),
            Av2AtlasLayout::Single(s) => (
                u64::from(s.ats_nominal_width_minus_1) + 1,
                u64::from(s.ats_nominal_height_minus_1) + 1,
            ),
            Av2AtlasLayout::Multistream(m) => (m.ats_msi_width.into(), m.ats_msi_height.into()),
        }
    }

    pub fn segment_count(&self) -> usize {
        match &self.layout {
            Av2AtlasLayout::Enhanced(e) => e.segment_count(),
            Av2AtlasLayout::Basic(b) => b.segments.len(),
            Av2AtlasLayout::Single(_) => 1,
            Av2AtlasLayout::Multistream(m) => m.segments.len(),
        }
    }

    /// AtlasSegmentIndexToID in §5.9.1, including the implicit identity mapping.
    pub fn segment_id(&self, index: usize) -> Option<u8> {
        match &self.segment_ids {
            Some(ids) => ids.get(index).copied(),
            None if index < self.segment_count() => u8::try_from(index).ok(),
            None => None,
        }
    }

    /// AtlasSegmentIDToIndex in §5.9.1 assigns in signalling order. Unlike
    /// input stream IDs, labels have no uniqueness constraint in §6.9.2.
    pub fn segment_index(&self, id: u8) -> Option<usize> {
        match &self.segment_ids {
            Some(ids) => ids.iter().rposition(|&value| value == id),
            None => (usize::from(id) < self.segment_count()).then_some(usize::from(id)),
        }
    }

    /// Additional storage held by the decoded syntax, excluding the OBU payload.
    pub fn retained_heap_bytes(&self) -> usize {
        let layout = match &self.layout {
            Av2AtlasLayout::Enhanced(e) => e.retained_heap_bytes(),
            Av2AtlasLayout::Basic(b) => storage(&b.segments),
            Av2AtlasLayout::Single(_) => 0,
            Av2AtlasLayout::Multistream(m) => storage(&m.segments),
        };
        layout + self.segment_ids.as_ref().map_or(0, storage)
    }
}
