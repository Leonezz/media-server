//! H.266 V4 §§7.4.2.4.3–4 and 8.3.1. Delimit physical picture units before
//! OLS projection. A dependent layer can inherit the complete AU POC.
use super::{
    VvcSequenceHeader, VvcVideoParameters,
    assembler::check_au_size,
    config::{ParameterSets, Slot, same_vps_content},
    layers::{LayerRules, bit},
    operating_point::OperatingInfo,
    picture::OrderSyntax,
};
use crate::{
    VvcCodecError, VvcCodecResult, VvcLayerId, VvcNalUnit, VvcNaluHeader, VvcNaluType, VvcSyntax,
    output::derive_poc, params::SPS_VPS_ID_BITS,
};
use wire_codec::{BitRead, ByteReader, RbspBitCursor, WireInspect, inspect::OwnedRbspBitReader};

#[derive(Default, Clone, Copy)]
struct LayerOrder {
    active: bool,
    previous_tid0: Option<i32>,
}

#[derive(Clone, Copy)]
struct Picture {
    layer: VvcLayerId,
    lsb: u16,
    poc: i32,
    non_reference: bool,
    mixed: bool,
    clvss: bool,
    required_htid_plus1: u8,
}

#[derive(Clone, Copy)]
pub(super) struct PhysicalPu {
    pub start: usize,
    pub layer: VvcLayerId,
    pub temporal_id: u8,
    pub kind: VvcNaluType,
    pub immediate: bool,
    pub clvss: bool,
    pub poc: i32,
    pub mixed: bool,
}

/// A proven physical AU, before layer selection. Its VPS snapshot is the
/// one actually referenced by its first picture, even if the following
/// picture has already replaced a slot in the splitter.
pub struct VvcPhysicalAccessUnit<T> {
    pub(super) units: Vec<(VvcNalUnit, T)>,
    pub(super) video: PhysicalVideo,
    pub(super) pictures: Vec<PhysicalPu>,
    pub(super) cvs_layers: u64,
    starts_cvs: bool,
}

impl<T> VvcPhysicalAccessUnit<T> {
    pub fn units(&self) -> &[(VvcNalUnit, T)] {
        &self.units
    }

    pub fn into_units(self) -> Vec<(VvcNalUnit, T)> {
        self.units
    }

    pub fn starts_cvs(&self) -> bool {
        self.starts_cvs
    }
}

pub(super) struct PhysicalVideo {
    pub(super) vps: Option<VvcNalUnit>,
    pub(super) layer: VvcLayerId,
    pub(super) max_tid: u8,
}

impl PhysicalVideo {
    fn check_ols(&self, index: u16, layers: u64) -> VvcCodecResult<()> {
        let Some(vps) = &self.vps else {
            if index != 0 {
                return Err(VvcCodecError::picture("unknown inferred OLS"));
            }
            return Ok(());
        };
        let params =
            VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(vps.payload().clone()))?;
        let ols = params
            .output_layer_sets
            .get(usize::from(index))
            .ok_or_else(|| VvcCodecError::picture("unknown OPI output layer set"))?;
        let mut included = 0u64;
        for (i, count) in ols.sublayers.iter().enumerate() {
            if count.is_some() {
                included |= 1 << params.layer_id(i).expect("VPS layer index").get();
            }
        }
        if layers & !included != 0 {
            return Err(VvcCodecError::picture("CVS layer outside signalled OPI"));
        }
        Ok(())
    }
}

struct PhysicalPictures {
    video: PhysicalVideo,
    layers: u64,
    eos_layers: u64,
    eos_dependents: u64,
    pictures: Vec<PhysicalPu>,
    required_htid_plus1: u8,
}

#[derive(Default)]
struct SourceSequence {
    info: OperatingInfo,
    layers: u64,
    require_clvss: u64,
    vps: Option<VvcNalUnit>,
}

