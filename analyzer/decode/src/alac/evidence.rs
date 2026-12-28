//! Direct inputs to one reconstructed sample. Keep the element header,
//! coded predictor, residual stream and optional interleaved low plane in
//! their own physical ranges. Only high bits participate in decorrelation.
use std::ops::Range;

use analyzer_playback::{
    AudioChannels, AudioProbe, AudioRegion, AudioSampleCodes, AudioSampleKind, AudioSampleRun,
    AudioSharing, AudioSynthesis, IntegerPcm,
};
use codec_alac::{AudioData, ChannelMix, Compressed, ElementBody, Packet, ResidualStream};

use crate::{
    audio::{Access, check},
    errors::AudioIssue,
};

pub(super) fn probe(
    access: &Access<'_>,
    packet: &Packet,
    pcm: IntegerPcm,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<AudioProbe, AudioIssue> {
    let mut regions = Vec::new();
    let mut base = 0;
    let count = packet.samples_per_channel();
    for element in packet.elements() {
        let ElementBody::Audio(audio) = element.body() else {
            continue;
        };
        check(cancelled)?;
        let lanes = element.kind().channels();
        let group = Group {
            access,
            base,
            lanes,
            count,
        };
        let mut fields = vec![("Instance", audio.tag().to_string())];
        let header_end = match audio.data() {
            AudioData::Verbatim(raw) => raw.start_bit(),
            AudioData::Compressed(c) => {
                fields.push(("Mix weight", c.mix_weight().to_string()));
                fields.push(("Mix shift", c.mix_shift().to_string()));
                c.predictors()
                    .first()
                    .ok_or(AudioIssue::InvalidUnit)?
                    .bit_range()
                    .start
            }
        };
        regions.push(AudioRegion {
            sample_codes: None,
            channels: AudioChannels::routed(
                base..base + usize::from(lanes),
                AudioSharing::BlockHeader,
            ),
            label: "ALAC element header".into(),
            samples: 0..count as usize,
            fields,
            sources: access.origins(element.bit_range().start as usize..header_end as usize)?,
            series: Vec::new(),
        });
        match audio.data() {
            AudioData::Verbatim(raw) => {
                group.plane(
                    &mut regions,
                    raw.start_bit()..element.bit_range().end,
                    packet.config().bit_depth.get(),
                    AudioSampleKind::Verbatim,
                )?;
            }
            AudioData::Compressed(c) => {
                let width = audio.shifted_bytes().bits();
                if width != 0 {
                    let end = c
                        .residuals()
                        .first()
                        .and_then(|s| s.entries().first())
                        .ok_or(AudioIssue::InvalidUnit)?
                        .code_bits()
                        .start;
                    group.plane(
                        &mut regions,
                        c.low_start_bit()..end,
                        width,
                        AudioSampleKind::LowBits,
                    )?;
                }
                for (lane, stream) in c.residuals().iter().enumerate() {
                    check(cancelled)?;
                    regions.push(group.residual(c, stream, lane)?);
                }
            }
        }
        base += usize::from(lanes);
    }
    check(cancelled)?;
    Ok(AudioProbe {
        integer_pcm: Some(pcm),
        synthesis: Some(AudioSynthesis {
            transform: "ALAC integer prediction, channel mixing and low-bit restoration",
            history: "Direct codes identify one input per lane. History and predictor adaptation stay within this element. Mixing precedes the original channels’ low bits.",
        }),
        windows: Vec::new(),
        title: "ALAC",
        fields: vec![
            ("Samples per channel", count.to_string()),
            ("Bit depth", packet.config().bit_depth.get().to_string()),
        ],
        // There is no common header. Frame navigation spans the element
        // sequence through END, without the trailing byte alignment.
        sources: access.origins(
            0..packet
                .elements()
                .last()
                .ok_or(AudioIssue::InvalidUnit)?
                .bit_range()
                .end as usize,
        )?,
        regions,
        truncated: false,
    })
}

struct Group<'a, 's> {
    access: &'a Access<'s>,
    base: usize,
    lanes: u8,
    count: u32,
}

impl Group<'_, '_> {
    fn plane(
        &self,
        regions: &mut Vec<AudioRegion>,
        bits: Range<u32>,
        width: u8,
        kind: AudioSampleKind,
    ) -> Result<(), AudioIssue> {
        let sources = self
            .access
            .origins(bits.start as usize..bits.end as usize)?;
        for lane in 0..self.lanes {
            let channel = self.base + usize::from(lane);
            let codes = AudioSampleCodes::try_interleaved(
                kind, self.count, self.lanes, lane, width, &sources,
            )?;
            regions.push(AudioRegion {
                sample_codes: Some(codes),
                channels: AudioChannels::Output(channel),
                label: format!("ALAC {} · channel {channel}", kind.label()),
                samples: 0..self.count as usize,
                fields: vec![("Bits per value", width.to_string())],
                sources: sources.clone(),
                series: Vec::new(),
            });
        }
        Ok(())
    }

    fn residual(
        &self,
        c: &Compressed,
        stream: &ResidualStream,
        lane: usize,
    ) -> Result<AudioRegion, AudioIssue> {
        let predictor = c.predictors().get(lane).ok_or(AudioIssue::InvalidUnit)?;
        let prefix = predictor.bit_range();
        let entries = stream.entries();
        let start = entries
            .first()
            .ok_or(AudioIssue::InvalidUnit)?
            .code_bits()
            .start;
        let last = entries.last().ok_or(AudioIssue::InvalidUnit)?;
        let end = last.run_bits().unwrap_or_else(|| last.code_bits()).end;
        // A predictor and its residuals need not be adjacent. Concatenate
        // logical lengths only, keeping each source fragment independent.
        let mut sources = self
            .access
            .origins(prefix.start as usize..prefix.end as usize)?;
        sources.extend(self.access.origins(start as usize..end as usize)?);
        let prefix_len = prefix.end - prefix.start;
        let relative =
            |bits: Range<u32>| prefix_len + (bits.start - start)..prefix_len + (bits.end - start);
        let mut runs = Vec::with_capacity(entries.len());
        let mut sample = 0;
        for entry in entries {
            sample += 1;
            runs.push(AudioSampleRun {
                end_sample: sample,
                kind: if entry.code().is_escape() {
                    AudioSampleKind::RawResidual
                } else {
                    AudioSampleKind::GolombResidual
                },
                bits: relative(entry.code_bits()),
            });
            if let (Some(run), Some(bits)) = (entry.zero_run(), entry.run_bits())
                && run.unsigned() != 0
            {
                sample += run.unsigned();
                runs.push(AudioSampleRun {
                    end_sample: sample,
                    kind: AudioSampleKind::ImplicitZero,
                    bits: relative(bits),
                });
            }
        }
        let codes = AudioSampleCodes::try_new(runs, self.count as usize, &sources)?;
        let channels = match (c.channel_mix(), lane) {
            (ChannelMix::Independent, _) | (ChannelMix::LeftDifference, 1) => {
                AudioChannels::Output(self.base + lane)
            }
            _ => AudioChannels::routed([self.base, self.base + 1], AudioSharing::StereoDifference),
        };
        Ok(AudioRegion {
            sample_codes: Some(codes),
            channels,
            label: format!("ALAC residuals · coded channel {}", self.base + lane),
            samples: 0..self.count as usize,
            fields: vec![
                (
                    "Predictor order",
                    predictor.coefficients().len().to_string(),
                ),
                ("Residual precision", c.precision().to_string()),
            ],
            sources,
            series: Vec::new(),
        })
    }
}
