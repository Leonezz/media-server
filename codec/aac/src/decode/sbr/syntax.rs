//! Tables 4.62–4.74. The enclosing FIL and every nested extension own a
//! bit budget. Entropy decoding never borrows a bit from a later element.

use wire_codec::{BitCursor, FieldSpec, SyntaxValue, WireSchema};

use super::{
    Bands, DecodeError, Grid, Input, Packet, Payload, PendingSbr, SbrHeader, SbrStartup,
    tables::DELTAS,
};

#[derive(WireSchema)]
#[wire_transient(bs_sbr_crc_bits, hex)]
#[wire_transient(bs_header_flag)]
#[wire_scope(unresolved_sbr_data)]
#[wire_transient(unresolved_bits, binary)]
#[wire_scope(sbr_header)]
#[wire_transient(bs_data_extra)]
#[wire_scope(extra)]
#[wire_transient(bs_reserved)]
#[wire_transient(bs_coupling)]
#[wire_scope(sbr_grid)]
#[wire_scope(sbr_dtdf)]
#[wire_scope(envelope)]
#[wire_scope(noise)]
#[wire_transient(bs_df_env)]
#[wire_transient(bs_df_noise)]
#[wire_scope(sbr_invf)]
#[wire_scope(band)]
#[wire_transient(bs_invf_mode)]
#[wire_scope(sbr_envelope)]
#[wire_scope(sbr_noise)]
#[wire_transient(bs_env_start_value_level)]
#[wire_transient(bs_env_start_value_balance)]
#[wire_transient(bs_noise_start_value_level)]
#[wire_transient(bs_noise_start_value_balance)]
#[wire_transient(bs_codeword, binary)]
#[wire_computed(delta)]
#[wire_computed(scalefactor)]
#[wire_scope(sbr_sinusoidal_coding)]
#[wire_transient(bs_add_harmonic_flag)]
#[wire_transient(bs_add_harmonic)]
#[wire_transient(bs_extended_data)]
#[wire_transient(bs_extension_size)]
#[wire_transient(bs_esc_count)]
#[wire_scope(sbr_extension)]
#[wire_transient(bs_extension_id)]
#[wire_scope(ps_data)]
#[wire_transient(reserved_extension, binary)]
#[wire_transient(bs_fill_bits, binary)]
struct Fields;

pub(in crate::decode) fn read(
    b: &mut impl BitCursor,
    r: &mut Input<'_>,
    channel: u8,
    pair: bool,
    crc: bool,
) -> Result<Payload, DecodeError> {
    let f = &Fields::F;
    let start = r.pos - 4;
    let history = r.history;
    let previous = |n: usize| history.previous(channel as usize + n);
    let checksum = if crc {
        Some(r.bits(b, f.bs_sbr_crc_bits, 10)? as u16)
    } else {
        None
    };
    let header = r.flag(b, f.bs_header_flag)?;
    if !header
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
        verify_crc(b, r, start, checksum)?;
        return Ok(Payload::Pending(PendingSbr {
            channels: channel..channel + 1 + u8::from(pair),
            bits: start..r.pos,
        }));
    }
    let (h, bands) = if header {
        b.scope(f.sbr_header, |b| {
            let extras = (r.lookahead() >> 16) & 3;
            let width = 16 + (extras >> 1) * 5 + (extras & 1) * 6;
            r.reserve(b, SbrHeader::F.bs_amp_res, width as usize)?;
            let h = SbrHeader::decode_bits_cursor(b)?;
            r.pos += width as usize;
            let rate = r.config.sample_rate() * 2;
            let Some(bands) = Bands::new(&h, rate) else {
                return Err(r.invalid(
                    b,
                    SbrHeader::F.bs_start_freq,
                    r.pos - width as usize + 1,
                    h.bs_start_freq,
                ));
            };
            Ok((h, bands))
        })?
    } else {
        let Some(prev) = previous(0) else {
            return Err(b.field_error(
                f.bs_header_flag,
                DecodeError::MissingHeader { bit: r.pos - 1 },
            ));
        };
        (prev.settings, prev.bands.clone())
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
                (0..bands.noise.len() - 1)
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
            for k in 0..bands.high.len() - 1 {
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
    let fill = (r.limit - r.pos) % 8;
    if fill != 0 {
        r.bits(b, f.bs_fill_bits, fill as u32)?;
    }
    verify_crc(b, r, start, checksum)?;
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
        // Figure 4.21 includes bs_header_flag and bs_fill_bits.
        let mut sum = crate::decode::checksum::Checksum::SBR;
        let body = start + 4 + 10..r.pos;
        sum.feed(r.data, body.clone(), body.len());
        sum.check(start + 4, actual)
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
    let mut size = r.read(b, f.bs_extension_size, 4)? as usize;
    if size == 15 {
        size += r.read(b, f.bs_esc_count, 8)? as usize;
    }
    r.reserve(b, f.bs_extension_size, size * 8)?;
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
                &current.bands.noise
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
                                            DecodeError::MissingHeader { bit: start },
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
                                    &prior.bands.noise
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
