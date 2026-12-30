pub mod reader;
pub mod writer;

wire_codec::value_table! {
    AmplitudeResolution, "aac.sbr.bs_amp_res", media_standards::ISO_14496_3_2019, "4.5.2.8",
    [
        (Exact(0), Assigned, "1.5 dB", "Use fine envelope amplitude steps."),
        (Exact(1), Assigned, "3 dB", "Use coarse steps except in single-envelope FIXFIX frames, which always use 1.5 dB."),
    ]
}

wire_codec::value_table! {
    StopFrequency, "aac.sbr.bs_stop_freq", media_standards::ISO_14496_3_2019, "4.6.18.3",
    [
        (Range(0, 13), Assigned, "Stop offset", "Select a border from the stop-frequency table for the SBR sampling rate."),
        (Exact(14), Assigned, "Twice k0", "Set the stop subband to min(2 * k0, 64)."),
        (Exact(15), Assigned, "Three times k0", "Set the stop subband to min(3 * k0, 64)."),
    ]
}

/// Spectral Band Replication header (sbr_header()) configuring frequency tables and synthesis parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::WireSchema)]
#[wire(
    spec = media_standards::ISO_14496_3_2019,
    syntax = "4.4.2.8",
    semantics = "4.5.2.8"
)]
pub struct SbrHeader {
    /// 1-bit envelope amplitude resolution selector: 0 for 1.5 dB steps, 1 for 3.0 dB steps (overridden to 1.5 dB for single-envelope FIXFIX frames).
    #[wire(values = AmplitudeResolution)]
    pub bs_amp_res: bool, // 1 bit
    /// 4-bit index into the sampling-rate-dependent SBR start frequency offset table (k0).
    #[wire(domain = Contextual, clause = "4.6.18.3")]
    pub bs_start_freq: u8, // 4 bits
    /// 4-bit index selecting the SBR stop frequency (k2), with 14 and 15 selecting special stop formulas.
    #[wire(values = StopFrequency, clause = "4.6.18.3")]
    pub bs_stop_freq: u8, // 4 bits
    /// 3-bit offset in master frequency bands from k0 to the low-band/high-band crossover.
    #[wire(domain = Numeric, clause = "4.6.18.3")]
    pub bs_xover_band: u8, // 3 bits
    /// 2-bit reserved field in sbr_header().
    #[wire(domain = Reserved)]
    pub bs_reserved: u8, // 2 bits
    /// 1-bit flag indicating that frequency-scale and noise-band overrides (extra1) follow.
    #[wire(domain = Flag)]
    bs_header_extra_1: bool, // 1 bit
    /// 1-bit flag indicating that limiter, interpolation, and smoothing overrides (extra2) follow.
    #[wire(domain = Flag)]
    bs_header_extra_2: bool, // 1 bit
    // if bs_header_extra_1 {
    /// Optional frequency-scale and noise-band header parameters (present when bs_header_extra_1 is 1).
    #[wire(domain = Structure)]
    pub extra1: Option<BsHeaderExtra1>,
    // }
    // if bs_header_extra_2 {
    /// Optional limiter, interpolation, and smoothing header parameters (present when bs_header_extra_2 is 1).
    #[wire(domain = Structure)]
    pub extra2: Option<BsHeaderExtra2>,
    // }
}

wire_codec::value_table! {
    FrequencyScale, "aac.sbr.bs_freq_scale", media_standards::ISO_14496_3_2019, "4.6.18.3",
    [
        (Exact(0), Assigned, "Linear", "Use linear master-band spacing."),
        (Exact(1), Assigned, "12 bands/octave", "Use logarithmic spacing with 12 nominal master bands per octave."),
        (Exact(2), Assigned, "10 bands/octave", "Use logarithmic spacing with 10 nominal master bands per octave."),
        (Exact(3), Assigned, "8 bands/octave", "Use logarithmic spacing with 8 nominal master bands per octave."),
    ]
}

wire_codec::value_table! {
    NoiseBands, "aac.sbr.bs_noise_bands", media_standards::ISO_14496_3_2019, "4.6.18.3",
    [
        (Exact(0), Assigned, "Single band", "Use one noise-floor band over the entire replicated range."),
        (Exact(1), Assigned, "1 band/octave", "Derive the noise-floor band count from 1 band per octave."),
        (Exact(2), Assigned, "2 bands/octave", "Derive the noise-floor band count from 2 bands per octave."),
        (Exact(3), Assigned, "3 bands/octave", "Derive the noise-floor band count from 3 bands per octave."),
    ]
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
    #[wire(values = FrequencyScale, clause = "4.6.18.3")]
    pub bs_freq_scale: u8, // 2 bits
    /// When set, double the nominal linear step or warp upper logarithmic band spacing by 1.3.
    #[wire(domain = Flag, clause = "4.6.18.3")]
    pub bs_alter_scale: bool, // 1 bit
    /// 2-bit count of noise-floor bands per octave (0 forces 1 band; 1..=3 set bands per octave).
    #[wire(values = NoiseBands, clause = "4.6.18.3")]
    pub bs_noise_bands: u8, // 2 bits
}

wire_codec::value_table! {
    LimiterBands, "aac.sbr.bs_limiter_bands", media_standards::ISO_14496_3_2019, "4.5.2.8",
    [
        (Exact(0), Assigned, "Single band", "Apply a single limiter band over the replicated range."),
        (Exact(1), Assigned, "1.2 bands/octave", "Use a nominal limiter density of 1.2 bands per octave."),
        (Exact(2), Assigned, "2 bands/octave", "Use a nominal limiter density of 2 bands per octave."),
        (Exact(3), Assigned, "3 bands/octave", "Use a nominal limiter density of 3 bands per octave."),
    ]
}

wire_codec::value_table! {
    LimiterGain, "aac.sbr.bs_limiter_gains", media_standards::ISO_14496_3_2019, "4.5.2.8",
    [
        (Exact(0), Assigned, "-3 dB", "Scale the energy-based gain limit by approximately 0.708."),
        (Exact(1), Assigned, "0 dB", "Use the energy-based gain limit without an extra multiplier."),
        (Exact(2), Assigned, "+3 dB", "Scale the energy-based gain limit by approximately 1.413."),
        (Exact(3), Assigned, "Off", "Disable the relative gain limit."),
    ]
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
    #[wire(values = LimiterBands)]
    pub bs_limiter_bands: u8, // 2 bits
    /// 2-bit selector for the maximum allowed SBR gain-limiter boost ratio.
    #[wire(values = LimiterGain)]
    pub bs_limiter_gains: u8, // 2 bits
    /// 1-bit flag selecting per-QMF-subband (1) vs per-envelope-band (0) energy estimation in envelope adjustment.
    #[wire(domain = Flag)]
    pub bs_interpol_freq: bool, // 1 bit
    /// 1-bit flag disabling (1) or enabling five-tap (0) temporal smoothing of SBR gain and noise.
    #[wire(domain = Flag)]
    pub bs_smoothing_mode: bool, // 1 bit
}
