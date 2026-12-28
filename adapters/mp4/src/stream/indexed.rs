//! Forward-only sample tables. Read in physical order, then deliver in the
//! same decode order as the seekable reader, with a bounded interleave queue.

use std::{collections::VecDeque, io::Read};

use bytes::Bytes;
use media_core::delivery::{DeliveryPolicy, QueueLimits};
use mp4_formats::{fourcc::FourCC, header::BoxHeader};

use super::CountingReader;
use crate::{
    demux::{discard_box_payload, read_box_payload},
    errors::{Mp4AdapterError, Mp4AdapterResult},
    fragment::{FragmentSample, FragmentTrackKind},
    timeline::IndexedSample,
};

struct Samples {
    unread: std::vec::IntoIter<IndexedSample>,
    buffered: VecDeque<(IndexedSample, Bytes)>,
}

impl Samples {
    fn new(samples: Vec<IndexedSample>, after_moov: u64) -> Mp4AdapterResult<Self> {
        let mut previous_end = after_moov;
        for sample in &samples {
            if sample.file_offset < previous_end {
                return Err(Mp4AdapterError::SeekRequired {
                    layout: "backward_sample",
                });
            }
            previous_end = sample_end(sample)?;
        }
        Ok(Self {
            unread: samples.into_iter(),
            buffered: VecDeque::new(),
        })
    }

    fn first(&self) -> Option<&IndexedSample> {
        self.buffered
            .front()
            .map(|(sample, _)| sample)
            .or_else(|| self.unread.as_slice().first())
    }
}

fn sample_end(sample: &IndexedSample) -> Mp4AdapterResult<u64> {
    sample
        .file_offset
        .checked_add(u64::from(sample.size))
        .ok_or_else(|| Mp4AdapterError::InvalidSampleTable("sample range overflow".into()))
}

#[derive(Default)]
enum MediaData {
    #[default]
    BetweenBoxes,
    Bounded(u64),
    ToEof,
}

impl MediaData {
    fn drain(&mut self, reader: &mut CountingReader<impl Read>) -> Mp4AdapterResult<()> {
        let remaining = match *self {
            Self::BetweenBoxes => return Ok(()),
            Self::Bounded(end) => Some(end - reader.position()),
            Self::ToEof => None,
        };
        discard_box_payload(reader, remaining)?;
        *self = Self::BetweenBoxes;
        Ok(())
    }

    fn read(
        &mut self,
        reader: &mut CountingReader<impl Read>,
        sample: &IndexedSample,
    ) -> Mp4AdapterResult<Bytes> {
        let end = sample_end(sample)?;
        loop {
            let pos = reader.position();
            if sample.file_offset < pos {
                return Err(Mp4AdapterError::InvalidSampleTable(
                    "overlapping samples or sample outside mdat".into(),
                ));
            }
            match *self {
                Self::BetweenBoxes => {
                    let Some(header) = BoxHeader::read_from_reader(reader)? else {
                        return Err(Mp4AdapterError::TruncatedBox {
                            offset: pos,
                            buffered: 0,
                        });
                    };
                    if header.box_type == FourCC::MDAT {
                        *self = match header.payload_size {
                            Some(n) => Self::Bounded(reader.position().checked_add(n).ok_or_else(
                                || {
                                    Mp4AdapterError::InvalidSampleTable(
                                        "mdat range overflow".into(),
                                    )
                                },
                            )?),
                            None => Self::ToEof,
                        };
                    } else if matches!(header.box_type, FourCC::MOOF | FourCC::MOOV) {
                        return Err(Mp4AdapterError::SeekRequired {
                            layout: "hybrid_movie",
                        });
                    } else {
                        let n = header
                            .payload_size
                            .filter(|size| {
                                reader
                                    .position()
                                    .checked_add(*size)
                                    .is_some_and(|box_end| box_end <= sample.file_offset)
                            })
                            .ok_or_else(|| {
                                Mp4AdapterError::InvalidSampleTable("sample outside mdat".into())
                            })?;
                        discard_box_payload(reader, Some(n))?;
                    }
                }
                Self::Bounded(limit) if sample.file_offset >= limit => self.drain(reader)?,
                Self::Bounded(limit) if end > limit => {
                    return Err(Mp4AdapterError::InvalidSampleTable(
                        "sample crosses mdat boundary".into(),
                    ));
                }
                Self::Bounded(_) | Self::ToEof => {
                    discard_box_payload(reader, Some(sample.file_offset - pos))?;
                    return read_box_payload(reader, FourCC::MDAT, u64::from(sample.size));
                }
            }
        }
    }
}

pub(super) struct ForwardSamples {
    streams: [Samples; 2],
    mdat: MediaData,
    buffered_bytes: usize,
    limits: QueueLimits,
}

impl ForwardSamples {
    pub(super) fn new(
        video: Vec<IndexedSample>,
        audio: Vec<IndexedSample>,
        after_moov: u64,
    ) -> Mp4AdapterResult<Self> {
        Ok(Self {
            streams: [
                Samples::new(video, after_moov)?,
                Samples::new(audio, after_moov)?,
            ],
            mdat: MediaData::default(),
            buffered_bytes: 0,
            limits: DeliveryPolicy::ordered().limits(),
        })
    }

    pub(super) fn next(
        &mut self,
        reader: &mut CountingReader<impl Read>,
    ) -> Mp4AdapterResult<Option<(FragmentSample, Bytes)>> {
        // Iterator order is video first, matching the file reader on DTS ties.
        let Some((target, _)) = self
            .streams
            .iter()
            .enumerate()
            .filter_map(|(i, track)| Some((i, track.first()?.dts_ns)))
            .min_by_key(|&(_, dts)| dts)
        else {
            self.mdat.drain(reader)?;
            return Ok(None);
        };
        let kind = [FragmentTrackKind::Video, FragmentTrackKind::Audio][target];
        let deliver = |sample, payload| Some((FragmentSample { kind, sample }, payload));
        if let Some((sample, payload)) = self.streams[target].buffered.pop_front() {
            self.buffered_bytes -= payload.len();
            return Ok(deliver(sample, payload));
        }
        let sample = self.streams[target]
            .unread
            .next()
            .expect("target is unread");
        let other = &mut self.streams[1 - target];
        while let Some(&earlier) = other.unread.as_slice().first()
            && earlier.file_offset < sample.file_offset
        {
            // The target has no buffered samples. Only the other track can
            // consume lookahead space, regardless of the number of chunks.
            if other.buffered.len() >= self.limits.max_frames()
                || earlier.size as usize > self.limits.max_bytes() - self.buffered_bytes
            {
                return Err(Mp4AdapterError::SeekRequired {
                    layout: "interleave_budget",
                });
            }
            let bytes = self.mdat.read(reader, &earlier)?;
            self.buffered_bytes += bytes.len();
            other.buffered.push_back((earlier, bytes));
            other.unread.next();
        }
        let bytes = self.mdat.read(reader, &sample)?;
        Ok(deliver(sample, bytes))
    }
}