impl SourceSequence {
    fn complete<T>(
        &mut self,
        pictures: PhysicalPictures,
        units: Group<T>,
    ) -> VvcCodecResult<VvcPhysicalAccessUnit<T>> {
        let PhysicalPictures {
            video,
            layers,
            eos_layers,
            eos_dependents,
            pictures,
            required_htid_plus1,
        } = pictures;
        // §§3.36, 3.56 and 3.71. Starting every individual layer is
        // insufficient: the AU must be entirely IRAP or entirely GDR.
        let gdr = pictures[0].kind == VvcNaluType::GdrNut;
        let starts_cvs = pictures.iter().all(|pu| {
            pu.clvss
                && !pu.mixed
                && if gdr {
                    pu.kind == VvcNaluType::GdrNut
                } else {
                    pu.kind.is_irap()
                }
        });
        if !starts_cvs && self.layers == 0 {
            return Err(VvcCodecError::picture("missing initial CVSS AU"));
        }
        let previous = self.info.declared_ols();
        self.info.observe(&units, starts_cvs, required_htid_plus1)?;
        if starts_cvs {
            self.layers = layers;
            self.vps = video.vps.clone();
        } else if layers & !self.layers != 0
            || !same_vps_content(self.vps.as_ref(), video.vps.as_ref())
        {
            return Err(VvcCodecError::picture("new layer or VPS within a CVS"));
        }
        // §§7.4.2.2, 7.4.3.11. An EOS may belong to a different layer
        // than the containing PU. Its dependent layers must start a new
        // CLVS the first time they appear in a *subsequent* AU, even if
        // they skipped several AUs. Do not apply it to this AU's later PUs.
        if eos_layers & !self.layers != 0 {
            return Err(VvcCodecError::picture("EOS layer absent from CVS"));
        }
        if self.require_clvss & layers != 0
            && pictures
                .iter()
                .any(|pu| !pu.clvss && self.require_clvss & bit(pu.layer) != 0)
        {
            return Err(VvcCodecError::picture(
                "dependent layer did not restart after EOS",
            ));
        }
        self.require_clvss = (self.require_clvss & !layers) | (eos_dependents & self.layers);
        if let Some(index) = self.info.declared_ols()
            && (starts_cvs || previous != Some(index))
        {
            video.check_ols(index, self.layers)?;
        }
        Ok(VvcPhysicalAccessUnit {
            units,
            video,
            pictures,
            cvs_layers: self.layers,
            starts_cvs,
        })
    }
}

impl Picture {
    fn starts_au_after(self, previous: Self) -> bool {
        self.layer.get() <= previous.layer.get()
            || self.lsb != previous.lsb
            || self.poc != previous.poc
    }
}

/// Bounded physical AU splitter for VVC layers. An increasing
/// layer ID can still start an AU when either POC component differs.
/// Pass each complete group to VvcIndependentSubBitstream::extract_au.
pub struct VvcAccessUnitSplitter<T> {
    sets: ParameterSets,
    sequence: SourceSequence,
    pictures: Option<PhysicalPictures>,
    syntax: [Option<OrderSyntax>; 1 << SPS_VPS_ID_BITS],
    graph: Option<(VvcNalUnit, Vec<LayerRules>)>,
    order: [LayerOrder; VvcLayerId::MAX_ASSIGNED as usize + 1],
    previous: Option<Picture>,
    // An AUD or OPI proves that the preceding AU ended before the
    // following PH is available. Its first VCL still has to satisfy §7.4.2.4.3.
    delimited_after: Option<Picture>,
    pending: Vec<(VvcNalUnit, T)>,
    bytes: usize,
    standalone: Option<usize>,
    // Prefix SEI and UNSPEC 28/29 can occur between two slices. They start
    // the next PU only if the next VCL proves the start of another picture.
    candidate: Option<(usize, usize)>,
}

impl<T> Default for VvcAccessUnitSplitter<T> {
    fn default() -> Self {
        Self {
            sets: ParameterSets::default(),
            sequence: SourceSequence::default(),
            pictures: None,
            syntax: [None; 1 << SPS_VPS_ID_BITS],
            graph: None,
            order: [LayerOrder::default(); VvcLayerId::MAX_ASSIGNED as usize + 1],
            previous: None,
            delimited_after: None,
            pending: Vec::new(),
            bytes: 0,
            standalone: None,
            candidate: None,
        }
    }
}

