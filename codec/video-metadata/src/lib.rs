//! Video metadata shared across codec envelopes. The caller bounds the
//! reader to one registered payload and retains any uninterpreted tail.
//! Country, provider and application identifiers all participate in dispatch.

pub mod dovi;
pub mod hdr10plus;

#[cfg(test)]
mod tests;

use wire_codec::{
    BitCursor, InspectValues, RefRole, ValueInfo, ValueKey, ValueStatus, ValueTable,
    WireCodecError, WireCodecResult, WireSchema,
};

pub use hdr10plus::Hdr10Plus;

const EXTENDED_COUNTRY: u8 = 0xff;
const UNITED_STATES: u8 = 0xb5;
const ATSC_PROVIDER: u16 = 0x0031;
const CTA_PROVIDER: u16 = 0x003c;
const DOLBY_PROVIDER: u16 = 0x003b;
const ATSC_IDENTIFIER: u32 = u32::from_be_bytes(*b"GA94");
const ATSC_CLOSED_CAPTIONS: u8 = 3;
const CTA_DYNAMIC_METADATA: u16 = 1;
const HDR10_PLUS_APPLICATION: u8 = 4;
const DOLBY_EMDF: u32 = 0x800;

// Country codes and terminal provider codes have different assigning authorities.
// Only the US registration is dispatched below. Other US providers stay unknown.
struct UsProviderCode;

impl InspectValues for UsProviderCode {
    const TABLE: &'static ValueTable = {
        static TABLE: ValueTable = ValueTable::new(
            "t35.us_provider_code",
            &[media_standards::T35_2000.reference(RefRole::Semantics, Some("3.2"))],
            &[
                ValueInfo {
                    key: ValueKey::Exact(ATSC_PROVIDER as u64),
                    status: ValueStatus::Assigned,
                    label: "ATSC",
                    summary: Some("ATSC user data with a 32-bit identifier."),
                    refs: &[media_standards::SCTE_128_1_2013
                        .reference(RefRole::ValueTable, Some("8.1"))],
                },
                ValueInfo {
                    key: ValueKey::Exact(DOLBY_PROVIDER as u64),
                    status: ValueStatus::Assigned,
                    label: "Dolby",
                    summary: Some("Dolby user data with a 32-bit provider-oriented code."),
                    refs: &[media_standards::DOVI_AV1_3_5.reference(RefRole::ValueTable, None)],
                },
                ValueInfo {
                    key: ValueKey::Exact(CTA_PROVIDER as u64),
                    status: ValueStatus::Assigned,
                    label: "HDR10+ provider",
                    summary: Some(
                        "CTA-861 provider space. The provider-oriented code and application identifier select the metadata syntax.",
                    ),
                    refs: &[media_standards::CTA_861_H
                        .reference(RefRole::ValueTable, Some("Annex S.2"))],
                },
            ],
        );
        &TABLE
    };
}

wire_codec::value_table! {
    AtscIdentifier, "atsc.user_identifier", media_standards::ATSC_A53_4_2007, "6.2.3",
    [
        (Exact(ATSC_IDENTIFIER as u64), Assigned, "GA94", "ATSC picture user data."),
    ]
}

wire_codec::value_table! {
    AtscDataType, "atsc.user_data_type_code", media_standards::ATSC_A53_4_2007, "6.2.3",
    [
        (Exact(ATSC_CLOSED_CAPTIONS as u64), Assigned, "cc_data", "Closed-caption data."),
        (Exact(0x06), Assigned, "bar_data", "Letterbox or pillarbox bar dimensions."),
    ]
}

wire_codec::value_table! {
    CtaProviderCode, "cta.provider_oriented_code", media_standards::CTA_861_H, "Annex S.2",
    [
        (Exact(CTA_DYNAMIC_METADATA as u64), Assigned, "DynamicMetadata", "An application identifier selects the dynamic metadata syntax."),
    ]
}

