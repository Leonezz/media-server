use std::num::NonZeroU32;

use bytes::{Bytes, BytesMut};
use mp4_formats::{
    boxes::{
        ChunkOffsetBox, EditBox, FileTypeBox, HandlerBox, MediaBox, MediaHeaderBox,
        MediaInformationBox, MovieBox, MovieExtendsBox, MovieExtendsHeaderBox, MovieFragmentBox,
        MovieFragmentHeaderBox, MovieHeaderBox, SampleDescriptionBox, SampleEntry, SampleFlags,
        SampleSizeBox, SampleSizeMode, SampleTableBox, SampleToChunkBox, TimeToSampleBox, TrackBox,
        TrackExtendsBox, TrackFragmentBox, TrackHeaderBox,
    },
    fourcc::FourCC,
    header::{BoxHeader, FullBoxHeader, encode_box},
};
use wire_codec::WireEncode;

use super::{MOVIE_TIMESCALE, MuxAudioConfig, MuxVideoConfig, VIDEO_TIMESCALE};
use crate::{
    cenc::CencProtectionConfig,
    errors::{Mp4AdapterError, Mp4AdapterResult},
};

fn empty_sample_table(entry: SampleEntry) -> SampleTableBox {
    SampleTableBox {
        stsd: SampleDescriptionBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: vec![entry],
        },
        stts: TimeToSampleBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: Vec::new(),
        },
        ctts: None,
        stsc: SampleToChunkBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: Vec::new(),
        },
        stsz: SampleSizeBox {
            full_header: FullBoxHeader::new(0, 0),
            mode: SampleSizeMode::Variable(Vec::new()),
        },
        stco: ChunkOffsetBox {
            full_header: FullBoxHeader::new(0, 0),
            offsets: Vec::new(),
        },
        stss: None,
        sdtp: None,
        sbgp: Vec::new(),
        sgpd: Vec::new(),
        saiz: Vec::new(),
        saio: Vec::new(),
        senc: None,
    }
}

pub(crate) struct PreparedTraf {
    pub(crate) traf: TrackFragmentBox,
    pub(crate) payload_len: usize,
}

pub fn encode_styp_box() -> Mp4AdapterResult<Bytes> {
    segment_type(vec![FourCC::MSDH, FourCC::MSIX, FourCC::CMFC])
}

/// A general ISO BMFF DASH segment. There is no sidx in this live window,
/// so the indexed media segment brand (msix) would be incorrect.
pub fn encode_isoff_styp_box() -> Mp4AdapterResult<Bytes> {
    segment_type(vec![FourCC::MSDH])
}

fn segment_type(compatible_brands: Vec<FourCC>) -> Mp4AdapterResult<Bytes> {
    let styp = mp4_formats::boxes::SegmentTypeBox {
        major_brand: FourCC::MSDH,
        minor_version: 0,
        compatible_brands,
    };
    Ok(encode_box(FourCC::STYP, &styp)?)
}

pub(super) struct InitEdits {
    pub(super) movie_scale: NonZeroU32,
    pub(super) video: Option<EditBox>,
    pub(super) audio: Option<EditBox>,
}

impl Default for InitEdits {
    fn default() -> Self {
        Self {
            movie_scale: NonZeroU32::new(MOVIE_TIMESCALE).expect("non-zero"),
            video: None,
            audio: None,
        }
    }
}

