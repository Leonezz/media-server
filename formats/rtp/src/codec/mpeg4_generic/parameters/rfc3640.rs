use crate::codec::mpeg4_generic::{
    errors::{RtpMpeg4Error, RtpMpeg4Result},
    parameters::{mode::Mode, stream_type::StreamType},
};
use bytes::Bytes;
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::audio::AudioFormat;
use sdp_formats::attributes::{extension::SdpAttributeExtension, rtpmap::RtpMap};
use wire_codec::WireSchema;

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::RFC3640, syntax = "4.4.1", semantics = "4.1")]
#[wire(name = "rtp_mpeg4_fmtp")]
pub struct RtpMpeg4Fmtp {
    #[wire(skip)]
    pub fmt: u8,
    /// Six-bit MPEG-4 Systems streamType identifying the elementary stream category.
    #[wire(values = media_standards::Mpeg4StreamType)]
    pub stream_type: Option<StreamType>,
    /// Decimal profile and level indication. The elementary stream type selects the applicable MPEG-4 profile set.
    #[wire(domain = Contextual)]
    pub profile_level_id: u16,
    /// Hex-encoded decoder configuration selected by streamType and objectType, such as AudioSpecificConfig for MPEG-4 audio.
    #[wire(domain = Contextual, hex)]
    pub config: Bytes,
    /// Negotiated MPEG-4 packetization mode (generic, CELP-cbr, CELP-vbr, AAC-lbr, or AAC-hbr) governing framing and AU headers.
    #[wire(values = Mode)]
    pub mode: Mode,
    /// Optional MPEG-4 objectTypeIndication identifying the elementary stream codec type.
    #[wire(values = media_standards::Mpeg4ObjectTypeIndication)]
    pub object_type: Option<u8>,
    /// Fixed size in bytes of every access unit, mutually exclusive with sizeLength and required in CELP-cbr mode.
    #[wire(domain = Numeric)]
    pub constant_size: Option<u64>, // The sizeLength and the constantSize parameters MUST NOT be simultaneously present.
    /// Constant duration of each access unit in RTP clock ticks. Required for interleaved AAC-lbr and AAC-hbr streams.
    #[wire(domain = Numeric)]
    pub constant_duration: Option<u64>,
    /// Maximum allowed RTP timestamp displacement in clock ticks when interleaving access units.
    #[wire(domain = Numeric)]
    pub max_displacement: Option<u64>,
    /// Required receiver de-interleaving buffer size in bytes for interleaved access units.
    #[wire(domain = Numeric)]
    pub de_interleave_buffer_size: Option<u64>,
    /// Bit width of the AU-size field in each AU header (encoding AU byte length), mutually exclusive with constantSize.
    #[wire(domain = Numeric)]
    pub size_length: Option<u64>, // The sizeLength and the constantSize parameters MUST NOT be simultaneously present.
    /// Bit width of the AU-Index field in the first AU header of a packet.
    #[wire(domain = Numeric)]
    pub index_length: Option<u64>,
    /// Bit width of the AU-Index-delta field in each subsequent AU header, where value N skips N access units.
    #[wire(domain = Numeric)]
    pub index_delta_length: Option<u64>,
    /// Bit width of the signed CTS-delta field in AU headers, offset in RTP clock ticks from the packet timestamp.
    #[wire(domain = Numeric)]
    pub cts_delta_length: Option<u64>,
    /// Bit width of the signed DTS-delta field in AU headers, offset in RTP clock ticks relative to CTS.
    #[wire(domain = Numeric)]
    pub dts_delta_length: Option<u64>,
    /// Flag (0 or 1, default 0) enabling the 1-bit RAP-flag random access point indicator in each AU header.
    #[wire(domain = Flag)]
    pub random_access_indication: Option<bool>, // default to false
    /// Bit width of the Stream-state field in each AU header (not used for MPEG-4 audio or video streams).
    #[wire(domain = Numeric)]
    pub stream_state_indication: Option<u64>, // SHALL NOT be present for MPEG-4 audio and MPEG-4 video streams
    /// Bit width (0..=64) of the auxiliary-data-size prefix. Non-zero enables the auxiliary data section in generic mode.
    #[wire(domain = Numeric)]
    pub auxiliary_data_size_length: Option<u64>,
}

impl std::fmt::Debug for RtpMpeg4Fmtp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtpMpeg4Fmtp")
            .field("fmt", &self.fmt)
            .field("mode", &self.mode)
            .field("config_bytes", &self.config.len())
            .finish_non_exhaustive()
    }
}