type Group<T> = Vec<(VvcNalUnit, T)>;

impl<T> VvcAccessUnitSplitter<T> {
    pub(super) fn with_sets(sets: ParameterSets) -> Self {
        Self {
            sets,
            ..Self::default()
        }
    }

    /// Commit an earlier AU on the first proven boundary, always preserving
    /// the caller's original NAL tags. An error resets all picture history.
    pub fn push(
        &mut self,
        nal: VvcNalUnit,
        tag: T,
    ) -> VvcCodecResult<Option<VvcPhysicalAccessUnit<T>>> {
        self.push_inner(nal, tag)
            .inspect_err(|_| *self = Self::default())
    }

    pub fn finish(&mut self) -> VvcCodecResult<Option<VvcPhysicalAccessUnit<T>>> {
        if self.pending.is_empty() {
            return Ok(None);
        }
        let valid =
            self.previous.is_some() && self.candidate.is_none() && self.standalone.is_none();
        let remaining = std::mem::take(&mut self.pending);
        let result = if valid {
            self.complete(remaining)
        } else {
            Err(VvcCodecError::picture("incomplete final physical AU"))
        };
        *self = Self::default();
        result.map(Some)
    }

    fn complete(&mut self, units: Group<T>) -> VvcCodecResult<VvcPhysicalAccessUnit<T>> {
        self.sequence
            .complete(self.pictures.take().expect("physical picture"), units)
    }

