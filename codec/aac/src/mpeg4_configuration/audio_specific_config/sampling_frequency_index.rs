use wire_codec::{BitCursor, BitEncode, BitWrite, FieldSpec, InspectLabel};

use crate::errors::{AACCodecError, AACCodecResult};

// Table 1.22 is also used by grammars such as ADTS and PCE which only read
// the four-bit index. Define each assignment once for both directions.
macro_rules! sampling_frequencies {
    ($($code:tt => $variant:ident, $hz:literal, $label:tt;)+) => {
        /// A Table 1.22 index with an assigned rate.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum KnownFrequencyIndex {
            $($variant,)+
        }

        impl KnownFrequencyIndex {
            pub const fn from_hz(hz: u32) -> Option<Self> {
                match hz {
                    $($hz => Some(Self::$variant),)+
                    _ => None,
                }
            }

            pub const fn hz(self) -> u32 {
                match self {
                    $(Self::$variant => $hz,)+
                }
            }

            pub const fn index(self) -> SamplingFrequencyIndex {
                match self {
                    $(Self::$variant => SamplingFrequencyIndex::$variant,)+
                }
            }
        }

        /// The four-bit code alone. An ASC represents the whole declaration
        /// with [`SamplingFrequency`], including any required escape payload.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
        #[inspect(
            table = "aac.sampling_frequency_index",
            spec = media_standards::ISO_14496_3_2019,
            clause = "Table 1.22"
        )]
        pub enum SamplingFrequencyIndex {
            $(
                #[doc = $label]
                #[inspect(value = $code, label = $label)]
                $variant,
            )+
            /// Reserved sampling frequency index (0xD or 0xE).
            #[inspect(range = 0xd..=0xe, status = reserved)]
            Reserved(ReservedFrequencyIndex),
            /// Escape value indicating an explicit 24-bit samplingFrequency follows.
            #[inspect(value = 0xf)]
            Escape,
        }

        impl TryFrom<SamplingFrequencyIndex> for KnownFrequencyIndex {
            type Error = AACCodecError;

            fn try_from(index: SamplingFrequencyIndex) -> AACCodecResult<Self> {
                match index {
                    $(SamplingFrequencyIndex::$variant => Ok(Self::$variant),)+
                    other => Err(AACCodecError::UnknownAACSamplingFrequencyIndex(other.into())),
                }
            }
        }

        impl From<SamplingFrequencyIndex> for u8 {
            fn from(index: SamplingFrequencyIndex) -> Self {
                match index {
                    $(SamplingFrequencyIndex::$variant => $code,)+
                    SamplingFrequencyIndex::Reserved(code) => code.0,
                    SamplingFrequencyIndex::Escape => 0xf,
                }
            }
        }

        impl TryFrom<u8> for SamplingFrequencyIndex {
            type Error = AACCodecError;

            fn try_from(code: u8) -> AACCodecResult<Self> {
                match code {
                    $($code => Ok(Self::$variant),)+
                    0xd..=0xe => Ok(Self::Reserved(ReservedFrequencyIndex(code))),
                    0xf => Ok(Self::Escape),
                    _ => Err(AACCodecError::UnknownAACSamplingFrequencyIndex(code)),
                }
            }
        }
    };
}

// USAC Table 72 shares only the assigned indices. Keep the labels and
// numerical assignments together without importing the four-bit escape.
macro_rules! standard_sampling_frequencies {
    ($emit:ident $($extra:tt)*) => {
        $emit! {
            $($extra)*
            0x0 => F96000, 96_000, "96000 Hz";
            0x1 => F88200, 88_200, "88200 Hz";
            0x2 => F64000, 64_000, "64000 Hz";
            0x3 => F48000, 48_000, "48000 Hz";
            0x4 => F44100, 44_100, "44100 Hz";
            0x5 => F32000, 32_000, "32000 Hz";
            0x6 => F24000, 24_000, "24000 Hz";
            0x7 => F22050, 22_050, "22050 Hz";
            0x8 => F16000, 16_000, "16000 Hz";
            0x9 => F12000, 12_000, "12000 Hz";
            0xa => F11025, 11_025, "11025 Hz";
            0xb => F8000, 8_000, "8000 Hz";
            0xc => F7350, 7_350, "7350 Hz";
        }
    };
}
pub(in crate::mpeg4_configuration) use standard_sampling_frequencies;

standard_sampling_frequencies!(sampling_frequencies);

impl TryFrom<u8> for KnownFrequencyIndex {
    type Error = AACCodecError;

    fn try_from(code: u8) -> AACCodecResult<Self> {
        SamplingFrequencyIndex::try_from(code)?.try_into()
    }
}

impl From<KnownFrequencyIndex> for u8 {
    fn from(known: KnownFrequencyIndex) -> Self {
        known.index().into()
    }
}

