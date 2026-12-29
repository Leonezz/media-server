use crate::codec::h264::paramters::{
    errors::H264SDPError, packetization_mode::PacketizationMode,
    profile_level_id::RtpH264FmtpProfileLevelId,
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord, pps::Pps, sps::Sps,
};
use sdp_formats::{attributes::extension::SdpAttributeExtension, errors::SDPError};
use wire_codec::WireSchema;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

#[derive(Default, Clone)]
pub struct SpropParameterSets {
    pub raw: Vec<String>,
    pub sps: Vec<Sps>,
    pub pps: Vec<Pps>,
}

impl SpropParameterSets {
    fn primary_sps(&self) -> Option<&Sps> {
        self.sps
            .iter()
            .find(|s| {
                self.pps
                    .first()
                    .is_none_or(|p| p.seq_parameter_set_id == s.seq_parameter_set_id)
            })
            .or_else(|| self.sps.first())
    }
}

impl std::fmt::Debug for SpropParameterSets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpropParameterSets")
            .field("count", &self.raw.len())
            .field("sps", &self.sps.len())
            .field("pps", &self.pps.len())
            .finish()
    }
}

#[derive(Clone, Default, WireSchema)]
#[wire(name = "rtp_h264_fmtp", spec = media_standards::RFC6184, syntax = "8.2", semantics = "8.1")]
#[wire_transient(
    parameter_set,
    domain = Structure,
    doc = "Indexed Base64-encoded SPS or PPS NAL unit within sprop-parameter-sets."
)]
#[wire_transient(
    set_separator,
    domain = Fixed,
    doc = "Comma delimiter separating Base64-encoded parameter sets in sprop-parameter-sets."
)]
pub struct RtpH264Fmtp {
    #[wire(skip)]
    pub fmt: u8, // compatibility only
    /// Negotiated 3-byte hex profile_idc, profile-iop constraint flags, and level_idc of the H.264 stream.
    #[wire(domain = Structure)]
    pub profile_level_id: Option<RtpH264FmtpProfileLevelId>, // TODO: make this a concrete level id
    /// Two hex octets holding constraint flags and level_idc. The profile from profile-level-id determines their level interpretation.
    #[wire(domain = Contextual)]
    pub max_recv_level: Option<[u8; 2]>,
    /// Selects the H.264 packetization mode. Absence implies single NAL unit mode.
    #[wire(values = PacketizationMode)]
    pub packetization_mode: Option<PacketizationMode>,
    /// Sender-declared required de-interleaving buffer size in bytes for interleaved mode.
    #[wire(domain = Numeric)]
    pub sprop_deint_buf_req: Option<u64>, // in [0, 4294967295]
    /// Maximum VCL NAL units preceding a VCL NAL unit in transmission order while following it in decoding order.
    #[wire(domain = Numeric)]
    pub sprop_interleaving_depth: Option<u16>, // in [0, 32767]
    /// Largest decrease in absolute decoding order number between an earlier and a later NAL unit in transmission order.
    #[wire(domain = Numeric)]
    pub sprop_max_don_diff: Option<u16>, // in [0, 32767]
    /// Initial de-interleaving buffering time in 90 kHz clock ticks required before decoding starts.
    #[wire(domain = Numeric)]
    pub sprop_init_buf_time: Option<u64>, // in [0, 4294967295]
    /// Maximum macroblock processing rate the receiver supports, in macroblocks per second.
    #[wire(domain = Numeric)]
    pub max_mbps: Option<u64>,
    /// Maximum processing rate for static macroblocks, measured in macroblocks per second.
    #[wire(domain = Numeric)]
    pub max_smbps: Option<u64>,
    /// Largest supported frame size, measured in macroblocks.
    #[wire(domain = Numeric)]
    pub max_fs: Option<u64>,
    /// Maximum coded picture buffer size in units of 1000 bits for VCL HRD or 1200 bits for NAL HRD.
    #[wire(domain = Numeric)]
    pub max_cpb: Option<u64>,
    /// Maximum decoded picture buffer capacity, expressed in units of 8/3 macroblocks.
    #[wire(domain = Numeric)]
    pub max_dpb: Option<u64>,
    /// Maximum video bitrate in units of 1000 bit/s for VCL HRD or 1200 bit/s for NAL HRD.
    #[wire(domain = Numeric)]
    pub max_br: Option<u64>,
    /// Boolean flag (0 or 1, default 0) indicating whether the receiver can decode redundant coded pictures.
    #[wire(domain = Flag)]
    pub redundant_pic_cap: Option<bool>, // default to 0
    /// Receiver de-interleaving buffer capacity in bytes for interleaved packetization mode.
    #[wire(domain = Numeric)]
    pub deint_buf_cap: Option<u64>, // in [0, 4294967295]
    /// Largest NAL unit size in bytes that the receiver can process efficiently.
    #[wire(domain = Numeric)]
    pub max_rcmd_nalu_size: Option<u64>, // in [0, 4294967295]
    /// Highest aspect_ratio_idc below 255 understood by the receiver (default 13). The SPS signals the actual sample aspect ratio.
    #[wire(domain = Numeric)]
    pub sar_understood: Option<u8>, // default to 13
    /// Display capability covering all aspect_ratio_idc values from 1 through this limit. A limit of 255 includes every extended ratio.
    #[wire(domain = Numeric)]
    pub sar_supported: Option<u8>,
    /// A value of 1 requires in-band transmission because the receiver discards parameter sets supplied in SDP.
    #[wire(domain = Flag)]
    pub in_band_parameter_sets: Option<bool>,
    /// Boolean flag (0 or 1, default 0) indicating support for sprop-level-parameter-sets.
    #[wire(domain = Flag)]
    pub use_level_src_parameter_sets: Option<bool>, // default to 0
    /// Boolean flag (0 or 1, default 0) allowing different H.264 levels in offer and answer directions.
    #[wire(domain = Flag)]
    pub level_asymmetry_allowed: Option<bool>, // default to 0
    /// Comma-separated Base64-encoded out-of-band SPS and PPS NAL units initializing the H.264 decoder.
    #[wire(domain = Structure)]
    pub sprop_parameter_sets: Option<Box<SpropParameterSets>>,
    /// Out-of-band parameter sets grouped by 3-byte hex profile-level-id for level-downgrade negotiation.
    #[wire(domain = Structure)]
    pub sprop_level_parameter_sets: Vec<([u8; 3], Vec<String>)>,
    /// Unrecognized fmtp parameter values preserved in encounter order during parsing.
    #[wire(domain = Opaque)]
    pub unknown: Vec<String>,
}

