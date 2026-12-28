//! Sync-frame audio after the shared RTP reorder window. A single incomplete
//! frame can span packets. Aggregates are validated atomically before delivery.
use bytes::{Bytes, BytesMut};
use codec_common::audio::{AudioCodecCommon, AudioConfig, AudioFormat, MpegVersion};
use codec_mp3::Mp3Header;
use media_core::MediaFrame;
use rtp_formats::{
    codec::framed_audio::{Ac3FrameType, Ac3Payload, FramedAudio, MpaPayload},
    errors::{ReassemblyError, RtpError, RtpResult},
    header::RtpHeader,
    packet::{
        RtpTrivialPacket,
        sequencer::{PacketOrigins, RtpBufferAudioItem, RtpBufferItem, RtpBufferedSequencer},
    },
};
use wire_codec::WireDecode;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

#[derive(Clone, Copy)]
pub(crate) struct AudioSpec {
    pub format: FramedAudio,
    pub clock_rate: u64,
    pub max_channels: Option<u8>,
    pub sample_rate: Option<u32>,
}

impl AudioSpec {
    fn codec(self) -> AudioCodecCommon {
        match self.format {
            FramedAudio::Mpa => AudioCodecCommon::MP3,
            FramedAudio::Ac3 => AudioCodecCommon::AC3,
        }
    }

    fn validate(self, config: &AudioConfig) -> RtpResult<AudioFormat> {
        match (self.format, config) {
            (FramedAudio::Mpa, AudioConfig::Mp3(cfg)) => {
                if cfg.version() == MpegVersion::Mpeg25 {
                    return Err(RtpError::UnsupportedMpaVersion);
                }
                if let Some(rate) = self.sample_rate
                    && cfg.sample_rate() != rate
                {
                    return Err(RtpError::payload_field(
                        "mpa.sample_rate",
                        cfg.sample_rate() as usize,
                        rate as usize,
                        rate as usize,
                    ));
                }
            }
            (FramedAudio::Ac3, AudioConfig::Ac3(cfg)) => {
                if u64::from(cfg.sample_rate()) != self.clock_rate {
                    let rate = self.clock_rate as usize;
                    return Err(RtpError::payload_field(
                        "ac3.sample_rate",
                        cfg.sample_rate() as usize,
                        rate,
                        rate,
                    ));
                }
                if let Some(max) = self.max_channels
                    && cfg.channels() > max
                {
                    return Err(RtpError::payload_field(
                        "ac3.channels",
                        cfg.channels(),
                        1,
                        max.into(),
                    ));
                }
            }
            _ => {
                return Err(RtpError::WrongPacketizer {
                    expected: self.format.name(),
                });
            }
        }
        config.audio_format().diagnose(RtpError::InbandAudioFrame)
    }

    pub(crate) fn check_egress(self, frame: &MediaFrame) -> RtpResult<()> {
        let (actual, declared) =
            match frame {
                MediaFrame::AudioConfig {
                    config,
                    audio_format,
                    ..
                } => (self.validate(config)?, *audio_format),
                MediaFrame::Audio {
                    frame_info,
                    payload,
                } if frame_info.codec_id == self.codec() => {
                    let config = AudioConfig::from_inband_frame(self.codec(), payload.clone())
                        .ctx(RtpError::InbandAudioFrame, |e| {
                            frame!(
                                "rtp.audio_sample",
                                codec = self.format.name(),
                                bytes = payload.len()
                            )
                            .with_reason(e.diagnostic())
                        })?;
                    (self.validate(&config)?, frame_info.format)
                }
                MediaFrame::Metadata { .. } => return Ok(()),
                _ => {
                    return Err(RtpError::WrongPacketizer {
                        expected: self.format.name(),
                    });
                }
            };
        if actual != declared {
            return Err(RtpError::AudioFormatMismatch {
                codec: self.format.name(),
            });
        }
        Ok(())
    }
}

struct Fragment {
    origins: PacketOrigins,
    timestamp: u32,
    next_sequence: u16,
    bytes: BytesMut,
    kind: FragmentKind,
}

enum FragmentKind {
    Mpa {
        length: Option<usize>,
    },
    Ac3 {
        first: Ac3FrameType,
        first_bytes: usize,
        nf: u8,
        received: u8,
    },
}

pub(crate) struct AudioSequencer {
    spec: AudioSpec,
    fragment: Option<Fragment>,
    ready: Vec<RtpBufferItem>,
}

