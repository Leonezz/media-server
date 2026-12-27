//! First octet of an ER AAC-LD or AAC-ELD raw_data_block(). The configured
//! element order determines the grammar. No id_syn_ele or terminator is coded.

use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, StructSchema, WireDecodeWith, WireInspectWith, WireSchema,
};

use super::{
    AacCoreConfig, AacCoreConfigError, AudioObjectType, AudioSpecificConfig, ElementKind,
    LowDelayProfile, MsMask, RawDataBlockUnit, Routing, SpecificConfig,
};
use crate::errors::{AACCodecError, AACCodecResult};
use crate::mpeg4_configuration::{
    eld_specific_config::{
        LdSbr, LdSpatialConfig, Quantization, SpatialResolution, SpatialTree, StereoConfig,
        TemporalShaping,
    },
    sbr_header::SbrHeader,
};

/// An ASC header is attached to a coded element, never to an arbitrary
/// speaker or the last channel decoded before the ELD extension section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SbrElement {
    pub channel: u8,
    pub pair: bool,
    pub header: SbrHeader,
    pub crc: bool,
}

pub(super) const MAX_SBR_ELEMENTS: usize = 4;
pub(super) type SbrElements = [Option<SbrElement>; MAX_SBR_ELEMENTS];

pub(super) fn sbr_elements(
    sbr: &LdSbr,
    routing: &Routing,
    rate: u32,
) -> Result<SbrElements, AacCoreConfigError> {
    let mut elements = [None; MAX_SBR_ELEMENTS];
    let mut headers = sbr.ld_sbr_header.iter();
    for (index, (channel, pair)) in routing.full_range_elements().enumerate() {
        let header = *headers.next().ok_or(AacCoreConfigError::LowDelaySbr)?;
        header
            .frequency_bands(rate)
            .ok_or(AacCoreConfigError::LowDelaySbr)?;
        let slot = elements
            .get_mut(index)
            .ok_or(AacCoreConfigError::LowDelaySbr)?;
        *slot = Some(SbrElement {
            channel,
            pair,
            header,
            crc: sbr.ld_sbr_crc_flag,
        });
    }
    if headers.next().is_some() {
        return Err(AacCoreConfigError::LowDelaySbr);
    }
    Ok(elements)
}

/// Only the fields that can change the 2-1-2 frame grammar or synthesis.
/// The original ASC and any unknown extension bytes stay with the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Spatial {
    pub(crate) resolution: SpatialResolution,
    pub(crate) slots: u8,
    pub(crate) stereo: StereoConfig,
    pub(crate) extended: bool,
}

impl Spatial {
    fn from_config(config: &LdSpatialConfig) -> Result<Self, AacCoreConfigError> {
        Ok(Self {
            resolution: config.bs_freq_res,
            slots: config.time_slots() as u8,
            stereo: *config
                .stereo()
                .ok_or(AacCoreConfigError::LowDelaySurround)?,
            extended: !config.additional.other_byte.is_empty(),
        })
    }

    /// ISO/IEC 23003-2 Annex B. The downmix clock determines the QMF
    /// width. Each replicated slot consumes 32 core samples.
    pub(crate) const fn bands(output_rate: u32) -> usize {
        const WIDE_BAND_THRESHOLD: u32 = 27_713;
        if output_rate < WIDE_BAND_THRESHOLD {
            32
        } else {
            64
        }
    }

