//! Resolve tables at each SOS, validate restart counts and charge the
//! reconstruction work before allocating any coefficient or sample planes.
use std::ops::Range;

use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    FrameHeader, HuffmanClass, HuffmanTable, JpegImage, Marker, QuantizationTable, ScanComponent,
    ScanHeader, Segment, SegmentData, TableId, tables::DESTINATIONS,
};

use super::{
    DecodeError, DecodeResult,
    error::{bounded, invalid},
    layout::{Geometry, Grid, Layout},
};

const MAX_BLOCK_VISITS: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(super) enum Coding<'a> {
    Sequential {
        dc: &'a HuffmanTable,
        ac: &'a HuffmanTable,
    },
    DcFirst(&'a HuffmanTable),
    DcRefine,
    AcFirst(&'a HuffmanTable),
    AcRefine(&'a HuffmanTable),
}

pub(super) struct Selector<'a> {
    pub component: usize,
    pub units: Grid,
    pub coding: Coding<'a>,
}

pub(super) struct Scan<'a> {
    pub header: &'a ScanHeader,
    pub mcus: Grid,
    pub selectors: Vec<Selector<'a>>,
    segments: &'a [Segment],
    interval: usize,
}

impl Scan<'_> {
    pub fn intervals(&self) -> impl Iterator<Item = (Range<usize>, Range<usize>)> {
        self.segments.iter().enumerate().map(|(i, segment)| {
            let data = match &segment.data {
                SegmentData::Scan { entropy, .. } | SegmentData::Restart(entropy) => entropy,
                _ => {
                    unreachable!("only the scan marker and its restarts are in this interval list")
                }
            };
            let first = i * self.interval;
            let end = (first + self.interval).min(self.mcus.len());
            (first..end, data.range.clone())
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct Quantizer<'a> {
    pub table: &'a QuantizationTable,
    pub segment: &'a Range<usize>,
}

#[derive(Default)]
struct Tables<'a> {
    quantization: [Option<Quantizer<'a>>; DESTINATIONS],
    dc: [Option<&'a HuffmanTable>; DESTINATIONS],
    ac: [Option<&'a HuffmanTable>; DESTINATIONS],
}

impl<'a> Tables<'a> {
    fn huffman(&self, class: HuffmanClass, id: TableId) -> DecodeResult<&'a HuffmanTable> {
        let tables = match class {
            HuffmanClass::Dc => &self.dc,
            HuffmanClass::Ac => &self.ac,
        };
        tables[id.index()].ok_or(DecodeError::MissingHuffman { class, id })
    }

    fn coding(
        &self,
        header: &ScanHeader,
        component: ScanComponent,
        progressive: bool,
    ) -> DecodeResult<Coding<'a>> {
        let dc = || self.huffman(HuffmanClass::Dc, component.dc);
        let ac = || self.huffman(HuffmanClass::Ac, component.ac);
        Ok(if !progressive {
            Coding::Sequential {
                dc: dc()?,
                ac: ac()?,
            }
        } else {
            match (header.start == 0, header.high == 0) {
                (true, true) => Coding::DcFirst(dc()?),
                (true, false) => Coding::DcRefine,
                (false, true) => Coding::AcFirst(ac()?),
                (false, false) => Coding::AcRefine(ac()?),
            }
        })
    }
}

pub(super) struct Plan<'a> {
    pub planes: Vec<(Layout, Quantizer<'a>)>,
    pub scans: Vec<Scan<'a>>,
}

struct Planning<'a> {
    frame: &'a FrameHeader,
    geometry: Geometry,
    progressive: bool,
    tables: Tables<'a>,
    selected: Vec<Option<Quantizer<'a>>>,
    restart: u16,
    visits: usize,
}

impl<'a> Planning<'a> {
    fn scan(&mut self, header: &'a ScanHeader, tail: &'a [Segment]) -> DecodeResult<Scan<'a>> {
        let interleaved = header.components.len() > 1;
        let mut selectors = Vec::with_capacity(header.components.len());
        let mut mcus = self.geometry.mcus;
        for &component in &header.components {
            let (index, channel) = self
                .frame
                .components
                .iter()
                .enumerate()
                .find(|(_, c)| c.id == component.id)
                .ok_or_else(|| invalid("scan_component", component.id))?;
            let quantizer = self.tables.quantization[channel.quantizer.index()].ok_or(
                DecodeError::MissingQuantizer {
                    component: component.id,
                    id: channel.quantizer,
                },
            )?;
            // T.81 B.2.4: the specification must stay the same across
            // progressive scans. Re-transmitting it does not alter it.
            let original = self.selected[index].get_or_insert(quantizer);
            if original.table != quantizer.table {
                return Err(invalid("redefined_component_quantizer", component.id));
            }
            let plane = self.geometry.components[index];
            let units = if interleaved {
                plane.factors
            } else {
                mcus = plane.non_interleaved();
                Grid { cols: 1, rows: 1 }
            };
            self.visits += mcus.len() * units.len();
            bounded("coded blocks", self.visits, MAX_BLOCK_VISITS)?;
            let coding = self.tables.coding(header, component, self.progressive)?;
            selectors.push(Selector {
                component: index,
                units,
                coding,
            });
        }
        let interval = if self.restart == 0 {
            mcus.len()
        } else {
            usize::from(self.restart)
        };
        let count = 1 + tail[1..]
            .iter()
            .take_while(|s| matches!(s.data, SegmentData::Restart(_)))
            .count();
        if count != mcus.len().div_ceil(interval) {
            return Err(invalid("restart_count", (count - 1) as i64));
        }
        Ok(Scan {
            header,
            mcus,
            selectors,
            segments: &tail[..count],
            interval,
        })
    }
}

