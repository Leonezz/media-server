//! Annex E.1.2.2, including the independent, dependent and converted
//! stream branches. Both indexing and decoding use this grammar.
use wire_codec::{BitCursor, WireSchema};

use super::{Eac3StreamType, bitstream_id, mixing};
use crate::{
    Ac3Error,
    config::{
        AudioCodingMode, FULL_BAND_CHANNELS, Karaoke, SAMPLE_RATES, ServiceBindings, ServiceMode,
        VoiceOver, checked,
    },
};

crate::config::indexed_codes! {
    BlockCount, "eac3.numblkscod", "Table E.1.3", BLOCK_COUNTS: [u8; 4],
    [
        (1, "1 block", "256 samples per channel."),
        (2, "2 blocks", "512 samples per channel."),
        (3, "3 blocks", "768 samples per channel."),
        (6, "6 blocks", "1536 samples per channel."),
    ]
}

pub(super) struct Coding {
    fscod: u8,
    numblkscod: u8,
    acmod: u8,
    lfeon: bool,
    bsid: u8,
}

impl Coding {
    pub(super) fn blocks(&self) -> u8 {
        BLOCK_COUNTS[self.numblkscod as usize]
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ETSI_TS_102_366_V141, syntax = "Annex E.1.2.2", semantics = "Annex E.1.3.1")]
#[wire_transient(
    compre,
    domain = Flag,
    semantics = "4.4.2.9",
    doc = "Signals a compression gain word for the programme or first mono channel."
)]
#[wire_transient(
    compr2e,
    domain = Flag,
    semantics = "4.4.2.17",
    doc = "Signals a compression gain word for the second mono channel."
)]
#[wire_transient(
    chanmape,
    domain = Flag,
    semantics = "Annex E.1.3.1.7",
    doc = "Indicates a custom speaker assignment for this dependent substream."
)]
#[wire_transient(
    mixmdate,
    domain = Flag,
    semantics = "Annex E.1.3.1.9",
    doc = "Indicates that programme mixing and downmix metadata follow."
)]
#[wire_transient(
    infomdate,
    domain = Flag,
    semantics = "Annex E.1.3.1.62",
    doc = "Indicates that service and production metadata follow."
)]
#[wire_transient(
    copyrightb,
    domain = Flag,
    semantics = "4.4.2.24",
    doc = "Indicates that the audio bitstream is protected by copyright."
)]
#[wire_transient(
    origbs,
    domain = Flag,
    semantics = "4.4.2.25",
    doc = "Set for an original bitstream, clear for a copy."
)]
#[wire_transient(
    dsurmod,
    values = crate::bsi::SurroundMode,
    semantics = "4.4.2.6",
    doc = "Indicates Dolby Surround matrix encoding of a two-channel programme."
)]
#[wire_transient(
    dheadphonmod,
    values = crate::bsi::HeadphoneMode,
    semantics = "Annex D.1",
    doc = "Indicates whether headphone virtualization was applied to the stereo programme."
)]
#[wire_transient(
    dsurexmod,
    values = crate::bsi::SurroundExMode,
    semantics = "Annex D.1",
    doc = "Indicates Dolby Surround EX encoding in the surround channels."
)]
#[wire_transient(
    audprodie,
    domain = Flag,
    semantics = "4.4.2.13",
    semantics = "4.4.2.21",
    doc = "Signals production parameters for the indexed programme."
)]
#[wire_transient(
    mixlevel,
    domain = Numeric,
    semantics = "4.4.2.14",
    semantics = "4.4.2.22",
    doc = "Mixing monitor reference sound pressure level in decibels relative to 80 dB SPL."
)]
#[wire_transient(
    roomtyp,
    values = crate::bsi::RoomType,
    semantics = "4.4.2.15",
    semantics = "4.4.2.23",
    doc = "Identifies the acoustic characteristics of the original mixing environment."
)]
#[wire_transient(
    adconvtyp,
    values = crate::bsi::ConverterType,
    semantics = "Annex D.1",
    doc = "Identifies the analogue-to-digital converter type used for the recording."
)]
#[wire_transient(
    sourcefscod,
    domain = Flag,
    semantics = "Annex E.1.3.1.63",
    doc = "Indicates source material sampled at twice the coded rate when set."
)]
#[wire_transient(
    blkid,
    domain = Flag,
    semantics = "Annex E.1.3.1.65",
    doc = "Indicates that this converted frame starts with the first block of the original AC-3 frame."
)]
#[wire_transient(
    frmsizecod,
    values = crate::config::FrameSizeCode,
    semantics = "4.4.1.4",
    doc = "Frame size code of the original AC-3 stream before conversion."
)]
#[wire_transient(
    addbsie,
    domain = Flag,
    semantics = "4.4.2.29",
    doc = "Indicates the presence of additional bitstream information."
)]
#[wire_transient(
    addbsil,
    domain = Numeric,
    semantics = "4.4.2.30",
    doc = "Length of the additional bitstream information in bytes minus one."
)]
#[wire_transient(reserved, domain = Reserved, direct_only, spec = media_standards::ETSI_TS_103_420_V121, syntax = "8.3.1", doc = "Seven bits reserved before the Type A extension flag.")]
#[wire_transient(flag_ec3_extension_type_a, domain = Flag, direct_only, spec = media_standards::ETSI_TS_103_420_V121, syntax = "8.3.1", semantics = "8.3.2.1", doc = "Signals the Enhanced AC-3 Type A object audio extension in the additional bitstream information.")]
#[wire_transient(
    addbsi_byte,
    domain = Opaque,
    semantics = "4.4.2.31",
    doc = "One additional information byte beyond any assigned extension fields."
)]
#[wire_scope(
    mixing,
    semantics = "Annex E.2.10",
    doc = "Metadata controlling stereo downmix and combination with an external programme."
)]
#[wire_scope(
    production,
    doc = "Optional mixing environment information for one programme."
)]
#[wire_scope(
    addbsi,
    semantics = "4.4.2.31",
    doc = "Length and payload of the additional bitstream information."
)]
#[wire_scope(
    extra,
    semantics = "4.4.2.31",
    doc = "An indexed octet of remaining additional bitstream information."
)]
pub struct EnhancedBitStreamInfo {
    /// Sampling frequency code for the audio in the syncframe.
    #[wire(values = crate::config::SampleRate, table = "Table E.1.2", semantics = "Annex E.1.3.1.4")]
    fscod: u8,
    /// Selects one, two, three or six 256-sample audio blocks in this syncframe.
    #[wire(values = BlockCount, semantics = "Annex E.1.3.1.5")]
    numblkscod: u8,
    /// Channel configuration of the full-bandwidth channels, including dual mono.
    #[wire(values = AudioCodingMode, semantics = "4.4.2.3")]
    acmod: u8,
    /// Signals a low-frequency effects channel in addition to the full-bandwidth channels.
    #[wire(domain = Flag, semantics = "4.4.2.7")]
    pub lfeon: bool,
    /// Identifies the bitstream syntax version and its decoder compatibility.
    #[wire(values = crate::config::BitstreamId, semantics = "Annex E.1.3.1.6")]
    pub bsid: u8,
    /// Dialogue level below digital full scale used for programme loudness normalization.
    #[wire(values = crate::bsi::DialogueLevel, semantics = "4.4.2.8")]
    pub dialnorm: u8,
    /// Optional compression gain word for the programme or first dual-mono channel.
    #[wire(domain = Numeric, semantics = "4.4.2.10")]
    pub compr: Option<u8>,
    /// Dialogue normalization level for the second independent mono programme.
    #[wire(values = crate::bsi::DialogueLevel, semantics = "4.4.2.16")]
    pub dialnorm2: Option<u8>,
    /// Optional compression gain word for the second independent mono programme.
    #[wire(domain = Numeric, semantics = "4.4.2.18")]
    pub compr2: Option<u8>,
    /// Dependent speaker mask from MSB to LSB: L, C, R, Ls, Rs, Lc/Rc, Lrs/Rrs, Cs, Ts, Lsd/Rsd, Lw/Rw, Vhl/Vhr, Vhc, Lts/Rts, LFE2, LFE.
    #[wire(domain = Bitmask, semantics = "Annex E.1.3.1.8", table = "Table E.1.4")]
    pub chanmap: Option<u16>,
    /// Service type, with mode 7 distinguished by acmod (1 for voice-over, 2 through 7 for karaoke).
    #[wire(
        contextual_values(ServiceMode, VoiceOver, Karaoke),
        semantics = "4.4.2.2"
    )]
    pub bsmod: Option<u8>,
    /// Marks a synchronization point for combining short frames during conversion to AC-3.
    #[wire(domain = Flag, semantics = "Annex E.1.3.1.64")]
    pub convsync: Option<bool>,
    /// Type A decoder complexity given by the total number of bed, ISF and dynamic objects, at most 16.
    #[wire(domain = Numeric, direct_only, spec = media_standards::ETSI_TS_103_420_V121, syntax = "8.3.1", semantics = "8.3.2.2")]
    pub complexity_index_type_a: Option<u8>,
}

