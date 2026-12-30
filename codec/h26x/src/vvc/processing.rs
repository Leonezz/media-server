//! H.274 §8.30.1. The declared processing chain and its preferred
//! order do not imply that a decoder has executed any of its processes.
use std::{collections::BTreeMap, sync::Arc};
use wire_codec::{BitCursor, InspectLabel, WireCodecError, WireCodecResult, WireSchema};

// The complete SeiProcessingOrderSeiList in H.266 V4 D.12.13.
macro_rules! processing_types {
    ($($name:ident = $code:literal,)+) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
        #[inspect(table="h266.processing_order",spec=media_standards::H266_V4,clause="Annex D.12.13")]
        #[repr(u16)]
        pub enum VvcProcessingType {
            $(#[inspect(value=$code)] $name = $code,)+
        }

        impl VvcProcessingType {
            pub fn from_code(code: u32) -> Option<Self> {
                Some(match code {
                    $($code => Self::$name,)+
                    _ => return None,
                })
            }
        }
    };
}

processing_types! {
    Filler = 3,
    RegisteredUserData = 4,
    UnregisteredUserData = 5,
    FilmGrain = 19,
    FramePacking = 45,
    DisplayOrientation = 47,
    MasteringDisplay = 137,
    ColourTransform = 142,
    ContentLight = 144,
    AlternativeTransfer = 147,
    AmbientViewing = 148,
    ContentColourVolume = 149,
    EquirectangularProjection = 150,
    GeneralizedCubemapProjection = 153,
    RegionWisePacking = 155,
    AlphaChannel = 165,
    DepthRepresentation = 177,
    AnnotatedRegions = 202,
    SampleAspectRatio = 204,
    NeuralFilterCharacteristics = 210,
    NeuralFilterActivation = 211,
    ObjectMask = 217,
    Modality = 218,
    AiUsageRestrictionsRequest = 225,
    PackedRegions = 226,
}

impl VvcProcessingType {
    /// H.266 D.12.13 SpoProcessSeiList. Other entries describe properties.
    pub fn is_process(self) -> bool {
        matches!(
            self,
            Self::FilmGrain
                | Self::DisplayOrientation
                | Self::ColourTransform
                | Self::RegionWisePacking
                | Self::NeuralFilterActivation
                | Self::PackedRegions
        )
    }
}

/// The sender's suitability indication for each use of a chain's output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table="h274.po_suitability",spec=media_standards::H274_V4,clause="8.30.1.2")]
pub enum VvcProcessingSuitability {
    #[inspect(value = 0)]
    Unknown,
    #[inspect(value = 1)]
    Unsuitable,
    #[inspect(value = 2)]
    Suitable,
    #[inspect(value = 3)]
    Optimal,
}

impl VvcProcessingSuitability {
    pub(super) fn from_bits(v: u64) -> Self {
        [
            Self::Unknown,
            Self::Unsuitable,
            Self::Suitable,
            Self::Optimal,
        ][v as usize]
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="sei_processing_order",spec=media_standards::H274_V4,syntax="8.30.1.1",semantics="8.30.1.2",
reference(spec=media_standards::H266_V4,clause="Annex D.12.13",role=semantics))]
#[wire_transient(po_num_sei_msg_types_minus1, domain = Numeric, doc = "Number of entries minus one.")]
#[wire_transient(
    po_complexity_info_present_flag,
    domain = Flag,
    doc = "Neural filter complexity information follows."
)]
#[wire_scope(
    prefixes,
    doc = "Prefix indications in their separate syntax loop, indexed like entries."
)]
pub struct VvcSeiProcessingOrder {
    /// Processing chain identifier, scoped to the CLVS.
    #[wire(domain = Identifier)]
    pub po_id: u8,
    /// Suitability for human viewing.
    #[wire(values=VvcProcessingSuitability)]
    pub po_for_human_viewing_idc: VvcProcessingSuitability,
    /// Suitability for machine analysis.
    #[wire(values=VvcProcessingSuitability)]
    pub po_for_machine_analysis_idc: VvcProcessingSuitability,
    /// Encoders write zero. A decoder ignores this value only.
    #[wire(domain = Reserved)]
    pub po_reserved_zero_4bits: u8,
    /// Requires breadth-first handling if the chain is performed.
    #[wire(domain = Flag)]
    pub po_breadth_first_flag: bool,
    /// Entries in nondecreasing preferred order. Equal values are allowed.
    #[wire(domain = Structure)]
    pub entries: Box<[VvcProcessingEntry]>,
    /// Complexity of neural filters declared for this chain.
    #[wire(domain = Structure)]
    pub complexity: Option<VvcProcessingComplexity>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="processing_entry",spec=media_standards::H274_V4,syntax="8.30.1.1",semantics="8.30.1.2")]
