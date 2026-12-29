//! AAC uses the sample-bound ASC, a negotiated configuration or the selected ADTS header.
mod history;
mod probe;

use history::{prime, prime_syntax};

use std::sync::Arc;

use analyzer_core::{AnalysisSession, FrameId, FrameKind, InspectView, MediaFrame, SubUnit};
use analyzer_inputs::{codecs::AAC_ID, units};
use analyzer_playback::{AudioPurpose, FrameError};
use codec_aac::{
    adts::AdtsFrame,
    decode::{Decoder, RawInspector, SbrStartup},
    mpeg4_configuration::audio_specific_config::AudioSpecificConfig,
    raw_data_block::AacCoreConfig,
};
use tokio_util::bytes::Bytes;
use wire_codec::InspectFocus;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::audio::{self, Access, MAX_PACKET_BYTES, Position};
use crate::{AudioDecoder, DecodeError, DecodeResult, DecodedAudioChunk, errors::AudioIssue};

/// A contiguous run keeps the decoder's overlap buffer. A seek replays a bounded
/// prefix on the same track so the selected frame has its preceding window.
#[derive(Default)]
pub struct AacDecoder {
    active: Option<Box<Stream>>,
}

struct Stream {
    at: Position,
    config: Bytes,
    decoder: Decoder,
}

fn is_adts(session: &AnalysisSession, frame: &MediaFrame) -> bool {
    frame.sub_units.iter().any(|&id| {
        session
            .sub_unit(id)
            .is_some_and(|unit| unit.kind == units::AAC_ADTS_FRAME)
    })
}

fn config(session: &AnalysisSession, frame: &MediaFrame) -> Result<Bytes, AudioIssue> {
    if frame.kind != FrameKind::Audio || frame.codec != analyzer_inputs::codecs::AAC {
        return Err(AudioIssue::Unsupported("Expected an AAC audio frame"));
    }
    let damaged = frame.is_corrupted || frame.payload_range.is_empty();
    if !is_adts(session, frame) {
        if damaged {
            return Err(AudioIssue::Damaged);
        }
        // A track's latest decoder_config may belong to a later part of the recording.
        let header = session
            .sample_binding(frame)
            .configuration
            .and_then(|id| session.frame(id))
            .ok_or(AudioIssue::MissingHeader)?;
        if header.codec != analyzer_inputs::codecs::AAC {
            return Err(AudioIssue::InvalidHeader(header.id.0));
        }
        let context = || {
            frame!(
                "aac.header",
                header_id = header.id.0,
                offset = header.payload_range.start,
                bytes = header.payload_range.len()
            )
        };
        if header.payload_range.is_empty()
            && !header.is_corrupted
            && let Some(codec_common::audio::AudioConfig::AAC(asc)) =
                analyzer_inputs::effective_audio_config(session, frame.id)
        {
            return asc.to_bytes().ctx(AudioIssue::AacHeader, |error| {
                context().with_reason(error.diagnostic())
            });
        }
        let bytes = session
            .source
            .slice_bytes(header.payload_range.clone())
            .ctx(AudioIssue::Data, |error| {
                context().with_reason(error.diagnostic())
            })?;
        if header.is_corrupted || bytes.len() < 2 {
            // Recover the indexer's cause without storing it for every frame.
            // A successful parse cannot clear an independent damage marker.
            AudioSpecificConfig::parse(&bytes).ctx(AudioIssue::AacHeader, |error| {
                context().with_reason(error.diagnostic())
            })?;
            return Err(AudioIssue::InvalidHeader(header.id.0));
        }
        Ok(bytes)
    } else {
        // A readable fixed header can still precede a truncated payload or bad CRC table.
        let bytes = session.source.slice(frame.byte_range.clone())?;
        let header = AdtsFrame::parse(bytes)
            .ctx(AudioIssue::Adts, |error| {
                frame!(
                    "aac.adts",
                    offset = frame.byte_range.start,
                    bytes = bytes.len()
                )
                .with_reason(error.diagnostic())
            })?
            .header;
        if damaged {
            return Err(AudioIssue::Damaged);
        }
        if header.aac_frame_length != bytes.len()
            || frame.payload_range.start != frame.byte_range.start + header.payload_offset()
            || frame.payload_range.end != frame.byte_range.end
        {
            return Err(AudioIssue::AdtsRange);
        }
        if let Some(asc) = header.audio_specific_config() {
            return Ok(Bytes::copy_from_slice(&asc));
        }
        if let Some(codec_common::audio::AudioConfig::AAC(asc)) =
            analyzer_inputs::effective_audio_config(session, frame.id)
        {
            return asc.to_bytes().diagnose(AudioIssue::AacHeader);
        }
        Err(AudioIssue::MissingHeader)
    }
}

fn checked_config(bytes: &[u8]) -> Result<AacCoreConfig, AudioIssue> {
    let asc = AudioSpecificConfig::parse(bytes).diagnose(AudioIssue::ObjectType)?;
    Ok(AacCoreConfig::try_from(&asc)?)
}

fn open_decoder(config: &[u8]) -> Result<Decoder, AudioIssue> {
    // A capture can start mid-stream without the preceding window shape.
    // Use the sine left half for an unprimed seek, as in FFmpeg. A warm
    // decoder always uses the previous block's signalled right half.
    Ok(Decoder::tracking_windows(checked_config(config)?).with_initial_sine_window())
}

// PNS needs the same noise realization on a seek and during continuous
// decoding. Interleaved video, network packet numbers and config records
// must not enter the ordinal of a coded block.
fn ordinal(session: &AnalysisSession, frame: &MediaFrame) -> u64 {
    if let Some(index) = analyzer_inputs::ingest::adts::raw_block_index(session, frame.id) {
        return index;
    }
    let track = session.track_frames(frame.track_id);
    let index = track.partition_point(|&id| id < frame.id);
    let start = session
        .sample_binding(frame)
        .configuration
        .map_or(0, |configuration| {
            track.partition_point(|&id| id <= configuration)
        });
    index.saturating_sub(start) as u64
}

enum Sample {
    Adts(Bytes),
    Raw(Bytes),
}

impl Sample {
    fn read(access: &Access<'_>) -> Result<Self, AudioIssue> {
        Ok(if is_adts(access.session, access.frame) {
            // The ADTS decoder owns block boundaries and CRC coverage.
            Self::Adts(
                access
                    .session
                    .source
                    .slice_bytes(access.frame.byte_range.clone())?,
            )
        } else {
            Self::Raw(
                access
                    .session
                    .sample_bytes(access.frame, MAX_PACKET_BYTES)?,
            )
        })
    }

    fn pcm(self, decoder: &mut Decoder) -> Result<Vec<f32>, codec_aac::decode::DecodeError> {
        match self {
            Self::Adts(bytes) => decoder.decode_adts_pcm(bytes),
            Self::Raw(bytes) => decoder.decode_pcm(bytes),
        }
    }
}

fn feed(
    decoder: &mut Decoder,
    access: &Access<'_>,
    purpose: AudioPurpose,
) -> Result<DecodedAudioChunk, AudioIssue> {
    let sample = Sample::read(access)?;
    decoder.set_frame_index(ordinal(access.session, access.frame));
    let sample_rate = decoder.sample_rate();
    let channels = decoder.channels();
    let context = |error: &codec_aac::decode::DecodeError| {
        frame!("aac.decode", rate_hz = sample_rate, channels).with_reason(error.diagnostic())
    };
    let (samples, layout, probe) = match (purpose, sample) {
        (AudioPurpose::Analysis, Sample::Raw(payload)) => {
            let bytes = 0..payload.len();
            let decoded = decoder
                .decode(payload)
                .ctx(AudioIssue::AacBackend, context)?;
            let layout = probe::layout(decoder.config(), decoder.channels())?;
            let (samples, probe) = probe::build(
                access,
                decoded,
                &layout,
                decoder.sample_rate(),
                decoder.config(),
                bytes,
            )?;
            (samples, layout, Some(probe))
        }
        (AudioPurpose::Analysis, Sample::Adts(bytes)) => {
            let blocks = decoder
                .decode_adts(bytes)
                .ctx(AudioIssue::AacBackend, context)?;
            let layout = probe::layout(decoder.config(), decoder.channels())?;
            let (samples, probe) = probe::adts(
                access,
                blocks,
                &layout,
                decoder.sample_rate(),
                decoder.config(),
            )?;
            (samples, layout, Some(probe))
        }
        (AudioPurpose::Pcm | AudioPurpose::Verify, sample) => {
            let pcm = match (purpose, sample) {
                (AudioPurpose::Verify, Sample::Raw(bytes)) => decoder.decode_complete_pcm(bytes),
                (_, sample) => sample.pcm(decoder),
            }
            .ctx(AudioIssue::AacBackend, context)?;
            (
                pcm,
                probe::layout(decoder.config(), decoder.channels())?,
                None,
            )
        }
    };
    let probe = probe.map(|mut probe| {
        probe.fields.push((
            "Samples per channel",
            (samples.len() / layout.len()).to_string(),
        ));
        Arc::new(probe)
    });
    Ok(DecodedAudioChunk {
        gaps: Vec::new(),
        sample_rate: decoder.sample_rate(),
        layout,
        samples,
        probe,
    })
}