impl EnhancedBitStreamInfo {
    /// Compare the fields that select synthesis history and speaker order.
    /// Short sync frames of different lengths may belong to the same run.
    pub fn same_decoder_config(&self, other: &Self) -> bool {
        self.decoder_config() == other.decoder_config()
    }
    pub(crate) fn decoder_config(&self) -> crate::config::DecoderConfig {
        crate::config::DecoderConfig {
            fscod: self.fscod,
            bsid: self.bsid,
            acmod: self.acmod,
            lfeon: self.lfeon,
        }
    }

    pub fn sample_rate(&self) -> u32 {
        SAMPLE_RATES[self.fscod as usize]
    }
    pub fn blocks(&self) -> u8 {
        BLOCK_COUNTS[self.numblkscod as usize]
    }
    pub fn acmod(&self) -> u8 {
        self.acmod
    }
    pub fn channels(&self) -> u8 {
        FULL_BAND_CHANNELS[self.acmod as usize] + u8::from(self.lfeon)
    }

    pub(super) fn coding(b: &mut impl BitCursor) -> Result<Coding, Ac3Error> {
        let f = Self::F;
        Ok(Coding {
            fscod: b.try_map_bits(f.fscod, 2, |v| checked("fscod", v as u8, 2))?,
            numblkscod: b.u8_bits(f.numblkscod, 2)?,
            acmod: b.u8_bits(f.acmod, 3)?,
            lfeon: b.bit(f.lfeon)?,
            bsid: b.try_map_bits(f.bsid, 5, bitstream_id)?,
        })
    }

