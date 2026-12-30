//! H.266 V4 D.3.2 checks that need a specific operation point. A BP
//! carried by one layer can describe a different set of pictures.

mod display;
use display::Display;

use super::{Ols, SliLayer, TimingOls, picture::Limits};
use crate::{
    VvcChromaFormat, VvcCodecError, VvcCodecResult, VvcLayerId, VvcNalUnit, VvcNaluType,
    access::{
        VvcCpbSchedule, VvcGeneralTimingHrd, VvcHrdSublayer, VvcOperatingPoint, VvcSequenceHeader,
        VvcVideoParameters, VvcVpsTiming, assembler::Picture, layers::bit, splitter::PhysicalPu,
        vui::SourceScan,
    },
};
use codec_h26x::{VvcBufferingPeriod, VvcFrameFieldInfo, VvcPictureStructure, VvcSourceScanType};
use std::sync::Arc;

/// The VPS may share one table between many OLSs. Keep it once, indexed
/// by the effective vps_ols_timing_hrd_idx rather than the OLS number.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct VpsHrd {
    general: VvcGeneralTimingHrd,
    tables: Box<[VvcVpsTiming]>,
}

impl VpsHrd {
    pub(super) fn bind(vps: &VvcVideoParameters) -> Option<Arc<Self>> {
        let general = vps.general_timing_hrd.as_ref()?;
        // §7.4.6.2: a fixed picture rate can be signalled even without
        // NAL or VCL CPB schedules.
        Some(Arc::new(Self {
            general: general.clone(),
            tables: vps.timing_parameters.as_slice().into(),
        }))
    }

    pub(super) fn retained_bytes(&self) -> usize {
        size_of::<Self>()
            + 2 * size_of::<usize>()
            + size_of_val(&*self.tables)
            + self
                .tables
                .iter()
                .map(|h| VvcHrdSublayer::retained_bytes(&h.sublayers))
                .sum::<usize>()
    }
}

struct Schedule<'a> {
    general: &'a VvcGeneralTimingHrd,
    rows: &'a [VvcHrdSublayer],
    highest: u8,
}

impl Schedule<'_> {
    fn check(&self, bp: &VvcBufferingPeriod) -> VvcCodecResult<()> {
        for (i, row) in bp.sublayers.iter().enumerate() {
            let tid = bp.first_sublayer() + i as u8;
            let Some(hrd) = VvcHrdSublayer::for_tid(self.rows, self.highest, tid) else {
                // A BP can signal more sublayers than a particular OLS.
                continue;
            };
            for (j, cpb) in row.iter().enumerate() {
                self.check_pair(
                    hrd.nal_schedules.get(j),
                    cpb.bp_nal_initial_cpb_removal_delay,
                    cpb.bp_nal_initial_alt_cpb_removal_delay,
                )?;
                self.check_pair(
                    hrd.vcl_schedules.get(j),
                    cpb.bp_vcl_initial_cpb_removal_delay,
                    cpb.bp_vcl_initial_alt_cpb_removal_delay,
                )?;
            }
        }
        Ok(())
    }

    fn check_pair(
        &self,
        cpb: Option<&VvcCpbSchedule>,
        delay: Option<u32>,
        alt: Option<u32>,
    ) -> VvcCodecResult<()> {
        let Some(cpb) = cpb else { return Ok(()) };
        // C.1 step 6 and C.2.2. The default AU delay and the alternative
        // DU delay have separate HRD tables. Offsets are not delays.
        const TICKS_PER_SECOND: u128 = 90_000;
        let exceeds = |delay: u32, (rate, size): (u64, u64)| {
            u128::from(delay) * u128::from(rate) > TICKS_PER_SECOND * u128::from(size)
        };
        if delay
            .zip(cpb.au_limits(self.general))
            .is_some_and(|(d, limits)| exceeds(d, limits))
            || alt
                .zip(cpb.du_limits(self.general))
                .is_some_and(|(d, limits)| exceeds(d, limits))
        {
            return Err(VvcCodecError::picture(
                "initial CPB removal delay exceeds HRD duration",
            ));
        }
        Ok(())
    }
}

#[derive(Default)]
struct Projection {
    tid: u8,
    present: u64,
    irap: u64,
    gdr: u64,
    immediate: u64,
    not_discardable: u64,
    mixed: u64,
    rasl: u64,
}

