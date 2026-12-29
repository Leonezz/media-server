use codec_aac::{
    adts::{AdtsFrame, AdtsHeader},
    errors::AACCodecError,
    mpeg4_configuration::audio_specific_config::AudioSpecificConfig,
};
use codec_common::audio::AudioConfig;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    AnalysisSession, FrameId,
    errors::{AnalyzerError, AnalyzerResult},
    index::BuiltinSession,
    ingest::IngestDraft,
    source::ByteSource,
};

/// Identity of a usable in-band configuration. Equal PCEs reuse the
/// declaration already stored in the sparse program index.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Configuration {
    Indexed([u8; 2]),
    Program(FrameId),
}

/// A single-block stream with a fixed indexed layout needs no extra storage.
#[derive(Clone, Debug, Default)]
pub(crate) struct Index {
    programs: imbl::OrdMap<FrameId, Option<AudioConfig>>,
    changes: imbl::OrdSet<FrameId>,
    additional_blocks: imbl::OrdMap<FrameId, u64>,
}

impl Index {
    pub(crate) fn program(&self, id: FrameId) -> Option<&AudioConfig> {
        self.programs.get_prev(&id)?.1.as_ref()
    }

    fn configuration(&self, id: FrameId, header: AdtsHeader) -> Option<Configuration> {
        if let Some(bytes) = header.audio_specific_config() {
            return Some(Configuration::Indexed(bytes));
        }
        let (&first, program) = self.programs.get_prev(&id)?;
        program.as_ref().map(|_| Configuration::Program(first))
    }

    fn extra_before(&self, id: FrameId) -> u64 {
        self.additional_blocks
            .get_prev(&id)
            .map_or(0, |(_, count)| *count)
    }

    fn observe(
        &mut self,
        id: FrameId,
        header: Option<AdtsHeader>,
        bytes: &[u8],
        previous: Option<AdtsHeader>,
        frame: Option<&AdtsFrame>,
    ) -> Result<(), AACCodecError> {
        let Some(h) = header else {
            self.end_program(id);
            return Ok(());
        };
        let extra = h.number_of_raw_data_blocks_in_frame;
        if extra > 0
            && let Some(next) = id.0.checked_add(1)
        {
            self.additional_blocks
                .insert(FrameId(next), self.extra_before(id) + u64::from(extra));
        }
        let Some(frame) = frame.filter(|_| h.channel_configuration == 0) else {
            self.end_program(id);
            return Ok(());
        };
        let bytes = frame.audio_specific_config(bytes)?;
        if let Some(bytes) = bytes {
            let asc = AudioSpecificConfig::parse(&bytes)?;
            let config = AudioConfig::AAC(Box::new(asc));
            if !self
                .program(id)
                .is_some_and(|old| old.same_decoder_config(&config))
            {
                self.programs.insert(id, Some(config));
            }
        } else if !previous.is_some_and(|p| p.same_audio_config(h)) {
            self.end_program(id);
        }
        Ok(())
    }

    fn end_program(&mut self, id: FrameId) {
        if self.program(id).is_some() {
            self.programs.insert(id, None);
        }
    }
}

/// True only at a transition between two known decoder configurations.
/// A damaged predecessor cannot establish a clean prediction boundary.
pub fn starts_configuration(session: &AnalysisSession, id: FrameId) -> bool {
    session.format == crate::formats::ADTS
        && session
            .builtin()
            .is_some_and(|s| s.container_configs.adts.changes.contains(&id))
}

/// Ordinal of the first coded block, including earlier multi-block records.
/// The elementary reader produces exactly one track and one frame per record.
pub fn raw_block_index(session: &AnalysisSession, id: FrameId) -> Option<u64> {
    if session.format != crate::formats::ADTS {
        return None;
    }
    let index = &session.builtin()?.container_configs.adts;
    Some(u64::from(session.frame(id)?.id.0) + index.extra_before(id))
}

/// Ingest raw ISO/IEC 13818-7 AAC ADTS frames (`0xFFF` syncword).
pub fn ingest_aac_adts(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    ingest_aac_adts_observed(source, &mut ())
}

