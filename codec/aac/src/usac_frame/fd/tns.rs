//! USAC temporal noise shaping is signalled either once per pair or
//! separately for each stream. Filter lengths consume bands from the top.
use wire_codec::{BitCursor, WireSchema};

use super::{
    AACCodecError, AACCodecResult,
    window::{BandTable, IcsInfo, SHORT_WINDOWS},
};

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 33", semantics = "7.8.3")]
pub struct TnsData {
    /// Filters per transform window, independent of scalefactor grouping.
    #[wire(rename = "window")]
    pub windows: Vec<TnsWindow>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 33", semantics = "Table 135")]
#[wire_transient(n_filt, doc = "Number of filters in the window.")]
pub struct TnsWindow {
    /// A set bit selects four bits per coefficient before compression.
    /// Omitted for an empty filter list.
    pub coef_res: Option<bool>,
    /// Filters in descending frequency order.
    #[wire(rename = "filter")]
    pub filters: Vec<TnsFilter>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 33", semantics = "Table 135")]
#[wire_transient(order, doc = "Number of reflection coefficients.")]
pub struct TnsFilter {
    /// Width in scalefactor bands.
    #[wire(reference(spec = media_standards::ISO_23003_7_2022, clause = "4.3.4.2.5", role = constraint))]
    pub length: u8,
    /// Zero-order filters only move the band boundary.
    #[wire(skip)]
    pub coefficients: Option<TnsCoefficients>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 33", semantics = "7.8.3")]
#[wire_scope(tap, doc = "One reflection coefficient.")]
pub struct TnsCoefficients {
    /// Filter from high frequencies to low if set.
    pub direction: bool,
    /// Reduce the code width by one bit.
    pub coef_compress: bool,
    /// Quantized coefficient indices before inverse quantization.
    pub coef: Vec<u8>,
}

impl TnsData {
    pub(super) fn read(
        b: &mut impl BitCursor,
        table: BandTable,
        info: IcsInfo,
    ) -> AACCodecResult<Self> {
        let short = info.is_short();
        let count = if short { SHORT_WINDOWS } else { 1 };
        let bands = table.count(short);
        let mut windows = Vec::with_capacity(count.into());
        for index in 0..count {
            windows.push(b.scope_indexed(Self::F.windows, index.into(), |b| {
                TnsWindow::read(b, short, bands)
            })?);
        }
        Ok(Self { windows })
    }
}

impl TnsWindow {
    fn read(b: &mut impl BitCursor, short: bool, mut remaining: u8) -> AACCodecResult<Self> {
        let f = &Self::F;
        let count = b.u8_bits(f.n_filt, if short { 1 } else { 2 })?;
        let mut filters = Vec::with_capacity(count.into());
        if count == 0 {
            return Ok(Self {
                coef_res: None,
                filters,
            });
        }
        let coef_res = b.bit(f.coef_res)?;
        let resolution = if coef_res { 4 } else { 3 };
        for index in 0..count {
            let filter = b.scope_indexed(f.filters, index.into(), |b| {
                TnsFilter::read(b, short, remaining, resolution)
            })?;
            remaining -= filter.length;
            filters.push(filter);
        }
        Ok(Self {
            coef_res: Some(coef_res),
            filters,
        })
    }
}

impl TnsFilter {
    fn read(
        b: &mut impl BitCursor,
        short: bool,
        remaining: u8,
        resolution: u32,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let length = b.try_map_bits(f.length, if short { 4 } else { 6 }, |v| {
            if v > u64::from(remaining) {
                return Err(AACCodecError::InvalidSyntax(
                    "USAC TNS filter exceeds remaining bands",
                ));
            }
            Ok(v as u8)
        })?;
        // Table 135 allows the entire code space here (7 or 15).
        let order = b.u8_bits(f.order, if short { 3 } else { 4 })?;
        let coefficients = (order != 0)
            .then(|| TnsCoefficients::read(b, order, resolution))
            .transpose()?;
        Ok(Self {
            length,
            coefficients,
        })
    }
}

impl TnsCoefficients {
    fn read(b: &mut impl BitCursor, order: u8, resolution: u32) -> AACCodecResult<Self> {
        let f = &Self::F;
        let direction = b.bit(f.direction)?;
        let coef_compress = b.bit(f.coef_compress)?;
        let width = resolution - u32::from(coef_compress);
        let mut coef = Vec::with_capacity(order.into());
        for index in 0..order {
            coef.push(b.scope_indexed(f.tap, index.into(), |b| b.u8_bits(f.coef, width))?);
        }
        Ok(Self {
            direction,
            coef_compress,
            coef,
        })
    }
}
