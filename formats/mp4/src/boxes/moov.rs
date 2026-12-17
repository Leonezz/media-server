use bytes::{Buf, BytesMut};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireInspectWith, WireSchema,
};

use crate::{
    boxes::{
        DataInformationBox, EditListBox, HandlerBox, HandlerType, HintMediaHeaderBox,
        MediaHeaderBox, MediaHeaderVariant, MetaBox, MovieExtendsBox, MovieHeaderBox,
        NullMediaHeaderBox, ProtectionSystemSpecificHeaderBox, SampleDependencyTypeBox,
        SampleDescriptionBox, SampleGroupDescriptionBox, SampleSizeBox, SampleToChunkBox,
        SampleToGroupBox, SoundMediaHeaderBox, SubtitleMediaHeaderBox, SyncSampleBox,
        TimeToSampleBox, TrackHeaderBox, TrackReferenceBox, UserDataBox, VideoMediaHeaderBox,
        sample_table::{ChunkOffsetBox, CompactSampleSizeBox, CompositionOffsetBox},
    },
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{decode_child_boxes, encode_box, encode_raw_box, finish_exact_sub},
};

/// ISO/IEC 14496-12 §8.6.5 `EditBox` (`edts`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "edts")]
#[wire_scope(child_box)]
#[wire_scope(box_header)]
#[wire_scope(box_payload)]
#[wire_transient(unknown_box)]
pub struct EditBox {
    pub elst: EditListBox,
}

impl WireInspect for EditBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut elst = None;
        decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
            if hdr.box_type == FourCC::ELST && elst.is_none() {
                let parsed = sub.scope(f.elst, EditListBox::decode_wire)?;
                finish_exact_sub(sub)?;
                elst = Some(parsed);
            } else {
                sub.advance(f.unknown_box, sub.remaining())?;
            }
            Ok(())
        })?;
        let elst = elst.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::EDTS,
            child: FourCC::ELST,
        })?;
        Ok(Self { elst })
    }
}

impl WireDecode for EditBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for EditBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_slice(&encode_box(FourCC::ELST, &self.elst)?);
        Ok(())
    }
}

/// ISO/IEC 14496-12 §8.5.1 `SampleTableBox` (`stbl`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "stbl")]
#[wire_scope(child_box)]
#[wire_scope(box_header)]
#[wire_scope(box_payload)]
#[wire_scope(stz2)]
#[wire_transient(unknown_box)]
pub struct SampleTableBox {
    pub stsd: SampleDescriptionBox,
    pub stts: TimeToSampleBox,
    pub ctts: Option<CompositionOffsetBox>,
    pub stsc: SampleToChunkBox,
    pub stsz: SampleSizeBox,
    pub stco: ChunkOffsetBox,
    pub stss: Option<SyncSampleBox>,
    pub sdtp: Option<SampleDependencyTypeBox>,
    pub sbgp: Vec<SampleToGroupBox>,
    pub sgpd: Vec<SampleGroupDescriptionBox>,
}

