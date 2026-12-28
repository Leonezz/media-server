//! RFC 9639 §9.2.7. Partitions share one flat residual vector. Escape
//! width zero represents a run of zeroes with no sample bits on the wire.
use crate::{
    FlacError, ResidualMethod, SampleField,
    samples::{SampleSink, capture},
};
use wire_codec::{BitCursor, WireSchema};

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::RFC9639, syntax = "9.2.7")]
pub struct Partition {
    /// The Rice parameter or the all-ones escape selected by the method.
    parameter: u8,
    /// Signed sample width following an escape, including width zero.
    raw_width: Option<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResidualCoding {
    Rice(u8),
    Raw(u8),
}

impl ResidualMethod {
    fn parameter_bits(self) -> u32 {
        match self {
            Self::Rice4 => 4,
            Self::Rice5 => 5,
        }
    }
}

impl Partition {
    pub const fn coding(self) -> ResidualCoding {
        match self.raw_width {
            Some(width) => ResidualCoding::Raw(width),
            None => ResidualCoding::Rice(self.parameter),
        }
    }
    fn read(
        b: &mut impl BitCursor,
        method: ResidualMethod,
        count: u16,
        recorder: &mut impl SampleSink,
    ) -> Result<Self, FlacError> {
        let width = method.parameter_bits();
        let parameter = b.u8_bits(Self::F.parameter, width)?;
        let escape = (1 << width) - 1;
        let raw_width = (parameter == escape)
            .then(|| {
                capture(
                    b,
                    recorder,
                    count,
                    |b| b.u8_bits(Self::F.raw_width, 5),
                    |width| (*width == 0).then_some(SampleField::Residual(ResidualCoding::Raw(0))),
                )
            })
            .transpose()?;
        Ok(Self {
            parameter,
            raw_width,
        })
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::RFC9639, syntax = "9.2.7")]
#[wire_transient(partition_order, doc = "Log2 of the number of coded partitions.")]
#[wire_scope(sample, local, doc = "Residual indexed by sample within the subframe.")]
pub struct Residual {
    #[wire(values = ResidualMethod, doc = "Partitioned Rice method and parameter width.")]
    method: ResidualMethod,
    /// Per-partition coding information, including escape widths.
    partitions: Vec<Partition>,
    /// Signed errors in sample order, excluding the predictor warm-up.
    values: Vec<i32>,
}

impl Residual {
    pub const fn method(&self) -> ResidualMethod {
        self.method
    }
    pub fn partitions(&self) -> &[Partition] {
        &self.partitions
    }
    pub fn values(&self) -> &[i32] {
        &self.values
    }
    pub(crate) fn read(
        b: &mut impl BitCursor,
        block: u16,
        order: u8,
        recorder: impl SampleSink,
    ) -> Result<Self, FlacError> {
        let f = Self::F;
        let method = b.try_map_bits(f.method, 2, |v| ResidualMethod::try_from(v as u8))?;
        let count = b.try_map_bits(f.partition_order, 4, |exponent| {
            let count = 1u16 << exponent;
            if !block.is_multiple_of(count) || block / count <= u16::from(order) {
                return Err(FlacError::PartitionOrder {
                    block,
                    order,
                    exponent: exponent as u8,
                });
            }
            Ok(count)
        })?;
        // Reserve only for headers and non-empty codes that can fit.
        // A zero-width escape can expand beyond this estimate, but only
        // after reading its width. The validated block bounds that growth.
        let size = block / count;
        let width = method.parameter_bits() as usize;
        let headers = usize::from(count) * width;
        let available = b.available_bits_up_to(headers + usize::from(block - u16::from(order)));
        let mut columns = (
            Vec::with_capacity(available.min(headers) / width),
            (
                Vec::with_capacity(available.saturating_sub(headers)),
                recorder,
            ),
        );
        b.table_rows(
            f.partitions,
            0..u32::from(count),
            &mut columns,
            |b, index, (partitions, samples)| {
                let part = index as u16;
                let start = (part * size).max(u16::from(order));
                let end = (part + 1) * size;
                let partition = Partition::read(b, method, end - start, &mut samples.1)?;
                let coding = partition.coding();
                if coding == ResidualCoding::Raw(0) {
                    samples
                        .0
                        .extend(std::iter::repeat_n(0, usize::from(end - start)));
                } else {
                    b.table_rows(
                        f.sample,
                        u32::from(start)..u32::from(end),
                        samples,
                        |b, _, (values, recorder)| {
                            let value = capture(
                                b,
                                recorder,
                                1,
                                |b| match coding {
                                    ResidualCoding::Raw(width) => {
                                        Ok(b.signed_bits(f.values, width.into())? as i32)
                                    }
                                    ResidualCoding::Rice(k) => b.signed_rice(f.values, k),
                                },
                                |_| Some(SampleField::Residual(coding)),
                            )?;
                            if value == i32::MIN {
                                return Err(b.field_error(f.values, FlacError::ResidualLimit));
                            }
                            values.push(value);
                            Ok(())
                        },
                    )?;
                }
                partitions.push(partition);
                Ok::<_, FlacError>(())
            },
        )?;
        let (partitions, (values, _)) = columns;
        Ok(Self {
            method,
            partitions,
            values,
        })
    }
}
