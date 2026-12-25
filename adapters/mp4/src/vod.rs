//! Single-file CMAF VOD archive builder (`[ftyp+moov][sidx][moof+mdat...][mfra]`)
//! plus byte-range HLS VOD and DASH `<SegmentBase>` manifest generators.

use std::fmt::Write as _;

use bytes::{Bytes, BytesMut};
use mp4_formats::{
    boxes::{
        MovieBox, MovieFragmentRandomAccessBox, MovieFragmentRandomAccessOffsetBox,
        SegmentIndexBox, SegmentIndexReference, TrackFragmentRandomAccessBox,
        TrackFragmentRandomAccessEntry,
    },
    fourcc::FourCC,
    header::{BoxHeader, FullBoxHeader, encode_box},
};
use wire_codec::WireDecode;

use crate::errors::{Mp4AdapterError, Mp4AdapterResult};

/// Input segment slice for [`CmafVodArchive::finalize`].
#[derive(Debug, Clone)]
pub struct VodSegmentInput {
    pub start_ns: u64,
    pub duration_ns: u64,
    pub independent: bool,
    /// Raw `[moof][mdat]` segment bytes (without leading `styp`).
    pub raw_moof_mdat: Bytes,
}

/// Byte span of a single media segment inside a finalized single-file VOD archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VodSegmentRange {
    pub start_ns: u64,
    pub duration_ns: u64,
    pub independent: bool,
    pub byte_offset: u64,
    pub byte_len: u64,
}

/// Finalized single-file CMAF VOD archive and its exact byte-range index.
#[derive(Debug, Clone)]
pub struct VodArchiveOutput {
    pub bytes: Bytes,
    /// Inclusive `[start, end]` range covering `ftyp + moov`.
    pub init_range: (u64, u64),
    /// Inclusive `[start, end]` range covering the top-level `sidx` box.
    pub index_range: (u64, u64),
    pub segments: Vec<VodSegmentRange>,
    pub duration_ns: u64,
}

/// Builder converting live CMAF segments into a random-access single-file VOD archive.
pub struct CmafVodArchive;

impl CmafVodArchive {
    pub fn finalize(
        init_bytes: Bytes,
        inputs: &[VodSegmentInput],
        timescale: u32,
    ) -> Mp4AdapterResult<VodArchiveOutput> {
        if init_bytes.is_empty() {
            return Err(Mp4AdapterError::MissingMoov);
        }
        if inputs.is_empty() {
            return Err(Mp4AdapterError::InvalidFragment(
                "cannot finalize VOD archive with zero segments".to_owned(),
            ));
        }
        let timescale = timescale.max(1);
        let track_ids = extract_moov_track_ids(&init_bytes)?;
        let reference_id = *track_ids.first().unwrap_or(&1);

        let mut references = Vec::with_capacity(inputs.len());
        let mut total_dur_ns = 0u64;
        for seg in inputs {
            let sz = u32::try_from(seg.raw_moof_mdat.len()).map_err(|_| {
                Mp4AdapterError::InvalidFragment("VOD segment exceeds u32 size".to_owned())
            })?;
            let sub_dur = u64::from(timescale)
                .saturating_mul(seg.duration_ns)
                .checked_div(1_000_000_000)
                .unwrap_or(1)
                .max(1);
            let sub_dur_u32 = u32::try_from(sub_dur).unwrap_or(u32::MAX);
            references.push(SegmentIndexReference {
                reference_type: false,
                referenced_size: sz,
                subsegment_duration: sub_dur_u32,
                starts_with_sap: seg.independent,
                sap_type: if seg.independent { 1 } else { 0 },
                sap_delta_time: 0,
            });
            total_dur_ns = total_dur_ns.saturating_add(seg.duration_ns);
        }

        let earliest = u64::from(timescale)
            .saturating_mul(inputs[0].start_ns)
            .checked_div(1_000_000_000)
            .unwrap_or(0);
        let sidx = SegmentIndexBox {
            full_header: FullBoxHeader::new(1, 0),
            reference_id,
            timescale,
            earliest_presentation_time: earliest,
            first_offset: 0,
            references,
        };
        let sidx_bytes = encode_box(FourCC::SIDX, &sidx)?;

        let init_len = init_bytes.len() as u64;
        let sidx_len = sidx_bytes.len() as u64;
        let mut cursor = init_len + sidx_len;
        let mut segments = Vec::with_capacity(inputs.len());
        let mut tfras: Vec<TrackFragmentRandomAccessBox> = track_ids
            .iter()
            .map(|&tid| TrackFragmentRandomAccessBox {
                full_header: FullBoxHeader::new(1, 0),
                track_id: tid,
                length_size_of_traf_num: 0,
                length_size_of_trun_num: 0,
                length_size_of_sample_num: 0,
                entries: Vec::new(),
            })
            .collect();

        for seg in inputs {
            let byte_offset = cursor;
            let byte_len = seg.raw_moof_mdat.len() as u64;
            let seg_time = u64::from(timescale)
                .saturating_mul(seg.start_ns)
                .checked_div(1_000_000_000)
                .unwrap_or(0);
            if seg.independent {
                for tfra in &mut tfras {
                    tfra.entries.push(TrackFragmentRandomAccessEntry {
                        time: seg_time,
                        moof_offset: byte_offset,
                        traf_number: 1,
                        trun_number: 1,
                        sample_number: 1,
                    });
                }
            }
            segments.push(VodSegmentRange {
                start_ns: seg.start_ns,
                duration_ns: seg.duration_ns,
                independent: seg.independent,
                byte_offset,
                byte_len,
            });
            cursor += byte_len;
        }

        let mfra = MovieFragmentRandomAccessBox {
            tfras,
            mfro: Some(MovieFragmentRandomAccessOffsetBox {
                full_header: FullBoxHeader::new(0, 0),
                size: 0,
            }),
        };
        let mfra_bytes = encode_box(FourCC::MFRA, &mfra)?;

        let total_size = cursor as usize + mfra_bytes.len();
        let mut out = BytesMut::with_capacity(total_size);
        out.extend_from_slice(&init_bytes);
        out.extend_from_slice(&sidx_bytes);
        for seg in inputs {
            out.extend_from_slice(&seg.raw_moof_mdat);
        }
        out.extend_from_slice(&mfra_bytes);

        Ok(VodArchiveOutput {
            bytes: out.freeze(),
            init_range: (0, init_len - 1),
            index_range: (init_len, init_len + sidx_len - 1),
            segments,
            duration_ns: total_dur_ns,
        })
    }
}

