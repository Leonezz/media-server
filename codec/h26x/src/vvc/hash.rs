//! H.274 V4 §8.8. The second octet, including the component-count flag,
//! is mandatory. The H.265 length-based layout does not apply here.

use wire_codec::{BitCursor, InspectLabel, WireCodecResult, WireSchema};

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "h274.dph_sei_hash_type", spec = media_standards::H274_V4, clause = "Table 9")]
pub enum HashMethod {
    /// MD5 digest of one decoded colour component.
    #[inspect(value = 0, label = "MD5")]
    Md5,
    /// Cyclic redundancy check of one decoded colour component.
    #[inspect(value = 1, label = "CRC")]
    Crc,
    /// Position-dependent checksum of one decoded colour component.
    #[inspect(value = 2)]
    Checksum,
    /// Future method. Decoders ignore this declaration.
    #[inspect(range = 3..=255, status = reserved)]
    Reserved(u8),
}

impl From<u8> for HashMethod {
    fn from(value: u8) -> Self {
        match value {
            0 => Self::Md5,
            1 => Self::Crc,
            2 => Self::Checksum,
            code => Self::Reserved(code),
        }
    }
}

/// The component-count declaration from a complete H.274 §8.8 message.
/// This never retains the component digests or the owning NAL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcHashSignal {
    pub method: HashMethod,
    pub single_component: bool,
}

/// Values in decoded component order. The active SPS determines whether
/// the signalled number of components is appropriate for the picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcComponents<T> {
    Monochrome(T),
    Colour([T; 3]),
}

impl<T> VvcComponents<T> {
    pub fn as_slice(&self) -> &[T] {
        match self {
            Self::Monochrome(y) => std::slice::from_ref(y),
            Self::Colour(y_cb_cr) => y_cb_cr,
        }
    }
}

/// A declaration, or a reason that a declaration cannot be checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcPictureHash {
    Md5(VvcComponents<[u8; 16]>),
    Crc(VvcComponents<u16>),
    Checksum(VvcComponents<u32>),
    Reserved {
        hash_type: u8,
        single_component: bool,
    },
    /// The payload was bounded, but the declaration or its alignment was malformed.
    Invalid,
    /// Different values were declared for the same method on one picture.
    Conflicting,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Declaration<T> {
    #[default]
    Absent,
    Known(VvcComponents<T>),
    Conflicting,
}

impl<T: Eq> Declaration<T> {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Absent, value) | (value, Self::Absent) => value,
            (Self::Known(a), Self::Known(b)) if a == b => Self::Known(a),
            _ => Self::Conflicting,
        }
    }

    fn value(
        self,
        known: impl FnOnce(VvcComponents<T>) -> VvcPictureHash,
    ) -> Option<VvcPictureHash> {
        match self {
            Self::Absent => None,
            Self::Known(value) => Some(known(value)),
            Self::Conflicting => Some(VvcPictureHash::Conflicting),
        }
    }
}

/// Non-nested declarations for one picture and layer. Different methods can
/// coexist (H.266 V4 D.2.2). Keep checking them even after the detail budget
/// has been exhausted. No payload bytes or per-message list are needed here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, WireSchema)]
#[wire(name = "decoded_picture_hash_components", spec = media_standards::H274_V4, syntax = "8.8.1", semantics = "8.8.2")]
pub struct VvcPictureHashes {
    /// One of sixteen MD5 digest octets for the current component, in bitstream order.
    #[wire(domain = Bytes, rename = "dph_sei_picture_md5", hex)]
    md5: Declaration<[u8; 16]>,
    /// Cyclic redundancy check of the current decoded component.
    #[wire(domain = Bytes, rename = "dph_sei_picture_crc", hex)]
    crc: Declaration<u16>,
    /// Position-dependent checksum of the current decoded component.
    #[wire(domain = Bytes, rename = "dph_sei_picture_checksum", hex)]
    checksum: Declaration<u32>,
    #[wire(skip)]
    reserved: Option<(u8, bool)>,
    #[wire(skip)]
    invalid: bool,
}

impl VvcPictureHashes {
    /// Combine NALs only after associating them with the same picture and layer.
    #[must_use]
    pub fn merge(self, other: Self) -> Self {
        Self {
            md5: self.md5.merge(other.md5),
            crc: self.crc.merge(other.crc),
            checksum: self.checksum.merge(other.checksum),
            reserved: self.reserved.or(other.reserved),
            invalid: self.invalid || other.invalid,
        }
    }

    /// At most one result per known method, plus an invalid indication and
    /// the first reserved method, if present. Each raw declaration remains
    /// available separately in the bounded message list.
    pub fn iter(&self) -> impl Iterator<Item = VvcPictureHash> + use<> {
        [
            self.md5.value(VvcPictureHash::Md5),
            self.crc.value(VvcPictureHash::Crc),
            self.checksum.value(VvcPictureHash::Checksum),
            self.invalid.then_some(VvcPictureHash::Invalid),
            self.reserved
                .map(|(hash_type, single_component)| VvcPictureHash::Reserved {
                    hash_type,
                    single_component,
                }),
        ]
        .into_iter()
        .flatten()
    }

