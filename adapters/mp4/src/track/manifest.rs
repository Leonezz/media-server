//! Bind the effective CODECS declaration to the selected CMAF video track.
//! No declaration from a sibling Variant or Representation participates.

use codec_common::video::VideoCodecCommon;
use mp4_formats::{
    av2_codec::Av2CodecString,
    boxes::{HandlerType, MovieBox, SampleEntry},
};

use crate::{
    demux::Mp4FileInfo,
    errors::{Mp4AdapterError, Mp4AdapterResult},
};

/// AV2 portion of a selected HLS or DASH codec list. The other identifiers
/// retain the existing per-format negotiation and initialization rules.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ManifestCodecs {
    av2: Option<Av2CodecString>,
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
            Av2CodecString::is_av2_token(token) || Av2CodecString::is_av2_descriptor(token)
        })
    }

    /// Validate just the selected declaration. A single video binding cannot
    /// disambiguate multiple AV2 declarations in the same codec list.
    pub fn parse(codecs: Option<&str>) -> Mp4AdapterResult<Self> {
        let mut declared = Self::default();
        let mut empty = false;
        for (index, token) in codec_tokens(codecs) {
            if Av2CodecString::is_av2_descriptor(token) {
                return Err(Mp4AdapterError::UnsupportedCodec(
                    "AV2 descriptor extensions require additional track capabilities".into(),
                ));
            }
            if !Av2CodecString::is_av2_token(token) {
                empty |= token.is_empty();
                continue;
            }
            let value = token
                .parse::<Av2CodecString>()
                .map_err(|source| Mp4AdapterError::InvalidAv2Codec { index, source })?;
            if !value.has_defined_limits() {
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
        let track = moov
            .tracks
            .iter()
            .find(|t| {
                t.mdia.hdlr.handler_type == HandlerType::Video
                    && Some(t.tkhd.track_id) == info.video_track_id
            })
            .ok_or_else(mismatch)?;
        // A later tfhd may select a different description. Check every slot
        // on this track, without borrowing an entry from an unselected track.
        for entry in &track.mdia.minf.stbl.stsd.entries {
            let entry = match entry {
                SampleEntry::PreservedAv2(source) => source.entry(),
                entry => entry,
            };
            let SampleEntry::Av2 { config, .. } = entry else {
                return Err(mismatch());
            };
            if Av2CodecString::from_configuration(config) != Some(declared) {
                return Err(mismatch());
            }
        }
        Ok(())
    }
}
