//! Tables 4.62–4.74. The enclosing FIL or ELD block and its extensions own a
//! bit budget. Entropy decoding never borrows a bit from a later element.

use wire_codec::{BitCursor, FieldSpec, SyntaxValue, WireSchema};

use super::{
    DecodeError, Grid, Input, Packet, Payload, PendingSbr, SbrHeader, SbrHeaderSource, SbrStartup,
    tables::DELTAS,
};
use crate::decode::SbrReference;

/// Syntax elements of sbr_extension_data() and nested SBR channel, envelope, noise, sinusoidal, and extension blocks.
#[derive(WireSchema)]
#[wire(
    id = "sbr",
    spec = media_standards::ISO_14496_3_2019,
    syntax = "4.4.2.8",
    semantics = "4.5.2.8"
)]
#[wire_transient(
    bs_sbr_crc_bits,
    hex,
    note = "Covers bs_header_flag through the SBR payload, including FIL fill bits but excluding any subsequent ELD data.",
    doc = "10-bit SBR payload CRC checksum."
)]
#[wire_transient(
    bs_header_flag,
    doc = "1-bit flag indicating a new sbr_header() is transmitted in this SBR frame."
)]
#[wire_scope(
    unresolved_sbr_data,
    local,
    doc = "SBR payload and fill bits whose syntax depends on unavailable frequency tables from an earlier header."
)]
#[wire_transient(
    unresolved_bits,
    binary,
    local,
    doc = "Contiguous raw bits within the unresolved SBR extension."
)]
#[wire_scope(
    sbr_header,
    doc = "SBR header (sbr_header()) updating frequency band tables and synthesis parameters."
)]
#[wire_transient(
    bs_data_extra,
    doc = "1-bit flag indicating 4 reserved bits per channel follow."
)]
#[wire_scope(
    extra,
    doc = "One channel's 4-bit bs_reserved field when bs_data_extra is 1."
)]
#[wire_transient(
    bs_reserved,
    doc = "4-bit reserved per-channel field present when bs_data_extra is 1."
)]
#[wire_transient(
    bs_coupling,
    doc = "1-bit CPE flag enabling channel-coupled SBR coding (channel 0 carries level, channel 1 carries balance)."
)]
#[wire_scope(
    sbr_grid,
    doc = "Time-frequency envelope grid (sbr_grid()) for one SBR channel (shared when bs_coupling is 1)."
)]
#[wire_scope(
    sbr_dtdf,
    doc = "Time/frequency differential coding direction flags (sbr_dtdf()) for one SBR channel."
)]
#[wire_scope(
    envelope,
    doc = "One SBR time envelope within sbr_dtdf or sbr_envelope."
)]
#[wire_scope(
    noise,
    doc = "One SBR noise-floor time segment within sbr_dtdf or sbr_noise."
)]
#[wire_transient(
    bs_df_env,
    doc = "1-bit differential coding direction for an SBR envelope: 0 for frequency-differential, 1 for time-differential."
)]
#[wire_transient(
    bs_df_noise,
    doc = "1-bit differential coding direction for an SBR noise floor: 0 for frequency-differential, 1 for time-differential."
)]
#[wire_scope(
    sbr_invf,
    clause = "4.6.18.6",
    doc = "Inverse filtering modes per noise-floor band (sbr_invf()) for one SBR channel."
)]
#[wire_scope(
    band,
    doc = "One frequency band inside sbr_invf, sbr_envelope, sbr_noise, or sbr_sinusoidal_coding."
)]
#[wire_transient(
    bs_invf_mode,
    clause = "4.6.18.6",
    note = "0=OFF, 1=LOW, 2=MID, 3=HIGH inverse filtering strength.",
    doc = "2-bit inverse filtering level selector for a noise-floor band."
)]
#[wire_scope(
    sbr_envelope,
    doc = "Huffman- and DPCM-coded SBR spectral envelope scalefactors (sbr_envelope())."
)]
#[wire_scope(
    sbr_noise,
    doc = "Huffman- and DPCM-coded SBR noise-floor level scalefactors (sbr_noise())."
)]
#[wire_transient(
    bs_env_start_value_level,
    doc = "6-bit (3 dB) or 7-bit (1.5 dB) initial absolute envelope level for frequency-differential band 0."
)]
#[wire_transient(
    bs_env_start_value_balance,
    doc = "5-bit (3 dB) or 6-bit (1.5 dB) initial absolute coupled-channel envelope balance (scaled by 2) for band 0."
)]
#[wire_transient(
    bs_noise_start_value_level,
    doc = "5-bit initial absolute noise-floor level for frequency-differential band 0."
)]
#[wire_transient(
    bs_noise_start_value_balance,
    doc = "5-bit initial absolute coupled-channel noise-floor balance (scaled by 2) for band 0."
)]
#[wire_transient(
    bs_codeword,
    binary,
    doc = "Huffman codeword from the selected SBR time/frequency level/balance table encoding a centered signed delta."
)]
#[wire_computed(
    delta,
    clause = "4.6.18",
    doc = "Signed Huffman-decoded differential step (centered around 0) from bs_codeword before applying the balance multiplier (2x for coupled balance, 1x for level)."
)]
#[wire_computed(
    scalefactor,
    clause = "4.6.18",
    doc = "Reconstructed quantized SBR envelope or noise-floor index: initial start value * multiplier for frequency-coded band 0, or predictor + multiplier * delta mapped from the prior envelope/band grid."
)]
#[wire_scope(
    sbr_sinusoidal_coding,
    doc = "Optional additional missing-harmonic sine flags per high-resolution band (sbr_sinusoidal_coding())."
)]
#[wire_transient(
    bs_add_harmonic_flag,
    doc = "1-bit flag indicating per-band additional sinusoidal flags follow."
)]
#[wire_transient(
    bs_add_harmonic,
    doc = "1-bit flag enabling an additional synthesized sine component in this high-resolution SBR band."
)]
#[wire_transient(
    bs_extended_data,
    doc = "1-bit flag indicating an SBR extension container (such as Parametric Stereo) follows."
)]
#[wire_transient(
    bs_extension_size,
    unit = "bytes",
    doc = "4-bit byte length of the SBR extension container (15 adds an 8-bit bs_esc_count)."
)]
#[wire_transient(
    bs_esc_count,
    unit = "bytes",
    doc = "8-bit escape length added to bs_extension_size when bs_extension_size equals 15."
)]
#[wire_scope(
    sbr_extension,
    doc = "One typed extension payload inside the SBR extension container."
)]
#[wire_transient(
    bs_extension_id,
    note = "2 identifies EXTENSION_ID_PS (Parametric Stereo).",
    doc = "2-bit SBR extension type identifier."
)]
#[wire_scope(
    ps_data,
    clause = "8.4",
    reference(spec = media_standards::ISO_14496_3_2019, clause = "8.6.4", role = semantics),
    doc = "Parametric Stereo side-information payload (ps_data()) carried under bs_extension_id == 2."
)]
#[wire_transient(
    reserved_extension,
    binary,
    doc = "Unrecognized or reserved SBR extension bits skipped to the end of the extension byte budget."
)]
#[wire_transient(
    bs_fill_bits,
    binary,
    doc = "Trailing alignment bits padding the SBR extension container or sbr_extension_data() to a byte boundary."
)]
struct Fields;

