use std::ops::Range;

use bytes::{Buf, Bytes, BytesMut};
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
    header::{
        decode_child_boxes, decode_child_boxes_at, encode_box, encode_raw_box, finish_exact_sub,
    },
};

/// `EditBox` (`edts`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "edts", spec = media_standards::ISO_14496_12_2026, syntax = "8.6.5.2")]
#[wire_scope(child_box, doc = "Indexed child box entry within the edit container.")]
#[wire_scope(box_header, doc = "Header of the current child box within edts.")]
#[wire_scope(
    box_payload,
    doc = "Bounded payload bytes of the current child box within edts."
)]
#[wire_transient(unknown_box, doc = "Payload of an extension box within edts.")]
pub struct EditBox {
    /// Optional edit list mapping track media time to the movie timeline.
    pub elst: Option<EditListBox>,
}

impl WireInspect for EditBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut elst = None;
        decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
            if hdr.box_type == FourCC::ELST {
                if elst.is_some() {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::EDTS,
                        field: "elst",
                        reason: "multiple edit lists".to_owned(),
                    });
                }
                let parsed = sub.scope(f.elst, EditListBox::decode_wire)?;
                finish_exact_sub(sub)?;
                elst = Some(parsed);
            } else {
                sub.advance(f.unknown_box, sub.remaining())?;
            }
            Ok(())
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
        if let Some(elst) = &self.elst {
            writer.write_slice(&encode_box(FourCC::ELST, elst)?);
        }
        Ok(())
    }
}

/// `SampleTableBox` (`stbl`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "stbl", spec = media_standards::ISO_14496_12_2026, syntax = "8.5.1.2")]
#[wire_scope(
    child_box,
    doc = "Indexed child box entry within the sample table container."
)]
#[wire_scope(box_header, doc = "Header of the current child box within stbl.")]
#[wire_scope(
    box_payload,
    doc = "Bounded payload bytes of the current child box within stbl."
)]
#[wire_scope(
    stz2,
    doc = "Compact sample size ('stz2') child payload, unpacked into stsz when no 'stsz' was seen."
)]
#[wire_transient(
    unknown_box,
    doc = "Skipped payload bytes of an unrecognized or duplicate child box within stbl."
)]
pub struct SampleTableBox {
    /// Required 'stsd' child box describing sample entry formats and codec initialization data.
    pub stsd: SampleDescriptionBox,
    /// Required 'stts' child box mapping sample indices to decoding time deltas.
    pub stts: TimeToSampleBox,
    /// Optional 'ctts' child box supplying composition time offsets between decode and presentation order.
    pub ctts: Option<CompositionOffsetBox>,
    /// Required 'stsc' child box mapping sample runs to media chunks and sample description indices.
    pub stsc: SampleToChunkBox,
    /// Required sample size table populated from the first 'stsz' or compact 'stz2' child box.
    pub stsz: SampleSizeBox,
    /// Required chunk byte-offset table populated from the first 32-bit 'stco' or 64-bit 'co64' child box.
    pub stco: ChunkOffsetBox,
    /// Optional 'stss' child box listing 1-based random-access sync sample numbers.
    pub stss: Option<SyncSampleBox>,
    /// Optional 'sdtp' child box declaring per-sample coding dependency and redundancy flags.
    pub sdtp: Option<SampleDependencyTypeBox>,
    /// Indexed 'sbgp' child boxes assigning runs of samples to sample group descriptions.
    pub sbgp: Vec<SampleToGroupBox>,
    /// Indexed 'sgpd' child boxes defining payload descriptions for sample groups.
    pub sgpd: Vec<SampleGroupDescriptionBox>,
}

impl WireInspect for SampleTableBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Self::read_children(c, 0, None)
    }
}

