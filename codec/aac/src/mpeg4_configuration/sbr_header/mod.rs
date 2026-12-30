mod bands;
pub(crate) use bands::{BandError, BandMode, BandParameters};
pub use bands::{HarmonicBorders, SbrBands, SbrFrequencies, SbrPatches};
pub mod reader;
pub mod writer;

/// Spectral Band Replication header (sbr_header()) configuring frequency tables and synthesis parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::WireSchema)]
#[wire(
    spec = media_standards::ISO_14496_3_2019,
    syntax = "4.4.2.8",
    semantics = "4.5.2.8"
)]
#[wire_transient(
    bs_header_extra_1,
    doc = "Presence of the frequency-scale and noise overrides."
)]
#[wire_transient(
    bs_header_extra_2,
    doc = "Presence of the limiter and smoothing overrides."
)]
pub struct SbrHeader {
    /// True selects coarse 3 dB envelopes. A single FIXFIX envelope
    /// uses 1.5 dB steps in ordinary SBR and signals its own choice in ELD.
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
    /// Frequency-scale and noise-band header parameters.
    pub extra1: Option<BsHeaderExtra1>,
    /// Limiter, interpolation and smoothing parameters.
    pub extra2: Option<BsHeaderExtra2>,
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

// ISO/IEC 14496-3:2019 §4.6.18.3.2. Absence is preserved on the
// wire. Derive the effective values before comparing frequency settings.
impl Default for BsHeaderExtra1 {
    fn default() -> Self {
        Self {
            bs_freq_scale: 2,
            bs_alter_scale: true,
            bs_noise_bands: 2,
        }
    }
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

impl SbrHeader {
    /// Public fields may also come from in-memory edits. Share the wire
    /// limits with the synthesis tables before indexing or writing.
    pub(super) fn validate(&self) -> crate::errors::AACCodecResult<()> {
        if self.bs_start_freq > 15
            || self.bs_stop_freq > 15
            || self.bs_xover_band > 7
            || self.bs_reserved > 3
            || self
                .extra1
                .is_some_and(|v| v.bs_freq_scale > 3 || v.bs_noise_bands > 3)
            || self
                .extra2
                .is_some_and(|v| v.bs_limiter_bands > 3 || v.bs_limiter_gains > 3)
        {
            return Err(crate::errors::AACCodecError::InvalidSyntax(
                "SBR header field exceeds its bit width",
            ));
        }
        Ok(())
    }
}
