//! Single-file CMAF VOD archive builder (`[ftyp+moov][sidx][emsg+moof+mdat...][mfra]`).
//!
//! HLS/DASH VOD manifests are rendered by the HTTP server layer using `hls-formats` and
//! `dash-formats` so URL escaping and XML/M3U8 validation stay strictly outside the adapter layer.

use bytes::{Bytes, BytesMut};
use mp4_formats::{
    boxes::{
        MovieBox, MovieFragmentBox, MovieFragmentRandomAccessBox,
        MovieFragmentRandomAccessOffsetBox, SegmentIndexBox, SegmentIndexReference,
        TrackFragmentRandomAccessBox, TrackFragmentRandomAccessEntry,
    },
    fourcc::FourCC,
    header::{BoxHeader, FullBoxHeader, encode_box},
};
use wire_codec::WireDecode;

use crate::{
    cenc::{CencInitMetadata, CencTrackInfo},
    errors::{Mp4AdapterError, Mp4AdapterResult},
};

/// Real track identity and `mdhd` timescale extracted from a `moov` box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VodTrackInfo {
    pub track_id: u32,
    pub timescale: u32,
}

/// Extracted `moof` location and per-track 1-based `traf` indices for a single VOD segment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VodSegmentMoofInfo {
    /// Byte offset of the first `moof` box relative to the start of the segment bytes (skips leading `emsg`).
    pub first_moof_rel_offset: u64,
    /// `(track_id, 1-based traf_number)` pairs inside the segment's first `moof`.
    pub traf_numbers: Vec<(u32, u32)>,
}

/// Compact metadata describing a single segment appended to a streaming VOD archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VodSegmentMeta {
    pub start_ns: u64,
    pub duration_ns: u64,
    pub independent: bool,
    pub byte_len: u64,
    pub moof: VodSegmentMoofInfo,
}

/// Input segment slice for in-memory [`CmafVodArchive::finalize`].
#[derive(Debug, Clone)]
pub struct VodSegmentInput {
    pub start_ns: u64,
    pub duration_ns: u64,
    pub independent: bool,
    /// Segment bytes (`[emsg...][moof][mdat...]`, without leading `styp`).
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

/// Non-secret CENC metadata extracted from an encrypted VOD initialization segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VodCencInfo {
    pub init: CencInitMetadata,
    pub constant_iv: Option<[u8; 16]>,
}

/// Precomputed layout boxes and ranges for streaming a finalized single-file VOD archive to disk.
#[derive(Debug, Clone)]
pub struct VodArchiveLayout {
    pub sidx_bytes: Bytes,
    pub mfra_bytes: Bytes,
    /// Inclusive `[start, end]` range covering `ftyp + moov`.
    pub init_range: (u64, u64),
    /// Inclusive `[start, end]` range covering the top-level `sidx` box.
    pub index_range: (u64, u64),
    pub segments: Vec<VodSegmentRange>,
    pub duration_ns: u64,
    pub total_bytes: u64,
    pub cenc: Option<VodCencInfo>,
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
    pub cenc: Option<VodCencInfo>,
}

/// Builder converting live CMAF segments into a random-access single-file VOD archive.
pub struct CmafVodArchive;

