//! Decode application parameters once, before any duplicate keys can be lost.
use percent_encoding::percent_decode_str;
use stream_types::{LayerId, LayerSelection, PlaybackOptions, StreamIdentifier, TrackSelection};
use thiserror::Error;
use url::Url;

use crate::auth::AuthCredential;

pub const MAX_REPLAY_GOPS: usize = 100;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FlvMode {
    #[default]
    Enhanced,
    Standard,
    EnhancedModex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ParamError {
    #[error("invalid stream target")]
    Target,
    #[error("invalid parameter encoding")]
    Encoding,
    #[error("unexpected or missing parameter")]
    Unexpected,
    #[error("duplicate {0} parameter")]
    Duplicate(&'static str),
    #[error("invalid {0} parameter")]
    Invalid(&'static str),
}

impl yams_diagnostics::Diagnostic for ParamError {
    fn diagnostic(&self) -> Option<yams_diagnostics::Reason> {
        use yams_diagnostics::reason;
        Some(match *self {
            Self::Target => reason!("request.invalid_target"),
            Self::Encoding => reason!("request.invalid_parameter_encoding"),
            Self::Unexpected => reason!("request.unexpected_parameter"),
            Self::Duplicate(field) => reason!("request.duplicate_parameter", field),
            Self::Invalid(field) => reason!("request.invalid_parameter", field),
        })
    }
}

pub fn decode_segment(raw: &str) -> Result<String, ParamError> {
    if raw
        .as_bytes()
        .split(|c| *c == b'%')
        .skip(1)
        .any(|s| s.len() < 2 || !s[0].is_ascii_hexdigit() || !s[1].is_ascii_hexdigit())
    {
        return Err(ParamError::Encoding);
    }
    percent_decode_str(raw)
        .decode_utf8()
        .map(|s| s.into_owned())
        .map_err(|_| ParamError::Encoding)
}

pub fn stream_from_url(url: &Url) -> Result<StreamIdentifier, ParamError> {
    let mut path = url.path_segments().ok_or(ParamError::Target)?;
    let app = decode_segment(path.next().ok_or(ParamError::Target)?)?;
    let stream = decode_segment(path.next().ok_or(ParamError::Target)?)?;
    if !matches!(path.next(), None | Some("")) || path.next().is_some() {
        return Err(ParamError::Target);
    }
    StreamIdentifier::new(app, stream).map_err(|_| ParamError::Target)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HlsQuery {
    pub msn: Option<u64>,
    pub part: Option<u32>,
}

impl HlsQuery {
    pub fn has_ll_params(&self) -> bool {
        self.msn.is_some() || self.part.is_some()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Playback,
    Flv,
    Hls,
    Dash,
    RtmpPlay,
    RtmpPublish,
}

#[derive(Default)]
struct Params {
    tracks: Option<TrackSelection>,
    replay: Option<usize>,
    layer: Option<LayerId>,
    flv: Option<FlvMode>,
    token: Option<AuthCredential>,
    hls_msn: Option<u64>,
    hls_part: Option<u32>,
}
impl Params {
    fn parse(raw: Option<&str>, scope: Scope) -> Result<Self, ParamError> {
        let mut p = Self::default();
        let Some(input) = raw else { return Ok(p) };
        for pair in input.split('&') {
            let (k, v) = pair.split_once('=').ok_or(ParamError::Unexpected)?;
            let key = decode_segment(&k.replace('+', " "))?;
            let value = decode_segment(&v.replace('+', " "))?;
            if value.is_empty() {
                return Err(ParamError::Unexpected);
            }
            match key.as_str() {
                "tracks" if scope != Scope::RtmpPublish => {
                    if p.tracks.is_some() {
                        return Err(ParamError::Duplicate("tracks"));
                    }
                    p.tracks = Some(match value.as_str() {
                        "auto" => TrackSelection::Auto,
                        "audio" => TrackSelection::AudioOnly,
                        "video" => TrackSelection::VideoOnly,
                        _ => return Err(ParamError::Invalid("tracks")),
                    });
                }
                "replayGops" if !matches!(scope, Scope::RtmpPublish | Scope::Hls | Scope::Dash) => {
                    if p.replay.is_some() {
                        return Err(ParamError::Duplicate("replayGops"));
                    }
                    if !value.bytes().all(|c| c.is_ascii_digit()) {
                        return Err(ParamError::Invalid("replayGops"));
                    }
                    p.replay = Some(
                        value
                            .parse::<usize>()
                            .ok()
                            .filter(|n| *n <= MAX_REPLAY_GOPS)
                            .ok_or(ParamError::Invalid("replayGops"))?,
                    );
                }
                "layer" if scope != Scope::RtmpPublish => {
                    if p.layer.is_some() {
                        return Err(ParamError::Duplicate("layer"));
                    }
                    p.layer = Some(LayerId::new(value).map_err(|_| ParamError::Invalid("layer"))?);
                }
                "flv" if scope == Scope::Flv => {
                    if p.flv.is_some() {
                        return Err(ParamError::Duplicate("flv"));
                    }
                    p.flv = Some(match value.as_str() {
                        "enhanced" => FlvMode::Enhanced,
                        "standard" => FlvMode::Standard,
                        "enhanced-modex" => FlvMode::EnhancedModex,
                        _ => return Err(ParamError::Invalid("flv")),
                    });
                }
                "_HLS_msn" if scope == Scope::Hls => {
                    if p.hls_msn.is_some() {
                        return Err(ParamError::Duplicate("_HLS_msn"));
                    }
                    if !value.bytes().all(|c| c.is_ascii_digit()) {
                        return Err(ParamError::Invalid("_HLS_msn"));
                    }
                    p.hls_msn = Some(
                        value
                            .parse::<u64>()
                            .map_err(|_| ParamError::Invalid("_HLS_msn"))?,
                    );
                }
                "_HLS_part" if scope == Scope::Hls => {
                    if p.hls_part.is_some() {
                        return Err(ParamError::Duplicate("_HLS_part"));
                    }
                    if !value.bytes().all(|c| c.is_ascii_digit()) {
                        return Err(ParamError::Invalid("_HLS_part"));
                    }
                    p.hls_part = Some(
                        value
                            .parse::<u32>()
                            .map_err(|_| ParamError::Invalid("_HLS_part"))?,
                    );
                }
                "token" if matches!(scope, Scope::RtmpPlay | Scope::RtmpPublish) => {
                    if p.token.is_some() {
                        return Err(ParamError::Duplicate("token"));
                    }
                    if value.contains(char::is_whitespace) || value.contains(char::is_control) {
                        return Err(ParamError::Invalid("token"));
                    }
                    p.token = Some(AuthCredential::QueryToken(value));
                }
                _ => return Err(ParamError::Unexpected),
            }
        }
        Ok(p)
    }
    fn options(self) -> Result<PlaybackOptions, ParamError> {
        PlaybackOptions::new(
            self.tracks.unwrap_or_default(),
            self.replay.map(Into::into).unwrap_or_default(),
            self.layer.map(LayerSelection::Fixed).unwrap_or_default(),
        )
        .map_err(|_| ParamError::Invalid("layer"))
    }
}

pub fn parse_playback(raw: Option<&str>) -> Result<PlaybackOptions, ParamError> {
    Params::parse(raw, Scope::Playback)?.options()
}
/// PLAY may omit query keys already supplied for the same presentation.
pub fn parse_playback_update(
    raw: Option<&str>,
    previous: &PlaybackOptions,
) -> Result<PlaybackOptions, ParamError> {
    let p = Params::parse(raw, Scope::Playback)?;
    PlaybackOptions::new(
        p.tracks.unwrap_or(previous.tracks()),
        p.replay.map(Into::into).unwrap_or(previous.replay()),
        p.layer
            .map(LayerSelection::Fixed)
            .unwrap_or_else(|| previous.layer().clone()),
    )
    .map_err(|_| ParamError::Invalid("layer"))
}

pub fn parse_flv(raw: Option<&str>) -> Result<(PlaybackOptions, FlvMode), ParamError> {
    let p = Params::parse(raw, Scope::Flv)?;
    let mode = p.flv.unwrap_or_default();
    Ok((p.options()?, mode))
}

pub fn parse_hls(raw: Option<&str>) -> Result<(PlaybackOptions, HlsQuery), ParamError> {
    let mut p = Params::parse(raw, Scope::Hls)?;
    if p.hls_part.is_some() && p.hls_msn.is_none() {
        return Err(ParamError::Invalid("_HLS_part"));
    }
    let query = HlsQuery {
        msn: p.hls_msn.take(),
        part: p.hls_part.take(),
    };
    Ok((p.options()?, query))
}

pub fn parse_dash(raw: Option<&str>) -> Result<PlaybackOptions, ParamError> {
    Params::parse(raw, Scope::Dash)?.options()
}
pub fn parse_rtmp(
    raw: Option<&str>,
    play: bool,
) -> Result<(PlaybackOptions, Option<AuthCredential>), ParamError> {
    let mut p = Params::parse(
        raw,
        if play {
            Scope::RtmpPlay
        } else {
            Scope::RtmpPublish
        },
    )?;
    let credential = p.token.take();
    Ok((p.options()?, credential))
}

#[cfg(test)]
mod tests {
    use super::*;
    use stream_types::ReplayPolicy;
    #[test]
    fn one_grammar_per_option_and_no_unknown_input() {
        assert_eq!(parse_playback(None).unwrap(), PlaybackOptions::default());
        for q in [
            "",
            "audioOnly",
            "videoOnly=false",
            "backtraceGopCnt=2",
            "backtrackGopCnt=1",
            "tracks",
            "tracks=",
            "tracks=VIDEO",
            "tracks=video&%74racks=audio",
            "layer=low&layer=high",
            "layer=",
            "layer=%ff",
            "layer=%xx",
            "replayGops=-1",
            "replayGops=+1",
            "replayGops=%2B1",
            "replayGops=1000",
            "replayGops=18446744073709551616",
            "tracks=audio&layer=low",
            "token=NEVER_LOG",
            "app=live",
            "stream=test",
            "flv=standard",
            "NEVER_LOG=secret",
        ] {
            let err = parse_playback(Some(q)).expect_err(q);
            assert!(!format!("{err} {err:?}").contains("NEVER_LOG"));
        }
        let options = parse_playback(Some("tracks=video&layer=AuTo&replayGops=0")).unwrap();
        assert_eq!(options.preferred_layer(), Some("AuTo"));
        assert_eq!(options.replay(), ReplayPolicy::LiveOnly);
        assert_eq!(options.tracks(), TrackSelection::VideoOnly);
        assert_eq!(
            parse_playback(Some("layer=auto"))
                .unwrap()
                .preferred_layer(),
            Some("auto")
        );
        assert_eq!(
            parse_playback(Some("layer=%252F"))
                .unwrap()
                .preferred_layer(),
            Some("%2F")
        );
        assert_eq!(
            parse_flv(Some("flv=enhanced-modex")).unwrap().1,
            FlvMode::EnhancedModex
        );
        for q in [
            "modex=1",
            "legacy=true",
            "flv=auto",
            "flv=enhanced&flv=standard",
        ] {
            assert!(parse_flv(Some(q)).is_err());
        }
    }
    #[test]
    fn tokens_and_targets_have_explicit_scopes() {
        for q in [
            "token=",
            "token=one&token=two",
            "token=bad%0A",
            "auth=value",
            "tracks=video",
        ] {
            assert!(parse_rtmp(Some(q), false).is_err());
        }
        let (options, token) = parse_rtmp(Some("token=one&tracks=audio"), true).unwrap();
        assert_eq!(options.tracks(), TrackSelection::AudioOnly);
        assert_eq!(token, Some(AuthCredential::QueryToken("one".into())));
        for path in [
            "live",
            "live/",
            "live/a/b",
            "live/a//",
            "live/a%2Fb",
            "live/%3Fx",
            "live/%GG",
        ] {
            assert!(
                stream_from_url(&Url::parse(&format!("rtsp://localhost/{path}")).unwrap()).is_err()
            );
        }
        let id = stream_from_url(&Url::parse("rtsp://localhost/%61pp/a%252Fb").unwrap()).unwrap();
        assert_eq!(id.to_string(), "app/a%2Fb");
    }

    #[test]
    fn hls_and_dash_params_validate_queries() {
        let (opts, q) = parse_hls(Some("layer=high&_HLS_msn=12&_HLS_part=3")).unwrap();
        assert_eq!(opts.preferred_layer(), Some("high"));
        assert_eq!(
            q,
            HlsQuery {
                msn: Some(12),
                part: Some(3),
            }
        );
        assert_eq!(
            parse_hls(Some("_HLS_part=1")),
            Err(ParamError::Invalid("_HLS_part"))
        );
        for bad in [
            "_HLS_msn=-1",
            "_HLS_msn=1&_HLS_msn=2",
            "_HLS_skip=YES",
            "_HLS_skip=NO",
            "replayGops=1",
        ] {
            assert!(parse_hls(Some(bad)).is_err(), "{bad}");
        }

        let dash_opts = parse_dash(Some("layer=h&tracks=video")).unwrap();
        assert_eq!(dash_opts.preferred_layer(), Some("h"));
        assert_eq!(dash_opts.tracks(), TrackSelection::VideoOnly);
        assert_eq!(
            parse_dash(Some("replayGops=1")),
            Err(ParamError::Unexpected)
        );
        assert_eq!(parse_dash(Some("_HLS_msn=1")), Err(ParamError::Unexpected));
    }
}