wire_codec::value_table! {
    ApplicationIdentifier, "st2094.application_identifier", media_standards::SMPTE_ST_2094_40_2020, "5",
    [
        (Exact(HDR10_PLUS_APPLICATION as u64), Assigned, "HDR10+", "Application 4 uses scene-based colour volume mapping."),
    ]
}

wire_codec::value_table! {
    DolbyProviderCode, "dolby.provider_oriented_code", media_standards::DOVI_AV1_3_5, None,
    [
        (Exact(DOLBY_EMDF as u64), Assigned, "DolbyVisionEMDF", "Dolby Vision RPU in an EMDF container."),
    ]
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    doc = "Registered ITU-T T.35 video data carrying captions or provider-specific HDR metadata.",
    spec = media_standards::ATSC_A53_4_2007,
    informative = "6.2.3",
    reference(spec = media_standards::ATSC_A72_1_2023, clause = "7.4.2", role = informative),
    reference(spec = media_standards::H264_V15, clause = "Annex D.1", role = informative),
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = informative),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = informative),
    reference(spec = media_standards::H274_V4, clause = "8.3", role = informative),
    reference(spec = media_standards::AV1, clause = "5.8.2", role = informative),
    reference(spec = media_standards::AV2, clause = "5.17.4", role = informative)
)]
pub struct RegisteredData {
    #[wire(values = CountryCode, hex,
    doc = "Country or area responsible for allocating the terminal provider code in the T.35 (02/2000) list.",
    note = "0xFF signals an extension octet. 0xB5 selects the United States.",
    reference(spec = media_standards::T35_2000, clause = "Annex A", role = value_table),
    spec = media_standards::H264_V15,
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.3.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.3.2", role = semantics),
    reference(spec = media_standards::AV1, clause = "5.8.2", role = syntax),
    reference(spec = media_standards::AV2, clause = "5.17.4", role = syntax),
    reference(spec = media_standards::AV1, clause = "6.7.2", role = semantics),
    reference(spec = media_standards::AV2, clause = "6.16.4", role = semantics))]
    pub itu_t_t35_country_code: u8,
    #[wire(values = CountryExtension, hex,
    doc = "Extended country or area code in the T.35 (02/2000) list, following the 0xFF escape octet.",
    reference(spec = media_standards::T35_2000, clause = "3.1", role = semantics),
    reference(spec = media_standards::T35_2000, clause = "Annex B", role = value_table),
    spec = media_standards::H264_V15,
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.3.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.3.2", role = semantics),
    reference(spec = media_standards::AV1, clause = "5.8.2", role = syntax),
    reference(spec = media_standards::AV2, clause = "5.17.4", role = syntax),
    reference(spec = media_standards::AV1, clause = "6.7.2", role = semantics),
    reference(spec = media_standards::AV2, clause = "6.16.4", role = semantics))]
    pub itu_t_t35_country_code_extension_byte: Option<u8>,
    /// Provider information following the United States country code.
    #[wire(domain = Structure, spec = media_standards::T35_2000, semantics = "3.2",
        reference(spec = media_standards::SCTE_128_1_2013, clause = "8.1", role = syntax),
        reference(spec = media_standards::CTA_861_H, clause = "Annex S.2", role = syntax),
        reference(spec = media_standards::DOVI_AV1_3_5, role = syntax))]
    pub provider: Option<Provider>,
}

