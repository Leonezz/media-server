//! Raw data blocks, individual channel streams and their bit budgets.
//! ISO/IEC 14496-3 Tables 4.3–4.11 and 4.44–4.53.

mod channel;
mod extensions;

use std::ops::Range;

use wire_codec::{
    BitCursor, ByteCursor, FieldSpec, InspectLabel, StructSchema, WireInspectWith, WireSchema,
};

use super::{ChannelEvidence, DecodeError, Decoder, sbr};
use crate::raw_data_block::{LcConfig, RawDataBlockUnit};
use channel::WindowInfo;

/// Non-consuming lookahead for variable-length fields, plus the bit offsets
/// used by the evidence. The cursor is authoritative for all actual reads.
pub(super) struct Input<'a> {
    pub(super) pos: usize,
    pub(super) limit: usize,
    pub(super) config: LcConfig,
    pub(super) history: &'a [sbr::Channel],
    data: &'a [u8],
}

impl Input<'_> {
    pub(super) fn lookahead(&self) -> u32 {
        let offset = self.pos / 8;
        u32::from_be_bytes(
            self.data[offset..offset + 4]
                .try_into()
                .expect("padded input"),
        ) << (self.pos % 8)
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
enum Kind {
    #[inspect(label = "SCE")]
    Single,
    #[inspect(label = "CPE")]
    Pair,
    #[inspect(label = "CCE")]
    Coupling,
    #[inspect(label = "LFE")]
    LowFrequency,
    #[inspect(label = "DSE")]
    Data,
    #[inspect(label = "PCE")]
    ProgramConfig,
    #[inspect(label = "FIL")]
    Fill,
    #[inspect(label = "END")]
    End,
}

use Kind::{LowFrequency, Pair, Single};

impl Kind {
    const ALL: [Self; 8] = [
        Single,
        Pair,
        Self::Coupling,
        LowFrequency,
        Self::Data,
        Self::ProgramConfig,
        Self::Fill,
        Self::End,
    ];

    fn name(self) -> &'static str {
        match self {
            Single => "SCE",
            Pair => "CPE",
            LowFrequency => "LFE",
            Self::Coupling => "CCE",
            Self::Data => "DSE",
            Self::ProgramConfig => "PCE",
            Self::Fill => "FIL",
            Self::End => "END",
        }
    }
}

/// Table 1.11 lists elements in bitstream order. The associated index here
/// is the output PCM channel where the element starts.
fn layout(channels: usize) -> &'static [(Kind, u8)] {
    match channels {
        1 => &[(Single, 0)],
        2 => &[(Pair, 0)],
        3 => &[(Single, 2), (Pair, 0)],
        4 => &[(Single, 2), (Pair, 0), (Single, 3)],
        5 => &[(Single, 2), (Pair, 0), (Pair, 3)],
        6 => &[(Single, 2), (Pair, 0), (Pair, 4), (LowFrequency, 3)],
        // 7.1 wide sends the inner front pair before the outer pair.
        8 => &[
            (Single, 2),
            (Pair, 6),
            (Pair, 0),
            (Pair, 4),
            (LowFrequency, 3),
        ],
        _ => unreachable!("validated channel configuration"),
    }
}

struct Element {
    kind: Kind,
    tag: u8,
    header: Range<usize>,
    shared: Option<WindowInfo>,
}

/// One externally delimited raw_data_block. The core is self-contained.
/// SBR and PS can refer back to a header or parameters in a prior packet.
#[derive(Debug, WireSchema)]
#[wire_scope(element)]
#[wire_scope(single_channel_element)]
#[wire_scope(channel_pair_element)]
#[wire_scope(lfe_channel_element)]
#[wire_scope(data_stream_element)]
#[wire_scope(fill_element)]
#[wire_scope(individual_channel_stream)]
#[wire_transient(id_syn_ele)]
#[wire_transient(element_instance_tag)]
#[wire_transient(common_window)]
#[wire_transient(byte_alignment, binary)]
#[wire_transient(trailing_data, hex)]
pub struct RawDataBlock {
    #[wire(skip)]
    pub first_element: &'static str,
    #[wire(skip)]
    pub(super) channels: Vec<ChannelEvidence>,
    #[wire(skip)]
    pub(super) sbr: Vec<sbr::Packet>,
}

impl WireInspectWith<LcConfig> for RawDataBlock {
    type Error = DecodeError;
    const SCHEMA: &'static StructSchema = &RawDataBlockUnit::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, config: LcConfig) -> Result<Self, DecodeError> {
        Self::parse(c, config, &[])
    }
}