impl SampleTableBox {
    fn read_children<C: ByteCursor>(
        c: &mut C,
        base: usize,
        mut scan: Option<&mut MovieScan>,
    ) -> Mp4FormatResult<Self> {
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

        decode_child_boxes_at(
            c,
            f.child_box,
            f.box_header,
            f.box_payload,
            base,
            |hdr, sub, payload| {
                let t = hdr.box_type;
                if t == FourCC::STSD && stsd.is_none() {
                    if let Some(scan) = scan.as_deref_mut() {
                        scan.track().stsd_range =
                            Some(payload.start - hdr.header_size as usize..payload.end);
                    }
                    let parsed = sub.scope(f.stsd, |sc| {
                        SampleDescriptionBox::read_children(sc, payload.start, scan.as_deref_mut())
                    })?;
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
                    let parsed =
                        sub.scope(f.stco, |sc| ChunkOffsetBox::decode_wire_with(sc, false))?;
                    finish_exact_sub(sub)?;
                    stco = Some(parsed);
                } else if t == FourCC::CO64 && stco.is_none() {
                    let parsed =
                        sub.scope(f.stco, |sc| ChunkOffsetBox::decode_wire_with(sc, true))?;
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
            },
        )?;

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
        writer.transaction(|writer| {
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
        })
    }
}

/// `MediaInformationBox` (`minf`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "minf", spec = media_standards::ISO_14496_12_2026, syntax = "8.4.4.2")]
#[wire_scope(
    child_box,
    doc = "Indexed child box entry within the media information container."
)]
#[wire_scope(box_header, doc = "Header of the current child box within minf.")]
#[wire_scope(
    box_payload,
    doc = "Bounded payload bytes of the current child box within minf."
)]
#[wire_transient(
    unknown_box,
    doc = "Skipped payload bytes of an unrecognized or duplicate child box within minf."
)]
pub struct MediaInformationBox {
    /// Media header selected by the track handler.
    pub media_header: Option<MediaHeaderVariant>,
    /// Data reference locations for this track's media.
    pub dinf: Option<DataInformationBox>,
    /// Required 'stbl' child box indexing sample timing, sizes, descriptions, and byte offsets.
    pub stbl: SampleTableBox,
}

impl WireInspect for MediaInformationBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Self::read_children(c, 0, None)
    }
}

impl MediaInformationBox {
    fn read_children<C: ByteCursor>(
        c: &mut C,
        base: usize,
        mut scan: Option<&mut MovieScan>,
    ) -> Mp4FormatResult<Self> {
        let f = &Self::F;
        let mut media_header = None;
        let mut dinf = None;
        let mut stbl = None;
        decode_child_boxes_at(
            c,
            f.child_box,
            f.box_header,
            f.box_payload,
            base,
            |hdr, sub, payload| {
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
                    let parsed = sub.scope(f.stbl, |sc| {
                        SampleTableBox::read_children(sc, payload.start, scan.as_deref_mut())
                    })?;
                    finish_exact_sub(sub)?;
                    stbl = Some(parsed);
                } else {
                    sub.advance(f.unknown_box, sub.remaining())?;
                }
                Ok(())
            },
        )?;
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

/// `MediaBox` (`mdia`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "mdia", spec = media_standards::ISO_14496_12_2026, syntax = "8.4.1.2")]
#[wire_scope(child_box, doc = "Indexed child box entry within the media container.")]
#[wire_scope(box_header, doc = "Header of the current child box within mdia.")]
#[wire_scope(
    box_payload,
    doc = "Bounded payload bytes of the current child box within mdia."
)]
#[wire_transient(
    unknown_box,
    doc = "Skipped payload bytes of an unrecognized or duplicate child box within mdia."
)]
pub struct MediaBox {
    /// Required 'mdhd' child box declaring media timescale, duration, timestamps, and language.
    pub mdhd: MediaHeaderBox,
    /// Required 'hdlr' child box declaring the track media handler type and name.
    pub hdlr: HandlerBox,
    /// Required 'minf' child box containing the media header, data references, and sample table.
    pub minf: MediaInformationBox,
}

impl WireInspect for MediaBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Self::read_children(c, 0, None)
    }
}