pub(super) fn build_fragmented_init_segment(
    video_cfg: Option<&MuxVideoConfig>,
    audio_cfg: Option<&MuxAudioConfig>,
    compatible_brands: &[FourCC],
    edits: InitEdits,
    cenc: Option<&CencProtectionConfig>,
) -> Mp4AdapterResult<(Bytes, Option<u32>, Option<u32>)> {
    let mut tracks = Vec::new();
    let mut trexs = Vec::new();
    let mut next_track_id = 1u32;
    let mut video_track_id = None;
    let mut audio_track_id = None;

    if let Some(vcfg) = video_cfg {
        if cenc.is_some()
            && !matches!(
                vcfg.codec,
                codec_common::video::VideoCodecCommon::AVC
                    | codec_common::video::VideoCodecCommon::HEVC
            )
        {
            return Err(Mp4AdapterError::UnsupportedCodec(format!(
                "CENC is not supported for video codec {:?}",
                vcfg.codec
            )));
        }
        let tid = next_track_id;
        next_track_id += 1;
        video_track_id = Some(tid);
        let entry = match cenc {
            Some(cfg) => {
                vcfg.entry
                    .into_encrypted(cfg.scheme.fourcc(), 0x0001_0000, cfg.to_tenc(true))?
            }
            None => vcfg.entry.clone(),
        };
        tracks.push(TrackBox {
            tkhd: TrackHeaderBox::default_video(
                tid,
                vcfg.width.min(u32::from(u16::MAX)) as u16,
                vcfg.height.min(u32::from(u16::MAX)) as u16,
                0,
            ),
            tref: None,
            trgr: None,
            edts: edits.video,
            mdia: MediaBox {
                mdhd: MediaHeaderBox {
                    full_header: FullBoxHeader::new(0, 0),
                    timescale: NonZeroU32::new(VIDEO_TIMESCALE).expect("non-zero"),
                    duration: 0,
                    ..MediaHeaderBox::default()
                },
                hdlr: HandlerBox::video("VideoHandler"),
                minf: MediaInformationBox {
                    media_header: None,
                    dinf: None,
                    stbl: empty_sample_table(entry),
                },
            },
            udta: None,
            meta: None,
        });
        trexs.push(TrackExtendsBox {
            full_header: FullBoxHeader::new(0, 0),
            track_id: tid,
            default_sample_description_index: 1,
            default_sample_duration: super::timing::Cadence::default().step_ticks(VIDEO_TIMESCALE),
            default_sample_size: 0,
            default_sample_flags: SampleFlags::non_sync(),
        });
    }

    if let Some(acfg) = audio_cfg {
        let tid = next_track_id;
        next_track_id += 1;
        audio_track_id = Some(tid);
        let entry = match cenc {
            Some(cfg) => {
                acfg.entry
                    .into_encrypted(cfg.scheme.fourcc(), 0x0001_0000, cfg.to_tenc(false))?
            }
            None => acfg.entry.clone(),
        };
        tracks.push(TrackBox {
            tkhd: TrackHeaderBox::default_audio(tid, 0),
            tref: None,
            trgr: None,
            edts: edits.audio,
            mdia: MediaBox {
                mdhd: MediaHeaderBox {
                    full_header: FullBoxHeader::new(0, 0),
                    timescale: acfg.timescale,
                    duration: 0,
                    ..MediaHeaderBox::default()
                },
                hdlr: HandlerBox::audio("SoundHandler"),
                minf: MediaInformationBox {
                    media_header: None,
                    dinf: None,
                    stbl: empty_sample_table(entry),
                },
            },
            udta: None,
            meta: None,
        });
        trexs.push(TrackExtendsBox {
            full_header: FullBoxHeader::new(0, 0),
            track_id: tid,
            default_sample_description_index: 1,
            default_sample_duration: acfg.default_sample_ticks.max(1),
            default_sample_size: 0,
            default_sample_flags: SampleFlags::keyframe(),
        });
    }

    if tracks.is_empty() {
        return Err(Mp4AdapterError::NoSupportedTracks);
    }

    let ftyp = FileTypeBox {
        major_brand: FourCC::ISO5,
        minor_version: 0x200,
        compatible_brands: compatible_brands.to_vec(),
    };
    let ftyp_bytes = encode_box(FourCC::FTYP, &ftyp)?;

    let moov = MovieBox {
        mvhd: MovieHeaderBox {
            timescale: edits.movie_scale,
            duration: 0,
            next_track_id,
            ..MovieHeaderBox::default()
        },
        tracks,
        mvex: Some(MovieExtendsBox {
            mehd: Some(MovieExtendsHeaderBox {
                full_header: FullBoxHeader::new(0, 0),
                fragment_duration: 0,
            }),
            trexs,
            leva: None,
            treps: Vec::new(),
        }),
        udta: None,
        meta: None,
        pssh: cenc.map_or_else(Vec::new, |cfg| cfg.pssh.clone()),
    };
    let moov_bytes = encode_box(FourCC::MOOV, &moov)?;

    let mut init_buf = BytesMut::with_capacity(ftyp_bytes.len() + moov_bytes.len());
    init_buf.extend_from_slice(&ftyp_bytes);
    init_buf.extend_from_slice(&moov_bytes);
    Ok((init_buf.freeze(), video_track_id, audio_track_id))
}

