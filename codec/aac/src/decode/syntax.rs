//! Raw data blocks, individual channel streams and their bit budgets.
//! ISO/IEC 14496-3 Tables 4.3–4.12 and 4.44–4.55.

mod channel;
mod coupling;
mod extensions;
mod inspection;

pub(super) use inspection::BlockConfig;
pub use inspection::RawInspector;

pub use channel::{
    LongTermPrediction, LtpCoefficient, LtpLag, MainPrediction, Prediction, PredictorResetGroup,
    SsrAdjustment, SsrGainBand, SsrGainControl, SsrGainWindow, SsrLevel, SsrLocation,
};
pub use coupling::{CouplingEvidence, CouplingPoint, CouplingTarget};
pub use extensions::{ExtensionPayload, ExtensionType, spatial};

use std::ops::Range;

use wire_codec::{
    BitCursor, ByteCursor, FieldSpec, InspectLabel, StructSchema, WireInspectWith, WireSchema,
};

use super::{ChannelEvidence, DecodeError, Decoder, checksum::Checksum, sbr};
use crate::{
    errors::AACCodecError,
    mpeg4_configuration::AacVersion,
    mpeg4_configuration::program_config_element::ProgramConfigElement,
    raw_data_block::{
        AacCoreConfig, AacCoreConfigError, ElementKind as Kind, LowDelayProfile, RawDataBlockUnit,
    },
};
use channel::WindowInfo;

/// Non-consuming lookahead for variable-length fields, plus the bit offsets
/// used by the evidence. The cursor is authoritative for all actual reads.
pub(super) struct Input<'a> {
    pub(super) pos: usize,
    pub(super) limit: usize,
    pub(super) config: AacCoreConfig,
    version: AacVersion,
    pub(super) history: sbr::History<'a>,
    pub(super) data: &'a [u8],
}

impl Input<'_> {
    pub(super) fn lookahead(&self) -> u32 {
        let offset = self.pos / 8;
        let word = u32::from_be_bytes(
            self.data[offset..offset + 4]
                .try_into()
                .expect("padded input"),
        ) << (self.pos % 8);
        // A short prefix must give the same diagnostic regardless of the
        // following extension or ER alignment. Actual reads still reserve
        // the full codeword within the current bound.
        let remaining = self.limit.saturating_sub(self.pos);
        if remaining >= u32::BITS as usize {
            word
        } else {
            word & !(u32::MAX >> remaining)
        }
    }

    pub(super) fn bits(
        &mut self,
        b: &mut impl BitCursor,
        field: FieldSpec,
        width: u32,
    ) -> Result<u64, DecodeError> {
        self.reserve(b, field, width as usize)?;
        let value = b.bits(field, width)?;
        self.pos += width as usize;
        Ok(value)
    }

    pub(super) fn reserve(
        &self,
        b: &mut impl BitCursor,
        field: FieldSpec,
        width: usize,
    ) -> Result<(), DecodeError> {
        if self.pos + width > self.limit {
            return Err(self.invalid(b, field, self.pos, width as i64));
        }
        Ok(())
    }

    pub(super) fn read(
        &mut self,
        b: &mut impl BitCursor,
        field: FieldSpec,
        width: u32,
    ) -> Result<u8, DecodeError> {
        self.reserve(b, field, width as usize)?;
        let value = b.u8_bits(field, width)?;
        self.pos += width as usize;
        Ok(value)
    }

    pub(super) fn flag(
        &mut self,
        b: &mut impl BitCursor,
        field: FieldSpec,
    ) -> Result<bool, DecodeError> {
        self.reserve(b, field, 1)?;
        let value = b.bit(field)?;
        self.pos += 1;
        Ok(value)
    }

    fn labeled<T: InspectLabel + Copy>(
        &mut self,
        b: &mut impl BitCursor,
        field: FieldSpec,
        width: u32,
        labels: &[T],
    ) -> Result<T, DecodeError> {
        debug_assert_eq!(labels.len(), 1 << width);
        self.reserve(b, field, width as usize)?;
        let value = b.try_map_bits(field, width, |v| Ok::<_, DecodeError>(labels[v as usize]))?;
        self.pos += width as usize;
        Ok(value)
    }

    fn align(&mut self, b: &mut impl BitCursor) -> Result<(), DecodeError> {
        let count = self.pos.next_multiple_of(8) - self.pos;
        if count != 0 {
            self.bits(b, RawDataBlock::F.byte_alignment, count as u32)?;
        }
        Ok(())
    }

    pub(super) fn invalid(
        &self,
        b: &mut impl BitCursor,
        field: FieldSpec,
        bit: usize,
        value: impl Into<i64>,
    ) -> DecodeError {
        b.field_error(
            field,
            DecodeError::Invalid {
                field: field.descriptor().name,
                bit,
                value: value.into(),
            },
        )
    }
}

