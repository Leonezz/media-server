//! H.266 D.2.2, D.12.11 and H.274 §8.28. The containing PU, target
//! layer and activation lifetime are three distinct association domains.
use super::{AuSei, PictureTargets, PuSei, Source, bit, payload, rbsp};
use crate::{VvcCodecError, VvcCodecResult, VvcLayerId, VvcNalUnit};
use bytes::Bytes;
use codec_h26x::{SeiPayload, VvcNeuralSignal as Signal, VvcSeiMessages};
use std::collections::BTreeMap;

mod history;
pub(super) use history::{History, layers};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcNeuralUpdateKind {
    Characteristics {
        id: u32,
        base: bool,
        ignored: bool,
    },
    Activation {
        target_id: u32,
        base: bool,
        persistent: bool,
    },
    Cancel {
        target_id: u32,
    },
    InvalidCharacteristics,
    InvalidActivation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcNeuralUpdate {
    /// Index in the entire AU, not in the target picture's VCL or SEI list.
    pub nal: usize,
    /// Logical byte of the payload after its SEI header.
    pub rbsp_offset: u32,
    pub kind: VvcNeuralUpdateKind,
    /// False for partial or unknown subpicture coverage.
    pub whole_picture: bool,
    /// The target layer's first VCL, independent of the SEI carrier layer.
    pub before_first_vcl: bool,
    /// The ID and required base or update can be resolved for the entire
    /// picture in decoding order. This does not assert output applicability.
    pub target_known: bool,
}

impl From<&Signal> for VvcNeuralUpdateKind {
    fn from(value: &Signal) -> Self {
        match value {
            Signal::Characteristics(c) => Self::Characteristics {
                id: c.nnpfc_id,
                base: c.nnpfc_base_flag,
                ignored: c.ignored(),
            },
            Signal::Activation(a) => {
                let target_id = a.nnpfa_target_id;
                match &a.activation {
                    Some(p) => Self::Activation {
                        target_id,
                        base: p.nnpfa_target_base_flag,
                        persistent: p.nnpfa_persistence_flag,
                    },
                    None => Self::Cancel { target_id },
                }
            }
            Signal::InvalidActivation => Self::InvalidActivation,
            Signal::InvalidCharacteristics => Self::InvalidCharacteristics,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Update {
    source: Source,
    kind: VvcNeuralUpdateKind,
    layers: u64,
    whole: u64,
    before: u64,
    known: u64,
    // Evidence that this is the first base, not a possible repeat in
    // a cold fragment or after removal of another carrier by C.6.
    first_base: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Updates(Vec<Update>);

impl Updates {
    pub(super) fn heap_bytes(&self) -> usize {
        self.0.capacity() * size_of::<Update>()
    }
}

impl PictureTargets {
    pub(in crate::access) fn neural_updates(
        &self,
        layer: VvcLayerId,
        physical: bool,
    ) -> impl Iterator<Item = VvcNeuralUpdate> + '_ {
        NeuralInput {
            updates: &self.neural,
            layer,
        }
        .records(physical)
        .map(|(event, _)| event)
    }

    pub(super) fn neural_input(&self, layer: VvcLayerId) -> Option<NeuralInput<'_>> {
        (!self.neural.0.is_empty()).then_some(NeuralInput {
            updates: &self.neural,
            layer,
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) struct NeuralInput<'a> {
    updates: &'a Updates,
    layer: VvcLayerId,
}

impl<'a> NeuralInput<'a> {
    pub(crate) fn records(
        self,
        physical: bool,
    ) -> impl Iterator<Item = (VvcNeuralUpdate, bool)> + 'a {
        let mask = bit(self.layer);
        self.updates
            .0
            .iter()
            .filter(move |u| u.layers & mask != 0)
            .map(move |u| {
                (
                    VvcNeuralUpdate {
                        nal: if physical {
                            u.source.raw
                        } else {
                            u.source.kept
                        },
                        rbsp_offset: u.source.offset,
                        kind: u.kind,
                        whole_picture: u.whole & mask != 0,
                        before_first_vcl: u.before & mask != 0,
                        target_known: u.known & mask != 0,
                    },
                    u.first_base & mask != 0,
                )
            })
    }
}

#[derive(Clone, Default)]
struct Local {
    // A second declaration is possible only after a base in this same NAL.
    first: Option<(usize, SeiPayload, u32)>,
    seen: bool,
    activation: bool,
}

#[derive(Clone, Default)]
pub(super) struct Pu {
    ids: BTreeMap<u32, Local>,
    first_activation: Option<usize>,
}

impl Pu {
    // This check belongs to the physical PU, not to a target layer.
    // A prefix between two slices is part of the same PU. The external
    // extraction entry resolves that boundary only at the next VCL.
    pub(super) fn observe(
        &mut self,
        nal: &VvcNalUnit,
        messages: &VvcSeiMessages,
        index: usize,
    ) -> VvcCodecResult<()> {
        let mut bytes = None;
        for (h, offset, _, _, signal) in messages.neural_payloads(nal.header().nuh_layer_id.get()) {
            match signal {
                Signal::Characteristics(c) if !c.ignored() => {
                    let local = self.ids.entry(c.nnpfc_id).or_default();
                    if local.activation {
                        return Err(VvcCodecError::picture("NNPFC follows NNPFA in PU"));
                    }
                    if local.seen {
                        let Some((i, previous, start)) = local.first.take() else {
                            return Err(VvcCodecError::picture(
                                "invalid NNPFC count or base order in PU",
                            ));
                        };
                        if i != index {
                            return Err(VvcCodecError::picture(
                                "NNPFC pair split across NAL units",
                            ));
                        }
                        let data = bytes.get_or_insert_with(|| rbsp(nal));
                        if payload(data, previous, start)? == payload(data, h, offset)? {
                            return Err(VvcCodecError::picture("duplicate NNPFC in PU"));
                        }
                    } else {
                        local.seen = true;
                        local.first = c.nnpfc_base_flag.then_some((index, h, offset));
                    }
                }
                Signal::Activation(a) => {
                    self.ids.entry(a.nnpfa_target_id).or_default().activation = true;
                    self.first_activation.get_or_insert(index);
                }
                _ => (),
            }
        }
        Ok(())
    }
}

impl PuSei {
    pub(in crate::access::assembler) fn check_neural_output(
        &self,
        picture: &super::super::Picture,
    ) -> Result<(), (usize, VvcCodecError)> {
        if let Some(index) = self.neural.first_activation
            && picture.picture_header().ph_pic_output_flag == Some(false)
        {
            return Err((index, VvcCodecError::picture("NNPFA on non-output picture")));
        }
        Ok(())
    }
}

struct Event {
    update: Update,
    signal: Signal,
    // Borrow the current AU's RBSP backing only until the AU closes.
    data: Bytes,
}

#[derive(Default)]
pub(super) struct Pending {
    pub(super) projected: bool,
    pub(super) vcl: u64,
    events: Vec<Event>,
}

impl AuSei<'_> {
    pub(super) fn observe_neural(
        &mut self,
        nal: &VvcNalUnit,
        messages: &VvcSeiMessages,
        raw: usize,
        kept: usize,
        bytes: &mut Option<Bytes>,
    ) -> VvcCodecResult<()> {
        for (header, offset, mask, ids, signal) in
            messages.neural_payloads(nal.header().nuh_layer_id.get())
        {
            let layers = mask
                & if self.timing.pictures.is_some() {
                    self.targets.packing.layers
                } else {
                    self.layers
                };
            // Include ignored and partial records, even if no target VCL
            // survives the projection. This bound also limits source slots.
            if layers == 0 {
                self.content.charge(1)?;
                continue;
            }
            self.content.charge_layers(layers, self.single, ids)?;
            let whole = if ids.is_empty() {
                layers
            } else {
                layers & self.single
            };
            let update = Update {
                source: Source { raw, kept, offset },
                kind: (&signal).into(),
                layers,
                whole,
                before: layers & !self.neural.vcl,
                known: 0,
                first_base: 0,
            };
            let data = payload(bytes.get_or_insert_with(|| rbsp(nal)), header, offset)?;
            self.neural.events.push(Event {
                update,
                signal,
                data,
            });
        }
        Ok(())
    }

    pub(in crate::access) fn check_neural(
        &mut self,
        actual: u64,
    ) -> Result<(), (usize, VvcCodecError)> {
        let linked = self.processing.has_orders(&self.nesting.processing);
        let declarations = &mut self.nesting.neural;
        if !self.neural.projected {
            declarations.start(self.targets.lighting.starts);
        }
        let mut checks = history::Checks::default();
        for mut event in self.neural.events.drain(..) {
            event.update.layers &= actual;
            if event.update.layers == 0 {
                continue;
            }
            let raw = event.update.source.raw;
            declarations
                .observe(&mut checks, &mut event)
                .map_err(|error| (raw, error))?;
            let u = &event.update;
            let whole = u.whole & u.layers;
            if linked && whole != 0 {
                use codec_h26x::VvcProcessingNeural as Filter;
                match &event.signal {
                    Signal::Characteristics(c) if !c.ignored() => self.processing.direct(
                        u.source,
                        whole,
                        u.before,
                        &event.data,
                        Filter::Characteristics {
                            id: c.nnpfc_id,
                            base: c.nnpfc_base_flag,
                            suitability: c
                                .properties
                                .as_ref()
                                .and_then(|p| p.explicit_suitability()),
                        },
                        None,
                    ),
                    Signal::Activation(a) if let Some(active) = &a.activation => {
                        let id = a.nnpfa_target_id;
                        let base = active.nnpfa_target_base_flag;
                        for l in layers(whole & u.known) {
                            if let Some(values) = declarations.suitability(&checks, l, id, base) {
                                self.processing.direct(
                                    u.source,
                                    1u64 << l,
                                    u.before,
                                    &event.data,
                                    Filter::Activation {
                                        target_id: id,
                                        base,
                                    },
                                    Some(values),
                                );
                            }
                        }
                    }
                    _ => (),
                }
            }
            self.targets.neural.0.push(event.update);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{MAX_AU_TARGETS, TimingOls};
    use super::*;
    use crate::{VvcNaluHeader, VvcNaluType, VvcSyntax};

    #[test]
    fn neural_work_includes_ignored_partial_and_absent_layer_records() {
        let timing = TimingOls::INFERRED;
        for (layers, data) in [
            (1, vec![210, 5, 1, 0, 0x10, 0x80, 1, 0x80]), // ignored purpose
            (1, vec![133, 5, 0x5a, 0xe0, 211, 1, 0x11, 0x80]), // one subpicture
            (2, vec![211, 1, 0x11, 0x80]),                // other layer
        ] {
            let n = VvcNalUnit::try_new(
                VvcNaluHeader::new(VvcNaluType::PrefixSeiNut),
                wire_codec::ebsp::rbsp_vec_to_ebsp_bytes(data),
            )
            .unwrap();
            let VvcSyntax::Sei(m) = n.syntax() else {
                panic!()
            };
            let mut a = AuSei::new(layers, 0, false, &timing);
            a.content.work = MAX_AU_TARGETS - 1;
            a.observe_neural(&n, m, 0, 0, &mut None).unwrap();
            assert_eq!(a.content.work, MAX_AU_TARGETS);
            assert!(matches!(
                a.observe_neural(&n, m, 1, 1, &mut None),
                Err(VvcCodecError::Wire(
                    wire_codec::WireCodecError::LengthOverflow { .. }
                ))
            ));
        }
    }
}