impl RegisteredData {
    /// Heap allocations owned by the parsed provider syntax. The enclosing
    /// codec owns the original byte range and any unrecognized tail.
    pub fn retained_heap_bytes(&self) -> usize {
        fn storage<T>(v: &Vec<T>) -> usize {
            v.capacity() * size_of::<T>()
        }
        let Some(provider) = &self.provider else {
            return 0;
        };
        match &provider.data {
            ProviderData::Atsc(a) => a.cc_data.as_ref().map_or(0, |c| storage(&c.cc_construct)),
            ProviderData::Cta(Cta {
                hdr10_plus: Some(hdr10plus::Application4::Known(hdr)),
                ..
            }) => {
                let mut total = storage(&hdr.windows);
                for w in &hdr.windows {
                    total += storage(&w.statistics.distribution);
                    if let Some(tone) = &w.mapping.tone_mapping {
                        total += storage(&tone.bezier_curve_anchors);
                    }
                }
                for grid in [
                    &hdr.targeted_system_display_actual_peak_luminance,
                    &hdr.mastering_display_actual_peak_luminance,
                ]
                .into_iter()
                .flatten()
                {
                    total += storage(&grid.row);
                    total += grid.row.iter().map(|r| storage(&r.column)).sum::<usize>();
                }
                total
            }
            ProviderData::Cta(_) | ProviderData::Dolby(_) | ProviderData::Unknown => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ATSC_A53_4_2007, informative = "6.2.3")]
pub struct Provider {
    #[wire(values = UsProviderCode, hex,
    spec = media_standards::T35_2000,
    semantics = "3.2",
    reference(spec = media_standards::SCTE_128_1_2013, clause = "8.1", role = syntax),
    reference(spec = media_standards::CTA_861_H, clause = "Annex S.2", role = syntax),
    reference(spec = media_standards::DOVI_AV1_3_5, role = syntax),
    doc = "Nationally assigned terminal provider code. The US registration uses two bytes.",
    note = "In the US registration space 0x0031 identifies ATSC, 0x003B Dolby and 0x003C the provider of HDR10+.")]
    pub itu_t_t35_provider_code: u16,
    /// Identifiers and optional data selected by the provider code.
    #[wire(domain = Structure, spec = media_standards::ATSC_A53_4_2007, syntax = "Table 6.6",
        reference(spec = media_standards::CTA_861_H, clause = "Annex S.2", role = syntax),
        reference(spec = media_standards::DOVI_AV1_3_5, role = syntax))]
    pub data: ProviderData,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderData {
    Atsc(Atsc),
    Cta(Cta),
    Dolby(Dolby),
    Unknown,
}
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ATSC_A53_4_2007, informative = "6.2.3")]
pub struct Atsc {
    #[wire(
        values = AtscIdentifier,
        fourcc,
        syntax = "Table 6.6",
        semantics = "6.2.3",
        doc = "32-bit ATSC user-data identifier FourCC.",
        note = "GA94 (0x47413934) selects ATSC picture user data."
    )]
    pub user_identifier: u32,
    #[wire(
        values = AtscDataType,
        hex,
        syntax = "Table 6.6",
        semantics = "6.2.3",
        doc = "Payload discriminator following the GA94 identifier.",
        note = "0x03 selects closed-caption data."
    )]
    pub user_data_type_code: Option<u8>,
    #[wire(
        domain = Structure,
        syntax = "Table 6.7",
        semantics = "6.2.3.1",
        doc = "ATSC A/53 Part 4 closed-captioning data structure carrying CEA-608/CTA-708 constructs."
    )]
    pub cc_data: Option<Captions>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::CTA_861_H,syntax="Annex S.2",semantics="Annex S.3")]
pub struct Cta {
    #[wire(values = CtaProviderCode, rename = "provider_oriented_code",
    id = "hdr_provider_code",
    hex,
    spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    semantics = "Annex S.3",
    doc = "16-bit provider-specific code. Value 0x0001 precedes the HDR application identifier.")]
    pub hdr_provider_code: u16,
    #[wire(values = ApplicationIdentifier, spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    reference(spec = media_standards::SMPTE_ST_2094_40_2020, clause = "5", role = semantics),
    doc = "Application identifier selecting the dynamic metadata syntax. Value 4 identifies HDR10+.")]
    pub application_identifier: Option<u8>,
    #[wire(domain = Structure, spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    semantics = "Annex S.3",
    doc = "Dynamic colour volume metadata for application 4 following the registered identifiers.")]
    pub hdr10_plus: Option<hdr10plus::Application4>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::DOVI_AV1_3_5)]
