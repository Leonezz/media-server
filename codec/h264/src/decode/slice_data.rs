//! Frame-picture slice_data(), macroblock_layer(), PCM and RBSP termination.

use wire_codec::{
    BitCursor, RbspBitCursor, SyntaxValue,
    inspect::{OwnedRbspBitReader, TracedBitSource},
};

use super::{
    DecodeError::{self, Invalid},
    Filter, Macroblock, Method, Mode, Pixels, Rect, Result, SliceInfo, Unit, check_cancelled,
    entropy::{Entropy, Syntax},
    inter::Inter,
    intra,
    neighbours::{Location, pair_modes},
    probe::Probe,
    reference::Store,
    residual::Blocks,
    transform::{Scaling, component_qp},
};
use crate::{
    picture::Picture,
    pps::Pps,
    slice::{SliceHeader, SliceType},
    sps::Sps,
};

pub(super) trait NalCursor: RbspBitCursor {
    fn nal_position(&self) -> usize;
}

impl NalCursor for OwnedRbspBitReader<&[u8]> {
    fn nal_position(&self) -> usize {
        self.wire_pos(0).to_wire_bits() as usize
    }
}

/// A CABAC arithmetic read has a nine-bit lookahead, possibly split by an
/// emulation-prevention byte. Retire it in RBSP coordinates while retaining
/// the original NAL offsets. Skipped bytes between fields belong to neither.
fn boundary(nal: &[u8], mut bit: usize, cabac: bool, start: bool) -> u64 {
    let escape = |i: usize| i >= 2 && nal.get(i - 2..=i) == Some(&[0, 0, 3][..]);
    let mut pending = if cabac { 9 } else { 0 };
    while pending > 0 && bit > 0 {
        let byte = (bit - 1) / 8;
        if escape(byte) {
            bit = byte * 8;
        } else {
            let take = pending.min(bit - byte * 8);
            bit -= take;
            pending -= take;
        }
    }
    if bit.is_multiple_of(8) {
        if start && escape(bit / 8) {
            bit += 8;
        } else if !start && bit >= 8 && escape(bit / 8 - 1) {
            bit -= 8;
        }
    }
    bit as u64
}

pub(super) struct SliceData<'a> {
    pub nal: &'a [u8],
    pub header: &'a SliceHeader,
    pub groups: &'a super::groups::Groups<'a>,
    pub pps: &'a Pps,
    pub sps: &'a Sps,
    pub index: u32,
    pub picture: &'a Picture,
    pub store: &'a Store,
    pub pixels: &'a mut Pixels,
    pub blocks: &'a mut [Macroblock],
    pub probe: Option<&'a mut Probe>,
    pub cancel: &'a mut dyn FnMut() -> bool,
}

struct State {
    nonzero_cabac_alignment: bool,
    qp: i8,
    /// Next CurrMbAddr in coding order, independent of pixel storage.
    address: usize,
    decoded: u32,
    /// A skipped upper macroblock inherits its mode from the lower one.
    pending_top: bool,
    top_origin: Option<std::ops::Range<u64>>,
    field: bool,
    entropy: Entropy,
    scaling: Scaling,
}