#[wire_transient(
    po_sei_prefix_flag,
    domain = Flag,
    doc = "This entry has a prefix in the second loop."
)]
pub struct VvcProcessingEntry {
    /// Select PON-nested messages instead of unwrapped messages.
    #[wire(domain = Flag)]
    pub po_sei_wrapping_flag: bool,
    /// Together with the degree flag, indicates sub-chain boundaries.
    #[wire(domain = Flag)]
    pub po_sei_importance_flag: bool,
    /// The second bit in the Table 24 interpretation.
    #[wire(domain = Flag)]
    pub po_sei_processing_degree_flag: bool,
    /// Message family, a twelve-bit code in H.274 V4.
    #[wire(values=VvcProcessingType)]
    pub po_sei_payload_type: VvcProcessingType,
    /// Preferred processing order. Equal numbers express no preference.
    #[wire(domain = Numeric)]
    pub po_sei_processing_order: u8,
    /// The corresponding optional prefix, excluding byte alignment.
    #[wire(domain = Structure)]
    pub prefix: Option<VvcProcessingPrefix>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="processing_prefix",spec=media_standards::H274_V4,syntax="8.30.1.1",semantics="8.30.1.2")]
#[wire_scope(bits, doc = "One bit of the SEI payload prefix.")]
#[wire_scope(alignment, doc = "Prefix byte alignment.")]
#[wire_transient(po_byte_alignment_bit_equal_to_one, domain = Reserved, doc = "Required one bit.")]
pub struct VvcProcessingPrefix {
    /// Exact prefix length minus one, including partial octets.
    #[wire(domain = Numeric)]
    pub po_num_bits_in_prefix_indication_minus1: u8,
    /// Each bit belongs to the prefix for the selected SEI payload type.
    /// Packed MSB first. Unused low bits are zero here.
    #[wire(domain = Contextual)]
    pub po_sei_prefix_data_bit: Box<[u8]>,
    // Derived while checking the bits above at their original cursor.
    #[wire(skip)]
    neural_id: Option<u32>,
}

impl VvcProcessingPrefix {
    /// The complete nnpfc_id or nnpfa_target_id, if the prefix reaches it.
    /// A purpose alone does not identify a particular neural filter.
    pub fn neural_filter_id(&self) -> Option<u32> {
        self.neural_id
    }

    pub fn bit_len(&self) -> u16 {
        u16::from(self.po_num_bits_in_prefix_indication_minus1) + 1
    }

    /// The start of a logical payload, excluding its type and size.
    pub fn matches(&self, rbsp: &[u8]) -> bool {
        let len = usize::from(self.bit_len());
        let n = len / 8;
        let Some(first) = self.po_sei_prefix_data_bit.get(..n) else {
            return false;
        };
        if rbsp.get(..n) != Some(first) {
            return false;
        }
        let rest = len % 8;
        rest == 0
            || self
                .po_sei_prefix_data_bit
                .get(n)
                .zip(rbsp.get(n))
                .is_some_and(|(&a, &b)| (a ^ b) >> (8 - rest) == 0)
    }

