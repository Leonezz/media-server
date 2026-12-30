//! Contextual LCR constraints. Availability and selection belong to the
//! assembler. A parsed but inactive record does not change decoder state.

use super::{
    Av2GlobalLcr, Av2LayerConfigurationRecord, Av2LcrAggregateInfo, Av2LcrAuxiliaryType,
    Av2LcrConfiguration, Av2LcrInterop, Av2LcrProfileTierLevel, Av2LcrRepresentation,
    Av2LcrXLayerInfo, map_index,
};
use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    msdo::Av2Msdo,
    obu::Av2ObuHeader,
    seq::{
        Av2ChromaFormat, Av2LayerMapError, Av2Level, Av2Profile, Av2SequenceHeader,
        Av2SequenceHeaderPrefix,
    },
};

fn require(valid: bool, field: &'static str, value: impl Into<u64>) -> Av2CodecResult<()> {
    if !valid {
        return Err(Av2CodecError::invalid(field, value));
    }
    Ok(())
}

impl Av2LcrConfiguration {
    /// Allowed sequence and multistream profiles from Annex A.3.
    pub fn allows_profile(self, profile: Av2Profile) -> bool {
        use Av2Profile as Profile;
        match profile {
            Profile::Main420Ip0
            | Profile::Main420Ip1
            | Profile::Main420Ip2
            | Profile::Configurable => !matches!(self, Self::Reserved(_)),
            Profile::Main422Ip1 => self == Self::Main422,
            Profile::Main444Ip1 => self == Self::Main444,
            Profile::Reserved(_) => false,
        }
    }

    /// Sample formats supported by the multi-sequence configuration.
    pub fn allows_chroma(self, chroma: Av2ChromaFormat) -> bool {
        match chroma {
            Av2ChromaFormat::Monochrome | Av2ChromaFormat::Yuv420 => {
                !matches!(self, Self::Reserved(_))
            }
            Av2ChromaFormat::Yuv422 => self == Self::Main422,
            Av2ChromaFormat::Yuv444 => self == Self::Main444,
        }
    }
}

impl Av2LcrInterop {
    /// Table A.3, summed across all streams.
    pub(crate) const IP2_MAX_LAYERS: u32 = 8;

    /// Fixed interoperability point of a named profile. The configurable
    /// profile depends on the actual combination of extended and embedded layers.
    pub fn for_profile(profile: Av2Profile) -> Option<Self> {
        match profile {
            Av2Profile::Main420Ip0 => Some(Self::Ip0),
            Av2Profile::Main420Ip1 | Av2Profile::Main422Ip1 | Av2Profile::Main444Ip1 => {
                Some(Self::Ip1)
            }
            Av2Profile::Main420Ip2 => Some(Self::Ip2),
            Av2Profile::Configurable | Av2Profile::Reserved(_) => None,
        }
    }

    pub(crate) fn allows_layers(self, extended: u32, embedded: u8) -> bool {
        match self {
            Self::Ip0 => extended <= 4 && embedded == 1,
            Self::Ip1 => extended <= 4 && (embedded == 1 || (extended == 1 && embedded == 2)),
            Self::Ip2 => extended <= 4 && embedded <= 3,
            Self::Maximum => true,
            Self::Reserved(_) => false,
        }
    }
}

impl Av2LcrAggregateInfo {
    fn defined(&self, count: u32) -> Av2CodecResult<()> {
        require(
            !matches!(self.lcr_config_idc, Av2LcrConfiguration::Reserved(_)),
            "lcr_config_idc",
            self.lcr_config_idc.as_u8(),
        )?;
        require(
            !matches!(self.lcr_aggregate_level_idx, Av2Level::Reserved(_)),
            "lcr_aggregate_level_idx",
            self.lcr_aggregate_level_idx.as_u8(),
        )?;
        require(
            self.lcr_max_interop.allows_layers(count, 1),
            "lcr_max_interop",
            self.lcr_max_interop.as_u8(),
        )
    }

    fn validate_sequence(&self, count: u32, p: &Av2SequenceHeaderPrefix) -> Av2CodecResult<()> {
        self.defined(count)?;
        require(
            self.lcr_config_idc.allows_profile(p.seq_profile_idc),
            "seq_profile_idc",
            p.seq_profile_idc.as_u8(),
        )?;
        require(
            self.lcr_config_idc.allows_chroma(p.chroma_format_idc),
            "chroma_format_idc",
            p.chroma_format_idc.as_u8(),
        )?;
        require(
            !p.seq_tier || self.lcr_max_tier_flag,
            "seq_tier",
            p.seq_tier,
        )?;
        require(
            self.lcr_max_interop
                .allows_layers(count, p.seq_max_mlayer_cnt_minus_1 + 1),
            "lcr_max_interop",
            self.lcr_max_interop.as_u8(),
        )
    }
}