impl WireInspect for SampleTableBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut stsd = None;
        let mut stts = None;
        let mut ctts = None;
        let mut stsc = None;
        let mut stsz = None;
        let mut stco = None;
        let mut stss = None;
        let mut sdtp = None;
        let mut sbgp = Vec::new();
        let mut sgpd = Vec::new();

        decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
            let t = hdr.box_type;
            if t == FourCC::STSD && stsd.is_none() {
                let parsed = sub.scope(f.stsd, SampleDescriptionBox::decode_wire)?;
                finish_exact_sub(sub)?;
                stsd = Some(parsed);
            } else if t == FourCC::STTS && stts.is_none() {
                let parsed = sub.scope(f.stts, TimeToSampleBox::decode_wire)?;
                finish_exact_sub(sub)?;
                stts = Some(parsed);
            } else if t == FourCC::CTTS && ctts.is_none() {
                let parsed = sub.scope(f.ctts, CompositionOffsetBox::decode_wire)?;
                finish_exact_sub(sub)?;
                ctts = Some(parsed);
            } else if t == FourCC::STSC && stsc.is_none() {
                let parsed = sub.scope(f.stsc, SampleToChunkBox::decode_wire)?;
                finish_exact_sub(sub)?;
                stsc = Some(parsed);
            } else if t == FourCC::STSZ && stsz.is_none() {
                let parsed = sub.scope(f.stsz, SampleSizeBox::decode_wire)?;
                finish_exact_sub(sub)?;
                stsz = Some(parsed);
            } else if t == FourCC::STZ2 && stsz.is_none() {
                let compact = sub.scope(f.stz2, CompactSampleSizeBox::decode_wire)?;
                finish_exact_sub(sub)?;
                stsz = Some(compact.into_sample_size_box());
            } else if t == FourCC::STCO && stco.is_none() {
                let parsed = sub.scope(f.stco, |sc| ChunkOffsetBox::decode_wire_with(sc, false))?;
                finish_exact_sub(sub)?;
                stco = Some(parsed);
            } else if t == FourCC::CO64 && stco.is_none() {
                let parsed = sub.scope(f.stco, |sc| ChunkOffsetBox::decode_wire_with(sc, true))?;
                finish_exact_sub(sub)?;
                stco = Some(parsed);
            } else if t == FourCC::STSS && stss.is_none() {
                let parsed = sub.scope(f.stss, SyncSampleBox::decode_wire)?;
                finish_exact_sub(sub)?;
                stss = Some(parsed);
            } else if t == FourCC::SDTP && sdtp.is_none() {
                let parsed = sub.scope(f.sdtp, SampleDependencyTypeBox::decode_wire)?;
                finish_exact_sub(sub)?;
                sdtp = Some(parsed);
            } else if t == FourCC::SBGP {
                let idx = sbgp.len() as u32;
                let parsed = sub.scope_indexed(f.sbgp, idx, SampleToGroupBox::decode_wire)?;
                finish_exact_sub(sub)?;
                sbgp.push(parsed);
            } else if t == FourCC::SGPD {
                let idx = sgpd.len() as u32;
                let parsed =
                    sub.scope_indexed(f.sgpd, idx, SampleGroupDescriptionBox::decode_wire)?;
                finish_exact_sub(sub)?;
                sgpd.push(parsed);
            } else {
                sub.advance(f.unknown_box, sub.remaining())?;
            }
            Ok(())
        })?;

        let stsd = stsd.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::STBL,
            child: FourCC::STSD,
        })?;
        let stts = stts.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::STBL,
            child: FourCC::STTS,
        })?;
        let stsc = stsc.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::STBL,
            child: FourCC::STSC,
        })?;
        let stsz = stsz.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::STBL,
            child: FourCC::STSZ,
        })?;
        let stco = stco.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::STBL,
            child: FourCC::STCO,
        })?;

        Ok(Self {
            stsd,
            stts,
            ctts,
            stsc,
            stsz,
            stco,
            stss,
            sdtp,
            sbgp,
            sgpd,
        })
    }
}

impl WireDecode for SampleTableBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SampleTableBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_slice(&encode_box(FourCC::STSD, &self.stsd)?);
        writer.write_slice(&encode_box(FourCC::STTS, &self.stts)?);
        if let Some(ctts) = &self.ctts {
            writer.write_slice(&encode_box(FourCC::CTTS, ctts)?);
        }
        writer.write_slice(&encode_box(FourCC::STSC, &self.stsc)?);
        writer.write_slice(&encode_box(FourCC::STSZ, &self.stsz)?);
        let mut offset_buf = BytesMut::new();
        {
            let mut ow = ByteWriter::new(&mut offset_buf);
            if self.stco.is_64bit() {
                self.stco.encode_co64(&mut ow)?;
            } else {
                self.stco.encode_stco(&mut ow)?;
            }
        }
        let chunk_fourcc = if self.stco.is_64bit() {
            FourCC::CO64
        } else {
            FourCC::STCO
        };
        writer.write_slice(&encode_raw_box(chunk_fourcc, &offset_buf)?);
        if let Some(stss) = &self.stss {
            writer.write_slice(&encode_box(FourCC::STSS, stss)?);
        }
        if let Some(sdtp) = &self.sdtp {
            writer.write_slice(&encode_box(FourCC::SDTP, sdtp)?);
        }
        for sbgp in &self.sbgp {
            writer.write_slice(&encode_box(FourCC::SBGP, sbgp)?);
        }
        for sgpd in &self.sgpd {
            writer.write_slice(&encode_box(FourCC::SGPD, sgpd)?);
        }
        Ok(())
    }
}

