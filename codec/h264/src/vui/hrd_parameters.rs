use wire_codec::WireSchema;

#[derive(Debug, Clone, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex E.1.2", semantics = "Annex E.2.2")]
pub struct SchedSel {
    /// Maximum CPB input bit rate mantissa minus 1 (actual rate is (value + 1) * 2^(6 + bit_rate_scale) bits per second).
    #[wire(domain = Numeric)]
    pub bit_rate_value_minus1: u64, // ue(v), in [0, 2^32 - 2]. bit_rate_value_minus1[SchedSelIdx] shall be greater than bit_rate_value_minus1[SchedSelIdx − 1]
    /// Coded picture buffer size mantissa minus 1 (actual size is (value + 1) * 2^(4 + cpb_size_scale) bits).
    #[wire(domain = Numeric)]
    pub cpb_size_value_minus1: u64, // ue(v), in [0, 2^32 - 2]. cpb_size_value_minus1[SchedSelIdx] shall be less than or equal to cpb_size_value_minus1[SchedSelIdx − 1]
    /// Selects constant bit-rate CPB operation when true, or intermittent/variable bit-rate operation when false.
    #[wire(domain = Flag)]
    pub cbr_flag: bool, // u(1)
}

#[derive(Debug, Clone, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex E.1.2", semantics = "Annex E.2.2")]
#[wire(name = "h264_hrd_parameters")]
#[wire_scope(
    rbsp,
    doc = "RBSP bitstream of standalone HRD parameters after emulation-prevention removal."
)]
#[wire_transient(
    cpb_cnt_minus1,
    domain = Numeric,
    doc = "Number of CPB schedules minus one, derived from sched_sels."
)]
pub struct HrdParameters {
    /// Scale exponent applied to bit_rate_value_minus1 as a multiplier of 2^(6 + bit_rate_scale) bits per second.
    #[wire(domain = Numeric)]
    pub bit_rate_scale: u8, // u(4)
    /// Scale exponent applied to cpb_size_value_minus1 as a multiplier of 2^(4 + cpb_size_scale) bits.
    #[wire(domain = Numeric)]
    pub cpb_size_scale: u8, // u(4)
    // for( SchedSelIdx = 0; SchedSelIdx <= cpb_cnt_minus1; SchedSelIdx++ ) {
    /// Alternative CPB delivery schedule specifications, indexed by SchedSelIdx from 0 to cpb_cnt_minus1.
    #[wire(domain = Structure, rename = "sched_sel")]
    pub sched_sels: Vec<SchedSel>,
    // }
    /// Bit width minus 1 of initial_cpb_removal_delay fields in buffering period SEI messages (actual width is value + 1 bits).
    #[wire(domain = Numeric)]
    pub initial_cpb_removal_delay_length_minus1: u8, // u(5)
    /// Bit width minus 1 of cpb_removal_delay in picture timing SEI messages (actual width is value + 1 bits).
    #[wire(domain = Numeric)]
    pub cpb_removal_delay_length_minus1: u8, // u(5)
    /// Bit width minus 1 of dpb_output_delay in picture timing SEI messages (actual width is value + 1 bits).
    #[wire(domain = Numeric)]
    pub dpb_output_delay_length_minus1: u8, // u(5)
    /// Bit width of the signed time_offset field in picture timing SEI messages (0 omits time_offset and infers it as 0).
    #[wire(domain = Numeric)]
    pub time_offset_length: u8, // u(5)
}