impl InspectLabel for KnownFrequencyIndex {
    fn inspect_label(&self) -> Option<std::borrow::Cow<'static, str>> {
        self.index().inspect_label()
    }

    fn value_info(&self) -> Option<&'static wire_codec::ValueInfo> {
        self.index().value_info()
    }
}

/// Only the two reserved codes can enter through [`SamplingFrequencyIndex::try_from`].
///
/// ```compile_fail
/// use codec_aac::mpeg4_configuration::audio_specific_config::sampling_frequency_index::SamplingFrequencyIndex;
/// let _ = SamplingFrequencyIndex::Reserved(3);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReservedFrequencyIndex(u8);

impl From<ReservedFrequencyIndex> for u64 {
    fn from(index: ReservedFrequencyIndex) -> Self {
        Self::from(index.0)
    }
}

/// A complete 24-bit samplingFrequency declaration. Zero has a wire
/// representation but cannot supply a nonzero media clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frequency24(u32);

impl Frequency24 {
    const BITS: u32 = 24;

    pub const fn get(self) -> u32 {
        self.0
    }
}

impl TryFrom<u32> for Frequency24 {
    type Error = AACCodecError;

    fn try_from(hz: u32) -> AACCodecResult<Self> {
        if hz >= (1 << Self::BITS) {
            return Err(AACCodecError::InvalidSyntax(
                "sampling frequency exceeds 24 bits",
            ));
        }
        Ok(Self(hz))
    }
}

/// One complete ASC sampling frequency. Equal rates can have different wire forms.
///
/// ```compile_fail
/// use codec_aac::mpeg4_configuration::audio_specific_config::sampling_frequency_index::{SamplingFrequency, SamplingFrequencyIndex};
/// let _ = SamplingFrequency::Indexed(SamplingFrequencyIndex::Escape);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SamplingFrequency {
    Indexed(KnownFrequencyIndex),
    Explicit(Frequency24),
    Reserved(ReservedFrequencyIndex),
}

impl SamplingFrequency {
    /// Request the escape encoding even when an assigned index exists.
    pub fn explicit(hz: u32) -> AACCodecResult<Self> {
        Ok(Self::Explicit(hz.try_into()?))
    }

    /// Preserve the original index even for an explicit standard rate.
    pub const fn index(self) -> SamplingFrequencyIndex {
        match self {
            Self::Indexed(known) => known.index(),
            Self::Explicit(_) => SamplingFrequencyIndex::Escape,
            Self::Reserved(code) => SamplingFrequencyIndex::Reserved(code),
        }
    }

    /// Preserve the declaration for inventory, even when zero cannot drive a clock.
    pub const fn declared_hz(self) -> Option<u32> {
        match self {
            Self::Indexed(known) => Some(known.hz()),
            Self::Explicit(hz) => Some(hz.get()),
            Self::Reserved(_) => None,
        }
    }

    pub(crate) fn clock_hz(self) -> Option<u32> {
        self.declared_hz().filter(|&hz| hz != 0)
    }

    /// Exact representation for targets which require an index, such as ADTS.
    pub const fn as_indexed(self) -> Option<KnownFrequencyIndex> {
        match self {
            Self::Indexed(known) => Some(known),
            Self::Explicit(hz) => KnownFrequencyIndex::from_hz(hz.get()),
            Self::Reserved(_) => None,
        }
    }

    pub(super) fn read<C: BitCursor>(
        cursor: &mut C,
        index_field: FieldSpec,
        explicit_field: FieldSpec,
    ) -> AACCodecResult<Self> {
        let index = cursor.try_map_bits(index_field, 4, |raw| {
            SamplingFrequencyIndex::try_from(raw as u8)
        })?;
        Self::read_payload(cursor, index, explicit_field)
    }

    // ELD extensions must check the enclosing record length at the
    // index itself, before following an escape into the next record.
    pub(in crate::mpeg4_configuration) fn read_payload<C: BitCursor>(
        cursor: &mut C,
        index: SamplingFrequencyIndex,
        explicit_field: FieldSpec,
    ) -> AACCodecResult<Self> {
        match index {
            SamplingFrequencyIndex::Escape => {
                Self::explicit(cursor.bits(explicit_field, Frequency24::BITS)? as u32)
            }
            SamplingFrequencyIndex::Reserved(code) => Ok(Self::Reserved(code)),
            known => Ok(Self::Indexed(known.try_into()?)),
        }
    }
}

impl BitEncode for SamplingFrequency {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> AACCodecResult<()> {
        writer.write_bits(4, u64::from(u8::from(self.index())))?;
        if let Self::Explicit(hz) = self {
            writer.write_bits(Frequency24::BITS, u64::from(hz.get()))?;
        }
        Ok(())
    }
}