impl AudioSequencer {
    // One gap expiry can release many small compressed aggregates. Bound the
    // expanded per-frame metadata independently of the RTP reorder byte limit.
    const MAX_READY_FRAMES: usize = 1024;

    pub(crate) fn new(spec: AudioSpec) -> Self {
        Self {
            spec,
            fragment: None,
            ready: Vec::new(),
        }
    }

    fn mismatch(&self, header: &RtpHeader) -> RtpError {
        ReassemblyError::FragmentMismatch {
            codec: self.spec.format.name(),
            sequence: header.sequence_number,
        }
        .into()
    }

    fn append(&mut self, header: &RtpHeader, data: &Bytes) -> RtpResult<Fragment> {
        let mut part = self.fragment.take().ok_or_else(|| self.mismatch(header))?;
        if part.timestamp != header.timestamp {
            return Err(self.mismatch(header));
        }
        if part.next_sequence != header.sequence_number {
            return Err(ReassemblyError::SequenceGap {
                expected: part.next_sequence,
                received: header.sequence_number,
            }
            .into());
        }
        let bytes = part.bytes.len() + data.len();
        self.check_size(bytes)?;
        part.origins.append(&header.origins);
        part.bytes.extend_from_slice(data);
        part.next_sequence = header.sequence_number.wrapping_add(1);
        Ok(part)
    }

    fn check_size(&self, bytes: usize) -> RtpResult<()> {
        let limit = self.spec.format.max_frame_bytes();
        if bytes > limit {
            return Err(ReassemblyError::ByteLimit { bytes, limit }.into());
        }
        Ok(())
    }

    fn mpa(&mut self, header: &RtpHeader, payload: MpaPayload) -> RtpResult<()> {
        // MPA has no final-fragment flag. Read the four-byte MPEG header
        // once the prefix is present, then wait for exactly its declared size.
        let offset = usize::from(payload.frag_offset);
        let (data, length, origins) = if offset == 0 {
            self.fragment = None;
            (payload.data, None, header.origins.clone())
        } else {
            let part = self.append(header, &payload.data)?;
            let FragmentKind::Mpa { length } = part.kind else {
                return Err(self.mismatch(header));
            };
            let expected = part.bytes.len() - payload.data.len();
            if offset != expected {
                return Err(RtpError::payload_field(
                    "mpa.frag_offset",
                    offset,
                    expected,
                    expected,
                ));
            }
            (part.bytes.freeze(), length, part.origins)
        };
        let length = if length.is_none() && data.len() >= Mp3Header::LEN {
            let (hdr, _) =
                Mp3Header::decode_prefix(data.clone()).ctx(RtpError::InbandAudioFrame, |e| {
                    frame!("rtp.mpa_header", sequence = header.sequence_number)
                        .with_reason(e.diagnostic())
                })?;
            if hdr.version == MpegVersion::Mpeg25 {
                return Err(RtpError::UnsupportedMpaVersion);
            }
            Some(hdr.frame_len())
        } else {
            length
        };
        if length.is_none_or(|len| data.len() < len) {
            self.check_size(data.len())?;
            // Copy the first fragment out of the transport's backing buffer.
            let bytes = if offset == 0 {
                BytesMut::from(data.as_ref())
            } else {
                BytesMut::from(data)
            };
            self.fragment = Some(Fragment {
                origins,
                timestamp: header.timestamp,
                next_sequence: header.sequence_number.wrapping_add(1),
                bytes,
                kind: FragmentKind::Mpa { length },
            });
            return Ok(());
        }
        self.complete(header, data, (offset != 0).then_some(1), &origins)
    }

