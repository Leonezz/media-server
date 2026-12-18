use std::sync::Arc;

use analyzer_core::{DiagnosticSeverity, FrameKind, InspectTarget, SubUnitKind};
use gpui::Hsla;

use crate::theme::colors;

/// Cross-zone visual tokens (badge label, accent foreground, subtle background fill).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VisualToken {
    pub badge: &'static str,
    pub accent: Hsla,
    pub surface: Hsla,
}

/// Entity descriptor queried against [`VisualStyleResolver`] by Zone 1, Zone 2, and Inspector.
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
                    accent: colors::error_crimson(),
                    surface: colors::error_crimson_dim(),
                }
            } else if *is_propagated || *severity == Some(DiagnosticSeverity::Warning) {
                VisualToken {
                    badge: kind.short_badge(),
                    accent: colors::warn_amber(),
                    surface: colors::warn_amber_dim(),
                }
            } else if *severity == Some(DiagnosticSeverity::Info) {
                VisualToken {
                    badge: kind.short_badge(),
                    accent: colors::config_cyan(),
                    surface: colors::bg_panel(),
                }
            } else {
                match kind {
                    FrameKind::VideoKey => VisualToken {
                        badge: kind.short_badge(),
                        accent: colors::keyframe_indigo(),
                        surface: colors::bg_panel(),
                    },
                    FrameKind::VideoDelta => VisualToken {
                        badge: kind.short_badge(),
                        accent: colors::delta_slate(),
                        surface: colors::bg_panel(),
                    },
                    FrameKind::Audio => VisualToken {
                        badge: kind.short_badge(),
                        accent: colors::audio_emerald(),
                        surface: colors::bg_panel(),
                    },
                    FrameKind::Config => VisualToken {
                        badge: kind.short_badge(),
                        accent: colors::config_cyan(),
                        surface: colors::bg_panel(),
                    },
                    FrameKind::Script | FrameKind::Signaling => VisualToken {
                        badge: kind.short_badge(),
                        accent: colors::accent_blue(),
                        surface: colors::bg_panel(),
                    },
                }
            }
        }
        StyleTarget::SubUnit(kind) => {
            let (badge, accent) = match kind {
                SubUnitKind::FlvHeader => ("HDR", colors::config_cyan()),
                SubUnitKind::FlvTag => ("FLV", colors::accent_blue()),
                SubUnitKind::H264Nalu { .. } => ("AVC", colors::keyframe_indigo()),
                SubUnitKind::HevcNalu { .. } => ("HEVC", colors::keyframe_indigo()),
                SubUnitKind::Av1Obu { .. } => ("AV1", colors::keyframe_indigo()),
                SubUnitKind::Av1SequenceHeader
                | SubUnitKind::AvcDecoderConfig
                | SubUnitKind::HevcDecoderConfig
                | SubUnitKind::Av1DecoderConfig
                | SubUnitKind::OpusHead
                | SubUnitKind::AudioSpecificConfig => ("CFG", colors::config_cyan()),
                SubUnitKind::Vp8Frame => ("VP8", colors::keyframe_indigo()),
                SubUnitKind::Vp9Frame => ("VP9", colors::keyframe_indigo()),
                SubUnitKind::AacAdtsFrame => ("ADTS", colors::audio_emerald()),
                SubUnitKind::OpusPacket => ("Opus", colors::audio_emerald()),
                SubUnitKind::RtpPacket { .. } => ("RTP", colors::accent_blue()),
                SubUnitKind::RtcpCompound => ("RTCP", colors::warn_amber()),
                SubUnitKind::StunMessage => ("STUN", colors::config_cyan()),
                SubUnitKind::TurnChannelData => ("TURN", colors::config_cyan()),
                SubUnitKind::RtspMessage => ("RTSP", colors::accent_blue()),
                SubUnitKind::SdpSession => ("SDP", colors::accent_blue()),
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
                InspectTarget::AacAudioSpecificConfig => "ASC",
                InspectTarget::AacAdtsFrame => "ADTS",
                InspectTarget::OpusHead => "OpusHead",
                InspectTarget::OpusPacket => "Opus",
                InspectTarget::RtpPacket | InspectTarget::RtpH264Packet => "RTP",
                InspectTarget::RtcpCompound => "RTCP",
                InspectTarget::StunMessage => "STUN",
                InspectTarget::TurnChannelData => "TURN",
                InspectTarget::RtspRequest | InspectTarget::RtspResponse => "RTSP",
                InspectTarget::RtspInterleaved => "RTSP-$",
                InspectTarget::SdpSession => "SDP",
                InspectTarget::IsobmffBox => "BMFF",
                InspectTarget::HlsPlaylist => "HLS",
                InspectTarget::DashMpd => "DASH",
                InspectTarget::Http(_) => "HTTP",
                InspectTarget::RawBytes => "RAW",
            };
            VisualToken {
                badge,
                accent: colors::accent_blue(),
                surface: colors::bg_surface(),
            }
        }
    }
}