impl Projection {
    fn add(
        &mut self,
        layer: u64,
        kind: VvcNaluType,
        mixed: bool,
        immediate: bool,
        not_discardable: bool,
    ) {
        self.present |= layer;
        if mixed {
            self.mixed |= layer;
        } else if kind.is_irap() {
            self.irap |= layer;
        } else if kind == VvcNaluType::GdrNut {
            self.gdr |= layer;
        } else if kind == VvcNaluType::RaslNut {
            self.rasl |= layer;
        }
        if immediate {
            self.immediate |= layer;
        }
        if not_discardable {
            self.not_discardable |= layer;
        }
    }

    fn kept(&self, layers: u64, ols: Option<&Ols>) -> u64 {
        // C.6 steps 3–4. A temporal cut can remove dependent PUs, except
        // for IRAP and immediately recovering GDR pictures.
        let ordinary = ols.map_or(layers, |o| o.ordinary[usize::from(self.tid)]);
        if ordinary == 0 {
            0
        } else {
            self.present & layers & (ordinary | self.immediate)
        }
    }

    fn check(
        &self,
        bp: &VvcBufferingPeriod,
        layers: u64,
        ols: Option<&Ols>,
        subpictures: bool,
    ) -> VvcCodecResult<bool> {
        let kept = self.kept(layers, ols);
        if kept == 0 || (subpictures && self.mixed & kept != 0) {
            return Ok(false);
        }
        // §§3.56 and 3.71 require a PU in every layer of this CVS.
        let refresh =
            kept == layers && (layers & self.irap == layers || layers & self.gdr == layers);
        if !refresh {
            if self.not_discardable & kept == 0 {
                return Err(VvcCodecError::picture(
                    "buffering period on a discardable AU",
                ));
            }
            if bp.bp_use_alt_cpb_params_flag.is_some() {
                return Err(VvcCodecError::picture(
                    "alternative CPB parameters outside an IRAP or GDR AU",
                ));
            }
        }
        Ok(true)
    }
}

enum Source<'a> {
    Single(&'a Picture),
    Physical(&'a [PhysicalPu]),
}

pub(in crate::access) struct BpPictures<'a> {
    source: Source<'a>,
    projection: Option<Projection>,
    single_level: Option<SliLayer>,
    frame_field_layers: u64,
    display: Option<Display<'a>>,
}

impl<'a> BpPictures<'a> {
    pub(in crate::access::assembler::repetition) fn select(
        &mut self,
        map: &TimingOls,
        layers: u64,
        point: Option<VvcOperatingPoint>,
    ) {
        self.display = Display::select(map, layers, &self.source, point);
    }

    pub(super) fn picture_period(&mut self, ols: u16, periods_minus1: u8) {
        if let Some(display) = &mut self.display {
            display.picture_period(ols, periods_minus1);
        }
    }

    pub(in crate::access::assembler::repetition) fn output_periods(&self) -> Option<u16> {
        self.display.as_ref().and_then(Display::output_periods)
    }

    pub(in crate::access::assembler::repetition) fn check_display(
        &self,
    ) -> Result<(), (&'a VvcNalUnit, VvcCodecError)> {
        if let Some(display) = &self.display {
            display.check(self.frame_field_layers)?;
        }
        Ok(())
    }

    /// Only a present PU supplies the active SPS. A later PU can
    /// already have replaced its parameter slot when the AU closes.
    pub(in crate::access::assembler::repetition) fn sample_format(
        &self,
        layer: u8,
    ) -> Option<(VvcChromaFormat, u8)> {
        match &self.source {
            Source::Single(pic) if pic.header.nuh_layer_id.get() == layer => {
                let sps = &pic.config.sequence().prefix;
                Some((
                    sps.sps_chroma_format_idc,
                    sps.sample_format?.sps_bitdepth_minus8 + 8,
                ))
            }
            Source::Single(_) => None,
            Source::Physical(pus) => {
                let i = pus.binary_search_by_key(&layer, |p| p.layer.get()).ok()?;
                Some(pus[i].mask.sample_format())
            }
        }
    }