fn find_child_box_offset(mut bytes: &[u8], target: FourCC) -> Option<usize> {
    let mut offset = 0usize;
    while bytes.len() >= 8 {
        let sz = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        let cc = FourCC::new([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if cc == target {
            return Some(offset);
        }
        if sz < 8 || sz > bytes.len() {
            return None;
        }
        offset += sz;
        bytes = &bytes[sz..];
    }
    None
}

pub(crate) fn encode_fmp4_fragment(
    sequence_number: u32,
    prepared: Vec<PreparedTraf>,
    mdat_payload: &[u8],
) -> Mp4AdapterResult<Bytes> {
    let mut out = encode_fmp4_header(
        sequence_number,
        prepared,
        mdat_payload.len(),
        mdat_payload.len(),
    )?;
    out.extend_from_slice(mdat_payload);
    Ok(out.freeze())
}

/// The same offset calculation serves full fragments and scatter/gather
/// delivery of a single track. Only local muxing reserves a payload tail.
pub(crate) fn encode_fmp4_header(
    sequence_number: u32,
    mut prepared: Vec<PreparedTraf>,
    payload_len: usize,
    reserve_tail: usize,
) -> Mp4AdapterResult<BytesMut> {
    let mfhd = MovieFragmentHeaderBox {
        full_header: FullBoxHeader::new(0, 0),
        sequence_number,
    };
    let dummy_moof = MovieFragmentBox {
        mfhd,
        pssh: Vec::new(),
        trafs: prepared.iter().map(|p| p.traf.clone()).collect(),
    };
    let dummy_bytes = encode_box(FourCC::MOOF, &dummy_moof)?;
    let moof_len = dummy_bytes.len();
    let mdat_header = BoxHeader {
        box_type: FourCC::MDAT,
        user_type: None,
        header_size: 8,
        payload_size: Some(payload_len as u64),
    }
    .encode_to_bytes()?;

    let mut traf_cursor = 8 + encode_box(FourCC::MFHD, &mfhd)?.len();
    let mut running_offset = moof_len + mdat_header.len();
    for entry in &mut prepared {
        let traf_bytes = encode_box(FourCC::TRAF, &entry.traf)?;
        if entry.traf.senc.is_some()
            && let Some(saio) = entry.traf.saio.first_mut()
            && let Some(off_slot) = saio.offsets.first_mut()
            && let Some(senc_rel) = find_child_box_offset(&traf_bytes[8..], FourCC::SENC)
        {
            // Point from start of `moof` directly to the first IV/subsample byte after
            // `senc` box header (8B) + FullBoxHeader (4B) + sample_count (4B).
            *off_slot = (traf_cursor + 8 + senc_rel + 16) as u64;
        }
        traf_cursor += traf_bytes.len();
        let off = i32::try_from(running_offset).map_err(|_| {
            Mp4AdapterError::InvalidFragment("fMP4 fragment moof+offset exceeds i32".to_owned())
        })?;
        entry.traf.truns[0].data_offset = Some(off);
        running_offset += entry.payload_len;
    }

    let final_moof = MovieFragmentBox {
        mfhd,
        pssh: Vec::new(),
        trafs: prepared.into_iter().map(|p| p.traf).collect(),
    };
    let moof_bytes = encode_box(FourCC::MOOF, &final_moof)?;
    if moof_bytes.len() != moof_len {
        return Err(Mp4AdapterError::InvalidFragment(format!(
            "fMP4 moof encoded size mismatch: {} != {}",
            moof_bytes.len(),
            moof_len
        )));
    }

    let mut out = BytesMut::with_capacity(moof_bytes.len() + mdat_header.len() + reserve_tail);
    out.extend_from_slice(&moof_bytes);
    out.extend_from_slice(&mdat_header);
    Ok(out)
}
