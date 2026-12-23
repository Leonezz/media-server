//! Tables 8.9–8.14. Parameters are predicted on their transmitted grid,
//! before interpolation or remapping onto the hybrid synthesis grid.

use wire_codec::{BitCursor, FieldSpec, SyntaxValue, WireSchema};

use super::{Cues, Data, DecodeError, Header, Input, books};

#[derive(WireSchema)]
#[wire(id = "parametric_stereo")]
#[wire_transient(enable_ps_header)]
#[wire_transient(enable_iid)]
#[wire_transient(iid_mode)]
#[wire_transient(enable_icc)]
#[wire_transient(icc_mode)]
#[wire_transient(enable_ext)]
#[wire_transient(frame_class)]
#[wire_transient(num_env_idx)]
#[wire_scope(border)]
#[wire_transient(border_position)]
#[wire_scope(iid_data)]
#[wire_scope(icc_data)]
#[wire_scope(ipd_data)]
#[wire_scope(opd_data)]
#[wire_transient(iid_dt)]
#[wire_transient(icc_dt)]
#[wire_transient(ipd_dt)]
#[wire_transient(opd_dt)]
#[wire_scope(parameter)]
#[wire_transient(bs_codeword, binary)]
#[wire_computed(delta)]
#[wire_computed(index)]
#[wire_transient(ps_extension_size)]
#[wire_transient(esc_count)]
#[wire_scope(ps_extension)]
#[wire_transient(ps_extension_id)]
#[wire_transient(enable_ipdopd)]
#[wire_transient(reserved_ps)]
#[wire_transient(reserved_extension, binary)]
#[wire_transient(fill_bits, binary)]
struct Fields;

fn mode(
    b: &mut impl BitCursor,
    r: &mut Input<'_>,
    enabled: FieldSpec,
    mode: FieldSpec,
) -> Result<Option<u8>, DecodeError> {
    if !r.flag(b, enabled)? {
        return Ok(None);
    }
    let v = r.read(b, mode, 3)?;
    if v > 5 {
        return Err(r.invalid(b, mode, r.pos - 3, v));
    }
    Ok(Some(v))
}

pub(in crate::decode::sbr) fn read(
    b: &mut impl BitCursor,
    r: &mut Input<'_>,
    previous: Option<&Data>,
) -> Result<Data, DecodeError> {
    let f = &Fields::F;
    let start = r.pos;
    let header = r.flag(b, f.enable_ps_header)?;
    let settings = if header {
        let iid = mode(b, r, f.enable_iid, f.iid_mode)?;
        let icc = mode(b, r, f.enable_icc, f.icc_mode)?;
        let extension = r.flag(b, f.enable_ext)?;
        let wide = if iid.is_none() && icc.is_none() {
            previous.is_some_and(|d| d.settings.wide)
        } else {
            [iid, icc].into_iter().flatten().any(|v| v % 3 == 2)
        };
        Header {
            iid,
            icc,
            extension,
            wide,
        }
    } else {
        let Some(prev) = previous else {
            return Err(b.field_error(
                f.enable_ps_header,
                DecodeError::MissingHeader { bit: start },
            ));
        };
        prev.settings
    };
    let variable = r.flag(b, f.frame_class)?;
    let code = r.read(b, f.num_env_idx, 2)? as usize;
    let n = if variable {
        code + 1
    } else {
        [0, 1, 2, 4][code]
    };
    let slots = r.config.samples_per_frame() / 32;
    let mut ends = Vec::with_capacity(n + 1);
    for i in 0..n {
        let end = if variable {
            b.scope_indexed(f.border, i as u32, |b| {
                let p = r.read(b, f.border_position, 5)? as usize + 1;
                if p > slots || ends.last().is_some_and(|&prev| p <= prev) {
                    return Err(r.invalid(b, f.border_position, r.pos - 5, p as i64 - 1));
                }
                Ok(p)
            })?
        } else {
            (i + 1) * slots / n
        };
        ends.push(end);
    }
    let last = previous.and_then(|v| v.cues.last());
    let mut cues = vec![Cues::default(); n];
    if let Some(mode) = settings.iid {
        let mut prior = last.map(|c| &*c.iid).unwrap_or_default();
        for (i, c) in cues.iter_mut().enumerate() {
            c.iid = b.scope_indexed(f.iid_data, i as u32, |b| {
                parameter(b, r, Param::Iid, mode, prior)
            })?;
            prior = &c.iid;
        }
    }
    if let Some(mode) = settings.icc {
        let mut prior = last.map(|c| &*c.icc).unwrap_or_default();
        for (i, c) in cues.iter_mut().enumerate() {
            c.icc = b.scope_indexed(f.icc_data, i as u32, |b| {
                parameter(b, r, Param::Icc, mode, prior)
            })?;
            prior = &c.icc;
        }
    }
    let phase = settings.extension && extension(b, r, settings.iid, &mut cues, last)?;
    if n == 0 {
        let mut held = last.cloned().unwrap_or_default();
        if settings.iid != previous.and_then(|d| d.settings.iid) {
            held.iid.clear();
        }
        if settings.icc != previous.and_then(|d| d.settings.icc) {
            held.icc.clear();
        }
        if !phase || held.iid.is_empty() {
            held.ipd.clear();
            held.opd.clear();
        }
        ends.push(slots);
        cues.push(held);
    }
    Ok(Data {
        bits: start..r.pos,
        header,
        settings,
        ends,
        cues,
        held: n == 0,
    })
}

