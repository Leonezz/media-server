//! Keep exactly the declarations needed by the first whole or partial
//! target in a layer, even if the ordinary SEI detail budget was exhausted.
use super::super::{
    PrefixSyntax, VvcPayloadSyntax, VvcSei, VvcSeiMessages, VvcSeiPayload, buffer_bytes, nesting,
    repetition::additional,
};
use super::VvcOmniViewportId;
use crate::{SeiData, SeiPayload};

/// Successfully decoded H.274 §8.15 message, including cancellation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcOmnidirectionalKind {
    EquirectangularProjection,
    GeneralizedCubemapProjection,
    SphereRotation,
    RegionWisePacking,
    OmniViewport,
}

impl VvcOmnidirectionalKind {
    fn from_payload(data: &VvcSeiPayload) -> Option<Self> {
        Some(match data {
            VvcSeiPayload::EquirectangularProjection(_) => Self::EquirectangularProjection,
            VvcSeiPayload::GeneralizedCubemapProjection(_) => Self::GeneralizedCubemapProjection,
            VvcSeiPayload::SphereRotation(_) => Self::SphereRotation,
            VvcSeiPayload::RegionWisePacking(_) => Self::RegionWisePacking,
            VvcSeiPayload::OmniViewport(view)
                if !matches!(view.omni_viewport_id, VvcOmniViewportId::Reserved(_)) =>
            {
                Self::OmniViewport
            }
            _ => return None,
        })
    }
}

// D.2.2 compares complete payloads on overlapping targets independently
// of details. A new layer can claim at most two tables per kind (unscoped
// and subpicture scoped), including the children of retained wrappers.
// Keep the kind on *each* occurrence for per-subpicture CLVS checks.
const LAYERS: u32 = nesting::MAX_LAYER_ID as u32 + 1;
const KINDS: usize = 5;
const _: () =
    assert!((2 * LAYERS as usize + 1) * u8::MAX as usize <= VvcSeiMessages::MAX_LAYER_TARGETS);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::vvc) struct Omitted {
    covered: [[u64; 2]; KINDS],
    entries: Vec<Entry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    offset: u32,
    kind: VvcOmnidirectionalKind,
    payload: Option<Box<VvcSeiPayload>>,
}

impl Omitted {
    pub(in crate::vvc) fn heap_bytes(&self) -> usize {
        size_of::<Self>()
            + buffer_bytes(&self.entries)
            + self
                .entries
                .iter()
                .filter_map(|e| e.payload.as_deref())
                .map(|p| {
                    size_of_val(p)
                        + match p {
                            VvcSeiPayload::GeneralizedCubemapProjection(Some(c)) => {
                                c.detail_bytes()
                            }
                            VvcSeiPayload::RegionWisePacking(Some(r)) => r.detail_bytes(),
                            VvcSeiPayload::OmniViewport(v) => v.detail_bytes(),
                            _ => 0,
                        }
                })
                .sum::<usize>()
    }

    fn claim(&mut self, kind: VvcOmnidirectionalKind, additional: u64, scoped: bool) -> bool {
        // As for annotated regions, bit zero also represents the containing
        // layer of an unbound NAL. Additional layers have higher IDs.
        let layers = (additional | 1) & ((1u64 << LAYERS) - 1);
        let covered = &mut self.covered[kind as usize][usize::from(scoped)];
        let fresh = layers & !*covered;
        *covered |= layers;
        fresh != 0
    }
}

impl VvcSeiMessages {
    fn omit_omni(&mut self, extra: u64, scoped: bool, offset: u32, data: &SeiData<VvcSeiPayload>) {
        if let SeiData::Codec(payload) = data
            && let Some(kind) = VvcOmnidirectionalKind::from_payload(payload)
        {
            let index = self.omitted_omni.get_or_insert_with(Default::default);
            let payload = index
                .claim(kind, extra, scoped)
                .then(|| Box::new(payload.clone()));
            index.entries.push(Entry {
                offset,
                kind,
                payload,
            });
        }
    }

    pub(in crate::vvc) fn keep_omni(
        &mut self,
        offset: u32,
        data: &mut SeiData<VvcSeiPayload>,
        omitted: bool,
    ) {
        let SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) = data else {
            if omitted {
                self.omit_omni(0, false, offset, data);
            }
            return;
        };
        if !omitted && sn.nested.omitted_omni.is_none() {
            return;
        }
        let extra = additional(sn);
        let scoped = sn.subpicture_ids().is_some();
        if omitted {
            for m in &sn.nested.messages {
                self.omit_omni(extra, scoped, m.rbsp_offset, &m.data);
            }
        }
        if let Some(mut local) = sn.nested.omitted_omni.take() {
            let index = self.omitted_omni.get_or_insert_with(Default::default);
            for e in &mut local.entries {
                if !index.claim(e.kind, extra, scoped) {
                    e.payload = None;
                }
            }
            if omitted {
                index.entries.extend(local.entries);
            } else {
                sn.nested.omitted_omni = Some(local);
            }
        }
    }

    /// Local §8.15 declaration at a logical payload offset from layer_payloads().
    /// Each target's first whole or partial source has its original parameters.
    /// After the retention budget, redundant entries can have only a kind.
    pub fn omnidirectional_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<(VvcOmnidirectionalKind, Option<&VvcSeiPayload>)> {
        use PrefixSyntax::*;
        let VvcPayloadSyntax::Prefix(syntax) = VvcSei::Prefix.syntax(header.kind) else {
            return None;
        };
        let expected = match syntax {
            EquirectangularProjection => VvcOmnidirectionalKind::EquirectangularProjection,
            GeneralizedCubemapProjection => VvcOmnidirectionalKind::GeneralizedCubemapProjection,
            SphereRotation => VvcOmnidirectionalKind::SphereRotation,
            RegionWisePacking => VvcOmnidirectionalKind::RegionWisePacking,
            OmniViewport => VvcOmnidirectionalKind::OmniViewport,
            _ => return None,
        };
        self.signal_at(
            offset,
            |list| {
                let entries = &list.omitted_omni.as_ref()?.entries;
                let i = entries.binary_search_by_key(&offset, |e| e.offset).ok()?;
                let e = &entries[i];
                Some((e.kind, e.payload.as_deref()))
            },
            |data| {
                let SeiData::Codec(p) = data else { return None };
                Some((VvcOmnidirectionalKind::from_payload(p)?, Some(p)))
            },
        )
        .filter(|(kind, _)| *kind == expected)
    }
}
