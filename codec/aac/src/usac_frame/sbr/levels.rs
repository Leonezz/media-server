//! Transmitted eSBR levels, before time prediction and coupled-channel
//! reconstruction. A complete syntax tree does not require PCM history.
use super::{
    AACCodecError, AACCodecResult, PvcEnvelope, SbrContext, SbrFrequencies, SbrGrid, SbrInfo,
    SbrTiming, Usac,
};
use crate::sbr::{
    BandCoding, DifferentialCoding, EnvelopeGrid, Harmonics, SbrScaleFactors, ScaleKind,
    scale_order,
};
use wire_codec::{BitCursor, InspectLabel, MsbBitCursor, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "aac.usac.bs_inter_temp_shape_mode", spec = media_standards::ISO_23003_3_2020, clause = "Table 121")]
#[repr(u8)]
pub enum InterTesMode {
    Gamma0 = 0,
    Gamma1 = 1,
    Gamma2 = 2,
    Gamma4 = 3,
}

impl InterTesMode {
    /// ISO/IEC 23003-3:2020, Table 121. Code 3 selects a gain factor of 4.
    pub const fn gamma(self) -> u8 {
        match self {
            Self::Gamma0 => 0,
            Self::Gamma1 => 1,
            Self::Gamma2 => 2,
            Self::Gamma4 => 4,
        }
    }
}

impl From<InterTesMode> for u8 {
    fn from(mode: InterTesMode) -> Self {
        mode as u8
    }
}

impl TryFrom<u8> for InterTesMode {
    type Error = AACCodecError;
    fn try_from(code: u8) -> AACCodecResult<Self> {
        match code {
            0 => Ok(Self::Gamma0),
            1 => Ok(Self::Gamma1),
            2 => Ok(Self::Gamma2),
            3 => Ok(Self::Gamma4),
            _ => Err(AACCodecError::InvalidSyntax("invalid inter-TES mode")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_23003_3_2020,syntax="Table 51",semantics="7.6.2")]
#[wire_transient(bs_temp_shape, doc = "An inter-TES mode follows this envelope.")]
pub struct SbrEnvelope {
    #[wire(skip)]
    pub levels: SbrScaleFactors,
    /// Temporal shaping mode, including explicitly coded gamma zero.
    #[wire(values=InterTesMode)]
    pub bs_inter_temp_shape_mode: Option<InterTesMode>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvelopeData {
    Bands(Vec<SbrEnvelope>),
    Pvc(PvcEnvelope),
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_23003_3_2020, syntax="Table 53",semantics="6.2.12.2")]
#[wire_transient(
    bs_sinusoidal_position_flag,
    doc = "An explicit PVC sinusoid start follows."
)]
pub struct SbrSinusoids {
    #[wire(skip)]
    pub harmonics: Harmonics,
    /// Transmitted start slot. Code 31 signals no new sinusoid.
    #[wire(unit="slots",reference(spec=media_standards::ISO_23003_7_2022,clause="4.3.7.2.10",role=constraint))]
    pub bs_sinusoidal_position: Option<u8>,
}

impl SbrSinusoids {
    fn read(b: &mut impl BitCursor, grid: &SbrGrid, count: usize) -> AACCodecResult<Option<Self>> {
        let Some(harmonics) = Harmonics::read(b, &mut Usac, count)? else {
            return Ok(None);
        };
        const NO_START: u8 = 31;
        let f = &Self::F;
        let bs_sinusoidal_position = if let SbrGrid::Pvc(pvc) = grid
            && b.bit(f.bs_sinusoidal_position_flag)?
        {
            let pos = b.u8_bits(f.bs_sinusoidal_position, 5)?;
            if pos != NO_START && (pos > pvc.end() || pvc.start.is_some_and(|start| pos < start)) {
                return Err(b.field_error(
                    f.bs_sinusoidal_position,
                    AACCodecError::InvalidSyntax("sinusoid start outside PVC frame"),
                ));
            }
            Some(pos)
        } else {
            None
        };
        Ok(Some(Self {
            harmonics,
            bs_sinusoidal_position,
        }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_23003_3_2020, syntax="Table 48",reference(spec=media_standards::ISO_23003_3_2020,clause="Table 49",role=syntax),semantics="7.5.1.2")]
#[wire_scope(
    pvc_envelope,
    syntax = "Table 54",
    doc = "Predictive vector coding of a single channel."
)]
#[wire_scope(
    envelope,
    syntax = "Table 51",
    doc = "Scalefactors and shaping in one time interval."
)]
#[wire_scope(
    floor,
    rename = "noise",
    syntax = "Table 55",
    reference(spec=media_standards::ISO_14496_3_2019,clause="Table 4.78",role=syntax),
    doc = "Noise scalefactors in one time interval."
)]
pub struct SbrPayload {
    /// Ordinary envelopes or a single PVC vector per channel.
    #[wire(rename = "sbr_envelope")]
    pub envelopes: Vec<EnvelopeData>,
    /// Noise floors in channel order, including the PVC branch.
    #[wire(rename = "sbr_noise")]
    pub noise: Vec<Vec<SbrScaleFactors>>,
    /// Each channel signals its own presence flag, including a coupled pair.
    #[wire(rename = "sbr_sinusoidal_coding")]
    pub sinusoids: Vec<Option<SbrSinusoids>>,
}