/// ISO/IEC 14496-12 §8.4.4 `MediaInformationBox` (`minf`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "minf")]
#[wire_scope(child_box)]
#[wire_scope(box_header)]
#[wire_scope(box_payload)]
#[wire_transient(unknown_box)]
pub struct MediaInformationBox {
    pub media_header: Option<MediaHeaderVariant>,
    pub dinf: Option<DataInformationBox>,
    pub stbl: SampleTableBox,
}

impl WireInspect for MediaInformationBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut media_header = None;
        let mut dinf = None;
        let mut stbl = None;
        decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
            let t = hdr.box_type;
            if t == FourCC::VMHD && media_header.is_none() {
                let parsed = sub.scope(f.media_header, VideoMediaHeaderBox::decode_wire)?;
                finish_exact_sub(sub)?;
                media_header = Some(MediaHeaderVariant::Video(parsed));
            } else if t == FourCC::SMHD && media_header.is_none() {
                let parsed = sub.scope(f.media_header, SoundMediaHeaderBox::decode_wire)?;
                finish_exact_sub(sub)?;
                media_header = Some(MediaHeaderVariant::Sound(parsed));
            } else if t == FourCC::NMHD && media_header.is_none() {
                let parsed = sub.scope(f.media_header, NullMediaHeaderBox::decode_wire)?;
                finish_exact_sub(sub)?;
                media_header = Some(MediaHeaderVariant::Null(parsed));
            } else if t == FourCC::STHD && media_header.is_none() {
                let parsed = sub.scope(f.media_header, SubtitleMediaHeaderBox::decode_wire)?;
                finish_exact_sub(sub)?;
                media_header = Some(MediaHeaderVariant::Subtitle(parsed));
            } else if t == FourCC::HMHD && media_header.is_none() {
                let parsed = sub.scope(f.media_header, HintMediaHeaderBox::decode_wire)?;
                finish_exact_sub(sub)?;
                media_header = Some(MediaHeaderVariant::Hint(parsed));
            } else if t == FourCC::DINF && dinf.is_none() {
                let parsed = sub.scope(f.dinf, DataInformationBox::decode_wire)?;
                finish_exact_sub(sub)?;
                dinf = Some(parsed);
            } else if t == FourCC::STBL && stbl.is_none() {
                let parsed = sub.scope(f.stbl, SampleTableBox::decode_wire)?;
                finish_exact_sub(sub)?;
                stbl = Some(parsed);
            } else {
                sub.advance(f.unknown_box, sub.remaining())?;
            }
            Ok(())
        })?;
        let stbl = stbl.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::MINF,
            child: FourCC::STBL,
        })?;
        Ok(Self {
            media_header,
            dinf,
            stbl,
        })
    }
}

impl WireDecode for MediaInformationBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl MediaInformationBox {
    fn encode_for_handler(&self, handler: HandlerType) -> Mp4FormatResult<Vec<u8>> {
        let mut buf = BytesMut::new();
        let mut w = ByteWriter::new(&mut buf);
        if let Some(mh) = &self.media_header {
            w.write_slice(&mh.encode_box_bytes()?);
        } else {
            let default_mh = match handler {
                HandlerType::Video => MediaHeaderVariant::Video(VideoMediaHeaderBox::default()),
                HandlerType::Audio => MediaHeaderVariant::Sound(SoundMediaHeaderBox::default()),
                HandlerType::Hint => MediaHeaderVariant::Hint(HintMediaHeaderBox::default()),
                HandlerType::Meta | HandlerType::Other(_) => {
                    MediaHeaderVariant::Null(NullMediaHeaderBox::default())
                }
            };
            w.write_slice(&default_mh.encode_box_bytes()?);
        }
        let default_dinf;
        let dinf = match &self.dinf {
            Some(d) => d,
            None => {
                default_dinf = DataInformationBox::self_contained();
                &default_dinf
            }
        };
        w.write_slice(&encode_box(FourCC::DINF, dinf)?);
        w.write_slice(&encode_box(FourCC::STBL, &self.stbl)?);
        Ok(buf.to_vec())
    }
}

/// ISO/IEC 14496-12 §8.4.1 `MediaBox` (`mdia`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "mdia")]
#[wire_scope(child_box)]
#[wire_scope(box_header)]
#[wire_scope(box_payload)]
#[wire_transient(unknown_box)]
pub struct MediaBox {
    pub mdhd: MediaHeaderBox,
    pub hdlr: HandlerBox,
    pub minf: MediaInformationBox,
}

