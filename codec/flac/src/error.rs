use thiserror::Error;
use wire_codec::{WireCodecError, vorbis::CommentIssue};
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum FlacError {
    #[error("FLAC wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[context]
    #[error("failed to read FLAC Vorbis comment")]
    ReadComment,
    #[context]
    #[error("failed to read FLAC metadata block")]
    ReadMetadataBlock,
    #[error("invalid FLAC metadata block type {0}")]
    MetadataType(u8),
    #[error("expected STREAMINFO as the first FLAC metadata block, got {0:?}")]
    MetadataFirst(crate::BlockType),
    #[error("duplicate FLAC metadata block {0:?}")]
    MetadataDuplicate(crate::BlockType),
    #[error("FLAC metadata exceeds the limit of {0} blocks")]
    MetadataCount(usize),
    #[error("FLAC metadata exceeds the limit of {0} bytes")]
    MetadataBytes(usize),
    #[error("invalid FLAC {kind:?} block length {len}")]
    MetadataLength { kind: crate::BlockType, len: usize },
    #[error("nonzero FLAC metadata padding")]
    MetadataPadding,
    #[error("FLAC seek point {index} for sample {sample} is out of order")]
    SeekOrder { index: u32, sample: u64 },
    #[error("duplicate FLAC picture icon {0:?}")]
    DuplicateIcon(crate::PictureType),
    #[error("invalid FLAC picture media type")]
    PictureMedia,
    #[error("invalid FLAC picture description")]
    PictureDescription(#[source] std::str::Utf8Error),
    #[error("FLAC picture URI contains invalid bytes")]
    PictureUri,
    #[error("nonzero reserved FLAC cuesheet data")]
    CueReserved,
    #[error("invalid FLAC cuesheet catalog number")]
    CueCatalog,
    #[error("FLAC CD lead-in is too short ({0} samples)")]
    CueLeadIn(u64),
    #[error("invalid FLAC cuesheet track count {0}")]
    CueTrackCount(u8),
    #[error("FLAC CD offset {0} is not sector aligned")]
    CueOffset(u64),
    #[error("invalid FLAC cuesheet track number {0}")]
    CueTrackNumber(u8),
    #[error("duplicate FLAC cuesheet track number {0}")]
    CueTrackDuplicate(u8),
    #[error("invalid FLAC cuesheet ISRC")]
    CueIsrc,
    #[error("invalid FLAC index count {count} in track {track}")]
    CueIndexCount { track: u8, count: u8 },
    #[error("invalid FLAC cue index number {0}")]
    CueIndexNumber(u8),
    #[error("invalid FLAC comment ({bytes} bytes): {issue}")]
    Comment {
        bytes: usize,
        #[source]
        issue: CommentIssue,
    },
    #[error("invalid hexadecimal FLAC channel mask")]
    MaskSyntax,
    #[error("FLAC channel mask exceeds 32 bits")]
    MaskRange(#[source] std::num::ParseIntError),
    #[error("conflicting FLAC channel masks")]
    MaskConflict,
    #[error("unrecognized FLAC speaker flags {0:#x}")]
    MaskUnknown(u32),
    #[error("FLAC mask {bits:#x} assigns more than {channels} channels")]
    MaskChannels { channels: u8, bits: u32 },
    #[error("invalid FLAC minimum block size {0}")]
    BlockMinimum(u16),
    #[error("invalid FLAC block size bounds {min}..={max}")]
    BlockRange { min: u16, max: u16 },
    #[error("invalid FLAC encoded frame size bounds {min}..={max}")]
    FrameRange { min: u32, max: u32 },
    #[error("invalid FLAC precision {0} bits per sample")]
    Precision(u8),
    #[error("FLAC stream has no audio sample rate")]
    NonAudio,
    #[error("invalid FLAC frame sync code {0:#06x}")]
    Sync(u16),
    #[error("reserved FLAC block size code {0}")]
    BlockCode(u8),
    #[error("forbidden FLAC sample rate code {0}")]
    RateCode(u8),
    #[error("reserved FLAC channel assignment {0}")]
    ChannelCode(u8),
    #[error("reserved FLAC bit depth code {0}")]
    DepthCode(u8),
    #[error("reserved FLAC frame header bit is set")]
    ReservedBit,
    #[error("FLAC frame number {0} exceeds 31 bits")]
    FrameNumber(u64),
    #[error("FLAC block of 65536 samples exceeds the STREAMINFO limit")]
    BlockOverflow,
    #[error("FLAC header CRC {actual:#04x} does not match calculated {expected:#04x}")]
    HeaderCrc { expected: u8, actual: u8 },
    #[error("FLAC frame uses {actual} Hz but the audio stream uses {expected} Hz")]
    RateChange { expected: u32, actual: u32 },
    #[error("FLAC frame uses {actual} channels but the audio stream uses {expected}")]
    ChannelChange { expected: u8, actual: u8 },
    #[error("FLAC frame uses {actual} bits per sample but the audio stream uses {expected}")]
    DepthChange { expected: u8, actual: u8 },
    #[error("FLAC blocking strategy disagrees with STREAMINFO bounds {min}..={max}")]
    BlockingStrategy { min: u16, max: u16 },
    #[error("FLAC block size {actual} outside {min}..={max} samples")]
    BlockSize { min: u16, max: u16, actual: u16 },
    #[error("FLAC block ends at {end} samples, incompatible with stream length {total}")]
    SampleEnd { end: u64, total: u64 },
    #[error("non-zero initial bit in FLAC subframe")]
    SubframePadding,
    #[error("reserved FLAC subframe type {0}")]
    SubframeType(u8),
    #[error("FLAC predictor order {order} leaves no residuals in a block of {block} samples")]
    PredictorOrder { block: u16, order: u8 },
    #[error("forbidden FLAC LPC precision selector")]
    PredictorPrecision,
    #[error("negative FLAC LPC shift {0}")]
    NegativeShift(i8),
    #[error("reserved FLAC residual coding method {0}")]
    ResidualMethod(u8),
    #[error(
        "invalid FLAC partition order {exponent} for block {block} and predictor order {order}"
    )]
    PartitionOrder { block: u16, order: u8, exponent: u8 },
    #[error("FLAC residual outside the signed one's-complement 32-bit range")]
    ResidualLimit,
    #[error("non-zero FLAC frame alignment bit")]
    FramePadding,
    #[error("FLAC frame CRC {actual:#06x} does not match calculated {expected:#06x}")]
    FrameCrc { expected: u16, actual: u16 },
    #[error("FLAC frame size {actual} outside {min}..={max} bytes")]
    FrameSize {
        actual: usize,
        min: usize,
        max: usize,
    },
    #[error("FLAC prediction exceeds {precision} bits in coded channel {channel}, sample {sample}")]
    PredictionOverflow {
        channel: u8,
        sample: u16,
        precision: u8,
    },
    #[error(
        "FLAC stereo reconstruction exceeds {precision} bits in output channel {channel}, sample {sample}"
    )]
    StereoOverflow {
        channel: u8,
        sample: u16,
        precision: u8,
    },
}

