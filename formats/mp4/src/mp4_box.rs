use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use crate::{
    box_type::BoxType,
    boxes::{
        EventMessageBox, FileTypeBox, FreeSpaceBox, MediaDataBox, MetaBox, MovieBox,
        MovieFragmentBox, MovieFragmentRandomAccessBox, ProducerReferenceTimeBox,
        ProgressiveDownloadInfoBox, ProtectionSystemSpecificHeaderBox, SegmentIndexBox,
        SegmentTypeBox, SubsegmentIndexBox, UserDataBox,
    },
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{BoxHeader, RawBox, encode_box, finish_exact_sub},
};

/// Top-level ISO BMFF / MP4 box AST enumerating all supported standard boxes plus [`RawBox`] fallback.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "mp4_box")]
#[wire_scope(box_header)]
#[wire_scope(box_payload)]
#[wire_scope(ftyp)]
#[wire_scope(styp)]
#[wire_scope(pdin)]
#[wire_scope(moov)]
#[wire_scope(moof)]
#[wire_scope(mdat)]
#[wire_scope(free)]
#[wire_scope(skip)]
#[wire_scope(sidx)]
#[wire_scope(ssix)]
#[wire_scope(prft)]
#[wire_scope(emsg)]
#[wire_scope(mfra)]
#[wire_scope(pssh)]
#[wire_scope(meta)]
#[wire_scope(udta)]
#[wire_transient(unknown_payload)]
pub enum Mp4Box {
    Ftyp(FileTypeBox),
    Styp(SegmentTypeBox),
    Pdin(ProgressiveDownloadInfoBox),
    Moov(Box<MovieBox>),
    Moof(MovieFragmentBox),
    Mdat(MediaDataBox),
    Free(FreeSpaceBox),
    Skip(FreeSpaceBox),
    Sidx(SegmentIndexBox),
    Ssix(SubsegmentIndexBox),
    Prft(ProducerReferenceTimeBox),
    Emsg(EventMessageBox),
    Mfra(MovieFragmentRandomAccessBox),
    Pssh(ProtectionSystemSpecificHeaderBox),
    Meta(MetaBox),
    Udta(UserDataBox),
    Unknown(RawBox),
}

impl Mp4Box {
    /// Return the canonical [`BoxType`] for this box node.
    pub fn box_type(&self) -> BoxType {
        match self {
            Self::Ftyp(_) => BoxType::Ftyp,
            Self::Styp(_) => BoxType::Styp,
            Self::Pdin(_) => BoxType::Pdin,
            Self::Moov(_) => BoxType::Moov,
            Self::Moof(_) => BoxType::Moof,
            Self::Mdat(_) => BoxType::Mdat,
            Self::Free(_) => BoxType::Free,
            Self::Skip(_) => BoxType::Skip,
            Self::Sidx(_) => BoxType::Sidx,
            Self::Ssix(_) => BoxType::Ssix,
            Self::Prft(_) => BoxType::Prft,
            Self::Emsg(_) => BoxType::Emsg,
            Self::Mfra(_) => BoxType::Mfra,
            Self::Pssh(_) => BoxType::Pssh,
            Self::Meta(_) => BoxType::Meta,
            Self::Udta(_) => BoxType::Udta,
            Self::Unknown(raw) => BoxType::from_header(&raw.header),
        }
    }

    /// Parse a top-level [`Mp4Box`] from an already framed [`RawBox`].
    pub fn decode_from_raw(raw: &RawBox) -> Mp4FormatResult<Self> {
        let t = raw.header.box_type;
        let payload = raw.payload.clone();
        Ok(if t == FourCC::FTYP {
            Self::Ftyp(FileTypeBox::decode_exact(payload)?)
        } else if t == FourCC::STYP {
            Self::Styp(SegmentTypeBox::decode_exact(payload)?)
        } else if t == FourCC::PDIN {
            Self::Pdin(ProgressiveDownloadInfoBox::decode_exact(payload)?)
        } else if t == FourCC::MOOV {
            Self::Moov(Box::new(MovieBox::decode_exact(payload)?))
        } else if t == FourCC::MOOF {
            Self::Moof(MovieFragmentBox::decode_exact(payload)?)
        } else if t == FourCC::MDAT {
            Self::Mdat(MediaDataBox::decode_exact(payload)?)
        } else if t == FourCC::FREE {
            Self::Free(FreeSpaceBox::free(payload))
        } else if t == FourCC::SKIP {
            Self::Skip(FreeSpaceBox::skip(payload))
        } else if t == FourCC::SIDX {
            Self::Sidx(SegmentIndexBox::decode_exact(payload)?)
        } else if t == FourCC::SSIX {
            Self::Ssix(SubsegmentIndexBox::decode_exact(payload)?)
        } else if t == FourCC::PRFT {
            Self::Prft(ProducerReferenceTimeBox::decode_exact(payload)?)
        } else if t == FourCC::EMSG {
            Self::Emsg(EventMessageBox::decode_exact(payload)?)
        } else if t == FourCC::MFRA {
            Self::Mfra(MovieFragmentRandomAccessBox::decode_exact(payload)?)
        } else if t == FourCC::PSSH {
            Self::Pssh(ProtectionSystemSpecificHeaderBox::decode_exact(payload)?)
        } else if t == FourCC::META {
            Self::Meta(MetaBox::decode_exact(payload)?)
        } else if t == FourCC::UDTA {
            Self::Udta(UserDataBox::decode_exact(payload)?)
        } else {
            Self::Unknown(raw.clone())
        })
    }

