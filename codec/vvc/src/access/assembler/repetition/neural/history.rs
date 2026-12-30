//! Decoding-order catalogues. Only bases survive as byte evidence. No
//! URI, model or prompt is dereferenced, interpreted or run here.
use super::{Event, Signal};
use crate::{VvcCodecError, VvcCodecResult, access::VvcAccessUnitAssembler};
use bytes::Bytes;
use codec_h26x::{
    VvcNeuralActivation, VvcNeuralComplexity, VvcNeuralFilterCharacteristics as C, VvcNeuralFormat,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    hash::{BuildHasher, RandomState},
    ops::Range,
    sync::Arc,
};
use wire_codec::WireCodecError;

const MAX_BYTES: usize = VvcAccessUnitAssembler::<()>::MAX_UNIT_BYTES;
const MAX_IDS: usize = super::super::MAX_AU_TARGETS;

fn charge(current: &mut usize, added: usize, max: usize) -> VvcCodecResult<()> {
    let value = current.saturating_add(added);
    if value > max {
        return Err(WireCodecError::LengthOverflow { value, max }.into());
    }
    *current = value;
    Ok(())
}

fn subset(n: u32, max: u32) -> bool {
    (n == 0) == (max == 0) && n <= max
}

fn fits(value: VvcNeuralComplexity, base: VvcNeuralComplexity) -> bool {
    value.nnpfc_parameter_type_idc == base.nnpfc_parameter_type_idc
        && value.nnpfc_log2_parameter_bit_length_minus3
            <= base.nnpfc_log2_parameter_bit_length_minus3
        && subset(
            value.nnpfc_num_parameters_idc.into(),
            base.nnpfc_num_parameters_idc.into(),
        )
        && subset(
            value.nnpfc_num_kmac_operations_idc,
            base.nnpfc_num_kmac_operations_idc,
        )
        && subset(
            value.nnpfc_total_kilobyte_size,
            base.nnpfc_total_kilobyte_size,
        )
}

type Suitability = [codec_h26x::VvcProcessingSuitability; 2];

struct Fields {
    format: VvcNeuralFormat,
    suitability: Option<Suitability>,
    prompt: Option<Range<usize>>,
    complexity: Option<VvcNeuralComplexity>,
}

impl Fields {
    fn from(c: &C) -> Option<Self> {
        let p = c.properties.as_ref()?;
        let (format, prompt) = p.format.comparison_fields();
        Some(Self {
            format,
            prompt,
            complexity: p.complexity,
            suitability: p.explicit_suitability(),
        })
    }

    fn prompt<'a>(&self, data: &'a [u8]) -> VvcCodecResult<Option<&'a [u8]>> {
        self.prompt
            .as_ref()
            .map(|range| {
                data.get(range.clone())
                    .ok_or_else(|| VvcCodecError::picture("NNPFC prompt outside payload"))
            })
            .transpose()
    }
}

struct Base {
    owners: u64,
    // Identity and purpose are CLVS-wide, even for subpicture selectors.
    // Only the original whole-picture declaration can resolve a full target.
    whole: u64,
    // Copy only the declared payload. A Bytes slice can retain an entire
    // access unit, including unrelated external-format payloads.
    data: Box<[u8]>,
    fields: Fields,
}

impl Base {
    fn size(fields: &Fields, len: usize) -> usize {
        size_of::<Self>()
            + 2 * size_of::<usize>()
            + len
            + fields
                .format
                .nnpfc_input_pic_filtering_flag
                .as_ref()
                .map_or(0, |f| f.len())
            + fields.format.nnpfc_interpolated_pics.len()
    }

    fn check(
        &self,
        c: &C,
        fields: Option<&Fields>,
        data: &[u8],
        work: &mut usize,
    ) -> VvcCodecResult<()> {
        if c.nnpfc_base_flag {
            charge(work, data.len(), MAX_BYTES)?;
            if self.data.as_ref() != data {
                return Err(VvcCodecError::picture(
                    "different NNPFC base payload in CLVS",
                ));
            }
        } else if let Some(fields) = fields {
            let reference = &self.fields;
            let prompt = fields.prompt(data)?;
            charge(work, prompt.map_or(0, <[u8]>::len), MAX_BYTES)?;
            if fields.format != reference.format || prompt != reference.prompt(&self.data)? {
                return Err(VvcCodecError::picture("NNPFC update changes base format"));
            }
            if let Some(cost) = fields.complexity
                && !reference.complexity.is_some_and(|limit| fits(cost, limit))
            {
                return Err(VvcCodecError::picture(
                    "NNPFC update violates base complexity",
                ));
            }
        }
        Ok(())
    }

