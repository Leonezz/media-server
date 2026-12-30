//! Tables 8.9–8.14. Parameters are predicted on their transmitted grid,
//! before interpolation or remapping onto the hybrid synthesis grid.

use wire_codec::{BitCursor, FieldSpec, SyntaxValue, WireSchema};

use super::{Cues, Data, DecodeError, Header, Input, books};

wire_codec::value_table! {
    IidMode, "aac.ps.iid_mode", media_standards::ISO_14496_3_2019, "8.6.4",
    [
        (Exact(0), Assigned, "Coarse, 10 bands", "Quantize intensity differences in 10 bands using coarse steps."),
        (Exact(1), Assigned, "Coarse, 20 bands", "Quantize intensity differences in 20 bands using coarse steps."),
        (Exact(2), Assigned, "Coarse, 34 bands", "Quantize intensity differences in 34 bands using coarse steps."),
        (Exact(3), Assigned, "Fine, 10 bands", "Quantize intensity differences in 10 bands using fine steps."),
        (Exact(4), Assigned, "Fine, 20 bands", "Quantize intensity differences in 20 bands using fine steps."),
        (Exact(5), Assigned, "Fine, 34 bands", "Quantize intensity differences in 34 bands using fine steps."),
        (Range(6, 7), Reserved, "Reserved", "Reserved IID mode."),
    ]
}

wire_codec::value_table! {
    IccMode, "aac.ps.icc_mode", media_standards::ISO_14496_3_2019, "8.6.4",
    [
        (Exact(0), Assigned, "Mode A, 10 bands", "Apply stereo mixing mode A with 10 coherence bands."),
        (Exact(1), Assigned, "Mode A, 20 bands", "Apply stereo mixing mode A with 20 coherence bands."),
        (Exact(2), Assigned, "Mode A, 34 bands", "Apply stereo mixing mode A with 34 coherence bands."),
        (Exact(3), Assigned, "Mode B, 10 bands", "Apply stereo mixing mode B with 10 coherence bands."),
        (Exact(4), Assigned, "Mode B, 20 bands", "Apply stereo mixing mode B with 20 coherence bands."),
        (Exact(5), Assigned, "Mode B, 34 bands", "Apply stereo mixing mode B with 34 coherence bands."),
        (Range(6, 7), Reserved, "Reserved", "Reserved ICC mode."),
    ]
}

wire_codec::value_table! {
    FrameClass, "aac.ps.frame_class", media_standards::ISO_14496_3_2019, "8.6.4",
    [
        (Exact(0), Assigned, "Fixed", "Distribute the envelopes evenly over the frame."),
        (Exact(1), Assigned, "Variable", "Read an explicit end border for each envelope."),
    ]
}

wire_codec::value_table! {
    PsExtension, "aac.ps.ps_extension_id", media_standards::ISO_14496_3_2019, "8.6.4",
    [
        (Exact(0), Assigned, "IPD/OPD", "Phase extension carrying the IPD and OPD enable flag and optional phase cues."),
        (Range(1, 3), Reserved, "Reserved", "Reserved parametric stereo extension identifiers."),
    ]
}

