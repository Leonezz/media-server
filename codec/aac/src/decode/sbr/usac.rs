//! USAC already has a complete, typed parse for both inspection and
//! synthesis. Reconstruct levels here without consuming a second bitstream.
//! ISO/IEC 23003-3:2020 §§7.5–7.6.
use super::{
    Channel, ChannelMode, Grid, Output, Packet, SbrHeaderSource, Settings, Synthesis, pvc, qmf,
    scale::{Coding, EnvelopeMemory, PredictionError},
};
use crate::{
    decode::usac::DecodeError,
    mpeg4_configuration::usac_specific_config::{FrameLength, UsacConfig},
    sbr::ScaleKind,
    usac_frame::{
        CoreElement, EnvelopeData, FrameElement, HeaderSource, Patching, SbrChannels, SbrGrid,
        SbrPrefix, SbrScaleFactors, SbrUpdate, UsacFrame,
    },
};

pub(in crate::decode) fn render_usac(
    config: &UsacConfig,
    frame: &UsacFrame,
    previous: &[Channel],
    core: &[f32],
    evidence_inputs_back: Option<usize>,
) -> Result<Output, DecodeError> {
    let bank = match config.frame_length() {
        FrameLength::Sbr2To1 => qmf::Bank::Standard,
        FrameLength::Sbr8To3 => qmf::Bank::Usac8To3,
        FrameLength::Sbr4To1 => qmf::Bank::Usac4To1,
        FrameLength::Core768 | FrameLength::Core1024 => {
            return Err(DecodeError::Layout);
        }
    };
    let channels = config.core_channels();
    let mut packets = Vec::with_capacity(channels);
    // An LFE (6.2.6) occupies a filterbank and a PCM channel but has
    // no SBR payload. Predictor indices must follow the core, not packets.
    let mut next = 0;
    for element in &frame.elements {
        let FrameElement::Channel { core, sbr, .. } = element else {
            continue;
        };
        next += match (&core.element, sbr.as_deref()) {
            (CoreElement::Lfe(_), None) => 1,
            (CoreElement::Single(_) | CoreElement::Pair { .. }, Some(prefix)) => {
                append_element(prefix, &core.bits, bank, previous, next, &mut packets)?
            }
            _ => return Err(DecodeError::Layout),
        };
    }
    if next != channels {
        return Err(DecodeError::Layout);
    }
    Synthesis {
        channels,
        bank,
        full_width: true,
        mode: ChannelMode::Elements,
        // Only the LD grid uses a startup frame index.
        frame_index: 0,
    }
    .render(previous, packets, core, evidence_inputs_back)
    .map_err(|super::NonFinite(channel)| DecodeError::NonFinite { channel })
}

