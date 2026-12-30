//! Session-local capture identities. A physical observation and claims about
//! the receiving track can arrive in either order.

use crate::{RtpDecision, RtpNegotiationId, RtpTrackConfig, RtxSkip};

/// One input plus the first accepted unit of the reorder window, if distinct.
/// A generation is a receiver reference, never another media contribution.
#[derive(Debug, Clone, Copy)]
pub struct RtpUnitLinks<T> {
    input: T,
    generation: Option<T>,
}

impl<T> RtpUnitLinks<T> {
    pub fn new(input: T, generation: Option<T>) -> Self
    where
        T: PartialEq,
    {
        Self {
            generation: generation.filter(|id| *id != input),
            input,
        }
    }

    pub fn input(&self) -> &T {
        &self.input
    }

    pub fn links(self) -> impl Iterator<Item = T> {
        std::iter::once(self.input).chain(self.generation)
    }

    /// Prepare all links before committing either one to a live capture.
    pub fn try_map<U, E>(
        self,
        mut prepare: impl FnMut(T) -> Result<U, E>,
    ) -> Result<RtpUnitLinks<U>, E> {
        Ok(RtpUnitLinks {
            input: prepare(self.input)?,
            generation: self.generation.map(prepare).transpose()?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TapUnitKind {
    ReceivedRtp,
    ReceivedRtx { header: RtxHeader, payload_type: u8 },
    Other,
}

impl TapUnitKind {
    /// Only the producer classifies a packet as RTX. Ordinary RTP can
    /// carry RED, parity or a rejected payload, not necessarily primary PT.
    pub fn received_rtp(ssrc: u32, seq: u16, payload_type: u8, is_rtx: bool) -> Self {
        if is_rtx {
            Self::ReceivedRtx {
                header: RtxHeader { ssrc, seq },
                payload_type,
            }
        } else {
            Self::ReceivedRtp
        }
    }

    fn check_receive(
        self,
        required: Option<RtxHeader>,
        input: InputOutcome,
    ) -> Result<(), TapUnitConflict> {
        match (self, required) {
            (Self::Other, _) => Err(TapUnitConflict::Transport),
            (Self::ReceivedRtx { .. }, _) if input == InputOutcome::Compound => {
                Err(TapUnitConflict::Transport)
            }
            (_, None) => Ok(()),
            (Self::ReceivedRtx { header, .. }, Some(expected)) if header == expected => Ok(()),
            _ => Err(TapUnitConflict::Transport),
        }
    }
}

/// Physical identity captured before decapsulation. Neither the recovered
/// sequence number nor the media SSRC describes the outer datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtxHeader {
    pub ssrc: u32,
    pub seq: u16,
}

impl RtpDecision {
    pub fn rtx_header(&self) -> Option<RtxHeader> {
        match *self {
            Self::RtxRecovered {
                rtx_ssrc, rtx_seq, ..
            }
            | Self::RtxSkipped {
                rtx_ssrc, rtx_seq, ..
            } => Some(RtxHeader {
                ssrc: rtx_ssrc,
                seq: rtx_seq,
            }),
            Self::SequenceGap { .. } | Self::Admission { .. } => None,
        }
    }
}

/// Constraints within one explicitly identified receiver installation.
/// A missing configuration leaves RTX open. A configuration without RTX
/// explicitly rules it out. A decision can precede the datagram and its PT.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum RtxBinding {
    #[default]
    Unknown,
    Disabled,
    Required,
    Payload(u8),
}

impl RtxBinding {
    pub fn configured<C>(config: &RtpTrackConfig<C>) -> Self {
        config.rtx.map_or(Self::Disabled, |rtx| {
            Self::Payload(rtx.payload.payload_type)
        })
    }

    pub fn merge(self, other: Self) -> Result<Self, TapUnitConflict> {
        match (self, other) {
            (Self::Unknown, value) | (value, Self::Unknown) => Ok(value),
            (Self::Required, value @ Self::Payload(_))
            | (value @ Self::Payload(_), Self::Required) => Ok(value),
            _ if self == other => Ok(self),
            _ => Err(TapUnitConflict::Receiver),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TapUnitConflict {
    #[error("duplicate physical unit in one capture")]
    Duplicate,
    #[error("RTP receive evidence conflicts with the inbound packet")]
    Transport,
    #[error("RTP evidence conflicts with the receiver identity or mapping")]
    Receiver,
}

#[derive(Debug, Clone, Copy)]
struct Receiver {
    track_key: u64,
    negotiation: Option<RtpNegotiationId>,
    input: InputOutcome,
}

/// RED can admit several sequences from one datagram. Retain only whether
/// they agree until a packet or a decision identifies the input as RTX.
/// RTX has exactly one original sequence, or was skipped before admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputOutcome {
    Unseen,
    Media(u16),
    Compound,
    Recovered { seq: u16, repaired_gap: bool },
    Skipped(RtxSkip),
}

impl InputOutcome {
    fn merge(self, decision: RtpDecision) -> Result<Self, TapUnitConflict> {
        use InputOutcome::*;
        let next = match decision {
            RtpDecision::Admission { seq, .. }
            | RtpDecision::SequenceGap {
                actual_seq: seq, ..
            } => Media(seq),
            RtpDecision::RtxRecovered {
                recovered_seq,
                repaired_gap,
                ..
            } => Recovered {
                seq: recovered_seq,
                repaired_gap,
            },
            RtpDecision::RtxSkipped { reason, .. } => Skipped(reason),
        };
        match (self, next) {
            (Unseen, _) => Ok(next),
            _ if self == next => Ok(self),
            (Media(_) | Compound, Media(_)) => Ok(Compound),
            (Media(seq), recovered @ Recovered { seq: osn, .. })
            | (recovered @ Recovered { seq: osn, .. }, Media(seq))
                if seq == osn =>
            {
                Ok(recovered)
            }
            _ => Err(TapUnitConflict::Transport),
        }
    }
}

/// A pending header is needed only until the corresponding packet arrives.
/// The observation then owns the single checked copy of that identity.
#[derive(Debug, Clone, Copy)]
enum Physical<P> {
    Pending(Option<RtxHeader>),
    Observed(TapUnitKind, P),
}

/// A unit may be referenced before it is observed. Live capture stores the
/// actual PacketId, while a payload-free archive records presence with ().
/// Transitions return a new value, leaving the original intact on conflict.
#[derive(Debug, Clone, Copy)]
pub struct TapUnitBinding<P> {
    physical: Physical<P>,
    receiver: Option<Receiver>,
}

impl<P> Default for TapUnitBinding<P> {
    fn default() -> Self {
        Self {
            physical: Physical::Pending(None),
            receiver: None,
        }
    }
}

impl<P: Copy> TapUnitBinding<P> {
    pub fn observed(&self) -> Option<P> {
        match self.physical {
            Physical::Pending(_) => None,
            Physical::Observed(_, packet) => Some(packet),
        }
    }

    pub fn observe(mut self, kind: TapUnitKind, packet: P) -> Result<Self, TapUnitConflict> {
        let Physical::Pending(required) = self.physical else {
            return Err(TapUnitConflict::Duplicate);
        };
        if let Some(owner) = self.receiver {
            kind.check_receive(required, owner.input)?;
        }
        self.physical = Physical::Observed(kind, packet);
        Ok(self)
    }

    /// A distinct generation is a receiver reference only. Its input
    /// decisions belong to the packet that opened the window.
    pub fn claim(
        mut self,
        track_key: u64,
        negotiation: Option<RtpNegotiationId>,
        decision: Option<RtpDecision>,
    ) -> Result<Self, TapUnitConflict> {
        let owner = self.receiver.get_or_insert(Receiver {
            track_key,
            negotiation,
            input: InputOutcome::Unseen,
        });
        if owner.track_key != track_key {
            return Err(TapUnitConflict::Receiver);
        }
        if let Some(id) = negotiation
            && *owner.negotiation.get_or_insert(id) != id
        {
            return Err(TapUnitConflict::Receiver);
        }
        let rtx = if let Some(decision) = decision {
            owner.input = owner.input.merge(decision)?;
            decision.rtx_header()
        } else {
            None
        };
        match &mut self.physical {
            Physical::Observed(kind, _) => kind.check_receive(rtx, owner.input)?,
            Physical::Pending(required) => {
                if let Some(header) = rtx
                    && *required.get_or_insert(header) != header
                {
                    return Err(TapUnitConflict::Transport);
                }
            }
        }
        Ok(self)
    }

    /// Only an explicit negotiation can constrain a selected mapping. This
    /// does not supply a missing negotiation on any individual observation.
    pub fn rtx_binding(&self) -> Option<(RtpNegotiationId, u64, RtxBinding)> {
        let owner = self.receiver?;
        let requirement = match self.physical {
            Physical::Observed(TapUnitKind::ReceivedRtx { payload_type, .. }, _) => {
                RtxBinding::Payload(payload_type)
            }
            Physical::Pending(Some(_)) => RtxBinding::Required,
            _ => return None,
        };
        Some((owner.negotiation?, owner.track_key, requirement))
    }
}
