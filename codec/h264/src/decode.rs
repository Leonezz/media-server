//! AVC frame picture decoding (ITU-T H.264, clauses 7–9).
//!
//! The decoder consumes complete, explicitly identified access units, each
//! with its own parameter-set snapshot. It does not own a demuxer or clock.

mod deblock;
mod entropy;
mod groups;
mod inspect;
mod inter;
mod intra;
mod model;
mod neighbours;
mod order;
mod probe;
mod reconstruction;
mod reference;
mod residual;
mod slice_data;
#[cfg(test)]
mod tests;
mod transform;

pub use model::*;
pub use probe::*;

use std::borrow::Borrow;

use thiserror::Error;
use wire_codec::{BitCursor, WireCodecError, ebsp::invalid_escape, inspect::OwnedRbspBitReader};

use self::{
    entropy::Syntax,
    inspect::Selection,
    order::{Limits, Output},
    reconstruction::Reconstruction,
    reference::Store,
    slice_data::SliceData,
};
use crate::{
    errors::H264CodecError,
    nalu_header::NaluHeader,
    picture::{PictureSlices, PictureTracker},
    pps::Pps,
    slice::{SliceHeader, SliceType},
    sps::Sps,
};

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("AVC picture header")]
    Header(#[from] H264CodecError),
    #[error("AVC slice data")]
    Wire(#[from] WireCodecError),
    #[error("invalid AVC {0}")]
    Invalid(&'static str),
    #[error("unsupported AVC {0}")]
    Unsupported(&'static str),
    #[error("AVC {0} budget exceeded")]
    Limit(&'static str),
    #[error("AVC reference unavailable in L{list} at index {index}")]
    MissingReference { list: usize, index: u8 },
    #[error("multiple AVC pictures in one access unit")]
    MultiplePictures,
    #[error("AVC picture decode cancelled")]
    Cancelled,
    #[error("AVC complementary field, slice {slice}")]
    ComplementaryField {
        slice: u32,
        #[source]
        source: Box<DecodeError>,
    },
    #[error("AVC slice {slice}, macroblock {address}")]
    Macroblock {
        slice: u32,
        address: usize,
        #[source]
        source: Box<DecodeError>,
    },
}

impl DecodeError {
    /// The codec failure without its slice or macroblock location.
    pub fn root_cause(&self) -> &Self {
        let mut cause = self;
        while let Self::Macroblock { source, .. } | Self::ComplementaryField { source, .. } = cause
        {
            cause = source;
        }
        cause
    }

    /// Tool and parameter incompatibilities are known before reconstruction.
    /// Missing or damaged headers retain their input diagnostics.
    pub fn is_unsupported(&self) -> bool {
        matches!(
            self.root_cause(),
            Self::Unsupported(_) | Self::Header(H264CodecError::IncompatiblePps { .. })
        )
    }

    /// The index in the submitted slice list, including both fields of a pair.
    pub fn slice_index(&self) -> Option<u32> {
        match self {
            Self::Macroblock { slice, .. } | Self::ComplementaryField { slice, .. } => Some(*slice),
            _ => None,
        }
    }

    // A complementary field may come from another physical access unit.
    // Macroblock failures already carry the global slice index.
    fn in_field(self, index: usize, split: Option<usize>) -> Self {
        if split.is_none_or(|first| index < first)
            || self.slice_index().is_some()
            || matches!(self, Self::Cancelled)
        {
            return self;
        }
        Self::ComplementaryField {
            slice: index as u32,
            source: Box::new(self),
        }
    }
}

/// The adapter can reject an oversized access unit while collecting its
/// slices, before constructing per-slice parameter snapshots.
pub const MAX_SLICES: usize = 16_384;

const MAX_ACCESS_UNIT_BYTES: usize = 64 << 20;

type Result<T> = std::result::Result<T, DecodeError>;

/// One coded video sequence. Cloning a cursor shares immutable reference
/// planes, never a partially reconstructed macroblock.
#[derive(Clone, Default)]
pub struct Decoder {
    tracker: PictureTracker,
    stores: [Store; 3],
    output: Output,
}

struct Header<'a> {
    syntax: SliceHeader,
    pps: &'a Pps,
    sps: &'a Sps,
}

fn header<'a>(c: &mut impl BitCursor, input: Slice<'a>) -> Result<Header<'a>> {
    let raw = input
        .nal
        .first()
        .copied()
        .ok_or(DecodeError::Invalid("empty slice NAL"))?;
    let nal = c.scope(Syntax::F.nal_header, |c| NaluHeader::read_fields(c, raw))?;
    let (syntax, sps) = c.scope(Syntax::F.slice_header, |c| {
        SliceHeader::read(c, nal, Some(input.parameters))
    })?;
    resolve(input, syntax, sps)
}

fn resolve<'a>(input: Slice<'a>, syntax: SliceHeader, sps: &'a Sps) -> Result<Header<'a>> {
    let (pps, _) = input
        .parameters
        .picture_parameters(syntax.pic_parameter_set_id)?;
    if syntax.field_pic_flag == Some(true) && syntax.marking.paired().is_none() {
        return Err(DecodeError::Unsupported(
            "unpaired or long-term field marking",
        ));
    }
    if syntax.redundant_pic_cnt != 0 {
        return Err(DecodeError::Unsupported("redundant slice"));
    }
    if !matches!(
        syntax.slice_type,
        SliceType::I | SliceType::P | SliceType::B
    ) {
        return Err(DecodeError::Unsupported("switching slice"));
    }
    Ok(Header { syntax, pps, sps })
}

impl<'a> Slice<'a> {
    fn checked_header(self) -> Result<Header<'a>> {
        let (syntax, sps) = self.parameters.parse_slice(self.nal)?;
        let header = resolve(self, syntax, sps)?;
        Geometry::from_sps(sps)?;
        Ok(header)
    }

    /// Check the tools and picture format selected by this slice without
    /// allocating a picture, consuming entropy data or changing the DPB.
    /// Return the independently coded field, if one must be paired.
    pub fn check_configuration(self) -> Result<Option<crate::picture::Parity>> {
        let syntax = self.checked_header()?.syntax;
        Ok(syntax.bottom_field_flag.map(|bottom| {
            if bottom {
                crate::picture::Parity::Bottom
            } else {
                crate::picture::Parity::Top
            }
        }))
    }
}