impl MediaBox {
    fn read_children<C: ByteCursor>(
        c: &mut C,
        base: usize,
        mut scan: Option<&mut MovieScan>,
    ) -> Mp4FormatResult<Self> {
        let f = &Self::F;
        let mut mdhd = None;
        let mut hdlr = None;
        let mut minf = None;
        decode_child_boxes_at(
            c,
            f.child_box,
            f.box_header,
            f.box_payload,
            base,
            |hdr, sub, payload| {
                let t = hdr.box_type;
                if t == FourCC::MDHD && mdhd.is_none() {
                    let parsed = sub.scope(f.mdhd, MediaHeaderBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    if let Some(scan) = &mut scan {
                        scan.track().media_header = Some(parsed.clone());
                    }
                    mdhd = Some(parsed);
                } else if t == FourCC::HDLR && hdlr.is_none() {
                    let parsed = sub.scope(f.hdlr, HandlerBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    if let Some(scan) = &mut scan {
                        scan.track().handler = Some(parsed.clone());
                    }
                    hdlr = Some(parsed);
                } else if t == FourCC::MINF && minf.is_none() {
                    let parsed = sub.scope(f.minf, |sc| {
                        MediaInformationBox::read_children(sc, payload.start, scan.as_deref_mut())
                    })?;
                    finish_exact_sub(sub)?;
                    minf = Some(parsed);
                } else {
                    sub.advance(f.unknown_box, sub.remaining())?;
                }
                Ok(())
            },
        )?;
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

/// `TrackBox` (`trak`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "trak", spec = media_standards::ISO_14496_12_2026, syntax = "8.3.1.2")]
#[wire_scope(child_box, doc = "Indexed child box entry within the track container.")]
#[wire_scope(box_header, doc = "Header of the current child box within trak.")]
#[wire_scope(
    box_payload,
    doc = "Bounded payload bytes of the current child box within trak."
)]
#[wire_transient(
    unknown_box,
    doc = "Skipped payload bytes of an unrecognized or duplicate child box within trak."
)]
pub struct TrackBox {
    /// Required 'tkhd' child box declaring track ID, flags, presentation duration, and display geometry.
    pub tkhd: TrackHeaderBox,
    /// Optional 'tref' child box declaring typed references from this track to other tracks.
    pub tref: Option<TrackReferenceBox>,
    /// Optional 'edts' child box holding the track's edit list.
    pub edts: Option<EditBox>,
    /// Required 'mdia' child box containing the track's media header, handler, and sample table.
    pub mdia: MediaBox,
    /// Optional 'udta' child box carrying track-level user-defined metadata.
    pub udta: Option<UserDataBox>,
    /// Optional 'meta' child box carrying track-level structured metadata.
    pub meta: Option<MetaBox>,
}

impl WireInspect for TrackBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Self::read_children(c, 0, None)
    }
}

impl TrackBox {
    fn read_children<C: ByteCursor>(
        c: &mut C,
        base: usize,
        mut scan: Option<&mut MovieScan>,
    ) -> Mp4FormatResult<Self> {
        let f = &Self::F;
        let mut tkhd = None;
        let mut tref = None;
        let mut edts = None;
        let mut mdia = None;
        let mut udta = None;
        let mut meta = None;
        decode_child_boxes_at(
            c,
            f.child_box,
            f.box_header,
            f.box_payload,
            base,
            |hdr, sub, payload| {
                let t = hdr.box_type;
                if t == FourCC::TKHD && tkhd.is_none() {
                    let parsed = sub.scope(f.tkhd, TrackHeaderBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    if let Some(scan) = &mut scan {
                        scan.track().header = Some(parsed.clone());
                    }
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
                    let parsed = sub.scope(f.mdia, |sc| {
                        MediaBox::read_children(sc, payload.start, scan.as_deref_mut())
                    })?;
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
            },
        )?;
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

/// `MovieBox` (`moov`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "moov", spec = media_standards::ISO_14496_12_2026, syntax = "8.2.1.2", reference(spec = media_standards::ISO_14496_12_2026, role = informative, clause = "3.1.9"))]
#[wire_scope(child_box, doc = "Indexed child box entry within the movie container.")]
#[wire_scope(box_header, doc = "Header of the current child box within moov.")]
#[wire_scope(
    box_payload,
    doc = "Bounded payload bytes of the current child box within moov."
)]
#[wire_transient(
    unknown_box,
    doc = "Skipped payload bytes of an unrecognized, duplicate, or failed-inventory track child box within moov."
)]
pub struct MovieBox {
    /// Required 'mvhd' child box declaring overall movie timescale, duration, rate, volume, and next_track_id.
    pub mvhd: MovieHeaderBox,
    /// Indexed 'trak' child boxes defining each media, hint, or metadata track in encounter order.
    pub tracks: Vec<TrackBox>,
    /// Strongly-typed `mvex` (`MovieExtendsBox`) when present (fragmented MP4 / CMAF).
    pub mvex: Option<MovieExtendsBox>,
    /// Optional 'udta' child box carrying movie-level user-defined metadata.
    pub udta: Option<UserDataBox>,
    /// Optional 'meta' child box carrying movie-level structured metadata.
    pub meta: Option<MetaBox>,
    /// Indexed 'pssh' child boxes carrying movie-level DRM protection system initialization headers.
    pub pssh: Vec<ProtectionSystemSpecificHeaderBox>,
}

impl MovieBox {
    /// True when `mvex` (`MovieExtendsBox`) is present, indicating fragmented MP4.
    #[inline]
    pub fn has_mvex(&self) -> bool {
        self.mvex.is_some()
    }
}

