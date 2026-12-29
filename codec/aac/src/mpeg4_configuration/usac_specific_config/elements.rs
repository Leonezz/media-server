use super::{
    ElementType, ExtensionElement, FrameLength, Layout, Mps212Config, SbrConfig, StereoConfig,
    extensions::{Budget, EXTENDED},
    layout::ChannelOrder,
};
use crate::errors::{AACCodecError, AACCodecResult};
use wire_codec::{BitCursor, BitWrite, WireSchema};

// Bound allocation and iteration independently of the extension payload budget.
const MAX_ELEMENTS: u32 = 256;

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 9", semantics = "6.1.5")]
#[wire_transient(num_elements, doc = "Number of decoder elements minus one.")]
#[wire_scope(element, doc = "One USAC decoder element in payload order.")]
#[wire_transient(usac_element_type, values = ElementType, doc = "Decoder element discriminator.")]
#[wire_scope(single, doc = "Single-channel element configuration.")]
#[wire_scope(pair, doc = "Channel-pair element configuration.")]
#[wire_scope(extension, doc = "Extension element configuration.")]
pub(super) struct DecoderConfig {
    /// Retained in wire order for matching frame elements by index.
    #[wire(skip)]
    pub(super) elements: Vec<Element>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Element {
    Single(Channel),
    Pair(ChannelPair),
    Lfe,
    Extension(ExtensionElement),
}

impl Element {
    pub fn kind(&self) -> ElementType {
        match self {
            Self::Single(_) => ElementType::Single,
            Self::Pair(_) => ElementType::Pair,
            Self::Lfe => ElementType::Lfe,
            Self::Extension(_) => ElementType::Extension,
        }
    }

    pub fn core_channels(&self) -> u8 {
        match self {
            Self::Pair(pair) => pair
                .stereo_config_index
                .unwrap_or(StereoConfig::Regular)
                .core_channels(),
            _ => self.kind().channels(),
        }
    }
}

impl DecoderConfig {
    pub(super) fn read(
        b: &mut impl BitCursor,
        frame: FrameLength,
        layout: &Layout,
        budget: &mut Budget,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let count = b.escaped_value(f.num_elements, EXTENDED)? + 1;
        if count > MAX_ELEMENTS {
            return Err(b.field_error(
                f.num_elements,
                AACCodecError::InvalidSyntax("USAC decoder element count exceeded"),
            ));
        }
        let mut order = ChannelOrder::new(layout);
        let mut elements = Vec::new();
        for i in 0..count {
            elements.push(b.scope_indexed(f.element, i, |b| {
                let kind = b.try_map_bits(f.usac_element_type, 2, |raw| {
                    let kind = ElementType::try_from(raw as u8)?;
                    order.accept(kind)?;
                    if i + 1 == count {
                        order.finish()?;
                    }
                    Ok::<_, AACCodecError>(kind)
                })?;
                Ok::<_, AACCodecError>(match kind {
                    ElementType::Single => {
                        Element::Single(b.scope(f.single, |b| Channel::read(b, frame))?)
                    }
                    ElementType::Pair => {
                        Element::Pair(b.scope(f.pair, |b| ChannelPair::read(b, frame))?)
                    }
                    // Table 12 fixes both core switches to zero without consuming bits.
                    ElementType::Lfe => Element::Lfe,
                    ElementType::Extension => Element::Extension(
                        b.scope(f.extension, |b| ExtensionElement::read(b, budget))?,
                    ),
                })
            })?);
        }
        Ok(Self { elements })
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        self.elements.capacity() * size_of::<Element>()
            + self
                .elements
                .iter()
                .map(|e| match e {
                    Element::Extension(ext) => ext.retained_heap_bytes(),
                    _ => 0,
                })
                .sum::<usize>()
    }

    pub(super) fn write(&self, w: &mut (impl BitWrite + ?Sized)) -> AACCodecResult<()> {
        w.write_escaped_value(EXTENDED, self.elements.len() as u32 - 1)?;
        for element in &self.elements {
            w.write_bits(2, u8::from(element.kind()).into())?;
            match element {
                Element::Single(config) => config.write(w)?,
                Element::Pair(config) => config.write(w)?,
                Element::Lfe => {}
                Element::Extension(ext) => ext.write(w)?,
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 13", semantics = "6.1.9")]
pub struct CoreConfig {
    /// Time-warped MDCT.
    pub tw_mdct: bool,
    /// Fill uncoded spectral lines with noise.
    pub noise_filling: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 10", semantics = "6.1.6")]
pub struct Channel {
    /// Shared core tools.
    pub usac_core_config: CoreConfig,
    /// Present for frame lengths that enable eSBR.
    pub sbr_config: Option<SbrConfig>,
}

impl Channel {
    fn read(b: &mut impl BitCursor, frame: FrameLength) -> AACCodecResult<Self> {
        let f = &Self::F;
        let usac_core_config = b.scope(f.usac_core_config, |b| {
            let c = &CoreConfig::F;
            Ok::<_, AACCodecError>(CoreConfig {
                tw_mdct: b.bit(c.tw_mdct)?,
                noise_filling: b.bit(c.noise_filling)?,
            })
        })?;
        let sbr_config = frame
            .has_sbr()
            .then(|| b.scope(f.sbr_config, SbrConfig::read))
            .transpose()?;
        Ok(Self {
            usac_core_config,
            sbr_config,
        })
    }

    fn write(&self, w: &mut (impl BitWrite + ?Sized)) -> AACCodecResult<()> {
        w.write_bit(self.usac_core_config.tw_mdct);
        w.write_bit(self.usac_core_config.noise_filling);
        if let Some(sbr) = self.sbr_config {
            sbr.write(w)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 11", semantics = "6.1.7")]
pub struct ChannelPair {
    /// Core and SBR configuration shared by the pair.
    pub channel: Channel,
    /// Absent without SBR. A transmitted zero means regular stereo.
    #[wire(values = StereoConfig)]
    pub stereo_config_index: Option<StereoConfig>,
    /// Present only for an MPS stereo mode.
    pub mps212_config: Option<Mps212Config>,
}

impl ChannelPair {
    fn read(b: &mut impl BitCursor, frame: FrameLength) -> AACCodecResult<Self> {
        let f = &Self::F;
        let channel = b.scope(f.channel, |b| Channel::read(b, frame))?;
        let stereo_config_index = frame
            .has_sbr()
            .then(|| {
                b.try_map_bits(f.stereo_config_index, 2, |v| {
                    StereoConfig::try_from(v as u8)
                })
            })
            .transpose()?;
        let mps212_config = match stereo_config_index {
            None | Some(StereoConfig::Regular) => None,
            Some(stereo) => Some(b.scope(f.mps212_config, |b| Mps212Config::read(b, stereo))?),
        };
        Ok(Self {
            channel,
            stereo_config_index,
            mps212_config,
        })
    }

    fn write(&self, w: &mut (impl BitWrite + ?Sized)) -> AACCodecResult<()> {
        self.channel.write(w)?;
        if let Some(stereo) = self.stereo_config_index {
            w.write_bits(2, u8::from(stereo).into())?;
        }
        if let Some(mps) = self.mps212_config {
            mps.write(w)?;
        }
        Ok(())
    }
}
