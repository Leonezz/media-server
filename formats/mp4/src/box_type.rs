use std::{borrow::Cow, fmt};

use wire_codec::InspectLabel;

use crate::{fourcc::FourCC, header::BoxHeader};

/// Specification family defining an ISO BMFF / MP4 box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoxSpec {
    Iso14496_12,
    Iso14496_14,
    Iso14496_15,
    Iso23009_1,
    Iso23001_7,
    Av1Isobmff,
    Av2Isobmff,
    VpCodecIsobmff,
    OpusIsobmff,
    EtsiTs102366,
    Cta861_3,
    QuickTime,
    Unknown,
}

/// Static metadata describing a known [`BoxType`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BoxMeta {
    pub spec: BoxSpec,
    pub is_full_box: bool,
    pub is_container: bool,
}

/// Enumerated standard ISO BMFF / MP4 box types plus `Uuid` and `Unknown` fallbacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoxType {
    // File & top-level
    Ftyp,
    Styp,
    Pdin,
    Moov,
    Moof,
    Mdat,
    Free,
    Skip,
    Meta,
    Udta,
    Cprt,

    // Movie & track hierarchy (ISO/IEC 14496-12)
    Mvhd,
    Trak,
    Tkhd,
    Tref,
    Trgr,
    Msrc,
    Ster,
    Edts,
    Elst,
    Mdia,
    Mdhd,
    Hdlr,
    Minf,
    Vmhd,
    Smhd,
    Nmhd,
    Sthd,
    Hmhd,
    Dinf,
    Dref,
    Alias,
    Url,
    Urn,
    Stbl,

    // Sample tables & sample grouping (ISO/IEC 14496-12)
    Stsd,
    Stts,
    Ctts,
    Stsc,
    Stsz,
    Stz2,
    Stco,
    Co64,
    Stss,
    Sdtp,
    Sbgp,
    Csgp,
    Sgpd,

    // Movie extends & fragments (ISO/IEC 14496-12 / 23009-1 / 23000-19)
    Mvex,
    Mehd,
    Trex,
    Leva,
    Trep,
    Mfhd,
    Traf,
    Tfhd,
    Tfdt,
    Trun,
    Sidx,
    Ssix,
    Prft,
    Emsg,
    Mfra,
    Tfra,
    Mfro,

    // Sample entries & codec configuration
    Avc1,
    Avc3,
    AvcC,
    Hvc1,
    Hev1,
    HvcC,
    Vvc1,
    Vvi1,
    VvcC,
    Av01,
    Av1C,
    Av02,
    Au02,
    Av2C,
    Au2C,
    Vp08,
    Vp09,
    VpcC,
    Mp4a,
    Esds,
    Opus,
    DOps,
    Ac3,
    Dac3,
    Ec3,
    Dec3,
    Apco,
    Apcs,
    Apcn,
    Apch,
    Ap4h,
    Ap4x,
    Almo,
    Glbl,
    Wave,

    // Visual, color, HDR, bitrate, and audio layout child boxes
    Pasp,
    Pixi,
    Btrt,
    Colr,
    Clap,
    Clli,
    Mdcv,
    Fiel,
    Chnl,
    Srat,

    // Common encryption / protection (ISO/IEC 23001-7 & 14496-12 §8.12)
    Pssh,
    Sinf,
    Frma,
    Schm,
    Schi,
    Tenc,
    Senc,
    Saiz,
    Saio,
    Encv,
    Enca,

    /// ISO/IEC 14496-12 §4.2 extended UUID box (`uuid` + 16-byte usertype).
    Uuid([u8; 16]),
    /// Unregistered, proprietary, or out-of-scope FourCC.
    Unknown(FourCC),
}

struct BoxCatalogRow {
    box_type: BoxType,
    fourcc: FourCC,
    meta: BoxMeta,
}

const fn row(
    box_type: BoxType,
    fourcc: FourCC,
    spec: BoxSpec,
    is_full_box: bool,
    is_container: bool,
) -> BoxCatalogRow {
    BoxCatalogRow {
        box_type,
        fourcc,
        meta: BoxMeta {
            spec,
            is_full_box,
            is_container,
        },
    }
}

use BoxSpec::*;

/// The original format in frma is a sample entry code, never an arbitrary box.
pub(crate) struct SampleEntryFormat;