pub(super) fn ingest_aac_adts_observed(
    source: &ByteSource,
    observer: &mut dyn crate::IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    let first = match AdtsHeader::parse(bytes) {
        Ok(header) => Some(header),
        // A recognizable syncword followed by a short header is inspectable
        // even when there is not yet enough information to label the track.
        Err(AACCodecError::Wire(WireCodecError::UnexpectedEof { .. })) if bytes.len() >= 2 => None,
        Err(err) => {
            return Err(err).ctx(AnalyzerError::RecordingHeader, |error| {
                frame!(
                    "analyzer.adts_header",
                    format = "AAC ADTS",
                    offset = 0usize,
                    bytes = bytes.len()
                )
                .with_reason(error.diagnostic())
            });
        }
    };
    let sample_rate = first.map(|h| h.sampling_frequency_index.hz());
    let channels = first.and_then(AdtsHeader::channels);
    let label = match (sample_rate, channels) {
        (Some(rate), Some(count)) => format!("AAC ADTS ({rate}Hz, {count}ch)"),
        (Some(rate), None) => format!("AAC ADTS ({rate}Hz)"),
        _ => "AAC ADTS".to_owned(),
    };
    let mut stream = super::audio::Elementary::new(
        crate::codecs::AAC,
        &crate::audio::ADTS,
        crate::formats::ADTS,
        label,
        sample_rate,
        channels,
    );
    let mut previous = None;
    let mut previous_config = None;
    let mut offset = 0;
    while offset < bytes.len() {
        observer.checkpoint(crate::IndexPhase::Reading {
            offset,
            bytes: bytes.len(),
        })?;
        let remaining = &bytes[offset..];
        let parsed = AdtsFrame::parse(remaining);
        // A damaged CRC table or short payload need not discard a readable
        // header. Keep the declared boundary so later frames remain reachable.
        let header = match &parsed {
            Ok(frame) => Some(frame.header),
            Err(_) => AdtsHeader::parse(remaining).ok(),
        };
        let len = header
            .filter(|h| h.aac_frame_length >= AdtsHeader::LEN)
            .map_or(remaining.len(), |h| h.aac_frame_length.min(remaining.len()));
        let end = offset + len;
        let payload_start = offset + header.map_or(len, |h| h.payload_offset().min(len));
        let index = stream.len();
        let id = FrameId(
            u32::try_from(index)
                .map_err(|_| AnalyzerError::InvalidRange("Too many ADTS records".into()))?,
        );
        let adts = &mut stream.draft.container_configs.adts;
        let observation = adts.observe(
            id,
            header,
            &bytes[offset..end],
            previous,
            parsed.as_ref().ok(),
        );
        if observation.is_err() {
            adts.end_program(id);
        }
        previous = header;
        if index == 0
            && let Some(AudioConfig::AAC(asc)) = adts.program(id)
        {
            let track = &mut stream.draft.tracks[0];
            track.channels = asc.core_channels().map(u16::from);
            if let (Some(rate), Some(count)) = (track.sample_rate, track.channels) {
                track.label = format!("AAC ADTS ({rate}Hz, {count}ch)");
            }
        }
        let error = parsed.as_ref().err().or_else(|| observation.as_ref().err());
        let current = header
            .filter(|_| error.is_none() && payload_start < end)
            .and_then(|h| adts.configuration(id, h));
        if let (Some(old), Some(new)) = (previous_config, current)
            && old != new
        {
            adts.changes.insert(id);
        }
        previous_config = current;
        let summary = match error {
            None => format!("AAC ADTS #{} ({len}B)", index),
            Some(err) => format!(
                "AAC ADTS #{} · {} at byte {offset}",
                index,
                err.diagnostic_or("aac.frame").code()
            ),
        };

        stream.push(super::audio::ElementaryFrame {
            range: offset..end,
            payload_start,
            clock: header.map(|h| (h.sampling_frequency_index.hz(), h.samples_per_frame())),
            damaged: error.is_some(),
            summary,
        })?;
        offset = end;
    }

    Ok(stream.draft)
}

#[cfg(test)]
mod tests {
    use tokio_util::bytes::Bytes;

    use super::*;
    use crate::{PacketId, SubUnitId};

