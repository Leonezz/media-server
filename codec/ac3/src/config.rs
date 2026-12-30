use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, ContextualField, FieldSpec, StructSchema,
    WireDecode, WireEncode, WireInspect, WireSchema,
};

use crate::{Ac3Error, SAMPLES_PER_FRAME};

// Each decoder array and its inspection rows use the same order. The final
// reserved code, where present, has no corresponding decoder parameter.
macro_rules! indexed_codes {
    ($kind:ident, $id:literal, $clause:literal, $values:ident: $ty:ty,
        [$(($value:expr, $label:expr, $summary:expr)),+ $(,)?] $(, reserved = $reserved:literal)?) => {
        pub(crate) const $values: $ty = [$($value),+];

        pub(crate) struct $kind;
        impl wire_codec::InspectValues for $kind {
            const TABLE: &'static wire_codec::ValueTable = {
                use wire_codec::{RefRole, ValueInfo, ValueKey, ValueStatus, ValueTable};
                static TABLE: ValueTable = ValueTable::new(
                    $id,
                    &[media_standards::ETSI_TS_102_366_V141.reference(RefRole::ValueTable, Some($clause))],
                    &const {
                        let mut rows = [
                            $(ValueInfo {
                                key: ValueKey::Exact(0),
                                label: $label,
                                summary: Some($summary),
                                status: ValueStatus::Assigned,
                                refs: &[],
                            },)+
                            $(ValueInfo {
                                key: ValueKey::Exact(0),
                                label: "Reserved",
                                summary: Some($reserved),
                                status: ValueStatus::Reserved,
                                refs: &[],
                            },)?
                        ];
                        let mut i = 0;
                        while i < rows.len() {
                            rows[i].key = ValueKey::Exact(i as u64);
                            i += 1;
                        }
                        rows
                    },
                );
                &TABLE
            };
        }
    };
}
pub(crate) use indexed_codes;

indexed_codes! {
    SampleRate, "ac3.fscod", "Table 4.1", SAMPLE_RATES: [u32; 3],
    [
        (48_000, "48 kHz", "Samples at 48 kHz."),
        (44_100, "44.1 kHz", "Samples at 44.1 kHz."),
        (32_000, "32 kHz", "Samples at 32 kHz."),
    ], reserved = "No sampling frequency is defined for this code."
}

indexed_codes! {
    AudioCodingMode, "ac3.acmod", "Table 4.3", FULL_BAND_CHANNELS: [u8; 8],
    [
        (2, "1+1", "Two independent mono programmes, Ch1 and Ch2."),
        (1, "1/0", "Mono centre channel."),
        (2, "2/0", "Stereo pair in L, R order."),
        (3, "3/0", "Three front channels in L, C, R order."),
        (3, "2/1", "L, R and a single surround channel."),
        (4, "3/1", "L, C, R and a single surround channel."),
        (4, "2/2", "Four channels in L, R, Ls, Rs order."),
        (5, "3/2", "Five channels in L, C, R, Ls, Rs order."),
    ]
}

// The same channel assignments govern presence in E.1.2.2 and the meaning
// of the fixed-width metadata groups in D.1.3, Tables D.1.1 through D.1.7.
impl AudioCodingMode {
    pub(crate) const fn stereo(acmod: u8) -> bool {
        acmod == 2
    }

    pub(crate) const fn stereo_downmix(acmod: u8) -> bool {
        acmod >= 3
    }

    pub(crate) const fn three_front(acmod: u8) -> bool {
        matches!(acmod, 3 | 5 | 7)
    }

    pub(crate) const fn surround(acmod: u8) -> bool {
        acmod >= 4
    }

    pub(crate) const fn stereo_surround(acmod: u8) -> bool {
        acmod >= 6
    }
}

// A dac3 bit_rate_code occupies the upper five bits of frmsizecod.
macro_rules! bit_rates {
    ($($rate:literal),+ $(,)?) => {
        indexed_codes! {
            BitRate, "ac3.bit_rate_code", "Table F.4.1", KBPS: [u16; 19],
            [$(($rate, concat!($rate, " kbit/s"), "Nominal AC-3 bit rate.")),+]
        }
    };
}
bit_rates! {
    32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640,
}

