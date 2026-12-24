//! EC-3 access units contain a variable number of blocks and may also
//! carry dependent channels or other programmes. Only independent
//! substream 0 contributes samples to this preview.
use std::sync::Arc;

use analyzer_inputs::{MovieInventory, codecs::EAC3_ID};
use codec_ac3::{Eac3Config, Eac3Packet, decode::DecodedEac3Primary};
use wire_codec::InspectOptions;

use super::*;

pub(super) fn decode(
    decoder: &mut Decoder,
    access: &Access<'_>,
    purpose: AudioPurpose,
) -> Result<DecodedAudioChunk, AudioIssue> {
    let bytes = access.bounded_bytes(Eac3Packet::MAX_BYTES)?;
    let output = decoder.decode_eac3_primary(&bytes)?;
    let config = if let Some(description) = access.session.mp4_description(access.frame.id) {
        let config = description.eac3_config().ok_or(AudioIssue::Configuration)?;
        output.packet.validate_config(config)?;
        Some(config)
    } else {
        None
    };
    let layout = speakers(&output.channels);
    let probe = (purpose == AudioPurpose::Analysis)
        .then(|| probe(access, &output, config, &layout).map(Arc::new))
        .transpose()?;
    Ok(DecodedAudioChunk {
        layout,
        probe,
        gaps: Vec::new(),
        sample_rate: output.packet.sample_rate(),
        samples: output.samples,
    })
}

fn probe(
    access: &Access<'_>,
    output: &DecodedEac3Primary,
    config: Option<&Eac3Config>,
    layout: &ChannelLayout,
) -> Result<AudioProbe, AudioIssue> {
    let p = &output.packet;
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
        regions: block_regions(access, &output.blocks, bsi.acmod(), layout)?,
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
            let report = decoder().inspect_eac3_primary_with_options(bytes, options);
            Ok((
                report.tree,
                report.parsed.err().map(|error| error.to_string()),
            ))
        },
    )
}