    fn decode(
        b: &mut impl BitCursor,
        kind: VvcProcessingType,
        mut on_id: impl FnMut(Option<u32>) -> WireCodecResult<()>,
    ) -> WireCodecResult<Self> {
        let mut neural_id = None;
        let f = Self::F;
        let minus1 = b.u8_bits(f.po_num_bits_in_prefix_indication_minus1, 8)?;
        let bits = u32::from(minus1) + 1;
        let mut data = vec![0u8; bits.div_ceil(8) as usize];
        for j in 0..bits {
            b.scope_indexed(f.bits, j, |b| {
                b.try_map_bit(f.po_sei_prefix_data_bit, |value| -> WireCodecResult<()> {
                    data[j as usize / 8] |= u8::from(value) << (7 - j % 8);
                    if j + 1 == bits {
                        neural_id = super::manifest::validate_prefix(kind as u16, &data, bits)?;
                        on_id(neural_id)?;
                    }
                    Ok(())
                })
            })?;
        }
        let mut i = 0;
        while !b.is_byte_aligned() {
            b.scope_indexed(f.alignment, i, |b| {
                b.try_map_bit(f.po_byte_alignment_bit_equal_to_one, |one| {
                    one.then_some(())
                        .ok_or(WireCodecError::InvalidData("zero SPO prefix alignment bit"))
                })
            })?;
            i += 1;
        }
        Ok(Self {
            po_num_bits_in_prefix_indication_minus1: minus1,
            po_sei_prefix_data_bit: data.into_boxed_slice(),
            neural_id,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table="h274.po_parameter_type",spec=media_standards::H274_V4,clause="8.30.1.2")]
pub enum VvcProcessingParameterType {
    #[inspect(value = 0)]
    Integer,
    #[inspect(value = 1)]
    FloatingOrInteger,
    #[inspect(value = 2)]
    Binary,
    #[inspect(value = 3)]
    Reserved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="processing_complexity",spec=media_standards::H274_V4,syntax="8.30.1.1",semantics="8.30.1.2")]
pub struct VvcProcessingComplexity {
    /// Parameter type for neural filters in this chain.
    #[wire(values=VvcProcessingParameterType)]
    pub po_parameter_type_idc: VvcProcessingParameterType,
    /// Absent for binary parameters.
    #[wire(domain = Numeric)]
    pub po_log2_parameter_bit_length_minus3: Option<u8>,
    /// Parameter count indication. Zero means unknown.
    #[wire(domain = Numeric)]
    pub po_num_parameters_idc: u8,
    /// Thousands of multiply-accumulates per sample. Zero means unknown.
    #[wire(domain = Numeric)]
    pub po_num_kmac_operations_idc: u32,
    /// Uncompressed parameter size. Zero means unknown.
    #[wire(domain = Numeric)]
    pub po_total_kilobyte_size: u32,
}

impl VvcProcessingParameterType {
    pub(super) fn from_bits(value: u8) -> Self {
        match value {
            0 => VvcProcessingParameterType::Integer,
            1 => VvcProcessingParameterType::FloatingOrInteger,
            2 => VvcProcessingParameterType::Binary,
            _ => VvcProcessingParameterType::Reserved,
        }
    }
}

impl VvcProcessingComplexity {
    fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let ty = VvcProcessingParameterType::from_bits(b.u8_bits(f.po_parameter_type_idc, 2)?);
        let count = |v: u64| {
            (v < u64::from(u32::MAX))
                .then_some(v as u32)
                .ok_or(WireCodecError::InvalidData(
                    "SPO complexity value exceeds 2^32 - 2",
                ))
        };
        Ok(Self {
            po_parameter_type_idc: ty,
            po_log2_parameter_bit_length_minus3: (ty != VvcProcessingParameterType::Binary)
                .then(|| b.u8_bits(f.po_log2_parameter_bit_length_minus3, 2))
                .transpose()?,
            po_num_parameters_idc: b.u8_bits(f.po_num_parameters_idc, 6)?,
            po_num_kmac_operations_idc: b.try_map_ue(f.po_num_kmac_operations_idc, count)?,
            po_total_kilobyte_size: b.try_map_ue(f.po_total_kilobyte_size, count)?,
        })
    }
}

// §8.30.1.2 (105)–(106). Every entry is a stage, even when adjacent
// preferred orders are equal. Each condition uses only earlier entries.
#[derive(Default)]
struct Stages {
    previous: Option<u8>,
    projection: Option<VvcProcessingType>,
    packing: Option<u8>,
    region_packing: Option<u8>,
    restrictions: Option<u8>,
    process: Option<u8>,
    filter: Option<u8>,
    activation: Option<u8>,
    open: bool,
    open_ended: bool,
    direct: [[u64; 4]; 2],
}

impl Stages {
    fn degree(&mut self, important: bool, degree: bool) -> WireCodecResult<bool> {
        match (important, degree) {
            (true, false) => {
                self.open_ended |= self.open;
                self.open = true;
            }
            (false, true) if !self.open => {
                return Err(WireCodecError::InvalidData("end outside an SPO sub-chain"));
            }
            (false, true) => self.open = false,
            (true, true) if !self.open && self.open_ended => {
                return Err(WireCodecError::InvalidData(
                    "required SPO stage follows an open-ended sub-chain",
                ));
            }
            _ => {}
        }
        Ok(degree)
    }

