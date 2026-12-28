//! One restart interval is the self-contained unit of entropy coding.
//! It mutates only the local reconstruction, which is discarded on error.
use std::ops::Range;

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, StructSchema, WireDecodeWith, WireInspectWith, WireSchema,
};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{Precision, tables::BLOCK_LEN};

use super::{
    BlockScan, DecodeError, DecodeResult,
    block::BlockReader,
    error::invalid,
    idct::Block,
    page::{Detail, Inspector, Replay, State, Window},
    plan::{Plan, Scan},
    trace::Target,
};

pub(super) struct Coefficients {
    stride: usize,
    pub blocks: Vec<Block>,
}

pub(super) enum Request<'a> {
    Picture,
    Block(&'a mut Target),
    Inspect(Inspector<'a>),
}

pub(super) fn read(
    raw: &Bytes,
    plan: &Plan<'_>,
    precision: Precision,
    mut request: Request<'_>,
    cancelled: &mut dyn FnMut() -> bool,
) -> DecodeResult<Vec<Coefficients>> {
    let mut planes = Vec::with_capacity(plan.planes.len());
    for (layout, _) in &plan.planes {
        if cancelled() {
            return Err(DecodeError::Cancelled);
        }
        planes.push(Coefficients {
            stride: layout.padded.cols,
            blocks: vec![[0; BLOCK_LEN]; layout.padded.len()],
        });
    }
    for (number, scan) in plan.scans.iter().enumerate() {
        for (interval, (mcus, range)) in scan.intervals().enumerate() {
            let start = range.start;
            let pass = match &request {
                Request::Picture => Pass::Apply,
                Request::Block(t) => Pass::Trace(t.component, t.block),
                Request::Inspect(view) => Pass::Record(view.window(&range)),
            };
            let mut ctx = Interval {
                scan,
                number,
                interval,
                mcus: mcus.clone(),
                start,
                precision,
                planes: &mut planes,
                pass,
                cancelled,
            };
            let result = CodedInterval::decode_with_exact(&raw[range.clone()], &mut ctx);
            if matches!(result, Err(DecodeError::Cancelled)) {
                return Err(DecodeError::Cancelled);
            }
            if let (Request::Inspect(view), Pass::Record(page)) = (&mut request, ctx.pass) {
                let detail = if page.selected() || result.is_err() {
                    ctx.pass = Pass::Replay(page.replay(mcus.clone(), scan.mcus.len()));
                    let detail =
                        CodedInterval::inspect_bytes_with(raw.slice(range.clone()), &mut ctx);
                    if matches!(detail.parsed, Err(DecodeError::Cancelled)) {
                        return Err(DecodeError::Cancelled);
                    }
                    if result.is_ok() {
                        detail.parsed?;
                        Detail::Validated(detail.tree)
                    } else {
                        Detail::Failed(detail.tree)
                    }
                } else {
                    Detail::Folded
                };
                let projection = view.attach(range, mcus, scan.mcus.len(), detail);
                // A tree budget error must not replace a bitstream failure.
                if result.is_ok() {
                    projection?;
                }
            }
            let result = result.ctx(DecodeError::Interval, |error| {
                frame!("jpeg.entropy", scan = number, interval, offset = start)
                    .with_reason(error.diagnostic())
            })?;
            if let (Request::Block(target), Some(trace)) = (&mut request, result.trace) {
                target.scans.push(trace);
            }
        }
    }
    Ok(planes)
}

enum Pass {
    Apply,
    Trace(usize, usize),
    Record(Window),
    Replay(Replay),
}

struct Interval<'a> {
    scan: &'a Scan<'a>,
    number: usize,
    interval: usize,
    mcus: Range<usize>,
    start: usize,
    precision: Precision,
    planes: &'a mut [Coefficients],
    pass: Pass,
    cancelled: &'a mut dyn FnMut() -> bool,
}

