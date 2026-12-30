//! H.274 V4 §8.37. Structure only. No URI is dereferenced, certificate
//! interpreted, or signature checked. A declaration is never proof of origin.
use super::arc_size;
use super::text::{ReadUri, TextCursor, Uri};
use crate::SeiReader;
use wire_codec::{
    BitCursor, BitRead, FieldSpec, InspectLabel, WireCodecError, WireCodecResult, WireSchema,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table="h274.dsci_hash_method_type",spec=media_standards::H274_V4,clause="Table 34")]
pub enum VvcSignedContentHash {
    #[inspect(value = 0)]
    Sha1,
    #[inspect(value = 1)]
    Sha224,
    #[inspect(value = 2)]
    Sha256,
    #[inspect(value = 3)]
    Sha384,
    #[inspect(value = 4)]
    Sha512,
    #[inspect(value = 5)]
    Sha512_224,
    #[inspect(value = 6)]
    Sha512_256,
    #[inspect(range=7..=255, status=reserved)]
    Reserved(u8),
}

impl From<u8> for VvcSignedContentHash {
    fn from(value: u8) -> Self {
        match value {
            0 => Self::Sha1,
            1 => Self::Sha224,
            2 => Self::Sha256,
            3 => Self::Sha384,
            4 => Self::Sha512,
            5 => Self::Sha512_224,
            6 => Self::Sha512_256,
            v => Self::Reserved(v),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table="h274.dsci_key_retrieval_mode_idc",spec=media_standards::H274_V4,clause="8.37.2.2")]
pub enum VvcSignedContentMode {
    #[inspect(value = 0)]
    TrustRecord,
    #[inspect(value = 1)]
    Certificate,
    #[inspect(range=2..=18446744073709551615, status=reserved)]
    Reserved(u64),
}

mod signals;
pub(in crate::vvc) use signals::Index;
pub use signals::{VvcSignedContentIgnore, VvcSignedContentSignal, VvcSignedContentStart};

const MAX_SUBSTREAMS: usize = 256;
type Dependencies = [u64; MAX_SUBSTREAMS / 64];

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="digitally_signed_content_initialization",spec=media_standards::H274_V4,syntax="8.37.2.1",semantics="8.37.2.2")]
#[wire_transient(
    dsci_use_key_register_idx_flag,
    domain = Flag,
    doc = "Certificate register index follows."
)]
#[wire_transient(dsci_content_uuid_present_flag, domain = Flag, doc = "Content UUID follows.")]
#[wire_transient(
    dsci_num_verification_substreams_minus1,
    domain = Numeric,
    doc = "Number of verification substreams minus one."
)]
#[wire_scope(substreams, doc = "Non-base verification substreams.")]
#[wire_scope(references, doc = "Dependencies on lower numbered substreams.")]
#[wire_scope(alignment, doc = "URI byte alignment.")]
#[wire_transient(dsci_alignment_zero_bit, domain = Reserved, doc = "Zero alignment bit.")]
pub struct VvcSignedContentInitialization {
    /// Verification system identifier.
    #[wire(domain = Identifier)]
    pub dsci_id: u8,
    /// Original method from Table 34, including reserved codes.
    #[wire(values=VvcSignedContentHash)]
    pub dsci_hash_method_type: VvcSignedContentHash,
    /// How the sender describes the URI.
    #[wire(values=VvcSignedContentMode)]
    pub dsci_key_retrieval_mode_idc: VvcSignedContentMode,
    /// Optional certificate register entry, present only in certificate mode.
    #[wire(domain = Identifier)]
    pub dsci_key_register_idx: Option<u16>,
    /// Raw UUID bits in transmission order.
    #[wire(domain = Identifier)]
    pub dsci_content_uuid: Option<u128>,
    /// Bit j in row i-1 signals a reference from i to j (i > j).
    #[wire(domain = Flag)]
    dsci_ref_substream_flag: Box<[Dependencies]>,
    /// Infer a substream from the layer and temporal identifier if DSCS is absent.
    #[wire(domain = Flag)]
    pub dsci_vss_implicit_association_mode_flag: bool,
    /// Intended beginning of signed content.
    #[wire(domain = Flag)]
    pub dsci_signed_content_start_flag: bool,
    /// Include SEI NAL units containing matching selections.
    #[wire(domain = Flag)]
    pub dsci_sei_signing_flag: bool,
    /// Unresolved URI, including syntax validation after detail omission.
    #[wire(domain = Text)]
    dsci_key_source_uri: Uri,
}

impl VvcSignedContentInitialization {
    pub const PAYLOAD_TYPE: u32 = 220;

    pub fn ignored(&self) -> bool {
        self.ignore_reason().is_some()
    }

