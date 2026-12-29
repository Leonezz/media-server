//! Tools preceding the first channel of a two-channel FD core.
use wire_codec::{BitCursor, InspectLabel, MsbBitCursor, WireSchema};

use super::{
    AACCodecError, AACCodecResult, ComplexPrediction, CoreContext, IcsInfo, Side, TimeWarp,
    TnsData, window::BandTable,
};
use crate::mpeg4_configuration::usac_specific_config::StereoConfig;

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 28", semantics = "6.2.8")]
#[wire_transient(common_tw, doc = "Both channels share time-warp data.")]
pub struct StereoTools {
    /// TNS signalling for at least one channel.
    #[wire(rename = "tns_active")]
    pub tns: Option<StereoTns>,
    /// Window and stereo coding tools shared by both streams.
    #[wire(rename = "common_window")]
    pub window: Option<CommonWindow>,
    /// Shared time-warp data, including an explicitly absent curve.
    pub tw_data: Option<TimeWarp>,
}

impl StereoTools {
    pub(super) fn read(
        b: &mut impl MsbBitCursor,
        table: BandTable,
        context: CoreContext<'_>,
        stereo: StereoConfig,
        tw_mdct: bool,
        independent: bool,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let active = b.bit(f.tns)?;
        let window = b
            .bit(f.window)?
            .then(|| CommonWindow::read(b, table, context, stereo, independent))
            .transpose()?;
        let tw_data = (tw_mdct && b.bit(f.common_tw)?)
            .then(|| b.scope(f.tw_data, TimeWarp::read))
            .transpose()?;
        let tns = active
            .then(|| StereoTns::read(b, table, window.as_ref()))
            .transpose()?;
        Ok(Self {
            tns,
            window,
            tw_data,
        })
    }