#[derive(WireSchema)]
#[wire(spec = media_standards::T81_1992, syntax = "Annex B.1.1.5", semantics = "Annex F.2", semantics = "Annex G.2")]
#[wire_scope(
    data,
    doc = "Stuffed Huffman data through the last byte of the interval."
)]
#[wire_scope(mcu, doc = "Minimum coded unit in scan order.")]
#[wire_scope(component, doc = "Scan component in transmission order.")]
#[wire_scope(block, doc = "Coded 8 by 8 data unit in raster order within the MCU.")]
struct CodedInterval {
    #[wire(skip)]
    trace: Option<BlockScan>,
}

impl WireDecodeWith<&mut Interval<'_>> for CodedInterval {
    type Error = DecodeError;
    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: &mut Interval<'_>,
    ) -> DecodeResult<Self> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<&mut Interval<'_>> for CodedInterval {
    type Error = DecodeError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, ctx: &mut Interval<'_>) -> DecodeResult<Self> {
        let f = Self::F;
        c.msb_bits(f.data, c.remaining(), |b| {
            let mut state = State::at(ctx.start);
            let mut trace = None;
            let mut mcus = ctx.mcus.clone();
            loop {
                let mcu = match &mut ctx.pass {
                    Pass::Replay(page) => page.advance(b, f.mcu, &mut state)?,
                    _ => mcus.next(),
                };
                let Some(mcu) = mcu else { break };
                if (ctx.cancelled)() {
                    return Err(DecodeError::Cancelled);
                }
                if let Pass::Record(view) = &mut ctx.pass {
                    view.begin(mcu, &state);
                }
                let State {
                    bits,
                    predictors,
                    pending,
                } = &mut state;
                let (x, y) = ctx.scan.mcus.position(mcu);
                b.scope_indexed(f.mcu, mcu as u32, |b| {
                    for (i, selector) in ctx.scan.selectors.iter().enumerate() {
                        let component = selector.component;
                        let units = selector.units;
                        let plane = &mut ctx.planes[component];
                        b.scope_indexed(f.component, i as u32, |b| {
                            for n in 0..units.len() {
                                let (u, v) = units.position(n);
                                let slot = (y * units.rows + v) * plane.stride + x * units.cols + u;
                                let selected =
                                    matches!(ctx.pass, Pass::Trace(c,n) if (c,n)==(component,slot));
                                if selected {
                                    let start = bits.position();
                                    trace = Some(BlockScan {
                                        scan: ctx.number,
                                        interval: ctx.interval,
                                        mcu,
                                        source: start..start,
                                        dc_predictor: None,
                                        inherited_eob: None,
                                        tokens: Vec::new(),
                                    });
                                }
                                let mut restored;
                                let block = match &mut ctx.pass {
                                    Pass::Apply | Pass::Trace(..) => &mut plane.blocks[slot],
                                    Pass::Record(page) => {
                                        page.save(&plane.blocks[slot]);
                                        &mut plane.blocks[slot]
                                    }
                                    Pass::Replay(page) => {
                                        restored = page.block()?;
                                        &mut restored
                                    }
                                };
                                b.scope_indexed(f.block, n as u32, |b| {
                                    BlockReader {
                                        header: ctx.scan.header,
                                        precision: ctx.precision,
                                        bits,
                                        trace: trace.as_mut().filter(|_| selected),
                                    }
                                    .read(
                                        b,
                                        selector.coding,
                                        block,
                                        &mut predictors[component],
                                        pending,
                                    )
                                })?;
                                if selected && let Some(event) = &mut trace {
                                    event.source.end = bits.position();
                                }
                            }
                            Ok::<_, DecodeError>(())
                        })?;
                    }
                    Ok::<_, DecodeError>(())
                })?;
                if let Pass::Record(view) = &mut ctx.pass {
                    view.commit(state.bits.position());
                }
            }
            if let Pass::Record(view) = &mut ctx.pass {
                view.tail(&state);
            }
            if state.pending.is_some() {
                return Err(invalid("eob_run_past_interval", ctx.interval as i64));
            }
            state.bits.finish(b)?;
            Ok(Self { trace })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use wire_codec::{BitHit, BitPos, NodeStatus, WireDecode};

    fn context<'a>(
        scan: &'a Scan<'a>,
        planes: &'a mut [Coefficients],
        cancelled: &'a mut dyn FnMut() -> bool,
    ) -> Interval<'a> {
        Interval {
            scan,
            number: 6,
            interval: 0,
            mcus: 0..scan.mcus.len(),
            start: 920,
            precision: Precision::Twelve,
            planes,
            pass: Pass::Trace(0, 3),
            cancelled,
        }
    }

    #[test]
    fn dc_refinement_uses_the_same_physical_bits_on_both_paths() {
        // Two 4:2:0 MCUs, six refinement bits each. Replace the original
        // entropy with eight ones, a stuffed zero, four zeros and four pad bits.
        let image = crate::JpegImage::decode_exact(
            include_bytes!("../../tests/data/progressive_420.jpg").as_slice(),
        )
        .unwrap();
        let plan = Plan::prepare(&image).unwrap();
        let scan = &plan.scans[6];
        let fresh = || {
            plan.planes
                .iter()
                .map(|(p, _)| Coefficients {
                    stride: p.padded.cols,
                    blocks: vec![[0; BLOCK_LEN]; p.padded.len()],
                })
                .collect::<Vec<_>>()
        };
        let bytes = Bytes::from_static(&[0xff, 0, 0x0f]);
        let mut plain = fresh();
        let mut traced = fresh();
        let mut segmented = std::collections::VecDeque::with_capacity(4);
        let lead = segmented.capacity() - 1;
        segmented.resize(lead, 0);
        segmented.push_back(bytes[0]);
        segmented.drain(..lead);
        segmented.extend(&bytes[1..]);
        assert_eq!(segmented.as_slices().0.len(), 1);
        let expected = CodedInterval::decode_with_exact(
            segmented,
            &mut context(scan, &mut plain, &mut || false),
        )
        .unwrap();
        let report = CodedInterval::inspect_bytes_with(
            bytes.clone(),
            &mut context(scan, &mut traced, &mut || false),
        );
        let actual = report.parsed.unwrap();
        assert_eq!(actual.trace, expected.trace);
        let selected = actual.trace.unwrap();
        assert_eq!(selected.source, 920 * 8 + 7..920 * 8 + 16);
        for (a, b) in plain.iter().zip(traced.iter()) {
            assert_eq!(a.blocks, b.blocks);
        }
        let tree = &report.tree;
        assert!(tree.diagnostics.is_empty(), "{tree}");
        assert_eq!(tree.root().unwrap().span.wire_bits(), 24);
        for (path, start, len) in [
            ("data.mcu[1].component[0].block[1].correction[0].bit", 7, 1),
            (
                "data.mcu[1].component[0].block[1].correction[0].stuffing",
                8,
                8,
            ),
            ("data.mcu[1].component[0].block[2].correction[0].bit", 16, 1),
            ("data.alignment[3].pad", 23, 1),
        ] {
            let node = tree
                .find_by_path(path)
                .unwrap_or_else(|| panic!("{path}: {tree}"));
            assert_eq!(node.span.start, BitPos::from_total_bits(0, start));
            assert_eq!(node.span.wire_bits(), len);
            assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
        }
        for (raw, status) in [
            (bytes.slice(..0), NodeStatus::Truncated),
            (bytes.slice(..1), NodeStatus::Truncated),
            (bytes.slice(..2), NodeStatus::Truncated),
            (Bytes::from_static(&[0xff, 1, 0x0f]), NodeStatus::Invalid),
            (Bytes::from_static(&[0xff, 0, 0x07]), NodeStatus::Invalid),
        ] {
            let mut plain = fresh();
            let mut traced = fresh();
            let mut reader = ByteReader::from_bytes(raw.clone());
            let error = CodedInterval::decode_with(
                &mut reader,
                &mut context(scan, &mut plain, &mut || false),
            )
            .err()
            .unwrap();
            let (report, tail) = CodedInterval::inspect_prefix_with(
                raw,
                &mut context(scan, &mut traced, &mut || false),
            );
            assert_eq!(tail, reader.into_inner());
            assert_eq!(
                error.diagnostic(),
                report.parsed.err().unwrap().diagnostic()
            );
            let bad = report.tree.get(report.tree.diagnostics[0].node_id).unwrap();
            assert_eq!(bad.status, status, "{}", report.tree);
        }
    }
}
