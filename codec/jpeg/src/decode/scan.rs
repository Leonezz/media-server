//! One restart interval is the self-contained unit of entropy coding.
//! It mutates only the local reconstruction, which is discarded on error.
use std::ops::Range;

use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, StructSchema, WireDecodeWith, WireInspectWith, WireSchema,
};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{Precision, tables::BLOCK_LEN};

use super::{
    BlockScan, DecodeError, DecodeResult,
    block::BlockReader,
    entropy::Bits,
    error::invalid,
    idct::Block,
    plan::{Plan, Scan},
    trace::Target,
};

pub(super) struct Coefficients {
    stride: usize,
    pub blocks: Vec<Block>,
}

pub(super) fn read(
    raw: &[u8],
    plan: &Plan<'_>,
    precision: Precision,
    mut target: Option<&mut Target>,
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
            let ctx = Interval {
                scan,
                number,
                interval,
                mcus,
                start,
                precision,
                planes: &mut planes,
                target: target.as_ref().map(|t| (t.component, t.block)),
                cancelled,
            };
            let result = CodedInterval::decode_with_exact(&raw[range], ctx);
            if matches!(result, Err(DecodeError::Cancelled)) {
                return Err(DecodeError::Cancelled);
            }
            let result = result.ctx(DecodeError::Interval, |error| {
                frame!("jpeg.entropy", scan = number, interval, offset = start)
                    .with_reason(error.diagnostic())
            })?;
            if let (Some(target), Some(trace)) = (&mut target, result.trace) {
                target.scans.push(trace);
            }
        }
    }
    Ok(planes)
}

struct Interval<'a> {
    scan: &'a Scan<'a>,
    number: usize,
    interval: usize,
    mcus: Range<usize>,
    start: usize,
    precision: Precision,
    planes: &'a mut [Coefficients],
    target: Option<(usize, usize)>,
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

impl WireDecodeWith<Interval<'_>> for CodedInterval {
    type Error = DecodeError;
    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: Interval<'_>,
    ) -> DecodeResult<Self> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<Interval<'_>> for CodedInterval {
    type Error = DecodeError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, ctx: Interval<'_>) -> DecodeResult<Self> {
        let f = Self::F;
        c.msb_bits(f.data, c.remaining(), |b| {
            let mut bits = Bits::at(ctx.start);
            let mut predictors = [0; super::layout::MAX_COMPONENTS];
            let mut pending = None;
            let mut trace = None;
            for mcu in ctx.mcus {
                if (ctx.cancelled)() {
                    return Err(DecodeError::Cancelled);
                }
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
                                let selected = ctx.target == Some((component, slot));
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
                                b.scope_indexed(f.block, n as u32, |b| {
                                    BlockReader {
                                        header: ctx.scan.header,
                                        precision: ctx.precision,
                                        bits: &mut bits,
                                        trace: trace.as_mut().filter(|_| selected),
                                    }
                                    .read(
                                        b,
                                        selector.coding,
                                        &mut plane.blocks[slot],
                                        &mut predictors[component],
                                        &mut pending,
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
            }
            if pending.is_some() {
                return Err(invalid("eob_run_past_interval", ctx.interval as i64));
            }
            bits.finish(b)?;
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
            target: Some((0, 3)),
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
        let expected =
            CodedInterval::decode_with_exact(segmented, context(scan, &mut plain, &mut || false))
                .unwrap();
        let report = CodedInterval::inspect_bytes_with(
            bytes.clone(),
            context(scan, &mut traced, &mut || false),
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
            let error =
                CodedInterval::decode_with(&mut reader, context(scan, &mut plain, &mut || false))
                    .err()
                    .unwrap();
            let (report, tail) =
                CodedInterval::inspect_prefix_with(raw, context(scan, &mut traced, &mut || false));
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
