pub mod mode;
pub mod reader;
pub mod rfc3640;
pub mod stream_type;
pub mod writer;

use codec_aac::mpeg4_configuration::audio_specific_config::{
    AudioSpecificConfig, audio_object_type::AudioObjectType,
};
use codec_common::audio::{AudioConfig, AudioFormat};
use iana_formats::rtp_parameters::is_dynamic_payload_type;
use sdp_formats::attributes::{fmtp::FormatParameters, rtpmap::RtpMap};
use wire_codec::TextInspect;

use super::errors::{RtpMpeg4Error, RtpMpeg4Result};
use crate::payload_types::RtpAudioCodec;
use reader::ExplicitAacHbr;
use rfc3640::RtpMpeg4Fmtp;
use stream_type::StreamType;

/// A complete, non-interleaved RFC 3640 AAC-hbr capability. The ASC, RTP clock,
/// channel count and AU layout are inseparable in offer/answer negotiation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AacHbrParameters {
    format: AudioFormat,
    params: RtpMpeg4Fmtp,
}

impl AacHbrParameters {
    pub fn from_asc(bytes: &[u8]) -> RtpMpeg4Result<Self> {
        let asc = AudioSpecificConfig::parse(bytes)?;
        let plan = Self::from_validated(&asc, AudioFormat::try_from(&asc)?)?;
        if plan.params.config.as_ref() != bytes {
            return Err(RtpMpeg4Error::ExpectedConfiguration);
        }
        Ok(plan)
    }

    pub fn from_config(config: &AudioConfig) -> RtpMpeg4Result<Self> {
        let AudioConfig::AAC(asc) = config else {
            return Err(RtpMpeg4Error::ExpectedConfiguration);
        };
        Self::from_validated(asc, config.audio_format()?)
    }

    fn from_validated(asc: &AudioSpecificConfig, format: AudioFormat) -> RtpMpeg4Result<Self> {
        // ISO/IEC 14496-3 Table 1.12, AAC Profile Level 2. Do not silently
        // advertise a profile for other object types or SBR/PS extensions.
        const AAC_PROFILE_LEVEL_2: u16 = 0x29;
        if asc.audio_object_type != AudioObjectType::AACLC
            || asc.hierarchical_extension.is_some()
            || asc
                .sync_extension_audio_object_type5
                .as_ref()
                .is_some_and(|ext| {
                    ext.extension_sampling_frequency.is_some() || ext.ps_present_flag == Some(true)
                })
            || asc.sync_extension_audio_object_type22.is_some()
            || !(1..=2).contains(&format.channels.count())
            || !(1..=48_000).contains(&format.sample_rate.as_hz())
        {
            return Err(RtpMpeg4Error::InvalidMapping {
                field: "AAC-Profile-Level-2",
                payload_type: RtpAudioCodec::Mpeg4Generic.default_payload_type(),
                clock_rate: format.sample_rate.as_hz().into(),
            });
        }
        let mut params = RtpMpeg4Fmtp::try_from(asc)?;
        params.stream_type = Some(StreamType::AudioStream);
        params.profile_level_id = AAC_PROFILE_LEVEL_2;
        Ok(Self { format, params })
    }

    pub fn from_sdp(map: &RtpMap, fmtp: &FormatParameters) -> RtpMpeg4Result<Self> {
        let invalid = || RtpMpeg4Error::InvalidMapping {
            field: "AAC-hbr",
            payload_type: map.payload_type,
            clock_rate: map.clock_rate,
        };
        if !map
            .encoding_name
            .eq_ignore_ascii_case(RtpAudioCodec::Mpeg4Generic.as_sdp_name())
            || !is_dynamic_payload_type(map.payload_type)
            || map.payload_type != fmtp.fmt
            || map.encoding_params.is_none()
        {
            return Err(invalid());
        }
        let ExplicitAacHbr(mut params) = ExplicitAacHbr::parse_text(&fmtp.params)?;
        let (asc, format) = params.aac_config(map)?;
        let plan = Self::from_validated(&asc, format)?;
        // A receiver may spell out the standard AU duration.
        if params.constant_duration == asc.output_samples_per_frame().map(u64::from) {
            params.constant_duration = plan.params.constant_duration;
        }
        // Exact layout comparison also excludes every interleaving parameter.
        if params != plan.params {
            return Err(invalid());
        }
        Ok(plan)
    }