    pub fn ignore_reason(&self) -> Option<VvcSignedContentIgnore> {
        // §8.37.2.2 explicitly extends the ignore rule to associated
        // selections and verifications only for an unknown retrieval mode.
        if matches!(
            self.dsci_key_retrieval_mode_idc,
            VvcSignedContentMode::Reserved(_)
        ) {
            Some(VvcSignedContentIgnore::RetrievalMode)
        } else if matches!(
            self.dsci_hash_method_type,
            VvcSignedContentHash::Reserved(_)
        ) {
            Some(VvcSignedContentIgnore::HashMethod)
        } else {
            None
        }
    }

    pub fn num_verification_substreams(&self) -> u16 {
        self.dsci_ref_substream_flag.len() as u16 + 1
    }

    /// An unsignalled dependency is inferred to be false (§8.37.2.2).
    pub fn references(&self, stream: u8, reference: u8) -> bool {
        let j = usize::from(reference);
        stream
            .checked_sub(1)
            .and_then(|i| self.dsci_ref_substream_flag.get(usize::from(i)))
            .is_some_and(|row| row[j / 64] & (1 << (j % 64)) != 0)
    }

    /// None when the optional detail budget did not cover the complete URI.
    pub fn key_source_uri(&self) -> Option<&str> {
        match &self.dsci_key_source_uri {
            Uri::Retained(s) => Some(s),
            Uri::Omitted(_) => None,
        }
    }

    /// UTF-8 byte length before the NUL, including when omitted.
    pub fn key_source_uri_len(&self) -> u32 {
        match &self.dsci_key_source_uri {
            Uri::Retained(s) => s.len() as u32,
            Uri::Omitted(n) => *n,
        }
    }

    fn fixed_bytes(dependencies: &[Dependencies]) -> usize {
        arc_size::<Self>() + size_of_val(dependencies)
    }

    pub(super) fn detail_bytes(&self) -> usize {
        Self::fixed_bytes(&self.dsci_ref_substream_flag) + self.key_source_uri().map_or(0, str::len)
    }

    pub(super) fn decode(b: &mut impl SignedCursor, budget: usize) -> WireCodecResult<Self> {
        let f = Self::F;
        let dsci_id = b.u8_bits(f.dsci_id, 8)?;
        let dsci_hash_method_type = b.u8_bits(f.dsci_hash_method_type, 8)?.into();
        let dsci_key_retrieval_mode_idc = match b.ue(f.dsci_key_retrieval_mode_idc)? {
            0 => VvcSignedContentMode::TrustRecord,
            1 => VvcSignedContentMode::Certificate,
            code => VvcSignedContentMode::Reserved(code),
        };
        let dsci_key_register_idx = if dsci_key_retrieval_mode_idc
            == VvcSignedContentMode::Certificate
            && b.bit(f.dsci_use_key_register_idx_flag)?
        {
            Some(b.try_map_ue(f.dsci_key_register_idx, |v| {
                (v <= 1023)
                    .then_some(v as u16)
                    .ok_or(WireCodecError::InvalidData(
                        "DSCI register index exceeds 1023",
                    ))
            })?)
        } else {
            None
        };
        let present = b.try_map_bit(f.dsci_content_uuid_present_flag, |present| {
            (present || dsci_key_retrieval_mode_idc != VvcSignedContentMode::TrustRecord)
                .then_some(present)
                .ok_or(WireCodecError::InvalidData(
                    "DSCI trust record requires a content UUID",
                ))
        })?;
        let dsci_content_uuid = present
            .then(|| b.content_uuid(f.dsci_content_uuid))
            .transpose()?;
        let dsci_ref_substream_flag = Self::dependencies(b, present)?;
        let dsci_vss_implicit_association_mode_flag =
            b.bit(f.dsci_vss_implicit_association_mode_flag)?;
        let dsci_signed_content_start_flag = b.bit(f.dsci_signed_content_start_flag)?;
        let dsci_sei_signing_flag = b.bit(f.dsci_sei_signing_flag)?;
        let mut i = 0;
        while !b.is_byte_aligned() {
            b.scope_indexed(f.alignment, i, |b| {
                b.try_map_bit(f.dsci_alignment_zero_bit, |v| {
                    (!v).then_some(())
                        .ok_or(WireCodecError::InvalidData("nonzero DSCI alignment bit"))
                })
            })?;
            i += 1;
        }
        let dsci_key_source_uri = b.sei_text(
            f.dsci_key_source_uri,
            ReadUri {
                budget: budget.saturating_sub(Self::fixed_bytes(&dsci_ref_substream_flag)),
                applicable: true,
                invalid_utf8: "invalid UTF-8 in DSCI URI",
                invalid_uri: "invalid DSCI URI",
            },
        )?;
        Ok(Self {
            dsci_id,
            dsci_hash_method_type,
            dsci_key_retrieval_mode_idc,
            dsci_key_register_idx,
            dsci_content_uuid,
            dsci_ref_substream_flag,
            dsci_vss_implicit_association_mode_flag,
            dsci_signed_content_start_flag,
            dsci_sei_signing_flag,
            dsci_key_source_uri,
        })
    }