impl std::fmt::Debug for RtpH264Fmtp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtpH264Fmtp")
            .field("fmt", &self.fmt)
            .field("profile_level_id", &self.profile_level_id)
            .field("packetization_mode", &self.packetization_mode)
            .field("sprop_parameter_sets", &self.sprop_parameter_sets)
            .field("level_set_count", &self.sprop_level_parameter_sets.len())
            .field("extension_count", &self.unknown.len())
            .finish_non_exhaustive()
    }
}

impl TryFrom<&RtpH264Fmtp> for AvcDecoderConfigurationRecord {
    type Error = H264SDPError;
    fn try_from(value: &RtpH264Fmtp) -> Result<Self, Self::Error> {
        let required = |field: &'static str, value: Option<u8>| {
            value.ok_or(H264SDPError::MissingDecoderField(field))
        };
        let params = value.sprop_parameter_sets.as_ref();
        Self::try_from_parameter_sets(
            [
                required("profile_idc", value.get_profile_idc())?,
                required("profile_compatibility", value.get_profile_compatibility())?,
                required("level_idc", value.get_level_idc())?,
            ],
            params.map_or(&[], |p| p.sps.as_slice()),
            params.map_or(&[], |p| p.pps.as_slice()),
        )
        .ctx(H264SDPError::BuildDecoderConfig, |e| {
            frame!("h264.build_avcc", payload_type = value.fmt).with_reason(e.diagnostic())
        })
    }
}

impl RtpH264Fmtp {
    pub fn new() -> Self {
        Self::default()
    }

    fn effective_profile(&self) -> Option<RtpH264FmtpProfileLevelId> {
        self.profile_level_id.or_else(|| {
            self.sprop_parameter_sets
                .as_ref()?
                .primary_sps()
                .map(Into::into)
        })
    }

    pub fn get_profile_idc(&self) -> Option<u8> {
        Some(self.effective_profile()?.profile_idc)
    }

    pub fn get_profile_compatibility(&self) -> Option<u8> {
        let bytes: [u8; 3] = self.effective_profile()?.into();
        Some(bytes[1])
    }

    pub fn get_level_idc(&self) -> Option<u8> {
        Some(self.effective_profile()?.level_idc)
    }
}

impl TryFrom<&sdp_formats::attributes::fmtp::FormatParameters> for RtpH264Fmtp {
    type Error = SDPError;
    fn try_from(
        value: &sdp_formats::attributes::fmtp::FormatParameters,
    ) -> Result<Self, Self::Error> {
        let mut result: Self = value
            .params
            .parse::<Self>()
            .ctx(SDPError::ParseExtension, |e| {
                frame!(
                    "sdp.parse_extension",
                    attribute = "h264.fmtp",
                    pt = value.fmt
                )
                .with_reason(e.diagnostic())
            })?;
        result.fmt = value.fmt;
        Ok(result)
    }
}

impl From<RtpH264Fmtp> for sdp_formats::attributes::fmtp::FormatParameters {
    fn from(value: RtpH264Fmtp) -> Self {
        Self {
            fmt: value.fmt,
            params: format!("{}", value),
        }
    }
}

impl SdpAttributeExtension for RtpH264Fmtp {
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
            sdp_formats::attributes::SDPAttribute::Fmtp(fmtp) => Self::try_from(fmtp),
            _ => Err(sdp_formats::errors::SDPError::UnexpectedAttribute(
                Self::attr_name(),
            )),
        }
    }

    fn value(&self) -> Option<String> {
        Some(format!("{} {}", self.fmt, self))
    }
}