    /// Serialize this box including its complete outer ISO BMFF box header.
    pub fn encode_to_box_bytes(&self) -> Mp4FormatResult<Bytes> {
        match self {
            Self::Ftyp(b) => encode_box(FourCC::FTYP, b),
            Self::Styp(b) => encode_box(FourCC::STYP, b),
            Self::Pdin(b) => encode_box(FourCC::PDIN, b),
            Self::Moov(b) => encode_box(FourCC::MOOV, b.as_ref()),
            Self::Moof(b) => encode_box(FourCC::MOOF, b),
            Self::Mdat(b) => encode_box(FourCC::MDAT, b),
            Self::Free(b) => encode_box(FourCC::FREE, b),
            Self::Skip(b) => encode_box(FourCC::SKIP, b),
            Self::Sidx(b) => encode_box(FourCC::SIDX, b),
            Self::Ssix(b) => encode_box(FourCC::SSIX, b),
            Self::Prft(b) => encode_box(FourCC::PRFT, b),
            Self::Emsg(b) => encode_box(FourCC::EMSG, b),
            Self::Mfra(b) => encode_box(FourCC::MFRA, b),
            Self::Pssh(b) => encode_box(FourCC::PSSH, b),
            Self::Meta(b) => encode_box(FourCC::META, b),
            Self::Udta(b) => encode_box(FourCC::UDTA, b),
            Self::Unknown(raw) => raw.encode_to_bytes(),
        }
    }
}

impl WireInspect for Mp4Box {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let header = c.scope(f.box_header, BoxHeader::decode_wire)?;
        let payload_len = match header.payload_size {
            Some(sz) => usize::try_from(sz)
                .map_err(|_| Mp4FormatError::SizeOverflow("top-level box payload"))?,
            None => c.remaining(),
        };
        if c.remaining() < payload_len {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: header.box_type,
                expected: payload_len as u64,
                actual: c.remaining() as u64,
            });
        }
        c.sub_bytes(f.box_payload, payload_len, |sub| {
            let t = header.box_type;
            let parsed = if t == FourCC::FTYP {
                let b = sub.scope(f.ftyp, FileTypeBox::decode_wire)?;
                finish_exact_sub(sub)?;
                Self::Ftyp(b)
            } else if t == FourCC::STYP {
                let b = sub.scope(f.styp, SegmentTypeBox::decode_wire)?;
                finish_exact_sub(sub)?;
                Self::Styp(b)
            } else if t == FourCC::PDIN {
                let b = sub.scope(f.pdin, ProgressiveDownloadInfoBox::decode_wire)?;
                finish_exact_sub(sub)?;
                Self::Pdin(b)
            } else if t == FourCC::MOOV {
                let b = sub.scope(f.moov, MovieBox::decode_wire)?;
                finish_exact_sub(sub)?;
                Self::Moov(Box::new(b))
            } else if t == FourCC::MOOF {
                let b = sub.scope(f.moof, MovieFragmentBox::decode_wire)?;
                finish_exact_sub(sub)?;
                Self::Moof(b)
            } else if t == FourCC::MDAT {
                let b = sub.scope(f.mdat, MediaDataBox::decode_wire)?;
                finish_exact_sub(sub)?;
                Self::Mdat(b)
            } else if t == FourCC::FREE {
                let b = sub.scope(f.free, FreeSpaceBox::decode_wire)?;
                finish_exact_sub(sub)?;
                Self::Free(b)
            } else if t == FourCC::SKIP {
                let mut b = sub.scope(f.skip, FreeSpaceBox::decode_wire)?;
                b.box_type = FourCC::SKIP;
                finish_exact_sub(sub)?;
                Self::Skip(b)
            } else if t == FourCC::SIDX {
                let b = sub.scope(f.sidx, SegmentIndexBox::decode_wire)?;
                finish_exact_sub(sub)?;
                Self::Sidx(b)
            } else if t == FourCC::SSIX {
                let b = sub.scope(f.ssix, SubsegmentIndexBox::decode_wire)?;
                finish_exact_sub(sub)?;
                Self::Ssix(b)
            } else if t == FourCC::PRFT {
                let b = sub.scope(f.prft, ProducerReferenceTimeBox::decode_wire)?;
                finish_exact_sub(sub)?;
                Self::Prft(b)
            } else if t == FourCC::EMSG {
                let b = sub.scope(f.emsg, EventMessageBox::decode_wire)?;
                finish_exact_sub(sub)?;
                Self::Emsg(b)
            } else if t == FourCC::MFRA {
                let b = sub.scope(f.mfra, MovieFragmentRandomAccessBox::decode_wire)?;
                finish_exact_sub(sub)?;
                Self::Mfra(b)
            } else if t == FourCC::PSSH {
                let b = sub.scope(f.pssh, ProtectionSystemSpecificHeaderBox::decode_wire)?;
                finish_exact_sub(sub)?;
                Self::Pssh(b)
            } else if t == FourCC::META {
                let b = sub.scope(f.meta, MetaBox::decode_wire)?;
                finish_exact_sub(sub)?;
                Self::Meta(b)
            } else if t == FourCC::UDTA {
                let b = sub.scope(f.udta, UserDataBox::decode_wire)?;
                finish_exact_sub(sub)?;
                Self::Udta(b)
            } else {
                let payload = sub.remaining_bytes(f.unknown_payload);
                Self::Unknown(RawBox { header, payload })
            };
            Ok(parsed)
        })
    }
}

impl WireDecode for Mp4Box {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Mp4Box {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let bytes = self.encode_to_box_bytes()?;
        writer.write_slice(&bytes);
        Ok(())
    }
}