/// A relation is carried by the type of a child box in tref. It is not
/// repeated in the payload decoded by TrackReferenceTypeBox.
pub(crate) struct TrackReferenceType;

// A child header can name a format or relation, but free space and an
// extended UUID retain their header meanings in every such container.
macro_rules! child_box_table {
    ($raw:ident, $raw_name:literal => $ty:ident, $name:literal, $sources:tt, $entries:tt) => {
        crate::fourcc::fourcc_table! { $raw, $raw_name, $sources, $entries }
        child_box_table! { $ty, $name, $sources, $entries }
    };
    ($ty:ident, $name:literal, [$($source:tt,)+], [$($entry:expr,)+]) => {
        pub(crate) struct $ty;
        crate::fourcc::fourcc_table! {
            $ty, $name,
            [(media_standards::ISO_14496_12_2026, Some("4.2.3")), $($source,)+],
            [codes::FREE, codes::SKIP, codes::UUID, $($entry,)+]
        }
    };
}

// Keep the runtime catalog and the wire indexes on the same FourCCs.
// A registered type need not have a BoxType variant or a payload decoder.
macro_rules! box_catalog {
    (
        boxes { $($kind:ident, $cc:ident, $spec:ident, $full:literal, $container:literal, $description:literal;)+ }
        sample_entries { $($entry:ident, $format:ident, $source:ident, $is_full:literal, $is_container:literal, $meaning:literal;)+ }
        registered_entries { $($registered:expr,)+ }
        registered_data_entries { $($data_entry:expr,)+ }
        track_references { $($reference:expr,)+ }
    ) => {
        static CATALOG: &[BoxCatalogRow] = &[
            $(row(BoxType::$kind, FourCC::$cc, $spec, $full, $container),)+
            $(row(BoxType::$entry, FourCC::$format, $source, $is_full, $is_container),)+
        ];

        mod codes {
            use super::FourCC;
            $(pub(super) const $cc: wire_codec::ValueInfo = FourCC::$cc.value($description);)+
            pub(super) const UUID: wire_codec::ValueInfo =
                FourCC::UUID.value("Extended box type identified by the following UUID.");
        }

        child_box_table! {
            TrackReferenceType, "mp4.track_reference_type" => TrackReferenceBoxType, "mp4.tref.box_type",
            [
                (media_standards::ISO_14496_12_2026, Some("8.3.3.3")),
                (media_standards::MP4RA_TRACK_REFERENCES_20261120, None),
            ],
            [$($reference,)+]
        }
        child_box_table! {
            SampleEntryFormat, "mp4.sample_entry_format" => SampleEntryBoxType, "mp4.stsd.box_type",
            [
                (media_standards::MP4RA_CODECS_20261227, None),
                (media_standards::AV2_ISOBMFF_20261221, Some("3.2")),
            ],
            [$(FourCC::$format.value($meaning),)+ $($registered,)+]
        }
        child_box_table! {
            DataEntryBoxType, "mp4.dref.box_type",
            [
                (media_standards::ISO_14496_12_2026, Some("8.7.2.2")),
                (media_standards::QTFF, None),
            ],
            [codes::URL_, codes::URN_, codes::ALIS, $($data_entry,)+]
        }

        crate::fourcc::fourcc_table! {
            BoxType, "mp4.box_type",
            [
                (media_standards::ISO_14496_12_2026, Some("4.2.3")),
                (media_standards::MP4RA_BOXES_20261120, None),
                (media_standards::MP4RA_SAMPLE_ENTRY_BOXES_20261227, None),
                (media_standards::MP4RA_CODECS_20261227, None),
                (media_standards::MP4RA_TRACK_REFERENCES_20261120, None),
                (media_standards::AV2_ISOBMFF_20261221, Some("3.2")),
            ],
            [
                $(codes::$cc,)+
                $(FourCC::$format.value($meaning),)+
                $($data_entry,)+
                $($reference,)+
                codes::UUID,
                FourCC::registered(b"pitm", "Primary item reference."),
                FourCC::registered(b"grpl", "List of entity groups."),
                FourCC::registered(b"idat", "Data of items in a metadata box."),
                FourCC::registered(b"iinf", "Metadata item information."),
                FourCC::registered(b"iloc", "Storage locations of metadata items."),
                FourCC::registered(b"infe", "Description of one metadata item."),
                FourCC::registered(b"ipco", "Properties applicable to items."),
                FourCC::registered(b"ipma", "Links between items and properties."),
                FourCC::registered(b"ipro", "Item protection information."),
                FourCC::registered(b"iprp", "Item properties and their associations."),
                FourCC::registered(b"iref", "Relationships between items."),
                $($registered,)+
                FourCC::VTT_C.value("WebVTT configuration."),
                FourCC::VTTC.value("WebVTT cue."),
                FourCC::VTTE.value("Empty WebVTT sample."),
                FourCC::IDEN.value("WebVTT cue identifier."),
                FourCC::STTG.value("WebVTT cue settings."),
                FourCC::CTIM.value("WebVTT cue time."),
                FourCC::PAYL.value("WebVTT cue text."),
            ]
        }
    };
}