/// Parametric Stereo side-information payload (ps_data()) and extensions carried inside SBR.
#[derive(WireSchema)]
#[wire(
    id = "parametric_stereo",
    spec = media_standards::ISO_14496_3_2019,
    syntax = "8.4",
    semantics = "8.6.4"
)]
#[wire_transient(
    enable_ps_header,
    domain = Flag,
    doc = "1-bit flag indicating a new PS configuration header (IID/ICC modes and extension enable) follows."
)]
#[wire_transient(
    enable_iid,
    domain = Flag,
    doc = "1-bit flag enabling Inter-channel Intensity Difference (IID) parameter transmission."
)]
#[wire_transient(
    iid_mode,
    values = IidMode,
    constraint = "8.6.4",
    note = "Valid range 0..=5: mode % 3 selects 10/20/34 bands; modes 0..=2 use coarse quantization, 3..=5 use fine quantization.",
    doc = "3-bit IID frequency resolution and quantization step selector."
)]
#[wire_transient(
    enable_icc,
    domain = Flag,
    doc = "1-bit flag enabling Inter-channel Coherence (ICC) parameter transmission."
)]
#[wire_transient(
    icc_mode,
    values = IccMode,
    constraint = "8.6.4",
    note = "Valid range 0..=5: mode % 3 selects 10/20/34 bands; modes 0..=2 use mixing mode A, 3..=5 use mixing mode B.",
    doc = "3-bit ICC frequency resolution and stereo mixing mode selector."
)]
#[wire_transient(
    enable_ext,
    domain = Flag,
    doc = "1-bit flag indicating a PS extension container (carrying optional IPD/OPD phase cues) follows."
)]
#[wire_transient(
    frame_class,
    values = FrameClass,
    doc = "1-bit PS time-envelope framing selector: 0 for fixed equal-length envelopes, 1 for explicit variable borders."
)]
#[wire_transient(
    num_env_idx,
    domain = Contextual,
    note = "Fixed class maps 0..=3 to 0, 1, 2, or 4 envelopes; variable class maps 0..=3 to 1..=4 envelopes.",
    doc = "2-bit PS envelope count selector interpreted according to frame_class."
)]
#[wire_scope(border, doc = "One variable PS envelope stop-border entry.")]
#[wire_transient(
    border_position,
    domain = Numeric,
    unit = "slots",
    constraint = "8.6.4",
    note = "Actual stop slot is value + 1; must strictly increase and not exceed the frame's hybrid QMF slots.",
    doc = "5-bit ending QMF time-slot index minus 1 for a variable-class PS envelope."
)]
#[wire_scope(
    iid_data,
    doc = "Differentially Huffman-coded IID cue vector for one PS envelope."
)]
#[wire_scope(
    icc_data,
    doc = "Differentially Huffman-coded ICC cue vector for one PS envelope."
)]
#[wire_scope(
    ipd_data,
    doc = "Differentially Huffman-coded Inter-channel Phase Difference (IPD) cue vector for one PS envelope."
)]
#[wire_scope(
    opd_data,
    doc = "Differentially Huffman-coded Overall Phase Difference (OPD) cue vector for one PS envelope."
)]
#[wire_transient(
    iid_dt,
    domain = Flag,
    doc = "1-bit differential coding direction for an IID envelope: 0 for frequency-differential, 1 for time-differential."
)]
#[wire_transient(
    icc_dt,
    domain = Flag,
    doc = "1-bit differential coding direction for an ICC envelope: 0 for frequency-differential, 1 for time-differential."
)]
#[wire_transient(
    ipd_dt,
    domain = Flag,
    doc = "1-bit differential coding direction for an IPD envelope: 0 for frequency-differential, 1 for time-differential."
)]
#[wire_transient(
    opd_dt,
    domain = Flag,
    doc = "1-bit differential coding direction for an OPD envelope: 0 for frequency-differential, 1 for time-differential."
)]
#[wire_scope(
    parameter,
    doc = "One parameter band's Huffman codeword and reconstructed index."
)]
#[wire_transient(
    bs_codeword,
    domain = Contextual,
    binary,
    doc = "The cue type (IID/ICC/IPD/OPD), IID quantization and differential direction select the Huffman book for this codeword."
)]
#[wire_computed(
    delta,
    domain = Numeric,
    doc = "Signed differential step decoded from bs_codeword using the active PS parameter and coding-direction Huffman book."
)]
#[wire_computed(
    index,
    domain = Contextual,
    doc = "Reconstructed quantized PS parameter index (predictor + delta; wrapped modulo 8 for IPD/OPD; checked within -7..=7 coarse IID, -15..=15 fine IID, or 0..=7 ICC/IPD/OPD)."
)]
#[wire_transient(
    ps_extension_size,
    domain = Numeric,
    unit = "bytes",
    doc = "4-bit byte length of the PS extension container (15 adds an 8-bit esc_count)."
)]
#[wire_transient(
    esc_count,
    domain = Numeric,
    unit = "bytes",
    doc = "8-bit escape length added to ps_extension_size when ps_extension_size equals 15."
)]
#[wire_scope(
    ps_extension,
    doc = "One typed extension payload inside the PS extension container."
)]
#[wire_transient(
    ps_extension_id,
    values = PsExtension,
    note = "0 carries IPD/OPD phase parameter data; other IDs are reserved.",
    doc = "2-bit PS extension type identifier."
)]
#[wire_transient(
    enable_ipdopd,
    domain = Flag,
    doc = "1-bit flag enabling IPD and OPD phase parameter vectors inside ps_extension_id == 0 (requires enable_iid)."
)]
#[wire_transient(
    reserved_ps,
    domain = Reserved,
    constraint = "8.6.4",
    note = "Must be 0.",
    doc = "1-bit reserved flag trailing ps_extension_id == 0."
)]
#[wire_transient(
    reserved_extension,
    domain = Reserved,
    binary,
    doc = "Reserved PS extension bits skipped to the end of the extension byte budget for ps_extension_id != 0."
)]
#[wire_transient(
    fill_bits,
    domain = Reserved,
    binary,
    doc = "Trailing alignment bits padding the PS extension container to a byte boundary."
)]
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
