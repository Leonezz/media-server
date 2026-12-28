//! Ordered image syntax and state scoped to a single SOI–EOI pair.
use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireDecode, WireFrame, WireInspect, WireSchema,
};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    FrameHeader, JpegError, JpegResult, Marker, Precision, QuantizerPrecision, ScanHeader, Segment,
    SegmentData,
    error::invalid,
    marker::RESTART_COUNT,
    tables::{BLOCK_LEN, DESTINATIONS},
};

const MAX_SEGMENTS: usize = 262_144;

/// One image. Abbreviated images can omit table definitions, so syntax
/// alone is not proof that a decoder can reconstruct the samples.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::T81_1992, syntax = "Annex B.2.1", semantics = "Annex B.2.1")]
#[wire_scope(codestream, doc = "Complete compressed image from SOI through EOI.")]
#[wire_scope(segment, doc = "Marker and its parameters, in physical order.")]
pub struct JpegImage {
    #[wire(skip)]
    segments: Vec<Segment>,
    #[wire(skip)]
    frame_index: usize,
}

impl JpegImage {
    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }

    pub fn process(&self) -> Marker {
        self.segments[self.frame_index].marker
    }

    pub fn frame(&self) -> &FrameHeader {
        let SegmentData::Frame(header) = &self.segments[self.frame_index].data else {
            unreachable!("frame_index is recorded only at the single frame header");
        };
        header
    }

    pub fn dimensions(&self) -> (u16, u16) {
        let header = self.frame();
        let lines = header.height.or_else(|| {
            self.segments
                .iter()
                .find_map(|segment| match &segment.data {
                    SegmentData::Lines(lines) => Some(lines.count),
                    _ => None,
                })
        });
        (
            header.width.get(),
            lines
                .expect("zero-height frames require DNL before EOI")
                .get(),
        )
    }
}

impl WireFrame for JpegImage {
    fn peek_frame_len(bytes: &[u8]) -> JpegResult<Option<usize>> {
        let mut reader = ByteReader::from_slice(bytes);
        match Self::decode(&mut reader) {
            Ok(_) => Ok(Some(bytes.len() - reader.remaining())),
            Err(error) if error.needs_more_input() => Ok(None),
            Err(error) => Err(error),
        }
    }
}

impl WireDecode for JpegImage {
    type Error = JpegError;
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> JpegResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireInspect for JpegImage {
    type Error = JpegError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> JpegResult<Self> {
        c.scope(Self::F.codestream, Self::read_codestream)
    }
}

impl JpegImage {
    fn read_codestream<C: ByteCursor>(c: &mut C) -> JpegResult<Self> {
        let size = c.remaining();
        let mut state = ImageState::default();
        let mut segments = Vec::new();
        let mut tables = 0;
        loop {
            let index = segments.len();
            if index >= MAX_SEGMENTS {
                return Err(JpegError::Limit {
                    resource: "segments",
                    limit: MAX_SEGMENTS,
                });
            }
            let offset = size - c.remaining();
            let segment = c
                .scope_indexed(Self::F.segment, index as u32, |c| {
                    let header = state.frame(&segments);
                    let segment = Segment::read(c, offset, header, &mut tables, |marker| {
                        state.check(marker, index)
                    })?;
                    state
                        .observe(&segment, index, header)
                        .map_err(|error| c.field_error(Segment::F.marker, error))?;
                    Ok::<_, JpegError>(segment)
                })
                .ctx(JpegError::Segment, |e| {
                    frame!("jpeg.segment", index, offset).with_reason(e.diagnostic())
                })?;
            let marker = segment.marker;
            segments.push(segment);
            if marker == Marker::Eoi {
                let frame_index = state.frame_index.ok_or(JpegError::Unexpected(marker))?;
                return Ok(Self {
                    segments,
                    frame_index,
                });
            }
        }
    }
}

/// Progressive scans may split and refine spectral bands independently.
/// Sequential components occur exactly once, possibly in separate scans.
enum Coverage {
    Sequential(Vec<bool>),
    Progressive(Vec<[Option<u8>; BLOCK_LEN]>),
}

impl Coverage {
    fn new(marker: Marker, components: usize) -> Self {
        if marker == Marker::Sof2 {
            Self::Progressive(vec![[None; BLOCK_LEN]; components])
        } else {
            Self::Sequential(vec![false; components])
        }
    }