impl Default for RtpMpeg4Fmtp {
    fn default() -> Self {
        let mut params = Self {
            fmt: 0,
            stream_type: None,
            profile_level_id: 0,
            config: Bytes::new(),
            mode: Mode::AAChbr,
            object_type: None,
            constant_size: None,
            constant_duration: None,
            max_displacement: None,
            de_interleave_buffer_size: None,
            size_length: None,
            index_length: None,
            index_delta_length: None,
            cts_delta_length: None,
            dts_delta_length: None,
            random_access_indication: None,
            stream_state_indication: None,
            auxiliary_data_size_length: None,
        };
        params.reset_default();
        params
    }
}

impl RtpMpeg4Fmtp {
    /// Resolve the ASC and check the clock and any declared channel count.
    /// A receiver validates its own interleaving window separately.
    pub fn aac_config(&self, map: &RtpMap) -> RtpMpeg4Result<(AudioSpecificConfig, AudioFormat)> {
        let invalid = |field| RtpMpeg4Error::InvalidMapping {
            field,
            payload_type: map.payload_type,
            clock_rate: map.clock_rate,
        };
        let asc = AudioSpecificConfig::try_from(self)?;
        let format = AudioFormat::try_from(&asc)?;
        if u64::from(format.sample_rate.as_hz()) != map.clock_rate {
            return Err(invalid("clock_rate"));
        }
        if map
            .encoding_params
            .is_some_and(|n| n != u64::from(format.channels.count()))
        {
            return Err(invalid("channels"));
        }
        Ok((asc, format))
    }

    pub(crate) fn au_duration(&self) -> RtpMpeg4Result<u32> {
        let ticks = match self.constant_duration {
            Some(explicit) => u32::try_from(explicit).ok(),
            None if matches!(self.mode, Mode::AAClbr | Mode::AAChbr) && !self.config.is_empty() => {
                AudioSpecificConfig::try_from(self)?.output_samples_per_frame()
            }
            None => None,
        };
        ticks
            .filter(|&n| n != 0)
            .ok_or(RtpMpeg4Error::IncompatibleFmtp {
                mode: self.mode,
                reason: "missing or invalid access unit duration",
            })
    }

    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode
    }
    pub fn is_single_au_mode(&self) -> bool {
        self.size_length.unwrap_or(self.constant_size.unwrap_or(0)) == 0
    }
    pub fn reset_default(&mut self) {
        self.size_length = self.default_au_size_length();
        self.index_length = self.default_au_index_size_length();
        self.index_delta_length = self.default_au_index_size_length();
    }
    pub fn default_au_size_length(&self) -> Option<u64> {
        match self.mode {
            Mode::Generic => None,
            Mode::CELPcbr => None,
            Mode::CELPvbr => Some(6),
            Mode::AAClbr => Some(6),
            Mode::AAChbr => Some(13),
        }
    }
    pub fn default_au_index_size_length(&self) -> Option<u64> {
        match self.mode {
            Mode::Generic => None,
            Mode::CELPcbr => None,
            Mode::CELPvbr => Some(2),
            Mode::AAClbr => Some(2),
            Mode::AAChbr => Some(3),
        }
    }
    pub fn allow_fragmentation(&self) -> bool {
        match self.mode {
            Mode::CELPcbr => false,
            Mode::CELPvbr => false,
            Mode::AAClbr => false,
            Mode::AAChbr => true,
            Mode::Generic => true,
        }
    }
    pub fn allow_interleaving(&self) -> bool {
        match self.mode {
            Mode::CELPcbr => false,
            Mode::CELPvbr => true,
            Mode::AAClbr => true,
            Mode::AAChbr => true,
            Mode::Generic => true,
        }
    }
    pub fn allow_auxiliary(&self) -> bool {
        match self.mode {
            Mode::CELPcbr => false,
            Mode::CELPvbr => false,
            Mode::AAClbr => false,
            Mode::AAChbr => false,
            Mode::Generic => true,
        }
    }

    pub fn allow_au_headers(&self) -> bool {
        match self.mode {
            Mode::CELPcbr => false,
            Mode::CELPvbr => true,
            Mode::AAClbr => true,
            Mode::AAChbr => true,
            Mode::Generic => true,
        }
    }

    pub fn must_has_au_headers(&self) -> bool {
        if !self.allow_au_headers() {
            return false;
        }

        match self.mode {
            Mode::CELPvbr => return true,
            Mode::AAClbr => return true,
            Mode::AAChbr => return true,
            _ => {}
        }
        false
    }

    pub fn guess_has_au_headers(&self) -> bool {
        self.size_length.is_some()
            || self.index_length.is_some()
            || self.index_delta_length.is_some()
            || self.cts_delta_length.is_some()
            || self.dts_delta_length.is_some()
            || self.stream_state_indication.is_some()
            || self.random_access_indication.is_some()
    }

    pub(crate) fn auxiliary_width(&self) -> RtpMpeg4Result<u32> {
        match self.auxiliary_data_size_length.unwrap_or(0) {
            bits @ 0..=64 => Ok(bits as u32),
            _ => Err(RtpMpeg4Error::SyntaxError(
                "auxiliaryDataSizeLength exceeds 64".into(),
            )),
        }
    }

    pub fn validate(&self) -> RtpMpeg4Result<()> {
        self.auxiliary_width()?;
        if self.constant_duration.is_some() {
            self.au_duration()?;
        } else if matches!(self.mode, Mode::AAClbr | Mode::AAChbr)
            && self.max_displacement.is_some_and(|n| n > 0)
        {
            return Err(RtpMpeg4Error::IncompatibleFmtp {
                mode: self.mode,
                reason: "interleaved AAC requires constantDuration",
            });
        }
        // The constantSize and the sizeLength parameters MUST NOT be simultaneously present.
        if self.constant_size.is_some() && self.size_length.is_some() {
            return Err(RtpMpeg4Error::SyntaxError(
                "got both constantSize and sizeLength present".to_owned(),
            ));
        }

        if !self.allow_au_headers()
            && (self.size_length.unwrap_or(0) != 0
                || self.cts_delta_length.unwrap_or(0) != 0
                || self.dts_delta_length.unwrap_or(0) != 0
                || self.index_delta_length.unwrap_or(0) != 0
                || self.index_length.unwrap_or(0) != 0
                || self.random_access_indication.unwrap_or(false)
                || self.stream_state_indication.unwrap_or(0) != 0)
        {
            return Err(RtpMpeg4Error::IncompatibleFmtp {
                mode: self.mode,
                reason: "unexpected AU header parameters",
            });
        }

        if !self.allow_auxiliary() && (self.auxiliary_data_size_length.unwrap_or(0) != 0) {
            return Err(RtpMpeg4Error::IncompatibleFmtp {
                mode: self.mode,
                reason: "unexpected auxiliary parameters",
            });
        }

        if self.must_has_au_headers()
            && (self.size_length.unwrap_or(0) == 0
                || self.index_length.unwrap_or(0) == 0
                || self.index_delta_length.unwrap_or(0) == 0)
        {
            return Err(RtpMpeg4Error::IncompatibleFmtp {
                mode: self.mode,
                reason: "missing AU header parameters",
            });
        }

        if let Mode::CELPcbr = self.mode
            && self.constant_size.is_none()
        {
            return Err(RtpMpeg4Error::SyntaxError(
                "no constantSize provided while in CELP-cbr mode".to_owned(),
            ));
        }
        Ok(())
    }
}

