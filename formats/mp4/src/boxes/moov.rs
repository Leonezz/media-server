use std::ops::Range;

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireInspectWith, WireSchema,
};

use crate::{
    boxes::{
        CompactSampleToGroupBox, DataInformationBox, EditListBox, HandlerBox, HandlerType,
        HintMediaHeaderBox, MediaHeaderBox, MediaHeaderVariant, MetaBox, MovieExtendsBox,
        MovieHeaderBox, NullMediaHeaderBox, ProtectionSystemSpecificHeaderBox,
        SampleAuxiliaryInformationOffsetsBox, SampleAuxiliaryInformationSizesBox,
        SampleDependencyTypeBox, SampleDescriptionBox, SampleEncryptionBox,
        SampleGroupDescriptionBox, SampleGroupMapping, SampleSizeBox, SampleToChunkBox,
        SampleToGroupBox, SoundMediaHeaderBox, SubtitleMediaHeaderBox, SyncSampleBox,
        TimeToSampleBox, TrackGroupBox, TrackHeaderBox, TrackReferenceBox, UserDataBox,
        VideoMediaHeaderBox,
        sample_table::{ChunkOffsetBox, CompactSampleSizeBox, CompositionOffsetBox},
    },
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{
        BoxHeader, decode_child_boxes, decode_child_boxes_at, decode_list_at, encode_box,
        encode_raw_box, finish_exact_sub,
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
#[wire_transient(unknown_box, domain = Opaque, doc = "Payload of an extension box within edts.")]
pub struct EditBox {
    /// Optional edit list mapping track media time to the movie timeline.
    #[wire(domain = Structure)]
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
#[wire_scope(
    csgp,
    doc = "Compact mapping in the ordered list of sample group mappings."
)]
#[wire_transient(
    unknown_box,
    domain = Opaque,
    doc = "Skipped payload bytes of an unrecognized or duplicate child box within stbl."
)]
pub struct SampleTableBox {
    /// Required 'stsd' child box describing sample entry formats and codec initialization data.
    #[wire(domain = Structure)]
    pub stsd: SampleDescriptionBox,
    /// Required 'stts' child box mapping sample indices to decoding time deltas.
    #[wire(domain = Structure)]
    pub stts: TimeToSampleBox,
    /// Optional 'ctts' child box supplying composition time offsets between decode and presentation order.
    #[wire(domain = Structure)]
    pub ctts: Option<CompositionOffsetBox>,
    /// Required 'stsc' child box mapping sample runs to media chunks and sample description indices.
    #[wire(domain = Structure)]
    pub stsc: SampleToChunkBox,
    /// Required sample size table populated from the first 'stsz' or compact 'stz2' child box.
    #[wire(domain = Structure)]
    pub stsz: SampleSizeBox,
    /// Required chunk byte-offset table populated from the first 32-bit 'stco' or 64-bit 'co64' child box.
    #[wire(domain = Structure)]
    pub stco: ChunkOffsetBox,
    /// Optional 'stss' child box listing 1-based random-access sync sample numbers.
    #[wire(domain = Structure)]
    pub stss: Option<SyncSampleBox>,
    /// Optional 'sdtp' child box declaring per-sample coding dependency and redundancy flags.
    #[wire(domain = Structure)]
    pub sdtp: Option<SampleDependencyTypeBox>,
    /// Run and compact mappings to sample group descriptions, in encounter order.
    #[wire(domain = Structure)]
    pub sbgp: Vec<SampleGroupMapping>,
    /// Indexed 'sgpd' child boxes defining payload descriptions for sample groups.
    #[wire(domain = Structure, constraint = "10.12.1")]
    pub sgpd: Vec<SampleGroupDescriptionBox>,
    /// Sample auxiliary information size tables ('saiz') within this sample table.
    #[wire(domain = Structure, syntax = "8.7.8.2")]
    pub saiz: Vec<SampleAuxiliaryInformationSizesBox>,
    /// Sample auxiliary information offset tables ('saio') within this sample table.
    #[wire(domain = Structure, syntax = "8.7.9.2")]
    pub saio: Vec<SampleAuxiliaryInformationOffsetsBox>,
    /// Optional sample encryption box ('senc') carrying per-sample IVs and subsample maps.
    #[wire(domain = Structure, direct_only, spec = media_standards::ISO_23001_7_2023, syntax = "7.2")]
    pub senc: Option<SampleEncryptionBox>,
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
        let mut saiz = Vec::new();
        let mut saio = Vec::new();
        let mut senc = None;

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
                    sbgp.push(SampleGroupMapping::Runs(parsed));
                } else if t == FourCC::CSGP {
                    let idx = sbgp.len() as u32;
                    let parsed =
                        sub.scope_indexed(f.csgp, idx, CompactSampleToGroupBox::decode_wire)?;
                    parsed.check_scope(false)?;
                    finish_exact_sub(sub)?;
                    sbgp.push(SampleGroupMapping::Compact(parsed));
                } else if t == FourCC::SGPD {
                    let idx = sgpd.len() as u32;
                    let parsed =
                        sub.scope_indexed(f.sgpd, idx, SampleGroupDescriptionBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    sgpd.push(parsed);
                } else if t == FourCC::SAIZ {
                    let idx = saiz.len() as u32;
                    let parsed = sub.scope_indexed(
                        f.saiz,
                        idx,
                        SampleAuxiliaryInformationSizesBox::decode_wire,
                    )?;
                    finish_exact_sub(sub)?;
                    saiz.push(parsed);
                } else if t == FourCC::SAIO {
                    let idx = saio.len() as u32;
                    let parsed = sub.scope_indexed(
                        f.saio,
                        idx,
                        SampleAuxiliaryInformationOffsetsBox::decode_wire,
                    )?;
                    finish_exact_sub(sub)?;
                    saio.push(parsed);
                } else if t == FourCC::SENC && senc.is_none() {
                    let parsed = sub.scope(f.senc, SampleEncryptionBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    senc = Some(parsed);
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
            saiz,
            saio,
            senc,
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
                writer.write_slice(&sbgp.encode_box(false)?);
            }
            for sgpd in &self.sgpd {
                writer.write_slice(&encode_box(FourCC::SGPD, sgpd)?);
            }
            for saiz in &self.saiz {
                writer.write_slice(&encode_box(FourCC::SAIZ, saiz)?);
            }
            for saio in &self.saio {
                writer.write_slice(&encode_box(FourCC::SAIO, saio)?);
            }
            if let Some(senc) = &self.senc {
                writer.write_slice(&encode_box(FourCC::SENC, senc)?);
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
    domain = Opaque,
    doc = "Skipped payload bytes of an unrecognized or duplicate child box within minf."
)]
pub struct MediaInformationBox {
    /// Media header selected by the track handler.
    #[wire(domain = Structure)]
    pub media_header: Option<MediaHeaderVariant>,
    /// Data reference locations for this track's media.
    #[wire(domain = Structure)]
    pub dinf: Option<DataInformationBox>,
    /// Required 'stbl' child box indexing sample timing, sizes, descriptions, and byte offsets.
    #[wire(domain = Structure)]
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
                HandlerType::Video | HandlerType::AuxiliaryVideo => {
                    MediaHeaderVariant::Video(VideoMediaHeaderBox::default())
                }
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
    domain = Opaque,
    doc = "Skipped payload bytes of an unrecognized or duplicate child box within mdia."
)]
pub struct MediaBox {
    /// Required 'mdhd' child box declaring media timescale, duration, timestamps, and language.
    #[wire(domain = Structure)]
    pub mdhd: MediaHeaderBox,
    /// Required 'hdlr' child box declaring the track media handler type and name.
    #[wire(domain = Structure)]
    pub hdlr: HandlerBox,
    /// Required 'minf' child box containing the media header, data references, and sample table.
    #[wire(domain = Structure)]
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
        writer.transaction(|writer| {
            writer.write_slice(&encode_box(FourCC::MDHD, &self.mdhd)?);
            writer.write_slice(&encode_box(FourCC::HDLR, &self.hdlr)?);
            let minf_bytes = self.minf.encode_for_handler(self.hdlr.handler_type)?;
            writer.write_slice(&encode_raw_box(FourCC::MINF, &minf_bytes)?);
            Ok(())
        })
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
    domain = Opaque,
    doc = "Skipped payload bytes of an unrecognized or duplicate child box within trak."
)]
pub struct TrackBox {
    /// Required 'tkhd' child box declaring track ID, flags, presentation duration, and display geometry.
    #[wire(domain = Structure)]
    pub tkhd: TrackHeaderBox,
    /// Optional 'tref' child box declaring typed references from this track to other tracks.
    #[wire(domain = Structure)]
    pub tref: Option<TrackReferenceBox>,
    /// Memberships of this track in typed track groups.
    #[wire(domain = Structure)]
    pub trgr: Option<TrackGroupBox>,
    /// Optional 'edts' child box holding the track's edit list.
    #[wire(domain = Structure)]
    pub edts: Option<EditBox>,
    /// Required 'mdia' child box containing the track's media header, handler, and sample table.
    #[wire(domain = Structure)]
    pub mdia: MediaBox,
    /// Optional 'udta' child box carrying track-level user-defined metadata.
    #[wire(domain = Structure)]
    pub udta: Option<UserDataBox>,
    /// Optional 'meta' child box carrying track-level structured metadata.
    #[wire(domain = Structure)]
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
    fn check_essential_hierarchy(&self) -> Mp4FormatResult<()> {
        SampleGroupDescriptionBox::check_essential_hierarchy(
            self.tkhd.track_id,
            &self.mdia.minf.stbl.sgpd,
        )
    }

