//! H.274 V4 §8.38. AURR describes a request made by the sender.
//! Neither the request nor its absence determines permission to use a picture.
use super::VvcDisplayUpdate;
use wire_codec::{BitCursor, InspectLabel, WireCodecError, WireCodecResult, WireSchema};

const MAX_ENTRIES: usize = 256;
const ASSIGNED: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "h274.aurr_restriction", spec = media_standards::H274_V4, clause = "Table 35")]
pub enum VvcAiRestriction {
    #[inspect(value = 0)]
    Any,
    #[inspect(value = 1)]
    Training,
    #[inspect(value = 2)]
    Inference,
    #[inspect(value = 3)]
    Generative,
    #[inspect(value = 4)]
    GenerativeTraining,
    #[inspect(value = 5)]
    GenerativeInference,
    #[inspect(range = 6..=255, status = reserved)]
    Reserved(u8),
}

impl From<u8> for VvcAiRestriction {
    fn from(value: u8) -> Self {
        match value {
            0 => Self::Any,
            1 => Self::Training,
            2 => Self::Inference,
            3 => Self::Generative,
            4 => Self::GenerativeTraining,
            5 => Self::GenerativeInference,
            value => Self::Reserved(value),
        }
    }
}

impl From<VvcAiRestriction> for u8 {
    fn from(value: VvcAiRestriction) -> Self {
        match value {
            VvcAiRestriction::Any => 0,
            VvcAiRestriction::Training => 1,
            VvcAiRestriction::Inference => 2,
            VvcAiRestriction::Generative => 3,
            VvcAiRestriction::GenerativeTraining => 4,
            VvcAiRestriction::GenerativeInference => 5,
            VvcAiRestriction::Reserved(value) => value,
        }
    }
}

impl VvcAiRestriction {
    /// §8.38.2 interprets reserved categories as code 0. The original
    /// code remains available for syntax inspection and uniqueness.
    pub fn interpreted(self) -> Self {
        match self {
            Self::Reserved(_) => Self::Any,
            value => value,
        }
    }
}

/// Original context mask (Table 36). Unset bits convey no permission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcAiUsageContext(u16);

impl VvcAiUsageContext {
    pub const COMMERCIAL: u16 = 1;
    pub const NON_COMMERCIAL: u16 = 2;
    pub const OFFICIAL_GOVERNMENT: u16 = 4;
    pub const RESEARCH_AND_ACADEMIC: u16 = 8;

    pub fn is_reserved(self) -> bool {
        !(1..=15).contains(&self.0)
    }
}

impl From<VvcAiUsageContext> for u16 {
    fn from(context: VvcAiUsageContext) -> Self {
        context.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="ai_usage_restriction",spec=media_standards::H274_V4,syntax="8.38.1",semantics="8.38.2")]
#[wire_transient(aurr_context_present_flag, domain = Flag, doc = "The entry contains a context mask.")]
pub struct VvcAiUsageEntry {
    /// Original application category (Table 35).
    #[wire(values=VvcAiRestriction)]
    pub aurr_restriction: VvcAiRestriction,
    /// Original mask including reserved values. Absent means all contexts.
    #[wire(domain = Bitmask, reference(spec = media_standards::H274_V4, clause = "Table 36", role = value_table))]
    pub aurr_context: Option<VvcAiUsageContext>,
    /// Exclusion of NNPFC, NNPFA, GFV and GEFV processes for this entry.
    #[wire(domain = Flag)]
    pub aurr_sei_exclusion_flag: bool,
}

impl VvcAiUsageEntry {
    /// None indicates a request applying regardless of context. This
    /// includes present masks the decoder is required to ignore.
    pub fn interpreted_context(self) -> Option<VvcAiUsageContext> {
        self.aurr_context.filter(|c| !c.is_reserved())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="ai_usage_restrictions_request",spec=media_standards::H274_V4,syntax="8.38.1",semantics="8.38.2")]