impl WireInspect for MediaBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut mdhd = None;
        let mut hdlr = None;
        let mut minf = None;
        decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
            let t = hdr.box_type;
            if t == FourCC::MDHD && mdhd.is_none() {
                let parsed = sub.scope(f.mdhd, MediaHeaderBox::decode_wire)?;
                finish_exact_sub(sub)?;
                mdhd = Some(parsed);
            } else if t == FourCC::HDLR && hdlr.is_none() {
                let parsed = sub.scope(f.hdlr, HandlerBox::decode_wire)?;
                finish_exact_sub(sub)?;
                hdlr = Some(parsed);
            } else if t == FourCC::MINF && minf.is_none() {
                let parsed = sub.scope(f.minf, MediaInformationBox::decode_wire)?;
                finish_exact_sub(sub)?;
                minf = Some(parsed);
            } else {
                sub.advance(f.unknown_box, sub.remaining())?;
            }
            Ok(())
        })?;
        let mdhd = mdhd.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::MDIA,
            child: FourCC::MDHD,
        })?;
        let hdlr = hdlr.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::MDIA,
            child: FourCC::HDLR,
        })?;
        let minf = minf.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::MDIA,
            child: FourCC::MINF,
        })?;
        Ok(Self { mdhd, hdlr, minf })
    }
}

impl WireDecode for MediaBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for MediaBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_slice(&encode_box(FourCC::MDHD, &self.mdhd)?);
        writer.write_slice(&encode_box(FourCC::HDLR, &self.hdlr)?);
        let minf_bytes = self.minf.encode_for_handler(self.hdlr.handler_type)?;
        writer.write_slice(&encode_raw_box(FourCC::MINF, &minf_bytes)?);
        Ok(())
    }
}

/// ISO/IEC 14496-12 §8.3.1 `TrackBox` (`trak`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "trak")]
#[wire_scope(child_box)]
#[wire_scope(box_header)]
#[wire_scope(box_payload)]
#[wire_transient(unknown_box)]
pub struct TrackBox {
    pub tkhd: TrackHeaderBox,
    pub tref: Option<TrackReferenceBox>,
    pub edts: Option<EditBox>,
    pub mdia: MediaBox,
    pub udta: Option<UserDataBox>,
    pub meta: Option<MetaBox>,
}

impl WireInspect for TrackBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut tkhd = None;
        let mut tref = None;
        let mut edts = None;
        let mut mdia = None;
        let mut udta = None;
        let mut meta = None;
        decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
            let t = hdr.box_type;
            if t == FourCC::TKHD && tkhd.is_none() {
                let parsed = sub.scope(f.tkhd, TrackHeaderBox::decode_wire)?;
                finish_exact_sub(sub)?;
                tkhd = Some(parsed);
            } else if t == FourCC::TREF && tref.is_none() {
                let parsed = sub.scope(f.tref, TrackReferenceBox::decode_wire)?;
                finish_exact_sub(sub)?;
                tref = Some(parsed);
            } else if t == FourCC::EDTS && edts.is_none() {
                let parsed = sub.scope(f.edts, EditBox::decode_wire)?;
                finish_exact_sub(sub)?;
                edts = Some(parsed);
            } else if t == FourCC::MDIA && mdia.is_none() {
                let parsed = sub.scope(f.mdia, MediaBox::decode_wire)?;
                finish_exact_sub(sub)?;
                mdia = Some(parsed);
            } else if t == FourCC::UDTA && udta.is_none() {
                let parsed = sub.scope(f.udta, UserDataBox::decode_wire)?;
                finish_exact_sub(sub)?;
                udta = Some(parsed);
            } else if t == FourCC::META && meta.is_none() {
                let parsed = sub.scope(f.meta, MetaBox::decode_wire)?;
                finish_exact_sub(sub)?;
                meta = Some(parsed);
            } else {
                sub.advance(f.unknown_box, sub.remaining())?;
            }
            Ok(())
        })?;
        let tkhd = tkhd.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::TRAK,
            child: FourCC::TKHD,
        })?;
        let mdia = mdia.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::TRAK,
            child: FourCC::MDIA,
        })?;
        Ok(Self {
            tkhd,
            tref,
            edts,
            mdia,
            udta,
            meta,
        })
    }
}

