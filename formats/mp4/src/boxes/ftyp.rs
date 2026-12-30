use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use crate::{errors::Mp4FormatError, fourcc::FourCC};

// A brand advertises compatibility. The same FourCC in a sample entry
// names a coding format, and an in-band entry need not be a brand at all.
struct Brand;

crate::fourcc::fourcc_table! {
    Brand, "mp4.brand",
    [
        (media_standards::ISO_14496_12_2026, Some("5.2.3")),
        (media_standards::MP4RA_BRANDS_20261120, None),
        (media_standards::AV2_ISOBMFF_20261221, Some("3.1")),
    ],
    [
        FourCC::ISOM.value("ISO base media file format."),
        FourCC::ISO2.value("ISO base media file format, 2004 edition."),
        FourCC::registered(b"iso3", "ISO base media file format version 3."),
        FourCC::registered(b"iso4", "ISO base media file format version 4."),
        FourCC::ISO5.value("ISO base media file format version 5."),
        FourCC::ISO6.value("ISO base media file format version 6."),
        FourCC::registered(b"iso7", "ISO base media file format version 7."),
        FourCC::registered(b"iso8", "ISO base media file format version 8."),
        FourCC::registered(b"iso9", "ISO base media file format version 9."),
        FourCC::registered(b"isoa", "ISO base media file format version A."),
        FourCC::registered(b"isob", "ISO base media file format version B."),
        FourCC::registered(b"isoc", "ISO base media file format version C."),
        FourCC::registered(b"isod", "ISO base media file format version D."),
        FourCC::registered(b"relo", "Relative addressing signalled as part of a brand combination."),
        FourCC::registered(b"unif", "ISO base media files using unified identifiers."),
        FourCC::registered(b"saie", "Extended auxiliary information sizes in saiz version 1 or 2."),
        FourCC::registered(b"piff", "Protected Interoperable File Format."),
        FourCC::registered(b"comp", "ISO base media files using compressed boxes."),
        FourCC::registered(b"mp71", "File-level MPEG-7 metadata."),
        FourCC::MP41.value("MP4 file format version 1."),
        FourCC::MP42.value("MP4 file format version 2."),
        FourCC::QT.value("QuickTime movie."),
        FourCC::AVC1.value("ISO base media file format with AVC extensions."),
        FourCC::AV01.value("AV1 file format binding."),
        FourCC::AV02.value("AV2 file format binding for either av02 or au02 entries."),
        FourCC::CMFC.value("CMAF structural brand."),
        FourCC::registered(b"cmf2", "CMAF structural brand further restricting cmfc."),
        FourCC::registered(b"cmfr", "CMAF chunk providing random access."),
        FourCC::CMFF.value("CMAF fragment."),
        FourCC::CMFL.value("CMAF chunk."),
        FourCC::CMFS.value("CMAF segment."),
        FourCC::registered(b"aid3", "Timed ID3 metadata carried in CMAF."),
        FourCC::registered(b"caaa", "CMAF adaptive AAC audio."),
        FourCC::registered(b"caac", "CMAF core AAC audio."),
        FourCC::registered(b"cama", "CMAF adaptive multichannel AAC audio."),
        FourCC::registered(b"camc", "CMAF multichannel AAC audio."),
        FourCC::registered(b"casu", "CMAF audio using MPEG-D USAC."),
        FourCC::registered(b"ca4m", "CMAF AC-4 Main audio."),
        FourCC::registered(b"ca4s", "CMAF AC-4 single-stream audio."),
        FourCC::registered(b"ceac", "CMAF audio using Enhanced AC-3."),
        FourCC::registered(b"cmhm", "CMAF low-complexity MPEG-H 3D audio using mhm2."),
        FourCC::registered(b"cmhs", "CMAF low-complexity MPEG-H 3D audio using mhm1."),
        FourCC::registered(b"cmh1", "Single-stream MPEG-H Baseline audio in CMAF."),
        FourCC::registered(b"cmh2", "Multistream MPEG-H Baseline audio in CMAF."),
        FourCC::registered(b"cfhd", "CMAF high-definition AVC."),
        FourCC::registered(b"cfsd", "CMAF standard-definition AVC."),
        FourCC::registered(b"chdf", "CMAF HDHF profile for AVC."),
        FourCC::registered(b"chd1", "CMAF HDR10 video using HEVC."),
        FourCC::registered(b"chd2", "CMAF high frame rate HDR10H video using HEVC."),
        FourCC::registered(b"chh1", "CMAF HHD10 profile for HEVC."),
        FourCC::registered(b"chhd", "CMAF HHD8 profile for HEVC."),
        FourCC::registered(b"cint", "CMAF interlaced INT10 video."),
        FourCC::registered(b"clg1", "CMAF HLG10 video using HEVC."),
        FourCC::registered(b"clg2", "CMAF high frame rate HLG10H video using HEVC."),
        FourCC::registered(b"csh1", "CMAF scalable HEVC."),
        FourCC::registered(b"cud1", "CMAF UHD10 profile for HEVC."),
        FourCC::registered(b"cud2", "CMAF high frame rate UHD10H video using HEVC."),
        FourCC::registered(b"cud8", "CMAF UHD8 profile for HEVC."),
        FourCC::registered(b"cud9", "CMAF high frame rate UHD8H video using HEVC."),
        FourCC::registered(b"cvvc", "CMAF baseline VVC video."),
        FourCC::registered(b"clv1", "CMAF profile for low-complexity enhancement video coding."),
        FourCC::registered(b"cevb", "CMAF video using the EVC Baseline profile."),
        FourCC::registered(b"cevm", "CMAF video using the EVC Main profile."),
        FourCC::registered(b"cvvm", "Constrained multilayer VVC for ATSC in CMAF."),
        FourCC::registered(b"cafr", "ATSC full-range constrained baseline VVC in CMAF."),
        FourCC::registered(b"ccea", "Supplementary CEA-608 or CEA-708 caption data in CMAF."),
        FourCC::registered(b"cwvt", "CMAF subtitles using WebVTT."),
        FourCC::registered(b"im1i", "CMAF subtitles using the IMSC 1 image profile."),
        FourCC::registered(b"im1t", "CMAF subtitles using the IMSC 1 text profile."),
        FourCC::registered(b"im2i", "CMAF subtitles using the IMSC 1.1 image profile."),
        FourCC::registered(b"im2t", "CMAF subtitles using the IMSC 1.1 text profile."),
        FourCC::DASH.value("DASH file with movie fragments and a segment index."),
        FourCC::registered(b"dsms", "Self-initializing DASH media segment."),
        FourCC::EMSG.value("DASH segment signalling the presence of event messages."),
        FourCC::registered(b"lmsg", "Last media segment indicator for DASH."),
        FourCC::registered(b"sims", "DASH media segment with sub-indexes."),
        FourCC::registered(b"risx", "DASH representation index covering MPEG-2 transport stream segments."),
        FourCC::registered(b"sisx", "DASH single index covering MPEG-2 transport stream segments."),
        FourCC::registered(b"ssss", "DASH subsegment index covering MPEG-2 transport stream segments."),
        FourCC::MSDH.value("DASH media segment in the general ISO BMFF format."),
        FourCC::MSIX.value("DASH indexed media segment in ISO BMFF."),
        FourCC::registered(b"avci", "Images and image collections coded using AVC."),
        FourCC::registered(b"avcs", "AVC image sequences."),
        FourCC::registered(b"avif", "AV1 image file format."),
        FourCC::registered(b"avis", "AV1 image sequences."),
        FourCC::registered(b"avio", "AV1 images restricted to intra coding."),
        FourCC::registered(b"heic", "HEVC images and image collections."),
        FourCC::registered(b"heix", "HEVC images and image collections using the extended brand."),
        FourCC::registered(b"hevc", "HEVC image sequences."),
        FourCC::registered(b"hevx", "HEVC image sequences using the extended brand."),
        FourCC::registered(b"muxa", "Apple HEVC video with an alpha channel."),
        FourCC::registered(b"vvic", "VVC coded image item."),
        FourCC::registered(b"vvis", "VVC coded image sequence."),
        FourCC::registered(b"mif1", "Structural brand for image files."),
        FourCC::registered(b"msf1", "Structural brand for image sequences."),
        FourCC::registered(b"M4A ", "iTunes MPEG-4 audio file."),
        FourCC::registered(b"M4B ", "iTunes audiobook."),
        FourCC::registered(b"M4P ", "Protected iTunes audio."),
        FourCC::registered(b"M4V ", "Protected iTunes audio and video."),
        FourCC::registered(b"3gp4", "3GPP Release 4 file."),
        FourCC::registered(b"3gp5", "3GPP Release 5 file."),
        FourCC::registered(b"3gp6", "3GPP Release 6 basic profile."),
        FourCC::registered(b"3gp7", "3GPP Release 7 file."),
        FourCC::registered(b"3gmA", "3GPP DASH media segment."),
    ]
}