use Kind::{LowFrequency, Pair, Single};

struct Element {
    kind: Kind,
    tag: Option<u8>,
    header: Range<usize>,
    shared: Option<WindowInfo>,
}

/// Decoded AAC raw_data_block() syntactic element sequence.
#[derive(Debug, WireSchema)]
#[wire(
    spec = media_standards::ISO_14496_3_2019,
    syntax = "4.4.2.1",
    semantics = "4.5.2.1",
    reference(spec = media_standards::ISO_13818_7_2004, clause = "8.2.1", role = syntax)
)]
#[wire_scope(
    element,
    doc = "One syntactic element. Its kind is signalled by id_syn_ele or implied by the ER configuration."
)]
#[wire_scope(
    single_channel_element,
    doc = "Single channel element (single_channel_element()) carrying one individual channel stream."
)]
#[wire_scope(
    channel_pair_element,
    doc = "Channel pair element (channel_pair_element()) carrying two paired channel streams and optional joint-stereo control."
)]
#[wire_scope(
    coupling_channel_element,
    clause = "4.6.8.3",
    doc = "Coupling channel element (coupling_channel_element()) carrying an auxiliary stream and per-target coupling gain lists."
)]
#[wire_scope(
    lfe_channel_element,
    doc = "Low-frequency enhancement channel element (lfe_channel_element())."
)]
#[wire_scope(
    data_stream_element,
    doc = "Data stream element (data_stream_element()) carrying ancillary user payload bytes."
)]
#[wire_scope(
    program_config_element,
    clause = "4.4.1.1",
    doc = "In-band program_config_element() declaring channel layout (valid only as the first element)."
)]
#[wire_scope(
    fill_element,
    doc = "Fill element (fill_element()) carrying padding or extension payloads such as DRC and SBR."
)]
#[wire_scope(
    individual_channel_stream,
    doc = "Individual channel stream (individual_channel_stream()) carrying gain, windowing, sections, scalefactors, tools, and spectral data."
)]
#[wire_transient(
    id_syn_ele,
    values = Kind,
    doc = "3-bit syntactic element identifier selecting the element grammar (ID_SCE through ID_END)."
)]
#[wire_transient(
    element_instance_tag,
    doc = "4-bit tag uniquely identifying this element instance among elements of the same type in the block."
)]
#[wire_transient(
    common_window,
    doc = "1-bit CPE flag indicating both channels share one ics_info() and optional M/S stereo mask."
)]
#[wire_scope(
    ld_sbr_data,
    doc = "One low-delay SBR payload following the ordered core elements."
)]
#[wire_transient(
    byte_alignment,
    binary,
    doc = "Zero-to-seven alignment bits after the final element or ID_END."
)]
#[wire_transient(
    trailing_data,
    hex,
    constraint = "4.4.2.1",
    note = "An exact raw_data_block() must end after byte_alignment.",
    doc = "Unexpected trailing byte detected past byte alignment in an exact raw_data_block()."
)]
pub struct RawDataBlock {
    #[wire(skip)]
    pub first_element: &'static str,
    #[wire(skip)]
    pub extensions: Vec<ExtensionPayload>,
    #[wire(skip)]
    pub(super) channels: Vec<ChannelEvidence>,
    #[wire(skip)]
    pub(super) coupling: Vec<CouplingEvidence>,
    #[wire(skip)]
    pub(super) sbr: Vec<sbr::Packet>,
    #[wire(skip)]
    pub pending_sbr: Vec<sbr::PendingSbr>,
}

