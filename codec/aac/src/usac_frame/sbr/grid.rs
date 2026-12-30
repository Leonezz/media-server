//! The number of grids and the number of differential flag sets differ
//! in a coupled pair. Do not duplicate its shared grid in the syntax tree.
use super::{
    AACCodecError, AACCodecResult, LastEnvelope, PvcMode, SbrChannels, SbrContext, SbrUpdate, Usac,
};
use crate::sbr::{
    DifferentialCoding, DifferentialLayout, DifferentialStart, EnvelopeGrid, GridFormat, USAC_SLOTS,
};
use wire_codec::{InspectLabel, MsbBitCursor, SyntaxValue, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "aac.usac.bs_var_len_hf", spec = media_standards::ISO_23003_3_2020, clause = "Table 102", reserved = 7)]
#[repr(u8)]
pub enum PvcLength {
    #[inspect(label = "0 slots")]
    Zero = 0b0,
    #[inspect(label = "1 slot")]
    One = 0b100,
    #[inspect(label = "2 slots")]
    Two = 0b101,
    #[inspect(label = "3 slots")]
    Three = 0b110,
}

impl PvcLength {
    pub fn slots(self) -> u8 {
        match self {
            Self::Zero => 0,
            Self::One => 1,
            Self::Two => 2,
            Self::Three => 3,
        }
    }
}

