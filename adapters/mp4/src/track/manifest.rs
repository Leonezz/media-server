//! Bind the effective CODECS declaration to the selected CMAF video track.
//! No declaration from a sibling Variant or Representation participates.

use codec_av2::content::Av2TransferCharacteristics;
use codec_common::video::VideoCodecCommon;
use mp4_formats::{
    av2_codec::Av2CodecString,
    boxes::{ColourType, HandlerType, MovieBox, SampleEntry},
    codec_descriptor::{CodecColour, CodecDescriptor, CodecIdentifier},
};

use crate::{
    demux::Mp4FileInfo,
    errors::{Mp4AdapterError, Mp4AdapterResult},
};

/// AV2 portion of a selected HLS or DASH codec list. The other identifiers
/// retain the existing per-format negotiation and initialization rules.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ManifestCodecs {
    av2: Option<Av2Declaration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Av2Declaration {
    codec: Av2CodecString,
    // Included in equality: a revised requirement needs a new initialization
    // even if the URI and codec limit string have not changed.
    colour: Option<CodecColour>,
}

impl Av2Declaration {
    fn parse(index: usize, token: &str) -> Mp4AdapterResult<Option<Self>> {
        let invalid = |source| Mp4AdapterError::InvalidAv2Codec { index, source };
        if Av2CodecString::is_av2_token(token) {
            return Ok(Some(Self {
                codec: token.parse().map_err(invalid)?,
                colour: None,
            }));
        }
        if !CodecDescriptor::mentions_av2(token) {
            return Ok(None);
        }
        let desc: CodecDescriptor = token.parse().map_err(invalid)?;
        // K.2.3 requires treating the descriptor as the complete declaration.
        // All three specified use cases need extra layers or views. A repeated
        // codec is legal syntax for layered media, outside this single stream.
        let ([CodecIdentifier::Av2(codec)], Some(colour), None, None) = (
            desc.codecs(),
            desc.colour(),
            desc.use_case(),
            desc.subsample(),
        ) else {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 descriptor requires unsupported track processing".into(),
            ));
        };
        // AV2 Table 6.14 reserves one transfer code assigned by H.273.
        let transfer =
            Av2TransferCharacteristics::try_from(colour.transfer_characteristics.as_u8());
        if !colour.is_defined() || !matches!(transfer, Ok(Av2TransferCharacteristics::Cicp(_))) {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "reserved AV2 descriptor colour code".into(),
            ));
        }
        Ok(Some(Self {
            codec: *codec,
            colour: Some(colour),
        }))
    }

    fn matches(self, entry: &SampleEntry) -> bool {
        let SampleEntry::Av2 {
            config,
            visual_ext,
            additional_colr,
            ..
        } = entry
        else {
            return false;
        };
        if Av2CodecString::from_configuration(config) != Some(self.codec) {
            return false;
        }
        let Some(required) = self.colour else {
            return true;
        };
        // The descriptor carries only the CICP triplet. Use the selected
        // entry's explicit nclx. Sample activation still checks OPS/LCR
        // against it, including the independent range flag (§3.2.3.1).
        additional_colr.is_empty()
            && matches!(
                visual_ext.colr.as_ref().map(|b| &b.colour_type),
                Some(ColourType::Nclx {
                    colour_primaries,
                    transfer_characteristics,
                    matrix_coefficients,
                    ..
                }) if *colour_primaries == u16::from(required.colour_primaries.as_u8())
                    && *transfer_characteristics == u16::from(required.transfer_characteristics.as_u8())
                    && *matrix_coefficients == u16::from(required.matrix_coefficients.as_u8())
            )
    }
}

fn codec_tokens(codecs: Option<&str>) -> impl Iterator<Item = (usize, &str)> {
    codecs
        .into_iter()
        .flat_map(|list| list.split(','))
        .map(|token| token.trim_matches([' ', '\t']))
        .enumerate()
}

impl ManifestCodecs {
    /// Classify a video-only AdaptationSet with no MIME type or dimensions.
    /// Presence alone does not establish a valid or usable declaration.
    pub fn mentions_av2(codecs: Option<&str>) -> bool {
        codec_tokens(codecs).any(|(_, token)| {
            Av2CodecString::is_av2_token(token) || CodecDescriptor::mentions_av2(token)
        })
    }

    /// Validate just the selected declaration. A single video binding cannot
    /// disambiguate multiple AV2 declarations in the same codec list.
    pub fn parse(codecs: Option<&str>) -> Mp4AdapterResult<Self> {
        let mut declared = Self::default();
        let mut empty = false;
        let mut unbound_descriptor = false;
        for (index, token) in codec_tokens(codecs) {
            let Some(value) = Av2Declaration::parse(index, token)? else {
                empty |= token.is_empty();
                unbound_descriptor |= CodecDescriptor::is_descriptor_token(token);
                continue;
            };
            if !value.codec.has_defined_limits() {
                return Err(Mp4AdapterError::UnsupportedCodec(
                    "reserved AV2 manifest limits".into(),
                ));
            }
            if declared.av2.replace(value).is_some() {
                return Err(Mp4AdapterError::UnsupportedCodec(
                    "multiple AV2 manifest declarations".into(),
                ));
            }
        }
        if declared.declares_av2() && empty {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "empty codec in AV2 manifest declaration".into(),
            ));
        }
        if declared.declares_av2() && unbound_descriptor {
            // A second processing declaration has no selected track ID.
            // In particular a codec-less desc cannot amend a bare token.
            return Err(Mp4AdapterError::UnsupportedCodec(
                "unbound descriptor in AV2 manifest declaration".into(),
            ));
        }
        Ok(declared)
    }

    pub const fn declares_av2(self) -> bool {
        self.av2.is_some()
    }

    pub(crate) fn validate_video(
        self,
        moov: &MovieBox,
        info: &Mp4FileInfo,
    ) -> Mp4AdapterResult<()> {
        let mismatch = || Mp4AdapterError::Av2ManifestMismatch {
            track_id: info.video_track_id,
        };
        let Some(declared) = self.av2 else {
            if info.video_codec == Some(VideoCodecCommon::AV2) {
                return Err(Mp4AdapterError::UnsupportedCodec(
                    "AV2 requires a manifest declaration".into(),
                ));
            }
            return Ok(());
        };
        if info.video_codec != Some(VideoCodecCommon::AV2) {
            return Err(mismatch());
        }
        let mut selected = None;
        for track in &moov.tracks {
            if Some(track.tkhd.track_id) == info.video_track_id {
                if track.mdia.hdlr.handler_type != HandlerType::Video
                    || selected.replace(track).is_some()
                {
                    return Err(mismatch());
                }
            } else if declared.colour.is_some()
                && track.mdia.hdlr.handler_type == HandlerType::Video
                && track
                    .mdia
                    .minf
                    .stbl
                    .stsd
                    .entries
                    .iter()
                    .any(|e| matches!(e, SampleEntry::Av2 { .. } | SampleEntry::PreservedAv2(_)))
            {
                // The descriptor has no track ID to distinguish two AV2 tracks.
                return Err(mismatch());
            }
        }
        let track = selected.ok_or_else(mismatch)?;
        // A later tfhd may select a different description. Check every slot
        // on this track, without borrowing an entry from an unselected track.
        for entry in &track.mdia.minf.stbl.stsd.entries {
            let entry = match entry {
                SampleEntry::PreservedAv2(source) => source.entry(),
                entry => entry,
            };
            if !declared.matches(entry) {
                return Err(mismatch());
            }
        }
        Ok(())
    }
}
