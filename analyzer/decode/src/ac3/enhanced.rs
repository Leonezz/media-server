//! EC-3 access units contain a variable number of blocks and may also
//! carry dependent channels or other programmes. Only independent
//! substream 0 contributes samples to this preview.
use std::sync::Arc;

use analyzer_inputs::{MovieInventory, codecs::EAC3_ID};
use codec_ac3::{Eac3Config, Eac3Packet, decode::Eac3FrameBlocks};
use wire_codec::InspectOptions;

use super::*;

pub(super) fn decode(
    decoder: &mut Eac3Decoder,
    access: &Access<'_>,
    purpose: AudioPurpose,
) -> Result<DecodedAudioChunk, AudioIssue> {
    let bytes = access.bounded_bytes(Eac3Packet::MAX_BYTES)?;
    let config = if let Some(description) = access.session.mp4_description(access.frame.id) {
        let config = description.eac3_config().ok_or(AudioIssue::Configuration)?;
        Some(config)
    } else {
        None
    };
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
        .as_deref()
        .map(|blocks| probe(access, &packet, blocks, config, &layout).map(Arc::new))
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
    frames: &[Eac3FrameBlocks],
    config: Option<&Eac3Config>,
    layout: &ChannelLayout,
) -> Result<AudioProbe, AudioIssue> {
    let bsi = p.primary().bsi();
    let mut fields = vec![
        (
            "Output",
            "Independent substream 0 (primary programme)".to_owned(),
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
        fields.push(("Other substreams", "Indexed, excluded from PCM".to_owned()));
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
    let mut regions = Vec::new();
    for source in frames {
        regions.extend(block_regions(
            access,
            &source.blocks,
            source.first_block,
            bsi.acmod(),
            layout,
        )?);
    }
    let mut sources = Vec::new();
    for (frame, bytes) in p.frames().iter().zip(p.frame_ranges()) {
        if frame.is_primary() {
            sources.extend(access.origins(bytes.start * 8..bytes.end * 8)?);
        }
    }
    Ok(AudioProbe {
        title: "E-AC-3",
        fields,
        sources,
        regions,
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
        focus,
        cancelled,
        |_, bytes, _| {
            if unit.kind != units::EAC3_PACKET {
                return Err(AudioIssue::InvalidUnit);
            }
            let options = InspectOptions {
                arithmetic_focus: focus,
                ..InspectOptions::default()
            };
            let report = decoder()
                .into_program(Eac3Selection::default())
                .inspect_with_options(bytes, None, options);
            Ok((
                report.tree,
                report.parsed.err().map(|error| error.to_string()),
            ))
        },
    )
}
