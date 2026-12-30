use wire_codec::{BitCursor, WireSchema};

use crate::{Ac3Error, config::AudioCodingMode};

wire_codec::value_table! {
    pub(crate) DialogueLevel, "ac3.dialnorm", media_standards::ETSI_TS_102_366_V141, "4.4.2.8",
    [
        (Exact(0), Reserved, "Reserved", "Use a dialogue level of -31 dB relative to full scale."),
        (Range(1, 31), Assigned, "Dialogue level", "The raw value is the number of decibels below full scale."),
    ]
}

wire_codec::value_table! {
    pub(crate) RoomType, "ac3.roomtyp", media_standards::ETSI_TS_102_366_V141, "Table 4.7",
    [
        (Exact(0), Unspecified, "Not indicated", "The mixing room is unspecified."),
        (Exact(1), Assigned, "Large room", "Monitoring uses the X curve."),
        (Exact(2), Assigned, "Small room", "Monitoring uses a flat response."),
        (Exact(3), Reserved, "Reserved", "No room type is assigned."),
    ]
}

wire_codec::value_table! {
    CentreLevel, "ac3.cmixlev", media_standards::ETSI_TS_102_366_V141, "Table 4.4",
    [
        (Exact(0), Assigned, "-3 dB", "Centre contribution to the downmix."),
        (Exact(1), Assigned, "-4.5 dB", "Centre contribution to the downmix."),
        (Exact(2), Assigned, "-6 dB", "Centre contribution to the downmix."),
        (Exact(3), Reserved, "Reserved", "A decoder may use -4.5 dB."),
    ]
}

wire_codec::value_table! {
    SurroundLevel, "ac3.surmixlev", media_standards::ETSI_TS_102_366_V141, "Table 4.5",
    [
        (Exact(0), Assigned, "-3 dB", "Surround contribution to the downmix."),
        (Exact(1), Assigned, "-6 dB", "Surround contribution to the downmix."),
        (Exact(2), Assigned, "Mute", "Omit the surround signal from the downmix."),
        (Exact(3), Reserved, "Reserved", "A decoder may use -6 dB."),
    ]
}

wire_codec::value_table! {
    pub(crate) SurroundMode, "ac3.dsurmod", media_standards::ETSI_TS_102_366_V141, "Table 4.6",
    [
        (Exact(0), Unspecified, "Not indicated", "Dolby Surround encoding is unspecified."),
        (Exact(1), Assigned, "Not encoded", "The stereo pair does not carry Dolby Surround."),
        (Exact(2), Assigned, "Dolby Surround", "The stereo pair carries a matrix-encoded surround programme."),
        (Exact(3), Reserved, "Reserved", "No Dolby Surround mode is assigned."),
    ]
}

wire_codec::value_table! {
    pub(crate) DownmixMode, "ac3.dmixmod", media_standards::ETSI_TS_102_366_V141, "Table D.1.1",
    [
        (Exact(0), Unspecified, "Not indicated", "No preferred stereo downmix is specified."),
        (Exact(1), Assigned, "Lt/Rt", "Prefer a matrix-compatible stereo downmix."),
        (Exact(2), Assigned, "Lo/Ro", "Prefer a conventional stereo downmix."),
        (Exact(3), Reserved, "Reserved", "A decoder may treat the preference as unspecified."),
    ]
}

wire_codec::value_table! {
    pub(crate) ExtendedCentreLevel, "ac3.extended_centre_mix_level", media_standards::ETSI_TS_102_366_V141, "Table D.1.2",
    [
        (Exact(0), Assigned, "+3 dB", "Centre gain for the selected stereo downmix."),
        (Exact(1), Assigned, "+1.5 dB", "Centre gain for the selected stereo downmix."),
        (Exact(2), Assigned, "0 dB", "Centre gain for the selected stereo downmix."),
        (Exact(3), Assigned, "-1.5 dB", "Centre gain for the selected stereo downmix."),
        (Exact(4), Assigned, "-3 dB", "Centre gain for the selected stereo downmix."),
        (Exact(5), Assigned, "-4.5 dB", "Centre gain for the selected stereo downmix."),
        (Exact(6), Assigned, "-6 dB", "Centre gain for the selected stereo downmix."),
        (Exact(7), Assigned, "Mute", "Exclude the centre signal."),
    ]
}