enum PictureLayout {
    Frame,
    SingleField,
    FieldPair { second: usize },
}

// Preflight streams owned headers, while reconstruction already has the
// parsed headers and entropy cursors. Check each slice's active SPS and
// keep separate origin and marking checks for the two fields.
fn picture_layout<'a, H: Borrow<Header<'a>>>(
    mut headers: impl Iterator<Item = Result<H>>,
) -> Result<PictureLayout> {
    let first = headers
        .next()
        .ok_or(DecodeError::Invalid("empty access unit"))??;
    let first = first.borrow();
    let mut group = PictureSlices::try_new(&first.syntax, first.sps)?;
    for (i, next) in headers.by_ref().enumerate() {
        let next = next?;
        let second = next.borrow();
        if group.try_add(&second.syntax, second.sps)? {
            continue;
        }
        if !group.check_complement(&second.syntax, second.sps)? {
            return Err(DecodeError::MultiplePictures);
        }
        let mut group = PictureSlices::try_new(&second.syntax, second.sps)?;
        for rest in headers {
            let rest = rest?;
            let rest = rest.borrow();
            if !group.try_add(&rest.syntax, rest.sps)? {
                return Err(DecodeError::MultiplePictures);
            }
        }
        group.finish()?;
        return Ok(PictureLayout::FieldPair { second: i + 1 });
    }
    group.finish()?;
    Ok(if first.syntax.field_pic_flag == Some(true) {
        PictureLayout::SingleField
    } else {
        PictureLayout::Frame
    })
}