impl Av2LcrProfileTierLevel {
    fn defined(&self) -> Av2CodecResult<()> {
        require(
            !matches!(self.lcr_seq_profile_idc, Av2Profile::Reserved(_)),
            "lcr_seq_profile_idc",
            self.lcr_seq_profile_idc.as_u8(),
        )?;
        require(
            !matches!(self.lcr_max_level_idx, Av2Level::Reserved(_)),
            "lcr_max_level_idx",
            self.lcr_max_level_idx.as_u8(),
        )
    }

    fn validate_sequence(&self, p: &Av2SequenceHeaderPrefix) -> Av2CodecResult<()> {
        self.defined()?;
        require(
            p.seq_profile_idc.as_u8() <= self.lcr_seq_profile_idc.as_u8(),
            "seq_profile_idc",
            p.seq_profile_idc.as_u8(),
        )?;
        require(
            p.seq_level_idx.as_u8() <= self.lcr_max_level_idx.as_u8(),
            "seq_level_idx",
            p.seq_level_idx.as_u8(),
        )?;
        require(!p.seq_tier || self.lcr_tier_flag, "seq_tier", p.seq_tier)?;
        require(
            p.seq_max_mlayer_cnt_minus_1 < self.lcr_max_mlayer_count,
            "seq_max_mlayer_cnt_minus_1",
            p.seq_max_mlayer_cnt_minus_1,
        )
    }

    fn validate_conformance(&self) -> Av2CodecResult<()> {
        self.defined()?;
        require(
            self.lsptli_reserved_2bits == 0,
            "lsptli_reserved_2bits",
            self.lsptli_reserved_2bits,
        )
    }
}

impl Av2LcrRepresentation {
    fn validate_sequence(&self, p: &Av2SequenceHeaderPrefix) -> Av2CodecResult<()> {
        require(
            self.lcr_max_pic_width == p.max_frame_width(),
            "lcr_max_pic_width",
            self.lcr_max_pic_width,
        )?;
        require(
            self.lcr_max_pic_height == p.max_frame_height(),
            "lcr_max_pic_height",
            self.lcr_max_pic_height,
        )?;
        if let Some(f) = self.format {
            require(
                f.lcr_bit_depth_idc == p.bit_depth_idc,
                "lcr_bit_depth_idc",
                f.lcr_bit_depth_idc.as_u8(),
            )?;
            require(
                f.lcr_chroma_format_idc == p.chroma_format_idc,
                "lcr_chroma_format_idc",
                f.lcr_chroma_format_idc.as_u8(),
            )?;
        }
        require(
            self.cropping_window.is_some() == p.cropping_window.is_some(),
            "lcr_cropping_window_present_flag",
            self.cropping_window.is_some(),
        )?;
        if let (Some(l), Some(s)) = (self.cropping_window, p.cropping_window) {
            require(
                l.lcr_cropping_win_left_offset == s.seq_cropping_win_left_offset,
                "lcr_cropping_win_left_offset",
                l.lcr_cropping_win_left_offset,
            )?;
            require(
                l.lcr_cropping_win_right_offset == s.seq_cropping_win_right_offset,
                "lcr_cropping_win_right_offset",
                l.lcr_cropping_win_right_offset,
            )?;
            require(
                l.lcr_cropping_win_top_offset == s.seq_cropping_win_top_offset,
                "lcr_cropping_win_top_offset",
                l.lcr_cropping_win_top_offset,
            )?;
            require(
                l.lcr_cropping_win_bottom_offset == s.seq_cropping_win_bottom_offset,
                "lcr_cropping_win_bottom_offset",
                l.lcr_cropping_win_bottom_offset,
            )?;
        }
        Ok(())
    }
}

