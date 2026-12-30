//! Inverse differential coding is shared between AAC and USAC. The
//! respective grammars still own their bits and their field diagnostics.
use std::sync::Arc;

use super::{Packet, qmf};
use crate::sbr::{BandCoding, ScaleKind};

pub(super) enum PredictionError {
    Missing,
    OutsideGrid(u8),
}

/// The ordinary differential predictor of a PVC-capable channel. PVC
/// predicts energies, but never writes quantized envelope levels. Keep
/// these by high-resolution band number, even across a crossover change.
/// Noise has its own transmitted levels in every packet.
#[derive(Clone, Debug)]
pub(super) struct EnvelopeMemory(Arc<[i16; qmf::BANDS]>);

impl EnvelopeMemory {
    pub(super) fn after(packet: &Packet, previous: Option<&Packet>) -> Self {
        let prior = previous.and_then(|p| p.envelope_memory.as_ref());
        let Some(last) = packet.levels.last() else {
            // PVC does not transmit a row. An untouched bank starts at zero.
            return prior
                .cloned()
                .unwrap_or_else(|| Self(Arc::new([0; qmf::BANDS])));
        };
        let frequencies = packet.bands.frequencies();
        let borders = frequencies.grid(packet.grid.high(packet.levels.len() - 1));
        let mut levels = prior.map_or([0; qmf::BANDS], |p| *p.0);
        // A low-resolution row updates all the high bands it covers.
        // A shorter grid leaves higher predictor slots undisturbed.
        for (level, band) in levels.iter_mut().zip(frequencies.grid(true).windows(2)) {
            *level = last[borders.partition_point(|&x| x <= band[0]) - 1];
        }
        Self(Arc::new(levels))
    }

    fn predict(&self, packet: &Packet, edge: u8) -> Result<i16, PredictionError> {
        let high = packet.bands.frequencies().grid(true);
        high[..high.len() - 1]
            .binary_search(&edge)
            .map(|band| self.0[band])
            .map_err(|_| PredictionError::OutsideGrid(edge))
    }
}

pub(super) struct Coding {
    pub(super) syntax: BandCoding,
    multiplier: i16,
    max: i16,
}

impl Coding {
    pub(super) fn new(coarse: bool, balance: bool, kind: ScaleKind) -> Self {
        Self {
            syntax: BandCoding::new(kind, balance, coarse),
            multiplier: if balance { 2 } else { 1 },
            max: match kind {
                ScaleKind::Noise if balance => 24,
                ScaleKind::Noise => 30,
                ScaleKind::Envelope if coarse => 63,
                ScaleKind::Envelope => 127,
            },
        }
    }

    pub(super) fn kind(&self) -> ScaleKind {
        match self.syntax {
            BandCoding::EnvelopeLevel { .. } | BandCoding::EnvelopeBalance { .. } => {
                ScaleKind::Envelope
            }
            BandCoding::NoiseLevel | BandCoding::NoiseBalance => ScaleKind::Noise,
        }
    }

    pub(super) fn borders<'a>(&self, packet: &'a Packet, index: usize) -> &'a [u8] {
        let frequencies = packet.bands.frequencies();
        if self.kind() == ScaleKind::Noise {
            frequencies.noise_borders()
        } else {
            frequencies.grid(packet.grid.high(index))
        }
    }

    /// A change of frequency resolution maps each new band to the
    /// previous interval containing its lower edge.
    pub(super) fn predict(
        &self,
        current: &Packet,
        previous: Option<&Packet>,
        rows: &[Vec<i16>],
        edge: u8,
    ) -> Result<i16, PredictionError> {
        let (packet, prior) = if rows.is_empty() {
            let packet = previous.ok_or(PredictionError::Missing)?;
            let prior = if self.kind() == ScaleKind::Noise {
                &packet.floors
            } else if let Some(reference) = &packet.envelope_memory {
                return reference.predict(current, edge);
            } else {
                &packet.levels
            };
            (packet, prior.as_slice())
        } else {
            (current, rows)
        };
        let values = prior.last().ok_or(PredictionError::Missing)?;
        let grid = self.borders(packet, prior.len() - 1);
        let upper = grid.partition_point(|&x| x <= edge);
        upper
            .checked_sub(1)
            .and_then(|i| values.get(i))
            .copied()
            .ok_or(PredictionError::OutsideGrid(edge))
    }

    pub(super) fn resolve(&self, base: i16, coded: i16) -> Result<i16, i16> {
        // The start widths and centered codebooks bound the coded term.
        // Check the reconstructed index as well. On a transition to
        // coupling, the previous right channel can supply an odd base
        // even though every transmitted balance step is doubled.
        let value = base + self.multiplier * coded;
        if (0..=self.max).contains(&value) && value % self.multiplier == 0 {
            Ok(value)
        } else {
            Err(value)
        }
    }
}