impl WireDecode for TrackBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for TrackBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_slice(&encode_box(FourCC::TKHD, &self.tkhd)?);
        if let Some(tref) = &self.tref {
            writer.write_slice(&encode_box(FourCC::TREF, tref)?);
        }
        if let Some(edts) = &self.edts {
            writer.write_slice(&encode_box(FourCC::EDTS, edts)?);
        }
        writer.write_slice(&encode_box(FourCC::MDIA, &self.mdia)?);
        if let Some(udta) = &self.udta {
            writer.write_slice(&encode_box(FourCC::UDTA, udta)?);
        }
        if let Some(meta) = &self.meta {
            writer.write_slice(&encode_box(FourCC::META, meta)?);
        }
        Ok(())
    }
}

/// ISO/IEC 14496-12 §8.2.1 `MovieBox` (`moov`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "moov")]
#[wire_scope(child_box)]
#[wire_scope(box_header)]
#[wire_scope(box_payload)]
#[wire_transient(unknown_box)]
pub struct MovieBox {
    pub mvhd: MovieHeaderBox,
    pub tracks: Vec<TrackBox>,
    /// Strongly-typed `mvex` (`MovieExtendsBox`) when present (fragmented MP4 / CMAF).
    pub mvex: Option<MovieExtendsBox>,
    pub udta: Option<UserDataBox>,
    pub meta: Option<MetaBox>,
    pub pssh: Vec<ProtectionSystemSpecificHeaderBox>,
}

impl MovieBox {
    /// True when `mvex` (`MovieExtendsBox`) is present, indicating fragmented MP4.
    #[inline]
    pub fn has_mvex(&self) -> bool {
        self.mvex.is_some()
    }
}

impl WireInspect for MovieBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut mvhd = None;
        let mut tracks = Vec::new();
        let mut mvex = None;
        let mut udta = None;
        let mut meta = None;
        let mut pssh = Vec::new();
        decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
            let t = hdr.box_type;
            if t == FourCC::MVHD && mvhd.is_none() {
                let parsed = sub.scope(f.mvhd, MovieHeaderBox::decode_wire)?;
                finish_exact_sub(sub)?;
                mvhd = Some(parsed);
            } else if t == FourCC::TRAK {
                let idx = tracks.len() as u32;
                let parsed = sub.scope_indexed(f.tracks, idx, TrackBox::decode_wire)?;
                finish_exact_sub(sub)?;
                tracks.push(parsed);
            } else if t == FourCC::MVEX && mvex.is_none() {
                let parsed = sub.scope(f.mvex, MovieExtendsBox::decode_wire)?;
                finish_exact_sub(sub)?;
                mvex = Some(parsed);
            } else if t == FourCC::UDTA && udta.is_none() {
                let parsed = sub.scope(f.udta, UserDataBox::decode_wire)?;
                finish_exact_sub(sub)?;
                udta = Some(parsed);
            } else if t == FourCC::META && meta.is_none() {
                let parsed = sub.scope(f.meta, MetaBox::decode_wire)?;
                finish_exact_sub(sub)?;
                meta = Some(parsed);
            } else if t == FourCC::PSSH {
                let idx = pssh.len() as u32;
                let parsed =
                    sub.scope_indexed(f.pssh, idx, ProtectionSystemSpecificHeaderBox::decode_wire)?;
                finish_exact_sub(sub)?;
                pssh.push(parsed);
            } else {
                sub.advance(f.unknown_box, sub.remaining())?;
            }
            Ok(())
        })?;
        let mvhd = mvhd.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::MOOV,
            child: FourCC::MVHD,
        })?;
        Ok(Self {
            mvhd,
            tracks,
            mvex,
            udta,
            meta,
            pssh,
        })
    }
}

impl WireDecode for MovieBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for MovieBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_slice(&encode_box(FourCC::MVHD, &self.mvhd)?);
        for track in &self.tracks {
            writer.write_slice(&encode_box(FourCC::TRAK, track)?);
        }
        if let Some(mvex) = &self.mvex {
            writer.write_slice(&encode_box(FourCC::MVEX, mvex)?);
        }
        if let Some(udta) = &self.udta {
            writer.write_slice(&encode_box(FourCC::UDTA, udta)?);
        }
        if let Some(meta) = &self.meta {
            writer.write_slice(&encode_box(FourCC::META, meta)?);
        }
        for box_pssh in &self.pssh {
            writer.write_slice(&encode_box(FourCC::PSSH, box_pssh)?);
        }
        Ok(())
    }
}
