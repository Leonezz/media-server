//! Localize typed failures at the presentation boundary. Do not render arbitrary
//! file names, filter operands, URLs or underlying error strings.
use analyzer_core::{AnalyzerError, filter::FilterError};

use rust_i18n::t;

pub fn analyzer_error(error: &AnalyzerError, locale: &str) -> String {
    use AnalyzerError as E;
    match error {
        E::Cancelled => t!("index_cancelled", locale = locale),
        E::Io(_) => t!("failure_io", locale = locale),
        E::ExportIo(_) => t!("failure_write", locale = locale),
        E::ProtectedRecording => t!("failure_recording_in_use", locale = locale),
        E::RecordingRuntime(_) => t!("failure_reader", locale = locale),
        E::Manifest(source) | E::RecordingIo(source) => {
            match source.context().reason().map(|reason| reason.code()) {
                Some("hls.missing_end_list") => t!("failure_live_hls", locale = locale),
                Some("dash.dynamic_recording") => t!("failure_live_dash", locale = locale),
                Some("recording.external") => t!("failure_external", locale = locale),
                Some("recording.outside_root") => t!("failure_root", locale = locale),
                Some("recording.invalid_uri") => t!("failure_uri", locale = locale),
                Some("recording.not_file") => t!("failure_not_file", locale = locale),
                Some("recording.cycle") => t!("failure_cycle", locale = locale),
                Some("recording.range") => t!("failure_resource_range", locale = locale),
                Some("recording.empty") => t!("failure_empty_resource", locale = locale),
                Some("recording.byte_limit") => t!("failure_byte_limit", locale = locale),
                Some("io.not_found") => t!("failure_missing", locale = locale),
                Some("io.permission_denied") => t!("failure_denied", locale = locale),
                _ if matches!(error, E::RecordingIo(_)) => t!("failure_read", locale = locale),
                _ => t!("failure_manifest", locale = locale),
            }
        }
        E::Container(_) => t!("failure_mp4", locale = locale),
        E::RecordingSample(_) => t!("failure_index_sample", locale = locale),
        E::SampleRange { packet, .. } => {
            t!("failure_sample_range", locale = locale, packet = packet)
        }
        E::InvalidSampleSource { track_id, .. } => {
            t!("failure_sample_source", locale = locale, track = track_id)
        }
        E::SampleCodecMismatch { track_id, .. } => {
            t!("failure_sample_codec", locale = locale, track = track_id)
        }
        E::UnsupportedFormat(_) => t!("failure_format", locale = locale),
        E::RecordingHeader(source) => t!(
            "failure_header",
            locale = locale,
            format = E::header_format(source)
        ),
        E::InvalidRecord(_) => t!("failure_media_record", locale = locale),
        E::TextEncoding(_) => t!("failure_text_encoding", locale = locale),
        E::DoctorJson(_) => t!("failure_report", locale = locale),
        E::Dependency(_) => t!("failure_graph", locale = locale),
        E::EmptyInput(format) => {
            t!("failure_empty", locale = locale, format = format)
        }
        E::ShortHeader {
            format,
            needed,
            available,
        } => {
            t!(
                "failure_short",
                locale = locale,
                format = format,
                needed = needed,
                available = available
            )
        }
        E::InvalidMagic(format) => {
            t!("failure_signature", locale = locale, format = format)
        }
        E::InvalidDataOffset { offset, bytes } => {
            t!(
                "failure_data_offset",
                locale = locale,
                offset = offset,
                bytes = bytes
            )
        }
        E::MissingNalUnits { bytes } => {
            t!("failure_annexb", locale = locale, bytes = bytes)
        }
        E::InvalidRange(_) => t!("failure_range", locale = locale),
        E::AmbiguousTracks { first, second } => {
            t!(
                "failure_mp4_tracks",
                locale = locale,
                first = first,
                second = second
            )
        }
        E::InvalidTrackSelection => t!("failure_mp4_selection", locale = locale),
        E::VideoSelection(_) => t!("failure_video_selection", locale = locale),
        E::MissingVideoConfiguration { track } => {
            t!(
                "failure_video_configuration",
                locale = locale,
                track = track
            )
        }
        E::InspectionUnavailable(_) => t!("failure_inspect", locale = locale),
        E::FilterSyntax { offset, source, .. } => {
            let reason = match source {
                FilterError::Character => t!("failure_character", locale = locale),
                FilterError::UnterminatedString => t!("failure_unterminated", locale = locale),
                FilterError::Integer(_) => t!("failure_integer", locale = locale),
                FilterError::ClosingParen => t!("failure_parenthesis", locale = locale),
                FilterError::Field => t!("failure_field", locale = locale),
                FilterError::Value => t!("failure_value", locale = locale),
                FilterError::TrailingToken => t!("failure_trailing", locale = locale),
            };
            t!(
                "failure_filter",
                locale = locale,
                offset = offset,
                reason = reason
            )
        }
    }
    .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mp4_selection_errors_identify_the_conflicting_tracks_in_both_languages() {
        let conflict = AnalyzerError::AmbiguousTracks {
            first: 1,
            second: 4,
        };
        for (locale, select) in [("en", "Select"), ("zh-CN", "选择")] {
            let text = analyzer_error(&conflict, locale);
            assert!(text.contains("#1") && text.contains("#4") && text.contains(select));
            assert!(analyzer_error(&AnalyzerError::InvalidTrackSelection, locale).contains(select));
        }
    }

    #[test]
    fn video_selection_errors_report_the_track_without_rendering_the_source() {
        let selection = AnalyzerError::VideoSelection(yams_diagnostics::ContextError::new(
            std::io::Error::other("PRIVATE"),
        ));
        let missing = AnalyzerError::MissingVideoConfiguration { track: 27 };
        for (locale, word) in [("en", "video"), ("zh-CN", "视频")] {
            let message = analyzer_error(&selection, locale);
            assert!(message.contains(word) && !message.contains("PRIVATE"));
            let message = analyzer_error(&missing, locale);
            assert!(message.contains(word) && message.contains("#27"));
        }
    }

    #[test]
    fn localized_errors_preserve_byte_offsets_without_input_values() {
        let error = analyzer_core::FilterExpr::parse("frame.type == \"PRIVATE").unwrap_err();
        let AnalyzerError::FilterSyntax { offset, .. } = &error else {
            panic!("expected an unfinished filter string")
        };
        for (language, reason) in [
            ("en", "Missing closing quote"),
            ("zh-CN", "字符串缺少结束引号"),
        ] {
            let text = analyzer_error(&error, language);
            assert!(text.contains(reason) && text.contains(&offset.to_string()));
            assert!(!text.contains("PRIVATE"));
            let unsupported = AnalyzerError::UnsupportedFormat("PRIVATE".into());
            assert!(!analyzer_error(&unsupported, language).contains("PRIVATE"));
        }
    }
}