    pub(super) fn read(b: &mut impl BitCursor, kind: Eac3StreamType) -> Result<Self, Ac3Error> {
        let f = Self::F;
        let Coding {
            fscod,
            numblkscod,
            acmod,
            lfeon,
            bsid,
        } = Self::coding(b)?;
        let dialnorm = b.u8_bits(f.dialnorm, 5)?;
        let compr = b
            .bit(f.compre)?
            .then(|| b.u8_bits(f.compr, 8))
            .transpose()?;
        let (dialnorm2, compr2) = if acmod == 0 {
            (
                Some(b.u8_bits(f.dialnorm2, 5)?),
                b.bit(f.compr2e)?
                    .then(|| b.u8_bits(f.compr2, 8))
                    .transpose()?,
            )
        } else {
            (None, None)
        };
        let chanmap = if kind == Eac3StreamType::Dependent && b.bit(f.chanmape)? {
            let expected = FULL_BAND_CHANNELS[acmod as usize] + u8::from(lfeon);
            Some(b.try_map_bits(f.chanmap, 16, |v| {
                let map = v as u16;
                // Table E.1.4. Lc/Rc, Lrs/Rrs, Lsd/Rsd, Lw/Rw, Vhl/Vhr
                // and Lts/Rts each occupy one bit but identify two channels.
                const PAIRS: u16 = 0x0674;
                let actual = (map.count_ones() + (map & PAIRS).count_ones()) as u8;
                if actual == expected {
                    Ok(map)
                } else {
                    Err(Ac3Error::ChannelMap {
                        map,
                        actual,
                        expected,
                    })
                }
            })?)
        } else {
            None
        };
        if b.bit(f.mixmdate)? {
            b.scope(f.mixing, |b| {
                mixing::metadata(b, kind, acmod, lfeon, BLOCK_COUNTS[numblkscod as usize])
            })?;
        }
        let bsmod = if b.bit(f.infomdate)? {
            const SERVICE: ServiceBindings = ServiceBindings::new(EnhancedBitStreamInfo::F.bsmod);
            let mode = SERVICE.read(b, Some(acmod))?;
            b.bit(f.copyrightb)?;
            b.bit(f.origbs)?;
            if AudioCodingMode::stereo(acmod) {
                b.u8_bits(f.dsurmod, 2)?;
                b.u8_bits(f.dheadphonmod, 2)?;
            }
            if AudioCodingMode::stereo_surround(acmod) {
                b.u8_bits(f.dsurexmod, 2)?;
            }
            for i in 0..=u32::from(acmod == 0) {
                b.scope_indexed(f.production, i, |b| {
                    if b.bit(f.audprodie)? {
                        b.u8_bits(f.mixlevel, 5)?;
                        b.u8_bits(f.roomtyp, 2)?;
                        b.bit(f.adconvtyp)?;
                    }
                    Ok::<_, Ac3Error>(())
                })?;
            }
            b.bit(f.sourcefscod)?;
            Some(mode)
        } else {
            None
        };
        let convsync = if kind == Eac3StreamType::Independent && numblkscod != 3 {
            Some(b.bit(f.convsync)?)
        } else {
            None
        };
        if kind == Eac3StreamType::Converted && (numblkscod == 3 || b.bit(f.blkid)?) {
            b.try_map_bits(f.frmsizecod, 6, |v| checked("frmsizecod", v as u8, 37))?;
        }
        let complexity_index_type_a = if b.bit(f.addbsie)? {
            b.scope(f.addbsi, Self::additional)?
        } else {
            None
        };
        Ok(Self {
            fscod,
            numblkscod,
            acmod,
            lfeon,
            bsid,
            dialnorm,
            compr,
            dialnorm2,
            compr2,
            chanmap,
            bsmod,
            convsync,
            complexity_index_type_a,
        })
    }

    fn additional(b: &mut impl BitCursor) -> Result<Option<u8>, Ac3Error> {
        // TS 103 420 §8.3 assigns the first two bytes when type A is
        // signalled. Other bytes remain part of the original extension.
        let f = Self::F;
        let size = usize::from(b.u8_bits(f.addbsil, 6)?) + 1;
        let mut consumed = 0;
        let mut complexity = None;
        if size >= 2 {
            b.u8_bits(f.reserved, 7)?;
            let present = b.bit(f.flag_ec3_extension_type_a)?;
            consumed += 1;
            if present {
                complexity = Some(b.try_map_bits(f.complexity_index_type_a, 8, |v| {
                    checked("complexity_index_type_a", v as u8, 16)
                })?);
                consumed += 1;
            }
        }
        for i in consumed..size {
            b.scope_indexed(f.extra, i as u32, |b| b.u8_bits(f.addbsi_byte, 8))?;
        }
        Ok(complexity)
    }
}