    fn ac3(&mut self, header: &RtpHeader, payload: Ac3Payload) -> RtpResult<()> {
        let Ac3Payload { ft, nf, data } = payload;
        match ft {
            Ac3FrameType::Complete => {
                self.fragment = None;
                if !header.marker {
                    return Err(self.mismatch(header));
                }
                self.complete(header, data, Some(nf), &header.origins)
            }
            Ac3FrameType::InitialWithFiveEighths | Ac3FrameType::InitialShort => {
                if header.marker {
                    return Err(self.mismatch(header));
                }
                self.check_size(data.len())?;
                self.fragment = Some(Fragment {
                    origins: header.origins.clone(),
                    timestamp: header.timestamp,
                    next_sequence: header.sequence_number.wrapping_add(1),
                    kind: FragmentKind::Ac3 {
                        first: ft,
                        first_bytes: data.len(),
                        nf,
                        received: 1,
                    },
                    bytes: BytesMut::from(data.as_ref()),
                });
                Ok(())
            }
            Ac3FrameType::Continuation => {
                let mut part = self.append(header, &data)?;
                let FragmentKind::Ac3 {
                    first,
                    first_bytes,
                    nf: expected,
                    received,
                } = &mut part.kind
                else {
                    return Err(self.mismatch(header));
                };
                if nf != *expected {
                    return Err(RtpError::payload_field(
                        "ac3.nf",
                        nf,
                        (*expected).into(),
                        (*expected).into(),
                    ));
                }
                *received += 1;
                if header.marker != (*received == nf) {
                    return Err(self.mismatch(header));
                }
                if !header.marker {
                    self.fragment = Some(part);
                    return Ok(());
                }
                if Ac3FrameType::initial(part.bytes.len(), *first_bytes) != *first {
                    return Err(self.mismatch(header));
                }
                self.complete(header, part.bytes.freeze(), Some(1), &part.origins)
            }
        }
    }

    fn complete(
        &mut self,
        header: &RtpHeader,
        mut data: Bytes,
        count: Option<u8>,
        origins: &PacketOrigins,
    ) -> RtpResult<()> {
        let mut index = 0usize;
        let mut samples = 0u64;
        let mut rate = None;
        let max = usize::from(count.unwrap_or(u8::MAX));
        while !data.is_empty() {
            if self.ready.len() >= Self::MAX_READY_FRAMES {
                return Err(RtpError::AudioFrameLimit {
                    limit: Self::MAX_READY_FRAMES,
                });
            }
            if index >= max {
                return Err(RtpError::payload_field("audio.frames", index + 1, 1, max));
            }
            let (config, count, rest) = AudioConfig::from_inband_prefix(
                self.spec.codec(),
                data.clone(),
            )
            .ctx(RtpError::InbandAudioFrame, |e| {
                frame!(
                    "rtp.audio_frame",
                    codec = self.spec.format.name(),
                    sequence = header.sequence_number,
                    frame_index = index,
                    bytes = data.len()
                )
                .with_reason(e.diagnostic())
            })?;
            let format = self.spec.validate(&config)?;
            let sample_rate = u64::from(format.sample_rate.as_hz());
            let initial = *rate.get_or_insert(sample_rate);
            if sample_rate != initial {
                return Err(RtpError::AudioFormatMismatch {
                    codec: self.spec.format.name(),
                });
            }
            let ticks = (samples * self.spec.clock_rate + sample_rate / 2) / sample_rate;
            samples += u64::from(count);
            self.ready
                .push(RtpBufferItem::Audio(RtpBufferAudioItem::Inband {
                    config,
                    format,
                    sequence_number: header.sequence_number,
                    origins: origins.clone(),
                    packet_timestamp: header.timestamp,
                    timestamp: header.timestamp.wrapping_add(ticks as u32),
                    payload: data.slice(..data.len() - rest.len()),
                }));
            data = rest;
            index += 1;
        }
        if count.is_some() && index != max {
            return Err(RtpError::payload_field("audio.frames", index, max, max));
        }
        Ok(())
    }
}

impl RtpBufferedSequencer for AudioSequencer {
    fn account_non_media(&mut self, _ssrc: u32, sequence: u16) {
        if let Some(part) = self.fragment.as_mut()
            && part.next_sequence == sequence
        {
            part.next_sequence = sequence.wrapping_add(1);
        }
    }

    fn enqueue(&mut self, packet: RtpTrivialPacket) -> RtpResult<()> {
        let before = self.ready.len();
        let result = if packet.payload.len() > u16::MAX as usize {
            Err(RtpError::PayloadTooLarge(packet.payload.len()))
        } else {
            match self.spec.format {
                FramedAudio::Mpa => MpaPayload::decode_exact(packet.payload)
                    .and_then(|p| self.mpa(&packet.header, p)),
                FramedAudio::Ac3 => Ac3Payload::decode_exact(packet.payload)
                    .and_then(|p| self.ac3(&packet.header, p)),
            }
        };
        if result.is_err() {
            self.fragment = None;
            self.ready.truncate(before);
        }
        result
    }

    fn try_dump(&mut self) -> Vec<RtpBufferItem> {
        std::mem::take(&mut self.ready)
    }
}
