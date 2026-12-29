//! H.274 V4 §8.40. Image metadata is carried inline or identified by a
//! URI. No external resource is accessed and the embedded image format
//! is not interpreted beyond the version fields defined by Table 38.
use super::{
    VvcDisplayUpdate,
    text::{self, TextCursor, TextField},
};
use crate::SeiReader;
use std::fmt;
use wire_codec::{
    BitRead, FieldSpec, InspectLabel, SyntaxValue, WireCodecError, WireCodecResult, WireSchema,
    uri::UriValidator,
};

const MAX_PAYLOADS: u64 = 64;
const MAX_INLINE_BYTES: u64 = 131_072;
const ICC_VERSION: usize = 8;
const ICC_MIN_BYTES: usize = ICC_VERSION + 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table="h274.ifm_type_id", spec=media_standards::H274_V4, clause="Table 37")]
pub enum VvcImageMetadataType {
    #[inspect(value = 0)]
    Exif,
    #[inspect(value = 1)]
    JfifSegments,
    #[inspect(value = 2)]
    JfifExtensions,
    #[inspect(value = 3)]
    JfifFirstMarker,
    #[inspect(value = 4)]
    Xmp,
    #[inspect(value = 5)]
    IccProfile,
    #[inspect(value = 6)]
    TiffEp,
    #[inspect(range=7..=255, status=reserved)]
    Reserved(u8),
}

impl From<u8> for VvcImageMetadataType {
    fn from(value: u8) -> Self {
        match value {
            0 => Self::Exif,
            1 => Self::JfifSegments,
            2 => Self::JfifExtensions,
            3 => Self::JfifFirstMarker,
            4 => Self::Xmp,
            5 => Self::IccProfile,
            6 => Self::TiffEp,
            value => Self::Reserved(value),
        }
    }
}

impl From<VvcImageMetadataType> for u8 {
    fn from(value: VvcImageMetadataType) -> Self {
        match value {
            VvcImageMetadataType::Exif => 0,
            VvcImageMetadataType::JfifSegments => 1,
            VvcImageMetadataType::JfifExtensions => 2,
            VvcImageMetadataType::JfifFirstMarker => 3,
            VvcImageMetadataType::Xmp => 4,
            VvcImageMetadataType::IccProfile => 5,
            VvcImageMetadataType::TiffEp => 6,
            VvcImageMetadataType::Reserved(value) => value,
        }
    }
}

