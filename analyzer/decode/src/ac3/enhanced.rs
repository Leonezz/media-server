//! EC-3 access units contain a variable number of blocks and may also
//! carry dependent channels or other programmes. Keep the programme
//! choice stable through preroll, playback and analysis.
use std::sync::Arc;

use analyzer_inputs::{MovieInventory, codecs::EAC3_ID};
use codec_ac3::{
    Ac3Error, Eac3Config, Eac3Packet,
    decode::{EAC3_PREROLL_BLOCKS, Eac3BlockScan},
};
use wire_codec::{InspectOptions, WireInspectWith};

use super::*;

fn declaration<'a>(access: &Access<'a>) -> Result<Option<&'a Eac3Config>, AudioIssue> {
    access
        .session
        .mp4_description(access.frame.id)
        .map(|description| description.eac3_config().ok_or(AudioIssue::Configuration))
        .transpose()
}

/// Rebuild the bounded pre-noise and overlap history on a cold seek.
/// A packet may carry one to six blocks, including several time groups.
/// A missing programme starts a new run. A clock gap inside the required
/// history could hide an announcement, so it cannot serve as a cold start.
pub(super) fn preroll(
    decoder: &mut Eac3Decoder,
    access: &Access<'_>,
    cancelled: &mut dyn FnMut() -> bool,
) -> DecodeResult<()> {
    const STAGE: &str = "eac3.preroll";
    let mut history = Vec::new();
    let mut blocks = 0;
    while blocks < EAC3_PREROLL_BLOCKS {
        check(cancelled).map_err(|issue| issue.at(access.frame, STAGE))?;
        let Some(prior) = access
            .prior(history.len() + 1)
            .map_err(|e| e.at(access.frame, STAGE))?
        else {
            break;
        };
        let failed = |issue: AudioIssue| issue.at(prior.frame, STAGE);
        let bytes = prior.bounded_bytes(Eac3Packet::MAX_BYTES).map_err(failed)?;
        let packet = Eac3Packet::decode_exact(&bytes[..]).map_err(|e| failed(e.into()))?;
        // Check the nearest packet before trusting its duration or moving
        // past it. The syntax reader has already computed the CRC residues.
        packet.validate_crc().map_err(|e| failed(e.into()))?;
        let config = declaration(&prior).map_err(failed)?;
        if let Some(config) = config {
            packet
                .validate_config(config)
                .map_err(|e| failed(e.into()))?;
        }
        match decoder.selection().validate_program(&packet) {
            Ok(()) => blocks += usize::from(packet.blocks()),
            Err(Ac3Error::MissingProgram { .. }) => break,
            Err(e) => return Err(failed(e.into())),
        }
        // Retain only the session references. A fragmented sample may
        // require a separate allocation as large as an entire packet.
        history.push((prior, config));
    }
    for (prior, config) in history.into_iter().rev() {
        let failed = |issue: AudioIssue| issue.at(prior.frame, STAGE);
        check(cancelled).map_err(failed)?;
        let bytes = prior.bounded_bytes(Eac3Packet::MAX_BYTES).map_err(failed)?;
        decoder
            .decode_pcm(&bytes, config)
            .map_err(|e| failed(e.into()))?;
    }
    Ok(())
}

pub(super) fn decode(
    decoder: &mut Eac3Decoder,
    access: &Access<'_>,
    purpose: AudioPurpose,
) -> Result<DecodedAudioChunk, AudioIssue> {
    let bytes = access.bounded_bytes(Eac3Packet::MAX_BYTES)?;
    let config = declaration(access)?;
    let (packet, channels, samples, blocks) = match purpose {
        AudioPurpose::Pcm | AudioPurpose::Verify => {
            let pcm = decoder.decode_pcm(&bytes, config)?;
            (pcm.header, pcm.channels, pcm.samples, None)
        }
        AudioPurpose::Analysis => {
            let output = decoder.decode(&bytes, config)?;
            (
                output.packet,
                output.channels,
                output.samples,
                Some(output.frames),
            )
        }
    };
    let layout = speakers(&channels);
    let probe = blocks
        .map(|blocks| {
            probe(
                access,
                &packet,
                blocks,
                config,
                &layout,
                decoder.selection(),
            )
            .map(Arc::new)
        })
        .transpose()?;
    Ok(DecodedAudioChunk {
        layout,
        probe,
        gaps: Vec::new(),
        sample_rate: packet.sample_rate(),
        samples,
    })
}