pub(crate) struct FrameSizeCode;
impl wire_codec::InspectValues for FrameSizeCode {
    const TABLE: &'static wire_codec::ValueTable = {
        use wire_codec::{RefRole, ValueKey, ValueTable};
        static TABLE: ValueTable = ValueTable::new(
            "ac3.frmsizecod",
            &[media_standards::ETSI_TS_102_366_V141
                .reference(RefRole::ValueTable, Some("Table 4.13"))],
            &const {
                let rates = BitRate::TABLE.entries();
                let mut rows = [rates[0]; KBPS.len() * 2];
                let mut code = 0;
                while code < rows.len() {
                    rows[code] = rates[code / 2];
                    rows[code].key = ValueKey::Exact(code as u64);
                    rows[code].summary = Some(if code & 1 == 0 {
                        "Nominal rate. At 44.1 kHz select the shorter word count."
                    } else {
                        "Nominal rate. At 44.1 kHz select the longer word count."
                    });
                    code += 1;
                }
                rows
            },
        );
        &TABLE
    };
}

wire_codec::value_table! {
    pub(crate) BitstreamId, "ac3.bsid", media_standards::ETSI_TS_102_366_V141, "Annex E.1.3.1.6",
    [
        (Range(0, 5), Assigned, "AC-3 compatible", "Decodable by a version 8 decoder."),
        (Exact(6), Assigned, "Alternate AC-3", "Annex D replaces the time codes with extended metadata."),
        (Exact(7), Assigned, "AC-3 compatible", "Decodable by a version 8 decoder."),
        (Exact(8), Assigned, "AC-3", "AC-3 syntax defined in clause 4."),
        (Range(9, 10), Assigned, "Do not decode", "Decoders conforming to this edition must mute these versions."),
        (Range(11, 15), Assigned, "E-AC-3 compatible", "Decodable by a version 16 decoder."),
        (Exact(16), Assigned, "E-AC-3", "Enhanced AC-3 syntax defined in Annex E."),
        (Range(17, 31), Unassigned, "Future version", "Decoders conforming to this edition must mute future versions."),
    ]
}

wire_codec::value_table! {
    pub(crate) ServiceMode, "ac3.bsmod", media_standards::ETSI_TS_102_366_V141, "Table 4.2",
    [
        (Exact(0), Assigned, "Complete main", "Main audio service with the complete programme."),
        (Exact(1), Assigned, "Music and effects", "Main service carrying music and effects."),
        (Exact(2), Assigned, "Visually impaired", "Associated service for listeners with visual impairments."),
        (Exact(3), Assigned, "Hearing impaired", "Associated service for listeners with hearing impairments."),
        (Exact(4), Assigned, "Dialogue", "Associated dialogue service."),
        (Exact(5), Assigned, "Commentary", "Associated commentary service."),
        (Exact(6), Assigned, "Emergency", "Associated emergency service."),
    ]
}

const VOICE_OVER_OR_KARAOKE: u8 = 7;

wire_codec::value_table! {
    pub(crate) VoiceOver, "ac3.bsmod.voice_over", media_standards::ETSI_TS_102_366_V141, "Table 4.2",
    [(Exact(VOICE_OVER_OR_KARAOKE as u64), Assigned, "Voice-over", "Associated voice-over service for acmod 1.")]
}

wire_codec::value_table! {
    pub(crate) Karaoke, "ac3.bsmod.karaoke", media_standards::ETSI_TS_102_366_V141, "Table 4.2",
    [(Exact(VOICE_OVER_OR_KARAOKE as u64), Assigned, "Karaoke", "Main karaoke service for acmod 2 through 7.")]
}

/// Table 4.2 applies to both kinds of syncframe and both configuration boxes.
/// In an AC-3 syncframe acmod arrives in the body, after the header has closed.
pub(crate) struct ServiceBindings {
    raw: FieldSpec,
    common: [(FieldSpec, FieldSpec); 1],
    voice_over: [(FieldSpec, FieldSpec); 1],
    karaoke: [(FieldSpec, FieldSpec); 1],
}

impl ServiceBindings {
    pub(crate) const fn new(field: ContextualField<3>) -> Self {
        let raw = field.unresolved();
        let [common, voice_over, karaoke] = field.variants();
        Self {
            raw,
            common: [(raw, common)],
            voice_over: [(raw, voice_over)],
            karaoke: [(raw, karaoke)],
        }
    }