impl VvcImageMetadataType {
    /// The decoder ignores the reserved item alone, not its siblings.
    pub fn ignored(self) -> bool {
        matches!(self, Self::Reserved(_))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcIccSpecification {
    Iso15076Part1,
    Iso20677,
    /// The version is not identified by H.274 V4 Table 38.
    Unspecified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcIccVersion {
    pub major: u8,
    pub minor: u8,
}

impl VvcIccVersion {
    fn from_octets(major: u8, second: u8) -> Self {
        Self {
            major,
            minor: second >> 4,
        }
    }

    /// The signalled version does not establish profile conformance.
    pub fn specification(self) -> VvcIccSpecification {
        match (self.major, self.minor) {
            (4, 2..=4) => VvcIccSpecification::Iso15076Part1,
            (5, 0) => VvcIccSpecification::Iso20677,
            _ => VvcIccSpecification::Unspecified,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcImageFormatSummary {
    pub persistent: bool,
    /// Total items, including the reserved items the decoder must ignore.
    pub count: u8,
    pub reserved: u8,
    /// Some item data or the enclosing detail was omitted.
    pub omitted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcImageFormatRef<'a> {
    Detail(&'a VvcImageFormatMetadata),
    Omitted(VvcImageFormatSummary),
    Cancelled,
}

impl VvcImageFormatRef<'_> {
    pub fn update(self) -> VvcDisplayUpdate<VvcImageFormatSummary> {
        match self {
            Self::Cancelled => VvcDisplayUpdate::Cancelled,
            Self::Detail(info) => VvcDisplayUpdate::Signalled(info.summary()),
            Self::Omitted(summary) => VvcDisplayUpdate::Signalled(summary),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="image_format_metadata",spec=media_standards::H274_V4,syntax="8.40.1",semantics="8.40.2")]
#[wire_transient(
    ifm_cancel_flag,
    doc = "Cancel the preceding persistent image metadata."
)]
#[wire_transient(
    ifm_num_metadata_payloads_minus1,
    doc = "Number of image metadata payloads minus one."
)]
pub struct VvcImageFormatMetadata {
    /// The group persists for subsequent output pictures of this layer.
    pub ifm_persistence_flag: bool,
    /// One to 64 ordered entries. Types may repeat.
    pub payloads: Box<[VvcImageMetadataPayload]>,
}

impl VvcImageFormatMetadata {
    pub const PAYLOAD_TYPE: u32 = 227;

    pub fn summary(&self) -> VvcImageFormatSummary {
        VvcImageFormatSummary {
            persistent: self.ifm_persistence_flag,
            count: self.payloads.len() as u8,
            reserved: self
                .payloads
                .iter()
                .filter(|p| p.ifm_type_id.ignored())
                .count() as u8,
            omitted: self.payloads.iter().any(|p| {
                matches!(
                    p.data(),
                    VvcImageMetadataData::OmittedInline(_) | VvcImageMetadataData::OmittedUri(_)
                )
            }),
        }
    }

    pub(super) fn decode(b: &mut impl ImageCursor, budget: usize) -> WireCodecResult<Option<Self>> {
        let f = Self::F;
        if b.bit(f.ifm_cancel_flag)? {
            return Ok(None);
        }
        let ifm_persistence_flag = b.bit(f.ifm_persistence_flag)?;
        let count = b.try_map_ue(f.ifm_num_metadata_payloads_minus1, |v| {
            (v < MAX_PAYLOADS)
                .then(|| v as usize + 1)
                .ok_or(WireCodecError::InvalidData("IFM item count exceeds 64"))
        })?;
        let mut available = budget.saturating_sub(count * size_of::<VvcImageMetadataPayload>());
        let mut payloads = Vec::with_capacity(count);
        for i in 0..count {
            let item = b.scope_indexed(f.payloads, i as u32, |b| {
                VvcImageMetadataPayload::decode(b, available)
            })?;
            available -= item.retained_bytes();
            payloads.push(item);
        }
        Ok(Some(Self {
            ifm_persistence_flag,
            payloads: payloads.into_boxed_slice(),
        }))
    }

    pub(super) fn detail_bytes(&self) -> usize {
        size_of_val(self.payloads.as_ref())
            + self
                .payloads
                .iter()
                .map(VvcImageMetadataPayload::retained_bytes)
                .sum::<usize>()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum VvcImageMetadataData<'a> {
    Inline(&'a [u8]),
    Uri(&'a str),
    /// The bytes were consumed but exceeded the detail budget.
    OmittedInline(u32),
    /// Length in octets, excluding the validated NUL terminator.
    OmittedUri(u32),
}

impl fmt::Debug for VvcImageMetadataData<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inline(b) => f.debug_tuple("Inline").field(&b.len()).finish(),
            Self::Uri(s) => f.debug_tuple("Uri").field(&s.len()).finish(),
            Self::OmittedInline(n) => f.debug_tuple("OmittedInline").field(n).finish(),
            Self::OmittedUri(n) => f.debug_tuple("OmittedUri").field(n).finish(),
        }
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name="image_metadata_payload",spec=media_standards::H274_V4,syntax="8.40.1",semantics="8.40.2")]
#[wire_transient(ifm_uri_present_flag, doc = "Select the URI instead of inline bytes.")]
#[wire_transient(ifm_payload_len_minus1, doc = "Inline byte count minus one.")]
#[wire_scope(alignment, doc = "One alignment zero bit.")]
#[wire_transient(
    ifm_bit_equal_to_zero_a,
    doc = "Zero padding before inline image metadata."
)]
#[wire_transient(ifm_bit_equal_to_zero_b, doc = "Zero padding before the URI.")]
#[wire_computed(icc_major_ver, doc = "ICCmajorVer from inline byte 8.")]
#[wire_computed(
    icc_minor_ver,
    doc = "ICCminorVer from the high nibble of inline byte 9."
)]
pub struct VvcImageMetadataPayload {
    /// Metadata format as transmitted in Table 37.
    #[wire(values=VvcImageMetadataType)]
    pub ifm_type_id: VvcImageMetadataType,
    /// Embedded image metadata in unescaped byte order.
    ifm_data_payload_byte: Option<Inline>,
    /// Original URI without normalization or dereferencing.
    ifm_data_uri: Option<Uri>,
}

impl fmt::Debug for VvcImageMetadataPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VvcImageMetadataPayload")
            .field("ifm_type_id", &self.ifm_type_id)
            .field("data", &self.data())
            .finish()
    }
}

