//! Display strings for the localized Analyzer UI. Errors and logs use English.
use std::sync::LazyLock;

use serde::Deserialize;

pub static TEXT: LazyLock<Messages<'static>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../resources/zh-CN.json"))
        .expect("invalid bundled Analyzer messages")
});

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Messages<'a> {
    pub metadata_only: &'a str,
    pub update_network: &'a str,
    pub update_request: &'a str,
    pub update_metadata: &'a str,
    pub update_untrusted: &'a str,
    pub update_manual: &'a str,
    pub update_package: &'a str,
    pub update_file: &'a str,
    pub profile_duration_parse: &'a str,
    pub profile_duration_range: &'a str,
    pub profile_spawn: &'a str,
    pub profile_panic: &'a str,
    pub profile_directory: &'a str,
    pub profile_create: &'a str,
    pub profile_encode: &'a str,
    pub profile_flush: &'a str,
    pub profile_publish: &'a str,
    pub profile_failed: &'a str,
    pub preview_empty: &'a str,
    pub preview_missing: &'a str,
    pub preview_invalid: &'a str,
    pub preview_range: &'a str,
    pub preview_reversed: &'a str,
    pub first_record: &'a str,
    pub last_record: &'a str,
    pub capture_init: &'a str,
    pub capture_fragment: &'a str,
    pub capture_status: &'a str,
    pub capture_timeout: &'a str,
    pub capture_refused: &'a str,
    pub capture_auth: &'a str,
    pub capture_tls: &'a str,
    pub capture_host: &'a str,
    pub capture_limit: &'a str,
    pub capture_failed: &'a str,
    pub keyframe_queued: &'a str,
    pub keyframe_full: &'a str,
    pub keyframe_stopped: &'a str,
    pub open_failed: &'a str,
    pub open_closed: &'a str,
    pub export_failed: &'a str,
    pub export_cancelled: &'a str,
    pub save_failed: &'a str,
    pub save_closed: &'a str,
    pub file_number: &'a str,
    pub mp4_pair_failed: &'a str,
    pub example_file: &'a str,
    pub stopping: &'a str,
    pub replaying: &'a str,
    pub no_input: &'a str,
    pub audio_range: &'a str,
    pub audio_pcm: &'a str,
    pub audio_spawn: &'a str,
    pub audio_closed: &'a str,
    pub audio_open: &'a str,
    pub audio_output: &'a str,
    pub audio_fallback: &'a str,
}

#[cfg(test)]
mod tests {
    use super::TEXT;

    #[test]
    fn bundled_messages_keep_their_substitutions() {
        for (template, fields) in [
            (TEXT.preview_range, &["{field}", "{max}"][..]),
            (TEXT.preview_missing, &["{field}"]),
            (TEXT.preview_invalid, &["{field}"]),
            (TEXT.file_number, &["{number}"]),
            (TEXT.capture_status, &["{status}"]),
            (TEXT.update_request, &["{status}"]),
            (TEXT.audio_fallback, &["{message}"]),
        ] {
            for field in fields {
                assert_eq!(template.matches(field).count(), 1);
            }
        }
    }
}
