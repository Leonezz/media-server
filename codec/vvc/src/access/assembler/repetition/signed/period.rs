use super::{
    Checked, Current, Event, Picture, Signal, VvcNalUnit,
    VvcSignedContentAssociation as Association, issue,
};
use codec_h26x::VvcSignedContentStart;
use std::collections::BTreeMap;

#[derive(Clone)]
pub(super) enum State {
    Active(Period),
    Ignored,
    Unknown,
}

// The syntax limits both the number of systems and each system's
// substream count to 256. A period needs two fixed bit sets.
#[derive(Clone, Copy, Default)]
struct Streams([u64; 4]);

impl Streams {
    fn mark(&mut self, id: u8) {
        self.0[usize::from(id) / 64] |= 1 << (id % 64);
    }
    fn contains(self, id: u8) -> bool {
        self.0[usize::from(id) / 64] & (1 << (id % 64)) != 0
    }
}

#[derive(Clone)]
pub(super) struct Period {
    start: VvcSignedContentStart,
    age: Option<u64>,
    assigned: Streams,
    closed: Streams,
    end: Option<bool>,
    invalid_verification: bool,
    pub(super) ended_here: bool,
}

impl Period {
    pub(super) fn new(start: VvcSignedContentStart, origin: bool) -> Self {
        Self {
            start,
            age: origin.then_some(0),
            assigned: Streams::default(),
            closed: Streams::default(),
            end: None,
            invalid_verification: false,
            ended_here: false,
        }
    }

    // A bare end of the supplied slice is not evidence of a completed
    // period. Only a new period, a CVS transition or EOB reaches this.
    pub(super) fn close(&self, at: usize, require_end: bool) -> Checked<()> {
        if !self.invalid_verification
            && self
                .assigned
                .0
                .iter()
                .zip(self.closed.0)
                .any(|(assigned, closed)| assigned & !closed != 0)
        {
            return Err(issue(at, "assigned verification substream lacks DSCV"));
        }
        if require_end && self.end == Some(false) {
            return Err(issue(at, "DSCV does not end signed content"));
        }
        Ok(())
    }

    fn inferred(&self, picture: Picture) -> Option<u16> {
        if self.start.implicit {
            picture.inferred
        } else {
            Some(0)
        }
    }

    fn stream(&self, raw: usize, id: u16) -> Checked<u8> {
        if id >= self.start.substreams {
            return Err(issue(raw, "verification substream outside DSCI"));
        }
        Ok(id as u8)
    }

    pub(super) fn observe<T>(
        &mut self,
        au: &Current,
        indices: &[usize],
        events: &mut [Event],
        units: &[(VvcNalUnit, T)],
    ) -> Checked<()> {
        let mut selected = BTreeMap::new();
        let mut verified_in_pu = 0u64;
        let mut verified_here = BTreeMap::new();
        let earlier = self.closed;
        self.ended_here = false;
        // An unreadable, unbound DSCV can hide an earlier verification.
        // It cannot erase a known declaration, range or end-flag conflict.
        self.invalid_verification |= au.invalid_verification;
        for &i in indices {
            let e = &mut events[i];
            if e.association == Association::Ignored {
                continue;
            }
            let raw = e.source.raw;
            let layer = units[raw].0.header().nuh_layer_id;
            let Some(&picture) = au.pictures.get(&layer.get()) else {
                continue;
            };
            if let Some(aus_ago) = self.age {
                e.association = Association::Declared { aus_ago };
            }
            match e.signal {
                Signal::Selection(v) => {
                    let sid = self.stream(raw, u16::from(v.dscs_verification_substream_id))?;
                    if verified_in_pu & super::bit(layer) != 0 || verified_here.contains_key(&sid) {
                        return Err(issue(
                            raw,
                            "DSCS follows DSCV in PU or for the same substream in AU",
                        ));
                    }
                    // §8.37.3.2. A later matching selection can repeat an
                    // earlier one only for a signed SEI. The first selection
                    // after VCL must agree with the implicit assignment.
                    if let Some((previous, _)) = selected.insert(layer.get(), (sid, raw)) {
                        if !self.start.signing || sid != previous {
                            return Err(issue(raw, "invalid repeated DSCS in PU"));
                        }
                    } else if raw > picture.first
                        && (!self.start.signing
                            || (self.start.implicit && raw < picture.last)
                            || self
                                .inferred(picture)
                                .is_some_and(|expected| expected != u16::from(sid)))
                    {
                        return Err(issue(raw, "invalid first DSCS after VCL"));
                    }
                    e.signed_selection = Some(self.start.signing);
                }
                Signal::Verification(v) => {
                    let sid = self.stream(raw, u16::from(v.dscv_verification_substream_id))?;
                    let end = v.dscv_signed_content_end_flag;
                    if self.end.is_none() && !self.invalid_verification && sid != 0 {
                        return Err(issue(raw, "first DSCV substream is not zero"));
                    }
                    if self
                        .end
                        .replace(end)
                        .is_some_and(|previous| previous != end)
                    {
                        return Err(issue(raw, "inconsistent DSCV end flags"));
                    }
                    self.ended_here = end;
                    self.closed.mark(sid);
                    verified_in_pu |= super::bit(layer);
                    verified_here.entry(sid).or_insert(raw);
                }
                _ => {}
            }
        }
        // An explicit selection can come after VCL. Assign membership
        // once the entire PU is known, using actual PU order across layers.
        for (&layer, &picture) in &au.pictures {
            let (sid, at) = if let Some(&pair) = selected.get(&layer) {
                pair
            } else if au.invalid_selection & (1u64 << layer) != 0 {
                continue;
            } else if let Some(id) = self.inferred(picture) {
                (self.stream(picture.first, id)?, picture.first)
            } else {
                continue;
            };
            if earlier.contains(sid)
                || verified_here
                    .get(&sid)
                    .is_some_and(|&at| at < picture.first)
            {
                return Err(issue(at, "verification member follows DSCV in a later PU"));
            }
            self.assigned.mark(sid);
        }
        if let Some(eob) = au.eob {
            self.close(eob, true)?;
        }
        self.age = self.age.and_then(|n| n.checked_add(1));
        Ok(())
    }
}