impl Diagnostic for FlacError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref err) => return err.diagnostic(),
            Self::ReadComment(ref err) => return err.diagnostic(),
            Self::ReadMetadataBlock(ref err) => return err.diagnostic(),
            Self::MetadataType(code) => reason!("flac.metadata_type", code),
            Self::MetadataFirst(kind) => {
                let code = u8::from(kind);
                reason!("flac.metadata_first", code)
            }
            Self::MetadataDuplicate(kind) => {
                let code = u8::from(kind);
                reason!("flac.metadata_duplicate", code)
            }
            Self::MetadataCount(limit) => reason!("flac.metadata_count", limit),
            Self::MetadataBytes(limit) => reason!("flac.metadata_bytes", limit),
            Self::MetadataLength { kind, len } => {
                let code = u8::from(kind);
                reason!("flac.metadata_length", code, len)
            }
            Self::MetadataPadding => reason!("flac.metadata_padding"),
            Self::SeekOrder { index, sample } => reason!("flac.seek_order", index, sample),
            Self::DuplicateIcon(kind) => {
                let code = u32::from(kind);
                reason!("flac.duplicate_icon", code)
            }
            Self::PictureMedia => reason!("flac.picture_media"),
            Self::PictureDescription(_) => reason!("flac.picture_description"),
            Self::PictureUri => reason!("flac.picture_uri"),
            Self::CueReserved => reason!("flac.cue_reserved"),
            Self::CueCatalog => reason!("flac.cue_catalog"),
            Self::CueLeadIn(samples) => reason!("flac.cue_lead_in", samples),
            Self::CueTrackCount(count) => reason!("flac.cue_track_count", count),
            Self::CueOffset(samples) => reason!("flac.cue_offset", samples),
            Self::CueTrackNumber(number) => reason!("flac.cue_track_number", number),
            Self::CueTrackDuplicate(number) => reason!("flac.cue_track_duplicate", number),
            Self::CueIsrc => reason!("flac.cue_isrc"),
            Self::CueIndexCount { track, count } => reason!("flac.cue_index_count", track, count),
            Self::CueIndexNumber(number) => reason!("flac.cue_index_number", number),
            Self::Comment { issue, bytes } => {
                let code = match issue {
                    CommentIssue::EmptyField => "flac.empty_field",
                    CommentIssue::InvalidField => "flac.invalid_field",
                    CommentIssue::MissingDelimiter => "flac.missing_delimiter",
                };
                reason!(code, bytes)
            }
            Self::MaskSyntax => reason!("flac.mask_syntax"),
            Self::MaskRange(_) => reason!("flac.mask_range"),
            Self::MaskConflict => reason!("flac.mask_conflict"),
            Self::MaskUnknown(bits) => reason!("flac.mask_unknown", bits),
            Self::MaskChannels { channels, bits } => reason!("flac.mask_channels", channels, bits),
            Self::BlockMinimum(min) => reason!("flac.minimum_block_size", min),
            Self::BlockRange { min, max } => reason!("flac.block_bounds", min, max),
            Self::FrameRange { min, max } => reason!("flac.frame_bounds", min, max),
            Self::Precision(bits) => reason!("flac.precision", bits),
            Self::NonAudio => reason!("flac.non_audio"),
            Self::Sync(sync) => reason!("flac.sync", sync),
            Self::BlockCode(code) => reason!("flac.block_code", code),
            Self::RateCode(code) => reason!("flac.rate_code", code),
            Self::ChannelCode(code) => reason!("flac.channel_assignment", code),
            Self::DepthCode(code) => reason!("flac.depth_code", code),
            Self::ReservedBit => reason!("flac.reserved_bit"),
            Self::FrameNumber(number) => reason!("flac.frame_number", number),
            Self::BlockOverflow => reason!("flac.block_overflow"),
            Self::HeaderCrc { expected, actual } => reason!("flac.header_crc", expected, actual),
            Self::RateChange { expected, actual } => reason!("flac.rate_change", expected, actual),
            Self::ChannelChange { expected, actual } => {
                reason!("flac.channel_change", expected, actual)
            }
            Self::DepthChange { expected, actual } => {
                reason!("flac.depth_change", expected, actual)
            }
            Self::BlockingStrategy { min, max } => reason!("flac.blocking_strategy", min, max),
            Self::BlockSize { min, max, actual } => reason!("flac.block_size", min, max, actual),
            Self::SampleEnd { end, total } => reason!("flac.sample_end", end, total),
            Self::SubframePadding => reason!("flac.subframe_padding"),
            Self::SubframeType(code) => reason!("flac.subframe_type", code),
            Self::PredictorOrder { block, order } => reason!("flac.predictor_order", block, order),
            Self::PredictorPrecision => reason!("flac.predictor_precision"),
            Self::NegativeShift(shift) => reason!("flac.negative_shift", shift),
            Self::ResidualMethod(code) => reason!("flac.residual_method", code),
            Self::PartitionOrder {
                block,
                order,
                exponent,
            } => reason!("flac.partition_order", block, order, exponent),
            Self::ResidualLimit => reason!("flac.residual_limit"),
            Self::FramePadding => reason!("flac.frame_padding"),
            Self::FrameCrc { expected, actual } => reason!("flac.frame_crc", expected, actual),
            Self::FrameSize { actual, min, max } => reason!("flac.frame_size", actual, min, max),
            Self::PredictionOverflow {
                channel,
                sample,
                precision,
            } => reason!("flac.prediction_overflow", channel, sample, precision),
            Self::StereoOverflow {
                channel,
                sample,
                precision,
            } => reason!("flac.stereo_overflow", channel, sample, precision),
        })
    }
}