    fn activation(&self, purpose: u16, a: &VvcNeuralActivation) -> VvcCodecResult<()> {
        let f = &self.fields.format;
        let count = f.nnpfc_input_pic_filtering_flag.as_ref().map_or_else(
            || usize::from(purpose != C::TEMPORAL_EXTRAPOLATION),
            |flags| flags.iter().filter(|&&v| v).count(),
        );
        let outputs = &a.nnpfa_output_flag;
        if outputs.len() > count
            || (outputs.len() == count
                && purpose & (C::PICTURE_RATE_UPSAMPLING | C::TEMPORAL_EXTRAPOLATION) == 0
                && !outputs.iter().any(|&v| v))
        {
            return Err(VvcCodecError::picture(
                "NNPFA output selection incompatible with NNPFC",
            ));
        }
        let tensor = &f.tensor;
        let ext = a.extension.as_ref();
        let replacement = ext.is_some_and(|e| e.nnpfa_prompt.is_some());
        let seed = ext.is_some_and(|e| e.nnpfa_seed.is_some());
        if replacement && tensor.nnpfc_inband_prompt_flag != Some(true)
            || !replacement
                && tensor
                    .nnpfc_prompt
                    .as_ref()
                    .is_some_and(|s| s.byte_len() == 0)
            || seed && tensor.nnpfc_inband_seed_flag != Some(true)
        {
            return Err(VvcCodecError::picture(
                "NNPFA prompt or seed incompatible with NNPFC",
            ));
        }
        Ok(())
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Update {
    #[default]
    None,
    Partial,
    Known(Option<Suitability>),
}

#[derive(Clone, Default)]
struct Item {
    purpose: Option<u16>,
    base: Option<Arc<Base>>,
    update: Update,
    incomplete: bool,
}

// Sparse u(32) IDs. The keyed hash selects a copy-on-write page only.
// On the common path a transaction clones only the outer Arc.
type Page = BTreeMap<u32, Item>;
#[derive(Clone, Default)]
struct Layer {
    pages: BTreeMap<u8, Arc<Page>>,
}
#[derive(Clone, Default)]
struct Table {
    routing: RandomState,
    layers: BTreeMap<u8, Arc<Layer>>,
    count: usize,
    retained: usize,
}

impl Table {
    fn page(&self, id: u32) -> u8 {
        self.routing.hash_one(id) as u8
    }
    fn get(&self, layer: u8, id: u32) -> Option<&Item> {
        self.layers.get(&layer)?.pages.get(&self.page(id))?.get(&id)
    }
    fn edit(&mut self, layer: u8, id: u32) -> VvcCodecResult<&mut Item> {
        let key = self.page(id);
        let pages = &mut Arc::make_mut(self.layers.entry(layer).or_default()).pages;
        let page = Arc::make_mut(pages.entry(key).or_default());
        if !page.contains_key(&id) {
            charge(&mut self.count, 1, MAX_IDS)?;
        }
        Ok(page.entry(id).or_default())
    }

    fn remove(&mut self, layer: u8) {
        let Some(old) = self.layers.remove(&layer) else {
            return;
        };
        for page in old.pages.values() {
            self.count -= page.len();
            for (&id, item) in page.iter() {
                if let Some(base) = &item.base
                    && !layers(base.owners).any(|l| {
                        self.get(l, id)
                            .and_then(|i| i.base.as_ref())
                            .is_some_and(|b| Arc::ptr_eq(b, base))
                    })
                {
                    self.retained -= Base::size(&base.fields, base.data.len());
                }
            }
        }
    }
}

pub(in crate::access::assembler::repetition) fn layers(mut bits: u64) -> impl Iterator<Item = u8> {
    std::iter::from_fn(move || {
        if bits == 0 {
            return None;
        }
        let next = bits.trailing_zeros() as u8;
        bits &= bits - 1;
        Some(next)
    })
}

#[derive(Clone, Default)]
pub(in crate::access::assembler::repetition) struct History {
    complete: u64,
    table: Option<Arc<Table>>,
}

#[derive(Default)]
pub(super) struct Checks {
    // The first VCL, not a later suffix activation, closes the choice of
    // update for this picture. A base repeat never changes that choice.
    prior: BTreeMap<(u8, u32), Update>,
    activations: BTreeMap<(u8, u32), usize>,
    values: HashMap<Bytes, usize>,
    work: usize,
}

impl Checks {
    fn selected(&self, l: u8, id: u32, item: &Item) -> Update {
        self.prior.get(&(l, id)).copied().unwrap_or(item.update)
    }
}

impl History {
    pub(in crate::access::assembler::repetition) fn end(&mut self, ended: u64) {
        self.complete &= !ended;
        if ended != 0
            && let Some(table) = &mut self.table
        {
            for layer in layers(ended) {
                Arc::make_mut(table).remove(layer);
            }
            if table.count == 0 {
                self.table = None;
            }
        }
    }

    /// Reuse the very same pre-VCL update selection as the activation.
    /// The SPO constraint only refers to explicitly present syntax.
    pub(super) fn suitability(
        &self,
        checks: &Checks,
        l: u8,
        id: u32,
        base: bool,
    ) -> Option<Suitability> {
        let item = self.table.as_ref()?.get(l, id)?;
        if base {
            return item.base.as_ref()?.fields.suitability;
        }
        if let Update::Known(value) = checks.selected(l, id, item) {
            value
        } else {
            None
        }
    }

    pub(super) fn start(&mut self, starts: u64) {
        self.complete |= starts;
    }

    pub(super) fn observe(&mut self, checks: &mut Checks, event: &mut Event) -> VvcCodecResult<()> {
        let u = &mut event.update;
        match &event.signal {
            Signal::InvalidCharacteristics => self.complete &= !u.layers,
            Signal::InvalidActivation => (),
            Signal::Characteristics(c) => {
                let table = Arc::make_mut(self.table.get_or_insert_with(Default::default));
                let id = c.nnpfc_id;
                let mut owners = 0;
                let mut compared = BTreeSet::new();
                let fields = (!c.ignored()).then(|| Fields::from(c)).flatten();
                for l in layers(u.layers) {
                    let mask = 1u64 << l;
                    let item = table.edit(l, id)?;
                    if c.ignored() {
                        item.incomplete = true;
                        continue;
                    }
                    let whole = u.whole & mask != 0;
                    if *item.purpose.get_or_insert(c.nnpfc_purpose) != c.nnpfc_purpose {
                        return Err(VvcCodecError::picture("NNPFC purpose changed in CLVS"));
                    }
                    if let Some(base) = &item.base {
                        if compared.insert(Arc::as_ptr(base)) {
                            base.check(c, fields.as_ref(), &event.data, &mut checks.work)?;
                        }
                        u.known |= base.whole & u.whole & mask;
                    } else if c.nnpfc_base_flag {
                        owners |= mask;
                        if whole && !item.incomplete && self.complete & mask != 0 {
                            u.first_base |= mask;
                        }
                    } else if !item.incomplete && self.complete & mask != 0 {
                        return Err(VvcCodecError::picture("NNPFC update without base in CLVS"));
                    }
                    item.incomplete |= !whole;
                    if !c.nnpfc_base_flag {
                        if u.before & mask == 0 {
                            checks.prior.entry((l, id)).or_insert(item.update);
                        }
                        item.update = if whole {
                            Update::Known(fields.as_ref().and_then(|f| f.suitability))
                        } else {
                            Update::Partial
                        };
                    }
                }
                if owners != 0 {
                    let fields = fields.expect("NNPFC base has explicit properties");
                    charge(
                        &mut table.retained,
                        Base::size(&fields, event.data.len()),
                        MAX_BYTES,
                    )?;
                    let base = Arc::new(Base {
                        owners,
                        whole: u.whole & owners,
                        fields,
                        data: Box::from(event.data.as_ref()),
                    });
                    for l in layers(owners) {
                        table.edit(l, id)?.base = Some(base.clone());
                    }
                    u.known |= owners & u.whole;
                }
            }
            Signal::Activation(a) => {
                let id = a.nnpfa_target_id;
                let next = checks.values.len();
                let value = *checks.values.entry(event.data.clone()).or_insert(next);
                for l in layers(u.layers) {
                    // D.2.2 compares identical layer targets even if selected
                    // subpictures differ. Do not test other IDs or layers.
                    if *checks.activations.entry((l, id)).or_insert(value) != value {
                        return Err(VvcCodecError::picture(
                            "different NNPFA payloads for layer and ID",
                        ));
                    }
                    let mask = 1u64 << l;
                    if u.whole & mask == 0 {
                        continue;
                    }
                    let item = self.table.as_ref().and_then(|t| t.get(l, id));
                    let complete = self.complete & mask != 0 && !item.is_some_and(|i| i.incomplete);
                    let Some(item) = item else {
                        if complete {
                            return Err(VvcCodecError::picture("NNPFA without NNPFC in CLVS"));
                        }
                        continue;
                    };
                    let Some(base) = item.base.as_ref().filter(|b| b.whole & mask != 0) else {
                        continue;
                    };
                    if let Some(active) = &a.activation {
                        if !active.nnpfa_target_base_flag {
                            if item.update == Update::None && complete {
                                return Err(VvcCodecError::picture("NNPFA targets absent update"));
                            }
                            if !matches!(checks.selected(l, id, item), Update::Known(_)) {
                                continue;
                            }
                        }
                        base.activation(item.purpose.expect("bound base"), active)?;
                    }
                    u.known |= mask;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Source, Update as Local};
    use super::*;
    use crate::{VvcNalUnit, VvcNaluHeader, VvcNaluType, VvcSyntax};

    fn base() -> Event {
        // Two mock model bytes after the byte-aligned §8.28.1.1 header.
        let data = Bytes::from_static(&[0, 1, 0x11, 0xef, 0xb0, 0x80, 0x42, 0x80, 0x70, 0x1a]);
        let nal = VvcNalUnit::try_new(
            VvcNaluHeader::new(VvcNaluType::PrefixSeiNut),
            [&[210, 10][..], &data, &[0x80]].concat().into(),
        )
        .unwrap();
        let VvcSyntax::Sei(m) = nal.syntax() else {
            panic!()
        };
        let (_, offset, _, _, signal) = m.neural_payloads(0).next().unwrap();
        let update = Local {
            source: Source {
                raw: 0,
                kept: 0,
                offset,
            },
            kind: (&signal).into(),
            layers: 9,
            whole: 9,
            before: 9,
            known: 0,
            first_base: 0,
        };
        Event {
            update,
            signal,
            data,
        }
    }

    #[test]
    fn neural_shared_backing_is_charged_once_and_released_on_last_departure() {
        let mut event = base();
        let mut h = History::default();
        let mut checks = Checks::default();
        h.observe(&mut checks, &mut event).unwrap();
        let retained = h.table.as_ref().unwrap().retained;
        assert!(retained > event.data.len());
        assert_eq!(event.update.known, 9);
        let saved = h.clone();
        h.observe(&mut checks, &mut event).unwrap();
        assert_eq!(checks.work, event.data.len());
        assert_eq!(h.table.as_ref().unwrap().retained, retained);
        h.end(1);
        assert_eq!(h.table.as_ref().unwrap().retained, retained);
        // A new CLVS of layer 0 can reuse ID 7 before the other owner
        // ends. Closing that old owner must still release the first base.
        event.update.layers = 1;
        event.data = Bytes::from([&event.data[..9], &[0x42]].concat());
        h.observe(&mut checks, &mut event).unwrap();
        assert_eq!(h.table.as_ref().unwrap().retained, 2 * retained);
        h.end(8);
        assert_eq!(h.table.as_ref().unwrap().retained, retained);
        h.end(1);
        assert!(h.table.is_none());
        assert_eq!(saved.table.unwrap().count, 2);

        for extra in [0, 1] {
            let mut h = History {
                table: Some(Arc::new(Table {
                    retained: MAX_BYTES - retained + extra,
                    ..Default::default()
                })),
                complete: 1,
            };
            let result = h.observe(&mut checks, &mut event);
            if extra == 0 {
                result.unwrap();
                assert_eq!(h.table.unwrap().retained, MAX_BYTES);
            } else {
                assert!(
                    matches!(result, Err(VvcCodecError::Wire(WireCodecError::LengthOverflow{value, max:MAX_BYTES})) if value==MAX_BYTES+1)
                );
            }
        }
    }
}
