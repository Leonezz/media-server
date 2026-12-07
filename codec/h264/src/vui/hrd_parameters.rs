#[derive(Debug, Clone)]
pub struct SchedSel {
    pub bit_rate_value_minus1: u64,
    pub cpb_size_value_minus1: u64,
    pub cbr_flag: bool,
}

#[derive(Debug, Clone)]
pub struct HrdParameters {
    #[allow(unused)]
    pub(crate) cpb_cnt_minus1: u8,
    pub bit_rate_scale: u8,
    pub cpb_size_scale: u8,
    pub sched_sels: Vec<SchedSel>,
    pub initial_cpb_removal_delay_length_minus1: u8,
    pub cpb_removal_delay_length_minus1: u8,
    pub dpb_output_delay_length_minus1: u8,
    pub time_offset_length: u8,
}