impl WireInspectWith<AacCoreConfig> for RawDataBlock {
    type Error = DecodeError;
    const SCHEMA: &'static StructSchema = &RawDataBlockUnit::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        config: AacCoreConfig,
    ) -> Result<Self, DecodeError> {
        Self::parse(
            c,
            config.into(),
            sbr::History::Rendered(&[], sbr::SbrStartup::UseCore),
            None,
        )
    }
}

impl WireInspectWith<&Decoder> for RawDataBlock {
    type Error = DecodeError;
    const SCHEMA: &'static StructSchema = &RawDataBlockUnit::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, decoder: &Decoder) -> Result<Self, DecodeError> {
        Self::parse(
            c,
            BlockConfig {
                spatial: decoder.spatial.as_ref().map(|state| &state.history),
                ..decoder.config.into()
            },
            sbr::History::Rendered(&decoder.sbr, decoder.sbr_startup),
            None,
        )
    }
}

impl RawDataBlock {
    /// Whether earlier packets could supply missing LD-MPS indices.
    /// The transmitted syntax remains inspectable even at a run boundary.
    pub(in crate::decode) fn needs_spatial_history(&self) -> bool {
        self.extensions
            .iter()
            .filter_map(|e| e.ld_spatial.as_ref()?.spatial_frame.as_ref())
            .any(spatial::SpatialFrame::needs_history)
    }

    pub(super) fn parse(
        c: &mut impl ByteCursor,
        frame: BlockConfig<'_>,
        history: sbr::History<'_>,
        crc: Option<&mut Checksum>,
    ) -> Result<Self, DecodeError> {
        let bytes = c.remaining();
        let config = frame.core;
        // ISO/IEC 14496-3 §4.5.3. A decoder buffer can hold 6144 bits
        // per channel. Bound the lookahead copy and all element loops.
        let limit = 768 * config.channels();
        if bytes > limit {
            return Err(DecodeError::FrameSize { bytes, limit });
        }
        let mut probe = vec![0u8; bytes + 4];
        c.peek_up_to(&mut probe[..bytes]);
        c.msb_bits(RawDataBlockUnit::F.elements, bytes, |b| {
            Self::parse_bits(b, frame, history, &probe, true, crc)
        })
    }

    /// Unprotected multi-block ADTS has no lengths. Commit precisely the
    /// integral number of bytes ending at ID_END and its alignment.
    pub(super) fn parse_adts_prefix(
        c: &mut impl ByteCursor,
        frame: BlockConfig<'_>,
        history: sbr::History<'_>,
    ) -> Result<Self, DecodeError> {
        // aac_frame_length is a 13-bit count, including the ADTS header.
        const MAX: usize = (1 << 13) - 1;
        let bytes = c.remaining().min(MAX);
        let mut probe = vec![0u8; bytes + 4];
        c.peek_up_to(&mut probe[..bytes]);
        c.msb_prefix::<MAX, _, _, _, _>(RawDataBlockUnit::F.elements, |b| {
            Self::parse_bits(b, frame, history, &probe, false, None)
        })
    }