    fn push_inner(
        &mut self,
        nal: VvcNalUnit,
        tag: T,
    ) -> VvcCodecResult<Option<VvcPhysicalAccessUnit<T>>> {
        use VvcNaluType::*;
        let header = nal.header();
        let kind = header.nal_unit_type;
        let mut ready = None;
        if !nal.must_discard() {
            if matches!(kind, AudNut | OpiNut) && self.previous.is_some() {
                if self.candidate.is_some() {
                    return Err(VvcCodecError::picture("AU prefix precedes AUD or OPI"));
                }
                let previous = std::mem::take(&mut self.pending);
                ready = Some(self.complete(previous)?);
                self.bytes = 0;
                self.delimited_after = self.previous.take();
            }
            if (kind == AudNut && !self.pending.is_empty())
                || (kind == OpiNut
                    && !(self.pending.is_empty()
                        || matches!(self.pending.as_slice(), [(n, _)] if n.header().nal_unit_type == AudNut)))
            {
                return Err(VvcCodecError::picture("misplaced AUD or OPI"));
            }
            if kind.is_au_prefix(true) && self.previous.is_some() {
                self.candidate
                    .get_or_insert((self.pending.len(), self.bytes));
            }
            if matches!(kind, VpsNut | SpsNut | PpsNut) {
                self.sets.insert(&nal)?;
                if let VvcSyntax::Sps(s) = nal.syntax() {
                    self.syntax[usize::from(s.sps_seq_parameter_set_id)] = None;
                }
            }
            if kind == PhNut && self.standalone.replace(self.pending.len()).is_some() {
                return Err(VvcCodecError::picture(
                    "duplicate standalone picture header",
                ));
            }
            if kind == EosNut {
                let pictures = self
                    .pictures
                    .as_mut()
                    .filter(|_| self.candidate.is_none())
                    .ok_or_else(|| VvcCodecError::picture("EOS before picture"))?;
                let layer = bit(header.nuh_layer_id);
                if pictures.eos_layers & layer == 0 {
                    pictures.eos_layers |= layer;
                    if pictures.video.vps.is_some()
                        && let Some((_, rules)) = &self.graph
                    {
                        for r in rules {
                            if r.dependencies & layer != 0 {
                                pictures.eos_dependents |= bit(r.id);
                            }
                        }
                    }
                }
                self.order[usize::from(header.nuh_layer_id.get())] = LayerOrder::default();
            }
            if kind.is_vcl() {
                let standalone = self.standalone.take();
                if standalone.is_some() && nal.picture_header().is_some() {
                    return Err(VvcCodecError::picture("duplicate picture header"));
                }
                if standalone.is_some() || nal.picture_header().is_some() {
                    let (picture, video) = self.picture(&nal, standalone)?;
                    if let Some(prev) = self.delimited_after.take()
                        && !picture.starts_au_after(prev)
                    {
                        return Err(VvcCodecError::picture("delimiter inside a physical AU"));
                    }
                    if self
                        .previous
                        .is_some_and(|prev| picture.starts_au_after(prev))
                    {
                        let (index, bytes) =
                            self.candidate.unwrap_or((self.pending.len(), self.bytes));
                        let next = self.pending.split_off(index);
                        let previous = std::mem::replace(&mut self.pending, next);
                        ready = Some(self.complete(previous)?);
                        self.bytes -= bytes;
                    }
                    let layer = bit(picture.layer);
                    let pu = PhysicalPu {
                        start: if self.pictures.is_some() {
                            self.candidate
                                .map_or(self.pending.len(), |(index, _)| index)
                        } else {
                            0
                        },
                        layer: picture.layer,
                        temporal_id: header.temporal_id(),
                        kind,
                        immediate: picture.required_htid_plus1 == 0,
                        clvss: picture.clvss,
                        poc: picture.poc,
                        mixed: picture.mixed,
                    };
                    if let Some(state) = &mut self.pictures {
                        if video.vps.is_none()
                            || !same_vps_content(state.video.vps.as_ref(), video.vps.as_ref())
                        {
                            return Err(VvcCodecError::picture("inconsistent VPS in physical AU"));
                        }
                        if pu.temporal_id != state.pictures[0].temporal_id {
                            return Err(VvcCodecError::picture(
                                "different VCL temporal IDs in input AU",
                            ));
                        }
                        state.layers |= layer;
                        state.pictures.push(pu);
                        state.required_htid_plus1 =
                            state.required_htid_plus1.max(picture.required_htid_plus1);
                    } else {
                        self.pictures = Some(PhysicalPictures {
                            video,
                            layers: layer,
                            eos_layers: 0,
                            eos_dependents: 0,
                            pictures: vec![pu],
                            required_htid_plus1: picture.required_htid_plus1,
                        });
                    }
                    self.previous = Some(picture);
                    self.sets.next_picture();
                }
                let picture = self
                    .previous
                    .filter(|p| {
                        p.layer == header.nuh_layer_id
                            && self
                                .pictures
                                .as_ref()
                                .is_some_and(|s| s.pictures[0].temporal_id == header.temporal_id())
                    })
                    .ok_or_else(|| VvcCodecError::picture("missing PH in physical picture unit"))?;
                if header.temporal_id() == 0
                    && !picture.non_reference
                    && !matches!(kind, RadlNut | RaslNut)
                {
                    self.order[usize::from(picture.layer.get())].previous_tid0 = Some(picture.poc);
                }
                self.candidate = None;
            }
        }
        self.bytes += nal.encoded_len();
        // Until the next VCL identifies its AU, the candidate prefix and
        // the physical AU it follows are independently bounded.
        let (start, bytes) = self.candidate.unwrap_or_default();
        check_au_size(self.pending.len() - start + 1, self.bytes - bytes)?;
        self.pending.push((nal, tag));
        Ok(ready)
    }