wire_codec::value_table! {
    pub(crate) ExtendedSurroundLevel, "ac3.extended_surround_mix_level", media_standards::ETSI_TS_102_366_V141, "Table D.1.3",
    [
        (Range(0, 2), Reserved, "Reserved", "A decoder should use -1.5 dB."),
        (Exact(3), Assigned, "-1.5 dB", "Surround gain for the selected stereo downmix."),
        (Exact(4), Assigned, "-3 dB", "Surround gain for the selected stereo downmix."),
        (Exact(5), Assigned, "-4.5 dB", "Surround gain for the selected stereo downmix."),
        (Exact(6), Assigned, "-6 dB", "Surround gain for the selected stereo downmix."),
        (Exact(7), Assigned, "Mute", "Exclude the surround signal."),
    ]
}

wire_codec::value_table! {
    pub(crate) SurroundExMode, "ac3.dsurexmod", media_standards::ETSI_TS_102_366_V141, "Table D.1.6",
    [
        (Exact(0), Unspecified, "Not indicated", "Surround extension encoding is unspecified."),
        (Exact(1), Assigned, "Not encoded", "No Surround EX, Pro Logic IIx or Pro Logic IIz encoding."),
        (Exact(2), Assigned, "Surround EX or Pro Logic IIx", "The programme uses Surround EX or Pro Logic IIx."),
        (Exact(3), Assigned, "Pro Logic IIz", "The programme uses Dolby Pro Logic IIz."),
    ]
}

wire_codec::value_table! {
    pub(crate) HeadphoneMode, "ac3.dheadphonmod", media_standards::ETSI_TS_102_366_V141, "Table D.1.7",
    [
        (Exact(0), Unspecified, "Not indicated", "Headphone encoding is unspecified."),
        (Exact(1), Assigned, "Not encoded", "No Dolby Headphone processing was applied."),
        (Exact(2), Assigned, "Dolby Headphone", "Dolby Headphone processing was applied."),
        (Exact(3), Reserved, "Reserved", "A decoder may treat the mode as unspecified."),
    ]
}

wire_codec::value_table! {
    pub(crate) ConverterType, "ac3.adconvtyp", media_standards::ETSI_TS_102_366_V141, "Table D.1.8",
    [
        (Exact(0), Assigned, "Standard", "Standard converter, also used when the type is unknown."),
        (Exact(1), Assigned, "HDCD", "HDCD analogue-to-digital conversion."),
    ]
}

/// Programme-dependent BSI metadata group (primary programme, plus secondary programme in 1+1 dual mono mode).
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::ETSI_TS_102_366_V141,
    syntax = "4.3.2",
    semantics = "4.4.2"
)]
#[wire_transient(compre, domain = Flag, doc = "Compression gain word exists flag.")]
#[wire_transient(langcode, domain = Flag, doc = "Set when the reserved langcod octet follows.")]
#[wire_transient(
    audprodie,
    domain = Flag,
    doc = "Audio production information exists flag indicating presence of mixlevel and roomtyp."
)]
pub struct ProgramInfo {
    /// Five-bit dialogue normalization code (-1 to -31 dB relative to digital full scale; raw 0 is reserved and interpreted as 31).
    #[wire(values = DialogueLevel, unit = "dB", note = "Raw 5-bit unsigned code; 0 is interpreted as 31.")]
    pub dialnorm: u8,
    /// RF compression gain with a signed four-bit exponent and four fractional bits.
    #[wire(domain = Numeric)]
    pub compr: Option<u8>,
    /// Reserved octet when langcode is set. This edition assigns no languages.
    #[wire(domain = Reserved)]
    pub langcod: Option<u8>,
    /// Five-bit mixing level indicating absolute acoustic sound pressure level during final mix (80 + mixlevel dB SPL), present when audprodie is set.
    #[wire(domain = Numeric)]
    pub mixlevel: Option<u8>,
    /// Two-bit mixing room acoustics type (0 = not indicated, 1 = large room with X-curve monitor, 2 = small room with flat monitor, 3 = reserved), present when audprodie is set.
    #[wire(values = RoomType)]
    pub roomtyp: Option<u8>,
}