    fn parse_bits(
        b: &mut impl BitCursor,
        frame: BlockConfig<'_>,
        history: sbr::History<'_>,
        probe: &[u8],
        exact: bool,
        mut crc: Option<&mut Checksum>,
    ) -> Result<Self, DecodeError> {
        let config = frame.core;
        let bytes = probe.len() - 4;
        let mut input = Input {
            pos: 0,
            limit: usize::MAX,
            config,
            version: frame.version,
            history,
            data: probe,
        };
        let mut block = Self {
            first_element: "",
            extensions: Vec::new(),
            channels: Vec::with_capacity(config.channels()),
            coupling: Vec::new(),
            sbr: Vec::new(),
            pending_sbr: Vec::new(),
        };
        let mut audio_index = 0;
        let mut preceding = None;
        let f = &Self::F;
        for index in 0.. {
            // An ER raw data block has neither id_syn_ele nor ID_END.
            // Its validated configuration supplies exactly one ordered
            // element for each channel group (ISO/IEC 14496-3 §4.4.2).
            let implied = if config.low_delay().is_some() {
                let Some(kind) = config.ordered_element(index as usize) else {
                    break;
                };
                Some(kind)
            } else {
                None
            };
            let done = b.scope_indexed(f.element, index, |b| {
                let start = input.pos;
                let last = preceding.take();
                let kind = match implied {
                    Some(kind) => kind,
                    None => input.labeled(b, f.id_syn_ele, 3, &Kind::ALL)?,
                };
                if index == 0 {
                    block.first_element = kind.name();
                }
                let layout_error = || DecodeError::Layout {
                    bit: start,
                    channels: config.channels(),
                };
                match kind {
                    Kind::End => {
                        if block.channels.len() != config.channels() {
                            return Err(b.field_error(f.id_syn_ele, layout_error()));
                        }
                        // A CCE can precede the channels it addresses.
                        for coupling in &mut block.coupling {
                            coupling
                                .resolve(&block.channels)
                                .map_err(|error| b.field_error(f.id_syn_ele, error))?;
                        }
                        return Ok(true);
                    }
                    Kind::Data => {
                        b.scope(f.data_stream_element, |b| extensions::data(b, &mut input))?
                    }
                    Kind::Fill => b.scope(f.fill_element, |b| {
                        extensions::fill(b, &mut input, last, &mut block)
                    })?,
                    Kind::Coupling => {
                        if config.is_ssr() && frame.version == AacVersion::Mpeg2 {
                            return Err(input.invalid(b, f.id_syn_ele, start, kind as u8));
                        }
                        let cce = b.scope(f.coupling_channel_element, |b| {
                            coupling::read(b, &mut input, start, &block.coupling)
                        })?;
                        block.coupling.push(cce);
                    }
                    Kind::ProgramConfig => {
                        if index != 0 {
                            return Err(input.invalid(b, f.id_syn_ele, start, kind as u8));
                        }
                        b.scope(f.program_config_element, |b| {
                            let pce = ProgramConfigElement::decode_for(b, frame.version).map_err(
                                |error| match error {
                                    AACCodecError::Wire(e) => DecodeError::Wire(e),
                                    other => DecodeError::Program(other),
                                },
                            )?;
                            config.validate_program(&pce).map_err(|error| {
                                let pce = &ProgramConfigElement::F;
                                let field = match error {
                                    AacCoreConfigError::Profile => pce.object_type,
                                    AacCoreConfigError::SampleRate => pce.sampling_frequency_index,
                                    _ => pce.element_instance_tag,
                                };
                                b.field_error(field, DecodeError::Config(error))
                            })?;
                            // PCE always ends byte-aligned. Resynchronize the
                            // non-consuming prefix-code lookahead with the
                            // authoritative cursor after its variable comment.
                            let mut remaining = 0;
                            let mut upper = bytes;
                            while remaining < upper {
                                let middle = (remaining + upper).div_ceil(2);
                                if b.has_bits(8 * middle) {
                                    remaining = middle;
                                } else {
                                    upper = middle - 1;
                                }
                            }
                            input.pos = (bytes - remaining) * 8;
                            Ok::<_, DecodeError>(())
                        })?;
                    }
                    Single | Pair | LowFrequency => {
                        let scope = match kind {
                            Single => f.single_channel_element,
                            Pair => f.channel_pair_element,
                            _ => f.lfe_channel_element,
                        };
                        let channel = b.scope(scope, |b| {
                            block.audio(b, &mut input, start, kind, audio_index)
                        })?;
                        audio_index += 1;
                        if kind != LowFrequency {
                            preceding = Some((channel, kind == Pair));
                        }
                    }
                }
                if let Some(sum) = crc.as_deref_mut() {
                    let body = start + 3..input.pos;
                    match kind {
                        Single | Pair | LowFrequency | Kind::Coupling => {
                            sum.feed(probe, body, 192);
                            if kind == Pair {
                                let right = block.channels.last().expect("complete pair");
                                sum.feed(probe, right.bits.clone(), 128);
                            }
                        }
                        Kind::ProgramConfig | Kind::Data => {
                            sum.feed(probe, body.clone(), body.len())
                        }
                        _ => {}
                    }
                }
                Ok(false)
            })?;
            if done {
                break;
            }
        }
        if config.low_delay().is_some() {
            // ER AAC-ELD has no FIL wrapper. Complete the entire ordered
            // core first, then read one SBR payload per non-LFE element.
            for (index, element) in config.ld_sbr_elements().enumerate() {
                let packets = b.scope_indexed(f.ld_sbr_data, index as u32, |b| {
                    sbr::read_low_delay(b, &mut input, element)
                })?;
                block.sbr.extend(packets);
            }
            let spatial = config.spatial().map(|config| spatial::Context {
                config,
                history: frame.spatial,
            });
            extensions::ordered_tail(b, &mut input, bytes * 8, spatial, &mut block)?;
        }
        input.align(b)?;
        let limit = 768 * config.channels();
        if input.pos / 8 > limit {
            return Err(DecodeError::FrameSize {
                bytes: input.pos / 8,
                limit,
            });
        }
        if exact && input.pos < bytes * 8 {
            let start = input.pos;
            let extra = input.read(b, f.trailing_data, 8)?;
            return Err(input.invalid(b, f.trailing_data, start, extra));
        }
        Ok(block)
    }
}