impl<'a> Plan<'a> {
    pub fn prepare(image: &'a JpegImage) -> DecodeResult<Self> {
        let frame = image.frame();
        let geometry = Geometry::prepare(image)?;
        let mut state = Planning {
            frame,
            geometry,
            progressive: image.process() == Marker::Sof2,
            tables: Tables::default(),
            selected: vec![None; frame.components.len()],
            restart: 0,
            visits: 0,
        };
        let mut scans = Vec::new();
        for (i, segment) in image.segments().iter().enumerate() {
            match &segment.data {
                SegmentData::Quantization(tables) => {
                    for table in tables {
                        state.tables.quantization[table.destination.index()] = Some(Quantizer {
                            table,
                            segment: &segment.range,
                        });
                    }
                }
                SegmentData::Huffman(tables) => {
                    for table in tables {
                        let slots = match table.class {
                            HuffmanClass::Dc => &mut state.tables.dc,
                            HuffmanClass::Ac => &mut state.tables.ac,
                        };
                        slots[table.destination.index()] = Some(table);
                    }
                }
                SegmentData::RestartInterval(interval) => state.restart = interval.mcus,
                SegmentData::Scan { header, .. } => {
                    let scan = state.scan(header, &image.segments()[i..]).ctx(
                        DecodeError::Scan,
                        |error| {
                            frame!(
                                "jpeg.scan_plan",
                                scan = scans.len(),
                                offset = segment.range.start
                            )
                            .with_reason(error.diagnostic())
                        },
                    )?;
                    scans.push(scan);
                }
                _ => {}
            }
        }
        let planes = state
            .geometry
            .components
            .into_iter()
            .zip(state.selected)
            .enumerate()
            .map(|(i, (layout, table))| {
                let component = frame.components[i];
                let table = table.ok_or(DecodeError::MissingQuantizer {
                    component: component.id,
                    id: component.quantizer,
                })?;
                Ok((layout, table))
            })
            .collect::<DecodeResult<_>>()?;
        Ok(Self { planes, scans })
    }
}