impl Av2LcrXLayerInfo {
    fn validate_sequence(&self, seq: &Av2SequenceHeader) -> Av2CodecResult<()> {
        let p = &seq.prefix;
        if let Some(rep) = &self.lcr_rep_info {
            rep.validate_sequence(p)?;
        }
        let Some(info) = &self.lcr_embedded_layer_info else {
            return Ok(());
        };
        seq.check_layer_dependencies(info.lcr_mlayer_map, |id| {
            info.layer(id).map_or(0, |layer| layer.lcr_tlayer_map)
        })
        .map_err(|e| match e {
            Av2LayerMapError::Embedded { .. } => {
                Av2CodecError::invalid("lcr_mlayer_map", info.lcr_mlayer_map)
            }
            Av2LayerMapError::Temporal { mlayer_id, .. } => Av2CodecError::invalid(
                "lcr_tlayer_map",
                info.layer(mlayer_id)
                    .map_or(0, |layer| layer.lcr_tlayer_map),
            ),
        })?;
        for layer in &info.layers {
            if let Some(r) = layer.resolution {
                require(
                    r.lcr_max_expected_width <= p.max_frame_width(),
                    "lcr_max_expected_width",
                    r.lcr_max_expected_width,
                )?;
                require(
                    r.lcr_max_expected_height <= p.max_frame_height(),
                    "lcr_max_expected_height",
                    r.lcr_max_expected_height,
                )?;
            }
        }
        Ok(())
    }

    fn validate_conformance(&self) -> Av2CodecResult<()> {
        if let Some(info) = &self.lcr_embedded_layer_info {
            for layer in &info.layers {
                if let Some(aux @ Av2LcrAuxiliaryType::Reserved(_)) = layer.lcr_auxiliary_type {
                    return Err(Av2CodecError::invalid("lcr_auxiliary_type", aux.as_u8()));
                }
            }
        }
        Ok(())
    }
}

impl Av2GlobalLcr {
    /// Match the common limits of the active global record and an MSDO by
    /// extended layer ID, irrespective of the order of its sub-bitstreams.
    pub fn validate_msdo(&self, msdo: &Av2Msdo) -> Av2CodecResult<()> {
        let count = self.lcr_xlayer_map.count_ones();
        require(
            msdo.sub_streams.len() == count as usize,
            "lcr_xlayer_map",
            self.lcr_xlayer_map,
        )?;
        require(
            msdo.multistream_doh_constraint_flag == self.lcr_doh_constraint_flag,
            "lcr_doh_constraint_flag",
            self.lcr_doh_constraint_flag,
        )?;
        if let Some(a) = self.lcr_aggregate_info {
            a.defined(count)?;
            let profile = msdo.multistream_profile_idc;
            require(
                a.lcr_config_idc.allows_profile(profile),
                "lcr_config_idc",
                a.lcr_config_idc.as_u8(),
            )?;
            if let Some(ip) = Av2LcrInterop::for_profile(profile) {
                require(
                    ip == a.lcr_max_interop,
                    "lcr_max_interop",
                    a.lcr_max_interop.as_u8(),
                )?;
            }
            require(
                msdo.multistream_level_idx == a.lcr_aggregate_level_idx,
                "lcr_aggregate_level_idx",
                a.lcr_aggregate_level_idx.as_u8(),
            )?;
            require(
                msdo.multistream_tier == a.lcr_max_tier_flag,
                "lcr_max_tier_flag",
                a.lcr_max_tier_flag,
            )?;
        }
        let mut remaining = self.lcr_xlayer_map;
        for sub in &msdo.sub_streams {
            let id = sub.sub_xlayer_id;
            require(map_index(remaining, id).is_some(), "sub_xlayer_id", id)?;
            remaining &= !(1 << id);
            if let Some(p) = self.profile(id) {
                p.defined()?;
                require(
                    sub.sub_stream_max_profile == p.lcr_seq_profile_idc,
                    "lcr_seq_profile_idc",
                    p.lcr_seq_profile_idc.as_u8(),
                )?;
                require(
                    sub.sub_stream_max_level == p.lcr_max_level_idx,
                    "lcr_max_level_idx",
                    p.lcr_max_level_idx.as_u8(),
                )?;
                require(
                    sub.sub_stream_max_tier == p.lcr_tier_flag,
                    "lcr_tier_flag",
                    p.lcr_tier_flag,
                )?;
            }
        }
        Ok(())
    }
}