pub(in crate::decode) fn read(
    b: &mut impl BitCursor,
    r: &mut Input<'_>,
    channel: u8,
    pair: bool,
    crc: bool,
) -> Result<Payload, DecodeError> {
    read_payload(b, r, channel, pair, crc, Framing::Fill)
}

pub(in crate::decode) fn read_low_delay(
    b: &mut impl BitCursor,
    r: &mut Input<'_>,
    element: &crate::raw_data_block::low_delay::SbrElement,
) -> Result<Vec<Packet>, DecodeError> {
    match read_payload(
        b,
        r,
        element.channel,
        element.pair,
        element.crc,
        Framing::Eld(element.header),
    )? {
        Payload::Decoded(packets) => Ok(packets),
        Payload::Pending(_) => unreachable!("ELD entries have an ASC header"),
    }
}

#[derive(Clone, Copy)]
enum Framing {
    Fill,
    Eld(SbrHeader),
}

fn read_payload(
    b: &mut impl BitCursor,
    r: &mut Input<'_>,
    channel: u8,
    pair: bool,
    crc: bool,
    framing: Framing,
) -> Result<Payload, DecodeError> {
    let f = &Fields::F;
    let checksum_at = r.pos;
    let start = match framing {
        Framing::Fill => checksum_at - 4,
        Framing::Eld(_) => checksum_at,
    };
    let history = r.history;
    let previous = |n: usize| history.previous(channel as usize + n);
    let checksum = if crc {
        Some(r.bits(b, f.bs_sbr_crc_bits, 10)? as u16)
    } else {
        None
    };
    let header = r.flag(b, f.bs_header_flag)?;
    if !header
        && matches!(framing, Framing::Fill)
        && previous(0).is_none()
        && r.config.has_sbr()
        && history.startup() == SbrStartup::UseCore
    {
        // Without the frequency tables even the grid widths are unknown.
        // This extension owns the rest of the FIL, including its fill bits.
        b.scope(f.unresolved_sbr_data, |b| {
            while r.pos < r.limit {
                r.bits(b, f.unresolved_bits, (r.limit - r.pos).min(64) as u32)?;
            }
            Ok::<_, DecodeError>(())
        })?;
        verify_crc(b, r, checksum_at, checksum)?;
        return Ok(Payload::Pending(PendingSbr {
            channels: channel..channel + 1 + u8::from(pair),
            bits: start..r.pos,
        }));
    }
    let (h, bands, header) = if header {
        b.scope(f.sbr_header, |b| {
            let extras = (r.lookahead() >> 16) & 3;
            let width = 16 + (extras >> 1) * 5 + (extras & 1) * 6;
            r.reserve(b, SbrHeader::F.bs_amp_res, width as usize)?;
            let h = SbrHeader::decode_bits_cursor(b)?;
            r.pos += width as usize;
            let Some(bands) = h.frequency_bands(r.config.sample_rate()) else {
                return Err(r.invalid(
                    b,
                    SbrHeader::F.bs_start_freq,
                    r.pos - width as usize + 1,
                    h.bs_start_freq,
                ));
            };
            Ok((h, bands, SbrHeaderSource::InBand))
        })?
    } else if let Some(prev) = previous(0) {
        let source = match prev.header {
            SbrHeaderSource::Configuration => SbrHeaderSource::Configuration,
            _ => SbrHeaderSource::PreviousFrame,
        };
        (prev.settings, prev.bands.clone(), source)
    } else if let Framing::Eld(h) = framing
        && history.startup() != SbrStartup::RequireInBand
    {
        let bands = h
            .frequency_bands(r.config.sample_rate())
            .ok_or(crate::raw_data_block::AacCoreConfigError::LowDelaySbr)?;
        (h, bands, SbrHeaderSource::Configuration)
    } else {
        return Err(b.field_error(
            f.bs_header_flag,
            DecodeError::MissingHeader {
                bit: r.pos - 1,
                reference: SbrReference::FrequencyTables,
            },
        ));
    };
    let count = 1 + usize::from(pair);
    if r.flag(b, f.bs_data_extra)? {
        for i in 0..count {
            b.scope_indexed(f.extra, i as u32, |b| r.read(b, f.bs_reserved, 4))?;
        }
    }
    let coupled = pair && r.flag(b, f.bs_coupling)?;
    let mut channels: Vec<Packet> = Vec::with_capacity(count);
    for i in 0..count {
        let grid = if coupled && i == 1 {
            channels[0].grid.clone()
        } else {
            b.scope_indexed(f.sbr_grid, i as u32, |b| Grid::read(b, r, h.bs_amp_res))?
        };
        channels.push(Packet {
            channel: channel + i as u8,
            bits: start..r.limit,
            header,
            coupled,
            settings: h,
            grid,
            bands: bands.clone(),
            invf: Vec::new(),
            harmonics: Vec::new(),
            levels: Vec::new(),
            floors: Vec::new(),
            energy: Vec::new(),
            noise: Vec::new(),
            ps: None,
        });
    }
    let mut flags = Vec::with_capacity(count);
    for (i, ch) in channels.iter().enumerate() {
        flags.push(b.scope_indexed(f.sbr_dtdf, i as u32, |b| {
            let n = ch.grid.high.len();
            let mut dt = Vec::with_capacity(n + 2);
            for j in 0..n {
                dt.push(b.scope_indexed(f.envelope, j as u32, |b| r.flag(b, f.bs_df_env))?);
            }
            for j in 0..n.min(2) {
                dt.push(b.scope_indexed(f.noise, j as u32, |b| r.flag(b, f.bs_df_noise))?);
            }
            Ok::<_, DecodeError>(dt)
        })?);
    }
    for i in 0..count {
        channels[i].invf = if coupled && i == 1 {
            channels[0].invf.clone()
        } else {
            b.scope_indexed(f.sbr_invf, i as u32, |b| {
                (0..bands.noise_borders().len() - 1)
                    .map(|j| b.scope_indexed(f.band, j as u32, |b| r.read(b, f.bs_invf_mode, 2)))
                    .collect::<Result<Vec<_>, _>>()
            })?
        };
    }
    // In coupling mode the level channel is completed before either
    // balance grid. Otherwise both envelopes precede both noise grids.
    for step in 0..2 * count {
        let (index, noise) = if coupled {
            (step / 2, step % 2 == 1)
        } else {
            (step % count, step >= count)
        };
        let scope = if noise { f.sbr_noise } else { f.sbr_envelope };
        b.scope_indexed(scope, index as u32, |b| {
            let packet = &mut channels[index];
            let dt = &flags[index];
            let n = packet.grid.high.len();
            let flags = if noise { &dt[n..] } else { &dt[..n] };
            let coding = Coding::new(packet.grid.coarse, coupled && index == 1, noise);
            let rows = coding.read(b, r, flags, packet, previous(index))?;
            if noise {
                packet.floors = rows;
            } else {
                packet.levels = rows;
            }
            Ok::<_, DecodeError>(())
        })?;
    }
    for (i, ch) in channels.iter_mut().enumerate() {
        b.scope_indexed(f.sbr_sinusoidal_coding, i as u32, |b| {
            let present = r.flag(b, f.bs_add_harmonic_flag)?;
            for k in 0..bands.grid(true).len() - 1 {
                ch.harmonics.push(
                    present
                        && b.scope_indexed(f.band, k as u32, |b| r.flag(b, f.bs_add_harmonic))?,
                );
            }
            Ok::<_, DecodeError>(())
        })?;
    }
    if r.flag(b, f.bs_extended_data)? {
        channels[0].ps = extension(b, r, previous(0).and_then(|p| p.ps.as_ref()))?;
    }
    if matches!(framing, Framing::Fill) {
        let fill = (r.limit - r.pos) % 8;
        if fill != 0 {
            r.bits(b, f.bs_fill_bits, fill as u32)?;
        }
    }
    verify_crc(b, r, checksum_at, checksum)?;
    for ch in &mut channels {
        ch.bits.end = r.pos;
    }
    if coupled {
        let (level, balance) = channels.split_at_mut(1);
        level[0].dequantize();
        level[0].uncouple(&mut balance[0]);
    } else {
        for ch in &mut channels {
            ch.dequantize();
        }
    }
    Ok(Payload::Decoded(channels))
}

