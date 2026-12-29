//! USAC window grouping and the physical band limits for a core channel.
use wire_codec::{BitCursor, FieldSpec, WireSchema};

use super::{AACCodecError, AACCodecResult, UsacConfig};
use crate::{
    mpeg4_configuration::audio_specific_config::sampling_frequency_index::KnownFrequencyIndex,
    transform::{TransformShape, WindowSequence, band_starts},
};

pub(super) const SHORT_WINDOWS: u8 = 8;
// ISO/IEC 23003-3:2020 §6.2.6 limits the nonzero coefficients,
// not the number of scalefactor bands or coded pairs.
const LFE_LINES: usize = 24;

/// ISO/IEC 23003-3:2020, Table 84 and §6.2.9.4. The band tables use a
/// 1024-sample reference spacing. Adjust for SBR and for the 768-sample
/// transform in one ratio, before selecting a frequency interval.
#[derive(Clone, Copy)]
pub(crate) struct BandTable {
    rate: KnownFrequencyIndex,
    lines: usize,
}

impl BandTable {
    pub(crate) fn new(config: &UsacConfig) -> Self {
        let frame = config.frame_length();
        let hz = u64::from(config.frequency().hz()) * 1024 / u64::from(frame.output_samples());
        use KnownFrequencyIndex::*;
        let rate = match hz {
            92_017.. => F96000,
            75_132.. => F88200,
            55_426.. => F64000,
            46_009.. => F48000,
            37_566.. => F44100,
            27_713.. => F32000,
            23_004.. => F24000,
            18_783.. => F22050,
            13_856.. => F16000,
            11_502.. => F12000,
            9_391.. => F11025,
            _ => F8000,
        };
        Self {
            rate,
            lines: frame.core_samples() as usize,
        }
    }

    pub(crate) fn core_samples(self) -> usize {
        self.lines
    }

    #[cfg(feature = "decode")]
    pub(crate) fn rate(self) -> KnownFrequencyIndex {
        self.rate
    }

    pub(crate) fn lines(self, short: bool) -> usize {
        if short {
            self.lines / usize::from(SHORT_WINDOWS)
        } else {
            self.lines
        }
    }

    pub(crate) fn starts(self, short: bool) -> &'static [usize] {
        band_starts(self.rate, short, self.lines(short))
    }

    pub(super) fn count(self, short: bool) -> u8 {
        self.starts(short).len() as u8
    }

    pub(super) fn geometry(
        self,
        info: IcsInfo,
        lfe: bool,
    ) -> crate::usac_frame::spectral::Geometry {
        let lines = self.lines(info.is_short());
        // max_sfb was validated against these exact boundaries.
        let starts = self.starts(info.is_short());
        let coded = starts
            .get(usize::from(info.max_sfb))
            .copied()
            .unwrap_or(lines);
        crate::usac_frame::spectral::Geometry {
            lines,
            coded,
            nonzero_limit: if lfe { LFE_LINES } else { lines },
        }
    }

    pub(super) fn max_sfb(
        self,
        b: &mut impl BitCursor,
        field: FieldSpec,
        short: bool,
    ) -> AACCodecResult<u8> {
        let limit = self.count(short);
        b.try_map_bits(field, if short { 4 } else { 6 }, |v| {
            if v > u64::from(limit) {
                return Err(AACCodecError::InvalidSyntax(
                    "USAC max_sfb exceeds the window band count",
                ));
            }
            Ok(v as u8)
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 26", semantics = "6.2.9.2.2")]
pub struct IcsInfo {
    /// Transmitted transform sequence, before resolving transitions against earlier frames.
    #[wire(values = WindowSequence, reference(spec = media_standards::ISO_23003_3_2020, clause = "Table 93", role = constraint))]
    pub window_sequence: WindowSequence,
    /// Right half of the transform window.
    #[wire(values = TransformShape)]
    pub window_shape: TransformShape,
    /// First uncoded scalefactor band of the channel.
    #[wire(reference(spec = media_standards::ISO_23003_7_2022, clause = "4.3.4.2.2", role = constraint))]
    pub max_sfb: u8,
    /// One bit per subsequent short window. A one keeps the previous group.
    #[wire(binary)]
    pub scale_factor_grouping: Option<u8>,
}

impl IcsInfo {
    pub fn is_short(self) -> bool {
        self.window_sequence == WindowSequence::EightShort
    }

    pub fn groups(self) -> u8 {
        self.scale_factor_grouping
            .map_or(1, |mask| SHORT_WINDOWS - mask.count_ones() as u8)
    }

    pub(super) fn read(
        b: &mut impl BitCursor,
        table: BandTable,
        lfe: bool,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let window_sequence = b.try_map_bits(f.window_sequence, 2, |v| {
            let seq = WindowSequence::BY_CODE[v as usize];
            if lfe && seq != WindowSequence::OnlyLong {
                return Err(AACCodecError::InvalidSyntax(
                    "USAC LFE requires a long window",
                ));
            }
            Ok(seq)
        })?;
        let window_shape = b.try_map_bit(f.window_shape, |v| {
            Ok::<_, AACCodecError>(TransformShape::BY_CODE[usize::from(v)])
        })?;
        let short = window_sequence == WindowSequence::EightShort;
        let max_sfb = table.max_sfb(b, f.max_sfb, short)?;
        let scale_factor_grouping = short
            .then(|| b.u8_bits(f.scale_factor_grouping, 7))
            .transpose()?;
        Ok(Self {
            window_sequence,
            window_shape,
            max_sfb,
            scale_factor_grouping,
        })
    }
}

/// Number of time-warp nodes per frame, ISO/IEC 23003-3:2020 §7.10.2.3.
const TW_NODES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 31", semantics = "7.10")]
#[wire_transient(
    tw_data_present,
    doc = "A time-warp ratio is transmitted for every node."
)]
#[wire_scope(node, doc = "Time-warp control point.")]
pub struct TimeWarp {
    /// One 3-bit ratio per node when the curve is explicitly signalled.
    pub tw_ratio: Option<[u8; TW_NODES]>,
}

impl TimeWarp {
    pub(super) fn read(b: &mut impl BitCursor) -> AACCodecResult<Self> {
        let f = &Self::F;
        let tw_ratio = if b.bit(f.tw_data_present)? {
            let mut ratios = [0; TW_NODES];
            for (index, ratio) in ratios.iter_mut().enumerate() {
                *ratio = b.scope_indexed(f.node, index as u32, |b| b.u8_bits(f.tw_ratio, 3))?;
            }
            Some(ratios)
        } else {
            None
        };
        Ok(Self { tw_ratio })
    }
}
