//! A static bibliography shared by the syntax libraries. Import individual
//! documents in schemas. Only consumers enumerating the index need the full set.
//!
//! Add a new edition alongside the old one. References to a document do not
//! imply conformance, or that a particular rule was checked by a parser.

mod documents;
mod mpeg4;
mod rfc;
mod vvc;

pub use documents::*;
pub use mpeg4::{Mpeg4ObjectTypeIndication, Mpeg4StreamType};
pub use rfc::*;
pub use vvc::{VvcLevelIdc, VvcProfileIdc};
use wire_codec::{Publisher, Spec};

/// All indexed publications, including each pinned edition.
pub fn iter() -> impl Iterator<Item = &'static Spec> + Clone {
    RFCS.iter().chain(DOCUMENTS).copied()
}

/// Resolve the publisher's identifier without silently selecting a newer edition.
pub fn editions(publisher: Publisher, id: &str) -> impl Iterator<Item = &'static Spec> {
    iter().filter(move |spec| spec.publisher == publisher && spec.id == id)
}

pub fn get(publisher: Publisher, id: &str, edition: &str) -> Option<&'static Spec> {
    editions(publisher, id).find(|spec| spec.edition == edition)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use wire_codec::{DocumentKind, RefRole};

    use super::*;

    #[test]
    fn entries_resolve_uniquely_by_edition() {
        let mut keys = HashSet::new();
        for spec in iter() {
            assert!(
                keys.insert((spec.publisher, spec.id, spec.edition)),
                "{spec:?}"
            );
            for field in [spec.id, spec.edition, spec.title] {
                assert!(!field.trim().is_empty() && field.trim() == field);
            }
            if let Some(url) = spec.url {
                assert!(url.starts_with("https://") && !url.contains(char::is_whitespace));
            }
            assert_eq!(get(spec.publisher, spec.id, spec.edition), Some(spec));
        }
        let iso = get(Publisher::IsoIec, "ISO/IEC 23001-8", "2016").unwrap();
        assert!(std::ptr::eq(iso, &ISO_23001_8_2016));
        for spec in [&H273_V1, &H273_V4] {
            let indexed = get(Publisher::ItuT, "ITU-T H.273", spec.edition).unwrap();
            assert!(std::ptr::eq(indexed, spec));
        }
        assert_eq!(editions(Publisher::ItuT, "ITU-T H.265").count(), 2);
        assert_eq!(get(Publisher::ItuT, "ITU-T H.265", "latest"), None);
        assert_eq!(get(Publisher::Ietf, "ITU-T H.265", H265_V10.edition), None);
    }

    #[test]
    fn publications_retain_their_kind_and_version() {
        assert_eq!(RFC8216.kind, DocumentKind::Rfc);
        assert_eq!(HLS_2ND_22.kind, DocumentKind::Draft);
        assert_eq!(LIBVPX_IVF.kind, DocumentKind::ReferenceImplementation);
        assert_eq!(QUICKTIME.kind, DocumentKind::TechnicalNote);
        assert_eq!(IANA_RTP_PARAMETERS.kind, DocumentKind::Registry);
        assert_eq!(IANA_SCTP_PARAMETERS.kind, DocumentKind::Registry);
        assert_eq!(IANA_SCTP_PARAMETERS.edition, "2026-11-10");
        assert_eq!(AACS_BD_PRERECORDED_0953.edition, "0.953");
        assert_eq!(ETSI_TS_102_366_V141.kind, DocumentKind::Specification);
        for (old, current) in [
            (&VP_ISOBMFF_1_0, &VP_ISOBMFF_1_1),
            (&AV1_ISOBMFF, &AV1_ISOBMFF_V1_3),
            (&ISO_14496_12_2022, &ISO_14496_12_2026),
            (&ISO_14496_15_2022, &ISO_14496_15_2024),
            (&ISO_23009_1_2022, &ISO_23009_1_2026),
            (&DASH_MPD_XSD_5, &DASH_MPD_XSD_6),
        ] {
            assert_eq!(old.id, current.id);
            assert_ne!(old.edition, current.edition);
            assert_ne!(old.url, current.url);
        }
        for doc in [&ID3V2_2, &ID3V2_3, &ID3V2_4] {
            assert_eq!(get(Publisher::Id3, "ID3v2", doc.edition), Some(doc));
        }
    }

    #[test]
    fn reference_index_covers_the_workspace_rfc_bibliography() {
        let reference = include_str!("../../docs/reference.md");
        let mut numbers = reference
            .lines()
            .filter_map(|line| {
                let id = line.strip_prefix("| [RFC ")?.split_once(']')?.0;
                Some(id.parse::<u32>().unwrap())
            })
            .peekable();
        assert!(numbers.peek().is_some(), "RFC table not found");
        for n in numbers {
            assert_eq!(
                rfc(n).unwrap_or_else(|| panic!("missing RFC {n}")).id,
                format!("RFC {n}")
            );
        }
        for doc in RFCS {
            let number = doc.id.strip_prefix("RFC ").unwrap().parse().unwrap();
            assert_eq!(rfc(number), Some(*doc));
        }
        assert!(rfc(0).is_none());
    }

    #[test]
    fn only_known_section_anchors_are_expanded() {
        let header = RFC3550.reference(RefRole::Syntax, Some("5.1"));
        assert_eq!(header.citation(), "RFC 3550 §5.1");
        assert_eq!(
            header.url().as_deref(),
            Some("https://www.rfc-editor.org/rfc/rfc3550.html#section-5.1")
        );
        for (spec, section) in [
            (&RFC3551, Some("Table 4")),
            (&H265_V10, Some("7.4.2.2")),
            (&IANA_RTP_PARAMETERS, None),
            (&RFC3550, Some("5..1")),
        ] {
            assert_eq!(
                spec.reference(RefRole::ValueTable, section)
                    .url()
                    .as_deref(),
                spec.url
            );
        }
    }
}
