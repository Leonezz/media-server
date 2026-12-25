pub mod reader;
pub mod writer;

/// Spectral Band Replication header (sbr_header()) configuring frequency tables and synthesis parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::WireSchema)]
#[wire(
    spec = media_standards::ISO_14496_3_2019,
    syntax = "4.4.2.8",
    semantics = "4.5.2.8"
)]
pub struct SbrHeader {
    /// 1-bit envelope amplitude resolution selector: 1 for 1.5 dB steps, 0 for 3.0 dB steps (overridden to 1.5 dB for single-envelope FIXFIX frames).
    pub bs_amp_res: bool, // 1 bit
    /// 4-bit index into the sampling-rate-dependent SBR start frequency offset table (k0).
    #[wire(clause = "4.6.18.3")]
    pub bs_start_freq: u8, // 4 bits
    /// 4-bit index selecting the SBR stop frequency (k2), with 14 and 15 selecting special stop formulas.
    #[wire(clause = "4.6.18.3")]
    pub bs_stop_freq: u8, // 4 bits
    /// 3-bit offset in master frequency bands from k0 to the low-band/high-band crossover.
    #[wire(clause = "4.6.18.3")]
    pub bs_xover_band: u8, // 3 bits
    /// 2-bit reserved field in sbr_header().
    pub bs_reserved: u8, // 2 bits
    /// 1-bit flag indicating that frequency-scale and noise-band overrides (extra1) follow.
    bs_header_extra_1: bool, // 1 bit
    /// 1-bit flag indicating that limiter, interpolation, and smoothing overrides (extra2) follow.
    bs_header_extra_2: bool, // 1 bit
    // if bs_header_extra_1 {
    /// Optional frequency-scale and noise-band header parameters (present when bs_header_extra_1 is 1).
    pub extra1: Option<BsHeaderExtra1>,
    // }
    // if bs_header_extra_2 {
    /// Optional limiter, interpolation, and smoothing header parameters (present when bs_header_extra_2 is 1).
    pub extra2: Option<BsHeaderExtra2>,
    // }
}

/// Optional first extension block of sbr_header() overriding frequency-table scaling and noise-floor resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::WireSchema)]
#[wire(
    spec = media_standards::ISO_14496_3_2019,
    syntax = "4.4.2.8",
    semantics = "4.5.2.8"
)]
pub struct BsHeaderExtra1 {
    /// 2-bit frequency scale mode: 0 for linear master table, 1..=3 for 12/10/8 bands per octave.
    #[wire(clause = "4.6.18.3")]
    pub bs_freq_scale: u8, // 2 bits
    /// 1-bit flag applying a 1.3 warp factor to logarithmic frequency band spacing.
    #[wire(clause = "4.6.18.3")]
    pub bs_alter_scale: bool, // 1 bit
    /// 2-bit count of noise-floor bands per octave (0 forces 1 band; 1..=3 set bands per octave).
    #[wire(clause = "4.6.18.3")]
    pub bs_noise_bands: u8, // 2 bits
}

/// Optional second extension block of sbr_header() overriding gain limiter and envelope smoothing parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::WireSchema)]
#[wire(
    spec = media_standards::ISO_14496_3_2019,
    syntax = "4.4.2.8",
    semantics = "4.5.2.8"
)]
pub struct BsHeaderExtra2 {
    /// 2-bit selector for the number of gain-limiter bands per octave (0=single band, 1=1.2, 2=2, 3=3).
    pub bs_limiter_bands: u8, // 2 bits
    /// 2-bit selector for the maximum allowed SBR gain-limiter boost ratio.
    pub bs_limiter_gains: u8, // 2 bits
    /// 1-bit flag selecting per-QMF-subband (1) vs per-envelope-band (0) energy estimation in envelope adjustment.
    pub bs_interpol_freq: bool, // 1 bit
    /// 1-bit flag disabling (1) or enabling 4-tap (0) temporal smoothing of SBR gain and noise.
    pub bs_smoothing_mode: bool, // 1 bit
}