    const SINGLE: [u8; 9] = [0xff, 0xf1, 0x4c, 0x80, 1, 0x3f, 0xfc, 0xaa, 0xbb];
    const PROTECTED: [u8; 17] = [
        0xff, 0xf0, 0x4c, 0x80, 2, 0x3f, 0xfd, 0, 3, 0, 1, 0xe0, 0, 2, 0xe0, 0, 3,
    ];

    fn ingest(parts: &[&[u8]]) -> IngestDraft {
        let source = ByteSource::from_bytes("test.aac", Bytes::from(parts.concat()));
        ingest_aac_adts(&source).unwrap()
    }

    #[test]
    fn all_adts_anchors_inspect_the_same_frame_once() {
        use crate::{EntityAnchor, inspect_lineage_node};
        let source = ByteSource::from_bytes("two.aac", Bytes::from([SINGLE, SINGLE].concat()));
        let session = crate::Inputs::from_source(source, crate::formats::ADTS).unwrap();
        for anchor in [
            EntityAnchor::Frame(FrameId(1)),
            EntityAnchor::Packet(PacketId(1)),
            EntityAnchor::SubUnit(SubUnitId(1)),
        ] {
            let stack = session.resolve_lineage(anchor);
            assert_eq!(stack.slots.len(), 1);
            let node = stack.active_node().unwrap();
            assert_eq!(node.byte_range, 9..18);
            let view = inspect_lineage_node(&session, node).unwrap();
            assert_eq!(view.target, crate::targets::AAC_ADTS_FRAME);
            assert_eq!(
                view.tree
                    .find_by_path("raw_data_block")
                    .unwrap()
                    .span
                    .byte_range(),
                7..9
            );
        }
    }

    #[test]
    fn indexes_complete_frames_and_keeps_short_tails_inspectable() {
        let draft = ingest(&[&PROTECTED, &SINGLE, &PROTECTED[..4]]);
        assert_eq!(draft.frames.len(), 3);
        assert_eq!(draft.frames[0].payload_range, 11..17);
        assert!(!draft.frames[0].is_corrupted);
        assert_eq!(draft.frames[1].payload_range, 24..26);
        assert_eq!(draft.packets[1].arrival_us, 42_666);
        assert_eq!(draft.frames[2].byte_range, 26..30);
        assert!(draft.frames[2].is_corrupted && draft.frames[2].payload_range.is_empty());
        for i in 0..3 {
            assert_eq!(
                draft.packets[i].inspect_target,
                crate::targets::AAC_ADTS_FRAME
            );
            assert_eq!(
                draft.sub_units[i].inspect_target,
                crate::targets::AAC_ADTS_FRAME
            );
            assert_eq!(draft.sub_units[i].byte_range, draft.frames[i].byte_range);
        }
        for len in 2..PROTECTED.len() {
            let short = ingest(&[&PROTECTED[..len]]);
            assert!(short.frames[0].is_corrupted);
            assert_eq!(short.frames[0].byte_range, 0..len);
            assert_eq!(short.frames[0].payload_range, 11.min(len)..len);
        }
    }

    #[test]
    fn malformed_length_and_position_table_do_not_consume_another_frame() {
        let mut bad = PROTECTED;
        bad[8] = 2;
        let mut no_body = SINGLE;
        no_body[4] = 0;
        no_body[5] = 0xff; // frame length = 7
        let draft = ingest(&[&bad, &no_body[..7], &SINGLE]);
        assert_eq!(draft.frames.len(), 3);
        assert!(draft.frames[0].is_corrupted && draft.frames[1].is_corrupted);
        assert!(!draft.frames[2].is_corrupted);
        assert_eq!(draft.frames[2].payload_range, 31..33);
        assert!(draft.container_configs.adts.changes.is_empty());
        // A damaged LC header followed by Main does not prove a fresh run.
        let mut main = SINGLE;
        main[2] = 0x0c;
        assert!(
            ingest(&[&bad, &main])
                .container_configs
                .adts
                .changes
                .is_empty()
        );
    }