    fn prefix(
        &mut self,
        ty: VvcProcessingType,
        wrapped: bool,
        flag: bool,
    ) -> WireCodecResult<bool> {
        if !wrapped {
            let code = ty as usize;
            let bit = 1u64 << (code % 64);
            if self.direct[usize::from(!flag)][code / 64] & bit != 0 {
                return Err(WireCodecError::InvalidData(
                    "conflicting direct SPO prefix flags",
                ));
            }
            self.direct[usize::from(flag)][code / 64] |= bit;
        }
        Ok(flag)
    }

    fn order(&mut self, ty: VvcProcessingType, order: u8, last: bool) -> WireCodecResult<u8> {
        use VvcProcessingType::*;
        let error = WireCodecError::InvalidData("invalid SPO stage order");
        if self.previous.is_some_and(|v| v > order) {
            return Err(error);
        }
        self.previous = Some(order);
        if ty.is_process() {
            if self.restrictions.is_some() {
                return Err(error);
            }
            self.process = Some(order);
        }
        match ty {
            EquirectangularProjection | GeneralizedCubemapProjection => {
                if self.projection.is_some_and(|v| v != ty)
                    || self.region_packing.is_some_and(|v| v >= order)
                    || self.packing.is_some_and(|v| v >= order)
                {
                    return Err(error);
                }
                self.projection = Some(ty);
            }
            FramePacking => {
                if self.projection.is_some() || self.region_packing.is_some_and(|v| v >= order) {
                    return Err(error);
                }
                self.packing = Some(order);
            }
            RegionWisePacking => {
                if self.projection.is_some() || self.packing.is_some() {
                    return Err(error);
                }
                self.region_packing = Some(order);
            }
            AiUsageRestrictionsRequest => {
                if self.process.is_some_and(|v| v >= order) {
                    return Err(error);
                }
                self.restrictions = Some(order);
            }
            NeuralFilterCharacteristics => self.filter = Some(order),
            NeuralFilterActivation => self.activation = Some(order),
            _ => {}
        }
        if last {
            if self.region_packing.is_some() && self.projection.is_none() {
                return Err(WireCodecError::InvalidData(
                    "SPO region packing without projection",
                ));
            }
            // The filter identity is not necessarily part of either prefix.
            // A later activation is necessary but does not prove an ID match.
            if self
                .filter
                .is_some_and(|v| self.activation.is_none_or(|n| n <= v))
            {
                return Err(WireCodecError::InvalidData(
                    "SPO neural filter without later activation",
                ));
            }
        }
        Ok(order)
    }

    fn entry(
        &mut self,
        b: &mut impl BitCursor,
        last: bool,
    ) -> WireCodecResult<(VvcProcessingEntry, bool)> {
        let f = VvcProcessingEntry::F;
        let wrapped = b.bit(f.po_sei_wrapping_flag)?;
        let important = b.bit(f.po_sei_importance_flag)?;
        let degree = b.try_map_bit(f.po_sei_processing_degree_flag, |v| {
            self.degree(important, v)
        })?;
        let ty = b.try_map_bits(f.po_sei_payload_type, 12, |v| {
            VvcProcessingType::from_code(v as u32).ok_or(WireCodecError::InvalidData(
                "payload type outside SeiProcessingOrderSeiList",
            ))
        })?;
        let prefix = b.try_map_bit(f.po_sei_prefix_flag, |v| self.prefix(ty, wrapped, v))?;
        let order = b.try_map_bits(f.po_sei_processing_order, 8, |v| {
            self.order(ty, v as u8, last)
        })?;
        Ok((
            VvcProcessingEntry {
                po_sei_wrapping_flag: wrapped,
                po_sei_importance_flag: important,
                po_sei_processing_degree_flag: degree,
                po_sei_payload_type: ty,
                po_sei_processing_order: order,
                prefix: None,
            },
            prefix,
        ))
    }
}

// H.274 §8.30.1.2. The first loop establishes all possible later
// unprefixed activations. Prefixes then arrive in nondecreasing stage
// order. One pending stage per distinct ID suffices, even for duplicates.
#[derive(Default)]
struct NeuralStages {
    unrestricted: Option<u8>,
    last_prefix: Option<usize>,
    pending: BTreeMap<u32, u8>,
}

impl NeuralStages {
    fn stage(&mut self, i: usize, e: &VvcProcessingEntry, has_prefix: bool) {
        use VvcProcessingType::{NeuralFilterActivation, NeuralFilterCharacteristics};
        match (e.po_sei_payload_type, has_prefix) {
            (NeuralFilterActivation, false) => self.unrestricted = Some(e.po_sei_processing_order),
            (NeuralFilterActivation | NeuralFilterCharacteristics, true) => {
                self.last_prefix = Some(i)
            }
            _ => (),
        }
    }

