//! Access units and physical configuration bytes carried verbatim by
//! a recording. The container selects the codec and owns its time base.
use crate::{
    FrameId, SubUnitId,
    index::audio::{aac_output, configured_duration},
    ingest::IngestDraft,
};

use super::*;

/// A half-open interval in decoded samples, before display-rate conversion.
/// Neither CodecDelay nor container padding changes the analysis PCM.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Audible {
    count: u32,
    rate: u32,
    start: u32,
    end: u32,
}
impl Audible {
    pub fn full((count, rate): (u32, u32)) -> Option<Self> {
        (rate > 0).then_some(Self {
            count,
            rate,
            start: 0,
            end: count,
        })
    }
    pub fn rate(&self) -> u32 {
        self.rate
    }
    pub fn count(&self) -> u32 {
        self.count
    }
    pub fn skip(&mut self, n: u64) {
        self.start = self.start.max(n.min(u64::from(self.end)) as u32);
    }
    pub fn trim_end(&mut self, n: u64) {
        self.end = self
            .end
            .min(self.count - n.min(u64::from(self.count)) as u32);
        self.start = self.start.min(self.end);
    }
    pub fn at(self, output_rate: u32) -> Option<std::ops::Range<usize>> {
        if output_rate == 0 {
            return None;
        }
        if self.start == self.end {
            return Some(0..0);
        }
        let convert = |n| {
            usize::try_from(
                (u64::from(n) * u64::from(output_rate) + u64::from(self.rate / 2))
                    / u64::from(self.rate),
            )
            .ok()
        };
        Some(convert(self.start)?..convert(self.end)?)
    }
}

pub(crate) struct Recorded {
    pub syntax: Option<&'static Syntax>,
    pub clock: Option<(u32, u32)>,
    pub rate: Option<u32>,
    pub channels: Option<u16>,
    pub error: Option<FrameError>,
}

impl Recorded {
    fn new(syntax: Option<&'static Syntax>) -> Self {
        Self {
            syntax,
            clock: None,
            rate: None,
            channels: None,
            error: None,
        }
    }

    pub(crate) fn duration_ns(&self) -> Option<u64> {
        let (samples, rate) = self.clock?;
        (u64::from(samples) * 1_000_000_000 + u64::from(rate / 2)).checked_div(u64::from(rate))
    }

    pub(crate) fn index(
        &self,
        draft: &mut IngestDraft,
        frame: FrameId,
        range: std::ops::Range<usize>,
    ) -> Vec<SubUnitId> {
        super::index_unit(draft, frame, range, self.syntax)
    }
}

pub(crate) fn opus_tags(bytes: Bytes) -> Recorded {
    let mut record = Recorded::new(Some(&OPUS_TAGS));
    if let Err(error) = codec_opus::tags::OpusTagsPacket::decode_exact(bytes) {
        record.error = Some(FrameError::Opus(error));
    }
    record
}

pub(crate) fn configuration(
    draft: &mut IngestDraft,
    id: FrameId,
    codec: &crate::CodecKind,
    bytes: Bytes,
) -> Recorded {
    let (syntax, config) = match *codec {
        AAC => (
            &ASC,
            AudioSpecificConfig::parse(&bytes)
                .map(|v| AudioConfig::AAC(Box::new(v)))
                .map_err(FrameError::Aac),
        ),
        OPUS => (
            &OPUS_HEAD,
            OpusHead::decode_exact(bytes)
                .map(AudioConfig::from)
                .map_err(FrameError::Opus),
        ),
        _ => return Recorded::new(None),
    };
    let mut output = Recorded::new(Some(syntax));
    match config {
        Ok(config) => {
            let duration_us = match &config {
                AudioConfig::AAC(asc) => {
                    (output.rate, output.channels) = aac_output(asc);
                    configured_duration(asc)
                }
                AudioConfig::Opus(opus) => {
                    output.rate = Some(48_000);
                    output.channels = Some(opus.channels.count().into());
                    None
                }
                _ => unreachable!(),
            };
            draft.container_configs.audio_configs.insert(
                id,
                IndexedAudioConfig {
                    config,
                    duration_us,
                },
            );
        }
        Err(error) => output.error = Some(error),
    }
    output
}

pub(crate) fn sample(
    codec: &crate::CodecKind,
    config: Option<&AudioConfig>,
    bytes: Bytes,
) -> Recorded {
    let Some(provider) = binding(codec) else {
        return Recorded::new(None);
    };
    let mut output = Recorded::new(provider.packet(config));
    if codec.id() == Some(EAC3_ID) {
        match eac3::packet(bytes, None) {
            Ok(packet) => {
                let rate = packet.sample_rate();
                output.rate = Some(rate);
                output.channels = Some(packet.primary().channels().into());
                output.clock = Some((packet.samples_per_channel(), rate));
            }
            Err(err) => output.error = Some(err.into()),
        }
    } else if let Some(framing) = provider.framing {
        match framing.read(bytes) {
            Ok(info) => {
                output.rate = Some(info.rate);
                output.channels = Some(info.channels.into());
                output.clock = Some((info.samples, info.rate));
            }
            Err(error) => output.error = Some(error),
        }
    } else if let Some(AudioConfig::AAC(asc)) = config {
        (output.rate, output.channels) = aac_output(asc);
        output.clock = asc.output_samples_per_frame().zip(output.rate);
    } else if let Some(layout) = opus_layout(config).filter(|_| codec == &OPUS) {
        match opus_packet(&bytes, layout) {
            Ok(info) => {
                output.rate = Some(info.rate);
                // The stream's decoded output may be stereo even when one
                // packet contains a single coded channel.
                output.channels = Some(match config {
                    Some(AudioConfig::Opus(c)) => c.channels.count().into(),
                    _ => info.channels,
                });
                output.clock = Some((info.samples, info.rate));
            }
            Err(error) => output.error = Some(error),
        }
    }
    output
}