    fn select(&'static self, bsmod: u8, acmod: Option<u8>) -> &'static [(FieldSpec, FieldSpec)] {
        match (bsmod, acmod) {
            (VOICE_OVER_OR_KARAOKE, Some(1)) => &self.voice_over,
            (VOICE_OVER_OR_KARAOKE, Some(2..=7)) => &self.karaoke,
            (VOICE_OVER_OR_KARAOKE, _) => &[],
            _ => &self.common,
        }
    }

    /// Common modes were already resolved in the header, even if the body
    /// was truncated. Avoid revisiting every audio block for those modes.
    pub(crate) fn complete_header(
        &'static self,
        bsmod: u8,
        acmod: Option<u8>,
    ) -> &'static [(FieldSpec, FieldSpec)] {
        if bsmod == VOICE_OVER_OR_KARAOKE {
            self.select(bsmod, acmod)
        } else {
            &[]
        }
    }

    pub(crate) fn read(
        &'static self,
        b: &mut impl BitCursor,
        acmod: Option<u8>,
    ) -> Result<u8, Ac3Error> {
        Ok(b.select_fields(|b| b.u8_bits(self.raw, 3), |&mode| self.select(mode, acmod))?)
    }

    pub(crate) fn read_pair(
        &'static self,
        b: &mut impl BitCursor,
        acmod: FieldSpec,
    ) -> Result<(u8, u8), Ac3Error> {
        b.select_fields(
            |b| Ok((b.u8_bits(self.raw, 3)?, b.u8_bits(acmod, 3)?)),
            |&(service, channels)| self.select(service, Some(channels)),
        )
    }
}

/// Only these fields affect window history and speaker ordering. Bit rates,
/// service flags and E-AC-3 block counts may change between sync frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DecoderConfig {
    pub fscod: u8,
    pub bsid: u8,
    pub acmod: u8,
    pub lfeon: bool,
}
impl DecoderConfig {
    pub const fn channels(self) -> u8 {
        FULL_BAND_CHANNELS[self.acmod as usize] + self.lfeon as u8
    }
}

/// Three-byte AC3SpecificBox (dac3) payload describing AC-3 elementary stream parameters in ISO BMFF, excluding the MP4 box header.
///
/// The raw channel mode distinguishes e.g. dual mono (0) and stereo (2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, WireSchema)]
#[wire(
    name = "ac3_specific_box",
    spec = media_standards::ETSI_TS_102_366_V141,
    syntax = "Annex F.4.1",
    semantics = "Annex F.4.2"
)]
#[wire_scope(
    dac3,
    doc = "The 24-bit AC3SpecificBox payload following the box header."
)]
#[wire_transient(
    reserved,
    domain = Reserved,
    doc = "Reserved trailing bits in AC3SpecificBox.",
    constraint = "Annex F.4.2",
    note = "Must be zero."
)]
pub struct Ac3Config {
    /// Sample rate code (0 = 48 kHz, 1 = 44.1 kHz, 2 = 32 kHz; 3 is reserved).
    #[wire(
        values = SampleRate,
        table = "Table 4.1",
        constraint = "4.4.1",
        note = "Valid values are 0..=2; value 3 is reserved."
    )]
    fscod: u8,
    /// Bit stream identification version code.
    #[wire(
        values = BitstreamId,
        semantics = "4.4.2",
        constraint = "4.4.2",
        note = "Value 6 selects the Annex D alternate bit stream syntax. Value 8 identifies the AC-3 syntax and 16 identifies E-AC-3."
    )]
    bsid: u8,
    /// Service type, with mode 7 distinguished by acmod (1 for voice-over, 2 through 7 for karaoke).
    #[wire(
        contextual_values(ServiceMode, VoiceOver, Karaoke),
        semantics = "4.4.2"
    )]
    bsmod: u8,
    /// Audio coding mode specifying the full-bandwidth channel arrangement (0 = 1+1, 1 = 1/0, 2 = 2/0, 3 = 3/0, 4 = 2/1, 5 = 3/1, 6 = 2/2, 7 = 3/2).
    #[wire(values = AudioCodingMode, semantics = "4.4.2", table = "Table 4.3")]
    acmod: u8,
    /// Low-frequency effects (LFE) channel presence flag.
    #[wire(domain = Flag, semantics = "4.4.2")]
    lfeon: bool,
    /// Nominal bit rate index matching the upper five bits of frmsizecod (0..=18 maps to 32..=640 kbit/s).
    #[wire(
        values = BitRate,
        table = "Table 4.13",
        constraint = "Annex F.4.2",
        note = "Valid values are 0..=18; values 19..=31 are invalid."
    )]
    bit_rate_code: u8,
}