impl CmafVodArchive {
    /// Compute `sidx`, `mfra`, and exact byte ranges from compact segment metadata without
    /// buffering segment media payloads in RAM.
    pub fn prepare_layout(
        init_bytes: &[u8],
        metas: &[VodSegmentMeta],
    ) -> Mp4AdapterResult<VodArchiveLayout> {
        if init_bytes.is_empty() {
            return Err(Mp4AdapterError::MissingMoov);
        }
        if metas.is_empty() {
            return Err(Mp4AdapterError::InvalidFragment(
                "cannot finalize VOD archive with zero segments".to_owned(),
            ));
        }
        let (tracks, cenc) = extract_moov_metadata(init_bytes)?;
        let ref_track = tracks
            .first()
            .copied()
            .ok_or(Mp4AdapterError::MissingMoov)?;
        let ref_scale = ref_track.timescale.max(1);

        let mut references = Vec::with_capacity(metas.len());
        let mut total_dur_ns = 0u64;
        for seg in metas {
            let sz = u32::try_from(seg.byte_len).map_err(|_| {
                Mp4AdapterError::InvalidFragment("VOD segment exceeds u32 size".to_owned())
            })?;
            let sub_dur = scale_ns_to_ticks(seg.duration_ns, ref_scale).max(1);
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

        let sidx = SegmentIndexBox {
            full_header: FullBoxHeader::new(1, 0),
            reference_id: ref_track.track_id,
            timescale: ref_scale,
            earliest_presentation_time: scale_ns_to_ticks(metas[0].start_ns, ref_scale),
            first_offset: 0,
            references,
        };
        let sidx_bytes = encode_box(FourCC::SIDX, &sidx)?;

        let init_len = init_bytes.len() as u64;
        let sidx_len = sidx_bytes.len() as u64;
        let mut cursor = init_len.checked_add(sidx_len).ok_or_else(|| {
            Mp4AdapterError::InvalidFragment("VOD archive offset overflow".into())
        })?;
        let mut segments = Vec::with_capacity(metas.len());
        let mut tfras: Vec<(u32, TrackFragmentRandomAccessBox)> = tracks
            .iter()
            .map(|t| {
                (
                    t.timescale.max(1),
                    TrackFragmentRandomAccessBox {
                        full_header: FullBoxHeader::new(1, 0),
                        track_id: t.track_id,
                        length_size_of_traf_num: 0,
                        length_size_of_trun_num: 0,
                        length_size_of_sample_num: 0,
                        entries: Vec::new(),
                    },
                )
            })
            .collect();

        for seg in metas {
            let byte_offset = cursor;
            let byte_len = seg.byte_len;
            if seg.independent {
                let moof_offset = byte_offset
                    .checked_add(seg.moof.first_moof_rel_offset)
                    .ok_or_else(|| {
                        Mp4AdapterError::InvalidFragment("VOD moof offset overflow".into())
                    })?;
                for (scale, tfra) in &mut tfras {
                    if let Some(&(_, traf_number)) = seg
                        .moof
                        .traf_numbers
                        .iter()
                        .find(|&&(tid, _)| tid == tfra.track_id)
                    {
                        let seg_time = scale_ns_to_ticks(seg.start_ns, *scale);
                        tfra.entries.push(TrackFragmentRandomAccessEntry {
                            time: seg_time,
                            moof_offset,
                            traf_number,
                            trun_number: 1,
                            sample_number: 1,
                        });
                    }
                }
            }
            segments.push(VodSegmentRange {
                start_ns: seg.start_ns,
                duration_ns: seg.duration_ns,
                independent: seg.independent,
                byte_offset,
                byte_len,
            });
            cursor = cursor.checked_add(byte_len).ok_or_else(|| {
                Mp4AdapterError::InvalidFragment("VOD archive size overflow".into())
            })?;
        }

        let mut final_tfras = Vec::with_capacity(tfras.len());
        for (_, mut tfra) in tfras {
            let max_traf = tfra
                .entries
                .iter()
                .map(|e| e.traf_number)
                .max()
                .unwrap_or(1);
            tfra.length_size_of_traf_num = min_length_size_minus_one(max_traf);
            final_tfras.push(tfra);
        }

        let mfra = MovieFragmentRandomAccessBox {
            tfras: final_tfras,
            mfro: Some(MovieFragmentRandomAccessOffsetBox {
                full_header: FullBoxHeader::new(0, 0),
                size: 0,
            }),
        };
        let mfra_bytes = encode_box(FourCC::MFRA, &mfra)?;
        let total_bytes = cursor
            .checked_add(mfra_bytes.len() as u64)
            .ok_or_else(|| Mp4AdapterError::InvalidFragment("VOD archive size overflow".into()))?;

        Ok(VodArchiveLayout {
            sidx_bytes,
            mfra_bytes,
            init_range: (0, init_len - 1),
            index_range: (init_len, init_len + sidx_len - 1),
            segments,
            duration_ns: total_dur_ns,
            total_bytes,
            cenc,
        })
    }

    pub fn finalize(
        init_bytes: Bytes,
        inputs: &[VodSegmentInput],
    ) -> Mp4AdapterResult<VodArchiveOutput> {
        let mut metas = Vec::with_capacity(inputs.len());
        for seg in inputs {
            let moof = inspect_segment_moof(&seg.raw_moof_mdat)?;
            metas.push(VodSegmentMeta {
                start_ns: seg.start_ns,
                duration_ns: seg.duration_ns,
                independent: seg.independent,
                byte_len: seg.raw_moof_mdat.len() as u64,
                moof,
            });
        }
        let layout = Self::prepare_layout(&init_bytes, &metas)?;
        let total_size = usize::try_from(layout.total_bytes).map_err(|_| {
            Mp4AdapterError::InvalidFragment("VOD archive exceeds platform memory".into())
        })?;
        let mut out = BytesMut::with_capacity(total_size);
        out.extend_from_slice(&init_bytes);
        out.extend_from_slice(&layout.sidx_bytes);
        for seg in inputs {
            out.extend_from_slice(&seg.raw_moof_mdat);
        }
        out.extend_from_slice(&layout.mfra_bytes);
        Ok(VodArchiveOutput {
            bytes: out.freeze(),
            init_range: layout.init_range,
            index_range: layout.index_range,
            segments: layout.segments,
            duration_ns: layout.duration_ns,
            cenc: layout.cenc,
        })
    }
}

/// Inspect a segment's leading boxes (skipping `emsg` / `free` / `skip`) to find the first `moof`
/// relative offset and each track's real 1-based `traf_number`.
pub fn inspect_segment_moof(segment_bytes: &[u8]) -> Mp4AdapterResult<VodSegmentMoofInfo> {
    let mut slice = Bytes::copy_from_slice(segment_bytes);
    let mut offset = 0u64;
    while !slice.is_empty() {
        let (hdr, rest) = BoxHeader::decode_prefix(slice.clone())?;
        let payload_len = hdr
            .payload_size
            .and_then(|v| usize::try_from(v).ok())
            .filter(|&n| n <= rest.len())
            .ok_or_else(|| {
                Mp4AdapterError::InvalidFragment("truncated box in VOD segment".to_owned())
            })?;
        if hdr.box_type == FourCC::MOOF {
            let moof = MovieFragmentBox::decode_exact(rest.slice(..payload_len))?;
            let traf_numbers = moof
                .trafs
                .iter()
                .enumerate()
                .map(|(idx, traf)| (traf.tfhd.track_id, (idx as u32) + 1))
                .collect();
            return Ok(VodSegmentMoofInfo {
                first_moof_rel_offset: offset,
                traf_numbers,
            });
        }
        offset = offset
            .checked_add(hdr.header_size)
            .and_then(|v| v.checked_add(payload_len as u64))
            .ok_or_else(|| {
                Mp4AdapterError::InvalidFragment("VOD segment offset overflow".into())
            })?;
        slice = rest.slice(payload_len..);
    }
    Err(Mp4AdapterError::InvalidFragment(
        "VOD segment contains no moof box".to_owned(),
    ))
}

fn extract_moov_metadata(
    init_bytes: &[u8],
) -> Mp4AdapterResult<(Vec<VodTrackInfo>, Option<VodCencInfo>)> {
    let mut slice = Bytes::copy_from_slice(init_bytes);
    while !slice.is_empty() {
        let (hdr, rest) = BoxHeader::decode_prefix(slice.clone())?;
        let payload_len = hdr
            .payload_size
            .and_then(|v| usize::try_from(v).ok())
            .filter(|&n| n <= rest.len())
            .ok_or(Mp4AdapterError::MissingMoov)?;
        if hdr.box_type == FourCC::MOOV {
            let moov = MovieBox::decode_exact(rest.slice(..payload_len))?;
            let tracks = moov
                .tracks
                .iter()
                .map(|t| VodTrackInfo {
                    track_id: t.tkhd.track_id,
                    timescale: t.mdia.mdhd.timescale.get(),
                })
                .collect();
            let mut cenc = None;
            for trak in &moov.tracks {
                for entry in &trak.mdia.minf.stbl.stsd.entries {
                    if let Some(info) = CencTrackInfo::from_sample_entry(entry)? {
                        let mut pssh_boxes = Vec::with_capacity(moov.pssh.len());
                        for p in &moov.pssh {
                            pssh_boxes.push(encode_box(FourCC::PSSH, p)?);
                        }
                        let constant_iv = info
                            .constant_iv
                            .as_deref()
                            .and_then(|b| <[u8; 16]>::try_from(b).ok());
                        cenc = Some(VodCencInfo {
                            init: CencInitMetadata {
                                scheme: info.scheme,
                                kid: info.kid,
                                pssh_boxes,
                            },
                            constant_iv,
                        });
                        break;
                    }
                }
                if cenc.is_some() {
                    break;
                }
            }
            return Ok((tracks, cenc));
        }
        slice = rest.slice(payload_len..);
    }
    Err(Mp4AdapterError::MissingMoov)
}

fn scale_ns_to_ticks(ns: u64, timescale: u32) -> u64 {
    ((u128::from(ns).saturating_mul(u128::from(timescale))) / 1_000_000_000)
        .min(u128::from(u64::MAX)) as u64
}

fn min_length_size_minus_one(max_val: u32) -> u8 {
    if max_val <= u32::from(u8::MAX) {
        0
    } else if max_val <= u32::from(u16::MAX) {
        1
    } else if max_val <= 0x00FF_FFFF {
        2
    } else {
        3
    }
}
