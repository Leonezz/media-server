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
use wire_codec::{ByteWriter, WireEncode};

use super::{MOVIE_TIMESCALE, MuxAudioConfig, MuxVideoConfig, VIDEO_TIMESCALE};
use crate::errors::{Mp4AdapterError, Mp4AdapterResult};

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
    }
}

pub(super) struct PreparedTraf {
    pub(super) traf: TrackFragmentBox,
    pub(super) payload_len: usize,
}

pub fn encode_styp_box() -> Mp4AdapterResult<Bytes> {
    let styp = mp4_formats::boxes::SegmentTypeBox {
        major_brand: FourCC::MSDH,
        minor_version: 0,
        compatible_brands: vec![FourCC::MSDH, FourCC::MSIX, FourCC::CMFC],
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
) -> Mp4AdapterResult<(Bytes, Option<u32>, Option<u32>)> {
    let mut tracks = Vec::new();
    let mut trexs = Vec::new();
    let mut next_track_id = 1u32;
    let mut video_track_id = None;
    let mut audio_track_id = None;

    if let Some(vcfg) = video_cfg {
        let tid = next_track_id;
        next_track_id += 1;
        video_track_id = Some(tid);
        tracks.push(TrackBox {
            tkhd: TrackHeaderBox::default_video(
                tid,
                vcfg.width.min(u32::from(u16::MAX)) as u16,
                vcfg.height.min(u32::from(u16::MAX)) as u16,
                0,
            ),
            tref: None,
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
                    stbl: empty_sample_table(vcfg.entry.clone()),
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
        tracks.push(TrackBox {
            tkhd: TrackHeaderBox::default_audio(tid, 0),
            tref: None,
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
                    stbl: empty_sample_table(acfg.entry.clone()),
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
        pssh: Vec::new(),
    };
    let moov_bytes = encode_box(FourCC::MOOV, &moov)?;

    let mut init_buf = BytesMut::with_capacity(ftyp_bytes.len() + moov_bytes.len());
    init_buf.extend_from_slice(&ftyp_bytes);
    init_buf.extend_from_slice(&moov_bytes);
    Ok((init_buf.freeze(), video_track_id, audio_track_id))
}

pub(super) fn encode_fmp4_fragment(
    sequence_number: u32,
    mut prepared: Vec<PreparedTraf>,
    mdat_payload: &[u8],
) -> Mp4AdapterResult<Bytes> {
    let dummy_moof = MovieFragmentBox {
        mfhd: MovieFragmentHeaderBox {
            full_header: FullBoxHeader::new(0, 0),
            sequence_number,
        },
        pssh: Vec::new(),
        trafs: prepared.iter().map(|p| p.traf.clone()).collect(),
    };
    let dummy_bytes = encode_box(FourCC::MOOF, &dummy_moof)?;
    let moof_len = dummy_bytes.len();
    let mdat_header_size = if mdat_payload.len() + 8 > u32::MAX as usize {
        16usize
    } else {
        8usize
    };

    let mut running_offset = moof_len + mdat_header_size;
    for entry in &mut prepared {
        let off = i32::try_from(running_offset).map_err(|_| {
            Mp4AdapterError::InvalidFragment("fMP4 fragment moof+offset exceeds i32".to_owned())
        })?;
        entry.traf.truns[0].data_offset = Some(off);
        running_offset += entry.payload_len;
    }

    let final_moof = MovieFragmentBox {
        mfhd: MovieFragmentHeaderBox {
            full_header: FullBoxHeader::new(0, 0),
            sequence_number,
        },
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

    let mut out = BytesMut::with_capacity(moof_bytes.len() + mdat_header_size + mdat_payload.len());
    out.extend_from_slice(&moof_bytes);
    if mdat_header_size == 16 {
        let mut hdr = [0u8; 16];
        hdr[0..4].copy_from_slice(&1u32.to_be_bytes());
        hdr[4..8].copy_from_slice(FourCC::MDAT.as_bytes());
        hdr[8..16].copy_from_slice(&((16 + mdat_payload.len()) as u64).to_be_bytes());
        out.extend_from_slice(&hdr);
    } else {
        let mut hdr_buf = BytesMut::with_capacity(8);
        BoxHeader {
            box_type: FourCC::MDAT,
            user_type: None,
            header_size: 8,
            payload_size: Some(mdat_payload.len() as u64),
        }
        .encode(&mut ByteWriter::new(&mut hdr_buf))?;
        out.extend_from_slice(&hdr_buf);
    }
    out.extend_from_slice(mdat_payload);
    Ok(out.freeze())
}