fn probe(
    access: &Access<'_>,
    p: &Eac3Packet,
    frames: Vec<Eac3FrameBlocks>,
    config: Option<&Eac3Config>,
    layout: &ChannelLayout,
    selection: Eac3Selection,
) -> Result<AudioProbe, AudioIssue> {
    let selected = p.program(selection.id())?;
    let bsi = selected.independent().bsi();
    let mut fields = vec![
        (
            "Output",
            match selection {
                Eac3Selection::Independent(id) if id == codec_ac3::Eac3ProgramId::PRIMARY => {
                    "Independent substream 0 (primary programme)".to_owned()
                }
                Eac3Selection::Independent(id) => format!("Independent substream {}", id.get()),
                Eac3Selection::Complete(id) => format!(
                    "Programme {} with {} dependent substreams",
                    id.get(),
                    selected.dependents().len()
                ),
            },
        ),
        (
            "Independent programmes",
            p.independent_substreams().to_string(),
        ),
        ("Sync frames", p.frames().len().to_string()),
        ("Blocks per programme", p.blocks().to_string()),
        ("Block length", "256 samples".to_owned()),
        ("acmod", bsi.acmod().to_string()),
        ("lfeon", u8::from(bsi.lfeon).to_string()),
        ("bsid", bsi.bsid.to_string()),
        ("dialnorm", bsi.dialnorm.to_string()),
        ("CRC", "Verified for every sync frame".to_owned()),
    ];
    if let Some(c) = config {
        fields.push(("Declared data rate", format!("{} kb/s", c.data_rate_kbps())));
    }
    if p.frames().iter().any(|f| !f.is_primary()) {
        for program in p.programs() {
            // A mapping conflict in an unselected programme is useful evidence.
            // It must not make primary-only monitoring fail.
            let positions = match program.routes() {
                Ok(routes) => routes
                    .iter()
                    .map(|r| r.channel.symbol())
                    .collect::<Vec<_>>()
                    .join(", "),
                Err(error) => error.to_string(),
            };
            fields.push((
                "Programme layout",
                format!(
                    "ID {} · independent channels {} · dependent substreams {} · {}",
                    program.id().get(),
                    program.independent().channels(),
                    program.dependents().len(),
                    positions
                ),
            ));
        }
        if frames.len() != p.frames().len() {
            fields.push(("Other substreams", "Indexed, excluded from PCM".to_owned()));
        }
    }
    if let Some(index) = bsi
        .complexity_index_type_a
        .or_else(|| config.and_then(Eac3Config::complexity_index))
    {
        fields.push((
            "Extension type A",
            format!("Complexity {index} · no object rendering"),
        ));
    }
    let ranges = p.frame_ranges().collect::<Vec<_>>();
    let mut evidence = BlockEvidence::default();
    let mut sources = Vec::new();
    let mut corrected = false;
    for source in frames {
        if source.output_channels.iter().all(Option::is_none) {
            continue;
        }
        corrected |= source.blocks.iter().any(|block| {
            block
                .channels
                .iter()
                .zip(&source.output_channels)
                .any(|(ch, output)| output.is_some() && !ch.transient.is_empty())
        });
        let bytes = &ranges[source.frame];
        sources.extend(access.origins(bytes.start * 8..bytes.end * 8)?);
        append_blocks(
            &mut evidence,
            access,
            BlockSource::Enhanced {
                frame: source.frame,
                first_block: source.first_block,
                output_channels: &source.output_channels,
            },
            source.blocks,
            layout,
        )?;
    }
    Ok(AudioProbe {
        integer_pcm: None,
        truncated: false,
        synthesis: Some(if corrected {
            AudioSynthesis {
                transform: "Inverse MDCT, overlap-add and transient pre-noise time scaling",
                history: "In corrected intervals the measured terms are weighted original and delayed PCM. Each uses the unmodified overlap-add output.",
            }
        } else {
            AudioSynthesis {
                transform: "Inverse MDCT and overlap-add in 256-sample blocks",
                history: "The first block can use the preceding syncframe tail. Later blocks overlap the preceding block.",
            }
        }),
        title: "E-AC-3",
        fields,
        sources,
        regions: evidence.regions,
        windows: evidence.windows,
    })
}

pub(crate) fn inspect_unit(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<InspectView, FrameError> {
    audio::inspect(
        session,
        unit,
        EAC3_ID,
        Eac3Packet::MAX_BYTES,
        focus.clone(),
        cancelled,
        |_, bytes, cancelled| {
            if unit.kind != units::EAC3_PACKET {
                return Err(AudioIssue::InvalidUnit);
            }
            let options = InspectOptions {
                arithmetic_focus: focus,
                ..InspectOptions::default()
            };
            let report =
                Eac3Packet::inspect_bytes_with_options(bytes, Eac3BlockScan { cancelled }, options);
            let issue = match report.parsed {
                Ok(_) => None,
                Err(Ac3Error::Cancelled) => return Err(AudioIssue::Cancelled),
                Err(error) => Some(AudioIssue::from(error).inspection_message()),
            };
            Ok((report.tree, issue))
        },
    )
}
