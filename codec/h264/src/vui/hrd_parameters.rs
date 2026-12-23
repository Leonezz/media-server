use wire_codec::WireSchema;

#[derive(Debug, Clone, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex E.1.2", semantics = "Annex E.2.2")]
pub struct SchedSel {
    pub bit_rate_value_minus1: u64, // ue(v), in [0, 2^32 - 2]. bit_rate_value_minus1[SchedSelIdx] shall be greater than bit_rate_value_minus1[SchedSelIdx − 1]
    pub cpb_size_value_minus1: u64, // ue(v), in [0, 2^32 - 2]. cpb_size_value_minus1[SchedSelIdx] shall be less than or equal to cpb_size_value_minus1[SchedSelIdx − 1]
    pub cbr_flag: bool,             // u(1)
}

#[derive(Debug, Clone, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex E.1.2", semantics = "Annex E.2.2")]
#[wire(name = "h264_hrd_parameters")]
#[wire_scope(rbsp)]
pub struct HrdParameters {
    #[allow(unused)]
    pub(crate) cpb_cnt_minus1: u8, // ue(v), in [0, 31]
    pub bit_rate_scale: u8, // u(4)
    pub cpb_size_scale: u8, // u(4)
    // for( SchedSelIdx = 0; SchedSelIdx <= cpb_cnt_minus1; SchedSelIdx++ ) {
    #[wire(rename = "sched_sel")]
    pub sched_sels: Vec<SchedSel>,
    // }
    pub initial_cpb_removal_delay_length_minus1: u8, // u(5)
    pub cpb_removal_delay_length_minus1: u8,         // u(5)
    pub dpb_output_delay_length_minus1: u8,          // u(5)
    pub time_offset_length: u8,                      // u(5)
}