#[wire_transient(aurr_cancel_flag, domain = Flag, doc = "Cancel the previous persistent request.")]
#[wire_transient(
    aurr_num_restrictions_minus1,
    domain = Numeric,
    doc = "Number of restriction entries minus one."
)]
pub struct VvcAiUsageRestrictionsRequest {
    /// Request persists in output order within this layer.
    #[wire(domain = Flag)]
    pub aurr_persistence_flag: bool,
    /// Distinct signalled categories, in coded order.
    #[wire(domain = Structure)]
    pub restrictions: Box<[VvcAiUsageEntry]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcAiUsageSummary {
    pub persistent: bool,
    pub count: u16,
    /// A future count, category or context occurs in the declaration.
    pub has_reserved: bool,
    /// The message detail budget was exhausted. The source remains known.
    pub omitted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcAiUsageRef<'a> {
    Detail(&'a VvcAiUsageRestrictionsRequest),
    Omitted(VvcAiUsageSummary),
    Cancelled,
}

impl VvcAiUsageRef<'_> {
    pub fn update(self) -> VvcDisplayUpdate<VvcAiUsageSummary> {
        match self {
            Self::Cancelled => VvcDisplayUpdate::Cancelled,
            Self::Detail(info) => VvcDisplayUpdate::Signalled(info.summary()),
            Self::Omitted(summary) => VvcDisplayUpdate::Signalled(summary),
        }
    }
}

impl VvcAiUsageRestrictionsRequest {
    pub fn summary(&self) -> VvcAiUsageSummary {
        VvcAiUsageSummary {
            persistent: self.aurr_persistence_flag,
            count: self.restrictions.len() as u16,
            has_reserved: self.restrictions.len() > ASSIGNED
                || self.restrictions.iter().any(|r| {
                    matches!(r.aurr_restriction, VvcAiRestriction::Reserved(_))
                        || r.aurr_context.is_some_and(VvcAiUsageContext::is_reserved)
                }),
            omitted: false,
        }
    }

    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Option<Self>> {
        let f = Self::F;
        if b.bit(f.aurr_cancel_flag)? {
            return Ok(None);
        }
        let aurr_persistence_flag = b.bit(f.aurr_persistence_flag)?;
        // The sender is limited to six entries in V4. §8.38.2 explicitly
        // requires decoders to accept the full eight-bit range of count-1.
        let count = b.try_map_ue(f.aurr_num_restrictions_minus1, |v| {
            (v < MAX_ENTRIES as u64)
                .then(|| v as usize + 1)
                .ok_or(WireCodecError::InvalidData(
                    "AURR has more than 256 entries",
                ))
        })?;
        let mut restrictions = Vec::with_capacity(count);
        let mut seen = [0u64; MAX_ENTRIES / 64];
        let entry = VvcAiUsageEntry::F;
        for i in 0..count {
            restrictions.push(b.scope_indexed(f.restrictions, i as u32, |b| {
                let aurr_restriction = b.try_map_ue(entry.aurr_restriction, |v| {
                    let code = u8::try_from(v)
                        .map_err(|_| WireCodecError::InvalidData("AURR category exceeds 255"))?;
                    let word = &mut seen[usize::from(code) / 64];
                    let bit = 1u64 << (code % 64);
                    if *word & bit != 0 {
                        return Err(WireCodecError::InvalidData("duplicate AURR category"));
                    }
                    *word |= bit;
                    Ok(VvcAiRestriction::from(code))
                })?;
                let aurr_context = if b.bit(entry.aurr_context_present_flag)? {
                    Some(VvcAiUsageContext(b.u16_bits(entry.aurr_context, 16)?))
                } else {
                    None
                };
                Ok::<_, WireCodecError>(VvcAiUsageEntry {
                    aurr_restriction,
                    aurr_context,
                    aurr_sei_exclusion_flag: b.bit(entry.aurr_sei_exclusion_flag)?,
                })
            })?);
        }
        Ok(Some(Self {
            aurr_persistence_flag,
            restrictions: restrictions.into_boxed_slice(),
        }))
    }
}
