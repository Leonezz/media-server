//! Frequency-domain streams use individual arithmetic histories and may
//! share stereo tools without sharing their active band counts.
mod delta;
mod prediction;
mod stereo;
mod tns;
mod window;

use wire_codec::{BitCursor, MsbBitCursor, SyntaxValue, WireSchema};

use super::{
    AACCodecError, AACCodecResult, FacData, SpectralWindow, Spectrum, UsacConfig,
    history::{CoreContext, Previous, Side},
    spectral::{Geometry, Model},
};
use crate::mpeg4_configuration::usac_specific_config::{CoreConfig, StereoConfig};
pub use delta::{ScaleFactorGroup, ScaleFactors};
pub use prediction::{ComplexPrediction, PredictionDelta, PredictionDirection, PredictionUsage};
pub use stereo::{CommonWindow, MidSideGroup, StereoMask, StereoTns, StereoTools, TnsPlacement};
pub use tns::{TnsCoefficients, TnsData, TnsFilter, TnsWindow};
pub(crate) use window::BandTable;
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
        context: CoreContext<'_>,
        side: Side,
        core: CoreConfig,
        stereo: Option<StereoConfig>,
        independent: bool,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let table = BandTable::new(context.config);
        let tools = if let Some(index) = stereo {
            FdTools::Stereo(b.scope(f.stereo_core_tool_info, |b| {
                StereoTools::read(b, table, context, index, core.tw_mdct, independent)
            })?)
        } else {
            FdTools::Individual {
                tns_data_present: b.bit(f.tools)?,
            }
        };
        let fd_channel_stream = b.scope(f.fd_channel_stream, |b| {
            FdChannel::read(
                b,
                table,
                ChannelTools::Core(core, &tools, side),
                independent,
                context.history(side),
            )
        })?;
        Ok(Self {
            tools,
            fd_channel_stream,
        })
    }

    pub(super) fn read_right(
        &self,
        b: &mut impl MsbBitCursor,
        context: CoreContext<'_>,
        core: CoreConfig,
        independent: bool,
    ) -> AACCodecResult<FdChannel> {
        b.scope(Self::F.fd_channel_stream, |b| {
            FdChannel::read(
                b,
                BandTable::new(context.config),
                ChannelTools::Core(core, &self.tools, Side::Second),
                independent,
                context.history(Side::Second),
            )
        })
    }
}

/// LFE has neither a mode bit nor a transmitted TNS selector (Table 24).
enum ChannelTools<'a> {
    Core(CoreConfig, &'a FdTools, Side),
    Lfe,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 29", semantics = "6.2.9")]
#[wire_transient(fac_data_present, reference(spec=media_standards::ISO_23003_7_2022,clause="4.3.4.2.1",role=constraint), doc="The channel carries forward aliasing cancellation data.")]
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
    /// Arithmetic control and quantized windows before the transition FAC.
    pub ac_spectral_data: AcSpectralData,
    /// Transition from ACELP. The flag is available only after a complete spectrum.
    pub fac_data: Option<FacData>,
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
    /// All fields including the transition flag were consumed.
    pub fn is_complete(&self) -> bool {
        matches!(self.ac_spectral_data.spectrum, Spectrum::Decoded(_))
    }

    pub(super) fn lfe(
        b: &mut impl MsbBitCursor,
        context: CoreContext<'_>,
        independent: bool,
    ) -> AACCodecResult<Self> {
        Self::read(
            b,
            BandTable::new(context.config),
            ChannelTools::Lfe,
            independent,
            context.history(Side::First),
        )
    }

    fn read(
        b: &mut impl MsbBitCursor,
        table: BandTable,
        tools: ChannelTools<'_>,
        independent: bool,
        previous: Previous<'_>,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let (noise, local_warp, shared, local_tns) = match tools {
            ChannelTools::Lfe => (false, false, None, false),
            ChannelTools::Core(core, FdTools::Individual { tns_data_present }, _) => {
                (core.noise_filling, core.tw_mdct, None, *tns_data_present)
            }
            ChannelTools::Core(core, FdTools::Stereo(pair), side) => (
                core.noise_filling,
                core.tw_mdct && pair.tw_data.is_none(),
                pair.window.as_ref().map(|w| w.info(side)),
                pair.local_tns(side),
            ),
        };
        let global_gain = b.u8_bits(f.global_gain, 8)?;
        let noise_filling = noise
            .then(|| b.scope(f.noise_filling, NoiseFilling::read))
            .transpose()?;
        let lfe = matches!(tools, ChannelTools::Lfe);
        let (ics_info, active) = if let Some(info) = shared {
            (None, info)
        } else {
            let info = b.scope(f.ics_info, |b| IcsInfo::read(b, table, lfe))?;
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
        let ac_spectral_data = b.scope(f.ac_spectral_data, |b| {
            AcSpectralData::read(
                b,
                table.geometry(active, lfe),
                active,
                independent,
                previous.window(),
            )
        })?;
        let fac_data = if matches!(ac_spectral_data.spectrum, Spectrum::Decoded(_))
            && b.bit(f.fac_data_present)?
        {
            if lfe {
                return Err(b.field_error(
                    f.fac_data_present,
                    AACCodecError::InvalidSyntax("unexpected FAC in USAC LFE channel"),
                ));
            }
            if !previous.permits_fac() {
                return Err(b.field_error(
                    f.fac_data_present,
                    AACCodecError::InvalidSyntax("unexpected FAC after USAC FD or TCX"),
                ));
            }
            Some(b.scope(f.fac_data, |b| {
                FacData::read(b, table.core_samples(), active.is_short())
            })?)
        } else {
            None
        };
        Ok(Self {
            global_gain,
            noise_filling,
            ics_info,
            tw_data,
            scale_factor_data,
            tns_data,
            ac_spectral_data,
            fac_data,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 34", semantics = "6.2.9.2.4")]
#[wire_computed(
    previous_window_missing,
    local,
    doc = "A prior window is needed to locate the rest of this channel."
)]
pub struct AcSpectralData {
    /// Only dependent frames transmit this reset flag.
    pub arith_reset_flag: Option<bool>,
    /// One set of pairs per transform window, independent of window grouping.
    #[wire(rename = "arith_data")]
    pub spectrum: Spectrum,
}

impl AcSpectralData {
    fn read(
        b: &mut impl MsbBitCursor,
        geometry: Geometry,
        info: IcsInfo,
        independent: bool,
        previous: Option<Model<'_>>,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let arith_reset_flag = (!independent)
            .then(|| b.bit(f.arith_reset_flag))
            .transpose()?;
        let reset = arith_reset_flag.unwrap_or(true);
        // With zero coded lines arith_finish sets all contexts to one
        // without examining the old model or reading a single bit.
        let spectrum = if !reset && previous.is_none() && geometry.coded != 0 {
            b.computed(f.previous_window_missing, || {
                (SyntaxValue::Bool(true), None)
            });
            Spectrum::NeedsPreviousWindow
        } else {
            let count = if info.is_short() {
                window::SHORT_WINDOWS
            } else {
                1
            };
            let mut windows = Vec::with_capacity(usize::from(count));
            let initial = if reset { None } else { previous };
            for index in 0..count {
                let prior = windows.last().map(Model::Window).or(initial);
                let window = b.scope_indexed(f.spectrum, index.into(), |b| {
                    SpectralWindow::read(b, geometry, prior)
                })?;
                windows.push(window);
            }
            Spectrum::Decoded(windows)
        };
        Ok(Self {
            arith_reset_flag,
            spectrum,
        })
    }
}
