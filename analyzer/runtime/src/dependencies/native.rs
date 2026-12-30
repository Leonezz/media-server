//! Bounded replay of native operations. A batch contains one source
//! picture and one plane. Edge extension preserves every individual read.
use std::collections::HashMap;

use analyzer_core::AnalysisSession;
use analyzer_playback::{
    DecodedVideoFrame,
    dependencies::{
        DependencyError, DependencyResult, InputIndex, Limits, Link,
        native::{Graph, Node, Positions, Replay, Request},
        regions::{Boundary, RegionAddress},
    },
};

use super::{Batches, Probes};

pub fn trace_native(
    session: &AnalysisSession,
    request: Request<'_>,
    frame: &DecodedVideoFrame,
    limits: Limits,
    replay: Replay,
    mut cancelled: impl FnMut() -> bool,
) -> DependencyResult<Graph> {
    limits.validate()?;
    if limits.side != 1 || !matches!(request.positions, Positions::Lock { .. }) {
        return Err(DependencyError::InvalidLimits(limits));
    }
    let index = session.presentation();
    let record = index
        .picture(request.picture)
        .and_then(|p| index.action(p.producer))
        .ok_or(DependencyError::RevisionMismatch)?
        .record;
    let mut stopped = false;
    let mut stop = || {
        stopped |= cancelled();
        stopped
    };
    if stop() {
        return Err(DependencyError::Cancelled);
    }
    // A callback may spend extra probes on luma masks. Reject uncharged
    // evidence or an enlarged allowance before adding it to the graph.
    let replay = |request: Request<'_>, remaining: &mut usize, stop: &mut dyn FnMut() -> bool| {
        let before = *remaining;
        let samples = replay(session, request, remaining, stop);
        if *remaining > before {
            *remaining = 0;
            return Err(Link::InputMismatch);
        }
        let samples = samples?;
        let mut charged = before - *remaining;
        for sample in samples.iter().flatten() {
            charged = charged
                .checked_sub(sample.auxiliary_probes())
                .ok_or(Link::InputMismatch)?;
        }
        Ok(samples)
    };
    let mut remaining = limits.probes - 1;
    let root = replay(request, &mut remaining, &mut stop);
    if stop() {
        return Err(DependencyError::Cancelled);
    }
    let root = root
        .and_then(|mut v| {
            if v.len() != 1 {
                return Err(Link::InputMismatch);
            }
            v.remove(0)
        })
        .map_err(|reason| DependencyError::Region {
            frame: record,
            reason,
        })?;
    let mut graph = Graph::from_native(session, request, frame, root, limits)?;
    let mut probes = Probes::new(remaining + 1, std::iter::once(graph.nodes[0].address));
    let mut first = 0;
    for depth in 1..=limits.depth {
        let end = graph.nodes.len();
        if first == end {
            break;
        }
        let mut batches = Batches::new();
        for (node, entry) in graph.nodes.iter().enumerate().skip(first) {
            for (operation, op) in entry.operations.iter().enumerate() {
                for (edge, read) in op.edges.iter().enumerate() {
                    if read.link == Link::DepthLimit {
                        batches.push(
                            (op.picture, op.component),
                            InputIndex {
                                node,
                                operation,
                                edge,
                            },
                        );
                    }
                }
            }
        }
        first = end;
        for batch in batches.items {
            if stop() {
                return Err(DependencyError::Cancelled);
            }
            let op = &graph.nodes[batch[0].node].operations[batch[0].operation];
            let (picture, component) = (op.picture, op.component);
            let address = |at| RegionAddress {
                picture,
                component,
                at,
                stage: Boundary::Reference,
            };
            let mut points = Vec::new();
            let mut links = HashMap::new();
            for index in &batch {
                let at = graph.nodes[index.node].operations[index.operation].edges[index.edge]
                    .read
                    .at;
                links.entry(at).or_insert_with(|| {
                    probes.claim(address(at)).unwrap_or_else(|| {
                        points.push(at);
                        Link::Deferred
                    })
                });
            }
            if !points.is_empty() {
                let request = Request {
                    picture,
                    component,
                    positions: Positions::Coded(&points),
                };
                let samples = match replay(request, &mut probes.remaining, &mut stop) {
                    Ok(v) if v.len() == points.len() => v,
                    Ok(_) => vec![Err(Link::InputMismatch); points.len()],
                    Err(reason) => vec![Err(reason); points.len()],
                };
                if stop() {
                    return Err(DependencyError::Cancelled);
                }
                for (at, sample) in points.into_iter().zip(samples) {
                    let addr = address(at);
                    let link = if probes.full {
                        Link::ByteLimit
                    } else {
                        match sample.and_then(|s| {
                            if s.layout != graph.layout
                                || s.bit_depth != graph.nodes[0].bit_depth
                                || !batch.iter().any(|i| {
                                    let r = graph.nodes[i.node].operations[i.operation].edges
                                        [i.edge]
                                        .read;
                                    r.at == at && r.value == s.value
                                })
                            {
                                return Err(Link::InputMismatch);
                            }
                            Node::observe(session, addr, None, s, depth)
                        }) {
                            Err(reason) => reason,
                            Ok(node) => graph.try_push(node)?,
                        }
                    };
                    links.insert(at, probes.complete(addr, link));
                }
            }
            for index in batch {
                let edge = &graph.nodes[index.node].operations[index.operation].edges[index.edge];
                let read = edge.read;
                let link = match links[&read.at] {
                    Link::Node(i) if graph.nodes[i].value != read.value => Link::InputMismatch,
                    link => link,
                };
                graph.nodes[index.node].operations[index.operation].edges[index.edge].link = link;
            }
        }
    }
    if stop() {
        return Err(DependencyError::Cancelled);
    }
    Ok(graph)
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::{
        ByteSource,
        presentation::{DisplayEventId, PictureId},
    };
    use analyzer_decode::{DecodeState, native_samples, playback};
    use analyzer_inputs::{Inputs, formats::AV2_OBU};
    use analyzer_playback::{
        VideoSelection,
        dependencies::{
            MAX_DEPTH, MAX_PROBES,
            native::{Av2CompoundWeight, Operation, Sources},
        },
        reconstruction::Component,
    };

    fn wide_order() -> (AnalysisSession, Request<'static>, DecodedVideoFrame) {
        let data = include_bytes!("../../../../codec/av2/tests/data/avm-bru-order-16.obu");
        let s = Inputs::from_source(
            ByteSource::from_bytes("order.obu", data.as_slice().into()),
            AV2_OBU,
        )
        .unwrap();
        let picture = PictureId(6);
        let index = s.presentation();
        let record = index
            .action(index.picture(picture).unwrap().producer)
            .unwrap()
            .record;
        let DecodeState::Ready(frame) = playback().video().decode_selection(
            &s,
            record,
            VideoSelection::Picture(picture),
            || false,
        ) else {
            panic!("missing BRU picture")
        };
        let request = Request {
            picture,
            component: Component::Y,
            positions: Positions::Lock {
                visible: (7, 9),
                display: None,
            },
        };
        (s, request, frame)
    }

    #[test]
    fn aliased_lists_share_a_probe_but_validate_each_read() {
        let data = include_bytes!("../../../../codec/vvc/tests/vtm-bi-references.vvc");
        let s = Inputs::from_source(
            ByteSource::from_bytes("bi.vvc", data.as_slice().into()),
            analyzer_inputs::formats::VVC_ANNEX_B,
        )
        .unwrap();
        let picture = PictureId(3);
        let graph = s.presentation();
        let record = graph
            .action(graph.picture(picture).unwrap().producer)
            .unwrap()
            .record;
        let DecodeState::Ready(frame) = playback().video().decode_selection(
            &s,
            record,
            VideoSelection::Picture(picture),
            || false,
        ) else {
            panic!()
        };
        let request = Request {
            picture,
            component: Component::Y,
            positions: Positions::Lock {
                visible: (7, 9),
                display: None,
            },
        };
        let limits = Limits {
            depth: 1,
            probes: 2,
            ..Limits::default()
        };
        let trace = |limits, replay| trace_native(&s, request, &frame, limits, replay, || false);
        let full = trace(limits, native_samples as Replay).unwrap();
        assert_eq!(full.nodes.len(), 2);
        assert_eq!(full.nodes[0].operations.len(), 2);
        for op in &full.nodes[0].operations {
            assert_eq!(op.edges[0].link, Link::Node(1));
        }
        let root = trace(Limits { depth: 0, ..limits }, native_samples).unwrap();
        let bytes = root.json().unwrap().len() + 16;
        let bounded = trace(Limits { bytes, ..limits }, native_samples).unwrap();
        assert_eq!(bounded.nodes.len(), 1);
        for op in &bounded.nodes[0].operations {
            assert_eq!(op.edges[0].link, Link::ByteLimit);
        }
        assert!(bounded.json().unwrap().len() <= bytes);
        let changed = trace(limits, |s, q, remaining, stop| {
            let mut samples = native_samples(s, q, remaining, stop)?;
            if q.picture == PictureId(3) {
                let Sources::Average(legs) = &mut samples[0].as_mut().unwrap().sources else {
                    panic!()
                };
                legs[1].reads[0].value += 1;
            }
            Ok(samples)
        })
        .unwrap();
        assert_eq!(changed.nodes[0].operations[0].edges[0].link, Link::Node(1));
        assert_eq!(
            changed.nodes[0].operations[1].edges[0].link,
            Link::InputMismatch
        );
        for replay in [
            (|s, q, remaining, stop| {
                let mut samples = native_samples(s, q, remaining, stop)?;
                let Sources::Average(legs) = &mut samples[0].as_mut().unwrap().sources else {
                    panic!()
                };
                legs.swap(0, 1);
                Ok(samples)
            }) as Replay,
            |s, q, remaining, stop| {
                let mut samples = native_samples(s, q, remaining, stop)?;
                let Sources::Average(legs) = &mut samples[0].as_mut().unwrap().sources else {
                    panic!()
                };
                let duplicate = legs[1].reads[0];
                legs[1].reads.resize(65, duplicate);
                Ok(samples)
            },
        ] {
            assert!(matches!(
                trace(limits, replay),
                Err(DependencyError::Region {
                    reason: Link::InputMismatch,
                    ..
                })
            ));
        }
        assert_eq!(
            trace(limits, native_samples).unwrap().json().unwrap(),
            full.json().unwrap()
        );
    }

    const OVERLAY: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-overlay.ivf");

    #[test]
    fn integer_translation_applies_the_crop_only_to_the_visible_lock() {
        // Replace only the sequence header with a 2/1/2/1 crop (§5.4.1).
        // AVM 1.0.0 decodes 125x93. Both visible Y(0,0) in output 1 and
        // visible Y(32,32) in output 11 equal 44.
        let mut data = OVERLAY.to_vec();
        let record_len = u32::from_le_bytes(data[32..36].try_into().unwrap());
        data[32..36].copy_from_slice(&(record_len + 1).to_le_bytes());
        data.splice(
            46..71,
            [
                0x19, 0x04, 0x80, 0x0a, 0x00, 0x19, 0xbf, 0xdf, 0xb4, 0xd0, 0x79, 0x80, 0x00, 0x00,
                0x3b, 0xbb, 0x9a, 0x02, 0x6a, 0xfc, 0xee, 0xfd, 0x49, 0xb9, 0x95, 0xa1,
            ],
        );
        let s = Inputs::from_bytes("crop.ivf", data.into(), None).unwrap();
        let probe = |picture, component, visible| {
            let request = Request {
                picture: PictureId(picture),
                component,
                positions: Positions::Lock {
                    visible,
                    display: None,
                },
            };
            native_samples(&s, request, &mut 0, &mut || false)
                .unwrap()
                .remove(0)
        };
        let sample = probe(5, Component::Y, (0, 0)).unwrap();
        assert_eq!((sample.coded, sample.value), ((2, 2), 44));
        let Sources::Single(source) = sample.sources else {
            panic!()
        };
        assert_eq!(source.reads[0].at, (34, 34));
        // Extension ends at the coded edge (0,0) or (16,95), outside
        // the source's visible window. Never clamp to the crop instead.
        for visible in [(14, 14), (62, 0)] {
            assert!(matches!(
                probe(4, Component::Y, visible),
                Err(Link::OutsideCrop)
            ));
        }
        // AVM: in 4:2:0 the bottom chroma row remains visible even though
        // the final luma row is cropped. The top-left chroma cell is gone.
        for (component, value, bottom) in [(Component::Cb, 127, 148), (Component::Cr, 187, 49)] {
            // A vertically fractional sample whose taps all clamp to
            // (0,0) still needs that actual source position.
            assert!(matches!(
                probe(4, component, (14, 14)),
                Err(Link::OutsideCrop)
            ));
            let sample = probe(5, component, (0, 0)).unwrap();
            assert_eq!((sample.coded, sample.value), ((1, 1), value));
            let Sources::Single(input) = sample.sources else {
                panic!()
            };
            assert_eq!(input.reads[0].at, (17, 17));
            assert!(matches!(
                probe(4, component, (30, 30)),
                Err(Link::OutsideCrop)
            ));
            let sample = probe(4, component, (62, 0)).unwrap();
            assert_eq!((sample.coded, sample.value), ((32, 1), bottom));
            let Sources::Single(input) = sample.sources else {
                panic!()
            };
            assert_eq!(input.reads[0].at, (8, 47));
            assert_eq!(input.reads[0].extended_from, Some((8, 48)));
        }
    }

    #[test]
    fn fractional_av2_validates_geometry_and_limits_before_following_the_taps() {
        use analyzer_playback::dependencies::{
            ReadRole,
            native::{Contribution, MAX_INPUT_READS},
        };
        let bytes = include_bytes!("../../../../codec/av2/tests/data/avm-fractional-422.obu");
        let s = Inputs::from_source(
            ByteSource::from_bytes("prediction.obu", bytes.as_slice().into()),
            AV2_OBU,
        )
        .unwrap();
        let picture = PictureId(1);
        let index = s.presentation();
        let record = index
            .action(index.picture(picture).unwrap().producer)
            .unwrap()
            .record;
        let DecodeState::Ready(frame) = playback().video().decode_selection(
            &s,
            record,
            VideoSelection::Picture(picture),
            || false,
        ) else {
            panic!()
        };
        let request = Request {
            picture,
            component: Component::Cb,
            positions: Positions::Lock {
                visible: (0, 0),
                display: None,
            },
        };
        let trace = |limits| trace_native(&s, request, &frame, limits, native_samples, || false);
        assert!(matches!(
            trace(Limits {
                bytes: 1024,
                ..Limits::default()
            }),
            Err(DependencyError::ByteLimit { .. })
        ));
        let limited = trace(Limits {
            depth: 1,
            probes: 1,
            ..Limits::default()
        })
        .unwrap();
        let edges = &limited.nodes[0].operations[0].edges;
        assert_eq!(edges.len(), MAX_INPUT_READS);
        assert!(edges.iter().any(|e| e.link == Link::ProbeLimit));
        assert!(edges.iter().any(|e| e.link == Link::LoadedOnly));
        for edge in edges {
            assert_eq!(
                edge.link,
                if edge.read.role == ReadRole::LoadedOnly {
                    Link::LoadedOnly
                } else {
                    Link::ProbeLimit
                }
            );
        }

        let sample = native_samples(&s, request, &mut 0, &mut || false)
            .unwrap()
            .remove(0)
            .unwrap();
        let reject = |change: fn(&mut Contribution)| {
            let mut invalid = sample.clone();
            let Sources::Single(input) = &mut invalid.sources else {
                panic!()
            };
            change(input);
            assert!(matches!(
                Graph::from_native(&s, request, &frame, invalid, Limits::default()),
                Err(DependencyError::Region {
                    reason: Link::InputMismatch,
                    ..
                })
            ));
        };
        reject(|input| input.reads[0].extended_from = None);
        reject(|input| input.reads[0].at.0 += 1);
        reject(|input| input.reads[0].role = ReadRole::Fir([1, 1]));
        reject(|input| {
            input.reads.pop();
        });
        reject(|input| input.reads.push(input.reads[0]));
        reject(|input| {
            let Operation::Av2FractionalTranslation(op) = &mut input.operation else {
                panic!()
            };
            op.phase_16[0] ^= 1;
        });
        reject(|input| {
            let Operation::Av2FractionalTranslation(op) = &mut input.operation else {
                panic!()
            };
            op.interpolated ^= 1;
        });
        reject(|input| {
            let Operation::Av2FractionalTranslation(op) = &mut input.operation else {
                panic!()
            };
            op.reference_extent[0] = 0;
        });
        let full = trace(Limits::default()).unwrap();
        assert_eq!(full.nodes[0].value, 188);
        assert_eq!(full.nodes[0].operations[0].edges.len(), MAX_INPUT_READS);
    }

    #[test]
    fn scaled_av2_checks_the_grid_and_only_follows_the_active_row_at_zero_phase() {
        use analyzer_playback::dependencies::{
            ReadRole,
            native::{Av2SamplePrediction, Av2ScaledGrid},
        };
        let bytes = include_bytes!("../../../../codec/av2/tests/data/avm-scaled-420-8.obu");
        let (s, request, frame) = av2_probe(bytes.to_vec(), PictureId(1), (5, 6));
        // Both points use the same 32x16 leaf. At x=60 the last horizontal
        // coefficient is zero, but the scaled kernel still reads padded
        // column 47 outside the 47-wide source. Reject just this probe.
        let points = Request {
            positions: Positions::Coded(&[(60, 54), (59, 54)]),
            ..request
        };
        let batch = native_samples(&s, points, &mut 0, &mut || false).unwrap();
        assert!(matches!(batch[0], Err(Link::OutsideCrop)));
        assert_eq!(batch[1].as_ref().unwrap().value, 79);
        let sample = native_samples(&s, request, &mut 0, &mut || false)
            .unwrap()
            .remove(0)
            .unwrap();
        let reject = |edit: fn(&mut Av2ScaledGrid, &mut Av2SamplePrediction)| {
            let mut bad = sample.clone();
            let Sources::Single(input) = &mut bad.sources else {
                panic!()
            };
            let Operation::Av2ScaledTranslation { scale, prediction } = &mut input.operation else {
                panic!()
            };
            edit(scale, prediction);
            assert!(matches!(
                Graph::from_native(&s, request, &frame, bad, Limits::default()),
                Err(DependencyError::Region {
                    reason: Link::InputMismatch,
                    ..
                })
            ));
        };
        // A single unit in Q10 need not change the observed phase or output.
        reject(|g, _| g.start_1024[0] += 1);
        reject(|g, _| g.step_1024[1] += 1);
        reject(|g, _| g.reference_size[0] += 1);
        reject(|g, _| g.current_size[1] = 0);
        reject(|g, _| g.block_origin[0] = 8);
        reject(|g, _| g.block_size[1] = 4);
        reject(|_, p| p.reference_extent[0] = 47);
        reject(|_, p| p.phase_16[0] = 1);
        reject(|_, p| p.delta[1] = 0);
        reject(|_, p| p.filter = None);
        let mut bad = sample.clone();
        let Sources::Single(input) = &mut bad.sources else {
            panic!()
        };
        // A zero-phase kernel cannot select a different row, even if
        // the resulting weights still form a normalized Cartesian product.
        input.reads[3].role = ReadRole::LoadedOnly;
        input.reads[4].role = ReadRole::Fir([64, 64]);
        assert!(matches!(
            Graph::from_native(&s, request, &frame, bad, Limits::default()),
            Err(DependencyError::Region {
                reason: Link::InputMismatch,
                ..
            })
        ));
        let limits = Limits {
            depth: 1,
            probes: 2,
            ..Limits::default()
        };
        let graph = trace_native(
            &s,
            request,
            &frame,
            limits,
            |s, q, remaining, stop| {
                if let Positions::Coded(points) = q.positions {
                    assert_eq!(q.picture, PictureId(0));
                    assert_eq!(points, &[(3, 5)]);
                }
                native_samples(s, q, remaining, stop)
            },
            || false,
        )
        .unwrap();
        let root = &graph.nodes[0];
        assert_eq!(root.value, 168);
        let edges = &root.operations[0].edges;
        assert_eq!(edges.len(), 8);
        assert_eq!(edges[3].link, Link::Unverified);
        assert_eq!(
            edges.iter().filter(|e| e.link == Link::LoadedOnly).count(),
            7
        );
        let bounded = Limits {
            bytes: graph.json().unwrap().len() * 3 / 4,
            ..limits
        };
        assert!(matches!(
            Graph::from_native(&s, request, &frame, sample, bounded),
            Err(DependencyError::ByteLimit { .. })
        ));
        let replay = trace_native(&s, request, &frame, limits, native_samples, || false).unwrap();
        assert_eq!(replay.json().unwrap(), graph.json().unwrap());
    }

    fn compound_av2(
        masked: bool,
        visible: (u32, u32),
    ) -> (AnalysisSession, Request<'static>, DecodedVideoFrame) {
        let mut bytes =
            include_bytes!("../../../../codec/av2/tests/data/avm-average-420-10.obu").to_vec();
        if masked {
            // Sequence header enable_imp_msk_bld, media bit 154.
            assert_eq!(bytes[19] & 0x20, 0);
            bytes[19] |= 0x20;
        }
        av2_probe(bytes, PictureId(4), visible)
    }

    fn av2_probe(
        bytes: Vec<u8>,
        picture: PictureId,
        visible: (u32, u32),
    ) -> (AnalysisSession, Request<'static>, DecodedVideoFrame) {
        let s = Inputs::from_source(
            ByteSource::from_bytes("prediction.obu", bytes.into()),
            AV2_OBU,
        )
        .unwrap();
        let index = s.presentation();
        let record = index
            .action(index.picture(picture).unwrap().producer)
            .unwrap()
            .record;
        let DecodeState::Ready(frame) = playback().video().decode_selection(
            &s,
            record,
            VideoSelection::Picture(picture),
            || false,
        ) else {
            panic!()
        };
        let request = Request {
            picture,
            component: Component::Y,
            positions: Positions::Lock {
                visible,
                display: None,
            },
        };
        (s, request, frame)
    }

    #[test]
    fn av2_zero_mask_preserves_the_kernel_without_claiming_a_probe() {
        use analyzer_playback::dependencies::{
            ReadRole,
            native::{Blend, Contribution, MAX_INPUT_READS},
        };
        let (s, request, frame) = compound_av2(true, (0, 2));
        let limits = Limits {
            depth: 1,
            probes: 2,
            ..Limits::default()
        };
        let graph = trace_native(
            &s,
            request,
            &frame,
            limits,
            |s, q, remaining, stop| {
                if let Positions::Coded(points) = q.positions {
                    // The one remaining recursive probe belongs to the second
                    // input, even though the first input was read in full.
                    assert_eq!(q.picture, PictureId(2));
                    assert_eq!(points.len(), 1);
                }
                native_samples(s, q, remaining, stop)
            },
            || false,
        )
        .unwrap();
        let root = &graph.nodes[0];
        assert_eq!(root.value, 724);
        assert!(matches!(root.blend, Some(Blend::ImplicitMask)));
        let first = &root.operations[0].edges;
        let second = &root.operations[1].edges;
        assert_eq!(
            (first.len(), second.len()),
            (MAX_INPUT_READS, MAX_INPUT_READS)
        );
        assert!(first.iter().all(|e| e.link == Link::LoadedOnly));
        assert!(
            first
                .iter()
                .any(|e| matches!(e.read.role, ReadRole::Fir(_)))
        );
        assert!(first.iter().any(|e| e.read.extended_from.is_some()));
        assert!(second.iter().any(|e| e.link == Link::Unverified));
        assert!(second.iter().any(|e| e.link == Link::ProbeLimit));
        let sample = native_samples(&s, request, &mut 0, &mut || false)
            .unwrap()
            .remove(0)
            .unwrap();
        let reject = |edit: fn(&mut Contribution)| {
            let mut invalid = sample.clone();
            let Sources::Average(pair) = &mut invalid.sources else {
                panic!()
            };
            edit(&mut pair[0]);
            assert!(matches!(
                Graph::from_native(&s, request, &frame, invalid, limits),
                Err(DependencyError::Region {
                    reason: Link::InputMismatch,
                    ..
                })
            ));
        };
        reject(|leg| leg.reads[0].extended_from = None);
        reject(|leg| {
            leg.reads.pop();
        });
        reject(|leg| {
            let Operation::Av2CompoundTranslation { weighting, .. } = &mut leg.operation else {
                panic!()
            };
            *weighting = None;
        });
        reject(|leg| {
            let Operation::Av2CompoundTranslation {
                weighting: Some(Av2CompoundWeight::ImplicitMask(mask)),
                ..
            } = &mut leg.operation
            else {
                panic!()
            };
            mask.weight = 1;
        });
        // Zero stays zero under any denominator. A matching output
        // cannot make inconsistent mask metadata valid.
        reject(|leg| {
            let Operation::Av2CompoundTranslation {
                weighting: Some(Av2CompoundWeight::ImplicitMask(mask)),
                ..
            } = &mut leg.operation
            else {
                panic!()
            };
            mask.denominator = 1;
        });
        let bounded = Limits {
            bytes: graph.json().unwrap().len() * 3 / 4,
            ..limits
        };
        assert!(matches!(
            Graph::from_native(&s, request, &frame, sample, bounded),
            Err(DependencyError::ByteLimit { .. })
        ));
    }

    #[test]
    fn av2_negative_weight_requires_a_probe_and_two_consistent_weights() {
        use analyzer_playback::dependencies::native::{
            Av2Cwp, Av2CwpSource, Av2ImplicitMask, Blend,
        };
        let bytes = include_bytes!("../../../../codec/av2/tests/data/avm-cwp-420-8.obu");
        let (s, request, frame) = av2_probe(bytes.to_vec(), PictureId(2), (8, 0));
        let limits = Limits {
            depth: 1,
            probes: 2,
            ..Limits::default()
        };
        let graph = trace_native(
            &s,
            request,
            &frame,
            limits,
            |s, q, remaining, stop| {
                if let Positions::Coded(points) = q.positions {
                    assert_eq!(q.picture, PictureId(0));
                    assert_eq!(points.len(), 1);
                }
                native_samples(s, q, remaining, stop)
            },
            || false,
        )
        .unwrap();
        let root = &graph.nodes[0];
        assert_eq!(root.value, 122);
        assert!(matches!(root.blend, Some(Blend::Cwp)));
        assert_eq!(root.operations[0].edges[0].link, Link::Unverified);
        assert_eq!(root.operations[1].edges[0].link, Link::ProbeLimit);
        let sample = native_samples(&s, request, &mut 0, &mut || false)
            .unwrap()
            .remove(0)
            .unwrap();
        let reject = |weights| {
            let mut invalid = sample.clone();
            let Sources::Average(pair) = &mut invalid.sources else {
                panic!()
            };
            for (leg, weight) in pair.iter_mut().zip(weights) {
                let Operation::Av2CompoundTranslation { weighting, .. } = &mut leg.operation else {
                    panic!()
                };
                *weighting = weight;
            }
            assert!(matches!(
                Graph::from_native(&s, request, &frame, invalid, limits),
                Err(DependencyError::Region {
                    reason: Link::InputMismatch,
                    ..
                })
            ));
        };
        let cwp = |weight, denominator, source| {
            Some(Av2CompoundWeight::Cwp(Av2Cwp {
                weight,
                denominator,
                source,
            }))
        };
        let explicit = |weight| cwp(weight, 16, Av2CwpSource::Explicit);
        reject([None, explicit(20)]);
        reject([
            Some(Av2CompoundWeight::ImplicitMask(Av2ImplicitMask {
                weight: 1,
                denominator: 2,
            })),
            explicit(20),
        ]);
        reject([explicit(-4), cwp(20, 16, Av2CwpSource::SkipCandidate)]);
        reject([explicit(-4), cwp(20, 8, Av2CwpSource::Explicit)]);
        reject([explicit(5), explicit(11)]);
        reject([explicit(i8::MIN), explicit(i8::MIN)]);
    }

    #[test]
    fn av2_difference_mask_requires_both_inputs_and_exact_luma_weights() {
        use analyzer_playback::dependencies::{
            ReadRole,
            native::{Av2DifferenceMask, Blend},
        };
        let bytes = include_bytes!("../../../../codec/av2/tests/data/avm-difference-444-8.obu");
        let (s, request, frame) = av2_probe(bytes.to_vec(), PictureId(3), (7, 0));
        // A zero coefficient in either footprint still needs its source.
        // The third probe lacks a contributing tap, the fourth has
        // residuals. All four failures must leave the last point intact.
        let batch = native_samples(
            &s,
            Request {
                positions: Positions::Coded(&[(0, 56), (0, 57), (32, 58), (8, 0), (7, 0)]),
                ..request
            },
            &mut 0,
            &mut || false,
        )
        .unwrap();
        assert!(
            batch[..3]
                .iter()
                .all(|item| matches!(item, Err(Link::OutsideCrop)))
        );
        assert!(matches!(batch[3], Err(Link::Unverified)));
        let sample = batch[4].as_ref().unwrap();
        let limits = Limits {
            depth: 1,
            probes: 1,
            ..Limits::default()
        };
        let graph = trace_native(&s, request, &frame, limits, native_samples, || false).unwrap();
        let root = &graph.nodes[0];
        assert_eq!(root.value, 119);
        assert!(matches!(root.blend, Some(Blend::DifferenceMask)));
        for input in &root.operations {
            assert!(input.edges.iter().any(|e| e.link == Link::ProbeLimit));
            assert!(
                input
                    .edges
                    .iter()
                    .all(|e| (e.read.role == ReadRole::LoadedOnly) == (e.link == Link::LoadedOnly))
            );
        }
        let reject = |weights| {
            let mut invalid = sample.clone();
            let Sources::Average(pair) = &mut invalid.sources else {
                panic!()
            };
            for (leg, weight) in pair.iter_mut().zip(weights) {
                let Operation::Av2CompoundTranslation { weighting, .. } = &mut leg.operation else {
                    panic!()
                };
                *weighting = weight;
            }
            assert!(matches!(
                Graph::from_native(&s, request, &frame, invalid, limits),
                Err(DependencyError::Region {
                    reason: Link::InputMismatch,
                    ..
                })
            ));
        };
        let mask = |weight, denominator, inverted| {
            Some(Av2CompoundWeight::DifferenceMask(Av2DifferenceMask {
                weight,
                denominator,
                inverted,
            }))
        };
        let first = mask(40, 64, false);
        // 41:23 gives the same rounded 119 for Q4 inputs 1694 and 2272.
        reject([mask(41, 64, false), mask(23, 64, false)]);
        reject([first, None]);
        reject([first, mask(24, 32, false)]);
        reject([first, mask(24, 64, true)]);
        reject([first, mask(23, 64, false)]);
        reject([mask(255, 64, false), mask(65, 64, false)]);
        let mut chroma = sample.clone();
        let Sources::Average(pair) = &mut chroma.sources else {
            panic!()
        };
        for leg in pair {
            let Operation::Av2CompoundTranslation { prediction, .. } = &mut leg.operation else {
                panic!()
            };
            prediction.component_denominators = Some([8, 8]);
        }
        // 4:4:4 has identical geometry but still needs a luma-derived mask.
        assert!(matches!(
            Node::observe(
                &s,
                RegionAddress {
                    component: Component::Cb,
                    ..root.address
                },
                None,
                chroma,
                0
            ),
            Err(Link::InputMismatch)
        ));
        let bounded = Limits {
            bytes: graph.json().unwrap().len() / 2,
            ..limits
        };
        assert!(matches!(
            Graph::from_native(&s, request, &frame, sample.clone(), bounded),
            Err(DependencyError::ByteLimit { .. })
        ));
    }

    #[test]
    fn chroma_difference_mask_charges_each_luma_point_before_source_replay() {
        let data = include_bytes!("../../../../codec/av2/tests/data/avm-difference-420-10.obu");
        let (s, request, frame) = av2_probe(data.to_vec(), PictureId(4), (7, 7));
        let request = Request {
            component: Component::Cb,
            ..request
        };
        let mut remaining = 3;
        let batch = native_samples(&s, request, &mut remaining, &mut || false).unwrap();
        assert!(matches!(batch[0], Err(Link::ProbeLimit)));
        assert_eq!(remaining, 3);
        // The 37-wide picture ends partway through the first chroma
        // footprint, so there is no fourth luma sample to schedule. The
        // next point reaches reference replay before padding is discovered.
        let mut remaining = 8;
        let batch = native_samples(
            &s,
            Request {
                positions: Positions::Coded(&[(18, 8), (16, 8), (3, 3), (0, 0)]),
                ..request
            },
            &mut remaining,
            &mut || false,
        )
        .unwrap();
        assert!(
            batch[..2]
                .iter()
                .all(|point| matches!(point, Err(Link::OutsideCrop)))
        );
        assert_eq!(batch[2].as_ref().unwrap().value, 439);
        assert!(matches!(batch[3], Err(Link::ProbeLimit)));
        assert_eq!(remaining, 0);
        let limits = Limits {
            probes: 5,
            depth: 1,
            ..Limits::default()
        };
        let trace = |probes, replay| {
            trace_native(
                &s,
                request,
                &frame,
                Limits { probes, ..limits },
                replay,
                || false,
            )
        };
        assert!(matches!(
            trace(4, native_samples as Replay),
            Err(DependencyError::Region {
                reason: Link::ProbeLimit,
                ..
            })
        ));
        let graph = trace(5, native_samples).unwrap();
        let root = &graph.nodes[0];
        assert_eq!((root.value, root.operations.len()), (439, 10));
        for (i, op) in root.operations.iter().enumerate() {
            assert_eq!(
                op.component,
                if i < 2 { Component::Cb } else { Component::Y }
            );
            assert!(op.edges.iter().any(|e| e.link == Link::ProbeLimit));
            assert!(
                op.edges
                    .iter()
                    .all(|e| matches!(e.link, Link::ProbeLimit | Link::LoadedOnly))
            );
        }
        let dishonest = trace(5, |s, q, remaining, stop| {
            let mut available = *remaining;
            native_samples(s, q, &mut available, stop)
        });
        assert!(matches!(
            dishonest,
            Err(DependencyError::Region {
                reason: Link::InputMismatch,
                ..
            })
        ));
        let mut remaining = 4;
        let sample = native_samples(&s, request, &mut remaining, &mut || false)
            .unwrap()
            .remove(0)
            .unwrap();
        assert_eq!(remaining, 0);
        assert!(matches!(
            Graph::from_native(
                &s,
                request,
                &frame,
                sample.clone(),
                Limits {
                    probes: 4,
                    ..limits
                }
            ),
            Err(DependencyError::Region {
                reason: Link::ProbeLimit,
                ..
            })
        ));
        for corruption in 0..6 {
            let mut bad = sample.clone();
            let Sources::MaskedChroma { inputs, luma } = &mut bad.sources else {
                panic!()
            };
            match corruption {
                0 => {
                    luma.pop();
                }
                1 => luma.swap(1, 2),
                2 => luma[0].value ^= 1,
                3 => luma[1].inputs.swap(0, 1),
                4 => {
                    luma[3].inputs[1].reads.pop();
                }
                _ => {
                    // A complete, but differently bound, luma input is not
                    // evidence about this block's chosen local reference.
                    let Operation::Av2CompoundTranslation { prediction, .. } =
                        &mut inputs[0].operation
                    else {
                        panic!()
                    };
                    prediction.ref_idx += 3;
                }
            }
            assert!(matches!(
                Graph::from_native(&s, request, &frame, bad, limits),
                Err(DependencyError::Region {
                    reason: Link::InputMismatch,
                    ..
                })
            ));
        }
        assert!(matches!(
            Graph::from_native(
                &s,
                request,
                &frame,
                sample,
                Limits {
                    bytes: 1024,
                    ..limits
                }
            ),
            Err(DependencyError::ByteLimit { .. })
        ));
        assert_eq!(
            trace(5, native_samples).unwrap().json().unwrap(),
            graph.json().unwrap()
        );
    }

    #[test]
    fn chroma_mask_failures_do_not_publish_partial_inputs_or_poison_the_next_sample() {
        let data = include_bytes!("../../../../codec/av2/tests/data/avm-difference-444-8.obu");
        let (s, request, _) = av2_probe(data.to_vec(), PictureId(3), (0, 0));
        let request = Request {
            component: Component::Cr,
            positions: Positions::Coded(&[(0, 56), (0, 57), (8, 0), (0, 0), (0, 1)]),
            ..request
        };
        let mut remaining = 3;
        let batch = native_samples(&s, request, &mut remaining, &mut || false).unwrap();
        assert!(
            batch[..2]
                .iter()
                .all(|p| matches!(p, Err(Link::OutsideCrop)))
        );
        assert!(matches!(batch[2], Err(Link::Unverified)));
        let sample = batch[3].as_ref().unwrap();
        assert_eq!((sample.value, sample.auxiliary_probes()), (166, 1));
        assert!(matches!(batch[4], Err(Link::ProbeLimit)));
        assert_eq!(remaining, 0);
        let mut remaining = usize::MAX;
        let batch = native_samples(
            &s,
            Request {
                positions: Positions::Coded(&[(0, 0); MAX_PROBES]),
                ..request
            },
            &mut remaining,
            &mut || false,
        )
        .unwrap();
        assert!(batch.iter().all(|p| matches!(p, Err(Link::ProbeLimit))));
    }

    #[test]
    fn mask_replay_deduplicates_extended_reads_only_within_each_plane() {
        let data = include_bytes!("../../../../codec/av2/tests/data/avm-difference-444-8.obu");
        let (s, request, frame) = av2_probe(data.to_vec(), PictureId(3), (0, 0));
        // AVM reads the same positions in Cb and Y. After the root and
        // one mask position, five distinct Cb samples leave one Y probe.
        let graph = trace_native(
            &s,
            Request {
                component: Component::Cb,
                ..request
            },
            &frame,
            Limits {
                probes: 8,
                depth: 1,
                ..Limits::default()
            },
            |s, q, remaining, stop| {
                if let Positions::Coded(points) = q.positions {
                    let expected: &[_] = match (q.component, q.picture) {
                        (Component::Cb, PictureId(0)) => &[(0, 0), (0, 1)],
                        (Component::Cb, PictureId(1)) => &[(0, 0), (0, 1), (0, 2)],
                        (Component::Y, PictureId(0)) => &[(0, 0)],
                        other => panic!("unexpected replay {other:?}"),
                    };
                    assert_eq!(points, expected);
                }
                native_samples(s, q, remaining, stop)
            },
            || false,
        )
        .unwrap();
        let ops = &graph.nodes[0].operations;
        assert_eq!(ops.len(), 4);
        for (i, op) in ops.iter().enumerate() {
            for edge in &op.edges {
                if edge.link != Link::LoadedOnly {
                    let exhausted = i == 3 || (i == 2 && edge.read.at != (0, 0));
                    assert_eq!(edge.link == Link::ProbeLimit, exhausted);
                }
            }
        }
    }

    #[test]
    fn horizontal_and_full_resolution_chroma_charge_two_and_one_luma_points() {
        let half = include_bytes!("../../../../codec/av2/tests/data/avm-difference-422-8.obu");
        let full = include_bytes!("../../../../codec/av2/tests/data/avm-difference-444-8.obu");
        for (data, picture, at, count, value) in [
            (half.as_slice(), PictureId(4), (19, 32), 2, 96),
            (full.as_slice(), PictureId(3), (0, 0), 1, 183),
        ] {
            let (s, request, frame) = av2_probe(data.to_vec(), picture, at);
            let request = Request {
                component: Component::Cb,
                ..request
            };
            let trace = |probes| {
                trace_native(
                    &s,
                    request,
                    &frame,
                    Limits {
                        probes,
                        ..Limits::default()
                    },
                    native_samples,
                    || false,
                )
            };
            assert!(matches!(
                trace(count),
                Err(DependencyError::Region {
                    reason: Link::ProbeLimit,
                    ..
                })
            ));
            let graph = trace(count + 1).unwrap();
            assert_eq!(graph.nodes[0].operations.len(), 2 * (count + 1));
            assert_eq!(graph.nodes[0].value, value);
        }
    }

    #[test]
    fn wedge_weights_bind_both_legs_without_additional_luma_probes() {
        use analyzer_playback::dependencies::native::{Av2WedgeMask, Blend};
        let bytes = include_bytes!("../../../../codec/av2/tests/data/avm-wedge-420-10.obu");
        let (s, request, frame) = av2_probe(bytes.to_vec(), PictureId(2), (24, 14));
        let request = Request {
            component: Component::Cb,
            ..request
        };
        let limits = Limits {
            probes: 1,
            ..Limits::default()
        };
        let graph = trace_native(&s, request, &frame, limits, native_samples, || false).unwrap();
        let node = &graph.nodes[0];
        assert!(matches!(node.blend, Some(Blend::WedgeMask)));
        assert_eq!(node.value, 245);
        assert_eq!(node.operations.len(), 2);
        assert!(
            node.operations[0]
                .edges
                .iter()
                .all(|e| e.link == Link::LoadedOnly)
        );
        assert!(
            node.operations[1]
                .edges
                .iter()
                .any(|e| e.link == Link::DepthLimit)
        );

        let sample = native_samples(&s, request, &mut 0, &mut || false)
            .unwrap()
            .remove(0)
            .unwrap();
        assert_eq!(sample.auxiliary_probes(), 0);
        let reject = |edit: fn(usize, &mut Av2WedgeMask)| {
            let mut bad = sample.clone();
            let Sources::Average(pair) = &mut bad.sources else {
                panic!()
            };
            for (i, leg) in pair.iter_mut().enumerate() {
                let Operation::Av2CompoundTranslation {
                    weighting: Some(Av2CompoundWeight::WedgeMask(mask)),
                    ..
                } = &mut leg.operation
                else {
                    panic!()
                };
                edit(i, mask);
            }
            assert!(matches!(
                Graph::from_native(&s, request, &frame, bad, limits),
                Err(DependencyError::Region {
                    reason: Link::InputMismatch,
                    ..
                })
            ));
        };
        reject(|i, m| m.index += i as u8);
        reject(|_, m| m.index = 68);
        reject(|i, m| m.inverted ^= i == 0);
        reject(|_, m| m.denominator = 63);
        reject(|i, m| m.weight = [1, 64][i]);
        reject(|i, m| m.weight = [64, 0][i]);
    }

    #[test]
    fn saturated_difference_mask_keeps_the_zero_weight_source() {
        use analyzer_playback::dependencies::ReadRole;
        let bytes = include_bytes!("../../../../codec/av2/tests/data/avm-difference-420-10.obu");
        let (s, request, _) = av2_probe(bytes.to_vec(), PictureId(4), (6, 6));
        let mut sample = native_samples(&s, request, &mut 0, &mut || false)
            .unwrap()
            .remove(0)
            .unwrap();
        let Sources::Average(pair) = &mut sample.sources else {
            panic!()
        };
        // Synthetic high-contrast inputs on the two measured grids. At
        // (6,6) neither kernel uses extension. Feeding these values to
        // SamplePlan::prepare gives the signed Q4 pair below. The inverted
        // mask saturates and the second prediction clips to zero.
        for (i, leg) in pair.iter_mut().enumerate() {
            let Operation::Av2CompoundTranslation {
                weighting: Some(Av2CompoundWeight::DifferenceMask(mask)),
                prediction,
                ..
            } = &mut leg.operation
            else {
                panic!()
            };
            assert!(mask.inverted);
            mask.weight = [0, 64][i];
            prediction.interpolated = [23657, -8727][i];
            for read in &mut leg.reads {
                assert!(read.extended_from.is_none());
                read.value = match read.role {
                    ReadRole::Fir([x, y]) if (x * y > 0) == (i == 0) => 1023,
                    _ => 0,
                };
            }
        }
        sample.value = 0;
        let at = RegionAddress {
            picture: request.picture,
            component: Component::Y,
            at: sample.coded,
            stage: Boundary::Reference,
        };
        let node = Node::observe(&s, at, None, sample.clone(), 0).unwrap();
        for input in &node.operations {
            assert!(input.edges.iter().any(|e| e.link == Link::DepthLimit));
            assert!(
                input
                    .edges
                    .iter()
                    .all(|e| (e.read.role == ReadRole::LoadedOnly) == (e.link == Link::LoadedOnly))
            );
        }
        // Exercise both signs on a synthetic 4:4:4 projection. The same
        // measured luma pair determines the mask. Only the zero-weight
        // color input has no causal edges, and its reads remain visible.
        use analyzer_playback::{PlaneLayout, dependencies::native::MaskSample};
        let Sources::Average(pair) = sample.sources else {
            panic!()
        };
        for (inverted, weight, value) in [(true, 0, 0), (false, 64, 1023)] {
            let mut luma = pair.clone();
            for (i, leg) in luma.iter_mut().enumerate() {
                let Operation::Av2CompoundTranslation {
                    weighting: Some(Av2CompoundWeight::DifferenceMask(mask)),
                    ..
                } = &mut leg.operation
                else {
                    panic!()
                };
                mask.inverted = inverted;
                mask.weight = [weight, 64 - weight][i];
            }
            let mut inputs = luma.clone();
            for leg in &mut inputs {
                let Operation::Av2CompoundTranslation { prediction, .. } = &mut leg.operation
                else {
                    panic!()
                };
                prediction.component_denominators = Some([8, 8]);
            }
            let chroma = analyzer_playback::dependencies::native::Sample {
                layout: PlaneLayout::Yuv444,
                value,
                sources: Sources::MaskedChroma {
                    inputs,
                    luma: vec![MaskSample {
                        at: at.at,
                        value,
                        inputs: luma,
                    }],
                },
                ..sample
            };
            let node = Node::observe(
                &s,
                RegionAddress {
                    component: Component::Cr,
                    ..at
                },
                None,
                chroma,
                0,
            )
            .unwrap();
            for (i, op) in node.operations.iter().enumerate() {
                assert_eq!(op.edges.len(), 64);
                assert_eq!(
                    op.edges.iter().all(|e| e.link == Link::LoadedOnly),
                    i == usize::from(!inverted)
                );
            }
        }
    }

    #[test]
    fn scaled_compound_requires_two_consistent_grids_and_all_prefetched_samples() {
        use analyzer_playback::dependencies::native::{Av2ImplicitMask, Blend, Contribution};
        let bytes =
            include_bytes!("../../../../codec/av2/tests/data/avm-scaled-compound-420-10.obu");
        let (s, request, frame) = av2_probe(bytes.to_vec(), PictureId(3), (10, 10));
        // The other leg remains readable. The 44-wide source of the
        // second leg lacks a zero-weight load at x=34 and an active load
        // at y=35. Neither probe may disturb a later point in this replay.
        let points = Request {
            positions: Positions::Coded(&[(34, 0), (10, 35), (33, 0), (10, 10)]),
            ..request
        };
        let batch = native_samples(&s, points, &mut 0, &mut || false).unwrap();
        assert!(matches!(batch[0], Err(Link::OutsideCrop)));
        assert!(matches!(batch[1], Err(Link::OutsideCrop)));
        assert_eq!(batch[2].as_ref().unwrap().value, 407);
        let sample = batch[3].as_ref().unwrap();
        let reject = |edit: fn(&mut [Contribution; 2])| {
            let mut bad = sample.clone();
            let Sources::Average(pair) = &mut bad.sources else {
                panic!()
            };
            edit(pair);
            assert!(matches!(
                Graph::from_native(&s, request, &frame, bad, Limits::default()),
                Err(DependencyError::Region {
                    reason: Link::InputMismatch,
                    ..
                })
            ));
        };
        reject(|pair| {
            let Operation::Av2CompoundTranslation { scale, .. } = &mut pair[1].operation else {
                panic!()
            };
            *scale = None;
        });
        reject(|pair| {
            let Operation::Av2CompoundTranslation {
                scale: Some(scale), ..
            } = &mut pair[0].operation
            else {
                panic!()
            };
            // Still covers (10,10) and leaves this leg's own phase intact.
            scale.block_size[0] = 32;
        });
        reject(|pair| {
            let Operation::Av2CompoundTranslation {
                scale: Some(scale), ..
            } = &mut pair[1].operation
            else {
                panic!()
            };
            scale.step_1024[1] += 1;
        });
        reject(|pair| {
            let Operation::Av2CompoundTranslation { prediction, .. } = &mut pair[1].operation
            else {
                panic!()
            };
            prediction.slot = 0;
        });
        reject(|pair| {
            for input in pair {
                let Operation::Av2CompoundTranslation { weighting, .. } = &mut input.operation
                else {
                    panic!()
                };
                // The numerical average is unchanged, but §7.13.3.14
                // excludes scaled references from the implicit mask.
                *weighting = Some(Av2CompoundWeight::ImplicitMask(Av2ImplicitMask {
                    weight: 1,
                    denominator: Av2ImplicitMask::DENOMINATOR,
                }));
            }
        });
        let graph = trace_native(
            &s,
            request,
            &frame,
            Limits {
                depth: 1,
                probes: 2,
                ..Limits::default()
            },
            native_samples,
            || false,
        )
        .unwrap();
        let root = &graph.nodes[0];
        assert_eq!(root.value, 299);
        assert!(matches!(root.blend, Some(Blend::EqualAverage)));
        let second = &root.operations[1].edges;
        assert_eq!(root.operations[0].edges.len(), 64);
        assert_eq!(second.len(), 8);
        assert_eq!(
            second.iter().filter(|e| e.link == Link::LoadedOnly).count(),
            7
        );
        assert_eq!(second[3].read.at, (12, 12));
        assert_eq!(second[3].link, Link::ProbeLimit);
        assert!(matches!(
            Graph::from_native(
                &s,
                request,
                &frame,
                sample.clone(),
                Limits {
                    bytes: graph.json().unwrap().len() / 2,
                    ..Limits::default()
                }
            ),
            Err(DependencyError::ByteLimit { .. })
        ));
        // A cold replay with room for all active reads reaches picture 2
        // through the sole contributing row of this second input. It is
        // itself predicted from the two independently scaled CWP inputs.
        let full = trace_native(
            &s,
            request,
            &frame,
            Limits {
                depth: 1,
                probes: 64,
                ..Limits::default()
            },
            native_samples,
            || false,
        )
        .unwrap();
        assert_eq!(full.nodes.len(), 2);
        assert_eq!(full.nodes[0].operations[1].edges[3].link, Link::Node(1));
        let child = &full.nodes[1];
        assert_eq!(child.address.picture, PictureId(2));
        assert_eq!(child.value, 344);
        assert!(matches!(child.blend, Some(Blend::Cwp)));
        for (i, input) in child.operations.iter().enumerate() {
            assert_eq!(input.picture, PictureId(i as u32));
            assert_eq!(input.edges.len(), 64);
        }
    }

    #[test]
    fn mixed_compound_checks_the_plain_extent_even_when_the_tap_is_interior() {
        let bytes = include_bytes!("../../../../codec/av2/tests/data/avm-scaled-cwp-420-8.obu");
        let (s, request, frame) = av2_probe(bytes.to_vec(), PictureId(2), (16, 16));
        let mut sample = native_samples(&s, request, &mut 0, &mut || false)
            .unwrap()
            .remove(0)
            .unwrap();
        let Sources::Average(pair) = &mut sample.sources else {
            panic!()
        };
        let Operation::Av2CompoundTranslation {
            prediction,
            scale: None,
            ..
        } = &mut pair[0].operation
        else {
            panic!()
        };
        assert_eq!(prediction.reference_extent, [48, 48]);
        prediction.reference_extent = [40, 40];
        assert!(matches!(
            Graph::from_native(&s, request, &frame, sample, Limits::default()),
            Err(DependencyError::Region {
                reason: Link::InputMismatch,
                ..
            })
        ));
    }

    #[test]
    fn compound_av2_budgets_both_footprints_and_rejects_incomplete_pairs() {
        use analyzer_playback::dependencies::{
            ReadRole,
            native::{Blend, MAX_INPUT_READS},
        };
        let (mut s, request, frame) = compound_av2(false, (0, 0));
        let trace = |limits| trace_native(&s, request, &frame, limits, native_samples, || false);
        let limits = Limits {
            depth: 1,
            probes: 1,
            ..Limits::default()
        };
        let full = trace(limits).unwrap();
        let root = &full.nodes[0];
        assert_eq!(root.value, 780);
        assert!(matches!(root.blend, Some(Blend::EqualAverage)));
        assert_eq!(root.operations.len(), 2);
        for input in &root.operations {
            assert_eq!(input.edges.len(), MAX_INPUT_READS);
            assert!(input.edges.iter().any(|e| e.link == Link::ProbeLimit));
            assert!(input.edges.iter().any(|e| e.link == Link::LoadedOnly));
            for edge in &input.edges {
                assert_eq!(
                    edge.link,
                    if edge.read.role == ReadRole::LoadedOnly {
                        Link::LoadedOnly
                    } else {
                        Link::ProbeLimit
                    }
                );
            }
        }
        // One footprint would fit, both must be accounted together.
        assert!(matches!(
            trace(Limits {
                bytes: full.json().unwrap().len() * 3 / 4,
                ..limits
            }),
            Err(DependencyError::ByteLimit { .. })
        ));
        let sample = native_samples(&s, request, &mut 0, &mut || false)
            .unwrap()
            .remove(0)
            .unwrap();
        let Sources::Average(pair) = sample.sources.clone() else {
            panic!()
        };
        let reject = |sources| {
            let mut invalid = sample.clone();
            invalid.sources = sources;
            assert!(matches!(
                Graph::from_native(&s, request, &frame, invalid, limits),
                Err(DependencyError::Region {
                    reason: Link::InputMismatch,
                    ..
                })
            ));
        };
        reject(Sources::Single(pair[0].clone()));
        reject(Sources::Average([pair[1].clone(), pair[0].clone()]));
        reject(Sources::Average([pair[0].clone(), pair[0].clone()]));
        let mut extra = pair.clone();
        extra[1].reads.push(pair[1].reads[0]);
        reject(Sources::Average(extra));
        let mut wrong = pair.clone();
        wrong[1].reference = pair[0].reference;
        reject(Sources::Average(wrong));
        let mut wrong = pair.clone();
        let Operation::Av2CompoundTranslation { prediction, .. } = &mut wrong[1].operation else {
            panic!()
        };
        prediction.interpolated = i32::MAX;
        reject(Sources::Average(wrong));
        // Equal and opposite changes preserve the average but contradict
        // the two filter footprints. Both inputs must independently replay.
        let mut wrong = pair.clone();
        for (leg, offset) in wrong.iter_mut().zip([1, -1]) {
            let Operation::Av2CompoundTranslation { prediction, .. } = &mut leg.operation else {
                panic!()
            };
            prediction.interpolated += offset;
        }
        reject(Sources::Average(wrong));
        let mut wrong = pair;
        let Operation::Av2CompoundTranslation {
            fractional_bits, ..
        } = &mut wrong[1].operation
        else {
            panic!()
        };
        *fractional_bits = 0;
        reject(Sources::Average(wrong));
        let damaged = root.operations[1].record.0 as usize;
        s.frames[damaged].is_corrupted = true;
        assert!(matches!(
            Graph::from_native(&s, request, &frame, sample, limits),
            Err(DependencyError::Region {
                reason: Link::Damaged,
                ..
            })
        ));
        let replay = |s: &AnalysisSession| {
            trace_native(s, request, &frame, limits, native_samples, || false)
        };
        assert!(matches!(replay(&s), Err(DependencyError::Region { .. })));
        s.frames[damaged].is_corrupted = false;
        assert_eq!(replay(&s).unwrap().json().unwrap(), full.json().unwrap());

        // The first probe has residuals. A later point still has two valid
        // source pictures and must not inherit a neighbouring failure.
        let batch = Request {
            picture: PictureId(2),
            positions: Positions::Coded(&[(0, 0), (32, 9), (64, 0)]),
            ..request
        };
        let result = native_samples(&s, batch, &mut 0, &mut || false).unwrap();
        assert!(matches!(result[0], Err(Link::Unverified)));
        let good = result[1].as_ref().unwrap();
        assert_eq!(good.value, 607);
        assert!(matches!(good.sources, Sources::Average(_)));
        assert!(matches!(result[2], Err(Link::OutsideCrop)));
    }

    #[test]
    fn integer_luma_batches_resolve_each_picture_in_one_record_and_preserve_failures() {
        let s = Inputs::from_bytes("overlay.ivf", OVERLAY.into(), None).unwrap();
        let picture = PictureId(5);
        let producer = |id| {
            let graph = s.presentation();
            graph.action(graph.picture(id).unwrap().producer).unwrap()
        };
        let record = producer(picture).record;
        let points = [(64, 64), (128, 0), (0, 80), (0, 64), (0, 0)];
        let request = Request {
            picture,
            component: Component::Y,
            positions: Positions::Coded(&points),
        };
        let inputs = native_samples(&s, request, &mut 0, &mut || false).unwrap();
        assert!(matches!(inputs[1], Err(Link::OutsideCrop)));
        // AVM 1.0.0 AV2_GET_REFERENCE after IVF record 1. The mask
        // keeps both a hidden key picture and a later deferred producer.
        let masked = inputs[3].as_ref().unwrap();
        assert_eq!((masked.coded, masked.value), ((0, 64), 44));
        let Sources::Average(pair) = &masked.sources else {
            panic!()
        };
        for (i, source, slot, y, value) in [(0, 0, 0, 80, 72), (1, 4, 3, 48, 15)] {
            let input = &pair[i];
            assert_eq!(input.reference, PictureId(source));
            let Operation::Av2CompoundTranslation {
                weighting: Some(Av2CompoundWeight::ImplicitMask(mask)),
                prediction,
                ..
            } = input.operation
            else {
                panic!()
            };
            assert_eq!((mask.weight, mask.denominator), (1, 2));
            assert_eq!(prediction.slot, slot);
            assert_eq!(prediction.source_unit, producer(input.reference).units[0]);
            assert_eq!((input.reads[0].at, input.reads[0].value), ((0, y), value));
        }
        for (index, id, at, value) in [
            (0, 4, (16, 16), 156),
            (2, 3, (64, 16), 100),
            (4, 2, (32, 32), 44),
        ] {
            let sample = inputs[index].as_ref().unwrap();
            assert_eq!(sample.coded, points[index]);
            assert_eq!(sample.value, value);
            let Sources::Single(input) = &sample.sources else {
                panic!()
            };
            assert_eq!(input.reference, PictureId(id));
            let src = producer(input.reference);
            assert_eq!(src.record, record);
            let Operation::Av2IntegerTranslation { source_unit, .. } = input.operation else {
                panic!()
            };
            assert_eq!(source_unit, src.units[0]);
            assert_eq!(input.reads[0].at, at);
        }
        let DecodeState::Ready(frame) = playback().video().decode_selection(
            &s,
            record,
            VideoSelection::Picture(picture),
            || false,
        ) else {
            panic!()
        };
        let request = Request {
            positions: Positions::Lock {
                visible: (0, 0),
                display: None,
            },
            ..request
        };
        let trace = |probes, replay| {
            trace_native(
                &s,
                request,
                &frame,
                Limits {
                    depth: 1,
                    probes,
                    ..Limits::default()
                },
                replay,
                || false,
            )
            .unwrap()
        };
        let limited = trace(1, native_samples as Replay);
        assert_eq!(
            limited.nodes[0].operations[0].edges[0].link,
            Link::ProbeLimit
        );
        let changed = trace(2, |s, q, remaining, stop| {
            let mut samples = native_samples(s, q, remaining, stop)?;
            if q.picture == PictureId(2) {
                let Sources::Single(input) = &mut samples[0].as_mut().unwrap().sources else {
                    panic!()
                };
                let Operation::Av2IntegerTranslation { delta, .. } = &mut input.operation else {
                    panic!()
                };
                delta[0] += 8;
            }
            Ok(samples)
        });
        assert_eq!(
            changed.nodes[0].operations[0].edges[0].link,
            Link::InputMismatch
        );
        let full = trace(2, native_samples);
        assert_eq!(full.nodes.len(), 2);
        assert_eq!(full.nodes[1].operations[0].picture, PictureId(0));
        assert_eq!(full.nodes[1].operations[0].edges[0].read.at, (48, 48));
    }

    #[test]
    fn multiple_producers_in_one_ivf_record_retain_their_own_coded_units() {
        let obu = include_bytes!("../../../../codec/av2/tests/data/avm-bru-order-16.obu");
        let mut file = include_bytes!("../../../inputs/tests/svt-av2.ivf")[..32].to_vec();
        file[24..28].copy_from_slice(&1u32.to_le_bytes());
        file.extend_from_slice(&(obu.len() as u32).to_le_bytes());
        file.extend_from_slice(&0u64.to_le_bytes());
        file.extend_from_slice(obu);
        let s = Inputs::from_bytes("one.ivf", file.into(), None).unwrap();
        let index = s.presentation();
        assert_eq!(index.pictures().len(), 7);
        let picture = PictureId(5);
        let record = index
            .action(index.picture(picture).unwrap().producer)
            .unwrap()
            .record;
        let DecodeState::Ready(frame) = playback().video().decode_selection(
            &s,
            record,
            VideoSelection::Picture(picture),
            || false,
        ) else {
            panic!("missing BRU producer")
        };
        let request = Request {
            picture,
            component: Component::Cb,
            positions: Positions::Lock {
                visible: (127, 95),
                display: None,
            },
        };
        let graph = trace_native(
            &s,
            request,
            &frame,
            Limits {
                depth: MAX_DEPTH,
                ..Limits::default()
            },
            native_samples,
            || false,
        )
        .unwrap();
        assert_eq!(graph.nodes.len(), 4);
        for (n, node) in graph.nodes.iter().enumerate() {
            assert_eq!(node.record, record);
            assert_eq!(node.address.picture, PictureId(5 - n as u32));
            assert_eq!(node.address.at, (63, 47));
            assert_eq!(node.value, 78);
            assert_eq!(node.unit, index.action(node.producer).unwrap().units[0]);
            assert_ne!(node.producer, node.operations[0].producer);
            assert_eq!(node.operations[0].record, record);
        }
    }

    #[test]
    fn cold_replays_respect_probe_and_byte_limits_without_poisoning_the_next_trace() {
        let (s, request, frame) = wide_order();
        let limits = Limits {
            depth: MAX_DEPTH,
            ..Limits::default()
        };
        let trace =
            |limits| trace_native(&s, request, &frame, limits, native_samples, || false).unwrap();
        let full = trace(limits);
        assert_eq!(full.nodes.len(), 4);
        let short = trace(Limits {
            probes: 2,
            ..limits
        });
        assert_eq!(short.nodes.len(), 2);
        assert_eq!(short.nodes[1].operations[0].edges[0].link, Link::ProbeLimit);
        let bytes = short.json().unwrap().len() + 16;
        let bounded = trace(Limits { bytes, ..limits });
        assert_eq!(bounded.nodes.len(), 2);
        assert_eq!(
            bounded.nodes[1].operations[0].edges[0].link,
            Link::ByteLimit
        );
        assert!(bounded.json().unwrap().len() <= bytes);
        assert!(matches!(
            trace_native(&s, request, &frame, limits, native_samples, || true),
            Err(DependencyError::Cancelled)
        ));
        assert_eq!(trace(limits).json().unwrap(), full.json().unwrap());
        let coded = |points| Request {
            positions: Positions::Coded(points),
            ..request
        };
        let inputs = native_samples(&s, coded(&[(7, 9), (128, 0)]), &mut 0, &mut || false).unwrap();
        assert_eq!(inputs[0].as_ref().unwrap().value, 50);
        assert!(matches!(inputs[1], Err(Link::OutsideCrop)));
        assert!(matches!(
            native_samples(&s, coded(&[(0, 0); MAX_PROBES + 1]), &mut 0, &mut || false),
            Err(Link::ProbeLimit)
        ));
    }

    #[test]
    fn wrong_display_damaged_source_and_changed_dependency_never_become_verified_edges() {
        let (mut s, request, frame) = wide_order();
        let wrong = Request {
            positions: Positions::Lock {
                visible: (7, 9),
                display: Some(DisplayEventId(1)),
            },
            ..request
        };
        assert!(matches!(
            native_samples(&s, wrong, &mut 0, &mut || false),
            Err(Link::InputMismatch)
        ));
        let limits = Limits {
            depth: MAX_DEPTH,
            ..Limits::default()
        };
        let graph = trace_native(
            &s,
            request,
            &frame,
            limits,
            |s, q, remaining, stop| {
                let mut samples = native_samples(s, q, remaining, stop)?;
                if q.picture == PictureId(5) {
                    let sample = samples[0].as_mut().unwrap();
                    sample.value += 1;
                    let Sources::Single(source) = &mut sample.sources else {
                        panic!()
                    };
                    source.reads[0].value = sample.value;
                }
                Ok(samples)
            },
            || false,
        )
        .unwrap();
        assert_eq!(graph.nodes.len(), 1);
        assert_eq!(
            graph.nodes[0].operations[0].edges[0].link,
            Link::InputMismatch
        );
        let source = graph.nodes[0].operations[0].record;
        s.frames[source.0 as usize].is_corrupted = true;
        assert!(matches!(
            trace_native(&s, request, &frame, limits, native_samples, || false),
            Err(DependencyError::Region { .. })
        ));
    }
}
