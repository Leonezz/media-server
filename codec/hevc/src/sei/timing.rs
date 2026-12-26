//! ITU-T H.265 (07/2024) D.2.3, D.3.3 and E.3.1. The first base-layer
//! slice selects the SPS used to interpret this picture's prefix SEI.
//! Association with neighbouring pictures is a presentation-order decision.

use codec_h26x::{SeiError, SeiReader, SeiRemainder};
use wire_codec::{
    BitCursor, BitOrder, BitSpan, InspectLabel, WireCodecError, WireCodecResult, WireSchema,
};

use super::{
    ACTIVE_PARAMETER_SETS, BUFFERING_PERIOD, PICTURE_TIMING, PictureTiming, UNIT_BUDGET,
    active_parameter_sets, buffering_period, buffering_sps, pic_timing,
};
use crate::{
    params::{HevcSpsId, HevcVps, HevcVpsId},
    slice::SliceSps,
    vui::Hrd,
};

/// Display structure. Previous and next refer to output order, not bitstream order.
#[derive(Clone, Copy, Debug, Eq, PartialEq, InspectLabel)]
#[inspect(table = "hevc.pic_struct", spec = media_standards::H265_V10, clause = "Table D.2")]
#[repr(u8)]
pub enum PictureStructure {
    /// Progressive frame.
    #[inspect(value = 0)]
    Frame = 0,
    /// One top field without an association hint.
    #[inspect(value = 1)]
    Top = 1,
    /// One bottom field without an association hint.
    #[inspect(value = 2)]
    Bottom = 2,
    /// A frame displayed top field first.
    #[inspect(value = 3)]
    TopBottom = 3,
    /// A frame displayed bottom field first.
    #[inspect(value = 4)]
    BottomTop = 4,
    /// Display the top field of this frame twice.
    #[inspect(value = 5)]
    TopBottomTop = 5,
    /// Display the bottom field of this frame twice.
    #[inspect(value = 6)]
    BottomTopBottom = 6,
    /// Two consecutive displays at the fixed frame refresh interval.
    #[inspect(value = 7)]
    FrameDoubling = 7,
    /// Three consecutive displays at the fixed frame refresh interval.
    #[inspect(value = 8)]
    FrameTripling = 8,
    /// A top field associated with the previous bottom field.
    #[inspect(value = 9)]
    TopWithPrevious = 9,
    /// A bottom field associated with the previous top field.
    #[inspect(value = 10)]
    BottomWithPrevious = 10,
    /// A top field associated with the next bottom field.
    #[inspect(value = 11)]
    TopWithNext = 11,
    /// A bottom field associated with the next top field.
    #[inspect(value = 12)]
    BottomWithNext = 12,
}

impl TryFrom<u8> for PictureStructure {
    type Error = WireCodecError;

    fn try_from(code: u8) -> Result<Self, Self::Error> {
        use PictureStructure::*;
        match code {
            0 => Ok(Frame),
            1 => Ok(Top),
            2 => Ok(Bottom),
            3 => Ok(TopBottom),
            4 => Ok(BottomTop),
            5 => Ok(TopBottomTop),
            6 => Ok(BottomTopBottom),
            7 => Ok(FrameDoubling),
            8 => Ok(FrameTripling),
            9 => Ok(TopWithPrevious),
            10 => Ok(BottomWithPrevious),
            11 => Ok(TopWithNext),
            12 => Ok(BottomWithNext),
            _ => Err(WireCodecError::InvalidData("reserved HEVC pic_struct")),
        }
    }
}

impl From<PictureStructure> for u8 {
    fn from(value: PictureStructure) -> u8 {
        value as u8
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, InspectLabel)]
#[inspect(table = "hevc.source_scan_type", spec = media_standards::H265_V10, clause = "Annex D.3.3")]
#[repr(u8)]
pub enum SourceScanType {
    /// The source is interlaced.
    #[inspect(value = 0)]
    Interlaced = 0,
    /// The source is progressive.
    #[inspect(value = 1)]
    Progressive = 1,
    /// The scan type is not specified.
    #[inspect(value = 2)]
    Unspecified = 2,
}

impl TryFrom<u8> for SourceScanType {
    type Error = WireCodecError;

    fn try_from(code: u8) -> Result<Self, Self::Error> {
        match code {
            0 => Ok(Self::Interlaced),
            1 => Ok(Self::Progressive),
            2 => Ok(Self::Unspecified),
            _ => Err(WireCodecError::InvalidData(
                "reserved HEVC source_scan_type",
            )),
        }
    }
}