    fn update(&mut self, index: usize, id: u8, scan: &ScanHeader) -> JpegResult<()> {
        match self {
            Self::Sequential(seen) => {
                if std::mem::replace(&mut seen[index], true) {
                    return Err(invalid("repeated_component", id));
                }
            }
            Self::Progressive(components) => {
                let band = &mut components[index];
                if scan.start != 0 && band[0].is_none() {
                    return Err(invalid("ac_before_dc", id));
                }
                let previous = (scan.high != 0).then_some(scan.high);
                for bit in &mut band[usize::from(scan.start)..=usize::from(scan.end)] {
                    if *bit != previous {
                        return Err(invalid("progressive_approximation", scan.high));
                    }
                    *bit = Some(scan.low);
                }
            }
        }
        Ok(())
    }

    fn complete(&self) -> bool {
        match self {
            Self::Sequential(seen) => seen.iter().all(|&v| v),
            Self::Progressive(bands) => bands.iter().all(|band| band[0].is_some()),
        }
    }
}

#[derive(Default)]
struct ImageState {
    frame_index: Option<usize>,
    coverage: Option<Coverage>,
    quantizers: [Option<QuantizerPrecision>; DESTINATIONS],
    scans: usize,
    restart_interval: u16,
    /// Next RST number when the preceding segment ended in coded data.
    next_restart: Option<u8>,
    lines: Option<u16>,
}

impl ImageState {
    fn frame<'a>(&self, segments: &'a [Segment]) -> Option<(Marker, &'a FrameHeader)> {
        let segment = &segments[self.frame_index?];
        match &segment.data {
            SegmentData::Frame(header) => Some((segment.marker, header)),
            _ => None,
        }
    }

    fn check(&self, marker: Marker, index: usize) -> JpegResult<()> {
        use Marker::*;
        if index == 0 {
            return if marker == Soi {
                Ok(())
            } else {
                Err(JpegError::Unexpected(marker))
            };
        }
        if self.scans == 1 && self.lines.is_none() && !matches!(marker, Restart(_) | Dnl) {
            return Err(JpegError::Unexpected(marker));
        }
        let valid = match marker {
            Soi => false,
            Sof0 | Sof1 | Sof2 => self.frame_index.is_none(),
            Sos => self.frame_index.is_some(),
            Eoi => self.coverage.as_ref().is_some_and(Coverage::complete),
            Dqt | Dht | Dri | Application(_) | Com => true,
            Dnl => self.scans == 1 && self.next_restart.is_some(),
            Restart(_) => {
                self.restart_interval != 0 && self.next_restart == marker.restart_number()
            }
            _ => return Err(JpegError::Unsupported(marker)),
        };
        if valid {
            Ok(())
        } else {
            Err(JpegError::Unexpected(marker))
        }
    }

    fn observe(
        &mut self,
        segment: &Segment,
        index: usize,
        frame: Option<(Marker, &FrameHeader)>,
    ) -> JpegResult<()> {
        use SegmentData::*;
        self.next_restart = match &segment.data {
            Restart(_) => segment
                .marker
                .restart_number()
                .map(|n| (n + 1) % RESTART_COUNT),
            Scan { .. } => Some(0),
            _ => None,
        };
        match &segment.data {
            Frame(header) => {
                self.frame_index = Some(index);
                self.lines = header.height.map(|v| v.get());
                self.coverage = Some(Coverage::new(segment.marker, header.components.len()));
            }
            Quantization(tables) => {
                for table in tables {
                    self.quantizers[table.destination.index()] = Some(table.precision);
                }
            }
            Scan { header, .. } => {
                let (_, frame) = frame.ok_or(JpegError::Unexpected(segment.marker))?;
                let coverage = self
                    .coverage
                    .as_mut()
                    .ok_or(JpegError::Unexpected(segment.marker))?;
                for selector in &header.components {
                    let (i, component) = frame
                        .components
                        .iter()
                        .enumerate()
                        .find(|(_, c)| c.id == selector.id)
                        .ok_or_else(|| invalid("scan_component", selector.id))?;
                    if frame.precision == Precision::Eight
                        && self.quantizers[component.quantizer.index()]
                            == Some(QuantizerPrecision::Sixteen)
                    {
                        return Err(invalid("quantizer_precision_for_component", selector.id));
                    }
                    coverage.update(i, selector.id, header)?;
                }
                self.scans += 1;
            }
            RestartInterval(interval) => self.restart_interval = interval.mcus,
            Lines(lines) => {
                let n = lines.count.get();
                if self.lines.is_some_and(|declared| n != declared) {
                    return Err(invalid("inconsistent_number_of_lines", n));
                }
                self.lines = Some(n);
            }
            Boundary | Restart(_) | Huffman(_) | Jfif(_) | Adobe(_) | Comment(_)
            | Application(_) => {}
        }
        Ok(())
    }
}