box_catalog! {
    // Variant, FourCC, specification, FullBox, container, wire meaning.
    boxes {
        Ftyp, FTYP, Iso14496_12, false, false, "File type and compatible brands.";
        Styp, STYP, Iso14496_12, false, false, "Media segment type and compatible brands.";
        Pdin, PDIN, Iso14496_12, true, false, "Progressive download rates and initial delays.";
        Moov, MOOV, Iso14496_12, false, true, "Movie metadata and track definitions.";
        Moof, MOOF, Iso14496_12, false, true, "Movie fragment header and track fragments.";
        Mdat, MDAT, Iso14496_12, false, false, "Media data containing sample bytes.";
        Free, FREE, Iso14496_12, false, false, "Unused file space.";
        Skip, SKIP, Iso14496_12, false, false, "Skippable free space.";
        Meta, META, Iso14496_12, true, true, "Metadata with a format-specific handler.";
        Udta, UDTA, Iso14496_12, false, true, "User data container.";
        Cprt, CPRT, Iso14496_12, true, false, "Copyright declaration.";
        Mvhd, MVHD, Iso14496_12, true, false, "Movie timing and presentation defaults.";
        Trak, TRAK, Iso14496_12, false, true, "One track of the presentation.";
        Tkhd, TKHD, Iso14496_12, true, false, "Track identity, timing and presentation properties.";
        Tref, TREF, Iso14496_12, false, true, "Typed references to tracks or track groups.";
        Trgr, TRGR, Iso14496_12, false, true, "Groups of tracks sharing common properties.";
        Msrc, MSRC, Iso14496_12, true, false, "Multi-source track group.";
        Ster, STER, Iso14496_12, true, false, "Stereo video track group.";
        Edts, EDTS, Iso14496_12, false, true, "Edit container.";
        Elst, ELST, Iso14496_12, true, false, "Edits mapping presentation time to media time.";
        Mdia, MDIA, Iso14496_12, false, true, "Media information for one track.";
        Mdhd, MDHD, Iso14496_12, true, false, "Media timebase, duration and language.";
        Hdlr, HDLR, Iso14496_12, true, false, "Handler definition.";
        Minf, MINF, Iso14496_12, false, true, "Media-specific information and sample tables.";
        Vmhd, VMHD, Iso14496_12, true, false, "Video media header.";
        Smhd, SMHD, Iso14496_12, true, false, "Sound media header.";
        Nmhd, NMHD, Iso14496_12, true, false, "Null media header.";
        Sthd, STHD, Iso14496_12, true, false, "Subtitle media header.";
        Hmhd, HMHD, Iso14496_12, true, false, "Hint media header.";
        Dinf, DINF, Iso14496_12, false, true, "Data information.";
        Dref, DREF, Iso14496_12, true, true, "Data references for sample descriptions.";
        Alias, ALIS, QuickTime, true, false, "QuickTime alias data reference.";
        Url, URL_, Iso14496_12, true, false, "URL data reference.";
        Urn, URN_, Iso14496_12, true, false, "URN data reference.";
        Stbl, STBL, Iso14496_12, false, true, "Sample table container.";
        Stsd, STSD, Iso14496_12, true, true, "Sample descriptions.";
        Stts, STTS, Iso14496_12, true, false, "Decoding time deltas by sample run.";
        Ctts, CTTS, Iso14496_12, true, false, "Composition time offsets by sample run.";
        Stsc, STSC, Iso14496_12, true, false, "Sample-to-chunk mapping.";
        Stsz, STSZ, Iso14496_12, true, false, "Default or per-sample sizes.";
        Stz2, STZ2, Iso14496_12, true, false, "Compact sample sizes.";
        Stco, STCO, Iso14496_12, true, false, "32-bit chunk offsets.";
        Co64, CO64, Iso14496_12, true, false, "64-bit chunk offsets.";
        Stss, STSS, Iso14496_12, true, false, "Sync sample numbers.";
        Sdtp, SDTP, Iso14496_12, true, false, "Sample dependency information.";
        Sbgp, SBGP, Iso14496_12, true, false, "Sample-to-group mapping.";
        Csgp, CSGP, Iso14496_12, true, false, "Compact sample-to-group mapping.";
        Sgpd, SGPD, Iso14496_12, true, false, "Sample group descriptions.";
        Mvex, MVEX, Iso14496_12, false, true, "Movie fragment defaults and properties.";
        Mehd, MEHD, Iso14496_12, true, false, "Overall duration of the fragmented movie.";
        Trex, TREX, Iso14496_12, true, false, "Track defaults for movie fragments.";
        Leva, LEVA, Iso14496_12, true, false, "Assignments of tracks or sample groups to levels.";
        Trep, TREP, Iso14496_12, true, false, "Track extension properties.";
        Mfhd, MFHD, Iso14496_12, true, false, "Movie fragment sequence header.";
        Traf, TRAF, Iso14496_12, false, true, "Track fragment.";
        Tfhd, TFHD, Iso14496_12, true, false, "Track fragment header and sample defaults.";
        Tfdt, TFDT, Iso14496_12, true, false, "Base media decode time of a track fragment.";
        Trun, TRUN, Iso14496_12, true, false, "Run of samples in a track fragment.";
        Sidx, SIDX, Iso14496_12, true, false, "Segment index.";
        Ssix, SSIX, Iso14496_12, true, false, "Subsegment byte ranges by level.";
        Prft, PRFT, Iso14496_12, true, false, "Producer wall clock and media time reference.";
        Emsg, EMSG, Iso23009_1, true, false, "Timed event message.";
        Mfra, MFRA, Iso14496_12, false, true, "Movie fragment random access index.";
        Tfra, TFRA, Iso14496_12, true, false, "Random access entries for a track.";
        Mfro, MFRO, Iso14496_12, true, false, "Size of the enclosing movie fragment random access box.";
        AvcC, AVCC, Iso14496_15, false, false, "AVC decoder configuration.";
        HvcC, HVCC, Iso14496_15, false, false, "HEVC decoder configuration.";
        VvcC, VVCC, Iso14496_15, true, false, "VVC decoder configuration.";
        Av1C, AV1C, Av1Isobmff, false, false, "AV1 codec configuration.";
        Av2C, AV2C, Av2Isobmff, false, false, "AV2 out-of-band configuration.";
        Au2C, AU2C, Av2Isobmff, false, false, "AV2 in-band capability limits.";
        VpcC, VPCC, VpCodecIsobmff, true, false, "VP codec configuration.";
        Esds, ESDS, Iso14496_14, true, false, "Elementary stream descriptor.";
        DOps, DOPS, OpusIsobmff, false, false, "Opus decoder configuration.";
        Dac3, DAC3, EtsiTs102366, false, false, "AC-3 configuration.";
        Dec3, DEC3, EtsiTs102366, false, false, "Enhanced AC-3 configuration.";
        Almo, ALMO, QuickTime, false, false, "QuickTime alpha interpretation.";
        Wave, WAVE, QuickTime, false, true, "QuickTime sound description extensions.";
        Glbl, GLBL, QuickTime, false, false, "Codec-specific global header.";
        Pasp, PASP, Iso14496_12, false, false, "Pixel aspect ratio.";
        Pixi, PIXI, Iso14496_12, true, false, "Pixel channel information.";
        Btrt, BTRT, Iso14496_12, false, false, "Decoder buffer size and bitrate.";
        Colr, COLR, Iso14496_12, false, false, "Colour description.";
        Clap, CLAP, Iso14496_12, false, false, "Clean aperture.";
        Clli, CLLI, Cta861_3, false, false, "Content light level information.";
        Mdcv, MDCV, Cta861_3, false, false, "Mastering display colour volume.";
        Fiel, FIEL, QuickTime, false, false, "QuickTime field handling.";
        Chnl, CHNL, Iso14496_12, true, false, "Audio channel layout.";
        Srat, SRAT, Iso14496_12, true, false, "Audio sampling rate.";
        Pssh, PSSH, Iso23001_7, true, false, "Protection system initialization data.";
        Sinf, SINF, Iso14496_12, false, true, "Protection scheme information.";
        Frma, FRMA, Iso14496_12, false, false, "Original unprotected data format.";
        Schm, SCHM, Iso14496_12, true, false, "Protection scheme type and version.";
        Schi, SCHI, Iso14496_12, false, true, "Scheme-specific information.";
        Tenc, TENC, Iso23001_7, true, false, "Track encryption defaults.";
        Senc, SENC, Iso23001_7, true, false, "Sample encryption information.";
        Saiz, SAIZ, Iso14496_12, true, false, "Sizes of sample auxiliary information.";
        Saio, SAIO, Iso14496_12, true, false, "Offsets of sample auxiliary information.";
    }
    sample_entries {
        Avc1, AVC1, Iso14496_15, false, true, "AVC with parameter sets in the sample entry.";
        Avc3, AVC3, Iso14496_15, false, true, "AVC allowing in-band parameter sets.";
        Hvc1, HVC1, Iso14496_15, false, true, "HEVC with parameter sets in the sample entry.";
        Hev1, HEV1, Iso14496_15, false, true, "HEVC allowing in-band parameter sets.";
        Vvc1, VVC1, Iso14496_15, false, true, "VVC with parameter sets in the sample entry.";
        Vvi1, VVI1, Iso14496_15, false, true, "VVC allowing in-band parameter sets.";
        Av01, AV01, Av1Isobmff, false, true, "AV1 visual sample entry.";
        Av02, AV02, Av2Isobmff, false, true, "AV2 with out-of-band configuration OBUs.";
        Au02, AU02, Av2Isobmff, false, true, "AV2 with in-band configuration OBUs.";
        Vp08, VP08, VpCodecIsobmff, false, true, "VP8 visual sample entry.";
        Vp09, VP09, VpCodecIsobmff, false, true, "VP9 visual sample entry.";
        Mp4a, MP4A, Iso14496_14, false, true, "MPEG-4 audio sample entry. The descriptor identifies the elementary stream type.";
        Opus, OPUS, OpusIsobmff, false, true, "Opus audio sample entry.";
        Ac3, AC_3, EtsiTs102366, false, true, "AC-3 audio sample entry.";
        Ec3, EC_3, EtsiTs102366, false, true, "Enhanced AC-3 audio sample entry.";
        Apco, APCO, QuickTime, false, true, "Apple ProRes 422 Proxy.";
        Apcs, APCS, QuickTime, false, true, "Apple ProRes 422 LT.";
        Apcn, APCN, QuickTime, false, true, "Apple ProRes 422.";
        Apch, APCH, QuickTime, false, true, "Apple ProRes 422 HQ.";
        Ap4h, AP4H, QuickTime, false, true, "Apple ProRes 4444.";
        Ap4x, AP4X, QuickTime, false, true, "Apple ProRes 4444 XQ.";
        Encv, ENCV, Iso14496_12, false, true, "Protected visual sample entry.";
        Enca, ENCA, Iso14496_12, false, true, "Protected audio sample entry.";
    }
    // Inspection can identify additional registered codes even when this
    // library preserves their payloads without a typed decoder.
    registered_entries {
        FourCC::WVTT.value("WebVTT subtitle sample entry."),
        FourCC::STPP.value("XML subtitle sample entry."),
        FourCC::registered(b"tx3g", "3GPP timed text."),
        FourCC::registered(b"mp4v", "MPEG-4 Visual sample entry."),
        FourCC::registered(b"mp4s", "MPEG-4 Systems sample entry."),
        FourCC::registered(b"avc2", "AVC visual sample entry."),
        FourCC::registered(b"avc4", "AVC visual sample entry."),
        FourCC::registered(b"vvs1", "VVC subpicture track."),
        FourCC::registered(b"dva1", "AVC-based Dolby Vision derived from avc1."),
        FourCC::registered(b"dvav", "AVC-based Dolby Vision derived from avc3."),
        FourCC::registered(b"dvh1", "HEVC-based Dolby Vision derived from hvc1."),
        FourCC::registered(b"dvhe", "HEVC-based Dolby Vision derived from hev1."),
        FourCC::registered(b"aprn", "Apple ProRes RAW."),
        FourCC::registered(b"aprh", "Apple ProRes RAW HQ."),
        FourCC::registered(b"alac", "Apple Lossless audio."),
        FourCC::registered(b"fLaC", "FLAC audio."),
        FourCC::registered(b"lpcm", "QuickTime linear PCM audio."),
        FourCC::registered(b"ipcm", "Integer PCM audio."),
        FourCC::registered(b"fpcm", "Floating-point PCM audio."),
        FourCC::registered(b"ac-4", "AC-4 audio."),
        FourCC::registered(b"dtsc", "DTS core audio."),
        FourCC::registered(b"dtse", "DTS Low Bit Rate extension audio."),
        FourCC::registered(b"dtsh", "DTS core audio with extension data."),
        FourCC::registered(b"dtsl", "DTS lossless extension audio."),
        FourCC::registered(b"mhm1", "MPEG-H audio encapsulated as one MHAS stream."),
        FourCC::registered(b"c608", "CEA-608 closed captions."),
        FourCC::registered(b"c708", "CEA-708 closed captions."),
        FourCC::registered(b"resv", "Restricted video sample entry."),
        FourCC::registered(b"resa", "Restricted audio sample entry."),
        FourCC::registered(b"encm", "Protected metadata sample entry."),
        FourCC::registered(b"encs", "Protected Systems stream sample entry."),
        FourCC::registered(b"enct", "Protected text sample entry."),
    }
    registered_data_entries {
        FourCC::registered(b"imdt", "Data reference to an imda box by its explicit identifier."),
        FourCC::registered(b"snim", "Data reference to an imda box by the movie fragment sequence number."),
    }
    track_references {
        FourCC::registered(b"adda", "Track reference in tref. Additional audio track."),
        FourCC::registered(b"adrc", "Track reference in tref. Dynamic range control metadata."),
        FourCC::registered(b"auxl", "Track reference in tref. Associated auxiliary track."),
        FourCC::registered(b"avcp", "Track reference in tref. AVC parameter set stream."),
        FourCC::CDSC.value("Track reference in tref. This track describes the referenced content."),
        FourCC::registered(b"cdtg", "Track reference in tref. The description applies collectively to the referenced tracks and groups."),
        FourCC::registered(b"deps", "Track reference in tref. Track carrying the depth view."),
        FourCC::DPND.value("Track reference in tref. MPEG-4 dependency on the referenced track."),
        FourCC::registered(b"evcr", "Track reference in tref. EVC slice base track."),
        FourCC::registered(b"font", "Track reference in tref. Track supplying fonts."),
        FourCC::registered(b"hind", "Track reference in tref. Dependency of a hint track."),
        FourCC::HINT.value("Track reference in tref. Original media used by the hint track."),
        FourCC::registered(b"ipir", "Track reference in tref. Intellectual property identification for the referenced track."),
        FourCC::registered(b"lyra", "Track reference in tref. Dependency on another audio layer."),
        FourCC::registered(b"mixn", "Track reference in tref. Combination yielding a VVC picture with mixed NAL unit types."),
        FourCC::registered(b"mpod", "Track reference in tref. Stream included by an object descriptor track."),
        FourCC::registered(b"oref", "Track reference in tref. Track containing operating point references."),
        FourCC::registered(b"recr", "Track reference in tref. VVC subset used for bitstream reconstruction."),
        FourCC::registered(b"sabt", "Track reference in tref. HEVC tile track."),
        FourCC::registered(b"sbas", "Track reference in tref. Scalable coding base track."),
        FourCC::registered(b"scal", "Track reference in tref. Source for scalable extraction."),
        FourCC::registered(b"shsc", "Track reference in tref. Shadow sync sample track."),
        FourCC::registered(b"subp", "Track reference in tref. VVC subpicture tracks or alternative groups."),
        FourCC::SUBT.value("Track reference in tref. Subtitle, timed text or graphics overlay relationship."),
        FourCC::registered(b"swfr", "Track reference in tref. AVC track to switch from."),
        FourCC::registered(b"swto", "Track reference in tref. AVC track to switch to."),
        FourCC::SYNC.value("Track reference in tref. Track providing synchronization."),
        FourCC::registered(b"tbas", "Track reference in tref. Base for an HEVC tile track."),
        FourCC::registered(b"thmb", "Track reference in tref. Thumbnail track relationship."),
        FourCC::registered(b"tmcd", "Track reference in tref. Associated timecode track."),
        FourCC::registered(b"v3cs", "Track reference in tref. V3C atlas track."),
        FourCC::registered(b"v3ct", "Track reference in tref. V3C atlas tile track."),
        FourCC::registered(b"v3va", "Track reference in tref. V3C attribute video."),
        FourCC::registered(b"v3vg", "Track reference in tref. V3C geometry video."),
        FourCC::registered(b"v3vo", "Track reference in tref. V3C occupancy video."),
        FourCC::registered(b"vdep", "Track reference in tref. Auxiliary depth video."),
        FourCC::registered(b"vplx", "Track reference in tref. Auxiliary parallax video."),
        FourCC::registered(b"vref", "Track reference in tref. VVC track supplying operating points."),
        FourCC::registered(b"vreg", "Track reference in tref. VVC operating point entity group."),
        FourCC::registered(b"vvcN", "Track reference in tref. VVC track containing non-VCL data."),
        FourCC::registered(b"supm", "Track reference in tref. Supplementary picture-in-picture video."),
        FourCC::registered(b"aest", "Track reference in tref. Associated external stream."),
        FourCC::registered(b"rndr", "Track reference in tref. Metadata affecting rendering."),
        FourCC::registered(b"vatt", "Track reference in tref. Viewport-attested track."),
        FourCC::registered(b"cdep", "Track reference in tref. QuickTime structural dependency."),
        FourCC::registered(b"chap", "Track reference in tref. Chapter or scene list."),
        FourCC::registered(b"scpt", "Track reference in tref. Transcript track."),
        FourCC::registered(b"ssrc", "Track reference in tref. Nonprimary source feeding data to this track."),
    }
}