pub struct Dolby {
    #[wire(values = DolbyProviderCode, rename = "provider_oriented_code",
    id = "dolby_provider_code",
    hex,
    spec = media_standards::DOVI_AV1_3_5,
    doc = "32-bit provider-specific code. Value 0x00000800 identifies the Dolby Vision EMDF envelope.")]
    pub dolby_provider_code: u32,
    #[wire(domain = Structure, spec = media_standards::DOVI_AV1_3_5,
    doc = "Dolby Vision metadata in an EMDF container following the registered Dolby identifiers.")]
    pub dolby_vision: Option<dovi::Emdf>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ATSC_A53_4_2007, informative = "6.2.3")]
#[wire_transient(
    cc_count,
    domain = Numeric,
    semantics = "6.2.3.1",
    unit = "constructs",
    doc = "5-bit count (0..=31) of 3-byte closed-caption constructs in this cc_data() structure."
)]
#[wire_transient(
    marker_bits,
    domain = Fixed,
    binary,
    syntax = "Table 6.7",
    doc = "Fixed all-ones marker bits framing ATSC cc_construct entries and terminating cc_data().",
    note = "Five ones start each construct. Eight ones terminate the list."
)]
pub struct Captions {
    #[wire(
        domain = Reserved,
        syntax = "Table 6.7",
        doc = "Reserved high bit in the caption data header.",
        note = "Set to one in the 2007 syntax."
    )]
    pub reserved: bool,
    #[wire(
        domain = Flag,
        semantics = "6.2.3.1",
        doc = "Flag indicating whether the following cc_count closed-caption constructs shall be processed.",
        note = "One requires processing the caption data. Zero permits discarding it."
    )]
    pub process_cc_data_flag: bool,
    #[wire(
        domain = Flag,
        semantics = "6.2.3.1",
        doc = "Indicates additional user data after the terminating marker."
    )]
    pub additional_data_flag: bool,
    #[wire(
        domain = Reserved,
        hex,
        syntax = "Table 6.7",
        doc = "Reserved byte between the construct count and the caption list.",
        note = "Set to 0xFF in the 2007 syntax."
    )]
    pub reserved_byte: u8,
    #[wire(
        domain = Structure,
        syntax = "Table 6.7",
        doc = "Single 3-byte closed-caption data construct carrying one caption byte pair."
    )]
    pub cc_construct: Vec<CaptionConstruct>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ATSC_A53_4_2007, informative = "6.2.3")]
pub struct CaptionConstruct {
    #[wire(
        domain = Flag,
        semantics = "6.2.3.1",
        doc = "One marks the following two caption bytes as valid."
    )]
    pub cc_valid: bool,
    #[wire(
        values = CaptionType,
        semantics = "6.2.3.1",
        doc = "Two-bit selector for the caption field or digital packet role of the following byte pair."
    )]
    pub cc_type: CaptionType,
    #[wire(
        domain = Contextual,
        semantics = "6.2.3.1",
        hex,
        doc = "First byte of the field data or digital packet selected by cc_type when cc_valid is set."
    )]
    pub cc_data_1: u8,
    #[wire(
        domain = Contextual,
        semantics = "6.2.3.1",
        hex,
        doc = "Second byte of the field data or digital packet selected by cc_type when cc_valid is set."
    )]
    pub cc_data_2: u8,
}

/// ATSC A/53 Part 4 Table 6.7 caption data type.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, wire_codec::InspectLabel)]
#[inspect(table = "atsc.cc_type", spec = media_standards::ATSC_A53_4_2007, clause = "6.2.3.1")]
pub enum CaptionType {
    /// NTSC line 21 caption bytes for field 1.
    NtscField1 = 0,
    /// NTSC line 21 caption bytes for field 2.
    NtscField2 = 1,
    /// Continuation of a digital television caption packet.
    DtvccPacketData = 2,
    /// Beginning of a digital television caption packet.
    DtvccPacketStart = 3,
}

