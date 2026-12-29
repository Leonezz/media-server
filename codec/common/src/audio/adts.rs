//! ADTS audio configuration shared by readers of delimited AAC frames.
//! Only the codec knows whether a frame declares, inherits or still lacks
//! a program. Packet timestamps and transport discontinuities stay upstream.

use std::fmt;

use bytes::Bytes;
use codec_aac::{
    adts::{AdtsFrame, AdtsHeader},
    mpeg4_configuration::audio_specific_config::AudioSpecificConfig,
};

use super::{AudioConfig, AudioFormat, COMMON_AUDIO_TIMESCALE};
use crate::errors::CodecCommonResult;

/// Exact duration in [`COMMON_AUDIO_TIMESCALE`] ticks. ADTS always has an
/// indexed rate and carries between one and four 1024-sample blocks.
pub fn adts_frame_ticks(header: AdtsHeader) -> u64 {
    u64::from(header.samples_per_frame())
        * u64::from(COMMON_AUDIO_TIMESCALE / header.sampling_frequency_index.hz())
}

/// The active ADTS configuration for a single continuous elementary stream.
/// An empty state waits for a usable header or a leading program declaration.
#[derive(Clone, Default)]
pub struct AdtsStream {
    active: Option<Active>,
}

#[derive(Clone)]
struct Active {
    header: AdtsHeader,
    bytes: Bytes,
    format: AudioFormat,
    pending: Option<Box<AudioSpecificConfig>>,
}

impl fmt::Debug for AdtsStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdtsStream")
            .field("format", &self.active.as_ref().map(|a| a.format))
            .finish()
    }
}

/// Configuration and format for one output block. A new configuration is
/// returned only with the first block using it.
pub struct AdtsBlockFormat {
    pub format: AudioFormat,
    pub change: Option<AudioConfig>,
}

impl AdtsStream {
    /// Loss breaks the evidence for an inherited program. An indexed
    /// configuration is self-contained in each header and may still be
    /// compared with the last declaration to avoid redundant changes.
    pub fn invalidate_program(&mut self) {
        if self
            .active
            .as_ref()
            .is_some_and(|a| a.header.channel_configuration == 0)
        {
            self.active = None;
        }
    }

    /// Observe every complete frame, including those before the playback
    /// origin. On invalid input the previous state is unchanged.
    pub fn observe(&mut self, frame: &AdtsFrame, bytes: &[u8]) -> CodecCommonResult<()> {
        let header = frame.header;
        let same = self
            .active
            .as_ref()
            .filter(|a| a.header.same_audio_config(header));
        if same.is_some() && header.channel_configuration != 0 {
            return Ok(());
        }
        let Some(bytes) = frame.audio_specific_config(bytes)? else {
            // ISO/IEC 14496-3 §1.A.4.3. With channel_configuration == 0
            // output must wait for the first PCE of this configuration.
            if same.is_none() {
                self.active = None;
            }
            return Ok(());
        };
        if same.is_some_and(|a| a.bytes.as_ref() == bytes.as_slice()) {
            return Ok(());
        }
        let asc = AudioSpecificConfig::parse(&bytes)?;
        let format = AudioFormat::try_from(&asc)?;
        self.active = Some(Active {
            header,
            bytes: bytes.into(),
            format,
            pending: Some(Box::new(asc)),
        });
        Ok(())
    }