/// Discovery retains the physical order and failures independently of
/// the subset of tracks with usable sample tables. All ranges include the
/// child header and are relative to the original moov **payload**.
#[derive(Debug)]
pub struct MovieInventory {
    pub movie: MovieBox,
    pub tracks: Vec<TrackInventory>,
}

#[derive(Debug, Default)]
pub struct TrackInventory {
    pub range: Range<usize>,
    pub movie_index: Option<usize>,
    pub stsd_range: Option<Range<usize>>,
    pub header: Option<TrackHeaderBox>,
    pub media_header: Option<MediaHeaderBox>,
    pub handler: Option<HandlerBox>,
    pub entries: Vec<DescriptionExtent>,
    pub error: Option<Mp4FormatError>,
}

#[derive(Debug)]
pub struct DescriptionExtent {
    pub range: Range<usize>,
    pub format: FourCC,
    pub error: Option<Mp4FormatError>,
}

pub(crate) struct InventoryInput(pub(crate) Bytes);

pub(super) struct MovieScan {
    pub input: Bytes,
    pub tracks: Vec<TrackInventory>,
}

impl MovieScan {
    pub fn track(&mut self) -> &mut TrackInventory {
        self.tracks.last_mut().expect("inside a bounded trak")
    }
}

impl MovieInventory {
    pub fn read(payload: Bytes) -> Mp4FormatResult<Self> {
        let mut reader = ByteReader::from_bytes(payload.clone());
        Self::decode_wire_with(&mut reader, InventoryInput(payload))
    }

    pub fn inspect(payload: Bytes) -> wire_codec::InspectReport<Self, Mp4FormatError> {
        Self::inspect_bytes_with(payload.clone(), InventoryInput(payload))
    }
}

impl WireInspectWith<InventoryInput> for MovieInventory {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &MovieBox::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, input: InventoryInput) -> Mp4FormatResult<Self> {
        let mut scan = MovieScan {
            input: input.0,
            tracks: Vec::new(),
        };
        let movie = MovieBox::read_children(c, 0, Some(&mut scan))?;
        Ok(Self {
            movie,
            tracks: scan.tracks,
        })
    }
}

impl WireInspect for MovieBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Self::read_children(c, 0, None)
    }
}

impl MovieBox {
    fn read_children<C: ByteCursor>(
        c: &mut C,
        base: usize,
        mut scan: Option<&mut MovieScan>,
    ) -> Mp4FormatResult<Self> {
        let f = &Self::F;
        let mut mvhd = None;
        let mut tracks = Vec::new();
        let mut mvex = None;
        let mut udta = None;
        let mut meta = None;
        let mut pssh = Vec::new();
        decode_child_boxes_at(
            c,
            f.child_box,
            f.box_header,
            f.box_payload,
            base,
            |hdr, sub, payload| {
                let t = hdr.box_type;
                if t == FourCC::MVHD && mvhd.is_none() {
                    let parsed = sub.scope(f.mvhd, MovieHeaderBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    mvhd = Some(parsed);
                } else if t == FourCC::TRAK {
                    let idx = scan.as_ref().map_or(tracks.len(), |s| s.tracks.len());
                    if let Some(scan) = &mut scan {
                        scan.tracks.push(TrackInventory {
                            range: payload.start - hdr.header_size as usize..payload.end,
                            ..Default::default()
                        });
                    }
                    let result = sub.scope_indexed(f.tracks, idx as u32, |sc| {
                        let parsed =
                            TrackBox::read_children(sc, payload.start, scan.as_deref_mut())?;
                        finish_exact_sub(sc)?;
                        Ok(parsed)
                    });
                    match (result, &mut scan) {
                        (Ok(parsed), scan) => {
                            if let Some(scan) = scan {
                                scan.track().movie_index = Some(tracks.len());
                            }
                            tracks.push(parsed);
                        }
                        (Err(err), Some(scan)) => {
                            scan.track().error = Some(err);
                            sub.advance(f.unknown_box, sub.remaining())?;
                        }
                        (Err(err), None) => return Err(err),
                    }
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
                    let parsed = sub.scope_indexed(
                        f.pssh,
                        idx,
                        ProtectionSystemSpecificHeaderBox::decode_wire,
                    )?;
                    finish_exact_sub(sub)?;
                    pssh.push(parsed);
                } else {
                    sub.advance(f.unknown_box, sub.remaining())?;
                }
                Ok(())
            },
        )?;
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
