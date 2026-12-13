use bytes::{Buf, BytesMut};
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

use crate::{
    boxes::{
        EditListBox, HandlerBox, HandlerType, MediaHeaderBox, MovieHeaderBox, SampleDescriptionBox,
        SampleSizeBox, SampleToChunkBox, SyncSampleBox, TimeToSampleBox, TrackHeaderBox,
        sample_table::{ChunkOffsetBox, CompactSampleSizeBox, CompositionOffsetBox},
    },
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{FullBoxHeader, encode_box, encode_raw_box, parse_child_boxes},
};

/// ISO/IEC 14496-12 §8.6.5 `EditBox` (`edts`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditBox {
    pub elst: EditListBox,
}

impl WireDecode for EditBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let mut elst = None;
        for child in parse_child_boxes(reader.read_remaining_bytes())? {
            if child.header.box_type == FourCC::ELST && elst.is_none() {
                elst = Some(EditListBox::decode_exact(child.payload)?);
            }
        }
        let elst = elst.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::EDTS,
            child: FourCC::ELST,
        })?;
        Ok(Self { elst })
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleTableBox {
    pub stsd: SampleDescriptionBox,
    pub stts: TimeToSampleBox,
    pub ctts: Option<CompositionOffsetBox>,
    pub stsc: SampleToChunkBox,
    pub stsz: SampleSizeBox,
    pub stco: ChunkOffsetBox,
    pub stss: Option<SyncSampleBox>,
}

impl WireDecode for SampleTableBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let mut stsd = None;
        let mut stts = None;
        let mut ctts = None;
        let mut stsc = None;
        let mut stsz = None;
        let mut stco = None;
        let mut stss = None;

        for child in parse_child_boxes(reader.read_remaining_bytes())? {
            let t = child.header.box_type;
            if t == FourCC::STSD && stsd.is_none() {
                stsd = Some(SampleDescriptionBox::decode_exact(child.payload)?);
            } else if t == FourCC::STTS && stts.is_none() {
                stts = Some(TimeToSampleBox::decode_exact(child.payload)?);
            } else if t == FourCC::CTTS && ctts.is_none() {
                ctts = Some(CompositionOffsetBox::decode_exact(child.payload)?);
            } else if t == FourCC::STSC && stsc.is_none() {
                stsc = Some(SampleToChunkBox::decode_exact(child.payload)?);
            } else if t == FourCC::STSZ && stsz.is_none() {
                stsz = Some(SampleSizeBox::decode_exact(child.payload)?);
            } else if t == FourCC::STZ2 && stsz.is_none() {
                let compact = CompactSampleSizeBox::decode_exact(child.payload)?;
                stsz = Some(compact.into_sample_size_box());
            } else if t == FourCC::STCO && stco.is_none() {
                let mut r = ByteReader::from_bytes(child.payload);
                let parsed = ChunkOffsetBox::decode_stco(&mut r)?;
                if r.has_remaining() {
                    return Err(wire_codec::WireCodecError::TrailingBytes(r.remaining()).into());
                }
                stco = Some(parsed);
            } else if t == FourCC::CO64 && stco.is_none() {
                let mut r = ByteReader::from_bytes(child.payload);
                let parsed = ChunkOffsetBox::decode_co64(&mut r)?;
                if r.has_remaining() {
                    return Err(wire_codec::WireCodecError::TrailingBytes(r.remaining()).into());
                }
                stco = Some(parsed);
            } else if t == FourCC::STSS && stss.is_none() {
                stss = Some(SyncSampleBox::decode_exact(child.payload)?);
            }
        }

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
        })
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
        Ok(())
    }
}

/// ISO/IEC 14496-12 §8.4.4 `MediaInformationBox` (`minf`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaInformationBox {
    pub stbl: SampleTableBox,
}

impl WireDecode for MediaInformationBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let mut stbl = None;
        for child in parse_child_boxes(reader.read_remaining_bytes())? {
            if child.header.box_type == FourCC::STBL && stbl.is_none() {
                stbl = Some(SampleTableBox::decode_exact(child.payload)?);
            }
        }
        let stbl = stbl.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::MINF,
            child: FourCC::STBL,
        })?;
        Ok(Self { stbl })
    }
}