    fn observe(
        &mut self,
        i: usize,
        e: &VvcProcessingEntry,
        id: Option<u32>,
    ) -> WireCodecResult<()> {
        use VvcProcessingType::{NeuralFilterActivation, NeuralFilterCharacteristics};
        let stage = e.po_sei_processing_order;
        match (e.po_sei_payload_type, id) {
            (NeuralFilterCharacteristics, Some(id))
                if self.unrestricted.is_none_or(|v| v <= stage) =>
            {
                self.pending.insert(id, stage);
            }
            (NeuralFilterActivation, Some(id))
                if self.pending.get(&id).is_some_and(|&v| v < stage) =>
            {
                self.pending.remove(&id);
            }
            _ => (),
        }
        if self.last_prefix == Some(i) && !self.pending.is_empty() {
            return Err(WireCodecError::InvalidData(
                "SPO has no later activation for the indicated neural filter ID",
            ));
        }
        Ok(())
    }
}

impl VvcSeiProcessingOrder {
    pub const PAYLOAD_TYPE: u32 = 213;

    /// §8.30.1.2 directs decoders to ignore the whole declaration for
    /// these reserved codes. The original fields remain inspectable.
    pub fn ignored(&self) -> bool {
        self.complexity.is_some_and(|c| {
            c.po_parameter_type_idc == VvcProcessingParameterType::Reserved
                || c.po_num_parameters_idc > 52
        })
    }

    pub(super) fn detail_bytes(&self) -> usize {
        2 * size_of::<usize>()
            + size_of::<Self>()
            + size_of_val(self.entries.as_ref())
            + self
                .entries
                .iter()
                .filter_map(|e| e.prefix.as_ref())
                .map(|v| v.po_sei_prefix_data_bit.len())
                .sum::<usize>()
    }

    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Arc<Self>> {
        use VvcProcessingSuitability as Use;
        let f = Self::F;
        let po_id = b.u8_bits(f.po_id, 8)?;
        let human = Use::from_bits(b.bits(f.po_for_human_viewing_idc, 2)?);
        let machine = b.try_map_bits(f.po_for_machine_analysis_idc, 2, |v| {
            let value = Use::from_bits(v);
            if human == Use::Unsuitable && value == Use::Unsuitable {
                Err(WireCodecError::InvalidData("SPO unsuitable for both uses"))
            } else {
                Ok(value)
            }
        })?;
        let po_reserved_zero_4bits = b.u8_bits(f.po_reserved_zero_4bits, 4)?;
        let last = u32::from(b.u8_bits(f.po_num_sei_msg_types_minus1, 7)?);
        let po_breadth_first_flag = b.bit(f.po_breadth_first_flag)?;
        let mut stages = Stages::default();
        let mut neural = NeuralStages::default();
        let mut prefixes = 0u128;
        let mut entries = Vec::new();
        for i in 0..=last {
            let (entry, has_prefix) =
                b.scope_indexed(f.entries, i, |b| stages.entry(b, i == last))?;
            neural.stage(i as usize, &entry, has_prefix);
            prefixes |= u128::from(has_prefix) << i;
            entries.push(entry);
        }
        for (i, entry) in entries.iter_mut().enumerate() {
            if prefixes & (1u128 << i) != 0 {
                entry.prefix = Some(b.scope_indexed(f.prefixes, i as u32, |b| {
                    VvcProcessingPrefix::decode(b, entry.po_sei_payload_type, |id| {
                        neural.observe(i, entry, id)
                    })
                })?);
            }
        }
        let has_complexity = b.try_map_bit(f.po_complexity_info_present_flag, |flag| {
            if flag && stages.activation.is_none() {
                Err(WireCodecError::InvalidData(
                    "SPO complexity without neural filter activation",
                ))
            } else {
                Ok(flag)
            }
        })?;
        let complexity = has_complexity
            .then(|| b.scope(f.complexity, VvcProcessingComplexity::decode))
            .transpose()?;
        Ok(Arc::new(Self {
            po_id,
            po_for_human_viewing_idc: human,
            po_for_machine_analysis_idc: machine,
            po_reserved_zero_4bits,
            po_breadth_first_flag,
            entries: entries.into_boxed_slice(),
            complexity,
        }))
    }
}