impl BoxType {
    /// Classify a decoded [`BoxHeader`], preserving `user_type` for `uuid` boxes.
    pub fn from_header(header: &BoxHeader) -> Self {
        if header.box_type == FourCC::UUID
            && let Some(uuid) = header.user_type
        {
            return Self::Uuid(uuid);
        }
        Self::from_fourcc(header.box_type)
    }

    /// Map a 4-byte [`FourCC`] into the strongly-typed box catalog.
    pub fn from_fourcc(fourcc: FourCC) -> Self {
        CATALOG
            .iter()
            .find(|r| r.fourcc == fourcc)
            .map(|r| r.box_type)
            .unwrap_or(Self::Unknown(fourcc))
    }

    /// Return the 4-byte wire [`FourCC`] identifier for this box type.
    pub fn fourcc(&self) -> FourCC {
        match self {
            Self::Uuid(_) => FourCC::UUID,
            Self::Unknown(cc) => *cc,
            other => CATALOG
                .iter()
                .find(|r| r.box_type == *other)
                .map(|r| r.fourcc)
                .unwrap_or(FourCC::FREE),
        }
    }

    /// Static specification, FullBox, and container metadata for this box type.
    pub fn meta(&self) -> BoxMeta {
        match self {
            Self::Uuid(_) | Self::Unknown(_) => BoxMeta {
                spec: BoxSpec::Unknown,
                is_full_box: false,
                is_container: false,
            },
            other => CATALOG
                .iter()
                .find(|r| r.box_type == *other)
                .map(|r| r.meta)
                .unwrap_or(BoxMeta {
                    spec: BoxSpec::Unknown,
                    is_full_box: false,
                    is_container: false,
                }),
        }
    }
}

impl From<FourCC> for BoxType {
    #[inline]
    fn from(value: FourCC) -> Self {
        Self::from_fourcc(value)
    }
}

impl From<BoxType> for FourCC {
    #[inline]
    fn from(value: BoxType) -> Self {
        value.fourcc()
    }
}

impl fmt::Display for BoxType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Uuid(uuid) => {
                write!(f, "uuid(")?;
                for b in uuid {
                    write!(f, "{b:02x}")?;
                }
                write!(f, ")")
            }
            _ => write!(f, "{}", self.fourcc()),
        }
    }
}

impl InspectLabel for BoxType {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(Cow::Owned(self.to_string()))
    }
}
