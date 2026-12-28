//! Tile scan, entropy substreams and context synchronization (§§7.3.8,
//! 9.3.2). Entry-point sizes count escaped bytes, never logical RBSP bytes.

use wire_codec::{
    ByteCursor, ByteReader, InspectFocus, InspectOptions, StructSchema, WireInspectWith,
};

use super::{
    Cabac, DecodeError, Frame, Input, Inspection, Models, Registers, Result, Segment, Syntax,
};
use crate::{
    nalu::{HevcNalUnit, HevcNaluHeader},
    slice::{HevcParameterSets, SliceSegment},
};

#[derive(Default)]
struct Sync {
    slice_row: Option<usize>,
    segment_row: Option<usize>,
    dependent: Option<Models>,
    wavefront: Option<(usize, Models)>,
}

struct Data<'f, 'a, 'w> {
    frame: &'f mut Frame<'a, 'w>,
    sync: &'f mut Sync,
    sizes: &'f [u64],
    start: usize,
}

impl WireInspectWith<Data<'_, '_, '_>> for Syntax {
    type Error = DecodeError;
    const SCHEMA: &'static StructSchema = &Syntax::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, data: Data<'_, '_, '_>) -> Result<Self> {
        let Data {
            frame,
            sync,
            sizes,
            start,
        } = data;
        let mut begin = start;
        for substream in 0..=sizes.len() {
            let len = if let Some(&size) = sizes.get(substream) {
                usize::try_from(size)
                    .ok()
                    .filter(|&v| v < c.remaining())
                    .ok_or(DecodeError::Invalid("entry point outside segment"))?
            } else {
                c.remaining()
            };
            frame.substream = substream;
            frame.offset = begin as u32;
            frame.addr = *frame
                .order
                .get(frame.next)
                .ok_or(DecodeError::Invalid("extra substream"))?;
            let (bytes, mut trace) =
                c.take_partition(Syntax::F.substream, Some(substream as u32), len)?;
            if C::TRACING {
                // An entropy subset starts after a nonzero alignment byte.
                // Keep physical EPB positions even in a folded page or tail.
                for (i, chunk) in bytes.windows(3).enumerate() {
                    if i & 0xffff == 0xffff && (frame.cancelled)() {
                        c.finish_partition(trace);
                        return Err(DecodeError::Cancelled);
                    }
                    if chunk == [0, 0, 3] {
                        trace.rbsp_escape(i as u32 + 2);
                    }
                }
            }
            let mut input = Input::new(bytes, trace);
            let result = frame.subset(&mut input, sync, substream == sizes.len());
            c.finish_partition(input.trace);
            result?;
            begin += len;
        }
        Ok(Self)
    }
}

/// Keep the normal NAL tree, including its raw payload and traced header,
/// and attach the interpretation of the following entropy-coded bytes.
struct InspectedNal;

impl WireInspectWith<(&HevcParameterSets, Data<'_, '_, '_>, InspectOptions)> for InspectedNal {
    type Error = DecodeError;
    const SCHEMA: &'static StructSchema = &HevcNalUnit::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        (sets, data, options): (&HevcParameterSets, Data<'_, '_, '_>, InspectOptions),
    ) -> Result<Self> {
        let nal = HevcNalUnit::decode_wire_with(c, sets)?;
        let start = data.start;
        let payload = nal.payload.slice(start - HevcNaluHeader::LEN..);
        let report = Syntax::inspect_bytes_with_options(payload, data, options);
        c.mount_subtree_here(start as u32, report.tree);
        report.parsed?;
        Ok(Self)
    }
}