    /// A new conflict is reported at the declaration that introduced it.
    pub(super) fn record(&mut self, value: VvcPictureHash) -> bool {
        fn add<T: Eq + Copy>(slot: &mut Declaration<T>, next: VvcComponents<T>) -> bool {
            let previous = *slot;
            *slot = previous.merge(Declaration::Known(next));
            previous != Declaration::Conflicting && *slot == Declaration::Conflicting
        }
        match value {
            VvcPictureHash::Md5(v) => return add(&mut self.md5, v),
            VvcPictureHash::Crc(v) => return add(&mut self.crc, v),
            VvcPictureHash::Checksum(v) => return add(&mut self.checksum, v),
            VvcPictureHash::Reserved {
                hash_type,
                single_component,
            } => {
                self.reserved.get_or_insert((hash_type, single_component));
            }
            VvcPictureHash::Invalid => self.invalid = true,
            VvcPictureHash::Conflicting => {
                unreachable!("conflict is a result of merging declarations")
            }
        }
        false
    }
}

/// H.274 decoded_picture_hash() with the original ignored reserved bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "decoded_picture_hash", spec = media_standards::H274_V4, syntax = "8.8.1", semantics = "8.8.2",
    reference(spec = media_standards::H266_V4, clause = "Annex D.12.3", role = semantics))]
#[wire_transient(dph_sei_hash_type, values = HashMethod, doc = "Method used for every component in this declaration.")]
#[wire_transient(
    dph_sei_single_component_flag,
    domain = Flag,
    doc = "One component when set and three components otherwise."
)]
#[wire_scope(component, doc = "Decoded component in luma, Cb, Cr order.")]
#[wire_scope(octet, doc = "Octet index within one component digest.")]
pub struct VvcDecodedPictureHash {
    /// Method and signalled component count, independent of the active SPS.
    #[wire(domain = Structure, rename = "decoded_picture_hash")]
    hash: VvcPictureHash,
    /// Reserved bits ignored by decoders, including when nonzero.
    #[wire(domain = Reserved)]
    pub dph_sei_reserved_zero_7bits: u8,
}

impl VvcDecodedPictureHash {
    /// The signalled method and values before combining repeated declarations.
    pub fn hash(&self) -> VvcPictureHash {
        self.hash
    }

    /// Original dph_sei_single_component_flag, including for reserved methods.
    pub fn single_component(&self) -> bool {
        self.signal().single_component
    }

    pub(super) fn signal(&self) -> VvcHashSignal {
        let (method, single_component) = match self.hash {
            VvcPictureHash::Md5(v) => (HashMethod::Md5, matches!(v, VvcComponents::Monochrome(_))),
            VvcPictureHash::Crc(v) => (HashMethod::Crc, matches!(v, VvcComponents::Monochrome(_))),
            VvcPictureHash::Checksum(v) => (
                HashMethod::Checksum,
                matches!(v, VvcComponents::Monochrome(_)),
            ),
            VvcPictureHash::Reserved {
                hash_type,
                single_component,
            } => (HashMethod::Reserved(hash_type), single_component),
            VvcPictureHash::Invalid | VvcPictureHash::Conflicting => {
                unreachable!("not a declaration")
            }
        };
        VvcHashSignal {
            method,
            single_component,
        }
    }

    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let method = b.try_map_bits(f.dph_sei_hash_type, 8, |n| {
            WireCodecResult::Ok(HashMethod::from(n as u8))
        })?;
        let single = b.bit(f.dph_sei_single_component_flag)?;
        let reserved = b.u8_bits(f.dph_sei_reserved_zero_7bits, 7)?;
        let fields = VvcPictureHashes::F;
        let hash = match method {
            HashMethod::Md5 => VvcPictureHash::Md5(components(b, single, |b| {
                let mut digest = [0; 16];
                for (index, octet) in digest.iter_mut().enumerate() {
                    *octet =
                        b.scope_indexed(f.octet, index as u32, |b| b.u8_bits(fields.md5, 8))?;
                }
                Ok(digest)
            })?),
            HashMethod::Crc => {
                VvcPictureHash::Crc(components(b, single, |b| b.u16_bits(fields.crc, 16))?)
            }
            HashMethod::Checksum => VvcPictureHash::Checksum(components(b, single, |b| {
                b.u32_bits(fields.checksum, 32)
            })?),
            HashMethod::Reserved(hash_type) => VvcPictureHash::Reserved {
                hash_type,
                single_component: single,
            },
        };
        Ok(Self {
            hash,
            dph_sei_reserved_zero_7bits: reserved,
        })
    }
}

fn components<C: BitCursor, T>(
    b: &mut C,
    single: bool,
    mut read: impl FnMut(&mut C) -> WireCodecResult<T>,
) -> WireCodecResult<VvcComponents<T>> {
    let mut component =
        |index| b.scope_indexed(VvcDecodedPictureHash::F.component, index, &mut read);
    Ok(if single {
        VvcComponents::Monochrome(component(0)?)
    } else {
        VvcComponents::Colour([component(0)?, component(1)?, component(2)?])
    })
}
