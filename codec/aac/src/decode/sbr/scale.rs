//! Inverse differential coding is shared between AAC and USAC. The
//! respective grammars still own their bits and their field diagnostics.
use super::Packet;
use crate::sbr::{BandCoding, ScaleKind};

pub(super) enum PredictionError {
    Missing,
    OutsideGrid(u8),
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