impl TryFrom<u8> for CaptionType {
    type Error = WireCodecError;
    fn try_from(value: u8) -> WireCodecResult<Self> {
        match value {
            0 => Ok(Self::NtscField1),
            1 => Ok(Self::NtscField2),
            2 => Ok(Self::DtvccPacketData),
            3 => Ok(Self::DtvccPacketStart),
            _ => Err(WireCodecError::InvalidData("caption type exceeds two bits")),
        }
    }
}

impl From<CaptionType> for u8 {
    fn from(value: CaptionType) -> Self {
        value as u8
    }
}

/// Keep each identifier that was consumed, even if it rules out further
/// interpretation. The enclosing AV1/AV2 OBU or SEI owns the unparsed tail.
pub fn registered(c: &mut impl BitCursor) -> WireCodecResult<RegisteredData> {
    let f = RegisteredData::F;
    let itu_t_t35_country_code = c.u8_bits(f.itu_t_t35_country_code, 8)?;
    let itu_t_t35_country_code_extension_byte = (itu_t_t35_country_code == EXTENDED_COUNTRY)
        .then(|| c.u8_bits(f.itu_t_t35_country_code_extension_byte, 8))
        .transpose()?;
    let provider = (itu_t_t35_country_code == UNITED_STATES)
        .then(|| provider(c))
        .transpose()?;
    Ok(RegisteredData {
        itu_t_t35_country_code,
        itu_t_t35_country_code_extension_byte,
        provider,
    })
}

fn provider(c: &mut impl BitCursor) -> WireCodecResult<Provider> {
    let itu_t_t35_provider_code = c.u16_bits(Provider::F.itu_t_t35_provider_code, 16)?;
    let data = match itu_t_t35_provider_code {
        ATSC_PROVIDER => {
            let f = Atsc::F;
            let user_identifier = c.u32_bits(f.user_identifier, 32)?;
            let user_data_type_code = (user_identifier == ATSC_IDENTIFIER)
                .then(|| c.u8_bits(f.user_data_type_code, 8))
                .transpose()?;
            let cc_data = (user_data_type_code == Some(ATSC_CLOSED_CAPTIONS))
                .then(|| c.scope(f.cc_data, captions))
                .transpose()?;
            ProviderData::Atsc(Atsc {
                user_identifier,
                user_data_type_code,
                cc_data,
            })
        }
        CTA_PROVIDER => {
            let f = Cta::F;
            let hdr_provider_code = c.u16_bits(f.hdr_provider_code, 16)?;
            let application_identifier = (hdr_provider_code == CTA_DYNAMIC_METADATA)
                .then(|| c.u8_bits(f.application_identifier, 8))
                .transpose()?;
            let hdr10_plus = (application_identifier == Some(HDR10_PLUS_APPLICATION))
                .then(|| c.scope(f.hdr10_plus, hdr10plus::decode))
                .transpose()?;
            ProviderData::Cta(Cta {
                hdr_provider_code,
                application_identifier,
                hdr10_plus,
            })
        }
        DOLBY_PROVIDER => {
            let f = Dolby::F;
            let dolby_provider_code = c.u32_bits(f.dolby_provider_code, 32)?;
            let dolby_vision = (dolby_provider_code == DOLBY_EMDF)
                .then(|| c.scope(f.dolby_vision, dovi::emdf))
                .transpose()?;
            ProviderData::Dolby(Dolby {
                dolby_provider_code,
                dolby_vision,
            })
        }
        _ => ProviderData::Unknown,
    };
    Ok(Provider {
        itu_t_t35_provider_code,
        data,
    })
}

