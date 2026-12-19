//! Localize typed failures at the presentation boundary. Do not render arbitrary
//! file names, filter operands, URLs or underlying error strings.
use analyzer_core::{AnalyzerError, filter::FilterError};

use super::Language;

impl Language {
    pub fn analyzer_error(self, error: &AnalyzerError) -> String {
        use AnalyzerError as E;
        match error {
            E::Cancelled => self.index_cancelled(),
            E::Io(_) => self.failure_io(),
            E::ExportIo(_) => self.failure_write(),
            E::ProtectedRecording => self.failure_recording_in_use(),
            E::RecordingRuntime(_) => self.failure_reader(),
            E::LocalHls(source) | E::LocalDash(source) | E::RecordingIo(source) => {
                match source.context().reason().map(|reason| reason.code()) {
                    Some("hls.missing_end_list") => self.failure_live_hls(),
                    Some("dash.dynamic_recording") => self.failure_live_dash(),
                    Some("recording.external") => self.failure_external(),
                    Some("recording.outside_root") => self.failure_root(),
                    Some("recording.invalid_uri") => self.failure_uri(),
                    Some("recording.not_file") => self.failure_not_file(),
                    Some("recording.cycle") => self.failure_cycle(),
                    Some("recording.range") => self.failure_resource_range(),
                    Some("recording.empty") => self.failure_empty_resource(),
                    Some("recording.byte_limit") => self.failure_byte_limit(),
                    Some("io.not_found") => self.failure_missing(),
                    Some("io.permission_denied") => self.failure_denied(),
                    _ if matches!(error, E::RecordingIo(_)) => self.failure_read(),
                    _ => self.failure_manifest(),
                }
            }
            E::Mp4(_) => self.failure_mp4(),
            E::RecordingSample(_) => self.failure_index_sample(),
            E::SampleRange { packet, .. } => return self.failure_sample_range(packet),
            E::InvalidSampleSource { track_id, .. } => return self.failure_sample_source(track_id),
            E::SampleCodecMismatch { track_id, .. } => return self.failure_sample_codec(track_id),
            E::UnsupportedFormat(_) => self.failure_format(),
            E::FlvHeader(_) => return self.failure_header(&"FLV"),
            E::FlvTag(_) => self.failure_flv_tag(),
            E::AdtsHeader(_) => return self.failure_header(&"AAC ADTS"),
            E::IvfHeader(_) => return self.failure_header(&"IVF"),
            E::SdpEncoding(_) => self.failure_sdp(),
            E::DoctorJson(_) => self.failure_report(),
            E::Dependency(_) => self.failure_graph(),
            E::EmptyInput(format) => return self.failure_empty(format),
            E::ShortHeader {
                format,
                needed,
                available,
            } => return self.failure_short(format, needed, available),
            E::InvalidMagic(format) => return self.failure_signature(format),
            E::FlvDataOffset { offset, bytes } => return self.failure_data_offset(offset, bytes),
            E::MissingNalUnits { bytes } => return self.failure_annexb(bytes),
            E::InvalidRange(_) => self.failure_range(),
            E::InspectionUnavailable(_) => self.failure_inspect(),
            E::FilterSyntax { offset, source, .. } => {
                let reason = match source {
                    FilterError::Character => self.failure_character(),
                    FilterError::UnterminatedString => self.failure_unterminated(),
                    FilterError::Integer(_) => self.failure_integer(),
                    FilterError::ClosingParen => self.failure_parenthesis(),
                    FilterError::Field => self.failure_field(),
                    FilterError::Value => self.failure_value(),
                    FilterError::TrailingToken => self.failure_trailing(),
                };
                return self.failure_filter(offset, &reason);
            }
        }
        .to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn localized_errors_preserve_byte_offsets_without_input_values() {
        let error = analyzer_core::FilterExpr::parse("frame.type == \"PRIVATE").unwrap_err();
        let AnalyzerError::FilterSyntax { offset, .. } = &error else {
            panic!("expected an unfinished filter string")
        };
        for (language, reason) in [
            (Language::English, "Missing closing quote"),
            (Language::SimplifiedChinese, "字符串缺少结束引号"),
        ] {
            let text = language.analyzer_error(&error);
            assert!(text.contains(reason) && text.contains(&offset.to_string()));
            assert!(!text.contains("PRIVATE"));
            let unsupported = AnalyzerError::UnsupportedFormat("PRIVATE".into());
            assert!(!language.analyzer_error(&unsupported).contains("PRIVATE"));
        }
    }
}