    // H.266 D.12.10 refers to the bound SPS, independently of
    // VPS limits, the extraction target's Htid and observed VCL IDs.
    pub(in crate::access::assembler::repetition) fn shutter(
        &self,
        layers: u64,
        info: codec_h26x::VvcShutterInterval,
    ) -> VvcCodecResult<()> {
        let codec_h26x::VvcShutterDuration::SubLayers(table) = info.duration else {
            return Ok(());
        };
        let mismatch = |layer, highest: u8| {
            layers & bit(layer) != 0 && table.as_slice().len() != usize::from(highest) + 1
        };
        if match &self.source {
            Source::Single(pic) => mismatch(
                pic.header.nuh_layer_id,
                pic.config.sequence().prefix.sps_max_sublayers_minus1,
            ),
            Source::Physical(pus) => pus.iter().any(|p| mismatch(p.layer, p.max_tid)),
        } {
            return Err(VvcCodecError::picture(
                "shutter interval sublayers differ from the active SPS",
            ));
        }
        Ok(())
    }

    // H.274 §§7.3, 8.6.2 and 8.17.2. Only the active SPS of an addressed
    // picture can establish a prohibition, not a pending SPS or the carrier.
    pub(in crate::access::assembler::repetition) fn non_packed(&self, layers: u64) -> bool {
        match &self.source {
            Source::Single(pic) => {
                layers & bit(pic.header.nuh_layer_id) != 0 && pic.config.sequence().non_packed()
            }
            Source::Physical(pus) => pus
                .iter()
                .any(|p| p.timing.non_packed && layers & bit(p.layer) != 0),
        }
    }

    pub(in crate::access::assembler::repetition) fn constant_sar(&self, layers: u64) -> bool {
        match &self.source {
            Source::Single(pic) => {
                layers & bit(pic.header.nuh_layer_id) != 0 && pic.config.sequence().constant_sar()
            }
            Source::Physical(pus) => pus
                .iter()
                .any(|p| p.timing.constant_sar && layers & bit(p.layer) != 0),
        }
    }

