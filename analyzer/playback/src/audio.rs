//! Observable properties of decoded audio. The layout follows the interleaved
//! samples, including channels whose location is unknown.
use std::{collections::BTreeMap, ops::Range, sync::Arc};

use analyzer_core::FrameId;
mod codes;
pub use codes::{
    AudioSampleCode, AudioSampleCodeError, AudioSampleCodes, AudioSampleKind, AudioSampleRun,
};

mod pcm;
pub use pcm::{IntegerPcm, IntegerPcmError, IntegerSample};

/// Adjacent timestamps may be rounded in opposite directions by half a
/// source tick. Allow for the final microsecond conversion, but never join
/// across a whole missing packet, even with a very coarse source clock.
pub fn audio_clock_tolerance_us(tick_us: u64, packet_us: u64) -> u64 {
    tick_us
        .max(1)
        .saturating_add(1)
        .min(packet_us.saturating_sub(1) / 2)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Speaker {
    Mono,
    FrontLeft,
    FrontRight,
    FrontCenter,
    Lfe,
    SideLeft,
    SideRight,
    SurroundLeft,
    SurroundRight,
    TopSurroundLeft,
    TopSurroundRight,
    WideLeft,
    WideRight,
    SurroundDirectLeft,
    SurroundDirectRight,
    BackCenter,
    BackLeft,
    BackRight,
    FrontLeftOfCenter,
    FrontRightOfCenter,
    TopCenter,
    TopFrontLeft,
    TopFrontCenter,
    TopFrontRight,
    TopBackLeft,
    TopBackCenter,
    TopBackRight,
    Lfe2,
    TopSideLeft,
    TopSideRight,
    BottomFrontCenter,
    BottomFrontLeft,
    BottomFrontRight,
    DualMonoLeft,
    DualMonoRight,
    Discrete(u16),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ChannelLayout(Arc<[Speaker]>);

impl ChannelLayout {
    pub fn new(speakers: impl Into<Arc<[Speaker]>>) -> Self {
        Self(speakers.into())
    }

    pub fn speakers(&self) -> &[Speaker] {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn mono() -> Self {
        Self::new([Speaker::Mono])
    }

    pub fn stereo() -> Self {
        Self::new([Speaker::FrontLeft, Speaker::FrontRight])
    }

    pub fn surround_5_1() -> Self {
        use Speaker::*;
        Self::new([FrontLeft, FrontRight, FrontCenter, Lfe, SideLeft, SideRight])
    }

    pub fn discrete(count: u16) -> Self {
        Self((0..count).map(Speaker::Discrete).collect())
    }

    pub fn label(&self, index: usize) -> String {
        use Speaker::*;
        match self.0.get(index) {
            Some(Mono) => "M",
            Some(FrontLeft) => "FL",
            Some(FrontRight) => "FR",
            Some(FrontCenter) => "FC",
            Some(Lfe) => "LFE",
            Some(SideLeft) => "SL",
            Some(SideRight) => "SR",
            Some(SurroundLeft) => "LS",
            Some(SurroundRight) => "RS",
            Some(TopSurroundLeft) => "LTS",
            Some(TopSurroundRight) => "RTS",
            Some(WideLeft) => "WL",
            Some(WideRight) => "WR",
            Some(SurroundDirectLeft) => "SDL",
            Some(SurroundDirectRight) => "SDR",
            Some(BackCenter) => "BC",
            Some(BackLeft) => "BL",
            Some(BackRight) => "BR",
            Some(FrontLeftOfCenter) => "FLC",
            Some(FrontRightOfCenter) => "FRC",
            Some(TopCenter) => "TC",
            Some(TopFrontLeft) => "TFL",
            Some(TopFrontCenter) => "TFC",
            Some(TopFrontRight) => "TFR",
            Some(TopBackLeft) => "TBL",
            Some(TopBackCenter) => "TBC",
            Some(TopBackRight) => "TBR",
            Some(Lfe2) => "LFE2",
            Some(TopSideLeft) => "TSL",
            Some(TopSideRight) => "TSR",
            Some(BottomFrontCenter) => "BFC",
            Some(BottomFrontLeft) => "BFL",
            Some(BottomFrontRight) => "BFR",
            Some(DualMonoLeft) => "M1",
            Some(DualMonoRight) => "M2",
            Some(Discrete(n)) => return format!("Ch {}", u32::from(*n) + 1),
            None => return format!("Ch {}", index.saturating_add(1)),
        }
        .into()
    }
}

/// A physical half-open bit range in the session source. Bit zero is the
/// high bit of the first byte. A split field has one origin per fragment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioOrigin {
    pub frame_id: FrameId,
    pub bits: Range<u64>,
}

impl AudioOrigin {
    /// Select logical bits across a sequence of physical fragments. Preserve
    /// packet boundaries even when adjacent fields have the same owner.
    pub fn project(origins: impl IntoIterator<Item = Self>, bits: Range<u64>) -> Option<Vec<Self>> {
        if bits.start > bits.end {
            return None;
        }
        let mut base = 0u64;
        let mut result = Vec::new();
        for part in origins {
            let len = part.bits.end.checked_sub(part.bits.start)?;
            let end = base.checked_add(len)?;
            let lo = bits.start.max(base);
            let hi = bits.end.min(end);
            if lo < hi {
                result.push(Self {
                    frame_id: part.frame_id,
                    bits: part.bits.start + (lo - base)..part.bits.start + (hi - base),
                });
            }
            base = end;
        }
        (bits.end <= base).then_some(result)
    }

    /// Coverage is physical and record-local. Adjacent fragments may have
    /// distinct owners even when they describe the same logical field.
    pub fn covers(&self, other: &Self) -> bool {
        self.frame_id == other.frame_id
            && self.bits.start <= other.bits.start
            && other.bits.end <= self.bits.end
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioSeries {
    pub label: String,
    /// Series sharing this axis can share a cursor, even when the first
    /// stored transform bin differs between two channels.
    pub axis: &'static str,
    pub first_index: usize,
    pub unit: &'static str,
    pub values: Vec<f32>,
}

/// Why more than one interleaved PCM output depends on the same coded data.
/// These describe a contribution, not the speaker position of a coded channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioSharing {
    MidSide,
    StereoDifference,
    Intensity,
    CorrelatedNoise,
    JointStereo,
    Coupling,
    BlockHeader,
    Rematrix,
    ParametricStereo,
    LowDelaySurround,
    MpegSurround,
    BandReplication,
    CoupledStream,
    ChannelMapping,
    Projection,
}

impl AudioSharing {
    pub fn stereo(mid_side: bool, intensity: bool) -> Option<Self> {
        match (mid_side, intensity) {
            (true, true) => Some(Self::JointStereo),
            (true, false) => Some(Self::MidSide),
            (false, true) => Some(Self::Intensity),
            (false, false) => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::MidSide => "Mid/side stereo",
            Self::StereoDifference => "Stereo difference coding",
            Self::Intensity => "Intensity stereo",
            Self::CorrelatedNoise => "Correlated noise substitution",
            Self::JointStereo => "Mid/side and intensity stereo",
            Self::Coupling => "Channel coupling",
            Self::BlockHeader => "Shared audio block header",
            Self::Rematrix => "Stereo rematrixing",
            Self::ParametricStereo => "Parametric stereo",
            Self::LowDelaySurround => "Low-delay MPEG Surround",
            Self::MpegSurround => "MPEG Surround",
            Self::BandReplication => "Shared spectral band replication",
            Self::CoupledStream => "Coupled stream",
            Self::ChannelMapping => "Channel mapping",
            Self::Projection => "Projection matrix",
        }
    }
}

/// A sorted, duplicate-free set of at least two output indices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedOutputs {
    outputs: Arc<[usize]>,
    pub reason: AudioSharing,
}

impl SharedOutputs {
    pub fn outputs(&self) -> &[usize] {
        &self.outputs
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioChannels {
    Output(usize),
    Shared(SharedOutputs),
    /// Applies to the entire frame or block, independent of speaker layout.
    Global,
    /// A coded stream may intentionally be routed to no PCM output.
    Unmapped,
    /// The decoder cannot establish which outputs are affected.
    Unknown,
}

impl AudioChannels {
    pub fn routed(outputs: impl IntoIterator<Item = usize>, reason: AudioSharing) -> Self {
        let mut outputs: Vec<_> = outputs.into_iter().collect();
        outputs.sort_unstable();
        outputs.dedup();
        match outputs.as_slice() {
            [] => Self::Unmapped,
            [one] => Self::Output(*one),
            _ => Self::Shared(SharedOutputs {
                outputs: outputs.into(),
                reason,
            }),
        }
    }

    /// The codec's explanation for evidence spanning multiple PCM outputs.
    pub fn sharing(&self) -> Option<AudioSharing> {
        match self {
            Self::Shared(shared) => Some(shared.reason),
            _ => None,
        }
    }

    /// Extra scope information for clients showing one output at a time.
    pub fn scope_label(&self) -> Option<&'static str> {
        match self {
            Self::Output(_) => None,
            Self::Shared(group) => Some(group.reason.label()),
            Self::Global => Some("All channels"),
            Self::Unmapped => Some("No mapped output"),
            Self::Unknown => Some("Unknown routing"),
        }
    }

    pub(crate) fn valid_for(&self, count: usize) -> bool {
        match self {
            Self::Output(i) => *i < count,
            Self::Shared(group) => group.outputs.last().is_some_and(|&i| i < count),
            Self::Global | Self::Unknown | Self::Unmapped => true,
        }
    }

    fn includes(&self, channel: usize) -> bool {
        match self {
            Self::Output(i) => *i == channel,
            Self::Shared(group) => group.outputs.binary_search(&channel).is_ok(),
            Self::Global | Self::Unknown => true,
            Self::Unmapped => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioRegion {
    /// Optional index into the logical concatenation of this region's sources.
    pub sample_codes: Option<AudioSampleCodes>,
    pub channels: AudioChannels,
    pub label: String,
    /// Half-open sample interval per channel in the untrimmed access unit.
    pub samples: Range<usize>,
    pub fields: Vec<(&'static str, String)>,
    pub sources: Vec<AudioOrigin>,
    pub series: Vec<AudioSeries>,
}

/// A decoded sample combines a transform or prediction stage and decoder
/// history. These descriptions give the scope of the available evidence.
/// They do not attribute an individual PCM value to an individual bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioSynthesis {
    pub transform: &'static str,
    pub history: &'static str,
}

/// One measured contribution and the physical block(s) that supplied it.
/// A shared bit range describes the coded unit, not an individual coefficient.
#[derive(Clone, PartialEq)]
pub struct AudioTerm<T> {
    pub value: T,
    pub sources: Arc<[AudioOrigin]>,
}

impl<T> std::fmt::Debug for AudioTerm<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioTerm")
            .field("sources", &self.sources)
            .finish_non_exhaustive()
    }
}

/// The stage whose two measured terms are added to produce the selected PCM.
/// Different intervals of one output channel may have different final stages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioWindowKind {
    /// Current transform and its overlap history.
    OverlapAdd,
    /// Weighted original and delayed PCM, each already overlap-added.
    TimeScaling,
}

/// The probe stores an interval of each term. The page exposes just the
/// requested sample from that interval.
/// Missing history after reset is different from a measured zero.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioWindow<T> {
    pub kind: AudioWindowKind,
    pub channel: usize,
    pub first_sample: usize,
    pub current: AudioTerm<T>,
    pub previous: Option<AudioTerm<T>>,
}

/// Preserve the synthesis kernel's native precision. Rounding separate
/// filter-bank terms to f32 before addition can erase a small residual.
#[derive(Clone, PartialEq)]
pub enum AudioWindowValues {
    F32(Box<[f32]>),
    F64(Box<[f64]>),
}

impl std::fmt::Debug for AudioWindowValues {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioWindowValues")
            .field("samples", &self.len())
            .finish()
    }
}

impl AudioWindowValues {
    fn len(&self) -> usize {
        match self {
            Self::F32(values) => values.len(),
            Self::F64(values) => values.len(),
        }
    }
}

impl AudioWindow<AudioWindowValues> {
    fn reproduces(&self, current: f64, previous: f64, pcm: f32) -> bool {
        let sum = current + previous;
        if !pcm.is_finite() || !(sum as f32).is_finite() {
            return false;
        }
        let Some(history) = &self.previous else {
            return sum as f32 == pcm;
        };
        match (&self.current.value, &history.value) {
            (AudioWindowValues::F32(_), AudioWindowValues::F32(_)) => sum as f32 == pcm,
            (AudioWindowValues::F64(_), AudioWindowValues::F64(_)) => {
                // Separate filter passes group additions differently. Allow
                // only double-precision roundoff at the scale of the terms,
                // including near cancellation and f32 rounding boundaries.
                // Never modify the actual measured terms or the PCM sample.
                const ROUND_OFF: f64 = 64. * f64::EPSILON;
                let error = ROUND_OFF * (current.abs() + previous.abs());
                error.is_finite() && (sum - error) as f32 <= pcm && pcm <= (sum + error) as f32
            }
            _ => false,
        }
    }
}

impl AudioTerm<AudioWindowValues> {
    fn at(&self, offset: usize) -> Option<AudioTerm<f64>> {
        let value = match &self.value {
            AudioWindowValues::F32(values) => f64::from(*values.get(offset)?),
            AudioWindowValues::F64(values) => *values.get(offset)?,
        };
        if !value.is_finite()
            || self.sources.is_empty()
            || self.sources.iter().any(|s| s.bits.is_empty())
        {
            return None;
        }
        Some(AudioTerm {
            value,
            sources: self.sources.clone(),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioProbe {
    /// Exact native measurements retained for a selected lossless frame.
    pub integer_pcm: Option<IntegerPcm>,
    pub synthesis: Option<AudioSynthesis>,
    pub windows: Vec<AudioWindow<AudioWindowValues>>,
    pub title: &'static str,
    pub fields: Vec<(&'static str, String)>,
    /// True when the decoder reached its evidence budget.
    pub truncated: bool,
    pub regions: Vec<AudioRegion>,
    pub sources: Vec<AudioOrigin>,
}

/// Indices address the original probe. The cursor is an offset in the
/// filtered sequence, so unrelated speakers cannot consume a page.
#[derive(Debug, Default, PartialEq)]
pub struct AudioRegionPage {
    pub indices: Vec<usize>,
    /// Direct inputs for the selected sample, keyed by the original region
    /// index. The containing regions retain prediction and routing context.
    pub sample_codes: BTreeMap<usize, AudioSampleCode>,
    pub next_cursor: Option<usize>,
    /// Transform and history apply only to a measured sample, never a gap.
    pub synthesis: Option<AudioSynthesis>,
    /// Independent of region pagination. Available only when the contributions
    /// are unambiguous and add up to the measured sample.
    pub window: Option<AudioWindow<f64>>,
    /// The provider omitted details, routing is unknown, or the selected
    /// sample has no measured PCM. Layered synthesis is not a one-bit trace.
    pub partial: bool,
}

impl crate::AudioAnalysis {
    fn window_at(
        &self,
        probe: &AudioProbe,
        channel: usize,
        sample: usize,
    ) -> Option<AudioWindow<f64>> {
        let mut matching = probe.windows.iter().filter(|w| {
            w.channel == channel
                && sample
                    .checked_sub(w.first_sample)
                    .is_some_and(|i| i < w.current.value.len())
        });
        let window = matching.next()?;
        let len = window.current.value.len();
        if matching.next().is_some()
            || window.first_sample.checked_add(len)? > self.samples_per_channel
        {
            return None;
        }
        let offset = sample - window.first_sample;
        let current = window.current.at(offset)?;
        let previous = match &window.previous {
            Some(part) if part.value.len() == len => Some(part.at(offset)?),
            Some(_) => return None,
            None if window.kind == AudioWindowKind::TimeScaling => return None,
            None => None,
        };
        if !window.reproduces(
            current.value,
            previous.as_ref().map_or(0., |term| term.value),
            self.sample(channel, sample)?,
        ) {
            return None;
        }
        Some(AudioWindow {
            kind: window.kind,
            channel,
            first_sample: window.first_sample,
            current,
            previous,
        })
    }

    pub fn region_page(
        &self,
        channel: Option<usize>,
        sample: Option<usize>,
        cursor: usize,
        limit: usize,
    ) -> AudioRegionPage {
        let mut page = AudioRegionPage::default();
        let count = self.layout.len();
        let Some(probe) = &self.probe else {
            page.partial = true;
            return page;
        };
        if count == 0
            || count != self.channels.len()
            || limit == 0
            || channel.is_some_and(|ch| ch >= count)
            || sample.is_some_and(|i| {
                i >= self.samples_per_channel || self.sample(channel.unwrap_or(0), i).is_none()
            })
        {
            page.partial = true;
            return page;
        }
        page.synthesis = sample.and(probe.synthesis);
        if let (Some(channel), Some(sample), Some(_)) = (channel, sample, page.synthesis) {
            page.window = self.window_at(probe, channel, sample);
        }
        page.partial = probe.truncated || page.synthesis.is_some();
        let selected = channel.zip(sample);
        let measured = selected.and_then(|(ch, i)| self.integer_sample(ch, i).map(|_| i));
        page.partial |= selected.is_some() && probe.integer_pcm.is_some() && measured.is_none();
        let mut skipped = 0;
        for (index, region) in probe.regions.iter().enumerate() {
            // Completeness describes the whole selection. A later invalid or
            // unresolved region must also mark earlier pages partial.
            if page.partial && page.next_cursor.is_some() {
                break;
            }
            if region.samples.is_empty()
                || region.samples.end > self.samples_per_channel
                || !region.channels.valid_for(count)
            {
                page.partial = true;
                continue;
            }
            if sample.is_some_and(|i| !region.samples.contains(&i))
                || channel.is_some_and(|ch| !region.channels.includes(ch))
            {
                continue;
            }
            page.partial |= region.channels == AudioChannels::Unknown;
            let codes = region
                .sample_codes
                .as_ref()
                .filter(|codes| codes.valid_for(region));
            page.partial |= region.sample_codes.is_some()
                && (codes.is_none() || (selected.is_some() && measured.is_none()));
            if skipped < cursor {
                skipped += 1;
            } else if page.indices.len() < limit {
                page.indices.push(index);
                if let (Some(i), Some(codes)) = (measured, codes) {
                    if let Some(code) = codes.at(region, i) {
                        page.sample_codes.insert(index, code);
                    } else {
                        page.partial = true;
                    }
                }
            } else if page.next_cursor.is_none() {
                page.next_cursor = cursor.checked_add(page.indices.len());
            }
        }
        page
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AudioAnalysis, DecodedAudioChunk};

    #[test]
    fn native_integer_samples_survive_float_collisions_and_respect_gaps() {
        let layout = ChannelLayout::stereo();
        let values = vec![i32::MAX, i32::MAX - 1, i32::MIN, -1, 0, 0];
        let pcm = IntegerPcm::try_new(90..93, &layout, 32, values).unwrap();
        let samples = pcm.normalized();
        assert_eq!(samples[0], samples[1]);
        assert_eq!(samples[2], -1.0);
        assert!(!format!("{pcm:?}").contains("2147483647"));
        let mut probe = analysis(Vec::new()).probe.unwrap();
        Arc::make_mut(&mut probe).integer_pcm = Some(pcm);
        let mut a = DecodedAudioChunk {
            sample_rate: 48_000,
            layout,
            samples,
            gaps: std::iter::once(2..3).collect(),
            probe: Some(probe),
        }
        .analysis();
        assert_eq!(a.integer_sample(0, 0).unwrap().value, i32::MAX);
        assert_eq!(a.integer_sample(1, 0).unwrap().value, i32::MAX - 1);
        assert_eq!(
            a.integer_sample(1, 1),
            Some(IntegerSample {
                value: -1,
                bits_per_sample: 32,
                native_index: 91
            })
        );
        assert!(a.integer_sample(0, 2).is_none());
        assert!(a.integer_sample(2, 0).is_none());
        assert!(a.integer_sample(0, usize::MAX).is_none());
        Arc::make_mut(&mut a.channels[0].samples)[0] = 0.0;
        assert!(a.integer_sample(0, 0).is_none());
        a.layout = ChannelLayout::new([Speaker::FrontRight, Speaker::FrontLeft]);
        assert!(a.integer_sample(1, 0).is_none());
        a.layout = ChannelLayout::mono();
        assert!(a.integer_sample(1, 0).is_none());
    }

    #[test]
    fn invalid_integer_geometry_and_precision_never_reach_analysis() {
        let layout = ChannelLayout::mono();
        for bits in [0, 33, u8::MAX] {
            assert!(matches!(
                IntegerPcm::try_new(0..1, &layout, bits, vec![0]),
                Err(IntegerPcmError::Precision(_))
            ));
        }
        for n in [-8_388_609, 8_388_608] {
            assert!(matches!(
                IntegerPcm::try_new(0..1, &layout, 24, vec![n]),
                Err(IntegerPcmError::Sample(0))
            ));
        }
        let stereo = ChannelLayout::stereo();
        for span in [0..0, 0..1, 0..u64::MAX] {
            assert!(matches!(
                IntegerPcm::try_new(span, &stereo, 24, vec![0]),
                Err(IntegerPcmError::Shape)
            ));
        }
        assert!(IntegerPcm::try_new(0..1, &ChannelLayout::discrete(0), 16, Vec::new()).is_err());
    }

    fn region(channels: AudioChannels) -> AudioRegion {
        AudioRegion {
            sample_codes: None,
            channels,
            label: "Same label for every region".into(),
            samples: 0..4,
            fields: Vec::new(),
            sources: Vec::new(),
            series: Vec::new(),
        }
    }

    fn analysis(regions: Vec<AudioRegion>) -> AudioAnalysis {
        DecodedAudioChunk {
            sample_rate: 48_000,
            layout: ChannelLayout::stereo(),
            samples: vec![0., 1., 0., 0., 0., 0., 0., -1.],
            gaps: std::iter::once(2..3).collect(),
            probe: Some(Arc::new(AudioProbe {
                integer_pcm: None,
                title: "Test",
                fields: Vec::new(),
                synthesis: None,
                windows: Vec::new(),
                truncated: false,
                regions,
                sources: Vec::new(),
            })),
        }
        .analysis()
    }

    #[test]
    fn fixed_width_lanes_project_only_the_measured_field_across_fragments() {
        let parts = vec![
            AudioOrigin {
                frame_id: FrameId(1),
                bits: 35..48,
            },
            AudioOrigin {
                frame_id: FrameId(7),
                bits: 80..99,
            },
        ];
        let low = AudioSampleKind::LowBits;
        let make = |samples, lanes, lane, width| {
            AudioSampleCodes::try_interleaved(low, samples, lanes, lane, width, &parts)
        };
        let codes = make(2, 2, 1, 8).unwrap();
        let mut r = region(AudioChannels::Output(1));
        r.samples = 1..3;
        r.sources = parts.clone();
        assert!(codes.valid_for(&r));
        let first = codes.at(&r, 1).unwrap();
        assert_eq!(first.samples, 1..2);
        assert_eq!(first.kind, low);
        assert_eq!(first.sources[0].bits, 43..48);
        assert_eq!(first.sources[1].bits, 80..83);
        assert_eq!(codes.at(&r, 2).unwrap().sources[0].bits, 91..99);
        assert!(codes.at(&r, 0).is_none());
        assert!(codes.at(&r, 3).is_none());
        r.sources[1].bits.end += 1;
        assert!(!codes.valid_for(&r));
        for (n, lanes, lane, bits) in [
            (0, 2, 0, 8),
            (1, 2, 1, 8),
            (2, 2, 2, 8),
            (2, 0, 0, 8),
            (2, 2, 0, 0),
            (u32::MAX, 2, 0, 8),
        ] {
            assert!(make(n, lanes, lane, bits).is_err());
        }
        assert!(
            AudioSampleCodes::try_interleaved(AudioSampleKind::RiceResidual, 2, 2, 0, 8, &parts)
                .is_err()
        );
    }

    #[test]
    fn direct_codes_use_logical_offsets_without_merging_physical_fragments() {
        let part = |id, bits| AudioOrigin {
            frame_id: FrameId(id),
            bits,
        };
        let parts = vec![part(2, 40..45), part(7, 80..90), part(7, 90..96)];
        let run = |end_sample, kind, bits| AudioSampleRun {
            end_sample,
            kind,
            bits,
        };
        let zero = AudioSampleKind::ImplicitZero;
        let raw = AudioSampleKind::RawResidual;
        let mut gated = region(AudioChannels::Output(0));
        gated.samples = 1..4;
        gated.sample_codes = Some(
            AudioSampleCodes::try_new(vec![run(2, zero, 2..7), run(3, raw, 13..19)], 3, &parts)
                .unwrap(),
        );
        gated.sources = parts.clone();
        let mut a = analysis(vec![
            region(AudioChannels::Output(1)),
            region(AudioChannels::Global),
            gated,
        ]);
        let make = |layout: &ChannelLayout| {
            IntegerPcm::try_new(
                42..46,
                layout,
                16,
                vec![0, 0, 0, 0, 0, 0, 0, i16::MIN.into()],
            )
            .unwrap()
        };
        assert!(
            a.region_page(Some(0), Some(1), 0, 4)
                .sample_codes
                .is_empty()
        );
        Arc::make_mut(a.probe.as_mut().unwrap()).integer_pcm = Some(make(&a.layout));
        let page = a.region_page(Some(0), Some(1), 0, 1);
        assert_eq!(page.indices, [1]);
        assert!(page.sample_codes.is_empty());
        let next = a.region_page(Some(0), Some(1), page.next_cursor.unwrap(), 1);
        assert_eq!(next.indices, [2]);
        let code = &next.sample_codes[&2];
        assert_eq!(code.kind, zero);
        assert_eq!(code.samples, 1..3);
        assert_eq!(&*code.sources, &[part(2, 42..45), part(7, 80..82)]);
        let last = a.region_page(Some(0), Some(3), 0, 3);
        assert_eq!(last.sample_codes[&2].samples, 3..4);
        assert_eq!(
            &*last.sample_codes[&2].sources,
            &[part(7, 88..90), part(7, 90..94)]
        );
        for (channel, i) in [
            (0, None),
            (0, Some(0)),
            (0, Some(2)),
            (1, Some(1)),
            (2, Some(1)),
        ] {
            assert!(
                a.region_page(Some(channel), i, 0, 8)
                    .sample_codes
                    .is_empty()
            );
        }
        for runs in [
            vec![],
            vec![run(2, zero, 1..6)],
            vec![run(3, raw, 1..6)],
            vec![run(2, zero, 1..6), run(2, raw, 7..12)],
            vec![run(2, zero, 1..6), run(3, raw, 4..7)],
            vec![run(3, zero, 4..4)],
            vec![run(3, zero, 17..22)],
        ] {
            assert!(AudioSampleCodes::try_new(runs, 3, &parts).is_err());
        }
        for invalid in [
            vec![],
            vec![part(1, 5..5)],
            vec![part(1, Range { start: 8, end: 4 })],
            vec![part(1, 0..6), part(1, 4..4)],
            vec![part(1, 0..u64::MAX), part(2, 0..1)],
        ] {
            assert!(matches!(
                AudioSampleCodes::try_new(vec![run(1, raw, 0..3)], 1, &invalid),
                Err(AudioSampleCodeError::Bits),
            ));
        }
        let reversed = Range { start: 5, end: 3 };
        assert!(AudioOrigin::project([part(2, reversed.clone())], 0..1).is_none());
        assert!(AudioOrigin::project(parts.clone(), reversed).is_none());
        assert!(AudioOrigin::project(parts, 0..22).is_none());
        assert!(AudioOrigin::project([part(1, 0..u64::MAX), part(1, 0..1)], 1..2).is_none());
    }

    #[test]
    fn direct_codes_validate_hidden_rows_and_the_entire_source_before_paging() {
        let mut valid = region(AudioChannels::Output(0));
        valid.sources.push(AudioOrigin {
            frame_id: FrameId(3),
            bits: 8..24,
        });
        let runs = (0..4)
            .map(|i| AudioSampleRun {
                end_sample: i + 1,
                kind: AudioSampleKind::Verbatim,
                bits: 4 * i..4 * i + 4,
            })
            .collect();
        valid.sample_codes = Some(AudioSampleCodes::try_new(runs, 4, &valid.sources).unwrap());
        let build = |regions, value| {
            let mut a = analysis(regions);
            let pcm =
                IntegerPcm::try_new(0..4, &a.layout, 16, vec![0, 0, value, 0, 0, 0, 0, 0]).unwrap();
            Arc::make_mut(a.probe.as_mut().unwrap()).integer_pcm = Some(pcm);
            a
        };
        let a = build(vec![valid.clone(), valid.clone()], 0);
        for cursor in 0..2 {
            let page = a.region_page(Some(0), Some(1), cursor, 1);
            assert!(!page.partial);
            assert_eq!(page.indices, [cursor]);
            assert_eq!(page.sample_codes[&cursor].sources[0].bits, 12..16);
        }
        let mut short = valid.clone();
        short.sources[0].bits.end = 16; // The selected field still fits.
        let mut empty = valid.clone();
        empty.sources.push(AudioOrigin {
            frame_id: FrameId(4),
            bits: 6..6,
        });
        let mut mismatch = valid.clone();
        mismatch.samples.end = 3;
        for broken in [short, empty, mismatch] {
            for index in 0..2 {
                let mut rows = vec![valid.clone(), valid.clone()];
                rows[index] = broken.clone();
                let a = build(rows, 0);
                for cursor in 0..2 {
                    let page = a.region_page(Some(0), Some(1), cursor, 1);
                    assert!(page.partial, "invalid row {index}, page {cursor}");
                    assert_eq!(page.indices, [cursor]);
                    assert_eq!(page.next_cursor, (cursor == 0).then_some(1));
                    assert_eq!(page.sample_codes.contains_key(&cursor), cursor != index);
                }
            }
        }
        for row in [valid, region(AudioChannels::Global)] {
            let a = build(vec![row], 1);
            let page = a.region_page(Some(0), Some(1), 0, 1);
            assert!(page.partial);
            assert!(page.sample_codes.is_empty());
        }
    }

    #[test]
    fn filter_before_paginating_and_preserve_physical_indices() {
        let shared = AudioChannels::routed([1, 0, 1], AudioSharing::Coupling);
        let AudioChannels::Shared(group) = &shared else {
            panic!("two distinct outputs")
        };
        assert_eq!(group.outputs(), &[0, 1]);
        assert_eq!(
            AudioChannels::routed([0, 0], AudioSharing::ChannelMapping),
            AudioChannels::Output(0)
        );
        assert_eq!(
            AudioChannels::routed([], AudioSharing::ChannelMapping),
            AudioChannels::Unmapped
        );
        let mut regions = vec![region(AudioChannels::Output(1)); 300];
        regions.extend([
            region(AudioChannels::Output(0)),
            region(AudioChannels::Unmapped),
            region(shared),
            region(AudioChannels::Global),
        ]);
        let a = analysis(regions);
        // Measured zero and a gap filled with zero have different evidence.
        assert_eq!(a.sample(0, 0), Some(0.));
        let first = a.region_page(Some(0), Some(0), 0, 2);
        assert_eq!(first.indices, [300, 302]);
        assert_eq!(first.next_cursor, Some(2));
        assert!(!first.partial);
        let last = a.region_page(Some(0), Some(0), first.next_cursor.unwrap(), 2);
        assert_eq!(last.indices, [303]);
        assert_eq!(last.next_cursor, None);
        assert_eq!(a.region_page(None, None, 301, 2).indices, [301, 302]);
        let gap = a.region_page(Some(0), Some(2), 0, 1);
        assert!(gap.indices.is_empty() && gap.partial);
        assert!(a.region_page(Some(0), Some(4), 0, 1).indices.is_empty());
    }

    #[test]
    fn partial_status_applies_to_the_entire_selection_even_on_the_first_page() {
        for last in [AudioChannels::Unknown, AudioChannels::Output(99)] {
            let mut regions = vec![region(AudioChannels::Output(0)); 3];
            regions.push(region(last));
            let analysis = analysis(regions);
            for (channel, sample) in [(Some(0), None), (None, Some(0))] {
                let first = analysis.region_page(channel, sample, 0, 1);
                assert_eq!(first.indices, [0]);
                assert_eq!(first.next_cursor, Some(1));
                assert!(first.partial);
                let second = analysis.region_page(channel, sample, 1, 1);
                assert_eq!(second.indices, [1]);
                assert_eq!(second.next_cursor, Some(2));
                assert!(second.partial);
            }
        }
    }

    #[test]
    fn only_measured_samples_have_synthesis_evidence() {
        let mut a = analysis(vec![region(AudioChannels::Global)]);
        let synthesis = AudioSynthesis {
            transform: "Transform",
            history: "Prior state",
        };
        Arc::make_mut(a.probe.as_mut().unwrap()).synthesis = Some(synthesis);
        let zero = a.region_page(Some(0), Some(0), 0, 1);
        assert_eq!(zero.synthesis, Some(synthesis));
        assert!(zero.partial);
        for sample in [Some(2), Some(4), None] {
            let page = a.region_page(Some(0), sample, 0, 1);
            assert_eq!(page.synthesis, None);
            assert_eq!(page.partial, sample.is_some());
        }
    }

    #[test]
    fn source_coverage_requires_one_record_and_the_entire_interval() {
        let part = |id, bits| AudioOrigin {
            frame_id: FrameId(id),
            bits,
        };
        let src = part(1, 7..30);
        assert!(src.covers(&src));
        assert!(src.covers(&part(1, 7..18)));
        assert!(!src.covers(&part(2, 7..18)));
        assert!(!src.covers(&part(1, 6..17)));
        assert!(!src.covers(&part(1, 20..31)));
        assert!(!src.covers(&part(1, 30..34)));
    }

    #[test]
    fn a_window_requires_one_consistent_finite_sum_at_a_measured_sample() {
        let mut a = analysis(vec![region(AudioChannels::Global)]);
        let term = |value| AudioTerm {
            value: AudioWindowValues::F64(vec![value; 4].into_boxed_slice()),
            sources: Arc::from([AudioOrigin {
                frame_id: FrameId(1),
                bits: 1..50,
            }]),
        };
        let window = AudioWindow {
            kind: AudioWindowKind::OverlapAdd,
            channel: 0,
            first_sample: 0,
            current: term(0.5),
            previous: Some(term(-0.5)),
        };
        let probe = Arc::make_mut(a.probe.as_mut().unwrap());
        probe.synthesis = Some(AudioSynthesis {
            transform: "Transform",
            history: "Overlap",
        });
        probe.windows.push(window.clone());
        let select =
            |a: &AudioAnalysis, channel, sample| a.region_page(channel, sample, 0, 1).window;
        let zero = select(&a, Some(0), Some(0)).unwrap();
        assert_eq!(zero.kind, AudioWindowKind::OverlapAdd);
        assert_eq!(zero.previous.unwrap().value, -0.5);
        assert_eq!(zero.current.value, 0.5);
        for (channel, sample) in [
            (None, Some(0)),
            (Some(0), None),
            (Some(1), Some(1)),
            (Some(0), Some(2)),
        ] {
            assert!(select(&a, channel, sample).is_none());
        }
        // Independent double-precision filter passes can cancel to a
        // few arithmetic ulps even when the normal pass produced zero.
        let residual = -0.5 + 2. * f64::EPSILON;
        let probe = Arc::make_mut(a.probe.as_mut().unwrap());
        probe.windows[0].previous = Some(term(residual));
        let measured = select(&a, Some(0), Some(0)).unwrap();
        assert_eq!(measured.previous.unwrap().value, residual);
        for case in 0..10 {
            let probe = Arc::make_mut(a.probe.as_mut().unwrap());
            probe.windows = vec![window.clone()];
            let w = &mut probe.windows[0];
            match case {
                0 => w.current = term(f64::NAN),
                1 => w.current = term(0.25),
                2 => w.previous.as_mut().unwrap().value = AudioWindowValues::F32(Box::new([-0.5])),
                3 => w.current.sources = Arc::from([]),
                4 => w.first_sample = 1,
                5 => w.previous = Some(term(-0.5 + 1e-12)),
                6 => {
                    w.current.value = AudioWindowValues::F32(Box::new([0.5; 4]));
                    w.previous.as_mut().unwrap().value =
                        AudioWindowValues::F32(Box::new([-0.5 + f32::EPSILON; 4]));
                }
                7 => {
                    w.previous.as_mut().unwrap().value = AudioWindowValues::F32(Box::new([-0.5; 4]))
                }
                8 => {
                    w.kind = AudioWindowKind::TimeScaling;
                    w.current = term(0.);
                    w.previous = None;
                }
                _ => probe.windows.push(window.clone()),
            }
            let page = a.region_page(Some(0), Some(usize::from(case == 4)), 0, 1);
            assert!(page.partial && page.window.is_none());
        }
    }

    #[test]
    fn unknown_routing_budget_and_layout_changes_are_explicit() {
        let mut invalid = region(AudioChannels::Global);
        invalid.samples = 2..5;
        let mut a = analysis(vec![
            region(AudioChannels::Unknown),
            invalid,
            region(AudioChannels::routed([0, 1], AudioSharing::Projection)),
            region(AudioChannels::Output(1)),
        ]);
        for ch in [0, 1] {
            let page = a.region_page(Some(ch), Some(3), 0, 1);
            assert_eq!(page.indices, [0]);
            assert!(page.partial);
        }
        a.layout = ChannelLayout::mono();
        assert!(a.region_page(Some(0), None, 0, 8).indices.is_empty());
        a.channels.truncate(1);
        assert!(a.region_page(Some(1), None, 0, 8).indices.is_empty());
        let page = a.region_page(Some(0), None, 0, 8);
        assert_eq!(page.indices, [0]);
        assert!(page.partial);
        let probe = Arc::make_mut(a.probe.as_mut().unwrap());
        probe.truncated = true;
        probe.regions = vec![region(AudioChannels::Global)];
        let partial = a.region_page(Some(0), Some(0), 0, 2);
        assert!(partial.partial && partial.next_cursor.is_none());
    }
}