    fn dependencies(b: &mut impl BitCursor, uuid: bool) -> WireCodecResult<Box<[Dependencies]>> {
        let f = Self::F;
        let count =
            b.try_map_ue(f.dsci_num_verification_substreams_minus1, |v| {
                (v < MAX_SUBSTREAMS as u64).then_some(v as usize).ok_or(
                    WireCodecError::InvalidData("DSCI has more than 256 substreams"),
                )
            })?;
        let mut rows: Vec<Dependencies> = Vec::new();
        for i in 1..=count {
            let row = b.scope_indexed(f.substreams, i as u32, |b| {
                let mut row = Dependencies::default();
                for j in 0..i {
                    b.scope_indexed(f.references, j as u32, |b| {
                        b.try_map_bit(f.dsci_ref_substream_flag, |v| {
                            if v {
                                // At j we have already read all k < j. A dependency
                                // on j must include the complete row of j.
                                if j > 0
                                    && rows[j - 1]
                                        .iter()
                                        .zip(&row)
                                        .any(|(required, seen)| required & !seen != 0)
                                {
                                    return Err(WireCodecError::InvalidData(
                                        "non-transitive DSCI dependency",
                                    ));
                                }
                                row[j / 64] |= 1 << (j % 64);
                            } else if !uuid && j + 1 == i && row == Dependencies::default() {
                                return Err(WireCodecError::InvalidData(
                                    "independent DSCI substream requires a content UUID",
                                ));
                            }
                            Ok(())
                        })
                    })?;
                }
                Ok::<_, WireCodecError>(row)
            })?;
            rows.push(row);
        }
        Ok(rows.into_boxed_slice())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="digitally_signed_content_selection",spec=media_standards::H274_V4,syntax="8.37.3.1",semantics="8.37.3.2")]
pub struct VvcSignedContentSelection {
    /// Verification system identifier.
    #[wire(domain = Identifier)]
    pub dscs_id: u8,
    /// Verification substream identifier.
    #[wire(domain = Identifier)]
    pub dscs_verification_substream_id: u8,
}

impl VvcSignedContentSelection {
    pub const PAYLOAD_TYPE: u32 = 221;
    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            dscs_id: b.u8_bits(f.dscs_id, 8)?,
            dscs_verification_substream_id: b.u8_bits(f.dscs_verification_substream_id, 8)?,
        })
    }
}

/// Logical octets in the original payload, without emulation prevention bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcSignatureRange {
    pub offset: u32,
    pub len: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="digitally_signed_content_verification",spec=media_standards::H274_V4,syntax="8.37.4.1",semantics="8.37.4.2")]
#[wire_transient(
    dscv_signature_length_in_octets_minus1,
    domain = Numeric,
    doc = "Signature length in octets minus one."
)]
pub struct VvcSignedContentVerification {
    /// Verification system identifier.
    #[wire(domain = Identifier)]
    pub dscv_id: u8,
    /// Verification substream identifier.
    #[wire(domain = Identifier)]
    pub dscv_verification_substream_id: u8,
    /// Unverified byte range, relative to the payload body.
    #[wire(domain = Bytes)]
    pub dscv_signature: VvcSignatureRange,
    /// Intended end of the verification substream.
    #[wire(domain = Flag)]
    pub dscv_signed_content_end_flag: bool,
}

impl VvcSignedContentVerification {
    pub const PAYLOAD_TYPE: u32 = 222;
    pub(super) fn decode(b: &mut impl SignedCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let dscv_id = b.u8_bits(f.dscv_id, 8)?;
        let dscv_verification_substream_id = b.u8_bits(f.dscv_verification_substream_id, 8)?;
        let len = b.u32_bits(f.dscv_signature_length_in_octets_minus1, 24)? + 1;
        b.signature(f.dscv_signature, len)?;
        let dscv_signature = VvcSignatureRange { offset: 5, len };
        let dscv_signed_content_end_flag = b.bit(f.dscv_signed_content_end_flag)?;
        Ok(Self {
            dscv_id,
            dscv_verification_substream_id,
            dscv_signature,
            dscv_signed_content_end_flag,
        })
    }
}

// D.9 checks the same syntax. Neither u(128) nor the variable-length
// dscv_signature is a sequence of independently addressable syntax elements.
pub(super) trait SignedCursor: TextCursor {
    fn content_uuid(&mut self, field: FieldSpec) -> WireCodecResult<u128>;
    fn signature(&mut self, field: FieldSpec, len: u32) -> WireCodecResult<()>;
}

pub(super) fn uuid(b: &mut impl BitRead) -> WireCodecResult<u128> {
    Ok((u128::from(b.read_bits(64)?) << 64) | u128::from(b.read_bits(64)?))
}

impl SignedCursor for SeiReader<'_> {
    fn content_uuid(&mut self, field: FieldSpec) -> WireCodecResult<u128> {
        self.bit_field(field, |b| uuid(b))
    }

    fn signature(&mut self, field: FieldSpec, len: u32) -> WireCodecResult<()> {
        crate::blob(self, field, len)
    }
}