    #[test]
    fn a_program_cannot_read_the_crc_or_next_block_as_part_of_its_declaration() {
        // The first block holds just ID_PCE and a few more bits. Its CRC
        // and the second block would complete a plausible mono program.
        let protected = [
            0xff, 0xf0, 0x8c, 0, 3, 0x1f, 0xfd, 0, 3, 0, 0, 0xa1, 0x18, 0x80, 0, 0, 0, 0, 1, 0x68,
            0x20, 7, 0, 0,
        ];
        let next = [0xff, 0xf1, 0x8c, 0, 1, 0x7f, 0xfc, 1, 0x68, 0x20, 7];
        let draft = ingest(&[&protected, &next]);
        assert!(draft.frames[0].is_corrupted);
        assert!(!draft.frames[1].is_corrupted);
        assert_eq!(draft.frames[1].payload_range, 31..35);
        assert_eq!(draft.tracks[0].channels, None);
        for id in [FrameId(0), FrameId(1)] {
            assert!(draft.container_configs.adts.program(id).is_none());
        }
    }

    #[test]
    fn an_in_band_program_cannot_cross_an_mpeg_version_change() {
        // MPEG-4 SSR, channel index 0. The program announces a mono
        // mixdown element, which is forbidden in MPEG-2 SSR.
        let program = [
            0xff, 0xf1, 0x8c, 0, 2, 0x5f, 0xfc, 0xa1, 0x18, 0x80, 0x00, 0x20, 0x00, 0x00, 0x01,
            0x68, 0x20, 0x07,
        ];
        let next = [0xff, 0xf1, 0x8c, 0, 1, 0x7f, 0xfc, 0x01, 0x68, 0x20, 0x07];
        let mut other = next;
        other[1] = 0xf9;
        let draft = ingest(&[&program, &next, &other, &next, &program]);
        let adts = &draft.container_configs.adts;
        assert!(draft.frames.iter().all(|frame| !frame.is_corrupted));
        assert!(adts.program(FrameId(0)).is_some());
        assert!(adts.program(FrameId(1)).is_some());
        assert!(adts.program(FrameId(2)).is_none());
        assert!(adts.program(FrameId(3)).is_none());
        assert!(adts.program(FrameId(4)).is_some());
    }

    #[test]
    fn respects_channel_configuration_and_sample_clock_changes() {
        let mut pce = SINGLE;
        pce[3] = 0;
        assert_eq!(ingest(&[&pce]).tracks[0].channels, None);
        let mut eight_channels = SINGLE;
        eight_channels[2] |= 1;
        eight_channels[3] = 0xc0;
        assert_eq!(ingest(&[&eight_channels]).tracks[0].channels, Some(8));
        let mut at_32k = SINGLE;
        at_32k[2] = 0x54;
        let native = ingest(&[&SINGLE, &SINGLE]);
        assert_eq!(native.tracks[0].timescale, 48_000);
        assert_eq!(native.frame_times[&FrameId(1)].ticks, 1024);

        let mut at_44k = SINGLE;
        at_44k[2] = 0x50;
        let draft = ingest(&[&SINGLE, &SINGLE, &at_32k, &at_44k, &SINGLE]);
        let changes = &draft.container_configs.adts.changes;
        assert_eq!(
            changes.iter().copied().collect::<Vec<_>>(),
            [FrameId(2), FrameId(3), FrameId(4)]
        );
        let timescale = draft.tracks[0].timescale;
        assert_eq!(timescale, 28_224_000);
        assert_eq!(draft.tracks[0].sample_rate, Some(48_000));
        let mut ticks = 0;
        for (i, rate) in [48_000, 48_000, 32_000, 44_100, 48_000]
            .into_iter()
            .enumerate()
        {
            let time = draft.frame_times[&FrameId(i as u32)];
            assert_eq!(time.domain, crate::ClockDomain::MediaPts { timescale });
            assert_eq!(time.denominator, timescale);
            assert_eq!(time.ticks, ticks);
            assert_eq!(time.elapsed_ticks, i128::from(ticks));
            assert_eq!(time.micros(), draft.packets[i].arrival_us);
            ticks += 1024 * u64::from(timescale / rate);
        }
        assert_eq!(draft.packets[1].arrival_us, 21_333);
        assert_eq!(draft.packets[3].arrival_us, 74_666);
    }
}
