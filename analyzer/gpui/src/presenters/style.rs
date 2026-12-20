use std::sync::Arc;

use analyzer_core::{DiagnosticSeverity, FrameKind, InspectTarget, SubUnitKind};
use gpui::Hsla;

use crate::design::colors;

/// Cross-zone visual tokens (badge label, accent foreground, subtle background fill).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VisualToken {
    pub badge: &'static str,
    pub accent: Hsla,
    pub surface: Hsla,
}

/// Entity descriptor queried against [`VisualStyleResolver`] by the timeline, record list and inspector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StyleTarget<'a> {
    Frame {
        kind: FrameKind,
        severity: Option<DiagnosticSeverity>,
        is_propagated: bool,
    },
    SubUnit(&'a SubUnitKind),
    #[allow(dead_code)]
    Inspect(InspectTarget),
}

/// Extensible rule allowing structure-specific styling overrides without modifying panels.
pub trait VisualStyleRule: Send + Sync {
    fn resolve(&self, target: &StyleTarget<'_>) -> Option<VisualToken>;
}

/// Registry-backed style resolver checking override rules first, then falling back to default
/// semantic theme tokens.
#[derive(Default)]
pub struct VisualStyleResolver {
    rules: Vec<Arc<dyn VisualStyleRule>>,
}

impl VisualStyleResolver {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(dead_code)]
    pub fn register_rule(&mut self, rule: Arc<dyn VisualStyleRule>) {
        self.rules.push(rule);
    }

    pub fn resolve(&self, target: &StyleTarget<'_>) -> VisualToken {
        for rule in self.rules.iter().rev() {
            if let Some(tok) = rule.resolve(target) {
                return tok;
            }
        }
        default_visual_token(target)
    }
}