impl MediaInformationBox {
    fn encode_for_handler(&self, handler: HandlerType) -> Mp4FormatResult<Vec<u8>> {
        let mut buf = BytesMut::new();
        let mut w = ByteWriter::new(&mut buf);
        match handler {
            HandlerType::Video => {
                // vmhd (FullBox flags=1 + 8 bytes graphicsmode/opcolor)
                let mut vmhd = BytesMut::with_capacity(12);
                FullBoxHeader::new(0, 1).encode(&mut ByteWriter::new(&mut vmhd))?;
                vmhd.extend_from_slice(&[0u8; 8]);
                w.write_slice(&encode_raw_box(FourCC::VMHD, &vmhd)?);
            }
            HandlerType::Audio => {
                // smhd (FullBox + 4 bytes balance/reserved)
                let mut smhd = BytesMut::with_capacity(8);
                FullBoxHeader::new(0, 0).encode(&mut ByteWriter::new(&mut smhd))?;
                smhd.extend_from_slice(&[0u8; 4]);
                w.write_slice(&encode_raw_box(FourCC::SMHD, &smhd)?);
            }
            _ => {}
        }
        // dinf -> dref(url self-contained)
        let dref_url = encode_raw_box(FourCC::new(*b"url "), &[0, 0, 0, 1])?;
        let mut dref_body = BytesMut::with_capacity(8 + dref_url.len());
        FullBoxHeader::new(0, 0).encode(&mut ByteWriter::new(&mut dref_body))?;
        dref_body.extend_from_slice(&1u32.to_be_bytes());
        dref_body.extend_from_slice(&dref_url);
        let dinf_body = encode_raw_box(FourCC::new(*b"dref"), &dref_body)?;
        w.write_slice(&encode_raw_box(FourCC::DINF, &dinf_body)?);
        w.write_slice(&encode_box(FourCC::STBL, &self.stbl)?);
        Ok(buf.to_vec())
    }
}

/// ISO/IEC 14496-12 §8.4.1 `MediaBox` (`mdia`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaBox {
    pub mdhd: MediaHeaderBox,
    pub hdlr: HandlerBox,
    pub minf: MediaInformationBox,
}

impl WireDecode for MediaBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let mut mdhd = None;
        let mut hdlr = None;
        let mut minf = None;
        for child in parse_child_boxes(reader.read_remaining_bytes())? {
            let t = child.header.box_type;
            if t == FourCC::MDHD && mdhd.is_none() {
                mdhd = Some(MediaHeaderBox::decode_exact(child.payload)?);
            } else if t == FourCC::HDLR && hdlr.is_none() {
                hdlr = Some(HandlerBox::decode_exact(child.payload)?);
            } else if t == FourCC::MINF && minf.is_none() {
                minf = Some(MediaInformationBox::decode_exact(child.payload)?);
            }
        }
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackBox {
    pub tkhd: TrackHeaderBox,
    pub edts: Option<EditBox>,
    pub mdia: MediaBox,
}

impl WireDecode for TrackBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let mut tkhd = None;
        let mut edts = None;
        let mut mdia = None;
        for child in parse_child_boxes(reader.read_remaining_bytes())? {
            let t = child.header.box_type;
            if t == FourCC::TKHD && tkhd.is_none() {
                tkhd = Some(TrackHeaderBox::decode_exact(child.payload)?);
            } else if t == FourCC::EDTS && edts.is_none() {
                edts = Some(EditBox::decode_exact(child.payload)?);
            } else if t == FourCC::MDIA && mdia.is_none() {
                mdia = Some(MediaBox::decode_exact(child.payload)?);
            }
        }
        let tkhd = tkhd.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::TRAK,
            child: FourCC::TKHD,
        })?;
        let mdia = mdia.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::TRAK,
            child: FourCC::MDIA,
        })?;
        Ok(Self { tkhd, edts, mdia })
    }
}

impl WireEncode for TrackBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_slice(&encode_box(FourCC::TKHD, &self.tkhd)?);
        if let Some(edts) = &self.edts {
            writer.write_slice(&encode_box(FourCC::EDTS, edts)?);
        }
        writer.write_slice(&encode_box(FourCC::MDIA, &self.mdia)?);
        Ok(())
    }
}

/// ISO/IEC 14496-12 §8.2.1 `MovieBox` (`moov`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovieBox {
    pub mvhd: MovieHeaderBox,
    pub tracks: Vec<TrackBox>,
    /// True when `mvex` (`MovieExtendsBox`) is present, indicating fragmented MP4.
    pub has_mvex: bool,
}

impl WireDecode for MovieBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let mut mvhd = None;
        let mut tracks = Vec::new();
        let mut has_mvex = false;
        for child in parse_child_boxes(reader.read_remaining_bytes())? {
            let t = child.header.box_type;
            if t == FourCC::MVHD && mvhd.is_none() {
                mvhd = Some(MovieHeaderBox::decode_exact(child.payload)?);
            } else if t == FourCC::TRAK {
                tracks.push(TrackBox::decode_exact(child.payload)?);
            } else if t == FourCC::MVEX {
                has_mvex = true;
            }
        }
        let mvhd = mvhd.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::MOOV,
            child: FourCC::MVHD,
        })?;
        Ok(Self {
            mvhd,
            tracks,
            has_mvex,
        })
    }
}

impl WireEncode for MovieBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_slice(&encode_box(FourCC::MVHD, &self.mvhd)?);
        for track in &self.tracks {
            writer.write_slice(&encode_box(FourCC::TRAK, track)?);
        }
        Ok(())
    }
}