fn captions(c: &mut impl BitCursor) -> WireCodecResult<Captions> {
    let f = Captions::F;
    let reserved = c.bit(f.reserved)?;
    let process_cc_data_flag = c.bit(f.process_cc_data_flag)?;
    let additional_data_flag = c.bit(f.additional_data_flag)?;
    let count = c.u32_bits(f.cc_count, 5)?;
    let reserved_byte = c.u8_bits(f.reserved_byte, 8)?;
    let mut cc_construct = Vec::with_capacity(count as usize);
    for i in 0..count {
        cc_construct.push(
            c.scope_indexed(f.cc_construct, i, |c| -> WireCodecResult<_> {
                marker(c, 5)?;
                let f = CaptionConstruct::F;
                Ok(CaptionConstruct {
                    cc_valid: c.bit(f.cc_valid)?,
                    cc_type: c.try_map_bits(f.cc_type, 2, |v| CaptionType::try_from(v as u8))?,
                    cc_data_1: c.u8_bits(f.cc_data_1, 8)?,
                    cc_data_2: c.u8_bits(f.cc_data_2, 8)?,
                })
            })?,
        );
    }
    marker(c, 8)?;
    Ok(Captions {
        reserved,
        process_cc_data_flag,
        additional_data_flag,
        reserved_byte,
        cc_construct,
    })
}

fn marker(c: &mut impl BitCursor, bits: u32) -> WireCodecResult<()> {
    c.try_map_bits(Captions::F.marker_bits, bits, |v| {
        (v == (1 << bits) - 1)
            .then_some(())
            .ok_or(WireCodecError::InvalidData("invalid ATSC caption marker"))
    })
}

// Preserve the assignments of the cited edition, including historical names
// and repeated assignments. A later bulletin may add entries to either list.
struct CountryCode;

impl InspectValues for CountryCode {
    const TABLE: &'static ValueTable = {
        const fn area(code: u8, name: &'static str) -> ValueInfo {
            ValueInfo {
                key: ValueKey::Exact(code as u64),
                label: name,
                status: ValueStatus::Assigned,
                summary: None,
                refs: &[],
            }
        }