impl ProgramInfo {
    fn read<B: BitCursor>(b: &mut B) -> Result<Self, Ac3Error> {
        let f = Self::F;
        let dialnorm = b.u8_bits(f.dialnorm, 5)?;
        let compr = b
            .bit(f.compre)?
            .then(|| b.u8_bits(f.compr, 8))
            .transpose()?;
        let langcod = b
            .bit(f.langcode)?
            .then(|| b.u8_bits(f.langcod, 8))
            .transpose()?;
        let (mixlevel, roomtyp) = if b.bit(f.audprodie)? {
            (
                Some(b.u8_bits(f.mixlevel, 5)?),
                Some(b.u8_bits(f.roomtyp, 2)?),
            )
        } else {
            (None, None)
        };
        Ok(Self {
            dialnorm,
            compr,
            langcod,
            mixlevel,
            roomtyp,
        })
    }
}

/// AC-3 bit stream information (BSI) following bsid and bsmod, including Annex D alternate syntax when bsid is 6.
///
/// Optional encodings are retained as raw codes, including reserved mix levels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::ETSI_TS_102_366_V141,
    syntax = "4.3.2",
    semantics = "4.4.2"
)]
#[wire_scope(
    program,
    doc = "Programme metadata (index 0 for primary, index 1 for secondary in 1+1 dual mono mode)."
)]
#[wire_transient(
    copyrightb,
    domain = Flag,
    doc = "Copyright bit indicating whether the bit stream is protected by copyright."
)]
#[wire_transient(origbs, domain = Flag, doc = "Original bit stream flag (1 = original, 0 = copy).")]
#[wire_transient(
    timecod1e,
    domain = Flag,
    doc = "Time code first half exists flag, read when bsid != 6."
)]
#[wire_transient(
    timecod1,
    domain = Numeric,
    doc = "Packed time with five hour bits, six minute bits and three bits counting eight-second intervals."
)]
#[wire_transient(
    timecod2e,
    domain = Flag,
    doc = "Time code second half exists flag, read when bsid != 6."
)]
#[wire_transient(
    timecod2,
    domain = Numeric,
    doc = "Packed time with three residual second bits, five frame bits and six bits counting 1/64-frame fractions."
)]
#[wire_transient(
    xbsi1e,
    domain = Flag,
    direct_only,
    doc = "Extra bit stream information 1 exists flag replacing timecod1e when bsid == 6.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    dmixmod,
    contextual_values = DownmixMode,
    direct_only,
    doc = "Preferred stereo downmix for acmod 3 through 7. Reserved for other channel modes.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    ltrtcmixlev,
    contextual_values = ExtendedCentreLevel,
    direct_only,
    doc = "Lt/Rt centre gain for acmod 3, 5 or 7. Reserved for other channel modes.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    ltrtsurmixlev,
    contextual_values = ExtendedSurroundLevel,
    direct_only,
    doc = "Lt/Rt surround gain for acmod 4 through 7. Reserved for other channel modes.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    lorocmixlev,
    contextual_values = ExtendedCentreLevel,
    table = "Table D.1.4",
    direct_only,
    doc = "Lo/Ro centre gain for acmod 3, 5 or 7. Reserved for other channel modes.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    lorosurmixlev,
    contextual_values = ExtendedSurroundLevel,
    table = "Table D.1.5",
    direct_only,
    doc = "Lo/Ro surround gain for acmod 4 through 7. Reserved for other channel modes.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    xbsi2e,
    domain = Flag,
    direct_only,
    doc = "Extra bit stream information 2 exists flag replacing timecod2e when bsid == 6.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    dsurexmod,
    contextual_values = SurroundExMode,
    direct_only,
    doc = "Surround EX or Pro Logic extension for acmod 6 or 7. Reserved for other channel modes.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    dheadphonmod,
    contextual_values = HeadphoneMode,
    direct_only,
    doc = "Dolby Headphone mode for acmod 2. Reserved for other channel modes.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    adconvtyp,
    values = ConverterType,
    direct_only,
    doc = "A/D converter type flag (0 = standard, 1 = HDCD), present when bsid == 6 and xbsi2e is set.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    xbsi2,
    domain = Reserved,
    direct_only,
    doc = "Eight-bit extra bit stream information reserved field, present when bsid == 6 and xbsi2e is set.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    encinfo,
    domain = Reserved,
    direct_only,
    doc = "Bit reserved for the encoder when bsid is 6 and xbsi2e is set.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(addbsie, domain = Flag, doc = "Additional bit stream information exists flag.")]
