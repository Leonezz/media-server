//! One externally delimited coded frame per call. Decode order and
//! presentation timestamps belong to the caller.
use std::{fmt, sync::Arc};

use bytes::Bytes;
use wire_codec::WireDecode;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::{
    Plane, ResidualSlice,
    grid::{Address, Image},
    motion::Predictors,
    picture::{Active, Parameters, Picture, Sample},
    references::References,
};
use crate::{
    VideoError, VideoResult,
    h262::{Headers, PictureCoding, Sequence, SequenceDisplay, codes::PictureType},
};

/// One picture's coding flags and display-order reference. Low-delay
/// field pairs may carry distinct references (§6.3.9, Note 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureInfo {
    pub temporal_reference: u16,
    pub kind: PictureType,
    pub coding: PictureCoding,
}

impl From<&Picture<'_>> for PictureInfo {
    fn from(pic: &Picture<'_>) -> Self {
        Self {
            temporal_reference: pic.header.temporal_reference,
            kind: pic.header.picture_coding_type,
            coding: *pic.context.coding,
        }
    }
}

/// Cloning a frame shares its immutable coded grids. Padding is never
/// exposed as part of the visible rectangle.
#[derive(Clone)]
pub struct DecodedFrame {
    params: Arc<Parameters>,
    first: PictureInfo,
    second: Option<PictureInfo>,
    image: Arc<Image>,
}

impl DecodedFrame {
    pub fn sequence(&self) -> Sequence<'_> {
        self.params.sequence()
    }
    pub fn display(&self) -> Option<&SequenceDisplay> {
        self.params.display.as_ref()
    }
    pub fn first_picture(&self) -> PictureInfo {
        self.first
    }
    pub fn second_field(&self) -> Option<PictureInfo> {
        self.second
    }
    pub fn visible_rows(&self, plane: Plane) -> impl ExactSizeIterator<Item = &[u8]> {
        self.image.visible_rows(plane)
    }
}

impl fmt::Debug for DecodedFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodedFrame")
            .field("dimensions", &self.sequence().dimensions())
            .field("first", &self.first)
            .field("second", &self.second)
            .finish_non_exhaustive()
    }
}

/// Holds the last successfully activated sequence and matrices. A fresh
/// decoder requires an in-band sequence header with its H.262 extension.
#[derive(Default)]
pub struct Decoder {
    active: Option<Active>,
}

impl fmt::Debug for Decoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Decoder")
            .field(
                "dimensions",
                &self
                    .active
                    .as_ref()
                    .map(|a| a.params.sequence().dimensions()),
            )
            .finish_non_exhaustive()
    }
}

impl Decoder {
    /// Initialise from the sequence portion of an elementary stream.
    /// Group, picture and slice units are not configuration data.
    pub fn from_config(raw: Bytes) -> VideoResult<Self> {
        let headers = Headers::decode_exact(raw)?;
        Ok(Self {
            active: Some(Active::from_headers(&headers)?),
        })
    }

    /// Reconstruct one I/P/B frame or complementary field pair. Only the
    /// complete frame commits state, including a possible sequence end.
    pub fn decode(
        &mut self,
        raw: Bytes,
        mut cancelled: impl FnMut() -> bool,
    ) -> VideoResult<DecodedFrame> {
        check_cancelled(&mut cancelled)?;
        let headers = Headers::decode_exact(raw.clone())?;
        let mut sample = Sample::plan(&headers, self.active.as_ref())?;
        let first = &sample.first;
        check_cancelled(&mut cancelled)?;
        let mut image = sample.active.params.layout.allocate();
        let history = &sample.active.history;
        first.reconstruct(
            &raw,
            &mut image,
            history.select(first, None),
            &mut cancelled,
        )?;
        if let Some(second) = &sample.second {
            second.reconstruct(
                &raw,
                &mut image,
                history.select(second, Some(first)),
                &mut cancelled,
            )?;
        }
        check_cancelled(&mut cancelled)?;
        let frame = DecodedFrame {
            params: sample.active.params.clone(),
            first: PictureInfo::from(&sample.first),
            second: sample.second.as_ref().map(PictureInfo::from),
            image: Arc::new(image),
        };
        sample
            .active
            .history
            .advance(frame.first.kind, &frame.image);
        self.active = (!sample.ended).then_some(sample.active);
        Ok(frame)
    }
}

fn check_cancelled(cancelled: &mut impl FnMut() -> bool) -> VideoResult<()> {
    if cancelled() {
        Err(VideoError::Cancelled)
    } else {
        Ok(())
    }
}

impl Picture<'_> {
    fn reconstruct(
        &self,
        raw: &Bytes,
        image: &mut Image,
        refs: References<'_>,
        cancelled: &mut impl FnMut() -> bool,
    ) -> VideoResult<()> {
        let mut next = 0;
        let columns = usize::from(self.context.columns());
        for (i, unit) in self.slices.iter().enumerate() {
            check_cancelled(cancelled)?;
            let index = self.start + i;
            let offset = unit.range.start;
            let slice =
                ResidualSlice::decode(raw.slice(unit.range.clone()), self.context, &self.tables)
                    .ctx(VideoError::Unit, |e| {
                        frame!("mpeg_video.unit", index, offset).with_reason(e.diagnostic())
                    })?;
            let row = usize::from(slice.syntax().row());
            let mut predictors = Predictors::new(self.context.coding, self.scan);
            for (i, (mb, blocks)) in slice.macroblocks().enumerate() {
                check_cancelled(cancelled)?;
                let column = usize::from(mb.column());
                let current = row * columns + column;
                let skipped = if i == 0 {
                    0
                } else {
                    usize::from(mb.increment() - 1)
                };
                if current != next + skipped {
                    return Err(VideoError::Coverage {
                        expected: next,
                        actual: current,
                    });
                }
                for col in column - skipped..column {
                    check_cancelled(cancelled)?;
                    let at = Address {
                        scan: self.scan,
                        row,
                        column: col,
                    };
                    predictors
                        .skipped(self.header.picture_coding_type)
                        .and_then(|motion| image.predict(at, refs, motion))
                        .ctx(VideoError::Macroblock, |e| {
                            frame!("mpeg_video.prediction", row, column = col)
                                .with_reason(e.diagnostic())
                        })?;
                }
                let address = Address {
                    scan: self.scan,
                    row,
                    column,
                };
                predictors
                    .coded(mb)
                    .and_then(|motion| image.predict(address, refs, motion))
                    .ctx(VideoError::Macroblock, |e| {
                        frame!("mpeg_video.prediction", row, column).with_reason(e.diagnostic())
                    })?;
                image.write(address, mb.dct_type.unwrap_or(false), blocks);
                next = current + 1;
            }
        }
        // §6.1.2.1 leaves uncovered regions unspecified. Never present
        // them as decoded zero-valued samples or retain them as references.
        if next != columns * usize::from(self.context.rows()) {
            return Err(VideoError::Missing {
                syntax: "complete picture coverage",
            });
        }
        Ok(())
    }
}
