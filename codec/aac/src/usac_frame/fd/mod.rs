//! Leading frequency-domain channel up to the arithmetic spectral data.
//! The position of the second channel depends on decoding the first.
mod delta;
mod prediction;
mod stereo;
mod tns;
mod window;

use wire_codec::{BitCursor, MsbBitCursor, WireSchema};

use super::{AACCodecError, AACCodecResult, UsacConfig};
use crate::mpeg4_configuration::usac_specific_config::{CoreConfig, StereoConfig};
pub use delta::{ScaleFactorGroup, ScaleFactors};
pub use prediction::{ComplexPrediction, PredictionDelta, PredictionDirection, PredictionUsage};
pub use stereo::{CommonWindow, MidSideGroup, StereoMask, StereoTns, StereoTools, TnsPlacement};
pub use tns::{TnsCoefficients, TnsData, TnsFilter, TnsWindow};
use window::BandTable;
pub use window::{IcsInfo, TimeWarp};

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 27", semantics = "6.2.7")]
#[wire_scope(
    stereo_core_tool_info,
    doc = "Tools for a pair of frequency-domain channels."
)]
pub struct FdPrefix {
    /// Standalone TNS signal or the shared stereo header.
    #[wire(rename = "tns_data_present")]
    pub tools: FdTools,
    /// The first coded channel in bitstream order.
    pub fd_channel_stream: FdChannel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FdTools {
    /// A single core channel, or an FD channel paired with LPD.
    Individual { tns_data_present: bool },
    /// Both core channels use FD coding.
    Stereo(StereoTools),
}

impl FdPrefix {
    pub(super) fn read(
        b: &mut impl MsbBitCursor,
        config: &UsacConfig,
        core: CoreConfig,
        stereo: Option<StereoConfig>,
        independent: bool,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let table = BandTable::new(config);
        let tools = if let Some(index) = stereo {
            FdTools::Stereo(b.scope(f.stereo_core_tool_info, |b| {
                StereoTools::read(b, table, index, core.tw_mdct, independent)
            })?)
        } else {
            FdTools::Individual {
                tns_data_present: b.bit(f.tools)?,
            }
        };
        let fd_channel_stream = b.scope(f.fd_channel_stream, |b| {
            FdChannel::read(b, table, ChannelTools::Core(core, &tools), independent)
        })?;
        Ok(Self {
            tools,
            fd_channel_stream,
        })
    }
}

/// LFE has neither a mode bit nor a transmitted TNS selector (Table 24).
enum ChannelTools<'a> {
    Core(CoreConfig, &'a FdTools),
    Lfe,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 29", semantics = "6.2.9")]
#[wire_scope(
    ac_spectral_data,
    doc = "Arithmetic coding control before spectral data."
)]
pub struct FdChannel {
    /// Reference scalefactor for the first band.
    pub global_gain: u8,
    /// Noise parameters when enabled by the configuration.
    pub noise_filling: Option<NoiseFilling>,
    /// Local window, absent when the pair shares window information.
    pub ics_info: Option<IcsInfo>,
    /// Local time warp, absent when disabled or signalled for both channels.
    pub tw_data: Option<TimeWarp>,
    /// Huffman-coded differences for the channel's own active bands.
    pub scale_factor_data: ScaleFactors,
    /// Local filter sets, absent when shared or inactive.
    pub tns_data: Option<TnsData>,
    /// Only dependent frames transmit this reset flag.
    #[wire(reference(spec = media_standards::ISO_23003_3_2020, clause = "Table 34", role = constraint))]
    pub arith_reset_flag: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 29", semantics = "6.2.9")]
pub struct NoiseFilling {
    /// Noise amplitude index.
    pub noise_level: u8,
    /// Offset applied to the scalefactor of noise-filled bands.
    pub noise_offset: u8,
}

impl NoiseFilling {
    fn read(b: &mut impl BitCursor) -> AACCodecResult<Self> {
        Ok(Self {
            noise_level: b.u8_bits(Self::F.noise_level, 3)?,
            noise_offset: b.u8_bits(Self::F.noise_offset, 5)?,
        })
    }
}

impl FdChannel {
    pub(super) fn lfe(
        b: &mut impl MsbBitCursor,
        config: &UsacConfig,
        independent: bool,
    ) -> AACCodecResult<Self> {
        Self::read(b, BandTable::new(config), ChannelTools::Lfe, independent)
    }

    fn read(
        b: &mut impl MsbBitCursor,
        table: BandTable,
        tools: ChannelTools<'_>,
        independent: bool,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let (noise, local_warp, shared, local_tns) = match tools {
            ChannelTools::Lfe => (false, false, None, false),
            ChannelTools::Core(core, FdTools::Individual { tns_data_present }) => {
                (core.noise_filling, core.tw_mdct, None, *tns_data_present)
            }
            ChannelTools::Core(core, FdTools::Stereo(pair)) => (
                core.noise_filling,
                core.tw_mdct && pair.tw_data.is_none(),
                pair.window.as_ref().map(|w| w.ics_info),
                pair.first_tns(),
            ),
        };
        let global_gain = b.u8_bits(f.global_gain, 8)?;
        let noise_filling = noise
            .then(|| b.scope(f.noise_filling, NoiseFilling::read))
            .transpose()?;
        let (ics_info, active) = if let Some(info) = shared {
            (None, info)
        } else {
            let info = b.scope(f.ics_info, |b| {
                IcsInfo::read(b, table, matches!(tools, ChannelTools::Lfe))
            })?;
            (Some(info), info)
        };
        let tw_data = local_warp
            .then(|| b.scope(f.tw_data, TimeWarp::read))
            .transpose()?;
        let scale_factor_data = b.scope(f.scale_factor_data, |b| {
            ScaleFactors::read(b, active, global_gain)
        })?;
        let tns_data = local_tns
            .then(|| b.scope(f.tns_data, |b| TnsData::read(b, table, active)))
            .transpose()?;
        let arith_reset_flag = (!independent)
            .then(|| b.scope(f.ac_spectral_data, |b| b.bit(f.arith_reset_flag)))
            .transpose()?;
        Ok(Self {
            global_gain,
            noise_filling,
            ics_info,
            tw_data,
            scale_factor_data,
            tns_data,
            arith_reset_flag,
        })
    }
}
