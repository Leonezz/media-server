//! Video metadata shared across codec envelopes. The caller bounds the
//! reader to one registered payload and retains any uninterpreted tail.
//! Country, provider and application identifiers all participate in dispatch.

pub mod dovi;
pub mod hdr10plus;

#[cfg(test)]
mod tests;

use wire_codec::{BitCursor, WireCodecError, WireCodecResult, WireSchema};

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
    #[wire(hex,
    doc = "Country or area responsible for allocating the terminal provider code.",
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
    #[wire(hex,
    doc = "Extended country or area code following the 0xFF escape octet.",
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
    #[wire(spec = media_standards::T35_2000, semantics = "3.2",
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
    #[wire(hex,
    spec = media_standards::T35_2000,
    semantics = "3.2",
    reference(spec = media_standards::SCTE_128_1_2013, clause = "8.1", role = syntax),
    reference(spec = media_standards::CTA_861_H, clause = "Annex S.2", role = syntax),
    reference(spec = media_standards::DOVI_AV1_3_5, role = syntax),
    doc = "Nationally assigned terminal provider code. The US registration uses two bytes.",
    note = "In the US registration space 0x0031 identifies ATSC, 0x003B Dolby and 0x003C the provider of HDR10+.")]
    pub itu_t_t35_provider_code: u16,
    /// Identifiers and optional data selected by the provider code.
    #[wire(spec = media_standards::ATSC_A53_4_2007, syntax = "Table 6.6",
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
        fourcc,
        syntax = "Table 6.6",
        semantics = "6.2.3",
        doc = "32-bit ATSC user-data identifier FourCC.",
        note = "GA94 (0x47413934) selects ATSC picture user data."
    )]
    pub user_identifier: u32,
    #[wire(
        hex,
        syntax = "Table 6.6",
        semantics = "6.2.3",
        doc = "Payload discriminator following the GA94 identifier.",
        note = "0x03 selects closed-caption data."
    )]
    pub user_data_type_code: Option<u8>,
    #[wire(
        syntax = "Table 6.7",
        semantics = "6.2.3.1",
        doc = "ATSC A/53 Part 4 closed-captioning data structure carrying CEA-608/CTA-708 constructs."
    )]
    pub cc_data: Option<Captions>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::CTA_861_H,syntax="Annex S.2",semantics="Annex S.3")]
pub struct Cta {
    #[wire(rename = "provider_oriented_code",
    id = "hdr_provider_code",
    hex,
    spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    semantics = "Annex S.3",
    doc = "16-bit provider-specific code. Value 0x0001 precedes the HDR application identifier.")]
    pub hdr_provider_code: u16,
    #[wire(spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    reference(spec = media_standards::SMPTE_ST_2094_40_2020, clause = "5", role = semantics),
    doc = "Application identifier selecting the dynamic metadata syntax. Value 4 identifies HDR10+.")]
    pub application_identifier: Option<u8>,
    #[wire(spec = media_standards::CTA_861_H,
    syntax = "Annex S.2",
    semantics = "Annex S.3",
    doc = "Dynamic colour volume metadata for application 4 following the registered identifiers.")]
    pub hdr10_plus: Option<hdr10plus::Application4>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::DOVI_AV1_3_5)]
pub struct Dolby {
    #[wire(rename = "provider_oriented_code",
    id = "dolby_provider_code",
    hex,
    spec = media_standards::DOVI_AV1_3_5,
    doc = "32-bit provider-specific code. Value 0x00000800 identifies the Dolby Vision EMDF envelope.")]
    pub dolby_provider_code: u32,
    #[wire(spec = media_standards::DOVI_AV1_3_5,
    doc = "Dolby Vision metadata in an EMDF container following the registered Dolby identifiers.")]
    pub dolby_vision: Option<dovi::Emdf>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ATSC_A53_4_2007, informative = "6.2.3")]
#[wire_transient(
    cc_count,
    semantics = "6.2.3.1",
    unit = "constructs",
    doc = "5-bit count (0..=31) of 3-byte closed-caption constructs in this cc_data() structure."
)]
#[wire_transient(
    marker_bits,
    binary,
    syntax = "Table 6.7",
    doc = "Fixed all-ones marker bits framing ATSC cc_construct entries and terminating cc_data().",
    note = "Five ones start each construct. Eight ones terminate the list."
)]
pub struct Captions {
    #[wire(
        syntax = "Table 6.7",
        doc = "Reserved high bit in the caption data header.",
        note = "Set to one in the 2007 syntax."
    )]
    pub reserved: bool,
    #[wire(
        semantics = "6.2.3.1",
        doc = "Flag indicating whether the following cc_count closed-caption constructs shall be processed.",
        note = "One requires processing the caption data. Zero permits discarding it."
    )]
    pub process_cc_data_flag: bool,
    #[wire(
        semantics = "6.2.3.1",
        doc = "Indicates additional user data after the terminating marker."
    )]
    pub additional_data_flag: bool,
    #[wire(
        hex,
        syntax = "Table 6.7",
        doc = "Reserved byte between the construct count and the caption list.",
        note = "Set to 0xFF in the 2007 syntax."
    )]
    pub reserved_byte: u8,
    #[wire(
        syntax = "Table 6.7",
        doc = "Single 3-byte closed-caption data construct carrying one caption byte pair."
    )]
    pub cc_construct: Vec<CaptionConstruct>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ATSC_A53_4_2007, informative = "6.2.3")]
pub struct CaptionConstruct {
    #[wire(
        semantics = "6.2.3.1",
        doc = "One marks the following two caption bytes as valid."
    )]
    pub cc_valid: bool,
    #[wire(
        semantics = "6.2.3.1",
        doc = "Two-bit selector for the caption field or digital packet role of the following byte pair."
    )]
    pub cc_type: CaptionType,
    #[wire(
        semantics = "6.2.3.1",
        hex,
        doc = "First closed-caption data byte of the construct."
    )]
    pub cc_data_1: u8,
    #[wire(
        semantics = "6.2.3.1",
        hex,
        doc = "Second closed-caption data byte of the construct."
    )]
    pub cc_data_2: u8,
}

/// ATSC A/53 Part 4 Table 6.7 caption data type.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, wire_codec::InspectLabel)]
pub enum CaptionType {
    NtscField1 = 0,
    NtscField2 = 1,
    DtvccPacketData = 2,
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