impl WireInspectWith<&Decoder> for RawDataBlock {
    type Error = DecodeError;
    const SCHEMA: &'static StructSchema = &RawDataBlockUnit::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, decoder: &Decoder) -> Result<Self, DecodeError> {
        Self::parse(c, decoder.config, &decoder.sbr)
    }
}

impl RawDataBlock {
    fn parse(
        c: &mut impl ByteCursor,
        config: LcConfig,
        history: &[sbr::Channel],
    ) -> Result<Self, DecodeError> {
        let bytes = c.remaining();
        // ISO/IEC 14496-3 §4.5.3. A decoder buffer can hold 6144 bits
        // per channel. Bound the lookahead copy and all element loops.
        let limit = 768 * config.channels();
        if bytes > limit {
            return Err(DecodeError::FrameSize { bytes, limit });
        }
        let mut probe = vec![0u8; bytes + 4];
        c.peek_up_to(&mut probe[..bytes]);
        c.msb_bits(RawDataBlockUnit::F.elements, bytes, |b| {
            let mut input = Input {
                pos: 0,
                limit: usize::MAX,
                config,
                history,
                data: &probe,
            };
            let mut block = Self {
                first_element: "",
                channels: Vec::with_capacity(config.channels()),
                sbr: Vec::new(),
            };
            let mut expected = layout(config.channels()).iter();
            let mut preceding = None;
            let f = &Self::F;
            for index in 0.. {
                let done = b.scope_indexed(f.element, index, |b| {
                    let start = input.pos;
                    let last = preceding.take();
                    let kind = input.labeled(b, f.id_syn_ele, 3, &Kind::ALL)?;
                    if index == 0 {
                        block.first_element = kind.name();
                    }
                    let layout_error = || DecodeError::Layout {
                        bit: start,
                        channels: config.channels(),
                    };
                    match kind {
                        Kind::End => {
                            if expected.len() != 0 {
                                return Err(b.field_error(f.id_syn_ele, layout_error()));
                            }
                            return Ok(true);
                        }
                        Kind::Data => {
                            b.scope(f.data_stream_element, |b| extensions::data(b, &mut input))?
                        }
                        Kind::Fill => b.scope(f.fill_element, |b| {
                            extensions::fill(b, &mut input, last, &mut block.sbr)
                        })?,
                        Kind::Coupling | Kind::ProgramConfig => {
                            let tool = if kind == Kind::Coupling {
                                "channel coupling"
                            } else {
                                "in-band program configuration"
                            };
                            return Err(b.field_error(
                                f.id_syn_ele,
                                DecodeError::Unsupported { tool, bit: start },
                            ));
                        }
                        Single | Pair | LowFrequency => {
                            let Some(&(required, channel)) = expected.next() else {
                                return Err(b.field_error(f.id_syn_ele, layout_error()));
                            };
                            if required != kind {
                                return Err(b.field_error(f.id_syn_ele, layout_error()));
                            }
                            let scope = match kind {
                                Single => f.single_channel_element,
                                Pair => f.channel_pair_element,
                                _ => f.lfe_channel_element,
                            };
                            b.scope(scope, |b| {
                                block.audio(b, &mut input, config, start, kind, channel)
                            })?;
                            if kind != LowFrequency {
                                preceding = Some((channel, kind == Pair));
                            }
                        }
                    }
                    Ok(false)
                })?;
                if done {
                    break;
                }
            }
            input.align(b)?;
            if input.pos < bytes * 8 {
                let start = input.pos;
                let extra = input.read(b, f.trailing_data, 8)?;
                return Err(input.invalid(b, f.trailing_data, start, extra));
            }
            Ok(block)
        })
    }
}

impl RawDataBlock {
    fn audio(
        &mut self,
        b: &mut impl BitCursor,
        input: &mut Input<'_>,
        config: LcConfig,
        start: usize,
        kind: Kind,
        first: u8,
    ) -> Result<(), DecodeError> {
        let f = &Self::F;
        let tag = input.read(b, f.element_instance_tag, 4)?;
        if self
            .channels
            .iter()
            .any(|ch| ch.element == kind.name() && ch.tag == tag)
        {
            return Err(input.invalid(b, f.element_instance_tag, start + 3, tag));
        }
        let shared = if kind == Pair && input.flag(b, f.common_window)? {
            Some(WindowInfo::read_shared(b, input, config)?)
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
                channel::decode(b, input, config, &element, first + n, n == 1)
            })?;
            self.channels.push(ch);
        }
        Ok(())
    }
}
