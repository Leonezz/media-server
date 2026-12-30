//! Typed subsets of IANA registries. The original records drive both protocol
//! lookup and static inspection. Registry citations apply even when a row has
//! only a registrant or a bibliographic note and no published specification.

macro_rules! refs {
    ($($doc:ident $(=> $clause:literal)?),* $(,)?) => {
        &[$(wire_codec::SpecRef {
            spec: &media_standards::$doc,
            role: wire_codec::RefRole::ValueTable,
            clause: refs!(@clause $($clause)?),
        }),*]
    };
    (@clause) => { None };
    (@clause $clause:literal) => { Some($clause) };
}

macro_rules! registration_note {
    () => {
        None
    };
    ($note:literal) => {
        Some($note)
    };
}

// Compile a second, ordered view without reordering the public registry or
// duplicating numeric assignments. Some profiles also define unassigned ranges.
macro_rules! inspect_registry {
    ($ty:ty, $id:literal, $spec:ident, $records:ident, $($matching:ident,)? |$row:ident| $entry:expr $(, $extra:expr)?) => {
        impl wire_codec::InspectValues for $ty {
            const TABLE: &'static wire_codec::ValueTable = {
                const EXTRA: &[wire_codec::ValueInfo] = inspect_registry!(@extra $($extra)?);
                const SIZE: usize = $records.len() + EXTRA.len();
                const ENTRIES: [wire_codec::ValueInfo; SIZE] = {
                    let $row = &$records[0];
                    let mut entries = [$entry; SIZE];
                    let mut i = 1;
                    while i < $records.len() {
                        let $row = &$records[i];
                        entries[i] = $entry;
                        i += 1;
                    }
                    while i < SIZE {
                        entries[i] = EXTRA[i - $records.len()];
                        i += 1;
                    }
                    entries
                };
                static TABLE: wire_codec::ValueTable =
                    inspect_registry!(@table [$($matching)?] $id, refs!($spec), ENTRIES);
                &TABLE
            };
        }
    };
    (@table [] $id:expr, $refs:expr, $entries:expr) => {
        wire_codec::ValueTable::new($id, $refs, &wire_codec::ValueTable::sorted($entries))
    };
    (@table [ascii_case_insensitive] $id:expr, $refs:expr, $entries:expr) => {
        wire_codec::ValueTable::new_ascii_case_insensitive(
            $id, $refs, &wire_codec::ValueTable::sorted_ascii_case_insensitive($entries)
        )
    };
    (@extra) => { &[] };
    (@extra $extra:expr) => { $extra };
}

pub mod address_family;
pub mod errors;
pub mod media_types;
pub mod protocol_numbers;
pub mod rtp_parameters;

#[cfg(test)]
mod tests {
    use wire_codec::{InspectValues, ValueStatus};

    use super::{
        address_family::{AddressFamily, REGISTERED_ADDRESS_FAMILIES},
        media_types::{MediaTypeInfo, REGISTERED_MEDIA_TYPES},
        protocol_numbers::{Protocol, REGISTERED_PROTOCOLS},
        rtp_parameters::{
            REGISTERED_RTCP_PACKET_TYPES, REGISTERED_RTP_HEADER_EXTENSIONS,
            REGISTERED_STATIC_RTP_PAYLOAD_TYPES, RtcpPacketType, RtpHeaderExtensionInfo,
            StaticRtpPayloadTypeInfo, from_static_payload_type,
        },
    };

    #[test]
    fn inspection_preserves_every_registration_and_its_sources() {
        for item in REGISTERED_PROTOCOLS {
            let value = Protocol::TABLE.lookup(u64::from(item.decimal)).unwrap();
            assert_eq!(value.label, item.keyword);
            assert_eq!(value.status == ValueStatus::Deprecated, item.deprecated);
            assert_eq!(value.refs, item.refs);
        }
        for item in REGISTERED_ADDRESS_FAMILIES {
            let value = AddressFamily::TABLE
                .lookup(u64::from(item.decimal))
                .unwrap();
            assert_eq!(value.label, item.name);
            assert_eq!(value.refs, item.refs);
        }
        for item in REGISTERED_MEDIA_TYPES {
            let value = MediaTypeInfo::TABLE.lookup_text(item.mime_type).unwrap();
            assert_eq!(value.label, item.mime_type);
            assert_eq!(value.refs, item.refs);
            assert_eq!(
                MediaTypeInfo::TABLE.lookup_text(&item.mime_type.to_ascii_uppercase()),
                Some(value)
            );
        }
        for item in REGISTERED_RTP_HEADER_EXTENSIONS {
            let value = RtpHeaderExtensionInfo::TABLE.lookup_text(item.uri).unwrap();
            assert_eq!(value.label, item.description);
            assert_eq!(value.refs, item.refs);
        }
        for item in REGISTERED_RTCP_PACKET_TYPES {
            let value = RtcpPacketType::TABLE.lookup(u64::from(item.value)).unwrap();
            assert_eq!(value.label, item.abbrev);
            assert_eq!(value.refs, item.refs);
        }
        assert_eq!(
            Protocol::TABLE.lookup(17).unwrap().refs[0].spec.id,
            "RFC 768"
        );
        assert_eq!(
            Protocol::TABLE.refs[0].spec,
            &media_standards::IANA_PROTOCOL_NUMBERS
        );
        assert_eq!(AddressFamily::TABLE.lookup(1).unwrap().label, "IPv4");
        assert!(AddressFamily::TABLE.lookup(0).is_none());
        assert!(MediaTypeInfo::TABLE.lookup_text("video/unknown").is_none());
    }

    #[test]
    fn avp_assignments_and_code_ranges_do_not_change_static_lookup() {
        let table = StaticRtpPayloadTypeInfo::TABLE;
        for row in REGISTERED_STATIC_RTP_PAYLOAD_TYPES {
            let value = table.lookup(u64::from(row.pt)).unwrap();
            assert_eq!(value.label, row.encoding_name);
            assert_eq!(value.refs, row.refs);
            assert_eq!(value.refs[0].spec.id, "RFC 3551");
            assert_eq!(
                value.refs[0].clause,
                Some(if row.pt < 24 { "Table 4" } else { "Table 5" })
            );
        }
        for pt in 0..=127 {
            let value = table.lookup(u64::from(pt)).unwrap();
            assert_eq!(
                value.status,
                match pt {
                    1 | 2 | 19 | 72..=76 => ValueStatus::Reserved,
                    20..=24 | 27 | 29..=30 | 35..=71 | 77..=95 => ValueStatus::Unassigned,
                    96..=127 => ValueStatus::Dynamic,
                    _ => ValueStatus::Assigned,
                }
            );
            assert_eq!(
                from_static_payload_type(pt).is_some(),
                value.status == ValueStatus::Assigned
            );
        }
        assert!(table.lookup(128).is_none());
        assert_eq!(
            table.lookup(5).unwrap().label,
            table.lookup(6).unwrap().label
        );
        assert_ne!(table.lookup(5).unwrap().key, table.lookup(6).unwrap().key);
    }
}
