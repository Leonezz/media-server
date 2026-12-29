//! Session-local capture identities. A physical observation and claims about
//! the receiving track can arrive in either order.

use crate::RtpNegotiationId;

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
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TapUnitConflict {
    #[error("duplicate physical unit in one capture")]
    Duplicate,
    #[error("RTP receive evidence requires an inbound RTP unit")]
    Transport,
    #[error("conflicting receivers for the same RTP unit")]
    Receiver,
}

#[derive(Debug, Clone, Copy)]
struct Receiver {
    track_key: u64,
    negotiation: Option<RtpNegotiationId>,
}

/// A unit may be referenced before it is observed. Live capture stores the
/// actual PacketId, while a payload-free archive records presence with ().
/// Transitions return a new value, leaving the original intact on conflict.
#[derive(Debug, Clone, Copy)]
pub struct TapUnitBinding<P> {
    observed: Option<(TapUnitKind, P)>,
    receiver: Option<Receiver>,
}

impl<P> Default for TapUnitBinding<P> {
    fn default() -> Self {
        Self {
            observed: None,
            receiver: None,
        }
    }
}

impl<P: Copy> TapUnitBinding<P> {
    pub fn observed(&self) -> Option<P> {
        self.observed.map(|(_, packet)| packet)
    }

    pub fn observe(mut self, kind: TapUnitKind, packet: P) -> Result<Self, TapUnitConflict> {
        if self.observed.is_some() {
            return Err(TapUnitConflict::Duplicate);
        }
        if kind != TapUnitKind::ReceivedRtp && self.receiver.is_some() {
            return Err(TapUnitConflict::Transport);
        }
        self.observed = Some((kind, packet));
        Ok(self)
    }

    /// RED can admit several sequences from one unit and RTX may rewrite
    /// SSRC, PT and sequence. Only explicit receiver identities constrain
    /// the binding. Unknown negotiations on individual events stay unknown.
    pub fn claim(
        mut self,
        track_key: u64,
        negotiation: Option<RtpNegotiationId>,
    ) -> Result<Self, TapUnitConflict> {
        if matches!(self.observed, Some((TapUnitKind::Other, _))) {
            return Err(TapUnitConflict::Transport);
        }
        let owner = self.receiver.get_or_insert(Receiver {
            track_key,
            negotiation,
        });
        if owner.track_key != track_key {
            return Err(TapUnitConflict::Receiver);
        }
        if let Some(id) = negotiation
            && *owner.negotiation.get_or_insert(id) != id
        {
            return Err(TapUnitConflict::Receiver);
        }
        Ok(self)
    }
}