fn bounded_slices<'a>(
    slices: impl ExactSizeIterator<Item = Slice<'a>>,
) -> Result<impl ExactSizeIterator<Item = Result<Slice<'a>>>> {
    if slices.len() > MAX_SLICES {
        return Err(DecodeError::Limit("slice count"));
    }
    let mut bytes_left = MAX_ACCESS_UNIT_BYTES;
    Ok(slices.map(move |slice| {
        bytes_left = bytes_left
            .checked_sub(slice.nal.len())
            .ok_or(DecodeError::Limit("access unit bytes"))?;
        Ok(slice)
    }))
}

/// Check one decoder submission without decoding entropy or touching the DPB.
/// A valid field without its complement returns `Ok(false)`. Malformed headers,
/// mixed pictures, unsupported tools and resource limits keep their own errors.
pub fn check_picture_configuration<'a>(
    slices: impl ExactSizeIterator<Item = Slice<'a>>,
) -> Result<bool> {
    let layout = picture_layout(bounded_slices(slices)?.map(|slice| slice?.checked_header()))?;
    Ok(!matches!(layout, PictureLayout::SingleField))
}

fn check_cancelled(cancel: &mut dyn FnMut() -> bool) -> Result<()> {
    if cancel() {
        Err(DecodeError::Cancelled)
    } else {
        Ok(())
    }
}