    // D.12.6. A nested message can apply to pictures in other PUs.
    // Only visit pictures in this AU, using each one's referenced SPS.
    fn frame_sources(&self) -> impl Iterator<Item = (VvcLayerId, bool, Option<SourceScan>)> + '_ {
        let (one, many) = match &self.source {
            Source::Single(pic) => {
                let sps = pic.config.sequence();
                (
                    Some((
                        pic.header.nuh_layer_id,
                        sps.sps_field_seq_flag,
                        sps.vui.as_ref().map(|v| v.source_scan()),
                    )),
                    &[][..],
                )
            }
            Source::Physical(pus) => (None, *pus),
        };
        one.into_iter().chain(
            many.iter()
                .map(|pu| (pu.layer, pu.timing.field_seq, pu.timing.scan)),
        )
    }

    pub(in crate::access::assembler::repetition) fn frame_field(
        &mut self,
        layers: u64,
        whole: u64,
        info: VvcFrameFieldInfo,
        nal: &'a VvcNalUnit,
    ) -> VvcCodecResult<()> {
        // H.274 §8.16.2 reserves code 3 for encoders, and requires
        // decoders to interpret it as 2. Preserve the original on Wire.
        let scan = match info.ffi_source_scan_type {
            VvcSourceScanType::Reserved => VvcSourceScanType::Unspecified,
            code => code,
        };
        let field = matches!(info.structure, VvcPictureStructure::Field(_));
        let mut present = 0;
        for (id, field_seq, source) in self.frame_sources() {
            if bit(id) & layers == 0 {
                continue;
            }
            present |= bit(id);
            if field != field_seq {
                return Err(VvcCodecError::picture(
                    "frame-field information disagrees with SPS structure",
                ));
            }
            if let Some(SourceScan::Known(expected)) = source
                && expected != scan
            {
                return Err(VvcCodecError::picture(
                    "frame-field information disagrees with VUI scan type",
                ));
            }
            // H.274 Table 14 permits two or three alternating fields
            // regardless of FixedPicRateWithinCvsFlag.
            if let VvcPictureStructure::Frame(frame) = info.structure
                && frame.ffi_top_field_first_flag.is_some()
                && !matches!(frame.ffi_display_elemental_periods_minus1, 1 | 2)
            {
                return Err(VvcCodecError::picture(
                    "invalid display period for alternating fields",
                ));
            }
        }
        self.frame_field_layers |= present;
        if let Some(display) = &mut self.display
            && let VvcPictureStructure::Frame(frame) = info.structure
        {
            display.frame(nal, frame, present & whole)?;
        }
        Ok(())
    }

    pub(super) fn has_single_hrd(&self) -> bool {
        matches!(&self.source, Source::Single(pic) if pic.config.sequence().timing_hrd.is_some())
    }

    pub(super) fn require_frame_fields(&self) -> Result<(), (VvcLayerId, VvcCodecError)> {
        // §7.4.3.4 and D.12.6 require an FFI on every such picture,
        // independently of whether it is an output picture.
        for (id, field_seq, source) in self.frame_sources() {
            if (field_seq || matches!(source, Some(SourceScan::Mixed)))
                && bit(id) & self.frame_field_layers == 0
            {
                return Err((
                    id,
                    VvcCodecError::picture("missing frame-field information"),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn check_levels(
        &mut self,
        layers: u64,
        ols: Option<&Ols>,
        mut check: impl FnMut(VvcLayerId, SliLayer) -> VvcCodecResult<()>,
    ) -> Result<(), (VvcLayerId, VvcCodecError)> {
        let kept = self
            .projection
            .get_or_insert_with(|| self.source.project())
            .kept(layers, ols);
        match &self.source {
            Source::Single(pic) => {
                let layer = pic.header.nuh_layer_id;
                if kept & bit(layer) != 0 {
                    let sps = *self
                        .single_level
                        .get_or_insert_with(|| SliLayer::sequence(pic.config.sequence()));
                    check(layer, sps).map_err(|e| (layer, e))?;
                }
            }
            Source::Physical(pus) => {
                for pu in pus.iter().filter(|p| bit(p.layer) & kept != 0) {
                    check(pu.layer, pu.timing.sli).map_err(|e| (pu.layer, e))?;
                }
            }
        }
        Ok(())
    }

    pub(in crate::access::assembler) fn single(picture: &'a Picture) -> Self {
        Self {
            source: Source::Single(picture),
            projection: None,
            single_level: None,
            frame_field_layers: 0,
            display: None,
        }
    }

    pub(in crate::access) fn physical(pictures: &'a [PhysicalPu]) -> Self {
        Self {
            source: Source::Physical(pictures),
            projection: None,
            single_level: None,
            frame_field_layers: 0,
            display: None,
        }
    }
}

impl TimingOls {
    pub(in crate::access) fn hrd_signal(&self) -> Option<(&VvcGeneralTimingHrd, usize)> {
        let h = self.hrd.as_ref()?;
        Some((&h.general, h.tables[0].sublayers[0].schedule_count()))
    }

    pub(in crate::access) fn has_low_delay_hrd(&self) -> bool {
        self.hrd.as_ref().is_some_and(|hrd| {
            hrd.tables
                .iter()
                .flat_map(|t| &t.sublayers)
                .any(|s| s.low_delay_hrd_flag == Some(true))
        })
    }

    /// D.4.2, D.5.2 and C.1. Project pictures before testing the AU-wide
    /// conditions. An extracted stream may lack other source PUs.
    pub(super) fn pt_limits(
        &self,
        id: u16,
        cvs: u64,
        ctbs: u64,
        pictures: Option<&mut BpPictures<'_>>,
    ) -> Option<Limits> {
        let ols = self.entries.as_ref().and_then(|m| m.get(usize::from(id)));
        let layers = ols.map_or(cvs, |o| o.layers);
        if layers & !cvs != 0 {
            return None;
        }
        let mut limits = Limits {
            ctbs,
            max_dus: ctbs,
            zero_dpb: ols.is_some_and(|o| o.zero_dpb),
            field_seq: false,
            all_rasl: false,
        };
        let Some(pictures) = pictures else {
            return Some(limits);
        };
        let projected = pictures
            .projection
            .get_or_insert_with(|| pictures.source.project());
        let kept = projected.kept(layers, ols);
        if kept == 0 {
            return None;
        }
        limits.all_rasl = kept & projected.rasl == kept;
        // Before Htid selection, the last DPB entry proves a one-slot
        // limit for every sublayer (7.4.5 requires nondecreasing limits).
        match &pictures.source {
            Source::Single(pic) => {
                let sps = pic.config.sequence();
                limits.max_dus = limits.ctbs.min(pic.slices.len() as u64);
                limits.field_seq = sps.sps_field_seq_flag;
                limits.zero_dpb = sps
                    .dpb_parameters
                    .last()
                    .is_some_and(|d| d.dpb_max_dec_pic_buffering_minus1 == 0);
            }
            Source::Physical(pus) => {
                // §3.49 requires a VCL NAL per DU. Count this OLS's
                // present pictures, allowing any mixed PU whose slices
                // could survive C.6 even if its first slice would not.
                let possible = kept | (projected.mixed & layers);
                let vcl = pus
                    .iter()
                    .filter(|pu| bit(pu.layer) & possible != 0)
                    .map(|pu| u64::from(pu.vcl_count))
                    .sum();
                limits.max_dus = limits.max_dus.min(vcl);
                limits.ctbs = 0;
                limits.field_seq = true;
                for pu in pus.iter().filter(|p| bit(p.layer) & kept != 0) {
                    limits.ctbs = limits.ctbs.max(pu.ctbs);
                    limits.field_seq &= pu.timing.field_seq;
                    if layers.is_power_of_two() {
                        limits.zero_dpb = pu.timing.zero_dpb
                    }
                }
            }
        }
        Some(limits)
    }

    pub(super) fn check_period(
        &self,
        bp: &VvcBufferingPeriod,
        id: u16,
        cvs: u64,
        subpictures: bool,
        mut pictures: Option<&mut BpPictures<'_>>,
    ) -> VvcCodecResult<()> {
        let ols = self.entries.as_ref().and_then(|o| o.get(usize::from(id)));
        let layers = ols.map_or(cvs, |o| o.layers);
        if layers & !cvs != 0 {
            // Extracted single-layer streams cannot prove all source PUs.
            return Ok(());
        }
        if let Some(pictures) = &mut pictures {
            let projected = pictures
                .projection
                .get_or_insert_with(|| pictures.source.project());
            if !projected.check(bp, layers, ols, subpictures)? {
                return Ok(());
            }
        }
        if subpictures {
            // C.7 rewrites CPB sizes and rates from SLI. The full-layer
            // durations do not constrain an extracted subpicture schedule.
            return Ok(());
        }
        if let Some(schedule) = self.schedule(layers, ols, pictures.as_deref().map(|p| &p.source)) {
            schedule.check(bp)?;
        }
        Ok(())
    }

    // C.1 step 4. A single-layer OLS always uses the referenced SPS.
    fn schedule<'a>(
        &'a self,
        layers: u64,
        ols: Option<&Ols>,
        source: Option<&'a Source<'_>>,
    ) -> Option<Schedule<'a>> {
        if layers.is_power_of_two() {
            source?.sps(layers)
        } else {
            let vps = self.hrd.as_ref()?;
            let table = vps.tables.get(usize::from(ols?.hrd_index?))?;
            Some(Schedule {
                general: &vps.general,
                rows: &table.sublayers,
                highest: table.vps_hrd_max_tid,
            })
        }
    }
}

impl Source<'_> {
    fn project(&self) -> Projection {
        let mut result = Projection::default();
        match self {
            Self::Single(picture) => {
                let h = picture.header;
                let ph = picture.picture_header();
                let kind = h.nal_unit_type;
                result.tid = h.temporal_id();
                let immediate = crate::access::layers::immediate_refresh(
                    kind,
                    picture.mixed(),
                    ph.ph_recovery_poc_cnt,
                );
                let not_discardable = picture.not_discardable();
                result.add(
                    bit(h.nuh_layer_id),
                    kind,
                    picture.mixed(),
                    immediate,
                    not_discardable,
                );
            }
            Self::Physical(pictures) => {
                result.tid = pictures[0].temporal_id;
                for pu in *pictures {
                    result.add(
                        bit(pu.layer),
                        pu.kind,
                        pu.mixed,
                        pu.immediate,
                        pu.not_discardable,
                    );
                }
            }
        }
        result
    }

    fn sps(&self, layer: u64) -> Option<Schedule<'_>> {
        let (highest, hrd) = match self {
            Self::Single(picture) => {
                let sps: &VvcSequenceHeader = picture.config.sequence();
                (
                    sps.prefix.sps_max_sublayers_minus1,
                    sps.timing_hrd.as_ref()?,
                )
            }
            Self::Physical(pictures) => {
                let pu = pictures
                    .binary_search_by_key(&layer, |p| bit(p.layer))
                    .ok()?;
                (pictures[pu].max_tid, pictures[pu].timing.hrd.as_deref()?)
            }
        };
        Some(Schedule {
            general: &hrd.general,
            rows: &hrd.sublayers,
            highest,
        })
    }
}