fn extract_moov_track_ids(init_bytes: &[u8]) -> Mp4AdapterResult<Vec<u32>> {
    let mut slice = Bytes::copy_from_slice(init_bytes);
    while !slice.is_empty() {
        let (hdr, rest) = BoxHeader::decode_prefix(slice.clone())?;
        let payload_len = hdr.payload_size.ok_or(Mp4AdapterError::MissingMoov)? as usize;
        if rest.len() < payload_len {
            return Err(Mp4AdapterError::MissingMoov);
        }
        if hdr.box_type == FourCC::MOOV {
            let moov = MovieBox::decode_exact(rest.slice(..payload_len))?;
            return Ok(moov.tracks.iter().map(|t| t.tkhd.track_id).collect());
        }
        slice = rest.slice(payload_len..);
    }
    Err(Mp4AdapterError::MissingMoov)
}

/// Generate an HLS VOD `#EXT-X-BYTERANGE` playlist referencing a single-file archive.
pub fn build_hls_byterange_vod_playlist(media_uri: &str, archive: &VodArchiveOutput) -> String {
    let target_dur = archive
        .segments
        .iter()
        .map(|s| (s.duration_ns as f64 / 1_000_000_000.0).ceil() as u64)
        .max()
        .unwrap_or(1)
        .max(1);
    let init_len = archive.init_range.1 - archive.init_range.0 + 1;
    let init_off = archive.init_range.0;

    let mut out = String::new();
    let _ = writeln!(out, "#EXTM3U");
    let _ = writeln!(out, "#EXT-X-VERSION:7");
    let _ = writeln!(out, "#EXT-X-TARGETDURATION:{target_dur}");
    let _ = writeln!(out, "#EXT-X-MEDIA-SEQUENCE:0");
    let _ = writeln!(out, "#EXT-X-PLAYLIST-TYPE:VOD");
    let _ = writeln!(out, "#EXT-X-INDEPENDENT-SEGMENTS");
    let _ = writeln!(
        out,
        "#EXT-X-MAP:URI=\"{media_uri}\",BYTERANGE=\"{init_len}@{init_off}\""
    );
    for seg in &archive.segments {
        let dur_s = (seg.duration_ns as f64) / 1_000_000_000.0;
        let _ = writeln!(out, "#EXTINF:{dur_s:.6},");
        let _ = writeln!(out, "#EXT-X-BYTERANGE:{}@{}", seg.byte_len, seg.byte_offset);
        let _ = writeln!(out, "{media_uri}");
    }
    let _ = writeln!(out, "#EXT-X-ENDLIST");
    out
}

/// Generate a static ISO/IEC 23009-1 On-Demand DASH MPD using `<SegmentBase indexRange="...">`.
pub fn build_dash_segment_base_mpd(
    media_uri: &str,
    codecs: Option<&str>,
    mime_type: &str,
    archive: &VodArchiveOutput,
) -> String {
    let dur_s = (archive.duration_ns as f64) / 1_000_000_000.0;
    let total_bytes = archive.bytes.len() as u64;
    let bw = if dur_s > 0.0 {
        ((total_bytes as f64) * 8.0 / dur_s).round() as u64
    } else {
        1_000_000
    };
    let codecs_attr = codecs
        .map(|c| format!(" codecs=\"{c}\""))
        .unwrap_or_default();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\" type=\"static\" profiles=\"urn:mpeg:dash:profile:isoff-on-demand:2011\" minBufferTime=\"PT2S\" mediaPresentationDuration=\"PT{dur_s:.3}S\">\n\
  <Period id=\"p0\" start=\"PT0S\">\n\
    <AdaptationSet id=\"1\" mimeType=\"{mime_type}\" segmentAlignment=\"true\" startWithSAP=\"1\">\n\
      <Representation id=\"r0\" bandwidth=\"{bw}\"{codecs_attr}>\n\
        <BaseURL>{media_uri}</BaseURL>\n\
        <SegmentBase indexRange=\"{}-{}\" indexRangeExact=\"true\">\n\
          <Initialization range=\"{}-{}\"/>\n\
        </SegmentBase>\n\
      </Representation>\n\
    </AdaptationSet>\n\
  </Period>\n\
</MPD>\n",
        archive.index_range.0, archive.index_range.1, archive.init_range.0, archive.init_range.1,
    )
}