    pub fn clock_rate(&self) -> u32 {
        self.format.sample_rate.as_hz()
    }

    pub fn channels(&self) -> u8 {
        self.format.channels.count()
    }

    pub fn fmtp(&self) -> String {
        self.params.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yams_diagnostics::Diagnostic;

    const AU_LAYOUT: &str = "sizeLength=13;indexLength=3;indexDeltaLength=3";

    #[test]
    fn aac_hbr_asc_and_explicit_sdp_agree_on_the_access_unit_duration() {
        let map: RtpMap = "110 MPEG4-GENERIC/48000/2".parse().unwrap();
        for (asc, config, ticks, signaled) in [
            ([0x11, 0x90], "1190", 1_024, ""),
            ([0x11, 0x94], "1194", 960, "constantDuration=960;"),
        ] {
            let declaration = format!(
                "streamType=5;profile-level-id=41;config={config};mode=AAC-hbr;{signaled}{AU_LAYOUT}"
            );
            let plan = AacHbrParameters::from_asc(&asc).unwrap();
            let source = AudioConfig::from(AudioSpecificConfig::parse(&asc).unwrap());
            assert_eq!(AacHbrParameters::from_config(&source).unwrap(), plan);
            assert_eq!((plan.clock_rate(), plan.channels()), (48_000, 2));
            assert_eq!(plan.fmtp(), declaration);
            let fmtp: FormatParameters = format!("110 {declaration}").parse().unwrap();
            assert_eq!(AacHbrParameters::from_sdp(&map, &fmtp).unwrap(), plan);
            let inspected = ExplicitAacHbr::inspect_text(&fmtp.params);
            let params = inspected.parsed.unwrap().0;
            assert_eq!(params.au_duration().unwrap(), ticks);
            assert_eq!(params.config.as_ref(), asc.as_slice());
            let duration = inspected.tree.find_by_path("constant_duration");
            assert_eq!(
                duration.map(|node| &declaration[node.span.byte_range()]),
                (ticks == 960).then_some("960")
            );
        }
    }

    #[test]
    fn aac_hbr_distinguishes_explicit_negotiation_from_generic_receive_layouts() {
        let map: RtpMap = "110 mpeg4-generic/48000/2".parse().unwrap();
        let base = "streamType=5;profile-level-id=41;config=1190;mode=AAC-hbr";
        let fmtp = |params: String| FormatParameters { fmt: 110, params };
        let explicit = fmtp(format!("{base};{AU_LAYOUT};constantDuration=1024"));
        let plan = AacHbrParameters::from_sdp(&map, &explicit).unwrap();
        assert_eq!(plan, AacHbrParameters::from_asc(&[0x11, 0x90]).unwrap());
        for params in [
            base.to_owned(),
            format!("{base};{AU_LAYOUT};constantDuration=960"),
            format!("{};{AU_LAYOUT}", base.replace("1190", "1194")),
            format!(
                "{};maxDisplacement=2048;de-interleaveBufferSize=8192",
                explicit.params
            ),
        ] {
            assert!(RtpMpeg4Fmtp::parse_text(&params).is_ok(), "{params}");
            assert!(AacHbrParameters::from_sdp(&map, &fmtp(params)).is_err());
        }
        for value in [
            "111 mpeg4-generic/48000/2",
            "110 mpeg4-generic/48000",
            "110 mpeg4-generic/44100/2",
            "110 mpeg4-generic/48000/1",
        ] {
            let error = AacHbrParameters::from_sdp(&value.parse().unwrap(), &explicit).unwrap_err();
            assert!(
                matches!(error, RtpMpeg4Error::InvalidMapping { .. }),
                "{value}"
            );
        }
        let error = AacHbrParameters::from_asc(&[0x10, 0x10]).unwrap_err();
        let reason = error.diagnostic().unwrap();
        assert_eq!(reason.code(), "rtp.mapping");
        assert!(!reason.truncated());
    }
}