pub(crate) fn checked(field: &'static str, value: u8, max: u8) -> Result<u8, Ac3Error> {
    if value > max {
        return Err(Ac3Error::InvalidField { field, value, max });
    }
    Ok(value)
}

pub(crate) fn check_bsid(value: u8) -> Result<u8, Ac3Error> {
    if value > 8 {
        return Err(Ac3Error::UnsupportedBsid(value));
    }
    Ok(value)
}

impl Ac3Config {
    pub fn try_new(
        fscod: u8,
        bsid: u8,
        bsmod: u8,
        acmod: u8,
        lfeon: bool,
        bit_rate_code: u8,
    ) -> Result<Self, Ac3Error> {
        Ok(Self {
            fscod: checked("fscod", fscod, 2)?,
            bsid: check_bsid(bsid)?,
            bsmod: checked("bsmod", bsmod, 7)?,
            acmod: checked("acmod", acmod, 7)?,
            lfeon,
            bit_rate_code: checked("bit_rate_code", bit_rate_code, 18)?,
        })
    }

    pub const fn fscod(&self) -> u8 {
        self.fscod
    }
    pub const fn bsid(&self) -> u8 {
        self.bsid
    }
    pub const fn bsmod(&self) -> u8 {
        self.bsmod
    }
    pub const fn acmod(&self) -> u8 {
        self.acmod
    }
    pub const fn lfeon(&self) -> bool {
        self.lfeon
    }
    pub const fn bit_rate_code(&self) -> u8 {
        self.bit_rate_code
    }
    pub const fn sample_rate(&self) -> u32 {
        SAMPLE_RATES[self.fscod as usize]
    }
    pub const fn samples_per_frame(&self) -> u32 {
        SAMPLES_PER_FRAME
    }
    pub const fn channels(&self) -> u8 {
        self.decoder_config().channels()
    }

    /// Nominal rate in bits per second.
    pub const fn bit_rate(&self) -> u32 {
        KBPS[self.bit_rate_code as usize] as u32 * 1000
    }

    /// Service type and transport bitrate affect a muxer's declaration independently
    /// of the decoder's clock and speaker topology. Compare the entire record for dac3.
    pub fn same_decoder_config(&self, other: &Self) -> bool {
        self.decoder_config() == other.decoder_config()
    }

    pub(crate) const fn decoder_config(self) -> DecoderConfig {
        DecoderConfig {
            fscod: self.fscod,
            bsid: self.bsid,
            acmod: self.acmod,
            lfeon: self.lfeon,
        }
    }
}

impl WireInspect for Ac3Config {
    type Error = Ac3Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Ac3Error> {
        let f = Self::F;
        // A short input still exposes all complete leading fields.
        c.msb_bits(f.dac3, c.remaining().min(3), |b| {
            let fscod = b.try_map_bits(f.fscod, 2, |v| checked("fscod", v as u8, 2))?;
            let bsid = b.try_map_bits(f.bsid, 5, |v| check_bsid(v as u8))?;
            const SERVICE: ServiceBindings = ServiceBindings::new(Ac3Config::F.bsmod);
            let (bsmod, acmod) = SERVICE.read_pair(b, f.acmod)?;
            let lfeon = b.bit(f.lfeon)?;
            let bit_rate_code = b.try_map_bits(f.bit_rate_code, 5, |v| {
                checked("bit_rate_code", v as u8, 18)
            })?;
            b.try_map_bits(f.reserved, 5, |v| checked("reserved", v as u8, 0))?;
            Ok(Self {
                fscod,
                bsid,
                bsmod,
                acmod,
                lfeon,
                bit_rate_code,
            })
        })
    }
}

impl WireDecode for Ac3Config {
    type Error = Ac3Error;
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Ac3Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Ac3Config {
    type Error = Ac3Error;
    fn encoded_size_hint(&self) -> usize {
        3
    }
    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Ac3Error> {
        let record = (u32::from(self.fscod) << 22)
            | (u32::from(self.bsid) << 17)
            | (u32::from(self.bsmod) << 14)
            | (u32::from(self.acmod) << 11)
            | (u32::from(self.lfeon) << 10)
            | (u32::from(self.bit_rate_code) << 5);
        writer.write_u24_be(record)?;
        Ok(())
    }
}