impl From<SourceScanType> for u8 {
    fn from(value: SourceScanType) -> u8 {
        value as u8
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex D.2.3", semantics = "Annex D.3.3")]
pub struct FrameFieldInfo {
    /// How to display this picture, including repeated elements and field association.
    #[wire(values = PictureStructure)]
    pub pic_struct: PictureStructure,
    /// Scan type of the source, independent of the coded picture structure.
    #[wire(values = SourceScanType)]
    pub source_scan_type: SourceScanType,
    /// This picture duplicates a previous picture in output order.
    pub duplicate_flag: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LocatedInfo {
    pub info: FrameFieldInfo,
    /// The seven frame/field bits relative to the prefix EBSP after the NAL header.
    pub span: BitSpan,
}

impl LocatedInfo {
    pub(super) fn read(b: &mut SeiReader<'_>) -> WireCodecResult<Self> {
        let f = FrameFieldInfo::F;
        let start = b.current_pos();
        let info = FrameFieldInfo {
            pic_struct: b.try_map_bits(f.pic_struct, 4, |v| PictureStructure::try_from(v as u8))?,
            source_scan_type: b
                .try_map_bits(f.source_scan_type, 2, |v| SourceScanType::try_from(v as u8))?,
            duplicate_flag: b.bit(f.duplicate_flag)?,
        };
        Ok(Self {
            info,
            span: BitSpan {
                start,
                end: b.current_pos(),
                effective_bits: 7,
                bit_order: BitOrder::Msb0,
            },
        })
    }
}

/// Timing syntax from the active SPS and layer bounds from its VPS, if present.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TimingContext {
    layers: Option<Layers>,
    field_sequence: bool,
    vps_id: HevcVpsId,
    sps_id: HevcSpsId,
    frame_info: bool,
    hrd: Option<Hrd>,
    pic_size_in_ctbs: u64,
}

// H.265 §7.4.3.1. MaxLayersMinus1 = Min(62, vps_max_layers_minus1).
pub(super) const MAX_LAYERS: usize = 63;

/// The VPS facts needed to interpret D.2.21 at this particular slice.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Layers {
    pub(super) internal: bool,
    pub(super) available: bool,
    pub(super) last: u8,
}

impl From<&HevcVps> for Layers {
    fn from(vps: &HevcVps) -> Self {
        Self {
            internal: vps.base_layer_internal_flag,
            available: vps.base_layer_available_flag,
            last: vps.max_layers_minus1.get().min((MAX_LAYERS - 1) as u8),
        }
    }
}

impl TimingContext {
    pub(crate) fn from_sps(sps: &SliceSps, layers: Option<Layers>) -> Self {
        Self {
            layers,
            field_sequence: sps.vui.field_seq_flag,
            vps_id: sps.sps.vps_id,
            sps_id: sps.sps.sps_id,
            frame_info: sps.vui.frame_field_info_present_flag,
            hrd: sps.vui.hrd,
            pic_size_in_ctbs: sps.pic_size_in_ctbs,
        }
    }

    pub fn field_sequence(self) -> bool {
        self.field_sequence
    }

    pub fn expects_info(self) -> bool {
        self.frame_info
    }

    pub(super) fn layout(self) -> Option<PictureTiming> {
        let delays = self.hrd.map(|hrd| hrd.delays);
        let du_info = delays
            .and_then(|d| d.sub_pic)
            .is_some_and(|s| s.in_pic_timing);
        (self.frame_info || delays.is_some()).then_some(PictureTiming {
            frame_info: self.frame_info,
            delays,
            max_units: if du_info { self.pic_size_in_ctbs } else { 0 },
        })
    }

    /// Visit a complete base-layer prefix EBSP. A malformed tail or a
    /// conflicting second declaration invalidates this NAL as a source.
    pub fn read_prefix(
        self,
        ebsp: &[u8],
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Option<LocatedInfo>, SeiError> {
        let Some(layout) = self.layout().filter(|layout| layout.frame_info) else {
            return Ok(None);
        };
        let mut units = UNIT_BUDGET;
        let mut found: Option<LocatedInfo> = None;
        codec_h26x::visit_sei(ebsp, cancelled, |b, payload| {
            match payload.kind {
                BUFFERING_PERIOD => {
                    if buffering_sps(b)? != self.sps_id.get() {
                        return Err(WireCodecError::InvalidData(
                            "buffering period disagrees with the slice SPS",
                        ));
                    }
                    let hrd = self
                        .hrd
                        .ok_or(WireCodecError::InvalidData("buffering period without HRD"))?;
                    buffering_period(b, hrd, &mut units)?;
                }
                ACTIVE_PARAMETER_SETS => {
                    let (active, layers) = active_parameter_sets(b, |vps| {
                        (vps == self.vps_id).then_some(self.layers).flatten()
                    })?;
                    if active.base(layers) != Some((self.vps_id, self.sps_id)) {
                        return Err(WireCodecError::InvalidData(
                            "ambiguous or inconsistent active parameter sets",
                        ));
                    }
                }
                PICTURE_TIMING => {
                    if let Some(next) = pic_timing(b, layout, &mut units)? {
                        if found.is_some_and(|old| old.info != next.info) {
                            return Err(WireCodecError::InvalidData(
                                "conflicting HEVC picture timing",
                            ));
                        }
                        found.get_or_insert(next);
                    }
                }
                _ => return Ok(SeiRemainder::Opaque),
            }
            Ok(SeiRemainder::Extension)
        })?;
        Ok(found)
    }
}