impl<'a> Frame<'a, '_> {
    pub(super) fn decode_segments(
        &mut self,
        segments: &[Segment<'_>],
        headers: &'a [(SliceSegment, usize)],
        inspect: &mut Option<Inspection<'_>>,
    ) -> Result<()> {
        let mut sync = Sync::default();
        for (segment, ((s, start), input)) in headers.iter().zip(segments).enumerate() {
            self.check()?;
            let &expected = self
                .order
                .get(self.next)
                .ok_or(DecodeError::Invalid("extra segment"))?;
            if s.address != expected as u64 {
                return Err(DecodeError::MissingCtu(expected as u32));
            }
            self.segment = segment;
            if let Some(coding) = &s.coding {
                self.independent = segment;
                self.coding = coding;
            }
            let data = Data {
                frame: self,
                sync: &mut sync,
                sizes: &s.entry_sizes,
                start: *start,
            };
            if let Some(request) = inspect.as_mut().filter(|r| r.segment == segment) {
                let options = match request.focus.clone() {
                    Some(focus) => {
                        let focus = match focus {
                            InspectFocus::Byte(byte) => {
                                InspectFocus::Byte(byte.saturating_sub(*start))
                            }
                            group => group,
                        };
                        InspectOptions::new().with_arithmetic_page(focus, 2048)
                    }
                    None => InspectOptions::new(),
                };
                let report = InspectedNal::inspect_bytes_with(
                    input.nal.clone(),
                    (input.sets, data, options),
                );
                (request.receive)(report.tree);
                report.parsed?;
            } else {
                let mut cursor = ByteReader::new(input.nal.slice(*start..));
                Syntax::decode_wire_with(&mut cursor, data)?;
            }
            if let Some(origin) = &mut self.origin
                && origin.segment == segment
            {
                let span = &mut origin.cu;
                let i = span.start.byte as usize;
                if span.start.bit == 0
                    && span.end.byte > span.start.byte
                    && i >= 2
                    && input.nal.get(i - 2..=i) == Some(&[0, 0, 3])
                {
                    span.start.byte += 1;
                }
            }
        }
        if let Some(&addr) = self.order.get(self.next) {
            return Err(DecodeError::MissingCtu(addr as u32));
        }
        Ok(())
    }

    fn starts_row(&self, addr: usize) -> bool {
        self.pps.entropy_coding_sync_enabled_flag
            && addr % self.map.cols == self.map.ctus[addr].tile_left
    }

    fn subset(&mut self, r: &mut Input, sync: &mut Sync, last: bool) -> Result<()> {
        let result = self.decode_subset(r, sync, last);
        if let Err(DecodeError::Invalid(message)) = &result {
            r.invalid(message);
        }
        match result {
            Ok(()) => Ok(()),
            Err(DecodeError::Cancelled) => Err(DecodeError::Cancelled),
            Err(source) => Err(DecodeError::Segment {
                segment: self.segment,
                ctu: self.addr,
                position: r.position().shifted_bytes(self.offset),
                source: Box::new(source),
            }),
        }
    }

    fn decode_subset(&mut self, r: &mut Input, sync: &mut Sync, last: bool) -> Result<()> {
        let ctu = self.map.ctus[self.addr];
        let reset = ctu.first_in_tile || (self.substream == 0 && self.segment == self.independent);
        let row = self.starts_row(self.addr);
        // §7.4.3.3. Under WPP a slice or segment starting inside a
        // row must end in that row, including across dependent segments.
        if self.pps.entropy_coding_sync_enabled_flag {
            let start = self.substream == 0;
            let y = self.addr / self.map.cols;
            if start && self.segment == self.independent {
                sync.slice_row = (!row).then_some(y);
            }
            if start {
                sync.segment_row = (!row).then_some(y);
            }
            if sync
                .slice_row
                .or(sync.segment_row)
                .is_some_and(|limit| y != limit)
            {
                return Err(DecodeError::Invalid(
                    "mid-row WPP slice or segment crosses rows",
                ));
            }
        }
        let synced = if reset {
            None
        } else if row {
            sync.wavefront.take().and_then(|(above, models)| {
                let top = self.map.ctus[above];
                (above + self.map.cols == self.addr + 1
                    && top.tile == ctu.tile
                    && top.independent == self.independent)
                    .then_some(models)
            })
        } else {
            sync.dependent.take()
        };
        if reset || row {
            self.qp.reset(self.coding.qp);
        }
        let mut models = synced.unwrap_or_else(|| {
            let mut state = Models::new(
                self.slice().slice_type,
                self.coding.cabac_init,
                self.coding.qp,
            );
            // §9.3.2.3. A present but empty PPS predictor suppresses the SPS.
            if let Some(palette) = &self.sps.screen.palette {
                let entries = self
                    .pps
                    .screen
                    .predictors
                    .as_ref()
                    .map_or(&palette.initial, |init| &init.entries);
                state.palette.clone_from(entries);
            }
            state
        });
        let mut registers = Registers::default();
        let mut c = Cabac::start(r, &mut models, &mut registers)?;
        let f = Syntax::F;
        loop {
            self.check()?;
            self.addr = self.order[self.next];
            let ctu = &mut self.map.ctus[self.addr];
            ctu.independent = self.independent;
            ctu.segment = self.segment;
            ctu.slice_qp = self.coding.qp;
            ctu.deblock = self.coding.deblock;
            ctu.sao_enabled = self.coding.sao;
            ctu.loop_across_slices = self.coding.loop_across_slices;
            let save = self.pps.entropy_coding_sync_enabled_flag
                && self.addr % self.map.cols == ctu.tile_left + 1;
            c.group(f.coding_tree_unit, self.addr, |c| self.tree_unit(c))?;
            if save {
                sync.wavefront = Some((self.addr, c.models.clone()));
            }
            self.next += 1;
            if c.terminate(f.end_of_slice_segment_flag)? {
                if !last {
                    return Err(DecodeError::Invalid("early slice end before entry point"));
                }
                c.zero_alignment(f.rbsp_alignment_zero_bit)?;
                while c.reader.has_bits(1) {
                    c.reader
                        .zero(f.cabac_zero_word, 16, "nonzero HEVC cabac_zero_word")?;
                    if c.reader.position().byte & 0x3fff < 4 {
                        self.check()?;
                    }
                }
                sync.dependent = Some(models);
                return Ok(());
            }
            let Some(&next) = self.order.get(self.next) else {
                return Err(DecodeError::Invalid("unterminated slice"));
            };
            if self.map.ctus[next].first_in_tile || self.starts_row(next) {
                if last || !c.terminate(f.end_of_subset_one_bit)? {
                    return Err(DecodeError::Invalid("missing entropy entry point"));
                }
                c.zero_alignment(f.alignment_bit_equal_to_zero)?;
                if c.reader.has_bits(1) {
                    return Err(DecodeError::Invalid("entry point after substream end"));
                }
                return Ok(());
            }
        }
    }
}
