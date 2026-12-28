//! Bounded linear walk for a single document. Only the open Segment
//! and one level of Tracks or Cluster need to be retained. Unknown-size
//! clusters end at a sibling boundary, never at an ID inside frame data.
use std::{iter::FusedIterator, ops::Range};

use bytes::Bytes;
use wire_codec::{WireCodecError, WireDecodeWith};
use yams_diagnostics::{Diagnostic, Reason};

use crate::{
    MatroskaError as Error, Record, Result, SizeLimit, Value,
    element::{CLUSTER, SEGMENT},
    record::{BLOCK_GROUP, EBML, INFO, SIMPLE_BLOCK, TIMESTAMP, TRACK, TRACKS},
};

#[derive(Debug, thiserror::Error)]
#[error("cannot read Matroska record at byte {offset}")]
pub struct ReadError {
    pub offset: usize,
    #[source]
    pub source: Error,
}

impl Diagnostic for ReadError {
    fn diagnostic(&self) -> Option<Reason> {
        self.source.diagnostic()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Located {
    /// Only the master header for Segment, Tracks and Cluster.
    pub range: Range<usize>,
    pub record: Record,
    pub size_limit: SizeLimit,
}

impl Located {
    pub fn body_start(&self) -> usize {
        self.range.start + self.record.header_len
    }
}

#[derive(Clone, Copy)]
enum Section {
    Tracks { end: usize, has_track: bool },
    Cluster { end: Option<usize>, has_time: bool },
}

impl Section {
    fn end(self) -> Option<usize> {
        match self {
            Self::Tracks { end, .. } => Some(end),
            Self::Cluster { end, .. } => end,
        }
    }
    fn finish(self) -> Result<()> {
        match self {
            Self::Tracks {
                has_track: false, ..
            } => Err(Error::Missing { id: TRACK }),
            Self::Cluster {
                has_time: false, ..
            } => Err(Error::Missing { id: TIMESTAMP }),
            _ => Ok(()),
        }
    }
}

/// Iteration stops at the first error. Consumers can bound their own
/// indexing work or stop between records without scanning the rest.
pub struct Reader {
    bytes: Bytes,
    position: usize,
    limit: SizeLimit,
    segment_end: Option<usize>,
    section: Option<Section>,
    have_info: bool,
    have_tracks: bool,
    done: bool,
}

impl Reader {
    pub fn new(bytes: Bytes) -> Self {
        Self {
            bytes,
            position: 0,
            limit: SizeLimit::default(),
            segment_end: None,
            section: None,
            have_info: false,
            have_tracks: false,
            done: false,
        }
    }

    fn step(&mut self) -> Result<Option<Located>> {
        let start = self.position;
        let bound = self.segment_end.unwrap_or(self.bytes.len());
        if let Some(s) = self.section
            && start == s.end().unwrap_or(bound)
        {
            s.finish()?;
            self.section = None;
        }
        if start == self.bytes.len() {
            if start == 0 {
                return Err(Error::Missing { id: EBML });
            }
            if self.segment_end.is_none() {
                return Err(Error::Missing { id: SEGMENT });
            }
            return Ok(None);
        }
        // Global Void may also follow a sized Segment.
        let outside = self.segment_end.is_some_and(|end| start >= end);
        let end = if outside {
            self.bytes.len()
        } else {
            self.section.and_then(Section::end).unwrap_or(bound)
        };
        let size_limit = self.limit;
        let (record, tail) = Record::decode_with_prefix(self.bytes.slice(start..end), size_limit)?;
        let next = end - tail.len();
        let id = record.header.id;
        if start == 0 {
            let Value::Header(doc) = record.value else {
                return Err(Error::Unexpected { id });
            };
            self.limit = doc.size_limit;
        } else if id == SEGMENT && self.segment_end.is_none() {
            self.segment_end = Some(master_end(&record, next, end)?.unwrap_or(end));
        } else if id != crate::fields::VOID_ID {
            if outside || self.segment_end.is_none() || matches!(id, EBML | SEGMENT) {
                return Err(Error::Unexpected { id });
            }
            self.child(&record, next, end)?;
        }
        self.position = next;
        Ok(Some(Located {
            range: start..next,
            record,
            size_limit,
        }))
    }

    fn child(&mut self, record: &Record, next: usize, end: usize) -> Result<()> {
        let id = record.header.id;
        if top_level(id)
            && let Some(s @ Section::Cluster { end: None, .. }) = self.section
        {
            s.finish()?;
            self.section = None;
        }
        match &mut self.section {
            Some(_) if top_level(id) => return Err(Error::Unexpected { id }),
            Some(Section::Tracks { has_track, .. }) => match id {
                TRACK => *has_track = true,
                TIMESTAMP | BLOCK_GROUP | SIMPLE_BLOCK => return Err(Error::Unexpected { id }),
                _ => {}
            },
            Some(Section::Cluster { has_time, .. }) => match id {
                TRACK => return Err(Error::Unexpected { id }),
                TIMESTAMP if *has_time => return Err(Error::Duplicate { id }),
                TIMESTAMP => *has_time = true,
                _ => {}
            },
            None => match id {
                INFO if self.have_info => return Err(Error::Duplicate { id }),
                INFO => self.have_info = true,
                TRACKS if self.have_tracks => return Err(Error::Duplicate { id }),
                TRACKS => {
                    let end = master_end(record, next, end)?.ok_or(Error::UnknownSize { id })?;
                    self.section = Some(Section::Tracks {
                        end,
                        has_track: false,
                    });
                    self.have_tracks = true;
                }
                CLUSTER => {
                    self.section = Some(Section::Cluster {
                        end: master_end(record, next, end)?,
                        has_time: false,
                    })
                }
                // Except for the global CRC and Void, Segment children
                // must all have four-octet IDs (RFC 9559 §4.4).
                0xbf => {}
                n if n < 0x10000000 => return Err(Error::Unexpected { id }),
                _ => {}
            },
        }
        Ok(())
    }
}

fn top_level(id: u32) -> bool {
    matches!(
        id,
        INFO | TRACKS | CLUSTER | 0x114d9b74 | 0x1c53bb6b | 0x1941a469 | 0x1043a770 | 0x1254c367
    )
}

fn master_end(record: &Record, start: usize, end: usize) -> Result<Option<usize>> {
    if record.header.size.is_none() {
        return Ok(None);
    }
    let len = record.header.known_length()?;
    if len > end - start {
        return Err(WireCodecError::eof_bytes(len, end - start).into());
    }
    Ok(Some(start + len))
}

impl Iterator for Reader {
    type Item = std::result::Result<Located, ReadError>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.step() {
            Ok(Some(record)) => Some(Ok(record)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(source) => {
                self.done = true;
                Some(Err(ReadError {
                    offset: self.position,
                    source,
                }))
            }
        }
    }
}

impl FusedIterator for Reader {}
