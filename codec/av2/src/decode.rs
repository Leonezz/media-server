//! Software reconstruction of individual producers within a complete AV2 temporal unit. Output is in *coding* order, including delayed pictures. No
//! picture receives a display event merely because a byte stream ended.

#[cfg(feature = "decode")]
use std::panic::{AssertUnwindSafe, catch_unwind};

#[cfg(feature = "decode")]
use {
    crate::{
        assembly::{Av2AssemblyPosition, Av2FrameConfig, Av2TemporalAssembler},
        obu::{Av2Obu, Av2ObuHeader, Av2ObuType},
    },
    bytes::{Bytes, BytesMut},
    rav2d::{Data, PixelLayout, Rav2dError, Settings},
    wire_codec::{ByteWriter, WireEncode},
};

use crate::{
    assembly::{Av2CodedFrame, Av2TemporalUnit},
    errors::Av2CodecError,
    seq::Av2ChromaFormat,
};

const MAX_LUMA_SAMPLES: u32 = 35_651_584;
const MAX_SIDE: u32 = 16_888;

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("AV2 reconstruction requires a closed-loop key and its parameters")]
    MissingReference,
    #[error("AV2 reconstruction exceeds the picture or reference buffer limit")]
    Limit,
    #[error("unsupported AV2 reconstruction feature: {0}")]
    Unsupported(&'static str),
    #[error("invalid AV2 input")]
    Syntax(#[from] Av2CodecError),
    #[cfg(feature = "decode")]
    #[error("AV2 reconstruction failed")]
    Backend(#[from] Rav2dError),
    #[error("AV2 reconstruction did not complete")]
    BackendFailure,
    #[error("reconstructed AV2 picture disagrees with the active sequence or frame")]
    InconsistentPicture,
}

/// Check reconstruction limits without linking a pixel decoder. The caller
/// must independently establish continuity from a valid restart point.
pub fn check_unit(unit: &Av2TemporalUnit) -> Result<(), DecodeError> {
    let first = unit
        .frames()
        .first()
        .ok_or(DecodeError::InconsistentPicture)?;
    for frame in unit.frames() {
        if !first.config().same_sequence(frame.config()) {
            return Err(DecodeError::Unsupported(
                "multiple sequences within a temporal unit",
            ));
        }
        check_frame(frame)?;
    }
    Ok(())
}

fn check_frame(frame: &Av2CodedFrame) -> Result<(), DecodeError> {
    let config = frame.config();
    let seq = config.syntax();
    let s = &seq.prefix;
    if frame.header().xlayer_id() != 0 || s.max_mlayer_id != 0 {
        return Err(DecodeError::Unsupported("dependent layers"));
    }
    if frame.info().missing_reference_history() {
        return Err(DecodeError::MissingReference);
    }
    let info = frame.info();
    if info
        .tile_groups
        .iter()
        .any(|g| !g.bru_tile_active.is_empty())
    {
        return Err(DecodeError::Unsupported("BRU tile activation"));
    }
    if info.tile_groups.len() > 1 && (!info.has_all_tiles() || info.tile_size_field_bit().is_none())
    {
        return Err(DecodeError::InconsistentPicture);
    }
    if let Some(mfh) = config.multi_frame().and_then(|o| o.multi_frame_header())
        && (mfh.frame_size.is_some()
            || mfh.mfh_apply_deblocking_filter.is_some()
            || !mfh.segments.is_empty()
            || mfh.mfh_id_minus_1 >= 15)
    {
        return Err(DecodeError::Unsupported("multi-frame parameter overrides"));
    }
    let (width, height) = (s.max_frame_width(), s.max_frame_height());
    let samples = u64::from(width) * u64::from(height);
    let retained = u64::from(seq.reference_slots()) + 1;
    if width > MAX_SIDE
        || height > MAX_SIDE
        || samples > u64::from(MAX_LUMA_SAMPLES)
        || samples * retained > 6 * u64::from(MAX_LUMA_SAMPLES)
    {
        return Err(DecodeError::Limit);
    }
    if !matches!(s.bit_depth(), 8 | 10)
        || !matches!(
            s.chroma_format_idc,
            Av2ChromaFormat::Monochrome | Av2ChromaFormat::Yuv420
        )
    {
        return Err(DecodeError::Unsupported("sample format"));
    }
    if frame
        .info()
        .order_hint
        .is_some_and(|hint| hint > u16::from(u8::MAX))
    {
        return Err(DecodeError::Unsupported("wide order hint"));
    }
    Ok(())
}

/// The reconstruction library accepts a single group. Reframe the validated
/// tile ranges (§§5.19–5.20) without changing coded symbols or the original
/// OBUs. A former last tile now needs a length, possibly wider than the
/// lengths signalled for non-final tiles within the source groups.
#[cfg(feature = "decode")]
fn joined_tiles(unit: &Av2TemporalUnit, frame: &Av2CodedFrame) -> Result<Av2Obu, DecodeError> {
    use wire_codec::{BitRead, BitWrite, MsbBitReader, MsbBitWriter};

    let info = frame.info();
    let invalid = || DecodeError::InconsistentPicture;
    let first = frame.obu_range().start;
    let source = |i: usize| {
        unit.obus()
            .get(i)
            .map(|r| r.obu.payload())
            .ok_or_else(invalid)
    };
    let mut indices = std::iter::once(first).chain(frame.continuations().iter().map(|&(i, _)| i));
    let count = usize::from(
        info.tile_info
            .as_ref()
            .ok_or_else(invalid)?
            .grid()
            .tile_count(),
    );
    let mut tiles = Vec::with_capacity(count);
    let mut bytes = 0usize;
    let mut width = 1usize;
    for group in &info.tile_groups {
        let payload = source(indices.next().ok_or_else(invalid)?)?;
        for tile in &group.tiles {
            let data = payload.get(tile.data.clone()).ok_or_else(invalid)?;
            bytes = bytes.checked_add(data.len()).ok_or(DecodeError::Limit)?;
            if tiles.len() + 1 < count {
                let n = data.len().checked_sub(1).ok_or_else(invalid)?;
                let bits = usize::BITS - n.leading_zeros();
                width = width.max(bits.div_ceil(8) as usize);
            }
            tiles.push(data);
        }
    }
    if indices.next().is_some() || tiles.len() != count || count < 2 || width > 4 {
        return Err(invalid());
    }
    let header_bits = info.header_bits().ok_or_else(invalid)?;
    let field = info.tile_size_field_bit().ok_or_else(invalid)?;
    // Include is_first_tile_group and tile_start_and_end_present_flag.
    let size = bytes
        .checked_add((count - 1) * width + (header_bits as usize + 2).div_ceil(8))
        .filter(|&size| size <= Av2TemporalAssembler::MAX_UNIT_BYTES)
        .ok_or(DecodeError::Limit)?;
    let mut input = MsbBitReader::new(source(first)?);
    let mut output = MsbBitWriter::with_capacity(size);
    let copy = |n: u32,
                input: &mut MsbBitReader<'_>,
                output: &mut MsbBitWriter|
     -> Result<(), Av2CodecError> {
        let mut left = n;
        while left > 0 {
            let take = left.min(u64::BITS);
            output.write_bits(take, input.read_bits(take)?)?;
            left -= take;
        }
        Ok(())
    };
    copy(1 + field, &mut input, &mut output)?;
    input.read_bits(2).map_err(Av2CodecError::from)?;
    output
        .write_bits(2, (width - 1) as u64)
        .map_err(Av2CodecError::from)?;
    copy(
        header_bits.checked_sub(field + 2).ok_or_else(invalid)?,
        &mut input,
        &mut output,
    )?;
    output.write_bit(false);
    output.byte_align_zero();
    for (i, data) in tiles.into_iter().enumerate() {
        if i + 1 < count {
            let len = u32::try_from(data.len() - 1).map_err(|_| DecodeError::Limit)?;
            output
                .write_bytes(&len.to_le_bytes()[..width])
                .map_err(Av2CodecError::from)?;
        }
        output.write_bytes(data).map_err(Av2CodecError::from)?;
    }
    Ok(Av2Obu::try_new(frame.header(), output.into_bytes())?)
}

/// Make an Annex B unit for the reconstruction engine. The assembler has
/// already resolved the selected parameter definitions, including their
/// original source. The returned buffer has no bearing on source offsets.
#[cfg(feature = "decode")]
fn annex_b(
    unit: &Av2TemporalUnit,
    index: usize,
    frame: &Av2CodedFrame,
) -> Result<Vec<u8>, DecodeError> {
    let config = frame.config();
    // Only the first coded frame begins a new TU. Subsequent producers
    // consume their own prefix and frame OBUs in decoding order (§7.3.6).
    let start = match index.checked_sub(1) {
        Some(prev) => unit.frames()[prev].obu_range().end,
        None => usize::from(unit.has_explicit_delimiter()),
    };
    let obus = unit
        .obus()
        .get(start..frame.obu_range().end)
        .ok_or(DecodeError::InconsistentPicture)?
        .iter()
        .map(|r| &r.obu);
    let delimiter;
    let first = if index != 0 {
        None
    } else if unit.has_explicit_delimiter() {
        Some(&unit.obus()[0].obu)
    } else {
        delimiter = Av2Obu::try_new(
            Av2ObuHeader::new(Av2ObuType::TemporalDelimiter),
            Bytes::new(),
        )?;
        Some(&delimiter)
    };
    // rav2d has one sequence slot. Feeding a declaration before activation
    // would clear the active references. Bind the selected MFH at its use,
    // even when its definition precedes the restart. CI is already resolved
    // by the codec and belongs to the display conversion.
    let sequence = (index == 0 && unit.is_closed_random_access()).then(|| config.sequence());
    let joined = (frame.info().tile_groups.len() > 1)
        .then(|| joined_tiles(unit, frame))
        .transpose()?;
    let obus = obus.filter_map(|o| {
        if let Some(ref complete) = joined
            && o.header().obu_type.is_tile_group()
        {
            return o.starts_frame().then_some(complete);
        }
        (!matches!(
            o.header().obu_type,
            Av2ObuType::SequenceHeader
                | Av2ObuType::MultiFrameHeader
                | Av2ObuType::ContentInterpretation
        ))
        .then_some(o)
    });
    let records = first
        .into_iter()
        .chain(sequence)
        .chain(config.multi_frame())
        .chain(obus);
    let size = records
        .clone()
        .try_fold(0usize, |n, obu| n.checked_add(obu.encoded_len()))
        .filter(|&n| n <= Av2TemporalAssembler::MAX_UNIT_BYTES)
        .ok_or(DecodeError::Limit)?;
    let mut encoded = BytesMut::with_capacity(size);
    let mut writer = ByteWriter::new(&mut encoded);
    for obu in records {
        obu.encode(&mut writer)?;
    }
    Ok(encoded.freeze().into())
}

/// A picture owns its decoded storage. A visible row never includes allocation
/// padding or samples outside the signalled sequence cropping window.
#[cfg(feature = "decode")]
pub struct Picture {
    raw: rav2d::Picture,
    crop: (u32, u32, u32, u32),
    chroma: Av2ChromaFormat,
    order_hint: Option<u16>,
}

#[cfg(feature = "decode")]
impl Picture {
    fn checked(raw: rav2d::Picture, frame: &Av2CodedFrame) -> Result<Self, DecodeError> {
        let config = frame.config();
        let seq = &config.syntax().prefix;
        let chroma = match raw.p.layout {
            PixelLayout::I400 => Av2ChromaFormat::Monochrome,
            PixelLayout::I420 => Av2ChromaFormat::Yuv420,
            PixelLayout::I422 => Av2ChromaFormat::Yuv422,
            PixelLayout::I444 => Av2ChromaFormat::Yuv444,
        };
        if raw.p.w <= 0
            || raw.p.h <= 0
            || raw.p.bpc != i32::from(seq.bit_depth())
            || chroma != seq.chroma_format_idc
        {
            return Err(DecodeError::InconsistentPicture);
        }
        let crop = config
            .visible_rect(raw.p.w as u32, raw.p.h as u32)
            .map_err(|_| DecodeError::InconsistentPicture)?;
        let order_hint = frame.info().order_hint;
        if frame.display_size().is_some_and(|s| s != (crop.2, crop.3))
            || order_hint.is_some_and(|hint| {
                raw.frame_hdr
                    .as_ref()
                    .is_none_or(|hdr| u16::from(hdr.frame_offset) != hint)
            })
        {
            return Err(DecodeError::InconsistentPicture);
        }
        Ok(Self {
            raw,
            crop,
            chroma,
            order_hint,
        })
    }

    pub fn size(&self) -> (u32, u32) {
        (self.crop.2, self.crop.3)
    }

    pub fn order_hint(&self) -> Option<u16> {
        self.order_hint
    }

    pub fn bit_depth(&self) -> u8 {
        self.raw.p.bpc as u8
    }

    pub fn chroma_format(&self) -> Av2ChromaFormat {
        self.chroma
    }

    fn rows<'a, T: 'a>(
        &'a self,
        component: usize,
        row: impl Fn(&'a rav2d::Picture, usize, usize) -> Option<&'a [T]> + 'a,
    ) -> impl Iterator<Item = &'a [T]> {
        let (left, top, width, height) = self.crop;
        let scale = if component == 0 { 1 } else { 2 };
        let x = (left / scale) as usize;
        let y = (top / scale) as usize;
        let w = width.div_ceil(scale) as usize;
        let h = if component == 0 || (component <= 2 && self.chroma != Av2ChromaFormat::Monochrome)
        {
            height.div_ceil(scale) as usize
        } else {
            0
        };
        (y..y + h).map_while(move |i| row(&self.raw, component, i)?.get(x..x + w))
    }

    /// Visible Y, Cb or Cr rows. Empty for high-bit-depth or absent planes.
    pub fn rows_u8(&self, component: usize) -> impl Iterator<Item = &[u8]> {
        self.rows(component, rav2d::Picture::plane_row_u8)
    }

    /// Visible Y, Cb or Cr rows. Empty for eight-bit or absent planes.
    pub fn rows_u16(&self, component: usize) -> impl Iterator<Item = &[u16]> {
        self.rows(component, rav2d::Picture::plane_row_u16)
    }
}

/// One assembler branch per decoder. A gap, a failed decode or a seek must
/// never reuse decoder state from an unrelated unit with the same byte offset.
#[cfg(feature = "decode")]
#[derive(Default)]
pub struct Decoder {
    active: Option<Box<rav2d::Decoder>>,
    sequence: Option<Av2FrameConfig>,
    cursor: Option<Cursor>,
}

#[cfg(feature = "decode")]
enum Cursor {
    Complete(Av2AssemblyPosition),
    Inside {
        unit: Av2AssemblyPosition,
        next: usize,
    },
}

#[cfg(feature = "decode")]
impl Decoder {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Consume exactly one frame instruction in decoding order. Use the
    /// index in `unit.frames()`. A show-existing instruction reuses a prior
    /// reconstruction and returns None. An error invalidates all state.
    pub fn decode_frame(
        &mut self,
        unit: &Av2TemporalUnit,
        index: usize,
    ) -> Result<Option<Picture>, DecodeError> {
        let result = catch_unwind(AssertUnwindSafe(|| self.reconstruct(unit, index)))
            .unwrap_or(Err(DecodeError::BackendFailure));
        match result {
            Ok(pic) => {
                self.cursor = Some(if index + 1 == unit.frames().len() {
                    Cursor::Complete(unit.position())
                } else {
                    Cursor::Inside {
                        unit: unit.position(),
                        next: index + 1,
                    }
                });
                Ok(pic)
            }
            Err(error) => {
                self.reset();
                Err(error)
            }
        }
    }

    fn reconstruct(
        &mut self,
        unit: &Av2TemporalUnit,
        index: usize,
    ) -> Result<Option<Picture>, DecodeError> {
        let frame = unit
            .frames()
            .get(index)
            .ok_or(DecodeError::InconsistentPicture)?;
        match (&self.cursor, index) {
            (_, 0) if unit.is_closed_random_access() => self.reset(),
            (Some(Cursor::Complete(last)), 0) if unit.follows(last) => {}
            (
                Some(Cursor::Inside {
                    unit: current,
                    next,
                }),
                i,
            ) if *next == i && current == &unit.position() => {}
            _ => return Err(DecodeError::MissingReference),
        }
        if index == 0 {
            check_unit(unit)?;
        }
        if self.active.is_none() {
            if !unit.is_closed_random_access() {
                return Err(DecodeError::MissingReference);
            }
            let settings = Settings {
                n_threads: 1,
                max_frame_delay: 1,
                frame_size_limit: MAX_LUMA_SAMPLES,
                strict_std_compliance: true,
                // The presentation graph, not this pixel decoder, owns
                // deferred displays. Return the actual producer immediately.
                output_invisible_frames: true,
                apply_grain: false,
                ..Settings::default()
            };
            self.active = Some(Box::new(rav2d::Decoder::open(&settings)?));
            self.sequence = Some(frame.config().clone());
        } else if !self
            .sequence
            .as_ref()
            .is_some_and(|s| s.same_sequence(frame.config()))
        {
            return Err(DecodeError::Unsupported(
                "sequence change without a closed key",
            ));
        }
        if frame.info().frame_to_show_map_idx.is_some() {
            // Section 6.17 permits a new explicit presentation hint. A SEF
            // does not reconstruct or refresh reference samples.
            return Ok(None);
        }
        let data = annex_b(unit, index, frame)?;
        let decoder = self.active.as_mut().ok_or(DecodeError::MissingReference)?;
        decoder.send_data(Some(Data::wrap(data)))?;
        let picture = decoder.get_picture()?;
        match decoder.get_picture() {
            Err(Rav2dError::Again) => Picture::checked(picture, frame).map(Some),
            Err(error) => Err(error.into()),
            Ok(_) => Err(DecodeError::InconsistentPicture),
        }
    }
}