impl RawDataBlock {
    fn audio(
        &mut self,
        b: &mut impl BitCursor,
        input: &mut Input<'_>,
        start: usize,
        kind: Kind,
        audio_index: usize,
    ) -> Result<u8, DecodeError> {
        let f = &Self::F;
        let config = input.config;
        let tag_start = input.pos;
        let eld = config.low_delay() == Some(LowDelayProfile::Eld);
        let tag = if eld {
            None
        } else {
            Some(input.read(b, f.element_instance_tag, 4)?)
        };
        let Some(first) = config.channel(audio_index, kind, tag) else {
            let field = if config.layout() == 0 || config.low_delay().is_some() {
                f.element_instance_tag
            } else {
                f.id_syn_ele
            };
            return Err(b.field_error(
                field,
                DecodeError::Layout {
                    bit: start,
                    channels: config.channels(),
                },
            ));
        };
        if let Some(tag) = tag
            && self
                .channels
                .iter()
                .any(|ch| ch.element == kind.name() && ch.tag == Some(tag))
        {
            return Err(input.invalid(b, f.element_instance_tag, tag_start, tag));
        }
        // The ELD pair always starts with shared ICS information.
        let shared = if kind == Pair && (eld || input.flag(b, f.common_window)?) {
            Some(WindowInfo::read_shared(b, input)?)
        } else {
            None
        };
        let element = Element {
            kind,
            tag,
            header: start..input.pos,
            shared,
        };
        for n in 0..=u8::from(kind == Pair) {
            let ch = b.scope_indexed(f.individual_channel_stream, n.into(), |b| {
                channel::decode(b, input, &element, first + n, n == 1)
            })?;
            self.channels.push(ch);
        }
        Ok(first)
    }
}