impl SliceData<'_> {
    pub fn read(&mut self, c: &mut impl NalCursor) -> Result<SliceInfo> {
        let f = Syntax::F;
        let h = self.header;
        let cabac = self.pps.entropy_coding_mode_flag;
        let inter = h.slice_type != SliceType::I;
        let precision = self.pixels.geometry.precision();
        let qp = (26 + i64::from(self.pps.pic_init_qp_minus26) + h.slice_qp_delta) as i8;
        let separate = h.field_pic_flag == Some(true);
        let mbaff = self.pixels.geometry.mbaff && !separate;
        let count = self.blocks.len() >> usize::from(separate);
        let first = h
            .first_mb_in_slice
            .checked_mul(1 + u64::from(mbaff))
            .filter(|&address| address < count as u64)
            .ok_or(Invalid("first_mb_in_slice"))? as usize;
        let mut state = State {
            nonzero_cabac_alignment: false,
            qp,
            address: first,
            decoded: 0,
            pending_top: false,
            top_origin: None,
            field: separate,
            entropy: Entropy::cavlc(precision),
            scaling: Scaling::new(self.sps, self.pps, precision, h.colour_plane_id),
        };
        c.scope(f.slice_data, |c| -> Result<()> {
            if cabac {
                state.entropy = Entropy::cabac(
                    c,
                    qp.max(0) as u8,
                    h.cabac_init_idc,
                    precision,
                    self.pixels.geometry.common_444(),
                )?;
            }
            loop {
                if !cabac && inter {
                    let left = self.groups.remaining(state.address, count);
                    let skip_start = c.nal_position();
                    let run = c.try_map_ue(f.mb_skip_run, |v| {
                        if v <= left as u64 {
                            Ok(v)
                        } else {
                            Err(Invalid("mb_skip_run"))
                        }
                    })?;
                    for _ in 0..run {
                        self.one(c, &mut state, Some(skip_start))?;
                    }
                    if run != 0 && !c.more_rbsp_data() {
                        break;
                    }
                }
                self.one(c, &mut state, None)?;
                let end = if cabac && mbaff && !state.address.is_multiple_of(2) {
                    false
                } else if cabac {
                    state.entropy.end_flag(c)?
                } else {
                    !c.more_rbsp_data()
                };
                if end {
                    break;
                }
            }
            if mbaff && !state.address.is_multiple_of(2) {
                return Err(Invalid("incomplete macroblock pair"));
            }
            Ok(())
        })?;
        let nonzero_cabac_alignment = trailing(c, cabac)? || state.nonzero_cabac_alignment;
        Ok(SliceInfo {
            kind: h.slice_type,
            colour_plane_id: h.colour_plane_id,
            cabac,
            first_mb: first as u32,
            slice_group: self.groups.group(first),
            macroblocks: state.decoded,
            initial_qp: qp,
            nonzero_cabac_alignment,
            filter: Filter::from(h),
        })
    }

    fn one(
        &mut self,
        c: &mut impl NalCursor,
        state: &mut State,
        skip_start: Option<usize>,
    ) -> Result<()> {
        let address = state.address;
        let field = self.picture.slices[self.index as usize].field();
        if address >= (self.blocks.len() >> usize::from(field.is_some())) {
            return Err(Invalid("macroblock address"));
        }
        let geometry = self.pixels.geometry;
        let index = geometry.raster(address, field);
        let mbaff = geometry.mbaff && field.is_none();
        if self.blocks[index].slice_index != u32::MAX {
            return Err(Invalid("overlapping slices"));
        }
        if (state.decoded as usize).is_multiple_of(geometry.stride()) {
            check_cancelled(self.cancel)?;
        }
        let [x, y] = geometry.origin(index, false);
        let top = address.is_multiple_of(2);
        let modes = if mbaff {
            pair_modes(geometry, self.blocks, self.index, index)
        } else {
            [None; 2]
        };
        if mbaff && top {
            // §9.3.3.1.1.1. CABAC needs spatial neighbours before it
            // knows whether the pair mode will be explicitly coded.
            state.field = modes[0].or(modes[1]).unwrap_or(false);
        }
        let f = Syntax::F;
        let cabac = self.pps.entropy_coding_mode_flag;
        let origin = self
            .probe
            .as_ref()
            .filter(|p| {
                let height = if mbaff || field.is_some() { 32 } else { 16 };
                if field.is_some_and(|parity| p.display.1 as usize % 2 != parity as usize) {
                    return false;
                }
                p.display.0 as usize / 16 == x / 16 && p.display.1 as usize / height == y / height
            })
            .map(|_| {
                boundary(
                    self.nal,
                    skip_start.unwrap_or_else(|| c.nal_position()),
                    cabac,
                    true,
                )
            });
        let mut error_address = address;
        c.scope_indexed(f.macroblock, address as u32, |c| -> Result<()> {
            c.computed(f.mb_addr, || (SyntaxValue::UInt(address as u64), None));
            c.computed(f.mb_origin_x, || (SyntaxValue::UInt(x as u64), None));
            // For an upper member the first physical line is invariant
            // even before the field flag of a skipped pair is known.
            if !mbaff || top {
                let line = field.map_or(y, |parity| y / 32 * 32 + parity as usize);
                c.computed(f.mb_origin_y, || (SyntaxValue::UInt(line as u64), None));
            }
            let skip = if cabac && self.header.slice_type != SliceType::I {
                let at = Location::new(geometry, self.blocks, self.index, index, state.field);
                state.entropy.skip_flag(
                    c,
                    self.header.slice_type == SliceType::B,
                    at.count(|m| m.mode != Mode::Skip),
                )?
            } else {
                skip_start.is_some()
            };
            c.computed(f.skipped, || (SyntaxValue::Bool(skip), None));
            if mbaff {
                if top && skip {
                    // §7.4.4. Keep its syntax and QP in the upper group but
                    // do not predict until the pair mode is known.
                    c.computed(f.qp_y, || (SyntaxValue::Int(i64::from(state.qp)), None));
                    state.pending_top = true;
                    return Ok(());
                }
                if !skip && (top || state.pending_top) {
                    let inc = modes.into_iter().filter(|m| *m == Some(true)).count();
                    state.field = state.entropy.field_flag(c, inc)?;
                }
                if !top {
                    let line = if state.field { y - 15 } else { y };
                    c.computed(f.mb_origin_y, || (SyntaxValue::UInt(line as u64), None));
                }
                if state.pending_top {
                    state.pending_top = false;
                    error_address = address - 1;
                    self.reconstruct(c, state, address - 1, true)?;
                    error_address = address;
                }
            }
            self.reconstruct(c, state, address, skip)
        })
        .map_err(|source| DecodeError::Macroblock {
            slice: self.index,
            address: error_address,
            source: Box::new(source),
        })?;
        if let Some(start) = origin
            && let Some(probe) = self.probe.as_mut()
        {
            let end = boundary(self.nal, c.nal_position(), cabac, false);
            let span = (start < end).then_some(start..end);
            if state.pending_top {
                state.top_origin = span;
            } else if probe.address == Some(address) {
                probe.origin = span;
            } else if mbaff
                && !top
                && let Some(span) = state.top_origin.take()
            {
                probe.origin = Some(span);
            }
        }
        state.address = self.groups.next(address);
        state.decoded += 1;
        Ok(())
    }

    fn reconstruct(
        &mut self,
        c: &mut impl NalCursor,
        state: &mut State,
        coded: usize,
        skip: bool,
    ) -> Result<()> {
        let geometry = self.pixels.geometry;
        let field = self.picture.slices[self.index as usize].field();
        let address = geometry.raster(coded, field);
        let at = Location::new(geometry, self.blocks, self.index, address, state.field);
        let f = Syntax::F;
        let mut mb = Macroblock::new(self.index, coded as u32);
        mb.field_coded = state.field;
        mb.field_picture = field;
        let mut probe = self
            .probe
            .as_deref_mut()
            .and_then(|p| p.select(geometry, at, coded).then_some(p));
        let h = self.header;
        let pps = self.pps;
        let cabac = pps.entropy_coding_mode_flag;
        let chroma_pattern = geometry.grid(1).subsampled();
        let b = h.slice_type == SliceType::B;
        let enabled = pps.more_data.as_ref().is_some_and(|v| v.transform_8x8_flag);
        let size_context = || at.count(|m| m.transform_8x8 == Some(true));
        let entropy = &mut state.entropy;
        if !skip {
            let inc = match h.slice_type {
                SliceType::I => at.count(|m| m.mode != Mode::IntraNxN),
                SliceType::B => at.count(|m| !matches!(m.mode, Mode::Skip | Mode::Direct)),
                _ => 0,
            };
            let (code, intra) = entropy.mb_type(c, h.slice_type, inc, chroma_pattern)?;
            mb.mb_type = Some(code);
            mb.mode = match intra {
                Some(0) => Mode::IntraNxN,
                Some(25) => Mode::Pcm,
                Some(n) => {
                    let v = n - 1;
                    mb.pattern = (v / 12) * 15 + ((v / 4) % 3) * 16;
                    Mode::Intra16(v % 4)
                }
                None if b && code == 0 => Mode::Direct,
                None => Mode::Inter,
            };
        }
        if mb.mode == Mode::Pcm {
            entropy.no_delta();
            mb.pattern = 47;
            mb.nonzero.fill([16; 16]);
            mb.dc.fill(16);
            state.nonzero_cabac_alignment |= pcm(c, at, self.pixels, probe.as_deref_mut(), cabac)?;
            entropy.restart_after_pcm(c)?;
            self.blocks[address] = mb;
            return Ok(());
        }
        let mut large_inter = false;
        if mb.mode.intra() {
            if mb.mode == Mode::IntraNxN && enabled {
                mb.transform_8x8 = Some(entropy.transform_8x8(c, size_context())?);
            }
            intra::modes(
                c,
                entropy,
                at,
                &mut mb,
                pps.constrained_intra_pred_flag,
                chroma_pattern,
                probe.as_deref_mut(),
            )?;
        } else {
            large_inter = Inter {
                at,
                address,
                header: h,
                refs: &self.picture.slices[self.index as usize],
                store: self.store,
                poc: at
                    .rows
                    .select(self.picture.prediction_poc, self.picture.prediction_fields),
                direct_8x8: self.sps.direct_8x8_inference_flag,
                weighted_bipred_idc: pps.weighted_bipred_idc,
            }
            .predict(c, entropy, &mut mb, self.pixels, probe.as_deref_mut())?;
        }
        if !skip && !matches!(mb.mode, Mode::Intra16(_)) {
            let adjacent = at.patterns();
            mb.pattern = entropy.pattern(c, mb.mode.intra(), chroma_pattern, adjacent)?;
        }
        if enabled && large_inter && mb.pattern & 15 != 0 {
            mb.transform_8x8 = Some(entropy.transform_8x8(c, size_context())?);
        }
        if mb.pattern != 0 || matches!(mb.mode, Mode::Intra16(_)) {
            let delta = entropy.delta(c)?;
            state.qp = geometry.precision().update_qp(state.qp, delta);
        } else {
            entropy.no_delta();
        }
        mb.qp = component_qp(state.qp, pps, geometry.precision());
        if coded == state.address {
            c.computed(f.qp_y, || (SyntaxValue::Int(i64::from(state.qp)), None));
        }
        let residual = Blocks {
            at,
            entropy,
            mb: &mut mb,
            scaling: &state.scaling,
            cabac,
            geometry,
            probe: probe.as_deref_mut(),
        }
        .read(c)?;
        if !mb.mode.intra() {
            for (component, plane) in self.pixels.planes.iter_mut().enumerate() {
                let grid = geometry.grid(component);
                let rect = grid.component(Rect::square(at.x, at.y, 16));
                intra::add(
                    plane,
                    rect,
                    grid,
                    at.rows,
                    &residual[component],
                    probe.as_mut().map(|p| &mut p.planes[component]),
                );
            }
        } else {
            intra::reconstruct(
                at,
                &mb,
                pps.constrained_intra_pred_flag,
                self.pixels,
                &residual,
                probe,
            )?;
        }
        self.blocks[address] = mb;
        Ok(())
    }
}