    pub(super) fn check_render(self, core: AacCoreConfig) -> Result<(), AacCoreConfigError> {
        let rate = core.output_sample_rate();
        const MAX_OUTPUT_RATE: u32 = 55_426;
        let bands = Self::bands(rate);
        let stereo = self.stereo;
        if self.extended
            || rate > MAX_OUTPUT_RATE
            || usize::from(self.slots) * bands != core.output_samples_per_frame()
            || (core.has_sbr() && usize::from(self.slots) * 32 != core.samples_per_frame())
            || stereo.bs_quant_mode != Quantization::Fine
            || stereo.bs_arbitrary_downmix
            || stereo.bs_fixed_gain_dmx > 7
            || stereo.bs_temp_shape_config != TemporalShaping::NoWhitening
        {
            return Err(AacCoreConfigError::LowDelaySurround);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Replication {
    pub output_rate: u32,
    pub elements: SbrElements,
}

/// The coded layout can be known even if its output requires a separate
/// spatial renderer. Derive the grammar and the core from this same ASC.
#[derive(Clone, Copy)]
pub(crate) struct Layout<'a> {
    pub(crate) profile: LowDelayProfile,
    pub(crate) asc: &'a AudioSpecificConfig,
    pub(crate) spatial: Option<Spatial>,
}

/// Only attach the ordered grammar when the stream framing is known.
/// Synthesis separately checks whether band tables exist at the core rate.
pub(crate) fn layout(asc: &AudioSpecificConfig) -> Result<Layout<'_>, AacCoreConfigError> {
    if asc.signals_outer_extension() {
        return Err(AacCoreConfigError::Profile);
    }
    let profile = match (asc.audio_object_type, &asc.specific_config) {
        (AudioObjectType::ERAACLD, SpecificConfig::Ga(ga)) => {
            if ga.depends_on_core_coder {
                return Err(AacCoreConfigError::CoreCoder);
            }
            if ga.extension.as_ref().is_some_and(|ext| {
                ext.aac_section_data_resilience_flag == Some(true)
                    || ext.aac_scalefactor_data_resilience_flag == Some(true)
                    || ext.aac_spectral_data_resilience_flag == Some(true)
                    || ext.extension_flag3
            }) {
                return Err(AacCoreConfigError::ErrorProtection);
            }
            LowDelayProfile::Ld
        }
        (AudioObjectType::ERAACELD, SpecificConfig::ELD(eld)) => {
            if eld.aac_section_data_resilience_flag
                || eld.aac_scalefactor_data_resilience_flag
                || eld.aac_spectral_data_resilience_flag
            {
                return Err(AacCoreConfigError::ErrorProtection);
            }
            LowDelayProfile::Eld
        }
        _ => return Err(AacCoreConfigError::Profile),
    };
    if asc.ep_config.as_ref().map(|e| e.ep_config) != Some(0) {
        return Err(AacCoreConfigError::ErrorProtection);
    }
    let layout = asc.channel_configuration;
    if !matches!(layout, 1..=7 | 11 | 12) {
        return Err(AacCoreConfigError::Channels(layout));
    }
    let spatial = if let SpecificConfig::ELD(eld) = &asc.specific_config {
        let spatial = eld.spatial();
        if let Some(config) = spatial {
            if eld.eld_ext_data.len() != 1
                || config.tree() != SpatialTree::Tree212
                || config.time_slots() > LdSpatialConfig::MAX_TIME_SLOTS
                || asc.core_channels() != Some(1)
                || config.sample_rate().is_none()
                // With an unavailable core clock the first element is
                // still known. The indexed-rate check owns that error.
                || asc.output_sample_rate().is_some_and(|rate| config.sample_rate() != Some(rate))
            {
                return Err(AacCoreConfigError::LowDelaySurround);
            }
        } else if !eld.eld_ext_data.is_empty() {
            return Err(AacCoreConfigError::EldExtension);
        }
        eld.validate_layout(layout)
            .map_err(|_| AacCoreConfigError::LowDelaySbr)?;
        spatial.map(Spatial::from_config).transpose()?
    } else {
        None
    };
    Ok(Layout {
        profile,
        asc,
        spatial,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FirstElement {
    LdSingle,
    LdPair,
    EldSingle,
    EldPair,
}

impl FirstElement {
    pub fn from_config(asc: &AudioSpecificConfig) -> Option<Self> {
        let layout = layout(asc).ok()?;
        match (
            layout.profile,
            Routing::first_kind(layout.asc.channel_configuration)?,
        ) {
            (LowDelayProfile::Ld, ElementKind::Single) => Some(Self::LdSingle),
            (LowDelayProfile::Ld, ElementKind::Pair) => Some(Self::LdPair),
            (LowDelayProfile::Eld, ElementKind::Single) => Some(Self::EldSingle),
            (LowDelayProfile::Eld, ElementKind::Pair) => Some(Self::EldPair),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_3_2019, syntax = "4.4.2", semantics = "4.5.2")]
pub struct Tagged {
    /// Four-bit channel element tag.
    pub element_instance_tag: u8,
    /// Whether the two channels share their window information.
    pub common_window: Option<bool>,
    /// Leading bits of the channel stream or shared window up to the next octet.
    #[wire(local, binary)]
    pub element_data_prefix: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_3_2019, syntax = "4.4.2", semantics = "4.5.2")]
pub struct Single {
    /// Initial scalefactor of the single channel.
    pub global_gain: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_3_2019, syntax = "4.4.2", semantics = "4.5.2")]
pub struct Pair {
    /// Number of active bands in the shared long window.
    pub max_sfb: u8,
    /// Mode of the mid/side stereo mask.
    #[wire(values = MsMask)]
    pub ms_mask_present: MsMask,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Header {
    Ld(Tagged),
    EldSingle(Single),
    EldPair(Pair),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_3_2019, syntax = "4.4.2", semantics = "4.5.2")]
#[wire_scope(
    first_element,
    local,
    doc = "First octet of the configured channel element."
)]
pub struct BlockPrefix {
    #[wire(skip)]
    pub header: Header,
    /// Remaining channel syntax. Expand the element scope with the decoder
    /// for entropy-coded fields and subsequent channel elements.
    #[wire(local, unit = "bytes")]
    pub coded_data: usize,
}

impl WireInspectWith<FirstElement> for BlockPrefix {
    type Error = AACCodecError;
    const SCHEMA: &'static StructSchema = &RawDataBlockUnit::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, first: FirstElement) -> AACCodecResult<Self> {
        let f = &Self::F;
        c.scope(RawDataBlockUnit::F.elements, |c| {
            let header = c.msb_fields::<1, _, _, _, _>(f.first_element, |b| {
                Ok::<_, AACCodecError>(match first {
                    FirstElement::EldSingle => Header::EldSingle(Single {
                        global_gain: b.u8_bits(Single::F.global_gain, 8)?,
                    }),
                    FirstElement::EldPair => Header::EldPair(Pair {
                        max_sfb: b.u8_bits(Pair::F.max_sfb, 6)?,
                        ms_mask_present: b.try_map_bits(Pair::F.ms_mask_present, 2, |value| {
                            MsMask::try_from(value as u8)
                        })?,
                    }),
                    FirstElement::LdSingle | FirstElement::LdPair => {
                        let fields = &Tagged::F;
                        let element_instance_tag = b.u8_bits(fields.element_instance_tag, 4)?;
                        let common_window = (first == FirstElement::LdPair)
                            .then(|| b.bit(fields.common_window))
                            .transpose()?;
                        let width = if common_window.is_some() { 3 } else { 4 };
                        Header::Ld(Tagged {
                            element_instance_tag,
                            common_window,
                            element_data_prefix: b.u8_bits(fields.element_data_prefix, width)?,
                        })
                    }
                })
            })?;
            let coded_data = c.remaining();
            if coded_data != 0 {
                if C::TRACING {
                    c.remaining_bytes(f.coded_data);
                } else {
                    c.advance(f.coded_data, coded_data)?;
                }
            }
            Ok(Self { header, coded_data })
        })
    }
}

impl WireDecodeWith<FirstElement> for BlockPrefix {
    type Error = AACCodecError;
    fn decode_with<B: Buf + Clone>(
        c: &mut ByteReader<B>,
        first: FirstElement,
    ) -> AACCodecResult<Self> {
        <Self as WireInspectWith<_>>::decode_wire_with(c, first)
    }
}