fn read_levels(
    b: &mut impl MsbBitCursor,
    coding: BandCoding,
    time: bool,
    count: usize,
) -> AACCodecResult<SbrScaleFactors> {
    let f = &SbrScaleFactors::F;
    let start = if time {
        None
    } else {
        Some(b.scope_indexed(f.band, 0, |b| coding.read_start(b, &mut Usac))?)
    };
    let book = coding.book(time);
    let first = usize::from(start.is_some());
    let mut bs_codeword = Vec::with_capacity(count - first);
    for k in first..count {
        bs_codeword.push(b.scope_indexed(f.band, k as u32, |b| {
            let (delta, width) = book.peek_centered(b)?;
            b.bits(f.bs_codeword, width)?;
            SbrScaleFactors::record_delta(b, delta);
            Ok::<_, AACCodecError>(delta)
        })?);
    }
    Ok(SbrScaleFactors { start, bs_codeword })
}

impl SbrPayload {
    fn read_envelopes(
        b: &mut impl MsbBitCursor,
        grid: &EnvelopeGrid,
        flags: &DifferentialCoding,
        frequencies: &SbrFrequencies,
        coding: BandCoding,
        inter_tes: bool,
    ) -> AACCodecResult<EnvelopeData> {
        let mut rows = Vec::with_capacity(flags.envelope().len());
        for (i, &time) in flags.envelope().iter().enumerate() {
            let count = frequencies.grid(grid.high_resolution()[i]).len() - 1;
            rows.push(b.scope_indexed(Self::F.envelope, i as u32, |b| {
                let levels = read_levels(b, coding, time, count)?;
                let f = &SbrEnvelope::F;
                let bs_inter_temp_shape_mode = if inter_tes && b.bit(f.bs_temp_shape)? {
                    Some(b.try_map_bits(f.bs_inter_temp_shape_mode, 2, |v| {
                        InterTesMode::try_from(v as u8)
                    })?)
                } else {
                    None
                };
                Ok::<_, AACCodecError>(SbrEnvelope {
                    levels,
                    bs_inter_temp_shape_mode,
                })
            })?);
        }
        Ok(EnvelopeData::Bands(rows))
    }

    pub(super) fn read(
        b: &mut impl MsbBitCursor,
        context: SbrContext<'_>,
        info: SbrInfo,
        timing: &SbrTiming,
        frequencies: &SbrFrequencies,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let count = timing.coding.len();
        let coupled = timing.grids.len() < count;
        let grid = |ch| &timing.grids[if coupled { 0 } else { ch }];
        let mut envelopes = Vec::with_capacity(count);
        let mut noise = Vec::with_capacity(count);
        for (ch, kind) in scale_order(count, coupled) {
            let balance = coupled && ch != 0;
            let flags = &timing.coding[ch];
            let index = ch as u32;
            match kind {
                ScaleKind::Envelope => envelopes.push(match grid(ch) {
                    SbrGrid::Pvc(_) => b.scope_indexed(f.pvc_envelope, index, |b| {
                        PvcEnvelope::read(b, context.independent, context.previous)
                            .map(EnvelopeData::Pvc)
                    })?,
                    SbrGrid::Envelope(grid) => b.scope_indexed(f.envelopes, index, |b| {
                        let coarse = grid.coarse_amplitude(info.bs_amp_res);
                        Self::read_envelopes(
                            b,
                            grid,
                            flags,
                            frequencies,
                            BandCoding::new(kind, balance, coarse),
                            context.slot.config().bs_inter_tes,
                        )
                    })?,
                }),
                ScaleKind::Noise => noise.push(b.scope_indexed(f.noise, index, |b| {
                    let coding = BandCoding::new(kind, balance, true);
                    let bands = frequencies.noise_borders().len() - 1;
                    let mut floors = Vec::with_capacity(flags.noise().len());
                    for (i, &time) in flags.noise().iter().enumerate() {
                        floors.push(b.scope_indexed(f.floor, i as u32, |b| {
                            read_levels(b, coding, time, bands)
                        })?);
                    }
                    Ok::<_, AACCodecError>(floors)
                })?),
            }
        }
        let mut sinusoids = Vec::with_capacity(count);
        let high = frequencies.grid(true).len() - 1;
        for ch in 0..count {
            sinusoids.push(b.scope_indexed(f.sinusoids, ch as u32, |b| {
                SbrSinusoids::read(b, grid(ch), high)
            })?);
        }
        Ok(Self {
            envelopes,
            noise,
            sinusoids,
        })
    }
}