        static TABLE: ValueTable = ValueTable::new(
            "t35.country_code",
            &[media_standards::T35_2000.reference(RefRole::ValueTable, Some("Annex A"))],
            &[
                area(0x00, "Japan"),
                area(0x01, "Albania"),
                area(0x02, "Algeria"),
                area(0x03, "American Samoa"),
                area(0x04, "Germany (Federal Republic of)"),
                area(0x05, "Anguilla"),
                area(0x06, "Antigua and Barbuda"),
                area(0x07, "Argentina"),
                area(0x08, "Ascension (see S. Helena)"),
                area(0x09, "Australia"),
                area(0x0a, "Austria"),
                area(0x0b, "Bahamas"),
                area(0x0c, "Bahrain"),
                area(0x0d, "Bangladesh"),
                area(0x0e, "Barbados"),
                area(0x0f, "Belgium"),
                area(0x10, "Belize"),
                area(0x11, "Benin (Republic of)"),
                area(0x12, "Bermudas"),
                area(0x13, "Bhutan (Kingdom of)"),
                area(0x14, "Bolivia"),
                area(0x15, "Botswana"),
                area(0x16, "Brazil"),
                area(0x17, "British Antarctic Territory"),
                area(0x18, "British Indian Ocean Territory"),
                area(0x19, "British Virgin Islands"),
                area(0x1a, "Brunei Darussalam"),
                area(0x1b, "Bulgaria"),
                area(0x1c, "Myanmar (Union of)"),
                area(0x1d, "Burundi"),
                area(0x1e, "Byelorussia"),
                area(0x1f, "Cameroon"),
                area(0x20, "Canada"),
                area(0x21, "Cape Verde"),
                area(0x22, "Cayman Islands"),
                area(0x23, "Central African Republic"),
                area(0x24, "Chad"),
                area(0x25, "Chile"),
                area(0x26, "China"),
                area(0x27, "Colombia"),
                area(0x28, "Comoros"),
                area(0x29, "Congo"),
                area(0x2a, "Cook Islands"),
                area(0x2b, "Costa Rica"),
                area(0x2c, "Cuba"),
                area(0x2d, "Cyprus"),
                area(0x2e, "Czech and Slovak Federal Republic"),
                area(0x2f, "Cambodia"),
                area(0x30, "Democratic People's Republic of Korea"),
                area(0x31, "Denmark"),
                area(0x32, "Djibouti"),
                area(0x33, "Dominican Republic"),
                area(0x34, "Dominica"),
                area(0x35, "Ecuador"),
                area(0x36, "Egypt"),
                area(0x37, "El Salvador"),
                area(0x38, "Equatorial Guinea"),
                area(0x39, "Ethiopia"),
                area(0x3a, "Falkland Islands"),
                area(0x3b, "Fiji"),
                area(0x3c, "Finland"),
                area(0x3d, "France"),
                area(0x3e, "French Polynesia"),
                area(0x3f, "French Southern and Antarctic Lands"),
                area(0x40, "Gabon"),
                area(0x41, "Gambia"),
                area(0x42, "Germany (Federal Republic of)"),
                area(0x43, "Angola"),
                area(0x44, "Ghana"),
                area(0x45, "Gibraltar"),
                area(0x46, "Greece"),
                area(0x47, "Grenada"),
                area(0x48, "Guam"),
                area(0x49, "Guatemala"),
                area(0x4a, "Guernsey"),
                area(0x4b, "Guinea"),
                area(0x4c, "Guinea-Bissau"),
                area(0x4d, "Guayana"),
                area(0x4e, "Haiti"),
                area(0x4f, "Honduras"),
                area(0x50, "Hongkong"),
                area(0x51, "Hungary (Republic of)"),
                area(0x52, "Iceland"),
                area(0x53, "India"),
                area(0x54, "Indonesia"),
                area(0x55, "Iran (Islamic Republic of)"),
                area(0x56, "Iraq"),
                area(0x57, "Ireland"),
                area(0x58, "Israel"),
                area(0x59, "Italy"),
                area(0x5a, "Côte d'Ivoire"),
                area(0x5b, "Jamaica"),
                area(0x5c, "Afghanistan"),
                area(0x5d, "Jersey"),
                area(0x5e, "Jordan"),
                area(0x5f, "Kenya"),
                area(0x60, "Kiribati"),
                area(0x61, "Korea (Republic of)"),
                area(0x62, "Kuwait"),
                area(0x63, "Lao (People's Democratic Republic)"),
                area(0x64, "Lebanon"),
                area(0x65, "Lesotho"),
                area(0x66, "Liberia"),
                area(0x67, "Libya"),
                area(0x68, "Liechtenstein"),
                area(0x69, "Luxembourg"),
                area(0x6a, "Macau"),
                area(0x6b, "Madagascar"),
                area(0x6c, "Malaysia"),
                area(0x6d, "Malawi"),
                area(0x6e, "Maldives"),
                area(0x6f, "Mali"),
                area(0x70, "Malta"),
                area(0x71, "Mauritania"),
                area(0x72, "Mauritius"),
                area(0x73, "Mexico"),
                area(0x74, "Monaco"),
                area(0x75, "Mongolia"),
                area(0x76, "Montserrat"),
                area(0x77, "Morocco"),
                area(0x78, "Mozambique"),
                area(0x79, "Nauru"),
                area(0x7a, "Nepal"),
                area(0x7b, "Netherlands"),
                area(0x7c, "Netherlands Antilles"),
                area(0x7d, "New Caledonia"),
                area(0x7e, "New Zealand"),
                area(0x7f, "Nicaragua"),
                area(0x80, "Niger"),
                area(0x81, "Nigeria"),
                area(0x82, "Norway"),
                area(0x83, "Oman"),
                area(0x84, "Pakistan"),
                area(0x85, "Panama"),
                area(0x86, "Papua New Guinea"),
                area(0x87, "Paraguay"),
                area(0x88, "Peru"),
                area(0x89, "Philippines"),
                area(0x8a, "Poland (Republic of)"),
                area(0x8b, "Portugal"),
                area(0x8c, "Puerto Rico"),
                area(0x8d, "Qatar"),
                area(0x8e, "Romania"),
                area(0x8f, "Rwanda"),
                area(0x90, "Saint Kitts and Nevis"),
                area(0x91, "Saint Croix"),
                area(0x92, "Saint Helena and Ascension"),
                area(0x93, "Saint Lucia"),
                area(0x94, "San Marino"),
                area(0x95, "Saint Thomas"),
                area(0x96, "Sao Tomé and Principe"),
                area(0x97, "Saint Vincent and the Grenadines"),
                area(0x98, "Saudi Arabia"),
                area(0x99, "Senegal"),
                area(0x9a, "Seychelles"),
                area(0x9b, "Sierra Leone"),
                area(0x9c, "Singapore"),
                area(0x9d, "Solomon Islands"),
                area(0x9e, "Somalia"),
                area(0x9f, "South Africa"),
                area(0xa0, "Spain"),
                area(0xa1, "Sri Lanka"),
                area(0xa2, "Sudan"),
                area(0xa3, "Suriname"),
                area(0xa4, "Swaziland"),
                area(0xa5, "Sweden"),
                area(0xa6, "Switzerland"),
                area(0xa7, "Syria"),
                area(0xa8, "Tanzania"),
                area(0xa9, "Thailand"),
                area(0xaa, "Togo"),
                area(0xab, "Tonga"),
                area(0xac, "Trinidad and Tobago"),
                area(0xad, "Tunisia"),
                area(0xae, "Turkey"),
                area(0xaf, "Turks and Caicos Islands"),
                area(0xb0, "Tuvalu"),
                area(0xb1, "Uganda"),
                area(0xb2, "Ukraine"),
                area(0xb3, "United Arab Emirates"),
                area(0xb4, "United Kingdom"),
                area(UNITED_STATES, "United States"),
                area(0xb6, "Burkina Faso"),
                area(0xb7, "Uruguay"),
                area(0xb8, "U.S.S.R."),
                area(0xb9, "Vanuatu"),
                area(0xba, "Vatican City State"),
                area(0xbb, "Venezuela"),
                area(0xbc, "Viet Nam"),
                area(0xbd, "Wallis and Futuna"),
                area(0xbe, "Western Samoa"),
                area(0xbf, "Yemen (Republic of)"),
                area(0xc0, "Yemen (Republic of)"),
                area(0xc1, "Yugoslavia"),
                area(0xc2, "Zaire"),
                area(0xc3, "Zambia"),
                area(0xc4, "Zimbabwe"),
                ValueInfo {
                    key: ValueKey::Range(0xc5, 0xcf),
                    label: "Unassigned",
                    status: ValueStatus::Unassigned,
                    summary: Some("No country or area assigned in this edition of Annex A."),
                    refs: &[],
                },
                ValueInfo {
                    key: ValueKey::Exact(EXTENDED_COUNTRY as u64),
                    label: "Extension",
                    status: ValueStatus::Assigned,
                    summary: Some("The next octet selects a country or area from Annex B."),
                    refs: &[],
                },
            ],
        );
        &TABLE
    };
}

// Neither annex lists 0xD0 through 0xFE. Leave these codes unresolved.
wire_codec::value_table! {
    CountryExtension, "t35.country_code_extension", media_standards::T35_2000, "Annex B",
    [
        (Range(0, 0xcf), Unassigned, "Unassigned", "No country or area assigned in this edition of Annex B."),
        (Exact(0xff), Reserved, "Reserved", "Reserved for further study."),
    ]
}