/// `FileTypeBox` (`ftyp` payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ftyp", spec = media_standards::ISO_14496_12_2026, syntax = "5.2.2")]
pub struct FileTypeBox {
    /// Primary 4-character brand identifier describing the best-use file specification.
    #[wire(values = Brand, fourcc)]
    pub major_brand: FourCC,
    /// Informative version whose encoding and interpretation are defined by major_brand.
    #[wire(domain = Contextual)]
    pub minor_version: u32,
    /// Sequential 4-character brand identifiers (indexed from 0) to the end of the box listing compatible specifications.
    #[wire(values = Brand, fourcc)]
    pub compatible_brands: Vec<FourCC>,
}

impl FileTypeBox {
    pub fn has_compatible_brand(&self, brand: FourCC) -> bool {
        self.major_brand == brand || self.compatible_brands.contains(&brand)
    }
}

impl WireInspect for FileTypeBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let major_brand = FourCC::from_be_u32(c.u32_be(f.major_brand)?);
        let minor_version = c.u32_be(f.minor_version)?;
        if !c.remaining().is_multiple_of(4) {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::FTYP,
                field: "compatible_brands",
                reason: "trailing non-4-byte-aligned compatible brands".to_owned(),
            });
        }
        let mut compatible_brands = Vec::with_capacity(c.remaining() / 4);
        let mut idx = 0u32;
        while c.has_remaining() {
            compatible_brands.push(FourCC::from_be_u32(
                c.u32_be_indexed(f.compatible_brands, idx)?,
            ));
            idx = idx.saturating_add(1);
        }
        Ok(Self {
            major_brand,
            minor_version,
            compatible_brands,
        })
    }
}

impl WireDecode for FileTypeBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for FileTypeBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_slice(self.major_brand.as_bytes());
        writer.write_u32_be(self.minor_version);
        for brand in &self.compatible_brands {
            writer.write_slice(brand.as_bytes());
        }
        Ok(())
    }
}