impl AudioDecoder for AacDecoder {
    fn decode_request(
        &mut self,
        session: &AnalysisSession,
        frame_id: FrameId,
        purpose: analyzer_playback::AudioPurpose,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> DecodeResult<DecodedAudioChunk> {
        let previous = self.active.take();
        if cancelled() {
            return Err(DecodeError::Cancelled);
        }
        let frame = session
            .frame(frame_id)
            .ok_or(DecodeError::FrameNotFound(frame_id.0))?;
        let asc = config(session, frame).map_err(|issue| issue.at(frame, "aac.config"))?;
        let access = Access::new(session, frame, AAC_ID)
            .map_err(|issue| issue.at(frame, "aac.sample"))?
            .in_coded_order();
        let mut stream = match previous.filter(|s| s.config == asc && access.follows(s.at)) {
            Some(stream) => stream,
            None => Box::new(Stream {
                at: access.position,
                decoder: prime(&access, &asc, cancelled)
                    .map_err(|issue| issue.at(frame, "aac.seek"))?,
                config: asc,
            }),
        };
        if cancelled() {
            return Err(DecodeError::Cancelled);
        }
        // A cold join may render the core for listening. Verification must
        // see the missing extension header even on a reused playback cursor.
        stream.decoder = stream.decoder.with_sbr_startup(match purpose {
            AudioPurpose::Verify => SbrStartup::RequireHeader,
            AudioPurpose::Pcm | AudioPurpose::Analysis => SbrStartup::UseCore,
        });
        // A failed decode must never publish the previous output or reuse a
        // partially updated decoder on the next selection.
        let output = feed(&mut stream.decoder, &access, purpose)
            .map_err(|issue| issue.at(frame, "aac.decode"))?;
        if cancelled() {
            return Err(DecodeError::Cancelled);
        }
        stream.at = access.position;
        self.active = Some(stream);
        Ok(output)
    }
}

pub(super) fn inspect_unit(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<InspectView, FrameError> {
    audio::inspect(
        session,
        unit,
        AAC_ID,
        audio::MAX_PACKET_BYTES,
        focus,
        cancelled,
        |access, bytes, stop| {
            let adts = unit.kind == units::AAC_ADTS_FRAME;
            if !adts && unit.kind != units::AAC_RAW_DATA_BLOCK {
                return Err(AudioIssue::InvalidUnit);
            }
            let asc = config(session, access.frame)?;
            // ADTS owns the transport-relative CRC and multi-block boundaries.
            // Raw samples can expose a downmix even without a spatial renderer.
            let (tree, error) = if adts {
                let decoder = open_decoder(&asc)?.with_sbr_startup(SbrStartup::RequireInBand);
                let mut report = decoder.inspect_adts(bytes.clone());
                if matches!(
                    report.parsed,
                    Err(codec_aac::decode::DecodeError::MissingHeader { .. })
                ) {
                    let coded = Access::new(session, access.frame, AAC_ID)?.in_coded_order();
                    report = prime(&coded, &asc, stop)?.inspect_adts(bytes);
                }
                (report.tree, report.parsed.err())
            } else {
                let config = AudioSpecificConfig::parse(&asc).diagnose(AudioIssue::ObjectType)?;
                let reader =
                    RawInspector::try_new(&config)?.with_sbr_startup(SbrStartup::RequireInBand);
                let mut report = reader.inspect(bytes.clone());
                if reader.needs_replay(&report) {
                    let coded = Access::new(session, access.frame, AAC_ID)?.in_coded_order();
                    report = prime_syntax(&coded, &asc, reader, stop)?.inspect(bytes);
                }
                (report.tree, report.parsed.err())
            };
            let issue = error.map(|error| AudioIssue::from(error).inspection_message());
            Ok((tree, issue))
        },
    )
}

#[cfg(test)]
mod tests {
    use analyzer_inputs::demo::{DEMO_AAC_ADTS, build_demo_flv_bytes};
    use analyzer_playback::MAX_ANALYSIS_RECORDS;
    use codec_aac::decode::PredictionSource;

    use super::*;

    fn adts() -> AnalysisSession {
        analyzer_inputs::Inputs::from_bytes("tone.aac", Bytes::from_static(DEMO_AAC_ADTS), None)
            .unwrap()
    }

    fn decode(session: &AnalysisSession, frame: FrameId) -> DecodedAudioChunk {
        AacDecoder::default().decode_audio(session, frame).unwrap()
    }

    #[test]
    fn inventory_agrees_with_the_aac_preview_backend() {
        for (bytes, supported) in [
            (&[0x11, 0x88][..], true),                     // mono
            (&[0x11, 0x90, 0x56, 0xe5, 0], true),          // stereo
            (&[0x11, 0xb0, 0x56, 0xe5, 0], true),          // 5.1
            (&[0x11, 0x94], true),                         // 960 samples
            (&[0x11, 0xb8], true),                         // 7.1 wide
            (&[0x2b, 0x11, 0x88, 0], true),                // explicit HE-AAC
            (&[0xeb, 0x09, 0x88, 0], true),                // explicit HE-AACv2
            (&[0x11, 0xd8], true),                         // 6.1
            (&[0x11, 0xe0], true),                         // 7.1
            (&[0x11, 0xe8], true),                         // 22.2
            (&[0x11, 0xf0], true),                         // 5.1.2
            (&[0xb9, 0x91, 0x00], true),                   // AAC-LD 512
            (&[0xb9, 0x95, 0x00], true),                   // AAC-LD 480
            (&[0xbe, 0x15, 0], true),                      // AAC-LD at 7350 Hz
            (&[0xb8, 0x11, 0], true),                      // AAC-LD at 96 kHz
            (&[0xb9, 0x91, 0x80], false),                  // section data resilience
            (&[0xb9, 0x91, 0x04], false),                  // epConfig 1
            (&[0xf8, 0xe6, 0x40, 0x00], true),             // ELD 512
            (&[0xf8, 0xe6, 0x50, 0x00], true),             // ELD 480
            (&[0xf8, 0xf0, 0x50, 0], true),                // ELD at 16 kHz
            (&[0xf8, 0xf0, 0x41, 0x34, 0, 0], true),       // LD-SBR at 16 kHz
            (&[0xf8, 0xe0, 0x41, 0x34, 0xe0, 0], false),   // no LD-SBR grid for 96 kHz
            (&[0xf8, 0xe6, 0x41, 0x34, 0xe0, 0x00], true), // ELD with LD-SBR
            (
                &[
                    0xf8, 0xec, 0x21, 0xbd, 0x80, 0x9e, 0x48, 0x6f, 0x2e, 0x10, 0, 0,
                ],
                true,
            ), // LD-MPS
            (
                &[
                    0xf8, 0xec, 0x21, 0xbd, 0x80, 0x9e, 0x48, 0x6f, 0x2e, 0x50, 0, 0,
                ],
                false,
            ), // LD-MPS with arbitrary downmix gain
            (&[0x09, 0x90], true),                         // AAC Main
            (&[0x19, 0x90], true),                         // AAC SSR
            (&[0x21, 0x90], true),                         // AAC LTP
        ] {
            let asc = AudioSpecificConfig::parse(bytes).unwrap();
            assert_eq!(
                analyzer_inputs::model::aac_preview_limit(&asc).is_none(),
                supported
            );
            assert_eq!(open_decoder(bytes).is_ok(), supported);
        }
    }

    use codec_aac::decode::OutputProfile::{self, Eld, EldSbr, Ld};

    struct LowDelayStream {
        profile: OutputProfile,
        name: &'static str,
        n: usize,
        count: usize,
        priming: usize,
        session: AnalysisSession,
    }

    // The same 48 kHz synthetic stereo bursts and isolated impulses. AudioToolbox
    // -f mp4f -d aacl@48000#<length> -b 96000 or aace@48000#<length> -b 64000.
    // aace edits skip N/2 + 33 samples. The aacf@48000#<length> -b 64000
    // edits skip N/2 samples, plus one decoder QMF slot in the raw PCM.
    fn low_delay_streams() -> impl Iterator<Item = LowDelayStream> {
        [
            (
                Ld,
                "aac-ld.mp4",
                512,
                48,
                512,
                include_bytes!("../tests/aac-ld.mp4").as_slice(),
            ),
            (
                Ld,
                "aac-ld-480.mp4",
                480,
                51,
                480,
                include_bytes!("../tests/aac-ld-480.mp4").as_slice(),
            ),
            (
                Eld,
                "aac-eld-512.mp4",
                512,
                48,
                289,
                include_bytes!("../tests/aac-eld-512.mp4").as_slice(),
            ),
            (
                Eld,
                "aac-eld-480.mp4",
                480,
                51,
                273,
                include_bytes!("../tests/aac-eld-480.mp4").as_slice(),
            ),
            (
                EldSbr,
                "aac-eld-sbr-512.mp4",
                512,
                49,
                288,
                include_bytes!("../tests/aac-eld-sbr-512.mp4").as_slice(),
            ),
            (
                EldSbr,
                "aac-eld-sbr-480.mp4",
                480,
                52,
                272,
                include_bytes!("../tests/aac-eld-sbr-480.mp4").as_slice(),
            ),
        ]
        .into_iter()
        .map(|(profile, name, n, count, priming, bytes)| LowDelayStream {
            profile,
            name,
            n,
            count,
            priming,
            session: analyzer_inputs::Inputs::from_bytes(name, Bytes::from_static(bytes), None)
                .unwrap(),
        })
    }

    #[test]
    fn aac_low_delay_audio_edit_windows_match_pcm_seeks_and_field_offsets() {
        use wire_codec::{BitHit, BitPos};
        let mut playback = AacDecoder::default();
        let mut seeking = AacDecoder::default();
        for LowDelayStream {
            profile,
            name,
            n,
            count,
            priming,
            session,
        } in low_delay_streams()
        {
            let mut decoded = Vec::new();
            let mut audible = Vec::new();
            for frame in session.frames.iter().filter(|f| f.kind == FrameKind::Audio) {
                let chunk = playback
                    .decode_request(&session, frame.id, AudioPurpose::Pcm, &mut || false)
                    .unwrap();
                assert_eq!(chunk.sample_rate, 48_000);
                assert_eq!(chunk.layout, analyzer_playback::ChannelLayout::stereo());
                assert_eq!(chunk.samples.len(), 2 * n);
                let range = session
                    .queries()
                    .container()
                    .unwrap()
                    .audible_samples(frame.id, chunk.sample_rate)
                    .unwrap();
                // The encoder may emit a whole final padding unit after the
                // packet containing the end of the edit.
                let offset = decoded.len() * n;
                let from = priming.saturating_sub(offset).min(n);
                let to = (priming + 24_000).saturating_sub(offset).min(n);
                if from == to {
                    assert!(range.is_empty(), "{name}: {range:?}");
                } else {
                    assert_eq!(range, from..to, "{name}");
                }
                audible.extend_from_slice(&chunk.samples[range.start * 2..range.end * 2]);
                assert_eq!(frame.sub_units.len(), 1);
                let unit = session.sub_unit(frame.sub_units[0]).unwrap();
                assert_eq!(unit.kind, units::AAC_RAW_DATA_BLOCK);
                decoded.push((frame.id, chunk));
            }
            assert_eq!(decoded.len(), count);
            assert_eq!(audible.len(), 2 * 24_000);
            // Independent AudioToolbox LEF32 output after applying the MP4 edit.
            for (sample, long, short) in match profile {
                Ld => [
                    (870, [-0.0107268, -0.0035053], [-0.0056259, 0.0029869]),
                    (2391, [-0.041421, 0.0404179], [-0.0611405, 0.0475281]),
                    (7654, [0.1884375, -0.0839693], [0.182301, -0.0861495]),
                    (13177, [0.2333107, -0.0831186], [0.239372, -0.0926147]),
                    (21346, [0.3008845, -0.0992205], [0.2965943, -0.1052229]),
                    (22782, [0.0174485, 0.0020555], [-0.00147, -0.0012771]),
                ],
                Eld => [
                    (870, [0.0053751, 0.0032538], [-0.004536, -0.0006512]),
                    (2391, [-0.0453168, 0.0431499], [-0.0453928, 0.0478106]),
                    (7654, [0.1842661, -0.0859987], [0.1920358, -0.0745722]),
                    (13177, [0.2141915, -0.0912065], [0.200169, -0.0760491]),
                    (21346, [0.2979024, -0.0713102], [0.296731, -0.0905663]),
                    (22782, [0.0108536, -0.029318], [-0.0149752, -0.0108315]),
                ],
                EldSbr => [
                    (870, [0.0009295, -0.0047425], [0.0003163, 0.0048795]),
                    (2391, [-0.0630237, 0.0358599], [-0.0395765, 0.042846]),
                    (7654, [0.1757135, -0.0778669], [0.1526193, -0.0734662]),
                    (13177, [0.218574, -0.0870252], [0.226134, -0.0898613]),
                    (21346, [0.286792, -0.086064], [0.3225018, -0.0934897]),
                    (22782, [0.0153759, 0.0040639], [-0.0039271, -0.0139322]),
                ],
                _ => panic!("unexpected low-delay fixture: {name}"),
            } {
                let expected = if n == 512 { long } else { short };
                let tolerance = if profile == EldSbr { 5e-5 } else { 2e-6 };
                for (channel, value) in expected.into_iter().enumerate() {
                    assert!(
                        (audible[2 * sample + channel] - value).abs() < tolerance,
                        "{name}: PCM {sample} channel {channel}"
                    );
                }
            }
            for index in [count - 1, 0, 18, 5, 44, 1, 2, 22, 23] {
                let (id, expected) = &decoded[index];
                let sample = seeking.decode_audio(&session, *id).unwrap();
                assert_seek_matches(&sample, expected);
                let analysis = sample.analysis();
                let boundary = if profile == Ld { 5 * n / 8 } else { 3 * n / 4 };
                for channel in 0..2 {
                    for offset in [boundary - 1, boundary] {
                        let page = analysis.region_page(Some(channel), Some(offset), 0, 1);
                        if profile == EldSbr {
                            assert!(page.window.is_none());
                            continue;
                        }
                        let window = page.window.unwrap();
                        assert_eq!(window.channel, channel);
                        if profile == Eld {
                            let depth = index.min(if offset < 3 * n / 4 { 3 } else { 2 });
                            let mut records = window
                                .previous
                                .iter()
                                .flat_map(|part| part.sources.iter().map(|s| s.frame_id))
                                .collect::<Vec<_>>();
                            records.dedup();
                            assert_eq!(
                                records,
                                (1..=depth)
                                    .map(|back| decoded[index - back].0)
                                    .collect::<Vec<_>>()
                            );
                            assert!(window.current.sources.iter().all(|s| s.frame_id == *id));
                        } else if index == 0 {
                            assert!(window.previous.is_none());
                        } else {
                            // Read the controlling bit from the previous physical
                            // packet. Low overlap ends early even on a warm seek.
                            let selector = window
                                .current
                                .sources
                                .iter()
                                .find(|s| s.frame_id == decoded[index - 1].0)
                                .unwrap();
                            assert_eq!(selector.bits.end - selector.bits.start, 1);
                            let bit = selector.bits.start as usize;
                            let low = session.source.as_slice()[bit / 8] & (0x80 >> (bit % 8)) != 0;
                            assert_eq!(window.previous.is_some(), !low || offset < boundary);
                        }
                    }
                }
                assert!(
                    sample
                        .probe
                        .unwrap()
                        .fields
                        .iter()
                        .any(|(name, value)| *name == "Object type"
                            && value
                                == match profile {
                                    Ld => "AAC-LD",
                                    Eld => "AAC-ELD",
                                    EldSbr => "AAC-ELD + LD-SBR",
                                    _ => unreachable!(),
                                })
                );
                let view = audio::expanded_unit(&session, *id);
                assert!(view.tree.find_by_path("id_syn_ele").is_none());
                if profile == EldSbr {
                    assert!(
                        view.tree
                            .find_by_path("ld_sbr_data[0].bs_header_flag")
                            .is_some()
                    );
                }
                if matches!(profile, Eld | EldSbr) {
                    for absent in [
                        "element_instance_tag",
                        "common_window",
                        "window_shape",
                        "window_sequence",
                        "predictor_data_present",
                        "pulse_data_present",
                        "gain_control_data_present",
                    ] {
                        assert!(view.tree.find_by_path(absent).is_none(), "{absent}");
                    }
                    let max = view.tree.find_by_path("ics_info.max_sfb").unwrap();
                    assert_eq!(
                        (max.span.start, max.span.end),
                        (BitPos::new(0, 0), BitPos::new(0, 6))
                    );
                    let mask = view.tree.find_by_path("ms_mask_present").unwrap();
                    assert_eq!(
                        view.tree.node_at_bit(BitPos::new(0, 6)),
                        BitHit::Node(mask.id)
                    );
                    continue;
                }
                let tag = view
                    .tree
                    .find_by_path("channel_pair_element.element_instance_tag")
                    .unwrap();
                assert_eq!(
                    (tag.span.start, tag.span.end),
                    (BitPos::new(0, 0), BitPos::new(0, 4))
                );
                let common = view.tree.find_by_path("common_window").unwrap();
                assert_eq!(
                    view.tree.node_at_bit(BitPos::new(0, 4)),
                    BitHit::Node(common.id)
                );
            }
            let (id, expected) = &decoded[32];
            let mut calls = 0;
            assert!(matches!(
                seeking.decode_request(&session, *id, AudioPurpose::Pcm, &mut || {
                    calls += 1;
                    calls == 3
                }),
                Err(DecodeError::Cancelled)
            ));
            assert_seek_matches(&seeking.decode_audio(&session, *id).unwrap(), expected);
        }
    }

    #[test]
    #[ignore = "requires independent FFmpeg AAC-LD and AAC-ELD decoders"]
    fn aac_low_delay_pcm_matches_ffmpeg_including_priming_and_padding() {
        // FFmpeg's LD filterbank uses a 512-line transform even for a
        // 480-line stream. Use the AudioToolbox references above for 480.
        for LowDelayStream {
            name,
            n,
            count,
            session,
            ..
        } in low_delay_streams().filter(|s| s.profile == Eld || (s.profile == Ld && s.n == 512))
        {
            let reference = std::process::Command::new("ffmpeg")
                .current_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests"))
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-flags2",
                    "+skip_manual",
                    "-i",
                    name,
                    "-acodec",
                    "pcm_f32le",
                    "-f",
                    "f32le",
                    "pipe:1",
                ])
                .output()
                .unwrap();
            assert!(
                reference.status.success(),
                "{}",
                String::from_utf8_lossy(&reference.stderr)
            );
            let mut decoder = AacDecoder::default();
            let mut pcm = Vec::new();
            for f in session.frames.iter().filter(|f| f.kind == FrameKind::Audio) {
                let chunk = decoder
                    .decode_request(&session, f.id, AudioPurpose::Pcm, &mut || false)
                    .unwrap_or_else(|e| panic!("{:?}: {e:?}", f.id));
                assert_eq!(chunk.samples.len(), 2 * n);
                pcm.extend(chunk.samples);
            }
            assert_eq!(pcm.len(), count * n * 2);
            assert_eq!(reference.stdout.len(), pcm.len() * 4);
            let mut peak = 0f32;
            for (sample, b) in pcm.iter().zip(reference.stdout.as_chunks::<4>().0) {
                let delta = (sample - f32::from_le_bytes(*b)).abs();
                assert!(delta.is_finite());
                peak = peak.max(delta);
            }
            eprintln!(
                "{name}: {} interleaved samples, max absolute error {peak}",
                pcm.len()
            );
            assert!(peak < 2e-5, "maximum PCM error {peak}");
        }
    }

    #[test]
    fn he_aac_replays_differential_headers_and_preserves_the_output_clock() {
        // Six Apple AudioToolbox ADTS packets, synthesized 440/880 Hz
        // stereo at 48 kHz, aach 64 kbit/s and aacp 32 kbit/s. The four
        // independent FFmpeg f32le values belong to the last output block.
        for (data, profile, reference) in [
            (
                include_bytes!("test_he_aac.aac").as_slice(),
                "HE-AAC",
                [0.231101, -0.156782, -0.159866, 0.065460],
            ),
            (
                include_bytes!("test_he_aac_v2.aac").as_slice(),
                "HE-AACv2",
                [0.212194, -0.163789, -0.145633, 0.056075],
            ),
        ] {
            let session =
                analyzer_inputs::Inputs::from_bytes("he.aac", Bytes::from_static(data), None)
                    .unwrap();
            assert_eq!(session.frames.len(), 6);
            let mut playback = AacDecoder::default();
            let mut last = None;
            for frame in session.frames.iter() {
                let chunk = playback
                    .decode_request(&session, frame.id, AudioPurpose::Pcm, &mut || false)
                    .unwrap();
                assert!(chunk.probe.is_none());
                assert_eq!(chunk.sample_rate, 48_000);
                assert_eq!(chunk.layout, analyzer_playback::ChannelLayout::stereo());
                assert_eq!(chunk.samples.len(), 4096);
                assert_eq!(session.audio_duration_us(frame.id), Some(42_667));
                last = Some(chunk.samples);
            }
            let seek = decode(&session, FrameId(5));
            let continuous = last.unwrap();
            for (i, expected) in [6, 1223, 2456, 3317].into_iter().zip(reference) {
                assert!(
                    (continuous[i] - expected).abs() < 0.00001,
                    "{profile} sample {i} = {}",
                    continuous[i]
                );
            }
            let peak_difference = seek
                .samples
                .iter()
                .zip(&continuous)
                .map(|(a, b)| (a - b).abs())
                .fold(0_f32, f32::max);
            assert!(
                peak_difference < 1e-5,
                "{profile} seek error {peak_difference}"
            );
            let probe = seek.probe.unwrap();
            assert!(probe.fields.contains(&("Object type", profile.into())));
            assert!(
                probe
                    .regions
                    .iter()
                    .all(|r| !r.samples.is_empty() && r.samples.end <= 2048)
            );
            let plots = || probe.regions.iter().flat_map(|r| &r.series);
            assert!(plots().any(|s| s.label == "Envelope energy" && !s.values.is_empty()));
            assert_eq!(
                plots().any(|s| s.label == "Inter-channel coherence"),
                profile == "HE-AACv2"
            );
            let view = audio::expanded_unit(&session, FrameId(5));
            assert!(view.tree.find_by_path("bs_header_flag").is_some());
            assert!(view.tree.find_by_path("global_gain").is_some());
            if profile == "HE-AACv2" {
                assert!(view.tree.find_by_path("enable_ps_header").is_some());
            }
        }
    }