    pub(super) fn local_tns(&self, side: Side) -> bool {
        self.tns.as_ref().is_some_and(|t| {
            matches!(
                (&t.placement, side),
                (TnsPlacement::Both, _)
                    | (TnsPlacement::Left, Side::First)
                    | (TnsPlacement::Right, Side::Second)
            )
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 28", semantics = "6.2.8")]
#[wire_transient(
    common_max_sfb,
    doc = "Use the first channel's band count for the second channel."
)]
#[wire_scope(ms_group, doc = "Mid/side mask for one window group.")]
#[wire_scope(cplx_pred_data, doc = "Complex stereo prediction data.")]
pub struct CommonWindow {
    /// Sequence, shape, grouping and first-channel band count.
    pub ics_info: IcsInfo,
    /// Separate right-channel limit, present when common_max_sfb is zero.
    #[wire(reference(spec = media_standards::ISO_23003_7_2022, clause = "4.3.4.2.7", role = constraint))]
    pub max_sfb1: Option<u8>,
    /// Stereo coding selection and any explicitly signalled parameters.
    #[wire(rename = "ms_mask_present", values = MaskCode)]
    pub mask: StereoMask,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StereoMask {
    None,
    PerBand(Vec<MidSideGroup>),
    All,
    /// Table 28 omits prediction data for a nonzero stereoConfigIndex.
    Complex(Option<ComplexPrediction>),
}

/// The fourth code is defined in USAC, while the GA AAC field reserves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "aac.usac.ms_mask_present", spec = media_standards::ISO_23003_3_2020, clause = "Table 122")]
#[repr(u8)]
enum MaskCode {
    None = 0,
    PerBand = 1,
    All = 2,
    Complex = 3,
}

impl TryFrom<u8> for MaskCode {
    type Error = AACCodecError;
    fn try_from(value: u8) -> AACCodecResult<Self> {
        match value {
            0 => Ok(Self::None),
            1 => Ok(Self::PerBand),
            2 => Ok(Self::All),
            3 => Ok(Self::Complex),
            _ => Err(AACCodecError::InvalidSyntax("invalid USAC stereo mask")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 28", semantics = "7.7.1")]
#[wire_scope(sfb, doc = "Scalefactor band in this group.")]
pub struct MidSideGroup {
    /// Per-band mid/side stereo selection.
    pub ms_used: Vec<bool>,
}

impl CommonWindow {
    pub(crate) fn info(&self, side: Side) -> IcsInfo {
        let mut info = self.ics_info;
        if side == Side::Second {
            info.max_sfb = self.max_sfb1.unwrap_or(info.max_sfb);
        }
        info
    }

    fn read(
        b: &mut impl MsbBitCursor,
        table: BandTable,
        context: CoreContext<'_>,
        stereo: StereoConfig,
        independent: bool,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let ics_info = b.scope(f.ics_info, |b| IcsInfo::read(b, table, false))?;
        let max_sfb1 = (!b.bit(f.common_max_sfb)?)
            .then(|| table.max_sfb(b, f.max_sfb1, ics_info.is_short()))
            .transpose()?;
        let bands = ics_info.max_sfb.max(max_sfb1.unwrap_or(ics_info.max_sfb));
        let groups = ics_info.groups();
        let code = b.try_map_bits(f.mask, 2, |v| MaskCode::try_from(v as u8))?;
        let mask = match code {
            MaskCode::None => StereoMask::None,
            MaskCode::All => StereoMask::All,
            MaskCode::PerBand => {
                let mut data = Vec::with_capacity(groups.into());
                for g in 0..groups {
                    data.push(
                        b.scope_indexed(f.ms_group, g.into(), |b| MidSideGroup::read(b, bands))?,
                    );
                }
                StereoMask::PerBand(data)
            }
            MaskCode::Complex => StereoMask::Complex(
                (stereo == StereoConfig::Regular)
                    .then(|| {
                        b.scope(f.cplx_pred_data, |b| {
                            ComplexPrediction::read(b, context, ics_info, bands, independent)
                        })
                    })
                    .transpose()?,
            ),
        };
        Ok(Self {
            ics_info,
            max_sfb1,
            mask,
        })
    }
}

impl MidSideGroup {
    fn read(b: &mut impl BitCursor, bands: u8) -> AACCodecResult<Self> {
        let f = &Self::F;
        let mut ms_used = Vec::with_capacity(bands.into());
        for band in 0..bands {
            ms_used.push(b.scope_indexed(f.sfb, band.into(), |b| b.bit(f.ms_used))?);
        }
        Ok(Self { ms_used })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 28", semantics = "7.8.2")]
#[wire_scope(tns_data, doc = "One TNS filter set shared by both channels.")]
#[wire_transient(tns_present_both, doc = "Both streams carry separate TNS data.")]
#[wire_transient(
    tns_data_present,
    doc = "Only the right stream carries TNS data when set."
)]
pub struct StereoTns {
    /// Location of the filter sets for the channel pair.
    #[wire(rename = "common_tns")]
    pub placement: TnsPlacement,
    /// Filter left and right signals after upmix when set.
    pub tns_on_lr: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TnsPlacement {
    Shared(TnsData),
    Both,
    Left,
    Right,
}

impl StereoTns {
    fn read(
        b: &mut impl BitCursor,
        table: BandTable,
        window: Option<&CommonWindow>,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let shared = match window {
            Some(window) if b.bit(f.placement)? => Some(window.ics_info),
            _ => None,
        };
        let tns_on_lr = b.bit(f.tns_on_lr)?;
        let placement = if let Some(info) = shared {
            TnsPlacement::Shared(b.scope(f.tns_data, |b| TnsData::read(b, table, info))?)
        } else if b.bit(f.tns_present_both)? {
            TnsPlacement::Both
        } else if b.bit(f.tns_data_present)? {
            TnsPlacement::Right
        } else {
            TnsPlacement::Left
        };
        Ok(Self {
            placement,
            tns_on_lr,
        })
    }
}