fn extension(
    b: &mut impl BitCursor,
    r: &mut Input<'_>,
    iid: Option<u8>,
    cues: &mut [Cues],
    last: Option<&Cues>,
) -> Result<bool, DecodeError> {
    let f = &Fields::F;
    let mut count = r.read(b, f.ps_extension_size, 4)? as usize;
    if count == 15 {
        count += r.read(b, f.esc_count, 8)? as usize;
    }
    r.reserve(b, f.ps_extension_size, count * 8)?;
    let outer = r.limit;
    r.limit = r.pos + count * 8;
    let mut index = 0;
    let mut phase = None;
    while r.limit - r.pos >= 8 {
        b.scope_indexed(f.ps_extension, index, |b| {
            let id = r.read(b, f.ps_extension_id, 2)?;
            if id != 0 {
                while r.limit > r.pos {
                    r.bits(b, f.reserved_extension, (r.limit - r.pos).min(64) as u32)?;
                }
                return Ok(());
            }
            if phase.is_some() {
                return Err(r.invalid(b, f.ps_extension_id, r.pos - 2, id));
            }
            let enable = r.flag(b, f.enable_ipdopd)?;
            phase = Some(enable);
            if enable {
                let Some(mode) = iid else {
                    return Err(r.invalid(b, f.enable_ipdopd, r.pos - 1, 1));
                };
                let mut ipd = last.map(|v| &*v.ipd).unwrap_or_default();
                let mut opd = last.map(|v| &*v.opd).unwrap_or_default();
                for (i, c) in cues.iter_mut().enumerate() {
                    c.ipd = b.scope_indexed(f.ipd_data, i as u32, |b| {
                        parameter(b, r, Param::Ipd, mode, ipd)
                    })?;
                    c.opd = b.scope_indexed(f.opd_data, i as u32, |b| {
                        parameter(b, r, Param::Opd, mode, opd)
                    })?;
                    ipd = &c.ipd;
                    opd = &c.opd;
                }
            }
            if r.flag(b, f.reserved_ps)? {
                return Err(r.invalid(b, f.reserved_ps, r.pos - 1, 1));
            }
            Ok(())
        })?;
        index += 1;
    }
    if r.limit > r.pos {
        r.bits(b, f.fill_bits, (r.limit - r.pos) as u32)?;
    }
    r.limit = outer;
    Ok(phase.unwrap_or(false))
}

enum Param {
    Iid,
    Icc,
    Ipd,
    Opd,
}

fn parameter(
    b: &mut impl BitCursor,
    r: &mut Input<'_>,
    kind: Param,
    mode: u8,
    prior: &[i8],
) -> Result<Vec<i8>, DecodeError> {
    let f = &Fields::F;
    let (field, book, range) = match kind {
        Param::Iid if mode < 3 => (f.iid_dt, 0, -7..=7),
        Param::Iid => (f.iid_dt, 2, -15..=15),
        Param::Icc => (f.icc_dt, 4, 0..=7),
        Param::Ipd => (f.ipd_dt, 6, 0..=7),
        Param::Opd => (f.opd_dt, 8, 0..=7),
    };
    let time = r.flag(b, field)?;
    let count = if book >= 6 { [5, 11, 17] } else { [10, 20, 34] }[(mode % 3) as usize];
    if time && !prior.is_empty() && prior.len() != count {
        return Err(r.invalid(b, field, r.pos - 1, 1));
    }
    let mut row: Vec<i8> = Vec::with_capacity(count);
    for i in 0..count {
        let predictor = if time { prior.get(i) } else { row.last() }
            .copied()
            .unwrap_or(0);
        let value = b.scope_indexed(f.parameter, i as u32, |b| {
            let (delta, width) = books::symbol(book + usize::from(time), r.lookahead());
            r.bits(b, f.bs_codeword, width)?;
            b.computed(f.delta, || (SyntaxValue::Int(delta.into()), None));
            let mut value = predictor + delta;
            if book >= 6 {
                value &= 7;
            }
            if !range.contains(&value) {
                return Err(r.invalid(b, f.bs_codeword, r.pos - width as usize, value));
            }
            b.computed(f.index, || (SyntaxValue::Int(value.into()), None));
            Ok(value)
        })?;
        row.push(value);
    }
    Ok(row)
}