    fn configured_flv<'a>(
        asc: &[u8],
        blocks: impl IntoIterator<Item = &'a [u8]>,
    ) -> AnalysisSession {
        let mut flv = b"FLV\x01\x04\0\0\0\x09\0\0\0\0".to_vec();
        let mut tag = |time: u32, kind: u8, payload: &[u8]| {
            let len = payload.len() as u32 + 2;
            flv.push(8);
            flv.extend_from_slice(&len.to_be_bytes()[1..]);
            flv.extend_from_slice(&time.to_be_bytes()[1..]);
            flv.extend_from_slice(&[0, 0, 0, 0, 0xaf, kind]);
            flv.extend_from_slice(payload);
            flv.extend_from_slice(&(len + 11).to_be_bytes());
        };
        tag(0, 0, asc);
        for (i, block) in blocks.into_iter().enumerate() {
            tag(i as u32 * 43, 1, block);
        }
        analyzer_inputs::Inputs::from_bytes("aac.flv", flv.into(), None).unwrap()
    }

    fn spatial_eld_session() -> AnalysisSession {
        let data = include_bytes!("../tests/aac-eld-ld-mps.mp4");
        analyzer_inputs::Inputs::from_bytes("aacg.mp4", Bytes::from_static(data), None).unwrap()
    }

    #[test]
    fn spatial_eld_reconstructs_stereo_and_preserves_the_downmix_origins_on_seek() {
        use analyzer_playback::{AudioChannels, AudioSharing};
        let session = spatial_eld_session();
        let mut decoded = Vec::new();
        let mut audible = Vec::new();
        let mut playback = AacDecoder::default();
        for frame in session.frames.iter().filter(|f| f.kind == FrameKind::Audio) {
            let chunk = playback
                .decode_request(&session, frame.id, AudioPurpose::Pcm, &mut || false)
                .unwrap();
            assert_eq!(chunk.sample_rate, 48_000);
            assert_eq!(chunk.layout, analyzer_playback::ChannelLayout::stereo());
            assert_eq!(chunk.samples.len(), 2 * 1024);
            assert!(chunk.probe.is_none());
            let range = session
                .queries()
                .container()
                .unwrap()
                .audible_samples(frame.id, chunk.sample_rate)
                .unwrap();
            // The edit skips 364 core samples plus one synthesis slot.
            let offset = decoded.len() * 1024;
            let expected = |sample: usize| sample.saturating_sub(offset).min(1024);
            assert_eq!(range.start, expected(792));
            if !range.is_empty() {
                assert_eq!(range.end, expected(24_792));
                audible.extend_from_slice(&chunk.samples[range.start * 2..range.end * 2]);
            }
            decoded.push((frame.id, chunk));
        }
        assert_eq!(decoded.len(), 26);
        assert_eq!(audible.len(), 2 * 24_000);
        // Independent LEI16 AudioToolbox rendering with the MP4 edit applied.
        for (i, l, r) in [
            (0, 0, 0),
            (103, 0, 0),
            (4096, 1775, 3859),
            (7759, 6149, -7118),
            (10001, 8159, 6061),
            (11750, 9346, -342),
            (13177, 5610, -623),
            (15907, 9264, 1748),
            (17333, -5877, -8776),
            (18600, -10647, -5378),
            (20408, -538, -4609),
            (23194, 293, -365),
            (23999, -168, 167),
        ] {
            for (c, v) in [l, r].into_iter().enumerate() {
                let value = audible[2 * i + c];
                assert!(
                    (value - v as f32 / 32768.).abs() < 9e-5,
                    "sample {i} channel {c}: {value}"
                );
            }
        }
        let mut seeking = AacDecoder::default();
        for (index, (id, expected)) in decoded.iter().enumerate().rev() {
            let chunk = seeking.decode_audio(&session, *id).unwrap();
            assert_seek_matches(&chunk, expected);
            let probe = chunk.probe.unwrap();
            let sets = probe
                .regions
                .iter()
                .filter(|r| r.label.starts_with("LD-MPS · Set "))
                .collect::<Vec<_>>();
            let split = match index {
                1 => Some(128),
                14 => Some(192),
                16 => Some(704),
                22 => Some(64),
                _ => None,
            };
            assert_eq!(sets.len(), 1 + usize::from(split.is_some()));
            let mut start = 0;
            for (i, set) in sets.iter().enumerate() {
                let end = if i == 0 { split.unwrap_or(1024) } else { 1024 };
                assert_eq!(set.samples, start..end);
                start = end;
                assert_eq!(set.channels.sharing(), Some(AudioSharing::LowDelaySurround));
                assert_eq!(set.sources.len(), 1);
                assert_eq!(set.sources[0].frame_id, *id);
                let values = |name| {
                    set.series
                        .iter()
                        .find(|s| s.label == name)
                        .map(|s| s.values.as_slice())
                };
                assert_eq!(values("ICC").unwrap().len(), 23);
                if index == 0 {
                    assert_eq!(set.sources[0].bits, 32_847..32_871);
                    assert_eq!(values("CLD"), None);
                    assert_eq!(values("ICC").unwrap()[7], 3.);
                    assert!(
                        set.fields
                            .iter()
                            .any(|(k, v)| *k == "CLD" && v.contains("Missing"))
                    );
                } else {
                    assert_eq!(values("CLD").unwrap().len(), 23);
                }
                assert_eq!(
                    set.fields
                        .iter()
                        .any(|(k, v)| *k == "Smoothing" && v.contains("Missing")),
                    matches!(index, 0 | 10 | 12 | 17 | 24 | 25)
                );
                for c in 0..2 {
                    let pcm = probe
                        .regions
                        .iter()
                        .find(|r| {
                            r.label.starts_with("Output PCM")
                                && r.channels == AudioChannels::Output(c)
                        })
                        .unwrap();
                    assert!(pcm.sources.len() >= 3);
                    assert!(pcm.sources.contains(&set.sources[0]));
                    assert_eq!(pcm.series[0].values.len(), 1024);
                    assert_eq!(
                        pcm.series[0].values[start - 1],
                        expected.samples[2 * (start - 1) + c]
                    );
                }
            }
        }
        let (id, expected) = decoded.last().unwrap();
        let mut calls = 0;
        let cancelled = seeking.decode_request(&session, *id, AudioPurpose::Pcm, &mut || {
            calls += 1;
            calls > 5
        });
        assert!(matches!(cancelled, Err(DecodeError::Cancelled)));
        assert_seek_matches(&seeking.decode_audio(&session, *id).unwrap(), expected);
    }

    #[test]
    fn spatial_eld_preserves_partial_syntax_and_requires_complete_vectors_for_verification() {
        use wire_codec::{BitHit, SyntaxValue};
        use yams_diagnostics::{DiagnosticReport, find_source};
        // AudioToolbox aacg 48 kHz stereo. Frame offsets were measured in
        // the original MP4 samples, before any alignment or byte repacking.
        let session = spatial_eld_session();
        let offsets = [
            79, 3752, 763, 757, 668, 803, 883, 693, 663, 682, 774, 659, 782, 830, 2872, 1443, 2659,
            2283, 907, 877, 755, 1052, 2256, 1156, 615, 58,
        ];
        let frames = session
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::Audio)
            .collect::<Vec<_>>();
        assert_eq!(frames.len(), offsets.len());
        for (index, &frame) in frames.iter().enumerate().rev() {
            let view = audio::expanded_unit(&session, frame.id);
            let extension = view.tree.find_by_path("extension_type").unwrap();
            assert_eq!(extension.span.start.to_wire_bits(), offsets[index]);
            assert_eq!(extension.value, SyntaxValue::UInt(9));
            let anchor = view.tree.find_by_path("anc_start_stop").unwrap();
            assert_eq!(
                view.tree.node_at_bit(anchor.span.start),
                BitHit::Node(anchor.id)
            );
            assert_eq!(anchor.value, SyntaxValue::UInt(3));
            let first = match index {
                1 => Some(1),
                14 => Some(2),
                16 => Some(10),
                22 => Some(0),
                _ => None,
            };
            let slot = |i| {
                view.tree
                    .find_by_path(&format!("parameter_set[{i}].bs_param_slot"))
                    .map(|n| n.value.clone())
            };
            assert_eq!(slot(0), first.map(SyntaxValue::UInt));
            assert_eq!(slot(1), first.map(|_| SyntaxValue::UInt(15)));
            assert!(view.tree.find_by_path("bs_independency_flag").is_some());
            for path in ["ott_cld", "ott_icc"] {
                assert!(
                    view.tree
                        .find_by_path(&format!("{path}.set_mode[0].bs_data_mode"))
                        .is_some()
                );
            }
            // Last set of each sample, in a time-differential run inspected
            // in reverse order. The first sample holds CLD without an anchor.
            let cld = [
                0, -10, -14, -14, -14, -14, -14, -14, -14, -14, -14, -14, -14, -14, -11, -14, -14,
                -14, -14, -14, -14, -14, -2, 0, 0, 0,
            ];
            let icc = [
                3, 4, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 4, 5, 5, 5, 5, 5, 5, 5, 5, 3, 3, 3,
            ];
            let set = usize::from(first.is_some());
            let resolved = |name: &str, band: usize| {
                view.tree
                    .find_by_path(&format!("{name}.resolved_set[{set}].band[{band}].index"))
                    .map(|n| {
                        assert_eq!(n.span.wire_bits(), 0);
                        n.value.clone()
                    })
            };
            assert_eq!(
                resolved("ott_cld", 2),
                (index != 0).then_some(SyntaxValue::Int(cld[index]))
            );
            assert_eq!(resolved("ott_icc", 7), Some(SyntaxValue::Int(icc[index])));
            assert_eq!(
                view.tree
                    .find_by_path("ott_cld.resolved_set[0].missing_reference")
                    .is_some(),
                index == 0
            );

            let missing = match index {
                0 => Some(102),
                10 => Some(845),
                12 => Some(862),
                17 => Some(2426),
                24 => Some(638),
                25 => Some(81),
                _ => None,
            };
            let summary = view.coverage_summary();
            assert_eq!(summary.is_some(), missing.is_some(), "unit {index}");
            if let Some(summary) = summary {
                assert_eq!(summary.decode, analyzer_core::DecodeState::Failed);
                assert!(summary.line().contains("parse error"));
            }
            assert_eq!(
                view.tree.diagnostics.len(),
                usize::from(missing.is_some()),
                "unit {index}"
            );
            assert_eq!(
                view.tree
                    .diagnostics
                    .first()
                    .map(|diag| diag.span.start.to_wire_bits()),
                missing
            );
            assert_eq!(
                view.tree.find_by_path("bs_smooth_mode").is_none(),
                missing.is_some()
            );
            assert_eq!(
                view.tree.find_by_path("spatial_payload").is_some(),
                missing.is_some() && index != 12
            );
            assert!(
                view.tree
                    .find_by_path("ld_sbr_data[0].bs_header_flag")
                    .is_some()
            );
            let verified = AacDecoder::default().decode_request(
                &session,
                frame.id,
                AudioPurpose::Verify,
                &mut || false,
            );
            if let Some(bit) = missing {
                use codec_aac::decode::SpatialError;
                let err = verified.unwrap_err();
                assert!(matches!(&err, DecodeError::DecoderFailed(failure)
                    if failure.summary() == "Incomplete AAC LD-MPS smoothing data"));
                assert_eq!(
                    DiagnosticReport::capture(&err).code(),
                    "aac.ld_mps_smoothing"
                );
                assert!(
                    matches!(find_source::<SpatialError>(&err),Some(SpatialError::IncompleteSmoothing{bit:at}) if *at==bit as usize)
                );
            } else {
                assert_eq!(verified.unwrap().samples.len(), 2048);
            }
        }
    }

    #[test]
    fn fragmented_spatial_frames_are_unsupported_with_the_original_bit_and_frame() {
        use codec_aac::decode::SpatialError;
        use yams_diagnostics::{DiagnosticReport, find_source};
        let config = &[0xf8, 0xe6, 0x20, 0x24, 0x33, 0xd7, 8, 0, 0];
        let fragmented = &[0xa0, 0x14, 0x0a, 0x92, 0, 0][..];
        let session = configured_flv(config, [fragmented]);
        let error = AacDecoder::default()
            .decode_request(&session, FrameId(1), AudioPurpose::Verify, &mut || false)
            .unwrap_err();
        let DecodeError::UnsupportedTrack(failure) = &error else {
            panic!("{error}")
        };
        assert_eq!(failure.frame_id(), FrameId(1));
        assert_eq!(
            failure.summary(),
            "Unsupported AAC LD-MPS fragment or configuration change"
        );
        assert_eq!(
            DiagnosticReport::capture(&error).code(),
            "aac.ld_mps_payload"
        );
        assert_eq!(
            find_source::<SpatialError>(&error),
            Some(&SpatialError::UnsupportedPayload { bit: 24 })
        );
    }

    #[test]
    fn spatial_eld_prediction_without_sbr_stops_at_damage_and_the_history_budget() {
        use wire_codec::SyntaxValue;
        let config = &[0xf8, 0xe6, 0x20, 0x24, 0x33, 0xd7, 8, 0, 0];
        let start = &[0xa0, 0x14, 0x0a, 0x93, 0x39, 0x66, 0xdc, 0xec][..];
        let hold = &[0xa0, 0x14, 0x0a, 0x93, 0x0a, 0][..];
        let bad = &[0xa0, 0x14, 0x0a, 0x93, 0x39][..];
        let session = configured_flv(
            config,
            [start, hold, bad, hold, start]
                .into_iter()
                .chain(std::iter::repeat_n(hold, MAX_ANALYSIS_RECORDS + 1)),
        );
        for (id, known) in [
            (2, true),
            (4, false),
            (5 + MAX_ANALYSIS_RECORDS, true),
            (6 + MAX_ANALYSIS_RECORDS, false),
        ] {
            let view = audio::expanded_unit(&session, FrameId(id as u32));
            let index = view
                .tree
                .find_by_path("ott_cld.resolved_set[0].band[3].index");
            assert_eq!(
                index.map(|x| x.value.clone()),
                known.then_some(SyntaxValue::Int(-2)),
                "record {id}"
            );
            assert_eq!(
                view.tree
                    .find_by_path("ott_cld.resolved_set[0].missing_reference")
                    .is_some(),
                !known
            );
        }
    }

    #[test]
    fn a_damaged_spatial_suffix_still_uses_the_available_predictors() {
        use wire_codec::{NodeStatus, SyntaxValue};
        let config = &[0xf8, 0xe6, 0x20, 0x24, 0x33, 0xd7, 8, 0, 0];
        let start = &[0xa0, 0x14, 0x0a, 0x93, 0x39, 0x66, 0xdc, 0xec][..];
        // A valid Keep and then an invalid EXT_FILL_DATA nibble.
        let held = &[0xa0, 0x14, 0x0a, 0x93, 0x0a, 0, 0x11][..];
        // Time differential +15 after +4. The invalid group comes first.
        let overflow = &[0xa0, 0x14, 0x0a, 0x93, 0x19, 0xaf, 0xff, 0, 0x11][..];
        let session = configured_flv(config, [start, held, start, overflow]);
        let inspect = |id| {
            let unit = session
                .sub_unit(session.frame(FrameId(id)).unwrap().sub_units[0])
                .unwrap();
            let page = inspect_unit(&session, unit, None, &mut || false).unwrap();
            assert!(page.error_message.is_some());
            page.tree
        };
        let tree = inspect(2);
        let field = tree
            .find_by_path("ott_cld.resolved_set[0].band[0].index")
            .unwrap();
        assert_eq!(field.value, SyntaxValue::Int(4));
        let tree = inspect(4);
        let group = tree.find_by_path("ott_cld.groups[0]").unwrap();
        assert_eq!(group.status, NodeStatus::Invalid);
        assert_eq!(tree.diagnostics[0].span, group.span);
    }

    #[test]
    fn eld_seek_and_inspection_recover_an_older_in_band_frequency_table() {
        use codec_aac::mpeg4_configuration::audio_specific_config::SpecificConfig;
        let input = low_delay_streams()
            .find(|s| s.profile == EldSbr && s.n == 512)
            .unwrap()
            .session;
        let packets = input
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::Audio)
            .map(|f| input.sample_bytes(f, MAX_PACKET_BYTES).unwrap())
            .collect::<Vec<_>>();
        let original = config(
            &input,
            input
                .frames
                .iter()
                .find(|f| f.kind == FrameKind::Audio)
                .unwrap(),
        )
        .unwrap();
        let mut asc = AudioSpecificConfig::parse(&original).unwrap();
        let SpecificConfig::ELD(eld) = &mut asc.specific_config else {
            unreachable!()
        };
        // The first packet supplies the actual frequencies. The ASC would
        // give a different layout if a cold reader reused it later.
        let header = &mut eld.ld_sbr.as_mut().unwrap().ld_sbr_header[0];
        assert_ne!(header.bs_start_freq, 8);
        header.bs_start_freq = 8;
        let changed = asc.to_bytes().unwrap();
        open_decoder(&changed).unwrap();
        let session = configured_flv(&changed, packets.iter().map(Bytes::as_ref));
        let mut stream = AacDecoder::default();
        for id in 1..=packets.len() as u32 {
            let expected = stream.decode_audio(&session, FrameId(id)).unwrap();
            if !matches!(id, 2 | 39 | 45 | 49) {
                continue;
            }
            let seek = decode(&session, FrameId(id));
            assert_seek_matches(&seek, &expected);
            let header = |audio: &DecodedAudioChunk| {
                audio
                    .probe
                    .as_ref()
                    .unwrap()
                    .regions
                    .iter()
                    .find_map(|r| r.fields.iter().find(|(field, _)| *field == "Header"))
                    .map(|(_, value)| value.clone())
            };
            assert_eq!(header(&expected).as_deref(), Some("Inherited"));
            assert_eq!(header(&seek), header(&expected));
            let view = audio::expanded_unit(&session, FrameId(id));
            assert!(
                view.tree
                    .find_by_path("ld_sbr_data[0].sbr_grid[0]")
                    .is_some()
            );
        }
    }

    #[test]
    fn eld_midstream_grid_change_restores_noise_on_seek() {
        // FDK-AAC 2.0.3, two 512-sample channels. The first 128 bits
        // precede EXT_FILL_DATA. This prefix uses the ASC grid. AudioToolbox
        // replaces it five frames into the same FLV configuration.
        let prefix: &[u8] = &[
            0x14, 0xa0, 2, 0xa8, 0, 0xa0, 0x31, 0x80, 0, 0, 0, 0, 0, 0, 0xe1, 0xc0,
        ];
        let asc = &[0xf8, 0xe6, 0x41, 0x32, 0xe0, 0x9e, 0];
        let original = low_delay_streams()
            .find(|s| s.profile == EldSbr && s.n == 512)
            .unwrap()
            .session;
        let packets = original
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::Audio)
            .map(|frame| original.sample_bytes(frame, MAX_PACKET_BYTES).unwrap())
            .collect::<Vec<_>>();
        let session = configured_flv(
            asc,
            std::iter::repeat_n(prefix, 5).chain(packets.iter().map(Bytes::as_ref)),
        );
        let mut stream = AacDecoder::default();
        let mut peak = 0f32;
        for id in 1..=packets.len() as u32 + 5 {
            let expected = stream
                .decode_request(&session, FrameId(id), AudioPurpose::Verify, &mut || false)
                .unwrap();
            if id < 38 {
                continue;
            }
            let seek = AacDecoder::default()
                .decode_request(&session, FrameId(id), AudioPurpose::Verify, &mut || false)
                .unwrap();
            assert_eq!(seek.samples.len(), expected.samples.len());
            for (a, b) in seek.samples.iter().zip(expected.samples) {
                peak = peak.max((a - b).abs());
            }
        }
        assert!(peak < 1e-5, "peak deviation {peak}");
    }

    #[test]
    fn eld_untrimmed_full_length_edit_keeps_all_samples_at_a_different_clock() {
        let mut bytes = include_bytes!("../tests/aac-eld-sbr-512.mp4").to_vec();
        let edit = bytes.windows(4).position(|x| x == b"elst").unwrap();
        // Version 0, one entry. Both movie and media clocks are 48 kHz.
        assert_eq!(&bytes[edit + 4..edit + 12], &[0, 0, 0, 0, 0, 0, 0, 1]);
        bytes[edit + 12..edit + 16].copy_from_slice(&(49_u32 * 512).to_be_bytes());
        bytes[edit + 16..edit + 20].copy_from_slice(&0_u32.to_be_bytes());
        let session =
            analyzer_inputs::Inputs::from_bytes("identity.mp4", bytes.into(), None).unwrap();
        let first = session
            .frames
            .iter()
            .find(|frame| frame.kind == FrameKind::Audio)
            .unwrap();
        let records = session.queries().container().unwrap();
        assert_eq!(records.audible_samples(first.id, 48_000), Some(0..512));
        assert_eq!(records.audible_samples(first.id, 24_000), Some(0..256));
    }

    #[test]
    fn ld_first_element_follows_coded_order_across_speaker_reordering() {
        use analyzer_playback::AudioChannels;
        // Front centre SCE tag 3, then a common-window front pair tag 2.
        let data = [0x36, 0x40, 0x00, 0x0a, 0x00, 0x06, 0x40, 0xc8, 0x00];
        let session = configured_flv(&[0xb9, 0x99, 0x00], [data.as_slice()]);
        let probe = decode(&session, FrameId(1)).probe.unwrap();
        let origin = session.sample_ranges(&session.frames[1])[0].start as u64 * 8;
        assert_eq!(probe.sources.len(), 1);
        assert_eq!(probe.sources[0].bits, origin..origin + 4);
        assert!(
            probe
                .fields
                .iter()
                .any(|(field, value)| *field == "First element" && value == "SCE")
        );
        for (channel, bits) in [(0, 26..44), (1, 26..44), (2, 0..4)] {
            let region = probe
                .regions
                .iter()
                .find(|r| r.channels == AudioChannels::Output(channel))
                .unwrap();
            assert_eq!(
                region.sources[0].bits,
                origin + bits.start..origin + bits.end
            );
        }
    }

    #[test]
    fn ld_cbr_padding_is_inspectable_and_unsupported_extensions_retain_their_identity() {
        use wire_codec::{BitHit, BitPos};
        use yams_diagnostics::{DiagnosticReport, find_source};
        let data = [0x0a, 0x00, 0x14, 0x05, 0x02, 0x14, 0xa0];
        let session = configured_flv(&[0xb9, 0x89, 0], [data.as_slice()]);
        let frame = decode(&session, FrameId(1));
        assert!(frame.probe.is_some());
        let view = audio::expanded_unit(&session, FrameId(1));
        let node = view.tree.find_by_path("fill_byte").unwrap();
        assert_eq!(
            (node.span.start, node.span.end),
            (BitPos::new(5, 3), BitPos::new(6, 3))
        );
        assert_eq!(
            view.tree.node_at_bit(BitPos::new(6, 2)),
            BitHit::Node(node.id)
        );
        for (ext, expected) in [(0x10, "EXT_DATA_ELEMENT"), (0x68, "EXT_SBR_DATA")] {
            let data = [0x0b, 0x40, 0x04, 0x21, 0x08, ext, 0];
            let session = configured_flv(&[0xb9, 0x89, 0], [data.as_slice()]);
            let error = AacDecoder::default()
                .decode_audio(&session, FrameId(1))
                .unwrap_err();
            assert!(matches!(error, DecodeError::UnsupportedTrack(_)));
            assert!(
                matches!(find_source::<codec_aac::decode::DecodeError>(&error),
                Some(codec_aac::decode::DecodeError::Unsupported {bit:41,tool}) if *tool == expected)
            );
            assert_eq!(
                DiagnosticReport::capture(&error).code(),
                "aac.unsupported_tool"
            );
        }
    }

    #[test]
    fn eld_follows_the_initial_gain_and_the_unaligned_common_header() {
        use analyzer_playback::AudioChannels;
        // Centre gain and empty ICS, then the implicit common-window pair.
        let data = [0x64, 0x00, 0x00, 0xc8, 0x64, 0x00];
        let session = configured_flv(&[0xf8, 0xe6, 0x60, 0], [data.as_slice()]);
        let probe = decode(&session, FrameId(1)).probe.unwrap();
        let origin = session.sample_ranges(&session.frames[1])[0].start as u64 * 8;
        assert_eq!(probe.sources.len(), 1);
        assert_eq!(probe.sources[0].bits, origin..origin + 8);
        assert!(
            probe
                .fields
                .iter()
                .any(|(field, value)| *field == "First element" && value == "SCE")
        );
        for (channel, bits) in [(0, 15..23), (1, 15..23), (2, 0..15)] {
            let region = probe
                .regions
                .iter()
                .find(|r| r.channels == AudioChannels::Output(channel))
                .unwrap();
            assert_eq!(
                region.sources[0].bits,
                origin + bits.start..origin + bits.end
            );
            assert!(region.sources.iter().all(|source| !source.bits.is_empty()));
        }
    }

    #[test]
    fn ssr_replays_gain_and_filter_state_without_claiming_exact_sample_origins() {
        use codec_aac::decode::DecodeError as AacError;

        // Excite all four PQF bands. The first block has three controlled
        // bands. The second drops the gain control and changes window shape.
        let gain = &[
            0x01, 0x68, 0x16, 0x04, 0x21, 0x91, 0x08, 0x20, 0x42, 0x07, 0x10, 0x81, 0xd9, 0x81,
            0x82, 0x5f, 0x2e, 0xa2, 0xa8, 0x80, 0x41, 0x00, 0x10, 0x01, 0xc0,
        ][..];
        let plain = &[
            0x01, 0x68, 0x36, 0x04, 0x21, 0x91, 0x08, 0x20, 0x42, 0x07, 0x10, 0x80, 0x80, 0x41,
            0x00, 0x10, 0x01, 0xc0,
        ][..];
        let s = configured_flv(
            &[0x19, 0x88],
            [gain, plain, gain, &gain[..6], gain, plain, gain],
        );
        let mut warm = AacDecoder::default();
        for id in [1, 2] {
            warm.decode_request(&s, FrameId(id), AudioPurpose::Pcm, &mut || false)
                .unwrap();
        }
        let block = warm.decode_audio(&s, FrameId(3)).unwrap();
        assert_eq!(decode(&s, FrameId(3)).samples, block.samples);
        assert_eq!(block.sample_rate, 48_000);
        assert_eq!(block.samples.len(), 1024);
        let analysis = block.analysis();
        let probe = analysis.probe.as_ref().unwrap();
        assert!(probe.fields.contains(&("Object type", "AAC SSR".into())));
        let ch = probe
            .regions
            .iter()
            .find(|r| r.fields.contains(&("SSR controlled bands", "3".into())))
            .unwrap();
        assert!(ch.fields.contains(&("SSR gain changes", "5".into())));
        let series = |name: &str| &ch.series.iter().find(|s| s.label == name).unwrap().values;
        assert_eq!(series("SSR inverse MDCT").len(), 2048);
        let response = series("SSR IPQF contribution");
        let prior = series("Prior overlap");
        assert_eq!(response.len(), 2140);
        assert_eq!(prior.len(), 1024);
        for (i, &sample) in block.samples.iter().enumerate() {
            assert_eq!(sample, response[i] + prior[i]);
        }
        let page = analysis.region_page(Some(0), Some(0), 0, 4);
        assert!(page.partial && page.window.is_none());

        for id in [5, 6] {
            let error = AacDecoder::default()
                .decode_audio(&s, FrameId(id))
                .unwrap_err();
            assert!(matches!(
                yams_diagnostics::find_source::<AacError>(&error),
                Some(AacError::MissingOverlap)
            ));
        }
        assert_eq!(decode(&s, FrameId(7)).samples, block.samples);
        let header = &[0xff, 0xf1, 0x8c, 0x40, 4, 0x1f, 0xfc][..];
        let other = &[0xff, 0xf1, 0x8c, 0x40, 3, 0x3f, 0xfc][..];
        let bytes = Bytes::from([header, gain, other, plain, header, gain].concat());
        let adts = analyzer_inputs::Inputs::from_bytes("ssr.aac", bytes, None).unwrap();
        assert_eq!(decode(&adts, FrameId(2)).samples, block.samples);
        let path = "adjustments[0].alevcode";
        let field = audio::expanded_unit(&s, FrameId(5));
        let shifted = audio::expanded_unit(&adts, FrameId(2));
        let raw_level = field.tree.find_by_path(path).unwrap();
        let adts_level = shifted.tree.find_by_path(path).unwrap();
        assert_eq!(adts_level.value, raw_level.value);
        assert_eq!(
            adts_level.span.start.to_wire_bits(),
            56 + raw_level.span.start.to_wire_bits()
        );
    }

    #[test]
    fn ssr_gain_locations_refer_to_the_raw_packet_even_when_truncated() {
        use wire_codec::{BitHit, NodeStatus, SyntaxValue};
        let long = &[0x01, 0x68, 0x00, 0x84, 0x22, 0xa0, 0x07, 0xfe, 0x1c][..];
        let s = configured_flv(&[0x19, 0x88], [long, &long[..7]]);
        for (id, path, start, end, status) in [
            (1, "adjustments[1].aloccode", 57, 62, NodeStatus::Ok),
            (2, "adjustments[1].alevcode", 53, 56, NodeStatus::Truncated),
        ] {
            let frame = s.frame(FrameId(id)).unwrap();
            let unit = s.sub_unit(frame.sub_units[0]).unwrap();
            let view = inspect_unit(&s, unit, None, &mut || false).unwrap();
            let field = view.tree.find_by_path(path).unwrap();
            assert_eq!(field.status, status);
            assert_eq!(field.span.start.to_wire_bits(), start);
            assert_eq!(field.span.end.to_wire_bits(), end);
            assert_eq!(
                view.tree.node_at_bit(field.span.start),
                BitHit::Node(field.id)
            );
            assert_eq!(
                view.error_message.is_some(),
                status == NodeStatus::Truncated
            );
            if status == NodeStatus::Ok {
                assert_eq!(field.value, SyntaxValue::UInt(31));
                let expanded = audio::expanded_unit(&s, frame.id);
                let original = expanded.tree.find_by_path(path).unwrap();
                assert_eq!(original.span, field.span);
                assert_eq!(original.value, field.value);
            }
        }
    }

    #[test]
    fn ltp_control_inspection_is_available_without_a_renderer() {
        use wire_codec::{BitHit, NodeStatus, SyntaxValue};
        let pair = &[
            0x21, 0x00, 0x77, 0xe9, 0x3c, 0x10, 0xae, 0xd0, 0x02, 0x2b, 0x80, 0x23, 0x80,
        ][..];
        let s = configured_flv(&[0x21, 0x90], [pair, &pair[..5]]);
        let path = "ltp_channel[1].ltp_data.ltp_lag";
        for (id, status, end) in [(1, NodeStatus::Ok, 47), (2, NodeStatus::Truncated, 40)] {
            let frame = s.frame(FrameId(id)).unwrap();
            let unit = s.sub_unit(frame.sub_units[0]).unwrap();
            let view = inspect_unit(&s, unit, None, &mut || false).unwrap();
            let field = view.tree.find_by_path(path).unwrap();
            assert_eq!(field.status, status);
            assert_eq!(field.span.start.to_wire_bits(), 36);
            assert_eq!(field.span.end.to_wire_bits(), end);
            assert_eq!(
                view.tree.node_at_bit(field.span.start),
                BitHit::Node(field.id)
            );
            if id == 1 {
                assert!(view.error_message.is_none());
                assert_eq!(field.value, SyntaxValue::UInt(1544));
                let expanded = audio::expanded_unit(&s, frame.id);
                assert_eq!(expanded.tree.find_by_path(path).unwrap().value, field.value);
            } else {
                assert!(view.error_message.is_some());
            }
        }
    }

    #[test]
    fn ltp_uses_the_same_history_for_adts_playback_and_raw_analysis() {
        use codec_aac::decode::DecodeError as AacError;
        let train = &[0x01, 0x68, 0x00, 0x84, 0x21, 0x0e][..];
        let predict = &[0x01, 0x68, 0x00, 0xf0, 0x01, 0xc0, 0x23, 0x80][..];
        let s = configured_flv(
            &[0x21, 0x88],
            [
                train,
                train,
                predict,
                &train[..1],
                predict,
                train,
                train,
                predict,
            ],
        );
        let mut warm = AacDecoder::default();
        for id in [1, 2] {
            warm.decode_request(&s, FrameId(id), AudioPurpose::Pcm, &mut || false)
                .unwrap();
        }
        let block = warm.decode_audio(&s, FrameId(3)).unwrap();
        assert_eq!(decode(&s, FrameId(3)).samples, block.samples);
        assert_eq!(block.sample_rate, 48000);
        assert_eq!(block.samples.len(), 1024);
        assert!(block.samples[1023].abs() > 0.01);
        let analysis = block.analysis();
        let probe = analysis.probe.as_ref().unwrap();
        assert!(probe.fields.contains(&("Object type", "AAC LTP".into())));
        let channel = probe
            .regions
            .iter()
            .find(|r| r.fields.contains(&("LTP lag (samples)", "1024".into())))
            .unwrap();
        assert!(channel.fields.contains(&("LTP gain index", "3".into())));
        assert!(channel.fields.contains(&("LTP gain", "0.911304".into())));
        assert_eq!(
            channel
                .series
                .iter()
                .find(|s| s.label == "Signalled prediction mask")
                .unwrap()
                .values,
            [1.]
        );
        let page = analysis.region_page(Some(0), Some(0), 0, 4);
        assert!(page.partial && page.window.is_none());

        // The lost block invalidates PCM. The coded control remains accessible.
        let error = AacDecoder::default()
            .decode_audio(&s, FrameId(5))
            .unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<AacError>(&error),
            Some(AacError::MissingLtp {
                owner: PredictionSource::Output(0),
                lag: 1024
            })
        ));
        let raw = audio::expanded_unit(&s, FrameId(5));
        let lag = raw.tree.find_by_path("ltp_lag").unwrap();
        assert_eq!(lag.span.start.to_wire_bits(), 27);
        assert_eq!(decode(&s, FrameId(8)).samples, block.samples);

        let header = &[0xff, 0xf1, 0xcc, 0x40, 1, 0xbf, 0xfc][..];
        let last = &[0xff, 0xf1, 0xcc, 0x40, 1, 0xff, 0xfc][..];
        let bytes = Bytes::from([header, train, header, train, last, predict].concat());
        let adts = analyzer_inputs::Inputs::from_bytes("ltp.aac", bytes, None).unwrap();
        let view = audio::expanded_unit(&adts, FrameId(2));
        let shifted = view.tree.find_by_path("ltp_lag").unwrap();
        assert_eq!(shifted.span.start.to_wire_bits(), 56 + 27);
        assert_eq!(shifted.value, lag.value);
        assert_eq!(decode(&adts, FrameId(2)).samples, block.samples);
    }

    #[test]
    fn main_raw_inspection_keeps_the_reset_group_and_its_first_error_in_sample_coordinates() {
        use analyzer_core::InspectMessage;
        use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue};

        // SCE with group 30 followed by three prediction flags.
        let good = [0x00, 0xc8, 0x01, 0xfe, 0xa0, 0x31, 0xc0];
        let mut bad = good;
        bad[3] = 0xff; // forbidden group 31
        let sbr = [0x00, 0xc8, 0x00, 0x06, 0x1d, 0x0e];
        let s = configured_flv(&[0x09, 0x88], [&good[..], &bad[..], &good[..], &sbr[..]]);
        for (id, group) in [(1, 30), (2, 31), (3, 30)] {
            let frame = s.frame(FrameId(id)).unwrap();
            let unit = s.sub_unit(frame.sub_units[0]).unwrap();
            let view = inspect_unit(&s, unit, None, &mut || false).unwrap();
            let field = view
                .tree
                .find_by_path("predictor_reset_group_number")
                .unwrap();
            assert_eq!(field.value, SyntaxValue::UInt(group));
            assert_eq!(field.span.start.to_wire_bits(), 27);
            assert_eq!(field.span.end.to_wire_bits(), 32);
            assert_eq!(
                view.tree.node_at_bit(BitPos::new(3, 3)),
                BitHit::Node(field.id)
            );
            if id == 2 {
                assert!(matches!(
                    view.error_message,
                    Some(InspectMessage::Invalid(_))
                ));
                assert_eq!(field.status, NodeStatus::Invalid);
                assert_eq!(view.tree.diagnostics[0].span, field.span);
            } else {
                assert_eq!(field.status, NodeStatus::Ok);
                assert!(view.error_message.is_none());
                let graft = audio::expanded_unit(&s, FrameId(id));
                assert_eq!(
                    graft
                        .tree
                        .find_by_path("predictor_reset_group_number")
                        .unwrap()
                        .value,
                    field.value
                );
                assert!(graft.tree.find_by_path("band[2].prediction_used").is_some());
            }
        }
        let unit = s
            .sub_unit(s.frame(FrameId(4)).unwrap().sub_units[0])
            .unwrap();
        let view = inspect_unit(&s, unit, None, &mut || false).unwrap();
        assert!(matches!(
            view.error_message,
            Some(InspectMessage::Unsupported { .. })
        ));
        assert_eq!(
            view.tree
                .find_by_path("extension_type")
                .unwrap()
                .span
                .start
                .to_wire_bits(),
            36
        );
        let mut cursor = AacDecoder::default();
        let block = cursor.decode_audio(&s, FrameId(1)).unwrap();
        assert_eq!(block.samples, vec![0.; 1024]);
        let analysis = block.analysis();
        let probe = analysis.probe.as_ref().unwrap();
        assert!(probe.fields.contains(&("Object type", "AAC Main".into())));
        let channel = probe
            .regions
            .iter()
            .find(|r| r.fields.contains(&("Predictor reset group", "30".into())))
            .unwrap();
        let mask = channel
            .series
            .iter()
            .find(|s| s.label == "Signalled prediction mask")
            .unwrap();
        assert_eq!(mask.values, [1., 0., 1.]);
        let page = analysis.region_page(Some(0), Some(0), 0, 4);
        assert!(page.partial && page.window.is_none());
        use codec_aac::decode::DecodeError as AacError;
        let bad = cursor.decode_audio(&s, FrameId(2)).unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<AacError>(&bad),
            Some(AacError::Invalid {
                field: "predictor_reset_group_number",
                bit: 27,
                value: 31
            })
        ));
        let lost = cursor.decode_audio(&s, FrameId(3)).unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<AacError>(&lost),
            Some(AacError::MissingPrediction {
                owner: PredictionSource::Output(0),
                line: 0
            })
        ));
        assert!(matches!(
            cursor.decode_audio(&s, FrameId(4)),
            Err(DecodeError::UnsupportedTrack(_))
        ));
        // The transport header shifts the physical syntax coordinates by 56 bits.
        let bytes = Bytes::from([&[0xff, 0xf1, 0x0c, 0x40, 1, 0xdf, 0xfc][..], &good].concat());
        let adts = analyzer_inputs::Inputs::from_bytes("main.aac", bytes, None).unwrap();
        let view = audio::expanded_unit(&adts, FrameId(0));
        let field = view
            .tree
            .find_by_path("predictor_reset_group_number")
            .unwrap();
        assert_eq!(field.span.start.to_wire_bits(), 56 + 27);
        assert_eq!(field.value, SyntaxValue::UInt(30));
        assert_eq!(decode(&adts, FrameId(0)).samples, block.samples);
    }

    #[test]
    fn main_seeks_preserve_the_complete_run_or_require_a_real_reset() {
        use codec_aac::decode::DecodeError as AacError;
        let train = &[0x01, 0x68, 0x00, 0x84, 0x21, 0x0e][..];
        let predict = &[0x01, 0x68, 0x00, 0xd0, 0x08, 0xe0][..];
        // Silence through a long-start and eight short windows, then
        // request the first band again on the long-stop transition.
        let start = &[0x00, 0xc8, 0x40, 0x07][..];
        let short = &[0x00, 0xc8, 0x81, 0xfc, 0x70][..];
        let stop = &[0x01, 0x68, 0xc0, 0xd0, 0x08, 0xe0][..];
        let session = configured_flv(
            &[0x09, 0x88],
            std::iter::repeat_n(train, MAX_ANALYSIS_RECORDS)
                .chain([predict, predict, start, short, stop, train, train, predict]),
        );
        let limit = MAX_ANALYSIS_RECORDS as u32;
        let mut player = AacDecoder::default();
        let mut warm = Vec::new();
        for i in 1..=limit + 8 {
            let chunk = player
                .decode_request(&session, FrameId(i), AudioPurpose::Pcm, &mut || false)
                .unwrap();
            if i > limit {
                warm.push(chunk.samples);
            }
        }
        assert!(warm[0].iter().any(|&v| v != 0.));
        assert_eq!(decode(&session, FrameId(limit + 1)).samples, warm[0]);
        let mut seek = AacDecoder::default();
        let error = seek.decode_audio(&session, FrameId(limit + 2)).unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<AacError>(&error),
            Some(AacError::MissingPrediction {
                owner: PredictionSource::Output(0),
                line: 0
            })
        ));
        // Missing synthesis history must not prevent raw control inspection.
        let view = audio::expanded_unit(&session, FrameId(limit + 2));
        assert!(view.tree.find_by_path("band[0].prediction_used").is_some());
        let mut budget = 5;
        let aborted = seek.decode_request(
            &session,
            FrameId(limit + 8),
            AudioPurpose::Verify,
            &mut || {
                budget -= 1;
                budget == 0
            },
        );
        assert!(matches!(aborted, Err(DecodeError::Cancelled)));
        assert_eq!(
            seek.decode_audio(&session, FrameId(limit + 5))
                .unwrap()
                .samples,
            warm[4]
        );
        assert_eq!(
            seek.decode_audio(&session, FrameId(limit + 8))
                .unwrap()
                .samples,
            warm[7]
        );
        assert!((warm[7][1023] + 0.013644539).abs() < 1e-7);
    }

    #[test]
    fn main_seek_at_the_adts_replay_limit_recognizes_a_profile_change() {
        // The AAC Main run starts at raw block 1, after one LC header.
        let train = [
            0xff, 0xf1, 0x0c, 0x40, 1, 0xbf, 0xfc, 0x01, 0x68, 0x00, 0x84, 0x21, 0x0e,
        ];
        let predict = [
            0xff, 0xf1, 0x0c, 0x40, 1, 0xbf, 0xfc, 0x01, 0x68, 0x00, 0xd0, 0x08, 0xe0,
        ];
        let mut bytes = train.repeat(MAX_ANALYSIS_RECORDS + 1);
        bytes[2] = 0x4c;
        bytes.extend(predict);
        bytes.extend(predict);
        let s = analyzer_inputs::Inputs::from_bytes("switch.aac", bytes.into(), None).unwrap();
        let target = MAX_ANALYSIS_RECORDS as u32 + 1;
        let mut warm = AacDecoder::default();
        for i in 0..target {
            warm.decode_request(&s, FrameId(i), AudioPurpose::Pcm, &mut || false)
                .unwrap();
        }
        let samples = warm.decode_audio(&s, FrameId(target)).unwrap().samples;
        assert!(samples.iter().any(|v| *v != 0.));
        assert_eq!(decode(&s, FrameId(target)).samples, samples);
        let error = AacDecoder::default()
            .decode_audio(&s, FrameId(target + 1))
            .unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<codec_aac::decode::DecodeError>(&error),
            Some(codec_aac::decode::DecodeError::MissingPrediction { .. })
        ));
    }

    #[test]
    fn ld_prediction_preserves_the_unsupported_tool_and_physical_bit() {
        use yams_diagnostics::{DiagnosticReport, find_source};
        // The predictor flag is bit 22. A forbidden short window instead
        // describes a malformed block and must remain a decode failure.
        for (second, third, unsupported) in [(0x40, 0x06, true), (0x44, 0x04, false)] {
            let data = [0x0b, second, third, 0x21, 0x08, 0x00];
            let session = configured_flv(&[0xb9, 0x89, 0x00], [data.as_slice()]);
            let error = AacDecoder::default()
                .decode_audio(&session, FrameId(1))
                .unwrap_err();
            let source = find_source::<codec_aac::decode::DecodeError>(&error).unwrap();
            if unsupported {
                assert!(matches!(error, DecodeError::UnsupportedTrack(_)));
                assert!(matches!(
                    source,
                    codec_aac::decode::DecodeError::Unsupported { bit: 22, .. }
                ));
                assert_eq!(
                    DiagnosticReport::capture(&error).code(),
                    "aac.unsupported_tool"
                );
            } else {
                assert!(matches!(error, DecodeError::DecoderFailed(_)));
                assert!(matches!(
                    source,
                    codec_aac::decode::DecodeError::Invalid { bit: 13, .. }
                ));
            }
        }
    }

    #[test]
    fn pair_sources_follow_the_direction_of_stereo_reconstruction() {
        use analyzer_playback::{AudioChannels, AudioSharing};
        // One common-window band. The pairs carry intensity, correlated PNS,
        // independent PNS and mid/side respectively.
        for (data, expected, both_streams) in [
            (
                [0x25, 0x00, 0x4e, 0xd0, 0x42, 0x10, 0xb0, 0xe0, 0x87].as_slice(),
                Some(AudioSharing::Intensity),
                false,
            ),
            (
                [
                    0x25, 0x00, 0x4e, 0xd3, 0x43, 0x00, 0x16, 0x1a, 0x18, 0x00, 0xe0,
                ]
                .as_slice(),
                Some(AudioSharing::CorrelatedNoise),
                false,
            ),
            (
                [
                    0x25, 0x00, 0x4a, 0xd3, 0x43, 0x00, 0x16, 0x1a, 0x18, 0x00, 0xe0,
                ]
                .as_slice(),
                None,
                false,
            ),
            (
                [0x25, 0x00, 0x4e, 0xd0, 0x42, 0x10, 0xb0, 0x10, 0x84, 0x38].as_slice(),
                Some(AudioSharing::MidSide),
                true,
            ),
        ] {
            let session = configured_flv(&[0x11, 0x90], [data]);
            let chunk = decode(&session, FrameId(1));
            let probe = chunk.probe.unwrap();
            let own = |i| {
                &probe
                    .regions
                    .iter()
                    .find(|r| r.channels == AudioChannels::Output(i))
                    .unwrap()
                    .sources
            };
            assert_eq!(probe.windows.len(), 2);
            for (channel, peer) in [(0, both_streams), (1, expected.is_some())] {
                let window = probe.windows.iter().find(|w| w.channel == channel).unwrap();
                assert!(window.previous.is_none());
                let sources = &window.current.sources;
                assert!(sources.contains(own(channel).last().unwrap()));
                assert_eq!(sources.contains(own(1 - channel).last().unwrap()), peer);
            }
            let mut shared = probe
                .regions
                .iter()
                .filter(|r| r.channels.sharing().is_some());
            let pair = shared.next();
            assert_eq!(pair.and_then(|r| r.channels.sharing()), expected);
            assert!(shared.next().is_none());
            if let Some(pair) = pair {
                assert!(pair.sources.iter().any(|s| s == own(0).last().unwrap()));
                assert_eq!(
                    pair.sources.iter().any(|s| s == own(1).last().unwrap()),
                    both_streams
                );
            }
        }
    }

    #[test]
    fn coupled_sbr_shares_the_grid_but_keeps_harmonics_per_output() {
        use analyzer_playback::{AudioChannels, AudioSharing};
        // AudioToolbox, a 22.05 kHz core and one coupled SBR extension.
        let block = [
            0x21, 0x20, 0x03, 0x40, 0x68, 0x1b, 0x77, 0xdb, 0x00, 0x84, 0x00, 0x00, 0x00, 0x00,
            0x0d, 0x18, 0x00, 0x0c, 0x00, 0x38,
        ];
        let session = configured_flv(&[0x13, 0x90], [block.as_slice()]);
        let analysis = decode(&session, FrameId(1)).analysis();
        let probe = analysis.probe.as_ref().unwrap();
        for channel in 0..2 {
            let page = analysis.region_page(Some(channel), Some(0), 0, 32);
            let plots = |name| {
                page.indices
                    .iter()
                    .map(|&i| &probe.regions[i])
                    .filter(move |r| r.series.iter().any(|s| s.label == name))
            };
            let mut grids = plots("High-resolution grid");
            assert_eq!(
                grids.next().unwrap().channels.sharing(),
                Some(AudioSharing::BandReplication)
            );
            assert!(grids.next().is_none());
            let mut harmonics = plots("Harmonic addition");
            assert_eq!(
                harmonics.next().unwrap().channels,
                AudioChannels::Output(channel)
            );
            assert!(harmonics.next().is_none());
        }
    }

    #[test]
    fn eld_dual_rate_replays_six_speakers_but_has_no_lfe_replication_grid() {
        use analyzer_playback::{AudioSharing, Speaker};

        // FDK-AAC 2.0.3, 48 kHz swept tones and broadband impulses, 144 kb/s,
        // 480 core samples. Reference signed 16-bit PCM from the complex
        // filterbank (AAC_QMF_LOWPOWER=0), before removing encoder priming.
        let bytes = include_bytes!("../tests/aac-eld-sbr-5_1.flv");
        let session = analyzer_inputs::Inputs::from_bytes(
            "aac-eld-sbr-5_1.flv",
            Bytes::from_static(bytes),
            None,
        )
        .unwrap();
        let mut playback = AacDecoder::default();
        let decoded: Vec<_> = session
            .frames
            .iter()
            .filter(|frame| frame.kind == FrameKind::Audio)
            .map(|frame| {
                let chunk = playback
                    .decode_request(&session, frame.id, AudioPurpose::Pcm, &mut || false)
                    .unwrap();
                assert_eq!(chunk.sample_rate, 48_000);
                assert_eq!(chunk.samples.len(), 960 * 6);
                assert_eq!(chunk.layout.speakers()[3], Speaker::Lfe);
                (frame.id, chunk)
            })
            .collect();
        assert_eq!(decoded.len(), 46);
        for (frame, reference) in [
            (2, [3180, 4009, 7538, 1388, 7395, -5380]),
            (4, [6546, -4476, 3483, 1194, -837, 4910]),
            (16, [1372, -6985, 2027, -645, -3473, 5020]),
            (18, [-4281, 2525, -1595, -991, -2337, 5467]),
            (35, [-2336, -2713, -3202, 358, -1621, -2924]),
            (41, [-600, 996, 3351, -650, 1559, -2535]),
        ] {
            let (_, chunk) = &decoded[frame];
            for (channel, value) in reference.into_iter().enumerate() {
                let actual = chunk.samples[705 * 6 + channel];
                assert!(
                    (actual - value as f32 / 32768.).abs() < 1e-4,
                    "frame {frame}, channel {channel}"
                );
            }
        }
        for index in [41, 2, 35] {
            let (id, expected) = &decoded[index];
            let seek = decode(&session, *id);
            assert_seek_matches(&seek, expected);
        }
        let id = decoded[2].0;
        let analysis = decode(&session, id).analysis();
        let probe = analysis.probe.as_ref().unwrap();
        for channel in 0..6 {
            let page = analysis.region_page(Some(channel), Some(705), 0, 128);
            let mut grid = page
                .indices
                .iter()
                .map(|&i| &probe.regions[i])
                .filter(|region| {
                    region
                        .series
                        .iter()
                        .any(|s| s.label == "High-resolution grid")
                });
            if channel != 3 {
                let region = grid.next().unwrap();
                assert!(
                    region
                        .fields
                        .contains(&("Header", "AudioSpecificConfig".into()))
                );
                if channel < 2 {
                    assert_eq!(
                        region.channels.sharing(),
                        Some(AudioSharing::BandReplication)
                    );
                    assert!(
                        region
                            .fields
                            .contains(&("Low-delay grid", "Transient at slot 7".into()))
                    );
                }
            }
            assert!(grid.next().is_none(), "channel {channel}");
        }
        let tree = audio::expanded_unit(&session, id).tree;
        let base = session.frame(id).unwrap().payload_range.start as u64 * 8;
        let mut outputs = probe
            .regions
            .iter()
            .filter(|r| r.label.starts_with("Output PCM"));
        for (channel, element) in [Some(1), Some(1), Some(0), None, Some(2), Some(2)]
            .into_iter()
            .enumerate()
        {
            let region = outputs.next().unwrap();
            assert_eq!(
                region.channels,
                analyzer_playback::AudioChannels::Output(channel)
            );
            assert!(!region.sources.is_empty());
            for index in 0..3 {
                let node = tree.find_by_path(&format!("ld_sbr_data[{index}]")).unwrap();
                let start = base + node.span.start.to_wire_bits();
                let end = base + node.span.end.to_wire_bits();
                let hits = region
                    .sources
                    .iter()
                    .filter(|s| s.bits.start < end && s.bits.end > start)
                    .map(|s| s.bits.clone())
                    .collect::<Vec<_>>();
                if element == Some(index) {
                    assert_eq!(hits.len(), 1);
                    assert_eq!(hits[0], start..end);
                } else {
                    assert!(hits.is_empty(), "output {channel}, element {index}");
                }
            }
        }
        assert!(outputs.next().is_none());
        let position = tree
            .find_by_path("ld_sbr_data[1].sbr_grid[0].bs_transient_position")
            .unwrap();
        assert_eq!(position.span.wire_bits(), 4);
        assert_eq!(
            tree.node_at_bit(position.span.start),
            wire_codec::BitHit::Node(position.id)
        );
    }

    #[test]
    fn mono_core_pending_ps_routes_to_both_actual_outputs() {
        use analyzer_playback::AudioSharing;
        let bytes = include_bytes!("test_he_aac_v2.aac");
        let adts =
            analyzer_inputs::Inputs::from_bytes("ps.aac", Bytes::from_static(bytes), None).unwrap();
        let mut block = bytes[adts.frames[0].payload_range.clone()].to_vec();
        block[5] &= !0x80; // Clear bs_header_flag to simulate joining before the first header.
        let session = configured_flv(&[0x2b, 0x09, 0x88, 0], [block.as_slice()]);
        let chunk = decode(&session, FrameId(1));
        assert_eq!(chunk.layout.len(), 2);
        let analysis = chunk.analysis();
        let probe = analysis.probe.as_ref().unwrap();
        assert!(probe.fields.contains(&("Object type", "HE-AAC".into())));
        let outputs = probe
            .regions
            .iter()
            .filter(|r| r.label.starts_with("Output PCM"))
            .collect::<Vec<_>>();
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0].sources, outputs[1].sources);
        assert!(outputs[0].sources.len() >= 2);
        for channel in 0..2 {
            let page = analysis.region_page(Some(channel), Some(0), 0, 16);
            for label in ["SCE ", "SBR ·"] {
                assert!(
                    page.indices.iter().any(|&i| {
                        let r = &probe.regions[i];
                        r.label.starts_with(label)
                            && r.channels.sharing() == Some(AudioSharing::ChannelMapping)
                    }),
                    "missing {label} on output {channel}"
                );
            }
        }
    }

    // PS refresh headers can hold the last row or transmit time differences.
    // The first SBR access unit in a continuous run can seed either from zero.
    const PS_REFRESH: &[u8] = &[
        0x00, 0xd0, 0x40, 0x06, 0xf0, 0x1d, 0xf6, 0xc1, 0x3c, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00,
        0xe0, 0x9d, 0x80, 0xc0, 0x00, 0x0e,
    ];
    const PS_HELD: &[u8] = &[
        0x00, 0xd0, 0x40, 0x06, 0xed, 0xf6, 0xc1, 0x3c, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0xe0,
        0x95, 0x80, 0x00, 0x0e,
    ];
    const PS_DEPENDENT: &[u8] = &[
        0x00, 0xd0, 0x40, 0x06, 0xf0, 0x1d, 0xf6, 0xc1, 0x3c, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00,
        0xe0, 0x9c, 0x30, 0x00, 0x00, 0x0e,
    ];

    fn assert_sbr_seek(session: &AnalysisSession) {
        let id = session.frames.last().unwrap().id;
        let mut stream = AacDecoder::default();
        for frame in session
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::Audio && f.id != id)
        {
            stream
                .decode_request(session, frame.id, AudioPurpose::Pcm, &mut || false)
                .unwrap();
        }
        let sequential = stream
            .decode_request(session, id, AudioPurpose::Verify, &mut || false)
            .unwrap();
        let mut seek = AacDecoder::default();
        let verified = seek
            .decode_request(session, id, AudioPurpose::Verify, &mut || false)
            .unwrap();
        assert_seek_matches(&verified, &sequential);
        let decoded = decode(session, id);
        assert_seek_matches(&decoded, &sequential);
        let probe = decoded.probe.unwrap();
        assert!(!probe.regions.iter().any(|r| {
            r.fields
                .contains(&("Header", "Awaiting first header".into()))
        }));
        let view = audio::expanded_unit(session, id);
        assert!(view.tree.find_by_path("unresolved_sbr_data").is_none());
        assert!(view.tree.find_by_path("bs_header_flag").is_some());
    }

    #[test]
    fn seeks_keep_a_cold_ps_refresh_outside_the_filter_window() {
        for header in [PS_REFRESH, PS_HELD] {
            let session = configured_flv(
                &[0xeb, 0x09, 0x88, 0],
                std::iter::once(header)
                    .chain(std::iter::repeat_n(PS_DEPENDENT, Decoder::SBR_WARMUP + 3)),
            );
            assert_sbr_seek(&session);
        }
    }

    #[test]
    fn seeks_restore_staggered_sbr_headers_outside_the_filter_window() {
        // Explicit 24 -> 48 kHz HE-AAC. Two front SCEs, tags 0 and 1.
        // The first two blocks carry one frequency header each. The rest
        // use only frequency-coded envelopes and the two previous grids.
        let asc = &[0x2b, 0x01, 0x88, 0x02, 0xc4, 0x00, 0x00, 0x00, 0x08, 0x00];
        let left = &[
            0x00, 0xd0, 0x40, 0x06, 0xbd, 0xf6, 0xc1, 0x3c, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00,
            0xe0, 0x00, 0x2d, 0x04, 0x00, 0x68, 0xd0, 0x20, 0x00, 0x00, 0x00, 0x00, 0x01, 0xc0,
            0xe0,
        ][..];
        let right = &[
            0x00, 0xd0, 0x40, 0x06, 0x8d, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1c, 0x00, 0x2d,
            0x04, 0x00, 0x6b, 0xdf, 0x6c, 0x13, 0xc1, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0e, 0x00,
            0xe0,
        ][..];
        let dependent = &[
            0x00, 0xd0, 0x40, 0x06, 0x8d, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1c, 0x00, 0x2d,
            0x04, 0x00, 0x68, 0xd0, 0x20, 0x00, 0x00, 0x00, 0x00, 0x01, 0xc0, 0xe0,
        ][..];
        let session = configured_flv(
            asc,
            [left, right]
                .into_iter()
                .chain(std::iter::repeat_n(dependent, Decoder::SBR_WARMUP + 3)),
        );
        assert_sbr_seek(&session);
    }

    #[test]
    fn held_ps_after_an_sbr_only_block_is_not_a_cold_start() {
        // A single ADTS frame with two raw blocks, mono 24 kHz AAC-LC.
        // The first carries SBR without PS. The second supplies its own
        // PS header and holds the now-default IID parameters.
        let plain = &[
            0x00, 0xd0, 0x40, 0x06, 0xbd, 0xf6, 0xc1, 0x3c, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00,
            0xe0, 0x0e,
        ][..];
        let bytes = Bytes::from(
            [
                &[0xff, 0xf9, 0x58, 0x40, 0x05, 0x5f, 0xfd][..],
                plain,
                PS_HELD,
            ]
            .concat(),
        );
        let config = AudioSpecificConfig::parse(&[0x13, 0x08]).unwrap();
        let mut decoder = Decoder::try_new(&config)
            .unwrap()
            .with_sbr_startup(SbrStartup::RequireInBand);
        let report = decoder.inspect_adts(bytes);
        report.parsed.unwrap();
        assert!(report.tree.find_by_path("num_env_idx").is_some());
        let mut reader = RawInspector::try_new(&config)
            .unwrap()
            .with_sbr_startup(SbrStartup::RequireInBand);
        for packet in [plain, PS_HELD] {
            decoder.decode_pcm(Bytes::from_static(packet)).unwrap();
            reader.advance(Bytes::from_static(packet)).unwrap();
        }
    }

    #[test]
    fn raw_ps_refresh_with_time_deltas_uses_the_last_iid_predictor() {
        // Mono AudioToolbox core and SBR header. PS carries ten IID bands.
        // +1 then nine zero frequency deltas give a row of ones. A new
        // header can retain those values with ten zero time deltas.
        let initial = &[
            0x00, 0xd0, 0x40, 0x06, 0xf0, 0x2d, 0xf6, 0xc1, 0x3c, 0x10, 0x00, 0x00, 0x00, 0x00,
            0x00, 0xe0, 0xa5, 0x80, 0xa0, 0x00, 0x00, 0x0e,
        ][..];
        let session = configured_flv(
            &[0x13, 0x08],
            [initial, PS_REFRESH, PS_DEPENDENT, PS_HELD, PS_DEPENDENT],
        );
        let mut cursor = AacDecoder::default();
        for id in 1..=5 {
            cursor.decode_audio(&session, FrameId(id)).unwrap();
            if id == 4 {
                continue;
            }
            let view = audio::expanded_unit(&session, FrameId(id));
            let index = view
                .tree
                .find_by_path("iid_data[0].parameter[0].index")
                .unwrap();
            assert_eq!(index.value, wire_codec::SyntaxValue::Int(1), "frame {id}");
        }
        // With no earlier predictor in the run, start the refreshed
        // header at the PS default. It still seeds the next dependent unit.
        let cold = configured_flv(&[0x13, 0x08], [PS_REFRESH, PS_DEPENDENT]);
        let view = audio::expanded_unit(&cold, FrameId(2));
        assert_eq!(
            view.tree
                .find_by_path("iid_data[0].parameter[0].index")
                .unwrap()
                .value,
            wire_codec::SyntaxValue::Int(0)
        );
    }

    #[test]
    fn a_headerless_he_window_does_not_require_a_second_parse() {
        let bytes = include_bytes!("test_he_aac.aac");
        let adts =
            analyzer_inputs::Inputs::from_bytes("he.aac", Bytes::from_static(bytes), None).unwrap();
        let dependent = &bytes[adts.frames[1].payload_range.clone()];
        let session = configured_flv(
            &[0x13, 0x10, 0x56, 0xe5, 0x98],
            std::iter::repeat_n(dependent, MAX_ANALYSIS_RECORDS + 1),
        );
        let frame = session.frames.last().unwrap();
        let asc = config(&session, frame).unwrap();
        let cfg = AudioSpecificConfig::parse(&asc).unwrap();
        let access = Access::new(&session, frame, AAC_ID)
            .unwrap()
            .in_coded_order();
        let reader = RawInspector::try_new(&cfg)
            .unwrap()
            .with_sbr_startup(SbrStartup::RequireInBand);
        let mut checks = 0;
        let read = prime_syntax(&access, &asc, reader, &mut || {
            checks += 1;
            checks > MAX_ANALYSIS_RECORDS + 1
        })
        .unwrap();
        let report = read.inspect(Bytes::from_static(dependent));
        assert!(report.parsed.is_ok());
        assert!(report.tree.find_by_path("unresolved_sbr_data").is_some());
    }

    #[test]
    fn declared_sbr_distinguishes_a_cold_start_from_an_inherited_header_on_seek() {
        let bytes = include_bytes!("test_he_aac.aac");
        let adts =
            analyzer_inputs::Inputs::from_bytes("he.aac", Bytes::from_static(bytes), None).unwrap();
        // Prepend a dependent block to simulate joining mid-stream.
        let session = configured_flv(
            &[0x13, 0x10, 0x56, 0xe5, 0x98],
            std::iter::once(&adts.frames[1])
                .chain(adts.frames.iter())
                .map(|frame| &bytes[frame.payload_range.clone()]),
        );
        let mut cursor = AacDecoder::default();
        let verify = |cursor: &mut AacDecoder, id| {
            cursor.decode_request(&session, FrameId(id), AudioPurpose::Verify, &mut || false)
        };
        let Err(DecodeError::DecoderFailed(error)) = verify(&mut cursor, 1) else {
            panic!("a core-only rendition does not verify SBR")
        };
        assert_eq!(error.frame_id(), FrameId(1));
        assert_eq!(error.diagnostic().unwrap().code(), "aac.missing_header");
        assert!(matches!(
            yams_diagnostics::find_source(&error),
            Some(codec_aac::decode::DecodeError::MissingHeader { .. })
        ));
        let fallback = cursor
            .decode_request(&session, FrameId(1), AudioPurpose::Pcm, &mut || false)
            .unwrap();
        assert!(fallback.probe.is_none());
        assert_eq!(
            verify(&mut cursor, 2).unwrap().samples,
            decode(&session, FrameId(2)).samples
        );
        assert!(verify(&mut cursor, 3).unwrap().probe.is_none());
        let first = decode(&session, FrameId(1));
        assert_eq!(fallback.samples, first.samples);
        assert_eq!((first.sample_rate, first.samples.len()), (48_000, 4096));
        let probe = first.probe.unwrap();
        let pending = probe
            .regions
            .iter()
            .find(|r| r.label.starts_with("SBR ·"))
            .unwrap();
        assert!(
            pending
                .fields
                .contains(&("Header", "Awaiting first header".into()))
        );
        assert!(!pending.sources.is_empty());
        assert!(pending.series.is_empty());
        let view = audio::expanded_unit(&session, FrameId(1));
        assert!(view.tree.find_by_path("unresolved_sbr_data").is_some());

        let mut continuous = AacDecoder::default();
        for id in 1..=7 {
            let expected = continuous.decode_audio(&session, FrameId(id)).unwrap();
            let seek = decode(&session, FrameId(id));
            assert_eq!(expected, seek);
        }
        let view = audio::expanded_unit(&session, FrameId(3));
        assert!(
            view.tree
                .find_by_path("sbr_grid[0].bs_frame_class")
                .is_some()
        );
        assert!(view.tree.find_by_path("unresolved_sbr_data").is_none());
    }

    #[test]
    fn implicit_ps_output_survives_a_core_only_block_without_inventing_extension_bits() {
        let mut bytes = include_bytes!("test_he_aac_v2.aac").to_vec();
        // Same 24 kHz mono core, silent access unit with no fill element.
        bytes.extend_from_slice(&[0xff, 0xf9, 0x58, 0x40, 0x01, 0x7f, 0xfc, 1, 0x18, 0x20, 7]);
        let session = analyzer_inputs::Inputs::from_bytes("ps.aac", bytes.into(), None).unwrap();
        let id = FrameId(6);
        let chunk = decode(&session, id);
        assert_eq!(
            (chunk.sample_rate, chunk.layout.len(), chunk.samples.len()),
            (48_000, 2, 4096)
        );
        let analysis = chunk.analysis();
        let probe = chunk.probe.unwrap();
        assert!(probe.fields.contains(&("Object type", "HE-AACv2".into())));
        for channel in [0, 1] {
            let page = analysis.region_page(Some(channel), Some(1024), 0, 50);
            let regions = page
                .indices
                .iter()
                .map(|&i| &probe.regions[i])
                .collect::<Vec<_>>();
            assert!(
                regions.iter().any(|r| r.channels.sharing()
                    == Some(analyzer_playback::AudioSharing::ParametricStereo))
            );
            let mut outputs = regions
                .into_iter()
                .filter(|r| matches!(r.channels, analyzer_playback::AudioChannels::Output(_)));
            let output = outputs.next().unwrap();
            assert_eq!(
                output.channels,
                analyzer_playback::AudioChannels::Output(channel)
            );
            assert_eq!(output.series.len(), 1);
            assert_eq!(output.series[0].values.len(), 2048);
            assert!(outputs.next().is_none());
        }
        let view = audio::expanded_unit(&session, id);
        assert!(view.tree.find_by_path("global_gain").is_some());
        assert!(view.tree.find_by_path("bs_header_flag").is_none());
        assert!(view.tree.find_by_path("enable_ps_header").is_none());
    }

    #[test]
    fn contextual_channel_streams_and_overlap_use_the_original_payload() {
        use wire_codec::{BitHit, SyntaxValue};
        let adts = adts();
        let flv =
            analyzer_inputs::Inputs::from_bytes("tone.flv", build_demo_flv_bytes(), None).unwrap();
        for session in [&adts, &flv] {
            let frame = session
                .frames
                .iter()
                .filter(|f| f.kind == FrameKind::Audio)
                .nth(1)
                .unwrap();
            let unit = session.sub_unit(frame.sub_units[0]).unwrap();
            let view = audio::expanded_unit(session, frame.id);
            let start = (frame.payload_range.start - unit.byte_range.start) * 8;
            let id = view.tree.find_by_path("element[0].id_syn_ele").unwrap();
            assert_eq!(id.span.start.to_wire_bits() as usize, start);
            assert_eq!(id.span.wire_bits(), 3);
            let field = view.tree.find_by_path("global_gain").unwrap();
            assert_eq!(
                view.tree.node_at_bit(field.span.start),
                BitHit::Node(field.id)
            );
            let chunk = decode(session, frame.id);
            let probe = chunk.probe.unwrap();
            let region = &probe.regions[0];
            let global = region
                .fields
                .iter()
                .find(|f| f.0 == "global_gain")
                .unwrap()
                .1
                .parse::<u64>()
                .unwrap();
            assert_eq!(field.value, SyntaxValue::UInt(global));
            let plot = |name: &str| {
                &region
                    .series
                    .iter()
                    .find(|p| p.label == name)
                    .unwrap()
                    .values
            };
            assert_eq!(plot("Quantized coefficients").len(), 1024);
            assert_eq!(plot("Inverse MDCT").len(), 2048);
            assert_eq!(plot("Windowed block").len(), 2048);
            let previous = plot("Prior overlap");
            assert!(previous.iter().any(|&x| x != 0.));
            for (i, (&head, &tail)) in plot("Windowed block").iter().zip(previous).enumerate() {
                assert_eq!(head + tail, chunk.samples[i * 2]);
                assert_eq!(chunk.samples[i * 2], plot("PCM")[i]);
            }
            assert!(region.sources.iter().all(|o| o.frame_id == frame.id
                && o.bits.start >= frame.payload_range.start as u64 * 8
                && o.bits.end <= frame.payload_range.end as u64 * 8));
        }
    }

    #[test]
    fn pcm_to_analysis_and_random_access_recover_the_same_window_in_each_byte_domain() {
        for session in [
            adts(),
            analyzer_inputs::Inputs::from_bytes("tones.flv", build_demo_flv_bytes(), None).unwrap(),
        ] {
            let mut continuous = AacDecoder::default();
            let frames = session
                .frames
                .iter()
                .filter(|f| f.kind == FrameKind::Audio)
                .take(5)
                .collect::<Vec<_>>();
            assert_eq!(frames.len(), 5);
            for (index, frame) in frames.iter().enumerate() {
                if index % 2 == 0 {
                    let pcm = continuous
                        .decode_request(&session, frame.id, AudioPurpose::Pcm, &mut || false)
                        .unwrap();
                    assert!(pcm.probe.is_none());
                    continue;
                }
                let chunk = continuous.decode_audio(&session, frame.id).unwrap();
                let seek = decode(&session, frame.id);
                assert_eq!(
                    chunk.probe.as_ref().unwrap().windows,
                    seek.probe.unwrap().windows
                );
                let analysis = chunk.analysis();
                for channel in 0..2 {
                    for offset in 0..1024 {
                        let page = analysis.region_page(Some(channel), Some(offset), 0, 1);
                        let w = page
                            .window
                            .expect("measured head and tail must reproduce the sample");
                        let tail = w.previous.as_ref().map_or(0., |part| part.value as f32);
                        assert_eq!(
                            w.current.value as f32 + tail,
                            chunk.samples[2 * offset + channel]
                        );
                    }
                }
                for w in &chunk.probe.as_ref().unwrap().windows {
                    let prior = frames[index - 1];
                    assert!(
                        w.previous
                            .iter()
                            .flat_map(|part| part.sources.iter())
                            .all(|s| s.frame_id == prior.id)
                    );
                    for s in w
                        .current
                        .sources
                        .iter()
                        .chain(w.previous.iter().flat_map(|part| part.sources.iter()))
                    {
                        assert!(s.frame_id == frame.id || s.frame_id == prior.id);
                        let payload = &session.frame(s.frame_id).unwrap().payload_range;
                        assert!(s.bits.start >= payload.start as u64 * 8);
                        assert!(s.bits.end <= payload.end as u64 * 8);
                        assert!(!s.bits.is_empty());
                    }
                }
            }
        }
    }

    #[test]
    fn current_and_previous_windows_skip_transport_headers_at_each_fragment() {
        // ffmpeg -i analyzer/inputs/src/demo_stereo.aac -map 0:a -c:a copy
        //   -frames:a 2 -muxdelay 0 -f mpegts analyzer/decode/tests/aac-fragments.ts
        let bytes = Bytes::from_static(include_bytes!("../tests/aac-fragments.ts"));
        let session = analyzer_inputs::Inputs::from_bytes("split.ts", bytes, None).unwrap();
        let frames: Vec<_> = session
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::Audio)
            .collect();
        assert_eq!(frames.len(), 2);
        // Independent offsets in the 188-byte packets, after stripping
        // PES and ADTS headers and adaptation fields.
        let previous = [597..752, 756..940, 944..1128, 1132..1316, 1454..1504];
        let current = [1537..1692, 1696..1880, 1884..2068, 2122..2256];
        assert_eq!(session.sample_ranges(frames[0]), previous);
        assert_eq!(session.sample_ranges(frames[1]), current);
        for (frame, ranges) in [
            (frames[0], previous.as_slice()),
            (frames[1], current.as_slice()),
        ] {
            let mut children = frame
                .sub_units
                .iter()
                .filter_map(|&id| session.sub_unit(id));
            let header = children.next().unwrap();
            assert_eq!(header.kind, units::MPEGTS_PES_HEADER);
            assert!(
                crate::playback()
                    .unit_inspector(&session, header.id)
                    .is_none()
            );
            let raw = children.next().unwrap();
            assert_eq!(raw.kind, units::AAC_RAW_DATA_BLOCK);
            assert!(children.next().is_none());
            assert_eq!(session.unit_ranges(raw), ranges);
            let view = audio::expanded_unit(&session, frame.id);
            assert_eq!(
                view.raw_bytes,
                session.sample_bytes(frame, MAX_PACKET_BYTES).unwrap()
            );
            assert!(
                matches!(&view.backing,analyzer_core::ByteBacking::Reassembled{source_ranges,..} if source_ranges==ranges)
            );
        }
        let chunk = decode(&session, frames[1].id);
        let plain = decode(&adts(), FrameId(1));
        assert_seek_matches(&chunk, &plain);
        let probe = chunk.probe.unwrap();
        let mut head_split = false;
        let mut tail_split = false;
        for window in &probe.windows {
            for (term, split) in [
                (Some(&window.current), &mut head_split),
                (window.previous.as_ref(), &mut tail_split),
            ] {
                let Some(term) = term else { continue };
                for source in term.sources.iter() {
                    let ranges = if source.frame_id == frames[0].id {
                        &previous[..]
                    } else {
                        assert_eq!(source.frame_id, frames[1].id);
                        &current[..]
                    };
                    assert!(
                        ranges
                            .iter()
                            .any(|r| source.bits.start >= r.start as u64 * 8
                                && source.bits.end <= r.end as u64 * 8)
                    );
                }
                *split |= term.sources.windows(2).any(|pair| {
                    let gap = if pair[0].frame_id == frames[0].id {
                        752..756
                    } else {
                        1692..1696
                    };
                    pair[0].bits.end == gap.start * 8 && pair[1].bits.start == gap.end * 8
                });
            }
        }
        assert!(head_split && tail_split);
    }

    fn program_stream() -> AnalysisSession {
        // One mapless PS pack, then a single audio PES at PTS 0 carrying
        // the same delimited AAC frames as the independent ADTS fixture.
        let mut ps = vec![
            0, 0, 1, 0xba, 0x44, 0, 4, 0, 4, 1, 1, 0x86, 0xa3, 0xf8, 0, 0, 1, 0xc0,
        ];
        ps.extend_from_slice(
            &u16::try_from(8 + DEMO_AAC_ADTS.len())
                .unwrap()
                .to_be_bytes(),
        );
        ps.extend_from_slice(&[0x80, 0x80, 5, 0x21, 0, 1, 0, 1]);
        ps.extend_from_slice(DEMO_AAC_ADTS);
        analyzer_inputs::Inputs::from_bytes("stereo.ps", ps.into(), None).unwrap()
    }

    #[test]
    fn ps_preserves_the_container_tick_for_audio_clock_tolerance() {
        let session = program_stream();
        for frame in &session.frames {
            assert_eq!(session.timestamp_resolution_us(frame.id), Some(12));
        }
    }

    #[test]
    fn ps_uses_its_effective_config_for_aac_playback_seeking_and_inspection() {
        let session = program_stream();
        let adts = adts();
        assert_eq!(session.frames.len(), adts.frames.len() + 1);
        let header = &session.frames[0];
        assert_eq!(header.kind, FrameKind::Config);
        assert!(header.payload_range.is_empty() && header.sub_units.is_empty());
        let mut reference = AacDecoder::default();
        let mut sequential = AacDecoder::default();
        for (i, raw) in adts.frames.iter().enumerate() {
            let frame = &session.frames[i + 1];
            let ns = i as u64 * 1024 * 1_000_000_000 / 48_000;
            assert_eq!(session.sample_binding(frame).configuration, Some(header.id));
            assert_eq!(
                session.frame_time(frame.id).unwrap().checked_nanos(),
                Some(ns.into())
            );
            assert_eq!(session.decode_time_us(frame.id), Some((ns / 1000) as i64));
            let original = reference.decode_audio(&adts, raw.id).unwrap();
            let chunk = sequential.decode_audio(&session, frame.id).unwrap();
            assert_eq!(chunk.samples, original.samples);
            assert_eq!(decode(&session, frame.id).samples, original.samples);
            let unit = session.sub_unit(frame.sub_units[0]).unwrap();
            assert_eq!(unit.kind, units::AAC_RAW_DATA_BLOCK);
            let expanded = audio::expanded_unit(&session, frame.id);
            assert_eq!(
                expanded.raw_bytes.as_ref(),
                &DEMO_AAC_ADTS[raw.payload_range.clone()]
            );
            assert_eq!(
                session
                    .sample_bytes(frame, MAX_PACKET_BYTES)
                    .unwrap()
                    .as_ref(),
                &DEMO_AAC_ADTS[raw.payload_range.clone()]
            );
        }
    }

    #[test]
    fn real_stereo_aac_matches_across_adts_flv_and_seeks() {
        let adts = adts();
        let mut continuous = AacDecoder::default();
        let reference: Vec<_> = adts
            .frames
            .iter()
            .map(|frame| continuous.decode_audio(&adts, frame.id).unwrap())
            .collect();
        let mut selected = AacDecoder::default();
        for (bytes, expected_count) in [
            (build_demo_flv_bytes(), 5),
            (crate::build_decodable_demo_flv_bytes(), 6),
        ] {
            let flv = analyzer_inputs::Inputs::from_bytes("tones.flv", bytes, None).unwrap();
            let audio: Vec<_> = flv
                .frames
                .iter()
                .filter(|f| f.kind == FrameKind::Audio)
                .map(|f| f.id)
                .collect();
            assert_eq!(audio.len(), expected_count);
            for (id, expected) in audio.into_iter().zip(&reference) {
                let actual = selected.decode_audio(&flv, id).unwrap();
                assert_eq!(actual.layout, expected.layout);
                assert_eq!(actual.sample_rate, expected.sample_rate);
                assert_eq!(actual.samples, expected.samples);
                let coded = flv.frame(id).unwrap().payload_range.start as u64 * 8;
                let probe = actual.probe.unwrap();
                assert_eq!(probe.fields, expected.probe.as_ref().unwrap().fields);
                assert_eq!(
                    probe.sources,
                    [analyzer_playback::AudioOrigin {
                        frame_id: id,
                        bits: coded..coded + 3
                    }]
                );
                let unit = flv.sub_units_of(id)[0];
                let stack = flv.resolve_lineage(analyzer_core::EntityAnchor::SubUnit(unit.id));
                let view = analyzer_core::inspect_lineage_node(&flv, stack.active_node().unwrap())
                    .unwrap();
                let field = view.tree.find_by_path("first_element.id_syn_ele").unwrap();
                assert_eq!(field.span.wire_bits(), 3);
                assert_eq!(
                    view.backing.local_byte((coded / 8) as usize),
                    Some(field.span.byte_range().start)
                );
                assert_seek_matches(&decode(&flv, id), expected);
            }
        }
        // Backwards and cross-source requests must not reuse a future overlap window.
        for index in [4, 2, 0, 6, 3, 7, 5, 1] {
            let seek = selected.decode_audio(&adts, FrameId(index)).unwrap();
            assert_seek_matches(&seek, &reference[index as usize]);
        }
    }

    fn assert_seek_matches(seek: &DecodedAudioChunk, expected: &DecodedAudioChunk) {
        assert_eq!(seek.sample_rate, expected.sample_rate);
        assert_eq!(seek.layout, expected.layout);
        assert_eq!(seek.samples.len(), expected.samples.len());
        assert!(
            seek.samples
                .iter()
                .zip(&expected.samples)
                .all(|(a, b)| (a - b).abs() < 1e-5)
        );
    }

    #[test]
    fn demo_levels_and_staggered_bursts_match_ffmpeg() {
        // (RMS, peak) per channel from independent FFmpeg f32le decoding.
        let levels = [
            [(0.388, 0.720), (0.167, 0.309)],
            [(0.127, 0.183), (0.459, 0.651)],
            [(0.3182, 0.774), (0.237, 0.575)],
            [(0.001, 0.012), (0.001, 0.002)],
            [(0.150, 0.818), (0.120, 0.667)],
            [(0.294, 0.685), (0.196, 0.472)],
            [(0.170, 0.241), (0.424, 0.600)],
            [(0.254, 0.360), (0.085, 0.121)],
        ];
        let session = adts();
        assert_eq!(session.frames.len(), levels.len());
        let mut decoder = AacDecoder::default();
        for (i, expected) in levels.into_iter().enumerate() {
            let chunk = decoder.decode_audio(&session, FrameId(i as u32)).unwrap();
            let analysis = chunk.analysis();
            assert_eq!(analysis.sample_rate, 48_000);
            assert_eq!(analysis.samples_per_channel, 1024);
            assert_eq!(analysis.channels.len(), 2);
            for (ch, (rms, peak)) in expected.into_iter().enumerate() {
                let actual = &analysis.channels[ch];
                assert!(
                    (actual.rms - rms).abs() < 0.005,
                    "frame {i}, channel {ch}, RMS {}",
                    actual.rms
                );
                assert!(
                    (actual.peak - peak).abs() < 0.02,
                    "frame {i}, channel {ch}, peak {}",
                    actual.peak
                );
                if i < 2 {
                    let hz = [[375., 1125.], [1500., 281.25]][i][ch];
                    assert!((actual.spectrum.peak_hz.unwrap() - hz).abs() < 3.);
                }
                if i == 4 {
                    // Locate each pulse in interleaved PCM, independent of the UI bins.
                    let (stereo, remainder) = chunk.samples.as_chunks::<2>();
                    assert!(remainder.is_empty());
                    let (pos, _) = stereo
                        .iter()
                        .enumerate()
                        .max_by(|(_, a), (_, b)| a[ch].abs().total_cmp(&b[ch].abs()))
                        .unwrap();
                    assert!(pos.abs_diff([256, 768][ch]) < 32);
                }
            }
        }
    }

    #[test]
    fn mono_silence_and_crc_header_produce_only_one_channel() {
        // A silent FFmpeg AAC-LC access unit, 44.1 kHz mono.
        for head in [
            &[0xff, 0xf1, 0x50, 0x40, 0x01, 0x7f, 0xfc][..],
            &[0xff, 0xf0, 0x50, 0x40, 0x01, 0xbf, 0xfc, 0x2a, 0x42][..],
        ] {
            let bytes = [head, &[1, 0x18, 0x20, 7]].concat();
            let session =
                analyzer_inputs::Inputs::from_bytes("silent.aac", bytes.into(), None).unwrap();
            let audio = decode(&session, FrameId(0));
            assert_eq!((audio.sample_rate, audio.layout.len()), (44_100, 1));
            assert_eq!(audio.samples, vec![0.; 1024]);
            let analysis = audio.analysis();
            assert_eq!(analysis.channels[0].peak, 0.0);
            assert_eq!(analysis.channels[0].rms, 0.0);
        }
    }

    #[test]
    fn adts_header_alone_cannot_configure_the_decoder() {
        let bytes = Bytes::from_static(&[0xff, 0xf1, 0x4c, 0x80, 0, 0xff, 0xfc]);
        let session =
            analyzer_inputs::Inputs::from_bytes("empty.aac", bytes, Some("empty.aac".as_ref()))
                .unwrap();
        assert!(session.frames[0].is_corrupted);
        assert!(session.frames[0].payload_range.is_empty());
        let error = AacDecoder::default()
            .decode_audio(&session, FrameId(0))
            .unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<codec_aac::errors::AACCodecError>(&error),
            Some(codec_aac::errors::AACCodecError::InvalidSyntax(_))
        ));
    }

    #[test]
    fn a_multi_block_record_preserves_per_block_timing_sources_and_seek_history() {
        let original = adts();
        let first = &original.frames[0];
        let mut bytes = original
            .source
            .slice(first.byte_range.start..first.payload_range.start)
            .unwrap()
            .to_vec();
        let mut block_starts = Vec::new();
        for frame in original.frames.iter().take(3) {
            block_starts.push(bytes.len());
            bytes.extend_from_slice(original.source.slice(frame.payload_range.clone()).unwrap());
        }
        let size = bytes.len();
        bytes[3] = (bytes[3] & 0xfc) | ((size >> 11) as u8 & 3);
        bytes[4] = (size >> 3) as u8;
        bytes[5] = (bytes[5] & 31) | (((size & 7) as u8) << 5);
        bytes[6] = (bytes[6] & 0xfc) | 2;
        bytes.extend_from_slice(
            original
                .source
                .slice(original.frames[3].byte_range.start..original.source.as_slice().len())
                .unwrap(),
        );
        let source = analyzer_inputs::Inputs::from_bytes("three.aac", bytes.into(), None).unwrap();
        let id = FrameId(0);
        assert_eq!(source.audio_duration_us(id), Some(64_000));
        assert_eq!(ordinal(&source, &source.frames[1]), 3);
        let chunk = decode(&source, id);
        assert_eq!(chunk.samples.len(), 3 * 1024 * 2);
        let pcm = AacDecoder::default()
            .decode_request(&source, id, AudioPurpose::Pcm, &mut || false)
            .unwrap();
        assert!(pcm.probe.is_none());
        assert_eq!(pcm.samples, chunk.samples);
        let analysis = chunk.analysis();
        let probe = chunk.probe.unwrap();
        let view = audio::expanded_unit(&source, id);
        let mut sequential = AacDecoder::default();
        for (i, &start) in block_starts.iter().enumerate() {
            let window = analysis
                .region_page(Some(0), Some(i * 1024 + 512), 0, 1)
                .window
                .unwrap();
            assert!(window.first_sample >= i * 1024);
            assert_eq!(window.previous.is_some(), i != 0);
            if let Some(part) = window.previous {
                assert!(!part.sources.is_empty());
                assert!(part.sources.iter().all(|s| s.frame_id == id
                    && s.bits.start >= (block_starts[i - 1] * 8) as u64
                    && s.bits.end <= (start * 8) as u64));
            }
            let expected = sequential
                .decode_audio(&original, FrameId(i as u32))
                .unwrap();
            assert_eq!(&chunk.samples[i * 2048..(i + 1) * 2048], expected.samples);
            let src = &probe.sources[i];
            assert_eq!(src.bits, (start * 8) as u64..(start * 8 + 3) as u64);
            let block = view
                .tree
                .find_by_path(&format!("raw_data_blocks.block[{i}].raw_data_block"))
                .unwrap();
            assert_eq!(block.span.byte_range().start, start);
            assert!(
                probe
                    .regions
                    .iter()
                    .any(|region| region.label.starts_with(&format!("Block {i} · "))
                        && region.samples == (i * 1024..(i + 1) * 1024))
            );
        }
        let next = decode(&source, FrameId(1));
        assert_seek_matches(&next, &decode(&original, FrameId(3)));
        let tail = next
            .analysis()
            .region_page(Some(1), Some(512), 0, 1)
            .window
            .unwrap()
            .previous
            .unwrap();
        assert!(tail.sources.iter().all(|s| s.frame_id == id
            && s.bits.start >= (block_starts[2] * 8) as u64
            && s.bits.end <= (size * 8) as u64));
    }

    #[test]
    fn two_protected_blocks_do_not_expose_crc_words_as_audio() {
        // Independent CRC-16 for the ADTS header and two identical mono
        // silent single-channel elements. Each position includes its CRC.
        let data = Bytes::from_static(&[
            0xff, 0xf0, 0x50, 0x40, 0x02, 0xff, 0xfd, 0, 6, 0x25, 0x8d, 1, 0x18, 0x20, 7, 0xd1,
            0x87, 1, 0x18, 0x20, 7, 0xd1, 0x87,
        ]);
        let session =
            analyzer_inputs::Inputs::from_bytes("protected.aac", data.repeat(2).into(), None)
                .unwrap();
        let mut cursor = AacDecoder::default();
        let chunk = cursor.decode_audio(&session, FrameId(0)).unwrap();
        assert_eq!(chunk.samples, vec![0.; 2048]);
        let analysis = chunk.analysis();
        let second = analysis
            .region_page(Some(0), Some(1024), 0, 1)
            .window
            .unwrap();
        let prev = second.previous.unwrap();
        assert_eq!(prev.value, 0.);
        assert!(
            prev.sources
                .iter()
                .all(|s| s.frame_id == FrameId(0) && s.bits.start >= 88 && s.bits.end <= 120)
        );
        assert!(second.current.sources.iter().any(|s| s.bits == (106..107)));
        assert!(
            second
                .current
                .sources
                .iter()
                .all(|s| s.bits == (106..107) || s.bits.start >= 136 && s.bits.end <= 168)
        );
        let probe = chunk.probe.unwrap();
        assert_eq!(probe.sources[0].bits, 88..91);
        assert_eq!(probe.sources[1].bits, 136..139);
        let view = audio::expanded_unit(&session, FrameId(0));
        let crc = view
            .tree
            .find_by_path("block[1].raw_data_block_crc")
            .unwrap();
        assert_eq!(crc.span.byte_range(), 21..23);
        assert!(
            probe
                .regions
                .iter()
                .flat_map(|r| &r.sources)
                .all(|src| src.bits.end <= 120 || src.bits.start >= 136 && src.bits.end <= 168)
        );

        // On the next input the first block inherits the final coded
        // block of the previous record, excluding both of its CRC words.
        let next = cursor.decode_audio(&session, FrameId(1)).unwrap();
        let cold = decode(&session, FrameId(1));
        assert_eq!(
            next.probe.as_ref().unwrap().windows,
            cold.probe.unwrap().windows
        );
        let first = next
            .analysis()
            .region_page(Some(0), Some(0), 0, 1)
            .window
            .unwrap();
        let previous = first.previous.unwrap();
        assert!(!previous.sources.is_empty());
        assert!(
            previous
                .sources
                .iter()
                .all(|s| s.frame_id == FrameId(0) && s.bits.start >= 136 && s.bits.end <= 168)
        );
        let selector = analyzer_playback::AudioOrigin {
            frame_id: FrameId(0),
            bits: 154..155,
        };
        assert!(first.current.sources.contains(&selector));
        let base = (data.len() * 8) as u64;
        assert!(
            first
                .current
                .sources
                .iter()
                .any(|s| s.frame_id == FrameId(1))
        );
        assert!(first.current.sources.iter().all(|s| *s == selector
            || (s.frame_id == FrameId(1)
                && s.bits.start >= base + 88
                && s.bits.end <= base + 120)));
    }

    #[test]
    fn a_coupling_source_drives_two_declared_speakers_with_distinct_gains() {
        // PCE declares 5.1 and a dependent CCE. All six program inputs are
        // silent. The CCE feeds the front pair with unity and 2× gains.
        let frame = &[
            0xff, 0xf1, 0x4c, 0x0, 0x5, 0xdf, 0xfc, 0xa0, 0x99, 0x0, 0xa0, 0x40, 0x21, 0x10, 0x0,
            0x0, 0x0, 0xc8, 0x0, 0x1, 0x3, 0x20, 0x0, 0xc, 0x80, 0x0, 0x11, 0x32, 0x0, 0x0, 0xc8,
            0x0, 0x3, 0x6, 0x40, 0x0, 0x10, 0x4, 0x3b, 0xbc, 0x2, 0xc0, 0xa1, 0x8, 0x41, 0x9c,
        ];
        let session =
            analyzer_inputs::Inputs::from_bytes("coupling.aac", frame.repeat(4).into(), None)
                .unwrap();
        let view = audio::expanded_unit(&session, FrameId(0));
        let field = view
            .tree
            .find_by_path("gain_list[1].common_gain_element")
            .unwrap();
        let mut decoder = AacDecoder::default();
        let mut peaks = [0_f32; 6];
        for id in 0..4 {
            let chunk = decoder.decode_audio(&session, FrameId(id)).unwrap();
            assert_eq!(chunk.layout.len(), 6);
            for row in chunk.samples.as_chunks::<6>().0 {
                for (peak, &sample) in peaks.iter_mut().zip(row) {
                    *peak = peak.max(sample.abs());
                }
            }
            let probe = chunk.probe.as_ref().unwrap();
            let region = |label: &str| probe.regions.iter().find(|r| r.label == label).unwrap();
            assert_eq!(region("CCE 0 → FL").series[0].values, [1.]);
            let right = region("CCE 0 → FR");
            assert_eq!(right.series[0].values, [2.]);
            assert!(
                right
                    .fields
                    .contains(&("Coupling point", "After TNS".into()))
            );
            if id == 0 {
                let gain = field.span.start.to_wire_bits();
                assert!(right.sources.iter().any(|s| s.bits.contains(&gain)));
                for channel in 0..2 {
                    let page = chunk
                        .analysis()
                        .region_page(Some(channel), Some(512), 0, 16);
                    let cites = |s: &analyzer_playback::AudioOrigin| s.bits.contains(&gain);
                    assert_eq!(
                        page.indices
                            .iter()
                            .flat_map(|&i| &probe.regions[i].sources)
                            .any(cites),
                        channel == 1
                    );
                    assert_eq!(
                        page.window.unwrap().current.sources.iter().any(cites),
                        channel == 1
                    );
                }
            }
        }
        // Independent FFmpeg f32le peak measurements on the four records.
        assert!((peaks[0] - 0.1249906).abs() < 1e-6);
        assert!((peaks[1] - 0.2499812).abs() < 1e-6);
        assert_eq!(peaks[2..], [0.; 4]);
    }

    #[test]
    fn adts_program_applies_to_later_frames_and_stops_at_a_configuration_change() {
        // A stereo PCE, followed by a frame with channelConfiguration=0 and no PCE.
        // The same raw blocks are valid with a conventional stereo ADTS header.
        let mut bytes = DEMO_AAC_ADTS.to_vec();
        let header = codec_aac::adts::AdtsHeader::parse(&bytes).unwrap();
        let mut program = vec![0xa0, 0x98, 0x80, 0, 4, 0, 0];
        let first_len = header.aac_frame_length + program.len();
        let second_start = first_len;
        let third_start = second_start
            + codec_aac::adts::AdtsHeader::parse(&bytes[header.aac_frame_length..])
                .unwrap()
                .aac_frame_length;
        bytes.splice(
            header.payload_offset()..header.payload_offset(),
            program.drain(..),
        );
        bytes[3] = (first_len >> 11) as u8 & 3;
        bytes[4] = (first_len >> 3) as u8;
        bytes[5] = (bytes[5] & 31) | (((first_len & 7) as u8) << 5);
        bytes[second_start + 3] &= 0x3f;
        assert_eq!(
            codec_aac::adts::AdtsHeader::parse(&bytes[third_start..])
                .unwrap()
                .channel_configuration,
            2
        );
        let source =
            analyzer_inputs::Inputs::from_bytes("program.aac", bytes.into(), None).unwrap();
        let reference = adts();
        assert_eq!(source.tracks[0].channels, Some(2));
        for id in [FrameId(0), FrameId(1)] {
            assert_eq!(source.audio_properties(id).unwrap().channels, Some(2));
            let asc = config(&source, &source.frames[id.0 as usize]).unwrap();
            assert_eq!(checked_config(&asc).unwrap().layout(), 0);
            assert_seek_matches(&decode(&source, id), &decode(&reference, id));
        }
        assert!(analyzer_inputs::effective_audio_config(&source, FrameId(2)).is_none());
        let view = audio::expanded_unit(&source, FrameId(0));
        assert!(
            view.tree
                .nodes
                .iter()
                .any(|n| n.display_name() == "program_config_element")
        );
    }

    #[test]
    fn adts_decoder_checks_frame_boundaries_and_rejects_damaged_headers() {
        let session = adts();
        let mut frame = session.frames[0].clone();
        assert_eq!(&config(&session, &frame).unwrap()[..], &[0x11, 0x90]);
        frame.payload_range.start -= 1;
        assert!(matches!(
            config(&session, &frame),
            Err(AudioIssue::AdtsRange)
        ));
        let mut marked = session.frames[0].clone();
        marked.is_corrupted = true;
        assert!(matches!(
            config(&session, &marked),
            Err(AudioIssue::Damaged)
        ));
        let protected = Bytes::from_static(&[
            0xff, 0xf0, 0x4c, 0x80, 2, 0x3f, 0xfd, 0, 3, 0, 1, 0xe0, 0, 2, 0xe0, 0, 3,
        ]);
        let pce = Bytes::from_static(&[0xff, 0xf1, 0x4c, 0, 1, 0x3f, 0xfc, 0xa0, 0]);
        let bad_crc = analyzer_inputs::Inputs::from_bytes("checksum.aac", protected, None).unwrap();
        let error = AacDecoder::default()
            .decode_audio(&bad_crc, FrameId(0))
            .unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<codec_aac::decode::DecodeError>(&error),
            Some(codec_aac::decode::DecodeError::Checksum { .. })
        ));
        let bad_pce = analyzer_inputs::Inputs::from_bytes("layout.aac", pce, None).unwrap();
        assert!(matches!(
            config(&bad_pce, &bad_pce.frames[0]),
            Err(AudioIssue::Damaged)
        ));
    }

    #[test]
    fn malformed_header_and_backend_failure_keep_their_sources_and_sample_context() {
        use codec_aac::decode::DecodeError as BackendError;
        use codec_aac::errors::AACCodecError;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let source = adts();
        let original = source.frames[1].byte_range.clone();
        let mut decoder = AacDecoder::default();
        // Truncation can occur in the fixed header or after a complete header.
        for end in [original.start + 2, original.end - 1] {
            let bytes = Bytes::from_static(&DEMO_AAC_ADTS[..end]);
            let truncated =
                analyzer_inputs::Inputs::from_bytes("private.aac", bytes, None).unwrap();
            assert!(truncated.frames[1].is_corrupted);
            let error = decoder.decode_audio(&truncated, FrameId(1)).unwrap_err();
            assert!(matches!(error, DecodeError::DecoderFailed(_)));
            assert!(find_source::<AACCodecError>(&error).is_some());
            assert!(find_source::<wire_codec::WireCodecError>(&error).is_some());
            let report = DiagnosticReport::capture(&error);
            assert_eq!(report.code(), "wire.unexpected_eof");
            assert!(report.to_string().contains("stage=aac.config"));
            assert!(report.to_string().contains("frame_id=1"));
            assert!(
                report
                    .to_string()
                    .contains(&format!("offset={}", original.start))
            );
            assert!(decoder.active.is_none());
        }

        // An early ID_END cannot satisfy the two declared channels.
        let mut bytes = DEMO_AAC_ADTS.to_vec();
        bytes[source.frames[1].payload_range.start] = 0xe0;
        let broken =
            analyzer_inputs::Inputs::from_bytes("private.aac", bytes.into(), None).unwrap();
        decoder.decode_audio(&broken, FrameId(0)).unwrap();
        let error = decoder.decode_audio(&broken, FrameId(1)).unwrap_err();
        assert!(matches!(
            find_source::<BackendError>(&error),
            Some(BackendError::Layout {
                bit: 0,
                channels: 2
            })
        ));
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "aac.channel_layout");
        assert!(report.to_string().contains("stage=aac.decode"));
        assert!(report.to_string().contains("rate_hz=48000"));
        assert!(report.to_string().contains("channels=2"));
        assert!(report.to_string().contains("frame_id=1"));
        let rendered = format!("{error} {error:?} {report}");
        assert!(!rendered.contains("private.aac"));
        assert!(decoder.active.is_none());
        // A failed warm-up is a prediction boundary, not a failed selection.
        decoder.decode_audio(&broken, FrameId(2)).unwrap();
    }

    #[test]
    fn damaged_flv_asc_retains_the_indexers_cause_and_header_location() {
        use codec_aac::errors::AACCodecError;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let bytes = build_demo_flv_bytes();
        let mut original =
            analyzer_inputs::Inputs::from_bytes("demo.flv", bytes.clone(), None).unwrap();
        let first = original
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap();
        let header = original.config_before(first.track_id, first.id).unwrap();
        let id = first.id;
        let header_id = header.id;
        let range = header.payload_range.clone();
        let mut damaged = bytes.to_vec();
        // Channel configuration zero requires a program config element in the ASC.
        damaged[range.clone()].copy_from_slice(&[0x11, 0x80]);
        let source =
            analyzer_inputs::Inputs::from_bytes("private.flv", damaged.into(), None).unwrap();
        assert!(source.frame(header_id).unwrap().is_corrupted);
        let mut decoder = AacDecoder::default();
        let error = decoder.decode_audio(&source, id).unwrap_err();
        assert!(matches!(error, DecodeError::DecoderFailed(_)));
        assert!(find_source::<AACCodecError>(&error).is_some());
        assert!(find_source::<wire_codec::WireCodecError>(&error).is_some());
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "wire.unexpected_eof");
        let text = report.to_string();
        assert!(text.contains("stage=aac.config"));
        assert!(text.contains(&format!("frame_id={}", id.0)));
        assert!(text.contains(&format!("header_id={}", header_id.0)));
        assert!(text.contains(&format!("offset={}", range.start)));
        assert!(!format!("{error} {error:?} {text}").contains("private.flv"));

        // Independent damage remains fatal even if the ASC itself parses.
        original.frames[header_id.0 as usize].is_corrupted = true;
        let error = decoder.decode_audio(&original, id).unwrap_err();
        assert_eq!(
            DiagnosticReport::capture(&error).code(),
            "audio.invalid_header"
        );
        assert!(decoder.active.is_none());
    }

    #[test]
    fn truncated_aac_object_keeps_the_parser_error_and_unsupported_classification() {
        use codec_aac::errors::AACCodecError;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let source = adts();
        // Object type 31 requires a six-bit extension after the five-bit prefix.
        let Err(issue) = open_decoder(&[0xf8]) else {
            panic!("expected a truncated audio object type");
        };
        let error = issue.at(&source.frames[0], "aac.open");
        assert!(matches!(error, DecodeError::UnsupportedTrack(_)));
        assert!(matches!(
            find_source::<AACCodecError>(&error),
            Some(AACCodecError::Wire(
                wire_codec::WireCodecError::UnexpectedEof { .. }
            ))
        ));
        assert_eq!(
            DiagnosticReport::capture(&error).code(),
            "wire.unexpected_eof"
        );
    }

    #[test]
    fn invalid_or_unsupported_frames_never_return_cached_samples() {
        let mut decoder = AacDecoder::default();
        let good = adts();
        let audio = decoder.decode_audio(&good, FrameId(0)).unwrap();
        for mode in 0..4 {
            let mut bytes = DEMO_AAC_ADTS.to_vec();
            match mode {
                0 => bytes.truncate(12),                  // truncated packet
                1 => bytes[3] = (bytes[3] & 0x3f) | 0x40, // mono header on a stereo pair
                2 => bytes[6] |= 1,                       // multiple raw data blocks
                _ => bytes[7] = 0xe0,                     // raw_data_block with no channels
            }
            let damaged =
                analyzer_inputs::Inputs::from_bytes("bad.aac", bytes.into(), None).unwrap();
            assert!(decoder.decode_audio(&damaged, FrameId(0)).is_err());
        }
        assert!(decoder.decode_audio(&good, FrameId(999)).is_err());
        assert_eq!(decoder.decode_audio(&good, FrameId(0)).unwrap(), audio);
    }

    #[test]
    fn flv_uses_only_the_most_recent_preceding_sequence_header() {
        let bytes = build_demo_flv_bytes();
        let original =
            analyzer_inputs::Inputs::from_bytes("demo.flv", bytes.clone(), None).unwrap();
        let mut audio = original
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::Audio);
        let first = audio.next().unwrap();
        let next = audio.next().unwrap();
        let config = original
            .frame(original.track_configs(first.track_id)[0])
            .unwrap();
        let mut changed = bytes.to_vec();
        // Place an incompatible config immediately before the second audio tag.
        let mut header = bytes[config.byte_range.start..config.byte_range.end + 4].to_vec();
        header[config.payload_range.start - config.byte_range.start + 1] = 0x88; // mono ASC on a stereo pair
        changed.splice(next.byte_range.start..next.byte_range.start, header);
        let updated =
            analyzer_inputs::Inputs::from_bytes("updated.flv", changed.into(), None).unwrap();
        let mut decoder = AacDecoder::default();
        assert_eq!(
            decoder.decode_audio(&updated, first.id).unwrap(),
            decode(&original, first.id)
        );
        assert!(
            decoder
                .decode_audio(&updated, FrameId(next.id.0 + 1))
                .is_err()
        );
        assert!(decoder.decode_audio(&updated, config.id).is_err());

        let mut missing = bytes.to_vec();
        missing.drain(config.byte_range.start..config.byte_range.end + 4);
        let no_header =
            analyzer_inputs::Inputs::from_bytes("missing.flv", missing.into(), None).unwrap();
        let first = no_header
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap();
        assert!(decoder.decode_audio(&no_header, first.id).is_err());
    }

    #[test]
    fn analysis_keeps_channel_order_and_exact_sample_positions() {
        let mut samples = vec![0.; 2 * 513];
        samples[0] = -0.8;
        samples[1025] = 0.9;
        let audio = DecodedAudioChunk {
            gaps: Vec::new(),
            sample_rate: 48_000,
            layout: analyzer_playback::ChannelLayout::stereo(),
            probe: None,
            samples,
        };
        let analysis = audio.analysis();
        let left = &analysis.channels[0];
        let right = &analysis.channels[1];
        assert_eq!(left.samples.len(), 513);
        assert_eq!(right.samples.len(), 513);
        for (i, pair) in audio.samples.as_chunks::<2>().0.iter().enumerate() {
            assert_eq!(left.samples[i], pair[0]);
            assert_eq!(right.samples[i], pair[1]);
        }
        assert_eq!(right.samples[512], 0.9);
        assert_eq!((left.peak, right.peak), (0.8, 0.9));
        assert!((right.rms - 0.9 / 513_f32.sqrt()).abs() < 1e-6);
    }
}