fn verify_crc(
    b: &mut impl BitCursor,
    r: &Input<'_>,
    start: usize,
    checksum: Option<u16>,
) -> Result<(), DecodeError> {
    if let Some(actual) = checksum {
        // Include bs_header_flag and any FIL alignment. ELD has no fill here.
        let mut sum = crate::decode::checksum::Checksum::SBR;
        let body = start + 10..r.pos;
        sum.feed(r.data, body.clone(), body.len());
        sum.check(start, actual)
            .map_err(|error| b.field_error(Fields::F.bs_sbr_crc_bits, error))?;
    }
    Ok(())
}

fn extension(
    b: &mut impl BitCursor,
    r: &mut Input<'_>,
    previous: Option<&super::ps::Data>,
) -> Result<Option<super::ps::Data>, DecodeError> {
    let f = &Fields::F;
    let size_bit = r.pos;
    let mut size = r.read(b, f.bs_extension_size, 4)? as usize;
    if size == 15 {
        size += r.read(b, f.bs_esc_count, 8)? as usize;
    }
    // FIL has a nested bound, while an unwrapped ELD payload can only
    // borrow from the physical block. Blame a complete impossible size on
    // its field and leave an incomplete size itself as a truncated read.
    if size * 8 > r.limit - r.pos || !b.has_bits(size * 8) {
        return Err(r.invalid(b, f.bs_extension_size, size_bit, size as i64));
    }
    let outer = r.limit;
    r.limit = r.pos + size * 8;
    let mut index = 0;
    let mut ps = None;
    while r.limit - r.pos >= 8 {
        b.scope_indexed(f.sbr_extension, index, |b| {
            let id = r.read(b, f.bs_extension_id, 2)?;
            if id == 2 {
                if ps.is_some() || !r.config.allows_ps() {
                    return Err(r.invalid(b, f.bs_extension_id, r.pos - 2, id));
                }
                ps = Some(b.scope(f.ps_data, |b| super::ps::read(b, r, previous))?);
            } else {
                while r.pos < r.limit {
                    r.bits(b, f.reserved_extension, (r.limit - r.pos).min(64) as u32)?;
                }
            }
            Ok(())
        })?;
        index += 1;
    }
    if r.limit > r.pos {
        r.bits(b, f.bs_fill_bits, (r.limit - r.pos) as u32)?;
    }
    r.limit = outer;
    Ok(ps)
}