impl Decoder {
    /// Consume one frame or complementary field pair in decoding order. Pixels are returned
    /// immediately under the input identity, even when display is delayed.
    /// Use ready and drain() when presentation order is required.
    pub fn decode(
        &mut self,
        id: u32,
        slices: &[Slice<'_>],
        capture: Capture,
        mut cancel: impl FnMut() -> bool,
    ) -> Result<DecodedPicture> {
        self.transaction(id, slices, capture, &mut cancel, None)
    }

    /// Finish this stream. Release every buffered display identity once,
    /// then forget reference pictures and POC state.
    pub fn drain(&mut self) -> Vec<u32> {
        let ready = self.output.drain();
        *self = Self::default();
        ready
    }

    fn transaction<'a>(
        &mut self,
        id: u32,
        slices: &[Slice<'a>],
        capture: Capture,
        cancel: &mut dyn FnMut() -> bool,
        inspect: Option<Selection<'a, '_, '_>>,
    ) -> Result<DecodedPicture> {
        let mut candidate = self.clone();
        match candidate.picture(id, slices, capture, cancel, inspect) {
            Ok(frame) => {
                *self = candidate;
                Ok(frame)
            }
            Err(error) => {
                // Cancellation can retry the same input. Damage invalidates the
                // dependency chain, so the next picture must be an IDR.
                if !matches!(error, DecodeError::Cancelled) {
                    *self = Self::default();
                }
                Err(error)
            }
        }
    }

    fn picture<'a>(
        &mut self,
        id: u32,
        slices: &[Slice<'a>],
        capture: Capture,
        cancel: &mut dyn FnMut() -> bool,
        mut inspect: Option<Selection<'a, '_, '_>>,
    ) -> Result<DecodedPicture> {
        use DecodeError::Invalid;
        check_cancelled(cancel)?;
        let inputs = bounded_slices(slices.iter().copied())?;
        let mut headers = Vec::with_capacity(inputs.len());
        for (i, slice) in inputs.enumerate() {
            if i != 0 && i.is_multiple_of(64) {
                check_cancelled(cancel)?;
            }
            let slice = slice?;
            let mut plain = OwnedRbspBitReader::new(slice.nal);
            let parsed = if let Some(selected) = inspect.as_mut().filter(|s| s.index == i) {
                selected
                    .header
                    .take()
                    .ok_or(Invalid("duplicate selected slice"))??
            } else {
                header(&mut plain, slice)?
            };
            headers.push((parsed, plain));
        }

        let split = match picture_layout(headers.iter().map(|(h, _)| Ok(h)))? {
            PictureLayout::Frame => None,
            PictureLayout::SingleField => return Err(Invalid("missing complementary field")),
            PictureLayout::FieldPair { second } => Some(second),
        };
        let first = &headers[0].0;
        let geometry = Geometry::from_sps(first.sps)?;
        let video_signal = first.sps.video_signal();
        let separate = first.sps.separate_colour_planes();
        let units = geometry.count() >> usize::from(geometry.mbaff && split.is_none());
        if slices.len() > units * if separate { 3 } else { 1 } {
            return Err(Invalid("slice count exceeds map units"));
        }
        let limits = Limits::new(first.sps, geometry.count())?;
        let mut groups = groups::Groups::for_picture(first, geometry)?;
        let discard = first.syntax.no_output_of_prior_pics_flag.unwrap_or(false);
        if first.syntax.idr_pic_id.is_some() {
            self.stores = Default::default();
        } else if self.stores[0].by_id(id).is_some() {
            return Err(Invalid("duplicate reference identity"));
        }
        let mut ready = Vec::new();
        let picture = self.tracker.push_with_gaps(
            id,
            headers.iter().map(|(h, _)| Ok((h.syntax.clone(), h.sps))),
            |tracker| self.output.bump(tracker, &limits, &mut ready),
        )?;
        let mut infos = Vec::with_capacity(slices.len());
        let mut field = picture.slices[0].field();
        let mut image = Reconstruction::new(geometry, separate, field.is_some(), capture, cancel)?;

        for (index, (h, mut plain)) in headers.into_iter().enumerate() {
            check_cancelled(cancel)?;
            if Geometry::from_sps(h.sps)? != geometry {
                return Err(Invalid("slice geometry changed within a picture"));
            }
            if split == Some(index) {
                image.complete_first_field(
                    &mut self.stores,
                    id,
                    &picture,
                    &infos,
                    field.ok_or(Invalid("missing first field parity"))?,
                    cancel,
                )?;
                field = picture.slices[index].field();
                groups = groups::Groups::for_picture(&h, geometry)?;
            } else {
                groups.check(&h)?;
            }
            let plane = usize::from(h.syntax.colour_plane_id.unwrap_or(0));
            let process = &mut image.processes[plane];
            let mut data = SliceData {
                nal: slices[index].nal,
                header: &h.syntax,
                groups: &groups,
                pps: h.pps,
                sps: h.sps,
                index: index as u32,
                picture: &picture,
                store: &self.stores[plane],
                pixels: &mut process.pixels,
                blocks: &mut process.blocks,
                probe: process.probe.as_mut(),
                cancel,
            };
            let info = if let Some(selected) = inspect.as_mut().filter(|s| s.index == index) {
                data.read(selected.cursor)
            } else {
                data.read(&mut plain)
            }
            .map_err(|e| e.in_field(index, split))?;
            let body = &slices[index].nal[1..];
            if let Some(pos) = invalid_escape(body)
                && !(info.cabac && pos + 1 == body.len() && body[pos] == 3)
            {
                return Err(Invalid("emulation prevention sequence").in_field(index, split));
            }
            infos.push(info);
        }
        for process in &mut image.processes {
            process.filter(&picture, &infos, field, cancel)?;
        }
        let image = image.finish(&mut self.stores, &self.tracker, id, &picture, capture)?;
        let (ready, discarded) =
            self.output
                .push(id, &picture, &self.tracker, limits, discard, ready)?;
        check_cancelled(cancel)?;
        Ok(DecodedPicture {
            id,
            picture,
            ready,
            discarded,
            pixels: image.pixels,
            video_signal,
            slices: infos,
            field_chroma: image.field_chroma,
            observations: image.observations,
        })
    }
}