    fn picture(
        &mut self,
        vcl: &VvcNalUnit,
        standalone: Option<usize>,
    ) -> VvcCodecResult<(Picture, PhysicalVideo)> {
        let nal = standalone.map_or(vcl, |i| &self.pending[i].0);
        let ph = nal.picture_header().expect("PH or embedded PH");
        let header = vcl.header();
        let layer = header.nuh_layer_id;
        let (pps, sps) = self.sets.picture_sets(ph.ph_pic_parameter_set_id)?;
        if nal.header().nuh_layer_id != layer || nal.header().temporal_id() != header.temporal_id()
        {
            return Err(VvcCodecError::picture(
                "PH and picture layer or temporal ID differ",
            ));
        }
        let pps_layer = pps.header().nuh_layer_id;
        let VvcSyntax::Pps(pps) = pps.syntax() else {
            unreachable!()
        };
        let VvcSyntax::Sps(prefix) = sps.syntax() else {
            unreachable!()
        };
        let id = prefix.sps_video_parameter_set_id;
        let video = PhysicalVideo {
            vps: (id != 0)
                .then(|| self.sets.get(Slot::Vps(id)).cloned())
                .transpose()?,
            layer,
            max_tid: prefix.sps_max_sublayers_minus1,
        };
        let implicit;
        let rules = if let Some(vps) = &video.vps {
            if !same_vps_content(self.graph.as_ref().map(|(nal, _)| nal), Some(vps)) {
                let params = VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(
                    vps.payload().clone(),
                ))?;
                let rules = (0..=params.additional_layers.len())
                    .map(|i| params.layer_rules(params.layer_id(i).expect("known layer")))
                    .collect::<VvcCodecResult<Vec<_>>>()?;
                self.graph = Some((vps.clone(), rules));
            }
            self.graph
                .as_ref()
                .expect("loaded VPS")
                .1
                .iter()
                .find(|r| r.id == layer)
                .ok_or_else(|| VvcCodecError::picture("VCL layer absent from active VPS"))?
        } else {
            implicit = LayerRules::single(layer);
            &implicit
        };
        rules.validate(sps.header().nuh_layer_id, pps_layer, false)?;
        let slot = &mut self.syntax[usize::from(pps.pps_seq_parameter_set_id)];
        let syntax = match *slot {
            Some(s) => s,
            None => {
                let sequence = VvcSequenceHeader::decode_wire(&mut ByteReader::from_bytes(
                    sps.payload().clone(),
                ))?;
                *slot.insert(OrderSyntax::new(&sequence))
            }
        };
        // Resume at the logical end of the already parsed prefix. This
        // cannot be inferred from raw offsets in the presence of EPBs.
        let mut bits = OwnedRbspBitReader::new(nal.payload().as_ref());
        bits.skip_bits(bits.remaining_rbsp_bits()? - nal.unparsed_rbsp_bits())?;
        let order = syntax.read(&mut bits, ph.ph_gdr_pic_flag == Some(true))?;
        let state = &mut self.order[usize::from(layer.get())];
        let VvcNaluHeader {
            nal_unit_type: kind,
            ..
        } = header;
        let clvss = !state.active || (!pps.pps_mixed_nalu_types_in_pic_flag && kind.is_idr());
        if clvss {
            if !ph.ph_gdr_or_irap_pic_flag {
                return Err(VvcCodecError::picture(
                    "layer does not start with IRAP or GDR",
                ));
            }
            state.previous_tid0 = None;
            state.active = true;
        }
        let lsb = order.ph_pic_order_cnt_lsb;
        let poc = if let Some(prev) = self.previous
            && prev.layer.get() < layer.get()
            && prev.lsb == lsb
            && self
                .pictures
                .as_ref()
                .is_some_and(|p| p.layers & rules.dependencies != 0)
        {
            prev.poc
        } else {
            derive_poc(
                lsb,
                order.ph_poc_msb_cycle_val,
                syntax.modulus(),
                clvss,
                state.previous_tid0,
            )?
        };
        let immediate = !pps.pps_mixed_nalu_types_in_pic_flag
            && (kind.is_irap()
                || (kind == VvcNaluType::GdrNut && order.ph_recovery_poc_cnt == Some(0)));
        Ok((
            Picture {
                layer,
                lsb,
                poc,
                non_reference: ph.ph_non_ref_pic_flag,
                mixed: pps.pps_mixed_nalu_types_in_pic_flag,
                clvss,
                required_htid_plus1: if immediate {
                    0
                } else {
                    header.nuh_temporal_id_plus1.get()
                },
            },
            video,
        ))
    }
}
