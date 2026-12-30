//! ITU-T H.265 Annex D, decoded_picture_hash (suffix SEI payload 132).
//! The message length distinguishes one and three components without
//! guessing an active SPS. Reconstruction checks the actual component count.

use codec_h26x::{SeiError, SeiPayload, SeiReader, SeiRemainder};
use wire_codec::{
    BitCursor, InspectLabel, SyntaxTree, WireCodecError, WireCodecResult, WireSchema,
};
use yams_diagnostics::{Diagnostic, Reason, reason};

const TYPE: u32 = 132;

/// Only a failure attributable to payload 132 is evidence of a bad hash.
/// Keep the original message or framing error available to diagnostics.
#[derive(Debug, thiserror::Error)]
pub enum SuffixError {
    #[error("invalid decoded picture hash in message {index}")]
    Invalid {
        index: u32,
        #[source]
        source: WireCodecError,
    },
    #[error("incomplete HEVC suffix scan")]
    Incomplete(#[source] SeiError),
    #[error("HEVC suffix scan exceeds byte budget")]
    Limit(#[source] WireCodecError),
    #[error("HEVC suffix scan cancelled")]
    Cancelled,
}

impl From<SeiError> for SuffixError {
    fn from(error: SeiError) -> Self {
        match error {
            SeiError::Message {
                index,
                kind: TYPE,
                source,
            } => Self::Invalid { index, source },
            SeiError::Limit(source) => Self::Limit(source),
            SeiError::Cancelled => Self::Cancelled,
            error => Self::Incomplete(error),
        }
    }
}

impl Diagnostic for SuffixError {
    fn diagnostic(&self) -> Option<Reason> {
        let (index, kind, source) = match self {
            Self::Invalid { index, source } => (*index, TYPE, source),
            Self::Incomplete(SeiError::Message {
                index,
                kind,
                source,
            }) => (*index, *kind, source),
            Self::Limit(source)
            | Self::Incomplete(SeiError::Framing(source) | SeiError::Limit(source)) => {
                return source.diagnostic();
            }
            Self::Incomplete(SeiError::Cancelled) | Self::Cancelled => {
                return Some(reason!("hevc.cancelled"));
            }
        };
        Some(
            source
                .diagnostic()?
                .field("message_index", index)
                .field("payload_type", kind),
        )
    }
}

#[derive(InspectLabel)]
#[inspect(table = "hevc.hash_type", spec = media_standards::H265_V10, clause = "Annex D.3.20")]
enum HashType {
    /// MD5 digest of the decoded component.
    #[inspect(value = 0, label = "MD5")]
    Md5,
    /// Cyclic redundancy check of the decoded component.
    #[inspect(value = 1, label = "CRC")]
    Crc,
    /// Position-dependent checksum of the decoded component.
    #[inspect(value = 2)]
    Checksum,
    /// Method reserved for future use.
    #[inspect(range = 3..=255, status = reserved)]
    Reserved(u8),
}

impl From<u8> for HashType {
    fn from(value: u8) -> Self {
        match value {
            0 => Self::Md5,
            1 => Self::Crc,
            2 => Self::Checksum,
            _ => Self::Reserved(value),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    name = "decoded_picture_hash",
    spec = media_standards::H265_V10,
    syntax = "Annex D.2.20",
    semantics = "Annex D.3.20",
    doc = "Decoded picture hash SEI carrying a separate value for each reconstructed component."
)]
#[wire_transient(hash_type, values = HashType, doc = "Hash method for all components of this picture.")]
#[wire_scope(
    component,
    doc = "Hash for one decoded component in luma, Cb, Cr order. A monochrome picture has only luma."
)]
#[wire_scope(
    picture_md5,
    doc = "Sixteen MD5 octets for this component in bitstream order."
)]
pub enum Declaration {
    Known(PictureHash),
    Reserved(u8),
}

/// The sixteen digest octets of a single decoded picture component.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex D.2.20", semantics = "Annex D.3.20")]
pub struct ComponentDigest(
    #[wire(name = "byte", domain = Bytes, hex, doc = "One octet of the component MD5 digest.")]
    pub [u8; 16],
);

/// The CRC of a single decoded picture component.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex D.2.20", semantics = "Annex D.3.20")]
pub struct ComponentCrc(
    #[wire(
        name = "picture_crc",
        domain = Bytes,
        hex,
        doc = "16-bit cyclic redundancy check of the decoded component samples."
    )]
    pub u16,
);