fn default_visual_token(target: &StyleTarget<'_>) -> VisualToken {
    match target {
        StyleTarget::Frame {
            kind,
            severity,
            is_propagated,
        } => {
            if *severity == Some(DiagnosticSeverity::Error) {
                VisualToken {
                    badge: kind.short_badge(),
                    accent: colors::danger(),
                    surface: colors::danger_dim(),
                }
            } else if *is_propagated || *severity == Some(DiagnosticSeverity::Warning) {
                VisualToken {
                    badge: kind.short_badge(),
                    accent: colors::warning(),
                    surface: colors::warning_dim(),
                }
            } else if *severity == Some(DiagnosticSeverity::Info) {
                VisualToken {
                    badge: kind.short_badge(),
                    accent: colors::config(),
                    surface: colors::bg_panel(),
                }
            } else {
                match kind {
                    FrameKind::VideoKey => VisualToken {
                        badge: kind.short_badge(),
                        accent: colors::keyframe(),
                        surface: colors::bg_panel(),
                    },
                    FrameKind::VideoDelta => VisualToken {
                        badge: kind.short_badge(),
                        accent: colors::delta(),
                        surface: colors::bg_panel(),
                    },
                    FrameKind::Audio => VisualToken {
                        badge: kind.short_badge(),
                        accent: colors::audio(),
                        surface: colors::bg_panel(),
                    },
                    FrameKind::Config => VisualToken {
                        badge: kind.short_badge(),
                        accent: colors::config(),
                        surface: colors::bg_panel(),
                    },
                    FrameKind::Unit | FrameKind::Script | FrameKind::Signaling => VisualToken {
                        badge: kind.short_badge(),
                        accent: colors::field(),
                        surface: colors::bg_panel(),
                    },
                }
            }
        }
        StyleTarget::SubUnit(kind) => {
            let (badge, accent) = match kind {
                SubUnitKind::FlvHeader => ("HDR", colors::config()),
                SubUnitKind::FlvTag => ("FLV", colors::field()),
                SubUnitKind::H264Nalu { .. } => ("AVC", colors::keyframe()),
                SubUnitKind::HevcNalu { .. } => ("HEVC", colors::keyframe()),
                SubUnitKind::Av1Obu { .. } => ("AV1", colors::keyframe()),
                SubUnitKind::Av1SequenceHeader
                | SubUnitKind::AvcDecoderConfig
                | SubUnitKind::HevcDecoderConfig
                | SubUnitKind::Av1DecoderConfig
                | SubUnitKind::OpusSpecificBox
                | SubUnitKind::VpCodecConfig
                | SubUnitKind::OpusHead
                | SubUnitKind::AudioSpecificConfig => ("CFG", colors::config()),
                SubUnitKind::Vp8Frame => ("VP8", colors::keyframe()),
                SubUnitKind::Vp9Frame => ("VP9", colors::keyframe()),
                SubUnitKind::Vp9SuperframeIndex => ("VP9 index", colors::text_secondary()),
                SubUnitKind::AacAdtsFrame => ("ADTS", colors::audio()),
                SubUnitKind::OpusPacket => ("Opus", colors::audio()),
                SubUnitKind::RtpPacket { .. } => ("RTP", colors::field()),
                SubUnitKind::RtcpCompound => ("RTCP", colors::warning()),
                SubUnitKind::StunMessage => ("STUN", colors::config()),
                SubUnitKind::TurnChannelData => ("TURN", colors::config()),
                SubUnitKind::RtspMessage => ("RTSP", colors::field()),
                SubUnitKind::SdpSession => ("SDP", colors::field()),
                SubUnitKind::RawPayload => ("RAW", colors::text_muted()),
            };
            VisualToken {
                badge,
                accent,
                surface: colors::bg_elevated(),
            }
        }
        StyleTarget::Inspect(t) => {
            let badge = match t {
                InspectTarget::FlvHeader => "FLV-HDR",
                InspectTarget::FlvPreviousTagSize => "FLV-SIZE",
                InspectTarget::FlvTag => "FLV",
                InspectTarget::AnnexB => "Annex B",
                InspectTarget::IvfHeader => "IVF-HDR",
                InspectTarget::IvfFrame => "IVF",
                InspectTarget::H264Nalu => "AVC",
                InspectTarget::H264Sps => "SPS",
                InspectTarget::H264Pps => "PPS",
                InspectTarget::H264AvccConfig => "avcC",
                InspectTarget::HevcNalu => "HEVC",
                InspectTarget::HevcHvccConfig => "hvcC",
                InspectTarget::Av1Config => "av1C",
                InspectTarget::Av1Obu => "OBU",
                InspectTarget::Av1SequenceHeader => "AV1-SEQ",
                InspectTarget::Vp8Frame => "VP8",
                InspectTarget::Vp9FrameHeader => "VP9",
                InspectTarget::Vp9SuperframeIndex => "VP9 index",
                InspectTarget::AacAudioSpecificConfig => "ASC",
                InspectTarget::AacAdtsFrame => "ADTS",
                InspectTarget::OpusHead => "OpusHead",
                InspectTarget::OpusSpecificBox => "dOps",
                InspectTarget::VpCodecConfig => "vpcC",
                InspectTarget::OpusPacket => "Opus",
                InspectTarget::RtpPacket | InspectTarget::RtpH264Packet => "RTP",
                InspectTarget::RtcpCompound => "RTCP",
                InspectTarget::StunMessage => "STUN",
                InspectTarget::TurnChannelData => "TURN",
                InspectTarget::RtspRequest | InspectTarget::RtspResponse => "RTSP",
                InspectTarget::RtspInterleaved => "RTSP-$",
                InspectTarget::SdpSession => "SDP",
                InspectTarget::IsobmffBox => "BMFF",
                InspectTarget::Mp4Sample => "Sample",
                InspectTarget::HlsPlaylist => "HLS",
                InspectTarget::DashMpd => "DASH",
                InspectTarget::Http(_) => "HTTP",
                InspectTarget::RawBytes => "RAW",
            };
            VisualToken {
                badge,
                accent: colors::field(),
                surface: colors::bg_surface(),
            }
        }
    }
}