    /// Call only for a block being emitted. A skipped preroll frame can
    /// supply the PCE needed by the first block that reaches the caller.
    pub fn take_block_format(&mut self) -> Option<AdtsBlockFormat> {
        let active = self.active.as_mut()?;
        Some(AdtsBlockFormat {
            format: active.format,
            change: active.pending.take().map(AudioConfig::AAC),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::ChannelLayout;

    // MPEG-4 SSR at 48 kHz, mono SCE announced only by a leading PCE.
    const PROGRAM: &[u8] = &[
        0xff, 0xf1, 0x8c, 0, 2, 0x5f, 0xfc, 0xa1, 0x18, 0x80, 0, 0, 0, 0, 1, 0x68, 0x20, 7,
    ];
    const NEXT: &[u8] = &[0xff, 0xf1, 0x8c, 0, 1, 0x7f, 0xfc, 1, 0x68, 0x20, 7];

    fn observe(stream: &mut AdtsStream, bytes: &[u8]) -> CodecCommonResult<()> {
        stream.observe(&AdtsFrame::parse(bytes)?, bytes)
    }

    #[test]
    fn adts_waits_for_the_program_and_emits_its_config_after_preroll() {
        let mut stream = AdtsStream::default();
        observe(&mut stream, NEXT).unwrap();
        assert!(stream.take_block_format().is_none());
        observe(&mut stream, PROGRAM).unwrap();
        observe(&mut stream, NEXT).unwrap();
        let first = stream.take_block_format().unwrap();
        assert_eq!(first.format.channels, ChannelLayout::Mono);
        assert_eq!(first.change.unwrap().audio_format().unwrap(), first.format);
        let mut padded = PROGRAM.to_vec();
        padded[12] = 0x3f;
        for bytes in [&padded[..], NEXT] {
            observe(&mut stream, bytes).unwrap();
            let next = stream.take_block_format().unwrap();
            assert!(next.change.is_none());
            assert_eq!(next.format, first.format);
        }
    }

    #[test]
    fn adts_invalid_programs_leave_the_previous_state_uncommitted() {
        let mut stream = AdtsStream::default();
        observe(&mut stream, PROGRAM).unwrap();
        let mut mismatch = PROGRAM.to_vec();
        mismatch[2] = 0x90; // Header says 44.1 kHz while PCE still says 48 kHz.
        assert!(observe(&mut stream, &mismatch).is_err());
        let mut only = PROGRAM[..14].to_vec();
        only[4] = 1;
        only[5] = 0xdf;
        assert!(observe(&mut stream, &only).is_err());
        let mut missing_end = PROGRAM[..15].to_vec();
        missing_end[4] = 1;
        missing_end[5] = 0xff;
        missing_end[6] = 0xfd;
        assert!(observe(&mut stream, &missing_end).is_err());
        observe(&mut stream, NEXT).unwrap();
        let kept = stream.take_block_format().unwrap();
        assert!(kept.change.is_some());
        assert_eq!(kept.format.channels, ChannelLayout::Mono);
        assert_eq!(kept.format.sample_rate.as_hz(), 48_000);
    }

    #[test]
    fn adts_never_inherits_a_program_across_a_header_change() {
        for (offset, byte) in [(1, 0xf9), (2, 0x4c), (2, 0x90), (3, 0x80)] {
            let mut stream = AdtsStream::default();
            observe(&mut stream, PROGRAM).unwrap();
            let mut other = NEXT.to_vec();
            other[offset] = byte;
            observe(&mut stream, &other).unwrap();
            if offset == 3 {
                let stereo = stream.take_block_format().unwrap();
                assert_eq!(stereo.format.channels, ChannelLayout::Stereo);
                assert!(stereo.change.is_some());
            } else {
                assert!(stream.take_block_format().is_none());
            }
            observe(&mut stream, NEXT).unwrap();
            assert!(stream.take_block_format().is_none());
        }
    }

    #[test]
    fn adts_gap_expires_an_inherited_program_but_not_an_indexed_declaration() {
        let mut stream = AdtsStream::default();
        observe(&mut stream, PROGRAM).unwrap();
        stream.invalidate_program();
        observe(&mut stream, NEXT).unwrap();
        assert!(stream.take_block_format().is_none());

        let indexed = [0xff, 0xf1, 0x50, 0x80, 1, 0x1f, 0xfc, 0x21];
        observe(&mut stream, &indexed).unwrap();
        assert!(stream.take_block_format().unwrap().change.is_some());
        stream.invalidate_program();
        observe(&mut stream, &indexed).unwrap();
        let next = stream.take_block_format().unwrap();
        assert!(next.change.is_none());
        assert_eq!(next.format.channels, ChannelLayout::Stereo);
    }

    #[test]
    fn adts_clock_exactly_represents_all_rates_and_block_counts() {
        for index in 0..=12 {
            for extra in 0..4 {
                let mut bytes = NEXT.to_vec();
                bytes[2] = index << 2;
                bytes[6] |= extra;
                let header = AdtsFrame::parse(&bytes).unwrap().header;
                let rate = u64::from(header.sampling_frequency_index.hz());
                assert_eq!(
                    adts_frame_ticks(header) * rate,
                    u64::from(COMMON_AUDIO_TIMESCALE) * 1024 * (1 + u64::from(extra))
                );
            }
        }
    }
}
