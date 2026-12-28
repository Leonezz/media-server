//! One-track views of the fragments produced by this adapter. Both views use
//! the same sample clocks, edit lists, sequence numbers and ciphertext as the
//! shared segment. Only box headers change. No second subscription or mux clock.
use bytes::Bytes;
use mp4_formats::{
    boxes::{HandlerType, MovieBox, TfhdFlags},
    fourcc::FourCC,
    header::{BoxHeader, encode_box},
};
use wire_codec::{ByteReader, WireDecode};

use super::{CmafInitSegment, merge_init_and_segment};
use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    fragment::{MAX_FILE_FRAGMENT_SAMPLES, decode_moof},
    mux::boxes::{PreparedTraf, encode_fmp4_header},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmafMediaTrack {
    Video,
    Audio,
}

/// A track selected from a specific window's initialization segment.
#[derive(Clone, Copy, Debug)]
pub struct CmafTrackView {
    kind: CmafMediaTrack,
    id: u32,
}

fn layout() -> Mp4AdapterError {
    Mp4AdapterError::InvalidFragment("unexpected shared CMAF fragment layout".into())
}

fn next_box(input: &mut ByteReader<Bytes>) -> Mp4AdapterResult<(FourCC, Bytes, Bytes)> {
    let data = input.inner().clone();
    let header = BoxHeader::decode_child(input)?;
    let payload = input.read_bytes(header.child_payload_len()?)?;
    let len = data.len() - input.remaining();
    Ok((header.box_type, payload, data.slice(..len)))
}

impl CmafInitSegment {
    /// Only the multiplexed window needs projection. Keep the original track
    /// ID so that tfhd, trex, sample descriptions and CENC metadata still agree.
    pub fn single_track(&self, kind: CmafMediaTrack) -> Mp4AdapterResult<(CmafTrackView, Bytes)> {
        let mut input = ByteReader::from_bytes(self.bytes.clone());
        let (FourCC::FTYP, _, ftyp) = next_box(&mut input)? else {
            return Err(layout());
        };
        let (FourCC::MOOV, payload, _) = next_box(&mut input)? else {
            return Err(layout());
        };
        if input.has_remaining() {
            return Err(layout());
        }
        let mut movie = MovieBox::decode_exact(payload)?;
        let handler = match kind {
            CmafMediaTrack::Video => HandlerType::Video,
            CmafMediaTrack::Audio => HandlerType::Audio,
        };
        movie.tracks.retain(|t| t.mdia.hdlr.handler_type == handler);
        let [track] = &movie.tracks[..] else {
            return Err(Mp4AdapterError::NoSupportedTracks);
        };
        let id = track.tkhd.track_id;
        let mvex = movie.mvex.as_mut().ok_or_else(layout)?;
        mvex.trexs.retain(|t| t.track_id == id);
        if mvex.trexs.len() != 1 {
            return Err(layout());
        }
        let moov = encode_box(FourCC::MOOV, &movie)?;
        Ok((
            CmafTrackView { kind, id },
            merge_init_and_segment(&ftyp, &moov),
        ))
    }
}

impl CmafTrackView {
    /// Pull one header or shared payload slice per poll. Input is a complete
    /// segment, the leading styp, or one whole part from the same segmenter.
    /// An audio-only part in a video view (and vice versa) emits no samples.
    pub fn media(self, bytes: Bytes) -> impl Iterator<Item = Mp4AdapterResult<Bytes>> {
        let mut reader = ByteReader::from_bytes(bytes);
        let mut payload = None;
        std::iter::from_fn(move || {
            if let Some(data) = payload.take() {
                return Some(Ok(data));
            }
            match self.next(&mut reader, &mut payload) {
                Ok(next) => next.map(Ok),
                Err(error) => {
                    reader.read_remaining_bytes();
                    Some(Err(error))
                }
            }
        })
    }

    fn next(
        self,
        reader: &mut ByteReader<Bytes>,
        payload: &mut Option<Bytes>,
    ) -> Mp4AdapterResult<Option<Bytes>> {
        while reader.has_remaining() {
            let (kind, body, original) = next_box(reader)?;
            match kind {
                FourCC::STYP => return Ok(Some(original)),
                FourCC::EMSG if self.kind == CmafMediaTrack::Video => return Ok(Some(original)),
                FourCC::EMSG => continue,
                FourCC::MOOF => {}
                _ => return Err(layout()),
            }
            let (FourCC::MDAT, data, mdat) = next_box(reader)? else {
                return Err(layout());
            };
            let moof = decode_moof(body, MAX_FILE_FRAGMENT_SAMPLES)?;
            if !moof.pssh.is_empty() {
                return Err(layout());
            }
            let base = original.len() + (mdat.len() - data.len());
            let mut selected = None;
            let mut cursor = 0;
            // This writer uses one contiguous trun per traf. Refuse a changed
            // layout before touching a sample range or exposing a peer's bytes.
            for traf in moof.trafs {
                let [run] = &traf.truns[..] else {
                    return Err(layout());
                };
                if traf.tfhd.base_data_offset.is_some()
                    || traf.tfhd.full_header.flags & TfhdFlags::DEFAULT_BASE_IS_MOOF == 0
                    || run.data_offset.and_then(|n| usize::try_from(n).ok())
                        != base.checked_add(cursor)
                {
                    return Err(layout());
                }
                let end = run
                    .samples
                    .iter()
                    .try_fold(cursor, |start, sample| {
                        start.checked_add(sample.size? as usize)
                    })
                    .filter(|&end| end <= data.len())
                    .ok_or_else(layout)?;
                if traf.tfhd.track_id == self.id {
                    if selected.is_some() {
                        return Err(layout());
                    }
                    selected = Some((traf, data.slice(cursor..end)));
                }
                cursor = end;
            }
            if cursor != data.len() {
                return Err(layout());
            }
            let Some((traf, bytes)) = selected else {
                continue;
            };
            let payload_len = bytes.len();
            let header = encode_fmp4_header(
                moof.mfhd.sequence_number,
                vec![PreparedTraf { traf, payload_len }],
                payload_len,
                0,
            )?;
            *payload = Some(bytes);
            return Ok(Some(header.freeze()));
        }
        Ok(None)
    }
}