impl Av2LayerConfigurationRecord {
    /// Check bitstream conformance separately from decoding. A decoder must
    /// ignore several nonzero reserved fields, but a conforming writer must
    /// set them to zero. Remaining payload bits may have any value.
    pub fn validate_conformance(&self) -> Av2CodecResult<()> {
        match self {
            Self::Global(g) => {
                require(
                    !g.lcr_dependent_xlayers_flag,
                    "lcr_dependent_xlayers_flag",
                    g.lcr_dependent_xlayers_flag,
                )?;
                let reserved = g.lcr_global_reserved_zero_3bits.unwrap_or(0);
                require(reserved == 0, "lcr_global_reserved_zero_3bits", reserved)?;
                require(
                    g.lcr_global_reserved_zero_5bits == 0,
                    "lcr_global_reserved_zero_5bits",
                    g.lcr_global_reserved_zero_5bits,
                )?;
                if let Some(a) = g.lcr_aggregate_info {
                    a.defined(g.lcr_xlayer_map.count_ones())?;
                }
                for p in &g.lcr_seq_profile_tier_level_info {
                    p.validate_conformance()?;
                }
                for p in &g.lcr_global_payload {
                    p.lcr_xlayer_info.validate_conformance()?;
                }
            }
            Self::Local(l) => {
                let reserved = l.lcr_local_reserved_zero_3bits.unwrap_or(0);
                require(reserved == 0, "lcr_local_reserved_zero_3bits", reserved)?;
                require(
                    l.lcr_local_reserved_zero_5bits == 0,
                    "lcr_local_reserved_zero_5bits",
                    l.lcr_local_reserved_zero_5bits,
                )?;
                if let Some(p) = l.lcr_seq_profile_tier_level_info {
                    p.validate_conformance()?;
                }
                l.lcr_xlayer_info.validate_conformance()?;
            }
        }
        Ok(())
    }

    fn require_xlayer(&self, id: u8) -> Av2CodecResult<()> {
        match self {
            Self::Global(g) => require(
                map_index(g.lcr_xlayer_map, id).is_some(),
                "lcr_xlayer_map",
                g.lcr_xlayer_map,
            ),
            Self::Local(l) => require(l.xlayer_id == id, "obu_xlayer_id", id),
        }
    }

    /// Check a selected record against an activated sequence. The assembler
    /// resolves the local ID and any associated global ID before this call.
    pub fn validate_sequence(&self, xlayer_id: u8, seq: &Av2SequenceHeader) -> Av2CodecResult<()> {
        self.require_xlayer(xlayer_id)?;
        if let Self::Global(g) = self {
            let count = g.lcr_xlayer_map.count_ones();
            if count > 1 && !seq.prefix.monotonic_output_order_flag {
                require(g.lcr_doh_constraint_flag, "lcr_doh_constraint_flag", false)?;
            }
            if let Some(a) = g.lcr_aggregate_info {
                a.validate_sequence(count, &seq.prefix)?;
            }
        }
        if let Some(p) = self.profile(xlayer_id) {
            p.validate_sequence(&seq.prefix)?;
        }
        if let Some(info) = self.xlayer(xlayer_id) {
            info.validate_sequence(seq)?;
        }
        Ok(())
    }

    /// Validate an actual frame against the selected embedded and temporal
    /// layers and any tighter resolution limits from this LCR.
    pub fn validate_frame(
        &self,
        header: Av2ObuHeader,
        width: u32,
        height: u32,
    ) -> Av2CodecResult<()> {
        self.require_xlayer(header.xlayer_id())?;
        if let Some(info) = self.xlayer(header.xlayer_id()) {
            info.validate_frame_context(header, Some((width, height)))?;
        }
        Ok(())
    }
}

impl Av2LcrXLayerInfo {
    // A join with incomplete references can lack a frame size. Its layer
    // identifiers are always known and must still satisfy the selected maps.
    pub(super) fn validate_frame_context(
        &self,
        header: Av2ObuHeader,
        size: Option<(u32, u32)>,
    ) -> Av2CodecResult<()> {
        if let (Some(rep), Some((width, height))) = (self.lcr_rep_info, size) {
            require(width <= rep.lcr_max_pic_width, "FrameWidth", width)?;
            require(height <= rep.lcr_max_pic_height, "FrameHeight", height)?;
        }
        if let Some(embedded) = &self.lcr_embedded_layer_info {
            let layer = embedded
                .layer(header.mlayer_id())
                .ok_or_else(|| Av2CodecError::invalid("obu_mlayer_id", header.mlayer_id()))?;
            require(
                layer.lcr_tlayer_map & (1 << header.tlayer_id()) != 0,
                "obu_tlayer_id",
                header.tlayer_id(),
            )?;
            if let (Some(r), Some((width, height))) = (layer.resolution, size) {
                require(width <= r.lcr_max_expected_width, "FrameWidth", width)?;
                require(height <= r.lcr_max_expected_height, "FrameHeight", height)?;
            }
        }
        Ok(())
    }
}