    fn read_children<C: ByteCursor>(
        c: &mut C,
        base: usize,
        mut scan: Option<&mut MovieScan>,
    ) -> Mp4FormatResult<Self> {
        let f = &Self::F;
        let mut tkhd = None;
        let mut tref: Option<TrackReferenceBox> = None;
        let mut seen_tref = false;
        let recovering = scan.is_some();
        let duplicate_tref = || Mp4FormatError::InvalidField {
            box_type: FourCC::TRAK,
            field: "tref",
            reason: "multiple track reference boxes".into(),
        };
        let mut trgr = None;
        let mut seen_trgr = false;
        let mut edts = None;
        let mut mdia = None;
        let mut udta = None;
        let mut meta = None;
        decode_list_at(
            c,
            (f.child_box, f.box_header, f.box_payload),
            base,
            None,
            BoxHeader::F.box_type,
            |kind| {
                if kind == FourCC::TREF && std::mem::replace(&mut seen_tref, true) && !recovering {
                    return Err(duplicate_tref());
                }
                if kind == FourCC::TRGR && std::mem::replace(&mut seen_trgr, true) {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::TRAK,
                        field: "trgr",
                        reason: "multiple track group boxes".into(),
                    });
                }
                Ok(())
            },
            |hdr, sub, payload| {
                let t = hdr.box_type;
                if t == FourCC::TKHD && tkhd.is_none() {
                    let parsed = sub.scope(f.tkhd, TrackHeaderBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    if let Some(scan) = &mut scan {
                        scan.track().header = Some(parsed.clone());
                    }
                    tkhd = Some(parsed);
                } else if t == FourCC::TREF {
                    let errors = scan.as_mut().map(|s| &mut s.track().reference_error);
                    let parsed = sub.scope(f.tref, |sc| TrackReferenceBox::read(sc, errors))?;
                    finish_exact_sub(sub)?;
                    if let Some(first) = &mut tref {
                        let Some(scan) = &mut scan else {
                            return Err(duplicate_tref());
                        };
                        scan.track()
                            .reference_error
                            .get_or_insert_with(duplicate_tref);
                        first.references.extend(parsed.references);
                    } else {
                        tref = Some(parsed);
                    }
                } else if t == FourCC::TRGR {
                    trgr = Some(sub.scope(f.trgr, TrackGroupBox::decode_wire)?);
                    finish_exact_sub(sub)?;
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
            trgr,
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
        writer.transaction(|writer| {
            writer.write_slice(&encode_box(FourCC::TKHD, &self.tkhd)?);
            if let Some(tref) = &self.tref {
                writer.write_slice(&encode_box(FourCC::TREF, tref)?);
            }
            if let Some(trgr) = &self.trgr {
                writer.write_slice(&encode_box(FourCC::TRGR, trgr)?);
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
        })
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
    domain = Opaque,
    doc = "Skipped payload bytes of an unrecognized, duplicate, or failed-inventory track child box within moov."
)]
pub struct MovieBox {
    /// Required 'mvhd' child box declaring overall movie timescale, duration, rate, volume, and next_track_id.
    #[wire(domain = Structure)]
    pub mvhd: MovieHeaderBox,
    /// Indexed 'trak' child boxes defining each media, hint, or metadata track in encounter order.
    #[wire(domain = Structure)]
    pub tracks: Vec<TrackBox>,
    /// Strongly-typed `mvex` (`MovieExtendsBox`) when present (fragmented MP4 / CMAF).
    #[wire(domain = Structure)]
    pub mvex: Option<MovieExtendsBox>,
    /// Optional 'udta' child box carrying movie-level user-defined metadata.
    #[wire(domain = Structure)]
    pub udta: Option<UserDataBox>,
    /// Optional 'meta' child box carrying movie-level structured metadata.
    #[wire(domain = Structure)]
    pub meta: Option<MetaBox>,
    /// Indexed 'pssh' child boxes carrying movie-level DRM protection system initialization headers.
    #[wire(domain = Structure)]
    pub pssh: Vec<ProtectionSystemSpecificHeaderBox>,
}

impl MovieBox {
    /// True when `mvex` (`MovieExtendsBox`) is present, indicating fragmented MP4.
    #[inline]
    pub fn has_mvex(&self) -> bool {
        self.mvex.is_some()
    }

    // mvex can follow trak. In a fragmented movie §8.9.4 permits more
    // descriptions in traf, so the initialization alone is not conclusive.
    fn check_essential_hierarchies(&self) -> Mp4FormatResult<()> {
        if !self.has_mvex() {
            self.tracks
                .iter()
                .try_for_each(TrackBox::check_essential_hierarchy)?;
        }
        Ok(())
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
    /// Recoverable tref violation. Retained identifiers are evidence, not
    /// authority to accept a malformed reference for playback.
    pub reference_error: Option<Mp4FormatError>,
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
        let mut movie = MovieBox::read_children(c, 0, Some(&mut scan))?;
        if !movie.has_mvex() {
            // Keep the same physical extents as a failed trak read. Only
            // successfully parsed tracks receive an index in the movie.
            let mut kept = 0;
            for item in &mut scan.tracks {
                let Some(index) = item.movie_index else {
                    continue;
                };
                if let Err(error) = movie.tracks[index].check_essential_hierarchy() {
                    item.error = Some(error);
                    item.movie_index = None;
                    continue;
                }
                if index != kept {
                    movie.tracks.swap(index, kept);
                    item.movie_index = Some(kept);
                }
                kept += 1;
            }
            movie.tracks.truncate(kept);
        }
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
        let movie = Self::read_children(c, 0, None)?;
        movie.check_essential_hierarchies()?;
        movie.check_track_groups()?;
        Ok(movie)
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
        self.check_essential_hierarchies()?;
        self.check_track_groups()?;
        writer.transaction(|writer| {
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
        })
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use wire_codec::{BitHit, NodeStatus, SyntaxValue};

    use super::*;
    use crate::mp4_box::Mp4Box;

    const EXTN: &[u8] = b"\x03\0\0\0extn\0\0\0\x01\0\0\0\x01\0\0\0\x01\xff";
    const OTHER: &[u8] = b"\x03\0\0\0othr\0\0\0\x01\0\0\0\x01\0\0\0\x01\xfe";
    const STSD_ONLY: &[u8] = b"\x03\0\0\0esgh\0\0\0\x08\0\0\0\x01\0\0\0\x01\0\0\0\x01stsd";
    const LISTS_EXTN: &[u8] = b"\x03\0\0\0esgh\0\0\0\x08\0\0\0\x01\0\0\0\x01\0\0\0\x01extn";

    fn audio_movie(groups: &[&[u8]]) -> MovieBox {
        // Two samples using a restricted audio entry with an essg transformation.
        let raw = b"\0\0\0\x5cstsd\0\0\0\0\0\0\0\x01\
                    \0\0\0\x4cresa\0\0\0\0\0\0\0\x01\0\0\0\0\0\0\0\0\
                    \0\x02\0\x10\0\0\0\0\xbb\x80\0\0\
                    \0\0\0\x28rinf\0\0\0\x0cfrmalpcm\0\0\0\x14schm\0\0\0\0essg\0\0\0\x01\
                    \0\0\0\x18stts\0\0\0\0\0\0\0\x01\0\0\0\x02\0\0\0\x01\
                    \0\0\0\x1cstsc\0\0\0\0\0\0\0\x01\0\0\0\x01\0\0\0\x02\0\0\0\x01\
                    \0\0\0\x14stsz\0\0\0\0\0\0\0\x04\0\0\0\x02\
                    \0\0\0\x14stco\0\0\0\0\0\0\0\x01\0\0\0\x20";
        let mut stbl = SampleTableBox::decode_exact(raw.as_slice()).unwrap();
        stbl.sgpd = groups
            .iter()
            .map(|&raw| SampleGroupDescriptionBox::decode_exact(raw).unwrap())
            .collect();
        MovieBox {
            mvhd: MovieHeaderBox {
                next_track_id: 2,
                ..Default::default()
            },
            tracks: vec![TrackBox {
                tkhd: TrackHeaderBox::default_audio(1, 0),
                tref: None,
                trgr: None,
                edts: None,
                mdia: MediaBox {
                    mdhd: MediaHeaderBox {
                        timescale: NonZeroU32::new(48_000).unwrap(),
                        duration: 2,
                        ..Default::default()
                    },
                    hdlr: HandlerBox::audio("Audio"),
                    minf: MediaInformationBox {
                        media_header: Some(MediaHeaderVariant::Sound(Default::default())),
                        dinf: Some(DataInformationBox::self_contained()),
                        stbl,
                    },
                },
                udta: None,
                meta: None,
            }],
            mvex: None,
            udta: None,
            meta: None,
            pssh: vec![],
        }
    }

    // Individual tracks cannot know whether moov will also contain mvex.
    fn header_and_tracks(movie: &MovieBox) -> Bytes {
        let mut raw = BytesMut::from(encode_box(FourCC::MVHD, &movie.mvhd).unwrap().as_ref());
        for track in &movie.tracks {
            raw.extend_from_slice(&encode_box(FourCC::TRAK, track).unwrap());
        }
        raw.freeze()
    }

    fn encode_error(value: &dyn WireEncode<Error = Mp4FormatError>) -> Mp4FormatError {
        let mut output = BytesMut::from(&b"prefix"[..]);
        let error = value.encode(&mut ByteWriter::new(&mut output)).unwrap_err();
        assert_eq!(output.as_ref(), b"prefix");
        error
    }

    #[test]
    fn track_groups_have_one_reference_namespace_and_distinct_stereo_views() {
        use crate::boxes::TrackGroupTypeBox as Group;
        let mut movie = audio_movie(&[]);
        let mut peer = movie.tracks[0].clone();
        peer.tkhd.track_id = 2;
        movie.tracks.push(peer);
        let membership = |group| {
            Some(TrackGroupBox {
                groups: vec![group],
            })
        };
        for (first, second, valid) in [
            (
                Group::multi_source(7, true),
                Group::multi_source(7, true),
                true,
            ),
            (
                Group::multi_source(7, true),
                Group::multi_source(7, false),
                false,
            ),
            (
                Group::multi_source(2, true),
                Group::multi_source(7, true),
                false,
            ),
            (
                Group::multi_source(1, false),
                Group::stereo(1, false, true),
                true,
            ),
            (
                Group::multi_source(7, true),
                Group::stereo(7, true, true),
                false,
            ),
            (
                Group::stereo(7, true, true),
                Group::stereo(7, true, false),
                true,
            ),
            (
                Group::stereo(7, true, true),
                Group::stereo(7, true, true),
                false,
            ),
        ] {
            movie.tracks[0].trgr = membership(first);
            movie.tracks[1].trgr = membership(second);
            let raw = header_and_tracks(&movie);
            let report = MovieBox::inspect_bytes(raw.clone());
            let plain = MovieBox::decode_exact(raw.clone());
            if valid {
                let parsed = plain.unwrap();
                assert_eq!(parsed, report.parsed.unwrap());
                assert_eq!(parsed.encode_to_bytes().unwrap(), raw);
                assert_eq!(parsed.tracks[1].trgr, movie.tracks[1].trgr);
            } else {
                let write = encode_error(&movie);
                assert_eq!(plain.unwrap_err().to_string(), write.to_string());
                assert_eq!(report.parsed.unwrap_err().to_string(), write.to_string());
                let inventory = MovieInventory::read(raw).unwrap();
                assert_eq!(inventory.movie.tracks.len(), 2);
                assert!(inventory.movie.check_track_groups().is_err());
            }
        }
        let mut trak = movie.tracks[0].encode_to_bytes().unwrap().to_vec();
        trak.extend_from_slice(b"\0\0\0\x08trgr");
        let report = TrackBox::inspect_slice(&trak);
        assert!(report.parsed.is_err());
        assert_eq!(
            report.tree.diagnostics[0].span.byte_range(),
            trak.len() - 4..trak.len()
        );
        assert!(TrackBox::decode_exact(trak.as_slice()).is_err());
    }

    #[test]
    fn ordinary_movie_requires_every_essential_group_in_its_tracks_hierarchy() {
        let mut unmapped = EXTN.to_vec();
        unmapped[15] = 0;
        for (groups, missing) in [
            (vec![EXTN], "extn"),
            (vec![unmapped.as_slice()], "extn"),
            (vec![EXTN, STSD_ONLY], "extn"),
            (vec![LISTS_EXTN, EXTN, OTHER], "othr"),
        ] {
            let movie = audio_movie(&groups);
            let raw = header_and_tracks(&movie);
            let report = MovieBox::inspect_bytes(raw.clone());
            let mut framed = encode_raw_box(FourCC::MOOV, &raw).unwrap().to_vec();
            framed.extend_from_slice(b"\0\0\0\x08free");
            let mut reader = ByteReader::from_slice(&framed);
            let (outer, suffix) = Mp4Box::inspect_prefix(Bytes::copy_from_slice(&framed));
            for error in [
                MovieBox::decode_exact(raw.clone()).unwrap_err(),
                report.parsed.unwrap_err(),
                Mp4Box::decode(&mut reader).unwrap_err(),
                outer.parsed.unwrap_err(),
                encode_error(&movie),
                encode_error(&Mp4Box::Moov(Box::new(movie))),
            ] {
                assert!(matches!(
                    error,
                    Mp4FormatError::InvalidField {
                        box_type: FourCC::STBL,
                        field: "sgpd",
                        reason,
                    } if reason.contains(missing) && reason.contains("esgh")
                ));
            }
            assert_eq!(suffix.as_ref(), b"\0\0\0\x08free");
            assert_eq!(reader.read_remaining_bytes(), suffix);
            assert_eq!(report.tree.nodes[0].status, NodeStatus::Invalid);
            assert_eq!(report.tree.nodes[0].span.byte_range(), 0..raw.len());
            assert_eq!(report.tree.diagnostics.len(), 1);
            assert_eq!(report.tree.diagnostics[0].node_id, report.tree.nodes[0].id);
            let group = report
                .tree
                .nodes
                .iter()
                .find(|node| {
                    node.name() == "grouping_type"
                        && &raw[node.span.byte_range()] == missing.as_bytes()
                })
                .unwrap();
            assert_eq!(
                report.tree.node_at_bit(group.span.start),
                BitHit::Node(group.id)
            );
        }
    }

    #[test]
    fn inventory_isolates_a_bad_hierarchy_without_borrowing_from_another_track() {
        let mut movie = audio_movie(&[EXTN]);
        let mut valid = audio_movie(&[LISTS_EXTN, EXTN]).tracks.remove(0);
        valid.tkhd.track_id = 2;
        movie.tracks.push(valid.clone());
        movie.mvhd.next_track_id = 3;
        let raw = header_and_tracks(&movie);
        assert!(matches!(
            MovieBox::decode_exact(raw.clone()),
            Err(Mp4FormatError::InvalidField {
                box_type: FourCC::STBL,
                field: "sgpd",
                ..
            })
        ));
        for inventory in [
            MovieInventory::read(raw.clone()).unwrap(),
            MovieInventory::inspect(raw.clone()).parsed.unwrap(),
        ] {
            assert_eq!(inventory.tracks.len(), 2);
            assert_eq!(inventory.tracks[0].movie_index, None);
            assert_eq!(inventory.tracks[0].header.as_ref().unwrap().track_id, 1);
            assert_eq!(inventory.tracks[0].entries[0].format, FourCC(*b"resa"));
            assert!(matches!(
                inventory.tracks[0].error,
                Some(Mp4FormatError::InvalidField {
                    box_type: FourCC::STBL,
                    field: "sgpd",
                    ..
                })
            ));
            assert_eq!(inventory.tracks[1].movie_index, Some(0));
            assert_eq!(inventory.movie.tracks, std::slice::from_ref(&valid));
        }
    }

    #[test]
    fn different_samples_can_use_different_hierarchy_entries() {
        let hierarchy = b"\x03\0\0\0esgh\0\0\0\0\0\0\0\x01\0\0\0\x02\
                          \0\0\0\x08\0\0\0\x01extn\0\0\0\x0c\0\0\0\x02stsdothr";
        let mut movie = audio_movie(&[EXTN, hierarchy, OTHER]);
        // Sample 1 uses extn and hierarchy 1. Sample 2 uses othr and hierarchy 2.
        movie.tracks[0].mdia.minf.stbl.sbgp = [
            b"\0\0\0\0esgh\0\0\0\x02\0\0\0\x01\0\0\0\x01\0\0\0\x01\0\0\0\x02",
            b"\0\0\0\0extn\0\0\0\x02\0\0\0\x01\0\0\0\x01\0\0\0\x01\0\0\0\0",
            b"\0\0\0\0othr\0\0\0\x02\0\0\0\x01\0\0\0\0\0\0\0\x01\0\0\0\x01",
        ]
        .map(|raw| {
            SampleGroupMapping::Runs(SampleToGroupBox::decode_exact(raw.as_slice()).unwrap())
        })
        .into();
        let raw = header_and_tracks(&movie);
        let report = MovieBox::inspect_bytes(raw.clone());
        assert_eq!(report.parsed.unwrap(), movie);
        assert_eq!(MovieBox::decode_exact(raw.clone()).unwrap(), movie);
        assert_eq!(movie.encode_to_bytes().unwrap(), raw);
        let order: Vec<_> = report
            .tree
            .nodes
            .iter()
            .filter(|node| node.name() == "sample_group_description_type")
            .map(|node| &raw[node.span.byte_range()])
            .collect();
        assert_eq!(order, [b"extn", b"stsd", b"othr"]);
    }

    #[test]
    fn listed_unknown_groups_round_trip_and_fragmented_hierarchies_can_be_deferred() {
        let mut movie = audio_movie(&[LISTS_EXTN, EXTN, OTHER]);
        // The v2 group need not appear in esgh.
        movie.tracks[0].mdia.minf.stbl.sgpd[2].full_header.version = 2;
        let raw = header_and_tracks(&movie);
        let report = MovieBox::inspect_bytes(raw.clone());
        assert_eq!(report.parsed.unwrap(), movie);
        assert_eq!(MovieBox::decode_exact(raw.clone()).unwrap(), movie);
        assert_eq!(movie.encode_to_bytes().unwrap(), raw);
        let kind = report
            .tree
            .nodes
            .iter()
            .find(|n| n.name() == "sample_group_description_type")
            .unwrap();
        assert_eq!(
            kind.value,
            SyntaxValue::UInt(u32::from_be_bytes(*b"extn").into())
        );
        assert_eq!(&raw[kind.span.byte_range()], b"extn");
        assert_eq!(
            report.tree.node_at_bit(kind.span.start),
            BitHit::Node(kind.id)
        );

        let mut init = audio_movie(&[EXTN]);
        init.tracks[0].mdia.minf.stbl.sgpd[0].default_sample_description_index = Some(0);
        init.mvex = Some(
            MovieExtendsBox::decode_exact(
                &b"\0\0\0\x20trex\0\0\0\0\0\0\0\x01\0\0\0\x01\0\0\0\x01\0\0\0\x04\0\0\0\0"[..],
            )
            .unwrap(),
        );
        let raw = init.encode_to_bytes().unwrap();
        assert_eq!(MovieBox::decode_exact(raw.clone()).unwrap(), init);
        assert_eq!(MovieBox::inspect_bytes(raw.clone()).parsed.unwrap(), init);
        assert_eq!(MovieInventory::read(raw).unwrap().movie, init);
    }

    #[test]
    fn nested_movie_encoders_roll_back_bad_handlers_and_sync_samples() {
        for bad_handler in [true, false] {
            let mut movie = audio_movie(&[EXTN, LISTS_EXTN]);
            let media = &mut movie.tracks[0].mdia;
            if bad_handler {
                media.hdlr.full_header.version = 1;
            } else {
                media.minf.stbl.stss = Some(SyncSampleBox {
                    full_header: Default::default(),
                    sample_numbers: vec![NonZeroU32::new(2).unwrap(), NonZeroU32::MIN],
                });
            }
            for error in [
                encode_error(&movie.tracks[0].mdia),
                encode_error(&movie.tracks[0]),
                encode_error(&movie),
                encode_error(&Mp4Box::Moov(Box::new(movie))),
            ] {
                if bad_handler {
                    assert!(matches!(
                        error,
                        Mp4FormatError::UnsupportedVersion {
                            box_type: FourCC::HDLR,
                            version: 1
                        }
                    ));
                } else {
                    assert!(matches!(
                        error,
                        Mp4FormatError::InvalidField {
                            box_type: FourCC::STSS,
                            field: "sample_number",
                            ..
                        }
                    ));
                }
            }
        }
    }

    #[test]
    fn movie_rolls_back_on_a_late_invalid_meta() {
        let mut movie = audio_movie(&[EXTN, LISTS_EXTN]);
        movie.meta = Some(MetaBox::default());
        for error in [
            encode_error(&movie),
            encode_error(&Mp4Box::Moov(Box::new(movie))),
        ] {
            assert!(matches!(
                error,
                Mp4FormatError::MissingRequiredBox {
                    parent: FourCC::META,
                    child: FourCC::HDLR
                }
            ));
        }
    }
}