impl From<PvcLength> for u8 {
    fn from(value: PvcLength) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for PvcLength {
    type Error = AACCodecError;
    fn try_from(code: u8) -> AACCodecResult<Self> {
        match code {
            0b0 => Ok(Self::Zero),
            0b100 => Ok(Self::One),
            0b101 => Ok(Self::Two),
            0b110 => Ok(Self::Three),
            _ => Err(AACCodecError::InvalidSyntax(
                "reserved USAC PVC trailing border",
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 50", semantics = "7.5.1.4")]
pub struct PvcGrid {
    /// Leading time slot from the previous trailing border, if known.
    #[wire(skip)]
    pub start: Option<u8>,
    /// Interior split, or zero for a single noise floor.
    #[wire(unit = "slots",reference(spec = media_standards::ISO_23003_7_2022, clause = "4.3.7.2.7", role = constraint))]
    pub bs_noise_position: u8,
    /// One- or three-bit offset beyond the 16-slot frame.
    #[wire(values=PvcLength,reference(spec = media_standards::ISO_23003_7_2022, clause = "4.3.7.2.7", role = constraint))]
    pub bs_var_len_hf: PvcLength,
}

impl PvcGrid {
    fn read(b: &mut impl MsbBitCursor, start: Option<u8>) -> AACCodecResult<Self> {
        let f = &Self::F;
        let bs_noise_position = b.u8_bits(f.bs_noise_position, 4)?;
        if bs_noise_position != 0 && start.is_some_and(|s| bs_noise_position <= s) {
            return Err(b.field_error(
                f.bs_noise_position,
                AACCodecError::InvalidSyntax("PVC noise border precedes the first envelope"),
            ));
        }
        let width = if b.has_bits(1) && b.peek_bits(1)? != 0 {
            3
        } else {
            1
        };
        let bs_var_len_hf =
            b.try_map_bits(f.bs_var_len_hf, width, |v| PvcLength::try_from(v as u8))?;
        Ok(Self {
            start,
            bs_noise_position,
            bs_var_len_hf,
        })
    }

    /// ISO/IEC 23003-3 §7.5.1.4. PVC uses the same borders for the
    /// envelope and noise grids (L_Q = L_E).
    pub fn envelope_count(&self) -> usize {
        1 + usize::from(self.bs_noise_position != 0)
    }

    pub fn end(&self) -> u8 {
        USAC_SLOTS + self.bs_var_len_hf.slots()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SbrGrid {
    Envelope(EnvelopeGrid),
    Pvc(PvcGrid),
}

impl SbrGrid {
    pub(super) fn overhang(&self) -> u8 {
        match self {
            Self::Pvc(p) => p.bs_var_len_hf.slots(),
            Self::Envelope(g) => g.trailing().map_or(0, |(offset, _)| offset),
        }
    }

    pub(super) fn coarse(&self, update: SbrUpdate) -> Option<bool> {
        match self {
            Self::Envelope(grid) => {
                Some(grid.coarse_amplitude(update.parameters()?.info.bs_amp_res))
            }
            Self::Pvc(_) => None,
        }
    }

    fn layout(&self) -> DifferentialLayout {
        match self {
            Self::Envelope(g) => DifferentialLayout::Envelopes(g.high_resolution().len()),
            Self::Pvc(p) => DifferentialLayout::Pvc(p.envelope_count()),
        }
    }

    /// Effective envelope count (L_E), including PVC. In PVC the
    /// conventional envelope direction list is empty even when L_E is two.
    pub fn envelope_count(&self) -> usize {
        match self {
            Self::Envelope(g) => g.high_resolution().len(),
            Self::Pvc(p) => p.envelope_count(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 48", reference(spec = media_standards::ISO_23003_3_2020, clause = "Table 49", role = syntax), semantics = "6.2.12.2")]
#[wire_computed(
    previous_sbr_info_missing,
    local,
    doc = "The previous PVC mode determines the grid syntax."
)]
pub struct SbrTiming {
    /// One grid for a single channel or a coupled pair, two otherwise.
    #[wire(rename = "sbr_grid")]
    pub grids: Vec<SbrGrid>,
    /// One set per transmitted SBR channel, even when grids are shared.
    #[wire(rename = "sbr_dtdf")]
    pub coding: Vec<DifferentialCoding>,
}

impl SbrTiming {
    pub(super) fn read(
        b: &mut impl MsbBitCursor,
        context: SbrContext<'_>,
        update: SbrUpdate,
        channels: SbrChannels,
    ) -> AACCodecResult<Option<Self>> {
        let SbrContext {
            slot,
            independent,
            previous,
        } = context;
        let f = &Self::F;
        let (n_grids, n_channels) = match channels {
            SbrChannels::Single(_) => (1, 1),
            SbrChannels::Coupled(_) => (1, 2),
            SbrChannels::Separate(_) => (2, 2),
        };
        // Only the single-channel branch of Table 47 takes a PVC mode.
        let pvc = if n_channels == 1 && slot.config().bs_pvc {
            let Some(params) = update.parameters() else {
                b.computed(f.previous_sbr_info_missing, || {
                    (SyntaxValue::Bool(true), None)
                });
                return Ok(None);
            };
            matches!(
                params.info.bs_pvc_mode,
                Some(PvcMode::Mode1 | PvcMode::Mode2)
            )
        } else {
            false
        };
        let mut grids = Vec::with_capacity(n_grids);
        for i in 0..n_grids {
            grids.push(b.scope_indexed(f.grids, i as u32, |b| {
                if pvc {
                    let start = previous.and_then(|p| p.grid).map(|grid| grid.overhang);
                    PvcGrid::read(b, start).map(SbrGrid::Pvc)
                } else {
                    // A PVC frame can leave up to three transposed slots.
                    // The ordinary grid must resume at its trailing border.
                    let previous_end = previous
                        .and_then(|p| p.grid)
                        .filter(|g| matches!(g.envelope, LastEnvelope::Pvc(_)))
                        .map(|g| g.overhang);
                    EnvelopeGrid::read(b, &mut Usac, GridFormat::Usac { previous_end })
                        .map(SbrGrid::Envelope)
                }
            })?);
        }
        let old_bands = previous
            .and_then(|p| p.parameters)
            .and_then(|p| p.bands(slot.config()));
        let bands = update.parameters().and_then(|p| p.bands(slot.config()));
        let reset = old_bands.zip(bands).is_some_and(|(old, new)| old != new);
        let mut coding = Vec::with_capacity(n_channels);
        for i in 0..n_channels {
            let grid = &grids[if n_grids == 1 { 0 } else { i }];
            let start = if independent {
                DifferentialStart::Independent
            } else {
                let prior = previous.and_then(|p| match p.grid?.envelope {
                    LastEnvelope::Standard(coarse) => coarse[i],
                    // There was no ordinary amplitude step in a PVC frame.
                    // Apply §4.3.7.2.9 of ISO/IEC 23003-7:2022. The next
                    // time difference refers to quantized indices.
                    LastEnvelope::Pvc(_) => None,
                });
                DifferentialStart::explicit(reset, prior, grid.coarse(update))
            };
            coding.push(b.scope_indexed(f.coding, i as u32, |b| {
                DifferentialCoding::read(b, &mut Usac, grid.layout(), start)
            })?);
        }
        Ok(Some(Self { grids, coding }))
    }
}