fn append_element(
    prefix: &SbrPrefix,
    core_bits: &std::ops::Range<usize>,
    bank: qmf::Bank,
    previous: &[Channel],
    first_channel: usize,
    packets: &mut Vec<Packet>,
) -> Result<usize, DecodeError> {
    let bit = prefix.bits.start;
    let missing = || DecodeError::MissingHistory { bit };
    let info = prefix.update.parameters().ok_or_else(missing)?.info;
    let header = prefix.effective_header().ok_or_else(missing)?;
    let source = match prefix.update {
        SbrUpdate::Both {
            header: HeaderSource::Configured,
            ..
        } => SbrHeaderSource::Configuration,
        SbrUpdate::Both {
            header: HeaderSource::InBand(_),
            ..
        } => SbrHeaderSource::InBand,
        SbrUpdate::Reuse(_) | SbrUpdate::Info { .. } => SbrHeaderSource::PreviousFrame,
    };
    let settings = Settings {
        bands: header.band_parameters(info),
        coarse: info.bs_amp_res,
        preprocessing: info.bs_sbr_preprocessing,
        extra2: header.extra2,
    };
    let data = prefix.spectrum().ok_or_else(missing)?;
    let plans = prefix
        .channels
        .patching()
        .iter()
        .map(|mode| {
            match mode {
                Patching::Implicit | Patching::Conventional => {
                    data.frequencies.synthesis_bands(header.extra2)
                }
                Patching::Harmonic(parameters) => data
                    .frequencies
                    .harmonic_bands(header.extra2, parameters.sbr_pitch_in_bins),
            }
            .ok_or(DecodeError::SbrPatches { bit })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let payload = &data.payload;
    let coupled = matches!(prefix.channels, SbrChannels::Coupled(_));
    let packet_start = packets.len();
    for (side, envelopes) in payload.envelopes.iter().enumerate() {
        // The balance channel shares timing and inverse filtering, but
        // retains its own differential predictors and sinusoidal flags.
        let index = first_channel + side;
        let prior = previous.get(index).and_then(|ch| ch.last.as_ref());
        let grid_index = if coupled { 0 } else { side };
        let (grid, rows) = match (&data.timing.grids[grid_index], envelopes) {
            (SbrGrid::Envelope(raw), EnvelopeData::Bands(rows))
                if rows.len() == raw.high_resolution().len() =>
            {
                (
                    Grid::from_envelope(raw, settings.coarse, bank, |i| {
                        rows[i].bs_inter_temp_shape_mode
                    }),
                    rows.as_slice(),
                )
            }
            (SbrGrid::Pvc(timing), EnvelopeData::Pvc(envelope)) => (
                pvc::Plan::prepare(
                    info.bs_pvc_mode,
                    timing,
                    envelope,
                    payload.sinusoids[side].as_ref(),
                    bank,
                    prior,
                    bit,
                )?,
                &[][..],
            ),
            _ => return Err(DecodeError::Layout),
        };
        let mut packet = Packet::new(
            u8::try_from(index).map_err(|_| DecodeError::Layout)?,
            prefix.bits.clone(),
            source,
            coupled,
            settings,
            plans[grid_index].clone(),
            grid,
        );
        packet.lookahead = prefix.delays_core().then(|| core_bits.clone());
        packet
            .invf
            .clone_from(&data.inverse_filtering[grid_index].bs_invf_mode);
        packet.harmonics = payload.sinusoids[side].as_ref().map_or_else(
            || vec![false; data.frequencies.grid(true).len() - 1],
            |s| s.harmonics.bs_add_harmonic.clone(),
        );
        let coding = |kind| Coding::new(packet.grid.coarse, coupled && side != 0, kind);
        packet.levels = reconstruct(
            coding(ScaleKind::Envelope),
            &packet,
            prior,
            rows.iter().map(|e| &e.levels),
        )?;
        packet.floors = reconstruct(
            coding(ScaleKind::Noise),
            &packet,
            prior,
            payload.noise[side].iter(),
        )?;
        packets.push(packet);
    }
    let element = &mut packets[packet_start..];
    Packet::dequantize_element(element);
    // Only the single-channel syntax can switch to PVC (Table 47).
    if let [packet] = element
        && info.bs_pvc_mode.is_some()
    {
        let prior = previous.get(first_channel).and_then(|c| c.last.as_ref());
        packet.envelope_memory = Some(EnvelopeMemory::after(packet, prior));
        packet.levels.clear();
    }
    Ok(element.len())
}

fn reconstruct<'a>(
    coding: Coding,
    packet: &Packet,
    previous: Option<&Packet>,
    input: impl ExactSizeIterator<Item = &'a SbrScaleFactors>,
) -> Result<Vec<Vec<i16>>, DecodeError> {
    let bit = packet.bits.start;
    let channel = packet.channel;
    let mut rows = Vec::with_capacity(input.len());
    for (row, levels) in input.enumerate() {
        let edges = coding.borders(packet, row);
        let mut values = Vec::with_capacity(edges.len() - 1);
        let symbols = levels
            .start
            .map(|v| i16::from(v.value()))
            .into_iter()
            .chain(levels.bs_codeword.iter().copied());
        for (band, symbol) in symbols.enumerate() {
            let base = if levels.start.is_some() {
                values.last().copied().unwrap_or(0)
            } else {
                coding
                    .predict(packet, previous, &rows, edges[band])
                    .map_err(|err| match err {
                        PredictionError::Missing => DecodeError::MissingHistory { bit },
                        PredictionError::OutsideGrid(edge) => {
                            DecodeError::SbrPrediction { bit, channel, edge }
                        }
                    })?
            };
            let value = coding
                .resolve(base, symbol)
                .map_err(|value| DecodeError::SbrScale {
                    bit,
                    channel,
                    row,
                    band,
                    value,
                    kind: coding.kind(),
                })?;
            values.push(value);
        }
        rows.push(values);
    }
    Ok(rows)
}