fn pcm(
    c: &mut impl BitCursor,
    at: Location<'_>,
    pixels: &mut Pixels,
    mut probe: Option<&mut Probe>,
    cabac: bool,
) -> Result<bool> {
    let f = Syntax::F;
    let mut nonzero = false;
    while !c.is_byte_aligned() {
        if c.bit(f.pcm_alignment_zero_bit)? {
            // x264 may set the spare low bit on a CABAC flush before
            // I_PCM. Preserve the field and report it like a slice flush.
            if !cabac || !c.is_byte_aligned() {
                return Err(
                    c.field_error(f.pcm_alignment_zero_bit, Invalid("pcm_alignment_zero_bit"))
                );
            }
            nonzero = true;
        }
    }
    if let Some(p) = &mut probe {
        p.unit = Some(Unit::new(Rect::square(at.x, at.y, 16), 0, Method::Pcm));
    }
    for (component, plane) in pixels.planes.iter_mut().enumerate() {
        let grid = pixels.geometry.grid(component);
        let rect = grid.component(Rect::square(at.x, at.y, 16));
        let x = rect.x as usize;
        let y = rect.y as usize;
        c.scope_indexed(f.pcm_plane, component as u32, |c| -> Result<()> {
            for row in y..y + grid.height() {
                let start = at.rows.physical(row) * plane.width + x;
                for sample in &mut plane.samples[start..start + grid.width()] {
                    *sample = c.u16_bits(f.pcm_sample, u32::from(pixels.geometry.bit_depth))?;
                }
            }
            Ok(())
        })?;
        if let Some(p) = &mut probe {
            p.planes[component].rect = rect;
            p.planes[component].pre_filter = plane.region(rect, at.rows);
        }
    }
    Ok(nonzero)
}

fn trailing(c: &mut impl BitCursor, cabac: bool) -> Result<bool> {
    let f = Syntax::F;
    let mut nonzero = false;
    if !cabac && !c.bit(f.rbsp_stop_one_bit)? {
        return Err(c.field_error(f.rbsp_stop_one_bit, Invalid("rbsp_stop_one_bit")));
    }
    while !c.is_byte_aligned() {
        if c.bit(f.rbsp_alignment_zero_bit)? {
            if cabac {
                nonzero = true;
                continue;
            }
            return Err(c.field_error(
                f.rbsp_alignment_zero_bit,
                Invalid("rbsp_alignment_zero_bit"),
            ));
        }
    }
    if cabac {
        while c.has_bits(1) {
            if c.u16_bits(f.cabac_zero_word, 16)? != 0 {
                return Err(c.field_error(f.cabac_zero_word, Invalid("cabac_zero_word")));
            }
        }
    } else if c.has_bits(1) {
        return Err(Invalid("trailing slice data"));
    }
    Ok(nonzero)
}