impl TryFrom<&RtpMpeg4Fmtp> for AudioSpecificConfig {
    type Error = RtpMpeg4Error;
    fn try_from(value: &RtpMpeg4Fmtp) -> Result<Self, Self::Error> {
        Ok(AudioSpecificConfig::parse(&value.config)?)
    }
}

impl TryFrom<&AudioSpecificConfig> for RtpMpeg4Fmtp {
    type Error = RtpMpeg4Error;
    fn try_from(value: &AudioSpecificConfig) -> Result<Self, Self::Error> {
        Ok(Self {
            config: value.to_bytes()?,
            // Signal non-default steps so peers can time aggregated AUs.
            constant_duration: value
                .output_samples_per_frame()
                .filter(|&ticks| ticks != 1_024)
                .map(u64::from),
            ..Default::default()
        })
    }
}

impl TryFrom<&sdp_formats::attributes::fmtp::FormatParameters> for RtpMpeg4Fmtp {
    type Error = sdp_formats::errors::SDPError;
    fn try_from(
        value: &sdp_formats::attributes::fmtp::FormatParameters,
    ) -> Result<Self, Self::Error> {
        let mut result: Self = value
            .params
            .parse()
            .map_err(|err| sdp_formats::errors::SDPError::extension("mpeg4.fmtp", err))?;
        result.fmt = value.fmt;
        Ok(result)
    }
}

impl From<RtpMpeg4Fmtp> for sdp_formats::attributes::fmtp::FormatParameters {
    fn from(value: RtpMpeg4Fmtp) -> Self {
        Self {
            fmt: value.fmt,
            params: (&value).into(),
        }
    }
}

impl SdpAttributeExtension for RtpMpeg4Fmtp {
    fn attr_name() -> &'static str {
        "fmtp"
    }

    fn into_attr(self) -> sdp_formats::attributes::SDPAttribute {
        sdp_formats::attributes::SDPAttribute::Fmtp(self.into())
    }

    fn try_from_attr(
        attr: &sdp_formats::attributes::SDPAttribute,
    ) -> Result<Self, sdp_formats::errors::SDPError> {
        match attr {
            sdp_formats::attributes::SDPAttribute::Fmtp(fmtp) => fmtp.try_into(),
            _ => Err(sdp_formats::errors::SDPError::UnexpectedAttribute(
                Self::attr_name(),
            )),
        }
    }

    fn value(&self) -> Option<String> {
        Some(format!("{} {}", self.fmt, self))
    }
}