impl VvcImageMetadataPayload {
    pub fn data(&self) -> VvcImageMetadataData<'_> {
        use VvcImageMetadataData::*;
        match (&self.ifm_data_payload_byte, &self.ifm_data_uri) {
            (Some(self::Inline::Retained(data)), None) => Inline(data),
            (Some(self::Inline::Omitted { len, .. }), None) => OmittedInline(*len),
            (None, Some(self::Uri::Retained(text))) => Uri(text),
            (None, Some(self::Uri::Omitted(len))) => OmittedUri(*len),
            _ => unreachable!("one IFM data source"),
        }
    }

    pub fn icc_version(&self) -> Option<VvcIccVersion> {
        if self.ifm_type_id != VvcImageMetadataType::IccProfile {
            return None;
        }
        match self.ifm_data_payload_byte.as_ref()? {
            Inline::Retained(data) => Some(VvcIccVersion::from_octets(
                *data.get(ICC_VERSION)?,
                *data.get(ICC_VERSION + 1)?,
            )),
            Inline::Omitted { version, .. } => *version,
        }
    }

    fn retained_bytes(&self) -> usize {
        match self.data() {
            VvcImageMetadataData::Inline(data) => data.len(),
            VvcImageMetadataData::Uri(text) => text.len(),
            _ => 0,
        }
    }

    fn decode(b: &mut impl ImageCursor, budget: usize) -> WireCodecResult<Self> {
        let f = Self::F;
        let ifm_type_id = b.try_map_ue(f.ifm_type_id, |v| {
            u8::try_from(v)
                .map(VvcImageMetadataType::from)
                .map_err(|_| WireCodecError::InvalidData("IFM type exceeds 255"))
        })?;
        let uri = b.bit(f.ifm_uri_present_flag)?;
        let icc = ifm_type_id == VvcImageMetadataType::IccProfile;
        let len = if uri {
            None
        } else {
            Some(b.try_map_ue(f.ifm_payload_len_minus1, |v| {
                if v >= MAX_INLINE_BYTES {
                    return Err(WireCodecError::InvalidData("IFM data exceeds 131072 bytes"));
                }
                let len = v as usize + 1;
                if icc && len < ICC_MIN_BYTES {
                    return Err(WireCodecError::InvalidData(
                        "inline ICC data shorter than its version fields",
                    ));
                }
                Ok(len)
            })?)
        };
        let zero = if uri {
            f.ifm_bit_equal_to_zero_b
        } else {
            f.ifm_bit_equal_to_zero_a
        };
        let mut index = 0;
        while !b.is_byte_aligned() {
            b.scope_indexed(f.alignment, index, |b| {
                b.try_map_bit(zero, |v| {
                    (!v).then_some(())
                        .ok_or(WireCodecError::InvalidData("nonzero IFM alignment bit"))
                })
            })?;
            index += 1;
        }
        let (ifm_data_payload_byte, ifm_data_uri) = if let Some(len) = len {
            (
                Some(b.image_bytes(f.ifm_data_payload_byte, len, icc, len <= budget)?),
                None,
            )
        } else {
            (
                None,
                Some(b.sei_text(
                    f.ifm_data_uri,
                    ReadUri {
                        budget,
                        applicable: !ifm_type_id.ignored(),
                    },
                )?),
            )
        };
        let result = Self {
            ifm_type_id,
            ifm_data_payload_byte,
            ifm_data_uri,
        };
        if let Some(version) = result.icc_version() {
            b.computed(f.icc_major_ver, || {
                (SyntaxValue::UInt(version.major.into()), None)
            });
            b.computed(f.icc_minor_ver, || {
                (SyntaxValue::UInt(version.minor.into()), None)
            });
        }
        Ok(result)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Inline {
    Retained(Box<[u8]>),
    Omitted {
        len: u32,
        version: Option<VvcIccVersion>,
    },
}

fn read_inline(
    b: &mut (impl BitRead + ?Sized),
    len: usize,
    icc: bool,
    retain: bool,
) -> WireCodecResult<Inline> {
    let mut data = Vec::new();
    let mut fields = [0; 2];
    for i in 0..len {
        let byte = b.read_u8(8)?;
        if retain {
            data.push(byte);
        } else if icc && (ICC_VERSION..ICC_MIN_BYTES).contains(&i) {
            fields[i - ICC_VERSION] = byte;
        }
    }
    Ok(if retain {
        Inline::Retained(data.into_boxed_slice())
    } else {
        Inline::Omitted {
            len: len as u32,
            version: icc.then(|| VvcIccVersion::from_octets(fields[0], fields[1])),
        }
    })
}

// Full inspection records the embedded format as one unescaped byte
// string. A D.9 prefix may stop after any complete b(8), not partway
// through a byte or through a URI.
pub(super) trait ImageCursor: TextCursor {
    fn image_bytes(
        &mut self,
        _field: FieldSpec,
        len: usize,
        icc: bool,
        retain: bool,
    ) -> WireCodecResult<Inline> {
        read_inline(self, len, icc, retain)
    }
}

impl ImageCursor for SeiReader<'_> {
    fn image_bytes(
        &mut self,
        field: FieldSpec,
        len: usize,
        icc: bool,
        retain: bool,
    ) -> WireCodecResult<Inline> {
        self.byte_field(
            field,
            |b| read_inline(b, len, icc, retain),
            |_, span| crate::byte_range(&(), span),
        )
    }
}

#[derive(Clone, PartialEq, Eq)]
enum Uri {
    Retained(Box<str>),
    Omitted(u32),
}

struct ReadUri {
    budget: usize,
    applicable: bool,
}

impl TextField for ReadUri {
    type Value = Uri;
    fn retained(value: &Uri) -> Option<&str> {
        match value {
            Uri::Retained(s) => Some(s),
            Uri::Omitted(_) => None,
        }
    }
    fn read(self, b: &mut impl BitRead) -> WireCodecResult<Uri> {
        let mut validator = UriValidator::new();
        let mut valid = true;
        let mut len = 0u32;
        let text = text::utf8(b, Some(self.budget), "invalid UTF-8 in IFM URI", |s| {
            len += s.len() as u32;
            if self.applicable && valid {
                valid = s.bytes().all(|byte| validator.push(byte));
            }
        })?;
        if self.applicable && !(valid && validator.finish()) {
            return Err(WireCodecError::InvalidData("invalid IFM URI"));
        }
        Ok(text.map_or(Uri::Omitted(len), Uri::Retained))
    }
}
