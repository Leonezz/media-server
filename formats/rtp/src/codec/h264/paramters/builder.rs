use base64::Engine;
use codec_common::video::H264VideoConfig;
use codec_h264::{errors::H264CodecError, nalu::NalUnit, pps::Pps, sps::Sps};
use wire_codec::WireEncode;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::codec::h264::paramters::{
    errors::{H264SDPError, H264SDPResult},
    packetization_mode::PacketizationMode,
    profile_level_id::RtpH264FmtpProfileLevelId,
    rfc6184::{RtpH264Fmtp, SpropParameterSets},
};

#[derive(Default)]
pub struct RtpH264FmtpBuilder(RtpH264Fmtp);

impl RtpH264FmtpBuilder {
    pub fn new() -> Self {
        Default::default()
    }

    fn add_set(
        &mut self,
        kind: &'static str,
        nalu: Result<NalUnit, H264CodecError>,
    ) -> H264SDPResult<&mut SpropParameterSets> {
        let sets = self.0.sprop_parameter_sets.get_or_insert_default();
        let bytes =
            nalu.and_then(|n| n.encode_to_bytes())
                .ctx(H264SDPError::EncodeParameterSet, |e| {
                    frame!("h264.encode_sprop", kind, index = sets.raw.len())
                        .with_reason(e.diagnostic())
                })?;
        sets.raw
            .push(base64::prelude::BASE64_STANDARD.encode(bytes));
        Ok(sets)
    }

    pub fn sps(mut self, sps: Sps) -> H264SDPResult<Self> {
        let profile = RtpH264FmtpProfileLevelId::from(&sps);
        let sets = self.add_set("sps", sps.try_to_nalu())?;
        sets.sps = Some(sps);
        self.0.profile_level_id = Some(profile);
        Ok(self)
    }

    pub fn pps(mut self, pps: Pps) -> H264SDPResult<Self> {
        let sets = self.add_set("pps", pps.try_to_nalu())?;
        sets.pps = Some(pps);
        Ok(self)
    }

    pub fn max_recv_level(mut self, value: [u8; 2]) -> Self {
        self.0.max_recv_level = Some(value);
        self
    }

    pub fn packetization_mode(mut self, mode: PacketizationMode) -> Self {
        self.0.packetization_mode = Some(mode);
        self
    }

    pub fn sprop_deint_buf_req(mut self, req: u64) -> Self {
        self.0.sprop_deint_buf_req = Some(req);
        self
    }

    pub fn sprop_interleaving_depth(mut self, depth: u16) -> Self {
        self.0.sprop_interleaving_depth = Some(depth);
        self
    }

    pub fn sprop_max_don_diff(mut self, diff: u16) -> Self {
        self.0.sprop_max_don_diff = Some(diff);
        self
    }

    pub fn build(self) -> RtpH264Fmtp {
        self.0
    }
}

impl TryFrom<&H264VideoConfig> for RtpH264FmtpBuilder {
    type Error = H264SDPError;

    fn try_from(value: &H264VideoConfig) -> H264SDPResult<Self> {
        let mut builder = Self::new();
        if let Some(record) = &value.avc_decoder_configuration_record {
            for set in &record.sequence_parameter_sets {
                builder = builder.sps(set.parameter_set.clone())?;
            }
            for set in &record.picture_parameter_sets {
                builder = builder.pps(set.parameter_set.clone())?;
            }
        } else {
            if let Some(sps) = &value.sps {
                builder = builder.sps(sps.clone())?;
            }
            if let Some(pps) = &value.pps {
                builder = builder.pps(pps.clone())?;
            }
        }
        Ok(builder)
    }
}