struct Coding {
    absolute: FieldSpec,
    width: u32,
    books: [usize; 2],
    multiplier: i16,
    max: i16,
    noise: bool,
}

impl Coding {
    fn new(coarse: bool, balance: bool, noise: bool) -> Self {
        let f = &Fields::F;
        let absolute = match (noise, balance) {
            (true, true) => f.bs_noise_start_value_balance,
            (true, false) => f.bs_noise_start_value_level,
            (false, true) => f.bs_env_start_value_balance,
            (false, false) => f.bs_env_start_value_level,
        };
        let time = 4 * usize::from(coarse || noise) + 2 * usize::from(balance);
        Self {
            absolute,
            width: if noise {
                5
            } else {
                7 - u32::from(coarse) - u32::from(balance)
            },
            books: [
                time + 1,
                if noise {
                    8 + usize::from(balance)
                } else {
                    time
                },
            ],
            multiplier: if balance { 2 } else { 1 },
            max: if noise {
                if balance { 24 } else { 30 }
            } else if coarse {
                63
            } else {
                127
            },
            noise,
        }
    }

    fn read(
        &self,
        b: &mut impl BitCursor,
        r: &mut Input<'_>,
        flags: &[bool],
        current: &Packet,
        previous: Option<&Packet>,
    ) -> Result<Vec<Vec<i16>>, DecodeError> {
        let f = &Fields::F;
        let mut rows: Vec<Vec<i16>> = Vec::with_capacity(flags.len());
        let scope = if self.noise { f.noise } else { f.envelope };
        for (i, &time) in flags.iter().enumerate() {
            let grid = if self.noise {
                current.bands.noise_borders()
            } else {
                current.bands.grid(current.grid.high[i])
            };
            let row = b.scope_indexed(scope, i as u32, |b| {
                let mut row = Vec::with_capacity(grid.len() - 1);
                for (k, &edge) in grid[..grid.len() - 1].iter().enumerate() {
                    let value = b.scope_indexed(f.band, k as u32, |b| {
                        let start = r.pos;
                        let value = if k == 0 && !time {
                            i16::from(r.read(b, self.absolute, self.width)?) * self.multiplier
                        } else {
                            let predictor = if time {
                                let (prior, values, j) = if i != 0 {
                                    (current, &rows[i - 1], i - 1)
                                } else {
                                    let Some(packet) = previous else {
                                        return Err(b.field_error(
                                            f.bs_codeword,
                                            DecodeError::MissingHeader {
                                                bit: start,
                                                reference: SbrReference::Envelope,
                                            },
                                        ));
                                    };
                                    let prior = if self.noise {
                                        &packet.floors
                                    } else {
                                        &packet.levels
                                    };
                                    (packet, &prior[prior.len() - 1], prior.len() - 1)
                                };
                                let borders = if self.noise {
                                    prior.bands.noise_borders()
                                } else {
                                    prior.bands.grid(prior.grid.high[j])
                                };
                                let index = borders.partition_point(|&x| x <= edge);
                                if index == 0 || index > values.len() {
                                    return Err(r.invalid(b, f.bs_codeword, start, edge));
                                }
                                values[index - 1]
                            } else {
                                row[k - 1]
                            };
                            let book = &DELTAS[self.books[usize::from(time)]];
                            let (delta, width) = book.centered(r.lookahead());
                            r.bits(b, f.bs_codeword, width)?;
                            b.computed(f.delta, || (SyntaxValue::Int(delta.into()), None));
                            predictor + self.multiplier * delta
                        };
                        if !(0..=self.max).contains(&value) || value % self.multiplier != 0 {
                            let field = if k == 0 && !time {
                                self.absolute
                            } else {
                                f.bs_codeword
                            };
                            return Err(r.invalid(b, field, start, value));
                        }
                        b.computed(f.scalefactor, || (SyntaxValue::Int(value.into()), None));
                        Ok(value)
                    })?;
                    row.push(value);
                }
                Ok::<_, DecodeError>(row)
            })?;
            rows.push(row);
        }
        Ok(rows)
    }
}