#[wire_transient(
    addbsil,
    domain = Numeric,
    unit = "bytes",
    doc = "Additional bit stream information length minus one byte (1..=64 bytes follow when addbsie is set)."
)]
#[wire_scope(
    addbsi,
    doc = "Indexed byte container for additional bit stream information octets."
)]
#[wire_transient(
    octet,
    domain = Opaque,
    doc = "Single byte of additional bit stream information payload."
)]
pub struct BitStreamInfo {
    /// Audio coding mode specifying the full-bandwidth channel arrangement (0 = 1+1, 1 = 1/0, 2 = 2/0, 3 = 3/0, 4 = 2/1, 5 = 3/1, 6 = 2/2, 7 = 3/2).
    #[wire(values = AudioCodingMode, table = "Table 4.3")]
    pub acmod: u8,
    /// Centre channel downmix level code, present when three front channels are active (acmod in {3, 5, 7}).
    #[wire(values = CentreLevel)]
    pub cmixlev: Option<u8>,
    /// Surround channel downmix level code, present when surround channels are active (acmod >= 4).
    #[wire(values = SurroundLevel)]
    pub surmixlev: Option<u8>,
    /// Dolby Surround encode mode indicator, present only in 2/0 stereo mode (acmod == 2).
    #[wire(values = SurroundMode)]
    pub dsurmod: Option<u8>,
    /// Low-frequency effects (LFE) channel presence flag.
    #[wire(domain = Flag)]
    pub lfeon: bool,
    #[wire(skip)]
    pub primary: ProgramInfo,
    #[wire(skip)]
    pub secondary: Option<ProgramInfo>,
}

impl BitStreamInfo {
    pub(crate) fn read<B: BitCursor>(
        b: &mut B,
        bsid: u8,
        observed_acmod: &mut Option<u8>,
    ) -> Result<Self, Ac3Error> {
        let f = Self::F;
        let acmod = b.u8_bits(f.acmod, 3)?;
        // This already determines bsmod 7, even if the next field fails.
        if B::TRACING {
            *observed_acmod = Some(acmod);
        }
        let centre = AudioCodingMode::three_front(acmod);
        let surround = AudioCodingMode::surround(acmod);
        let stereo = AudioCodingMode::stereo(acmod);
        let cmixlev = centre.then(|| b.u8_bits(f.cmixlev, 2)).transpose()?;
        let surmixlev = surround.then(|| b.u8_bits(f.surmixlev, 2)).transpose()?;
        let dsurmod = stereo.then(|| b.u8_bits(f.dsurmod, 2)).transpose()?;
        let lfeon = b.bit(f.lfeon)?;
        let primary = b.scope_indexed(f.program, 0, ProgramInfo::read)?;
        let secondary = (acmod == 0)
            .then(|| b.scope_indexed(f.program, 1, ProgramInfo::read))
            .transpose()?;
        b.bit(f.copyrightb)?;
        b.bit(f.origbs)?;
        if bsid == 6 {
            // Annex D replaces the two time codes by two 14-bit metadata groups.
            if b.bit(f.xbsi1e)? {
                b.u8_bits(f.dmixmod.when(AudioCodingMode::stereo_downmix(acmod)), 2)?;
                b.u8_bits(f.ltrtcmixlev.when(centre), 3)?;
                b.u8_bits(f.ltrtsurmixlev.when(surround), 3)?;
                b.u8_bits(f.lorocmixlev.when(centre), 3)?;
                b.u8_bits(f.lorosurmixlev.when(surround), 3)?;
            }
            if b.bit(f.xbsi2e)? {
                b.u8_bits(f.dsurexmod.when(AudioCodingMode::stereo_surround(acmod)), 2)?;
                b.u8_bits(f.dheadphonmod.when(stereo), 2)?;
                b.bit(f.adconvtyp)?;
                b.u8_bits(f.xbsi2, 8)?;
                b.bit(f.encinfo)?;
            }
        } else {
            if b.bit(f.timecod1e)? {
                b.u16_bits(f.timecod1, 14)?;
            }
            if b.bit(f.timecod2e)? {
                b.u16_bits(f.timecod2, 14)?;
            }
        }
        if b.bit(f.addbsie)? {
            let last = b.u8_bits(f.addbsil, 6)?;
            for idx in 0..=last {
                b.scope_indexed(f.addbsi, u32::from(idx), |b| b.u8_bits(f.octet, 8))?;
            }
        }
        Ok(Self {
            acmod,
            cmixlev,
            surmixlev,
            dsurmod,
            lfeon,
            primary,
            secondary,
        })
    }
}