/// The position-dependent checksum of a single decoded picture component.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex D.2.20", semantics = "Annex D.3.20")]
pub struct ComponentChecksum(
    #[wire(
        name = "picture_checksum",
        domain = Bytes,
        hex,
        doc = "32-bit checksum using decoded samples and their positions within this component."
    )]
    pub u32,
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Components<T> {
    Monochrome(T),
    Colour([T; 3]),
}

impl<T> Components<T> {
    pub fn as_slice(&self) -> &[T] {
        match self {
            Self::Monochrome(y) => std::slice::from_ref(y),
            Self::Colour(values) => values,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureHash {
    Md5(Components<ComponentDigest>),
    Crc(Components<ComponentCrc>),
    Checksum(Components<ComponentChecksum>),
}

/// Collect the declaration for a single layer and picture. A malformed
/// suffix cannot replace an earlier hash, nor can two conflicting messages
/// silently overwrite one another. Reserved methods are ignored for checking.
#[derive(Default, Clone, Copy, Debug)]
pub struct PictureHashSei {
    declaration: Option<Declaration>,
}

impl PictureHashSei {
    pub fn declaration(&self) -> Option<Declaration> {
        self.declaration
    }

    /// Input is one complete suffix SEI EBSP after its NAL unit header.
    /// Returns whether this NAL contained a decoded picture hash message.
    pub fn read_suffix(
        &mut self,
        ebsp: &[u8],
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<bool, SuffixError> {
        let mut candidate = *self;
        let mut found = false;
        codec_h26x::visit_sei(ebsp, cancelled, |b, message| {
            found |= message.kind == TYPE;
            candidate.message(b, message).map(|value| match value {
                codec_h26x::SeiSyntax::Known(_) => SeiRemainder::Extension,
                codec_h26x::SeiSyntax::Prefix(_) | codec_h26x::SeiSyntax::Opaque => {
                    SeiRemainder::Opaque
                }
            })
        })?;
        *self = candidate;
        Ok(found)
    }

    fn message(
        &mut self,
        b: &mut SeiReader<'_>,
        message: SeiPayload,
    ) -> WireCodecResult<codec_h26x::SeiSyntax<Declaration>> {
        if message.kind != TYPE {
            return Ok(codec_h26x::SeiSyntax::Opaque);
        }
        let next = b.scope(Declaration::SCHEMA.root, |b| decode(b, message.size))?;
        match (self.declaration, next) {
            (Some(Declaration::Known(old)), Declaration::Known(new)) if old != new => {
                return Err(WireCodecError::InvalidData(
                    "conflicting HEVC decoded picture hashes",
                ));
            }
            (Some(Declaration::Known(_)), Declaration::Reserved(_)) => {}
            _ => self.declaration = Some(next),
        }
        Ok(match next {
            Declaration::Known(_) => codec_h26x::SeiSyntax::Known(next),
            Declaration::Reserved(_) => codec_h26x::SeiSyntax::Prefix(next),
        })
    }
}

pub(crate) fn inspect_suffix(ebsp: &[u8]) -> SyntaxTree {
    let mut state = PictureHashSei::default();
    codec_h26x::inspect_sei_with(ebsp, &[(TYPE, "decoded_picture_hash")], |b, message| {
        state.message(b, message)
    })
    .tree
}

fn decode(b: &mut impl BitCursor, size: u32) -> WireCodecResult<Declaration> {
    let f = Declaration::F;
    let hash = match HashType::from(b.u8_bits(f.hash_type, 8)?) {
        HashType::Md5 => PictureHash::Md5(components(b, size, 16, |b| {
            let mut md5 = [0; 16];
            for (index, byte) in md5.iter_mut().enumerate() {
                *byte = b.scope_indexed(f.picture_md5, index as u32, |b| {
                    b.u8_bits(ComponentDigest::F.byte, 8)
                })?;
            }
            Ok(ComponentDigest(md5))
        })?),
        HashType::Crc => PictureHash::Crc(components(b, size, 2, |b| {
            b.u16_bits(ComponentCrc::F.picture_crc, 16)
                .map(ComponentCrc)
        })?),
        HashType::Checksum => PictureHash::Checksum(components(b, size, 4, |b| {
            b.u32_bits(ComponentChecksum::F.picture_checksum, 32)
                .map(ComponentChecksum)
        })?),
        HashType::Reserved(method) => return Ok(Declaration::Reserved(method)),
    };
    Ok(Declaration::Known(hash))
}

fn components<C: BitCursor, T>(
    b: &mut C,
    size: u32,
    width: u32,
    mut read: impl FnMut(&mut C) -> WireCodecResult<T>,
) -> WireCodecResult<Components<T>> {
    let mut component = |i| b.scope_indexed(Declaration::F.component, i, &mut read);
    match size {
        n if n == 1 + width => Ok(Components::Monochrome(component(0)?)),
        n if n == 1 + 3 * width => Ok(Components::Colour([
            component(0)?,
            component(1)?,
            component(2)?,
        ])),
        _ => Err(WireCodecError::InvalidData(
            "invalid HEVC decoded picture hash length",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nalu::HevcNalUnit;
    use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue, WireDecode, WireInspect};

    #[test]
    fn checksum_components_and_escapes_use_original_nal_positions() {
        let nal = [
            0x50, 1, 132, 13, 2, 0, 5, 0x61, 0x5f, 0, 1, 0x2a, 0, 0, 3, 1, 0x27, 0xbd, 0x80,
        ];
        let mut state = PictureHashSei::default();
        assert!(state.read_suffix(&nal[2..], &mut || false).unwrap());
        let sums = [0x5615fu32, 0x12a00, 0x127bd];
        assert_eq!(
            state.declaration(),
            Some(Declaration::Known(PictureHash::Checksum(
                Components::Colour(sums.map(ComponentChecksum))
            )))
        );
        let report = HevcNalUnit::inspect_slice(&nal);
        assert_eq!(
            report.parsed.unwrap(),
            HevcNalUnit::decode_exact(&nal[..]).unwrap()
        );
        let tree = report.tree;
        assert!(tree.diagnostics.is_empty() && tree.coverage().root_ok);
        assert_eq!(tree.coverage().opaque_ranges, 0);
        assert_eq!(tree.ebsp_escapes, [14]);
        let method = tree.find_by_path("decoded_picture_hash.hash_type").unwrap();
        assert_eq!(method.role(), wire_codec::FieldRole::Transient);
        assert_eq!(method.span.byte_range(), 4..5);
        assert_eq!(method.value_info().unwrap().label, "Checksum");
        for clause in ["Annex D.2.20", "Annex D.3.20"] {
            assert!(
                method
                    .semantics()
                    .refs()
                    .any(|r| r.spec == &media_standards::H265_V10 && r.clause == Some(clause))
            );
        }
        for (i, bytes) in [5..9, 9..13, 13..18].into_iter().enumerate() {
            let field = tree
                .find_by_path(&format!(
                    "decoded_picture_hash.component[{i}].picture_checksum"
                ))
                .unwrap();
            assert_eq!(field.role(), wire_codec::FieldRole::Stored);
            assert_eq!(field.value, SyntaxValue::UInt(u64::from(sums[i])));
            assert_eq!(field.span.byte_range(), bytes);
            assert_eq!(field.span.effective_bits, 32);
            assert_eq!(tree.node_at_bit(field.span.start), BitHit::Node(field.id));
        }
        assert!(matches!(
            tree.node_at_bit(BitPos::from_byte(14)),
            BitHit::EmulationPreventionByte { byte: 14, .. }
        ));
        assert_eq!(
            tree.find_by_path("rbsp_stop_one_bit").unwrap().span.start,
            BitPos::from_byte(18)
        );
    }

    #[test]
    fn digest_bytes_are_indexed_and_a_reserved_method_keeps_its_opaque_tail() {
        let mut data = vec![132, 17, 0];
        let digest: [u8; 16] = std::array::from_fn(|i| (i + 1) as u8);
        data.extend(digest);
        data.extend([132, 3, 55, 0xa4, 0xb5, 0x80]);
        let mut state = PictureHashSei::default();
        assert!(state.read_suffix(&data, &mut || false).unwrap());
        assert_eq!(
            state.declaration(),
            Some(Declaration::Known(PictureHash::Md5(
                Components::Monochrome(ComponentDigest(digest))
            )))
        );
        let tree = inspect_suffix(&data);
        let unknown = tree
            .find_by_path("message[1].payload.decoded_picture_hash.hash_type")
            .unwrap();
        assert_eq!(
            unknown.value_info().unwrap().status,
            wire_codec::ValueStatus::Reserved
        );
        let last = tree
            .find_by_path("component[0].picture_md5[15].byte")
            .unwrap();
        assert_eq!(last.role(), wire_codec::FieldRole::Stored);
        assert_eq!(last.value, SyntaxValue::UInt(16));
        assert_eq!(last.span.byte_range(), 18..19);
        let rest = tree
            .find_by_path("message[1].payload.payload_bytes")
            .unwrap();
        assert!(rest.is_opaque());
        assert_eq!(rest.span.byte_range(), 22..24);
        assert!(tree.diagnostics.is_empty());
        let mut reserved = PictureHashSei::default();
        assert!(reserved.read_suffix(&data[19..], &mut || false).unwrap());
        assert_eq!(reserved.declaration(), Some(Declaration::Reserved(55)));
        assert!(
            !reserved
                .read_suffix(&[42, 1, 7, 0x80], &mut || false)
                .unwrap()
        );
    }

    #[test]
    fn suffix_scan_is_bounded_independently_of_the_inspection_tree() {
        let mut state = PictureHashSei::default();
        let mut data = [42, 1, 0x55].repeat(4097);
        data.extend([132, 3, 1, 0x12, 0x34, 0x80]);
        let mut polls = 0;
        assert!(matches!(
            state.read_suffix(&data, &mut || {
                polls += 1;
                polls == 2
            }),
            Err(SuffixError::Cancelled)
        ));
        assert_eq!(state.declaration(), None);
        assert!(state.read_suffix(&data, &mut || false).unwrap());
        assert_eq!(
            state.declaration(),
            Some(Declaration::Known(PictureHash::Crc(
                Components::Monochrome(ComponentCrc(0x1234))
            )))
        );
        let original = state.declaration();
        let other = [132, 3, 1, 0x12, 0x34, 5, 16, 1, 0x80];
        assert!(matches!(
            state.read_suffix(&other, &mut || false),
            Err(SuffixError::Incomplete(SeiError::Message {
                index: 1,
                kind: 5,
                source: WireCodecError::UnexpectedEof { .. }
            }))
        ));
        assert!(matches!(
            state.read_suffix(&[132], &mut || false),
            Err(SuffixError::Invalid {
                index: 0,
                source: WireCodecError::UnexpectedEof { .. }
            })
        ));
        assert!(matches!(
            state.read_suffix(&[5], &mut || false),
            Err(SuffixError::Incomplete(SeiError::Message { kind: 5, .. }))
        ));
        assert!(matches!(
            state.read_suffix(&[0x80], &mut || false),
            Err(SuffixError::Incomplete(SeiError::Framing(_)))
        ));
        let huge = vec![0; wire_codec::DEFAULT_MAX_WIRE_FRAME_LEN + 1];
        assert!(matches!(
            state.read_suffix(&huge, &mut || false),
            Err(SuffixError::Limit(WireCodecError::LengthOverflow { .. }))
        ));
        assert_eq!(state.declaration(), original);
    }

    #[test]
    fn truncation_or_conflict_never_commits_a_partial_declaration() {
        let crc = [132, 3, 1, 0x12, 0x34, 0x80];
        for end in 0..crc.len() {
            let mut state = PictureHashSei::default();
            assert!(
                state.read_suffix(&crc[..end], &mut || false).is_err(),
                "end={end}"
            );
            assert!(state.declaration().is_none());
            assert!(
                !inspect_suffix(&crc[..end]).diagnostics.is_empty(),
                "end={end}"
            );
        }
        let short = inspect_suffix(&crc[..4]);
        let field = short.find_by_path("component[0].picture_crc").unwrap();
        assert_eq!(field.role(), wire_codec::FieldRole::Stored);
        assert_eq!(field.status, NodeStatus::Truncated);
        assert_eq!(field.span.byte_range(), 3..4);
        let mut state = PictureHashSei::default();
        assert!(state.read_suffix(&crc, &mut || false).unwrap());
        let saved = state.declaration();
        assert!(state.read_suffix(&crc, &mut || false).unwrap());
        for invalid in [
            &[132, 3, 1, 0x12, 0x35, 0x80][..],
            &[132, 2, 1, 7, 42, 1, 0x5f, 0x80],
        ] {
            assert!(matches!(
                state.read_suffix(invalid, &mut || false),
                Err(SuffixError::Invalid {
                    index: 0,
                    source: WireCodecError::InvalidData(_)
                })
            ));
            assert_eq!(state.declaration(), saved);
        }
        let bad = inspect_suffix(&[132, 2, 1, 7, 42, 1, 0x5f, 0x80]);
        assert_eq!(
            bad.find_by_path("message[0]").unwrap().status,
            NodeStatus::Invalid
        );
        assert_eq!(
            bad.find_by_path("message[1].payload.payload_bytes")
                .unwrap()
                .span
                .byte_range(),
            6..7
        );
    }
}
