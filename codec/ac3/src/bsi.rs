use wire_codec::{BitCursor, WireSchema};

use crate::Ac3Error;

/// Programme-dependent BSI metadata group (primary programme, plus secondary programme in 1+1 dual mono mode).
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::ETSI_TS_102_366_V141,
    syntax = "4.3.2",
    semantics = "4.4.2"
)]
#[wire_transient(compre, doc = "Compression gain word exists flag.")]
#[wire_transient(langcode, doc = "Language code exists flag.")]
#[wire_transient(
    audprodie,
    doc = "Audio production information exists flag indicating presence of mixlevel and roomtyp."
)]
pub struct ProgramInfo {
    /// Five-bit dialogue normalization code (-1 to -31 dB relative to digital full scale; raw 0 is reserved and interpreted as 31).
    #[wire(unit = "dB", note = "Raw 5-bit unsigned code; 0 is interpreted as 31.")]
    pub dialnorm: u8,
    /// Eight-bit heavy dynamic range compression gain word for RF remodulation, present when compre is set.
    pub compr: Option<u8>,
    /// Eight-bit programme language code, present when langcode is set.
    pub langcod: Option<u8>,
    /// Five-bit mixing level indicating absolute acoustic sound pressure level during final mix (80 + mixlevel dB SPL), present when audprodie is set.
    pub mixlevel: Option<u8>,
    /// Two-bit mixing room acoustics type (0 = not indicated, 1 = large room with X-curve monitor, 2 = small room with flat monitor, 3 = reserved), present when audprodie is set.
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
    doc = "Local indexed grouping scope for programme metadata (index 0 for primary, index 1 for secondary in 1+1 dual mono mode)."
)]
#[wire_transient(
    copyrightb,
    doc = "Copyright bit indicating whether the bit stream is protected by copyright."
)]
#[wire_transient(origbs, doc = "Original bit stream flag (1 = original, 0 = copy).")]
#[wire_transient(
    timecod1e,
    doc = "Time code first half exists flag, read when bsid != 6."
)]
#[wire_transient(
    timecod1,
    doc = "First 14-bit time code field (hours, minutes, and coarse seconds), present when bsid != 6 and timecod1e is set."
)]
#[wire_transient(
    timecod2e,
    doc = "Time code second half exists flag, read when bsid != 6."
)]
#[wire_transient(
    timecod2,
    doc = "Second 14-bit time code field (fine seconds, frames, and 1/64-frame fractions), present when bsid != 6 and timecod2e is set."
)]
#[wire_transient(
    xbsi1e,
    direct_only,
    doc = "Extra bit stream information 1 exists flag replacing timecod1e when bsid == 6.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    dmixmod,
    direct_only,
    doc = "Preferred stereo downmix mode (not indicated, Lt/Rt, or Lo/Ro), present when bsid == 6 and xbsi1e is set.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    ltrtcmixlev,
    direct_only,
    doc = "Lt/Rt centre downmix level code, present when bsid == 6 and xbsi1e is set.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    ltrtsurmixlev,
    direct_only,
    doc = "Lt/Rt surround downmix level code, present when bsid == 6 and xbsi1e is set.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    lorocmixlev,
    direct_only,
    doc = "Lo/Ro centre downmix level code, present when bsid == 6 and xbsi1e is set.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    lorosurmixlev,
    direct_only,
    doc = "Lo/Ro surround downmix level code, present when bsid == 6 and xbsi1e is set.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    xbsi2e,
    direct_only,
    doc = "Extra bit stream information 2 exists flag replacing timecod2e when bsid == 6.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    dsurexmod,
    direct_only,
    doc = "Dolby Surround EX encode mode indicator, present when bsid == 6 and xbsi2e is set.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    dheadphonmod,
    direct_only,
    doc = "Dolby Headphone encode mode indicator, present when bsid == 6 and xbsi2e is set.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    adconvtyp,
    direct_only,
    doc = "A/D converter type flag (0 = standard, 1 = HDCD), present when bsid == 6 and xbsi2e is set.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    xbsi2,
    direct_only,
    doc = "Eight-bit extra bit stream information reserved field, present when bsid == 6 and xbsi2e is set.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(
    encinfo,
    direct_only,
    doc = "One-bit encoder information flag, present when bsid == 6 and xbsi2e is set.",
    syntax = "Annex D.1",
    semantics = "Annex D.1"
)]
#[wire_transient(addbsie, doc = "Additional bit stream information exists flag.")]
#[wire_transient(
    addbsil,
    unit = "bytes",
    doc = "Additional bit stream information length minus one byte (1..=64 bytes follow when addbsie is set)."
)]
#[wire_scope(
    addbsi,
    doc = "Indexed byte container for additional bit stream information octets."
)]
#[wire_transient(
    octet,
    doc = "Single byte of additional bit stream information payload."
)]
pub struct BitStreamInfo {
    /// Audio coding mode specifying the full-bandwidth channel arrangement (0 = 1+1, 1 = 1/0, 2 = 2/0, 3 = 3/0, 4 = 2/1, 5 = 3/1, 6 = 2/2, 7 = 3/2).
    #[wire(table = "Table 4.3")]
    pub acmod: u8,
    /// Centre channel downmix level code, present when three front channels are active (acmod in {3, 5, 7}).
    pub cmixlev: Option<u8>,
    /// Surround channel downmix level code, present when surround channels are active (acmod >= 4).
    pub surmixlev: Option<u8>,
    /// Dolby Surround encode mode indicator, present only in 2/0 stereo mode (acmod == 2).
    pub dsurmod: Option<u8>,
    /// Low-frequency effects (LFE) channel presence flag.
    pub lfeon: bool,
    #[wire(skip)]
    pub primary: ProgramInfo,
    #[wire(skip)]
    pub secondary: Option<ProgramInfo>,
}

impl BitStreamInfo {
    pub(crate) fn read<B: BitCursor>(b: &mut B, bsid: u8) -> Result<Self, Ac3Error> {
        let f = Self::F;
        let acmod = b.u8_bits(f.acmod, 3)?;
        let cmixlev = matches!(acmod, 3 | 5 | 7)
            .then(|| b.u8_bits(f.cmixlev, 2))
            .transpose()?;
        let surmixlev = (acmod >= 4)
            .then(|| b.u8_bits(f.surmixlev, 2))
            .transpose()?;
        let dsurmod = (acmod == 2).then(|| b.u8_bits(f.dsurmod, 2)).transpose()?;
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
                b.u8_bits(f.dmixmod, 2)?;
                b.u8_bits(f.ltrtcmixlev, 3)?;
                b.u8_bits(f.ltrtsurmixlev, 3)?;
                b.u8_bits(f.lorocmixlev, 3)?;
                b.u8_bits(f.lorosurmixlev, 3)?;
            }
            if b.bit(f.xbsi2e)? {
                b.u8_bits(f.dsurexmod, 2)?;
                b.u8_bits(f.dheadphonmod, 2)?;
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
