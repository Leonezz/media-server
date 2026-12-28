//! Log sampled engine failures at the asynchronous session boundary.
use crate::engine::{PeerDiagnostic, PeerDiagnostics};

pub(crate) fn report_peer_diagnostics(diagnostics: &mut PeerDiagnostics) {
    let (omitted, samples) = diagnostics.drain();
    for sample in samples {
        match sample {
            PeerDiagnostic::SctpTimeout { report, count } => tracing::warn!(
            operation = "webrtc.sctp.timeout",
            code = report.code(),
            truncated = report.truncated(),
            error = %report,
            count,
            "SCTP timer handling failed"
            ),
            PeerDiagnostic::SctpReceive { report, count } => tracing::warn!(
            operation = "webrtc.sctp.rx",
            code = report.code(),
            truncated = report.truncated(),
            error = %report,
            count,
            "SCTP packet handling failed"
            ),
            PeerDiagnostic::Reorder {
                report,
                local_ssrc,
                sequence,
                count,
            } => tracing::warn!(
            operation = "whip.reorder",
            code = report.code(),
            truncated = report.truncated(),
            error = %report,
            local_ssrc,
            sequence,
            count,
            "WHIP reorder buffer rejected a video packet"
            ),
            PeerDiagnostic::AudioRed { report, count } => tracing::warn!(
            operation = "webrtc.egress.audio_red",
            code = report.code(),
            truncated = report.truncated(),
            error = %report,
            count,
            "failed to wrap outbound audio RED packet"
            ),
            PeerDiagnostic::VideoFecSend { report, count } => tracing::warn!(
            operation = "webrtc.egress.video_fec_send",
            code = report.code(),
            truncated = report.truncated(),
            error = %report,
            count,
            "failed to send outbound video FEC repair packet"
            ),
            PeerDiagnostic::VideoFecGenerate { report, count } => tracing::warn!(
            operation = "webrtc.egress.video_fec_gen",
            code = report.code(),
            truncated = report.truncated(),
            error = %report,
            count,
            "failed to generate outbound video FEC repair packet"
            ),
            PeerDiagnostic::Depacketize {
                report,
                ssrc,
                pt,
                trigger_sequence,
                trigger_timestamp,
                video_layer,
                count,
            } => tracing::debug!(
            operation = "whip.depacketize",
            code = report.code(),
            truncated = report.truncated(),
            error = %report,
            ssrc,
            pt,
            trigger_sequence,
            trigger_timestamp,
            video_layer,
            count,
            "WHIP depacketizer rejected a packet"
            ),
            PeerDiagnostic::DtmfSsrc {
                ssrc,
                expected_ssrc,
                count,
            } => tracing::debug!(
                operation = "whip.dtmf",
                code = "rtp.ssrc_mismatch",
                ssrc,
                expected_ssrc,
                count,
                "WHIP rejected RFC 4733 DTMF packet with mismatched SSRC"
            ),
            PeerDiagnostic::AudioSamples(samples) => yams_diagnostics::log_samples!(samples),
            PeerDiagnostic::MediaTimeRange { ssrc, count } => tracing::debug!(
                operation = "whip.sync",
                code = "rtp.time_range",
                ssrc,
                count,
                "WHIP frame outside the committed media timeline"
            ),
            PeerDiagnostic::AudioInput {
                ssrc,
                report,
                count,
            } => tracing::debug!(
            operation = "whip.audio",
            ssrc,
            code = report.code(),
            truncated = report.truncated(),
            error = %report,
            count,
            "WHIP rejected audio input"
            ),
            PeerDiagnostic::FlexFec {
                report,
                ssrc,
                pt,
                sequence,
                count,
            } => tracing::warn!(
            operation = "whip.fec",
            code = report.code(),
            truncated = report.truncated(),
            error = %report,
            ssrc,
            pt,
            sequence,
            count,
            "WHIP dropped malformed FlexFEC packet"
            ),
            PeerDiagnostic::UnknownMediaSsrc {
                protected_ssrc,
                pt,
                sequence,
                count,
            } => tracing::warn!(
                operation = "whip.fec",
                code = "rtp.fec_unknown_ssrc",
                protected_ssrc,
                pt,
                sequence,
                count,
                "WHIP dropped FlexFEC packet for unknown media SSRC"
            ),
            PeerDiagnostic::RejectedFlexFec {
                report,
                ssrc,
                protected_ssrc,
                pt,
                sequence,
                count,
            } => tracing::warn!(
            operation = "whip.fec",
            code = report.code(),
            truncated = report.truncated(),
            error = %report,
            ssrc,
            protected_ssrc,
            pt,
            sequence,
            count,
            "WHIP rejected FlexFEC packet"
            ),
            PeerDiagnostic::VideoRed {
                report,
                ssrc,
                pt,
                sequence,
                count,
            } => tracing::warn!(
            operation = "whip.fec",
            code = report.code(),
            truncated = report.truncated(),
            error = %report,
            ssrc,
            pt,
            sequence,
            count,
            "WHIP dropped malformed video RED packet"
            ),
            PeerDiagnostic::Ulpfec {
                report,
                ssrc,
                pt,
                sequence,
                count,
            } => tracing::warn!(
            operation = "whip.fec",
            code = report.code(),
            truncated = report.truncated(),
            error = %report,
            ssrc,
            pt,
            sequence,
            count,
            "WHIP dropped malformed video RED/ULPFEC packet"
            ),
            PeerDiagnostic::AudioRedPacket {
                report,
                ssrc,
                pt,
                sequence,
                count,
            } => tracing::warn!(
            operation = "whip.fec",
            code = report.code(),
            truncated = report.truncated(),
            error = %report,
            ssrc,
            pt,
            sequence,
            count,
            "WHIP dropped malformed audio RED packet"
            ),
            PeerDiagnostic::Configuration {
                report,
                video_layer,
                rtp_timestamp,
                count,
            } => tracing::warn!(
            operation = "whip.read_configuration",
            code = report.code(),
            truncated = report.truncated(),
            error = %report,
            video_layer,
            rtp_timestamp,
            count,
            "WHIP discarded an access unit with invalid video configuration"
            ),
        }
    }
    if omitted != 0 {
        tracing::warn!(
            operation = "webrtc.diagnostics",
            code = "webrtc.samples_omitted",
            omitted,
            "peer diagnostic queue reached its limit"
        );
    }
}
