//! RFC 9328 §§7.2–7.3 media parameters. Parsing a declaration does not
//! imply that its operating point, level, or interleaving can be negotiated.

use std::{
    fmt,
    num::{NonZeroU16, NonZeroU32},
    str::FromStr,
};

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use bytes::{Buf, Bytes};
use codec_vvc::{
    VvcConfig, VvcGeneralConstraints, VvcNalUnit, VvcNaluHeader, VvcNaluType, VvcProfileTierLevel,
};
use wire_codec::{
    BitRead, ByteCursor, ByteReader, DelimitedFields, FieldSpec, StructSchema, TextCursor,
    TextFieldError, TextInspect, WireCodecError, WireDecode, WireEncode, WireInspect, WireSchema,
};
use yams_diagnostics::{Diagnostic, ResultExt, frame, reason};

use super::{VvcDonMode, check_count, check_header};
use crate::{
    codec::fmtp,
    errors::{RtpError, RtpResult},
    packet::sequencer::ReassemblyBudget,
};

const DEFAULT_LEVEL: u8 = 51;
const DEFAULT_PROFILE: u8 = 1;
const MAX_PROFILE_ID: u8 = 127;
const MAX_SUBLAYER: u8 = 6;
const MAX_OLS: u16 = 256;
const MAX_DON_DIFF: u16 = 32_767;
// Bound decoded parameter data before allocating Base64 output or NAL tables.
const MAX_FMTP_BYTES: usize = 1 << 20;

pub(super) fn parameter_sets(config: &VvcConfig) -> impl Iterator<Item = &VvcNalUnit> {
    config
        .vps()
        .into_iter()
        .chain([config.sps(), config.pps()])
        .chain(config.aps())
}

pub(super) fn prefix_sets(config: &VvcConfig) -> impl Iterator<Item = &VvcNalUnit> {
    parameter_sets(config).filter(|set| set.header().nal_unit_type != VvcNaluType::SuffixApsNut)
}

/// Checked receiver limits for RFC 9328 §§6–7. The mode bit alone cannot
/// configure a de-packetizer. The sender must also specify both limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcInterleaving {
    max_don_diff: NonZeroU16,
    depack_buf_bytes: NonZeroU32,
}

impl VvcInterleaving {
    pub fn max_don_diff(self) -> u16 {
        self.max_don_diff.get()
    }

    pub fn depack_buf_bytes(self) -> usize {
        self.depack_buf_bytes.get() as usize
    }
}

/// A local RFC 9328 sending policy. The default uses decoding order and
/// omits DONL. A receiver can support more policies than this sender.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VvcSendMode(Option<NonZeroU32>);

impl VvcSendMode {
    pub const IN_ORDER: Self = Self(None);
    // The first slice crosses exactly one adjacent prefix NAL.
    const SLICE_FIRST_DIFF: u16 = 1;

    /// Start the first slice (including its entire FU train) one NAL early.
    /// Its preceding prefix travels separately. Earlier parameter sets and
    /// later NALs remain eligible for aggregation in decoding order.
    pub fn slice_first(depack_buf_bytes: u32) -> RtpResult<Self> {
        // At least the adjacent pair must fit in the receiver's buffer.
        let min = 2 * VvcNaluHeader::LEN;
        if !(min..=ReassemblyBudget::MAX_BYTES).contains(&(depack_buf_bytes as usize)) {
            return Err(RtpError::payload_field(
                RtpVvcFmtp::F.sprop_depack_buf_bytes.descriptor().name,
                depack_buf_bytes as usize,
                min,
                ReassemblyBudget::MAX_BYTES,
            ));
        }
        Ok(Self(NonZeroU32::new(depack_buf_bytes)))
    }

    /// Resolve local packetization from the exact declaration used for SDP.
    pub fn from_interleaving(limits: Option<VvcInterleaving>) -> RtpResult<Self> {
        match limits {
            None => Ok(Self::IN_ORDER),
            Some(limits) if limits.max_don_diff() == Self::SLICE_FIRST_DIFF => {
                Self::slice_first(limits.depack_buf_bytes.get())
            }
            Some(_) => Err(RtpError::VvcInterleavingUnsupported),
        }
    }

    pub fn depack_buf_bytes(self) -> Option<usize> {
        self.0.map(|bytes| bytes.get() as usize)
    }

    pub(super) fn check_config(self, config: &VvcConfig) -> RtpResult<()> {
        if let Some(capacity) = self.depack_buf_bytes() {
            // The first AU sends at least SPS, PPS and the slice. At each
            // insertion after the first, §6 retains the greatest-DON NAL.
            // Any of these mandatory sets must fit with at least one header.
            for set in prefix_sets(config) {
                let required = set.encoded_len().saturating_add(VvcNaluHeader::LEN);
                if required > capacity {
                    return Err(RtpError::VvcDepackBufferTooSmall {
                        required,
                        declared: capacity,
                    });
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "vvc_interop_constraints", spec = media_standards::RFC9328, syntax = "7.2")]
#[wire_scope(ptl, doc = "PTL flags and byte-aligned general_constraints_info().")]
pub struct VvcInteropConstraints {
    /// Original PTL constraint bytes for re-emission, including reserved bits.
    encoded: Bytes,
    #[wire(skip)]
    frame_only: bool,
    #[wire(skip)]
    multilayer: bool,
    #[wire(skip)]
    general: Option<VvcGeneralConstraints>,
}

impl fmt::Debug for VvcInteropConstraints {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VvcInteropConstraints")
            .field("frame_only", &self.frame_only)
            .field("multilayer", &self.multilayer)
            .field("general", &self.general)
            .finish_non_exhaustive()
    }
}

impl VvcInteropConstraints {
    pub fn frame_only(&self) -> bool {
        self.frame_only
    }
    pub fn multilayer(&self) -> bool {
        self.multilayer
    }
    pub fn general(&self) -> Option<&VvcGeneralConstraints> {
        self.general.as_ref()
    }
}

impl WireInspect for VvcInteropConstraints {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> RtpResult<Self> {
        let len = c.remaining();
        let (encoded, (frame_only, multilayer, general)) =
            c.sub_bytes_with_raw(Self::F.encoded, len, |sub| {
                sub.msb_bits(Self::F.ptl, len, |b| {
                    let values = VvcProfileTierLevel::decode_constraints(b)?;
                    let trailing = b.available_bits_up_to(len * 8);
                    if trailing != 0 {
                        return Err(RtpError::Wire(WireCodecError::TrailingBytes(trailing / 8)));
                    }
                    Ok(values)
                })
            })?;
        Ok(Self {
            encoded,
            frame_only,
            multilayer,
            general,
        })
    }
}

impl WireDecode for VvcInteropConstraints {
    type Error = RtpError;
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> RtpResult<Self> {
        Self::decode_wire(reader)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "vvc_fmtp", spec = media_standards::RFC9328, syntax = "7.3", semantics = "7.2")]
#[wire_transient(
    list_separator,
    doc = "Comma separating Base64 entries in the same parameter."
)]
pub struct RtpVvcFmtp {
    /// Explicit general_profile_idc. Main 10 is inferred when absent.
    #[wire(rename = "profile-id")]
    pub profile_id: Option<u8>,
    /// Explicit general_tier_flag (0 main, 1 high).
    #[wire(rename = "tier-flag")]
    pub tier_flag: Option<bool>,
    /// Additional 32-bit profile identifiers, sent without Base64 padding.
    #[wire(rename = "sub-profile-id")]
    pub sub_profile_id: Vec<u32>,
    /// PTL constraint flags and general_constraints_info().
    #[wire(rename = "interop-constraints")]
    pub interop_constraints: Option<VvcInteropConstraints>,
    /// Explicit general_level_idc.
    #[wire(rename = "level-id")]
    pub level_id: Option<u8>,
    /// Highest temporal sublayer sent.
    #[wire(rename = "sprop-sublayer-id")]
    pub sprop_sublayer_id: Option<u8>,
    /// Sender output layer set index.
    #[wire(rename = "sprop-ols-id")]
    pub sprop_ols_id: Option<u16>,
    /// Highest temporal sublayer requested.
    #[wire(rename = "recv-sublayer-id")]
    pub recv_sublayer_id: Option<u8>,
    /// Receiver output layer set index.
    #[wire(rename = "recv-ols-id")]
    pub recv_ols_id: Option<u16>,
    /// Receiver level above the default level.
    #[wire(rename = "max-recv-level-id")]
    pub max_recv_level_id: Option<u8>,
    /// Decoding capability information NAL unit.
    #[wire(rename = "sprop-dci")]
    pub sprop_dci: Option<VvcNalUnit>,
    /// Video parameter sets sent out of band.
    #[wire(rename = "sprop-vps")]
    pub sprop_vps: Vec<VvcNalUnit>,
    /// Sequence parameter sets sent out of band.
    #[wire(rename = "sprop-sps")]
    pub sprop_sps: Vec<VvcNalUnit>,
    /// Picture parameter sets sent out of band.
    #[wire(rename = "sprop-pps")]
    pub sprop_pps: Vec<VvcNalUnit>,
    /// Prefix or suffix SEI NAL units.
    #[wire(rename = "sprop-sei")]
    pub sprop_sei: Vec<VvcNalUnit>,
    /// Maximum processing rate. Level-specific limits require the chosen operating point.
    #[wire(rename = "max-lsr", unit = "luma samples per second")]
    pub max_lsr: Option<u64>,
    /// Maximum picture rate advertised by the receiver.
    #[wire(rename = "max-fps", unit = "pictures per 100 seconds")]
    pub max_fps: Option<NonZeroU32>,
    /// Maximum reordering distance. Zero or absent means decoding order.
    #[wire(rename = "sprop-max-don-diff")]
    pub sprop_max_don_diff: Option<u16>,
    /// Required de-packetization buffer size.
    #[wire(rename = "sprop-depack-buf-bytes", unit = "bytes")]
    pub sprop_depack_buf_bytes: Option<u32>,
    /// Available receiver buffer size.
    #[wire(rename = "depack-buf-cap", unit = "bytes")]
    pub depack_buf_cap: Option<NonZeroU32>,
}

impl RtpVvcFmtp {
    fn check_max_don_diff(value: u16) -> RtpResult<u16> {
        if value > MAX_DON_DIFF {
            return Err(RtpError::payload_field(
                Self::F.sprop_max_don_diff.descriptor().name,
                value,
                0,
                MAX_DON_DIFF.into(),
            ));
        }
        Ok(value)
    }

    /// An RTSP declaration describes the remote sender. Its depack-buf-cap
    /// describes the opposite direction and is ignored (§7.3.4).
    pub fn interleaving(&self) -> RtpResult<Option<VvcInterleaving>> {
        if self.sprop_depack_buf_bytes.unwrap_or_default() as usize > ReassemblyBudget::MAX_BYTES {
            return Err(RtpError::VvcConfiguration(
                "de-packetization buffer exceeds receiver capacity",
            ));
        }
        let Some(max_don_diff) = self.sprop_max_don_diff.and_then(NonZeroU16::new) else {
            return Ok(None);
        };
        Self::check_max_don_diff(max_don_diff.get())?;
        let depack_buf_bytes = self
            .sprop_depack_buf_bytes
            .and_then(NonZeroU32::new)
            .ok_or(RtpError::VvcConfiguration(
                "missing de-packetization buffer",
            ))?;
        Ok(Some(VvcInterleaving {
            max_don_diff,
            depack_buf_bytes,
        }))
    }

    pub fn don_mode(&self) -> VvcDonMode {
        if self.sprop_max_don_diff.unwrap_or_default() == 0 {
            VvcDonMode::InOrder
        } else {
            VvcDonMode::Donl
        }
    }

    pub fn effective_profile_id(&self) -> u8 {
        self.profile_id.unwrap_or(DEFAULT_PROFILE)
    }
    pub fn effective_level_id(&self) -> u8 {
        self.level_id.unwrap_or(DEFAULT_LEVEL)
    }
    pub fn effective_tier_flag(&self) -> bool {
        self.tier_flag.unwrap_or_default()
    }
}

fn invalid(field: FieldSpec, root: &str, value: &str) -> RtpResult<()> {
    Err(TextFieldError::invalid(field, root, value)).ctx(RtpError::VvcFmtpError, |err| {
        frame!("rtp.vvc_parameter", field = field.descriptor().name).with_reason(err.diagnostic())
    })
}

fn base64_value(field: FieldSpec, token: &str, padded: bool) -> RtpResult<Bytes> {
    let engine = if padded { &STANDARD } else { &STANDARD_NO_PAD };
    engine
        .decode(token)
        .map(Bytes::from)
        .ctx(RtpError::VvcFmtpError, |_| {
            frame!(
                "rtp.vvc_parameter",
                field = field.descriptor().name,
                bytes = token.len()
            )
            .with_reason(reason!("rtp.invalid_base64"))
        })
}

fn parameter_list<'a, C: TextCursor<'a>>(
    c: &mut C,
    value: &'a str,
    field: FieldSpec,
    allowed: &[VvcNaluType],
    single: bool,
) -> RtpResult<Vec<VvcNalUnit>> {
    let root = c.root_str();
    let mut list = DelimitedFields::new(value, ',', RtpVvcFmtp::F.list_separator);
    let mut units = Vec::new();
    while let Some(entry) = list.next(c) {
        let index = units.len();
        let raw = c.try_map_str_indexed(field, index as u32, entry, |s| {
            check_count(index + 1)?;
            if (single && index != 0) || s.is_empty() {
                invalid(field, root, s)?;
            }
            let raw = base64_value(field, s, true)?;
            let unit =
                VvcNalUnit::decode_exact(raw.clone()).ctx(RtpError::VvcFmtpError, |err| {
                    frame!("rtp.vvc_parameter", field = field.descriptor().name, index)
                        .with_reason(err.diagnostic())
                })?;
            check_header(unit.header())?;
            if !allowed.contains(&unit.header().nal_unit_type) {
                invalid(field, root, s)?;
            }
            units.push(unit);
            Ok::<_, RtpError>(raw)
        })?;
        if C::TRACING {
            c.attach_decoded_to_last(
                "base64_vvc_nal",
                raw.clone(),
                VvcNalUnit::inspect_bytes(raw).tree,
            );
        }
    }
    Ok(units)
}

impl TextInspect for RtpVvcFmtp {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> RtpResult<Self> {
        let f = &Self::F;
        let root = c.root_str();
        let len = c.remaining_str().len();
        if len > MAX_FMTP_BYTES {
            return Err(RtpError::payload_field(
                "vvc.fmtp_bytes",
                len,
                0,
                MAX_FMTP_BYTES,
            ));
        }
        let mut out = Self::default();
        let mut don_diff = None;
        fmtp::decode(c, RtpError::VvcFmtpError, |c, p| {
            // The schema is the sole spelling table for both the parser and writer.
            macro_rules! parameter {
                ($field:ident, $seen:expr, $parse:expr) => {
                    if p.is(f.$field.descriptor().name) {
                        if $seen || p.value().is_empty() {
                            return c
                                .try_map_str(f.$field, p.value(), |s| invalid(f.$field, root, s));
                        }
                        out.$field = $parse;
                        return Ok(());
                    }
                };
            }
            macro_rules! optional {
                ($field:ident, $parse:expr) => {
                    parameter!($field, out.$field.is_some(), Some($parse));
                };
            }
            macro_rules! bounded {
                ($field:ident, $ty:ty, $max:expr) => {
                    optional!(
                        $field,
                        p.number(c, f.$field, |n: $ty| {
                            if n > $max {
                                Err(RtpError::payload_field(
                                    f.$field.descriptor().name,
                                    n,
                                    0,
                                    usize::from($max),
                                ))
                            } else {
                                Ok(n)
                            }
                        })?
                    );
                };
            }
            bounded!(profile_id, u8, MAX_PROFILE_ID);
            optional!(tier_flag, p.boolean(c, f.tier_flag)?);
            optional!(level_id, p.number(c, f.level_id, Ok::<u8, RtpError>)?);
            bounded!(sprop_sublayer_id, u8, MAX_SUBLAYER);
            bounded!(recv_sublayer_id, u8, MAX_SUBLAYER);
            bounded!(sprop_ols_id, u16, MAX_OLS);
            bounded!(recv_ols_id, u16, MAX_OLS);
            optional!(
                max_recv_level_id,
                p.number(c, f.max_recv_level_id, Ok::<u8, RtpError>)?
            );
            optional!(sprop_max_don_diff, {
                don_diff = Some(p.value());
                p.number(c, f.sprop_max_don_diff, Self::check_max_don_diff)?
            });
            optional!(
                sprop_depack_buf_bytes,
                p.number(c, f.sprop_depack_buf_bytes, Ok::<u32, RtpError>)?
            );
            optional!(depack_buf_cap, p.positive(c, f.depack_buf_cap)?);
            optional!(max_fps, p.positive(c, f.max_fps)?);
            optional!(
                max_lsr,
                p.number(c, f.max_lsr, |n: u64| {
                    if n == 0 {
                        Err(RtpError::payload_field("max-lsr", 0usize, 1, usize::MAX))
                    } else {
                        Ok(n)
                    }
                })?
            );
            parameter!(sub_profile_id, !out.sub_profile_id.is_empty(), {
                let mut list = DelimitedFields::new(p.value(), ',', f.list_separator);
                let mut ids = Vec::new();
                while let Some(entry) = list.next(c) {
                    let index = ids.len();
                    ids.push(c.try_map_str_indexed(
                        f.sub_profile_id,
                        index as u32,
                        entry,
                        |s| {
                            if index >= u8::MAX as usize || s.len() != 6 {
                                invalid(f.sub_profile_id, root, s)?;
                            }
                            let raw = base64_value(f.sub_profile_id, s, false)?;
                            let bytes = <[u8; 4]>::try_from(raw.as_ref()).map_err(|_| {
                                RtpError::payload_field("sub-profile-id", raw.len(), 4, 4)
                            })?;
                            Ok::<_, RtpError>(u32::from_be_bytes(bytes))
                        },
                    )?);
                }
                ids
            });
            optional!(interop_constraints, {
                let mut parsed = None;
                let raw = c.try_map_str(f.interop_constraints, p.value(), |s| {
                    let raw = base64_value(f.interop_constraints, s, true)?;
                    parsed = Some(VvcInteropConstraints::decode_exact(raw.clone())?);
                    Ok::<_, RtpError>(raw)
                })?;
                if C::TRACING {
                    c.attach_decoded_to_last(
                        "base64_vvc_constraints",
                        raw.clone(),
                        VvcInteropConstraints::inspect_bytes(raw).tree,
                    );
                }
                parsed.expect("successful decoding sets the constraint record")
            });
            parameter!(
                sprop_dci,
                out.sprop_dci.is_some(),
                parameter_list(c, p.value(), f.sprop_dci, &[VvcNaluType::DciNut], true)?.pop()
            );
            macro_rules! nalus {
                ($field:ident, $($kind:ident),+) => {
                    parameter!($field, !out.$field.is_empty(), parameter_list(c, p.value(), f.$field, &[$(VvcNaluType::$kind),+], false)?);
                };
            }
            nalus!(sprop_vps, VpsNut);
            nalus!(sprop_sps, SpsNut);
            nalus!(sprop_pps, PpsNut);
            nalus!(sprop_sei, PrefixSeiNut, SuffixSeiNut);
            // RFC 9328 §7.3 mandates ignoring unspecified parameters.
            p.unknown(c);
            Ok(())
        })?;
        if let Some(token) = don_diff
            && out.don_mode() == VvcDonMode::Donl
            && out.sprop_depack_buf_bytes.unwrap_or_default() == 0
        {
            let field = f.sprop_max_don_diff;
            invalid(field, root, token).inspect_err(|err| {
                c.inspect_with_tracer(|reader| {
                    if let Some(range) =
                        wire_codec::subslice_byte_range(root.as_bytes(), token.as_bytes())
                    {
                        reader.invalidate_field_at(field, range.start, err);
                    }
                });
            })?;
        }
        Ok(out)
    }
}

impl FromStr for RtpVvcFmtp {
    type Err = RtpError;
    fn from_str(s: &str) -> RtpResult<Self> {
        Self::parse_text(s)
    }
}

impl fmt::Display for RtpVvcFmtp {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let f = &Self::F;
        let mut separator = "";
        let mut write = |field: FieldSpec, value: &dyn fmt::Display| {
            write!(out, "{separator}{}={value}", field.descriptor().name)?;
            separator = ";";
            Ok::<_, fmt::Error>(())
        };
        macro_rules! number {
            ($($field:ident),+) => {
                $(if let Some(n) = self.$field { write(f.$field, &n)?; })+
            };
        }
        number!(profile_id);
        if let Some(tier) = self.tier_flag {
            write(f.tier_flag, &u8::from(tier))?;
        }
        if !self.sub_profile_id.is_empty() {
            let ids = self
                .sub_profile_id
                .iter()
                .map(|n| STANDARD_NO_PAD.encode(n.to_be_bytes()))
                .collect::<Vec<_>>();
            write(f.sub_profile_id, &ids.join(","))?;
        }
        if let Some(constraints) = &self.interop_constraints {
            write(
                f.interop_constraints,
                &STANDARD.encode(&constraints.encoded),
            )?;
        }
        number!(
            level_id,
            sprop_sublayer_id,
            sprop_ols_id,
            recv_sublayer_id,
            recv_ols_id,
            max_recv_level_id
        );
        for (field, units) in [
            (f.sprop_dci, self.sprop_dci.as_slice()),
            (f.sprop_vps, self.sprop_vps.as_slice()),
            (f.sprop_sps, self.sprop_sps.as_slice()),
            (f.sprop_pps, self.sprop_pps.as_slice()),
            (f.sprop_sei, self.sprop_sei.as_slice()),
        ] {
            if !units.is_empty() {
                let entries = units
                    .iter()
                    .map(|unit| {
                        unit.encode_to_bytes()
                            .map(|raw| STANDARD.encode(raw))
                            .map_err(|_| fmt::Error)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                write(field, &entries.join(","))?;
            }
        }
        number!(
            max_lsr,
            max_fps,
            sprop_max_don_diff,
            sprop_depack_buf_bytes,
            depack_buf_cap
        );
        Ok(())
    }
}

fn profile(config: &codec_vvc::VvcConfig) -> RtpResult<&VvcProfileTierLevel> {
    config
        .sequence()
        .prefix
        .profile_tier_level
        .as_deref()
        .ok_or(RtpError::VvcConfiguration(
            "missing single-layer profile-tier-level",
        ))
}

impl TryFrom<&codec_vvc::VvcConfig> for RtpVvcFmtp {
    type Error = RtpError;

    fn try_from(config: &codec_vvc::VvcConfig) -> RtpResult<Self> {
        Self::from_config(config, VvcSendMode::IN_ORDER)
    }
}

impl RtpVvcFmtp {
    /// Derive both the operating point and the sender's order declaration.
    pub fn from_config(config: &codec_vvc::VvcConfig, mode: VvcSendMode) -> RtpResult<Self> {
        mode.check_config(config)?;
        let ptl = profile(config)?;
        if ptl.ptl_multilayer_enabled_flag {
            return Err(RtpError::VvcConfiguration("multilayer profile"));
        }
        let constraints = VvcInteropConstraints::decode_exact(ptl.encode_constraints()?)?;
        let params = Self {
            profile_id: Some(ptl.general_profile_idc),
            tier_flag: Some(ptl.general_tier_flag),
            sub_profile_id: ptl.general_sub_profile_idc.clone(),
            interop_constraints: Some(constraints),
            level_id: Some(ptl.general_level_idc),
            sprop_vps: config.vps().cloned().into_iter().collect(),
            sprop_sps: vec![config.sps().clone()],
            sprop_pps: vec![config.pps().clone()],
            sprop_max_don_diff: Some(if mode.0.is_some() {
                VvcSendMode::SLICE_FIRST_DIFF
            } else {
                0
            }),
            sprop_depack_buf_bytes: mode.0.map(NonZeroU32::get),
            ..Self::default()
        };
        // APS are not SDP parameters in RFC 9328. The packetizer places
        // required adaptation parameter sets in-band before the picture.
        if params.to_string().len() > MAX_FMTP_BYTES {
            return Err(RtpError::VvcConfiguration(
                "parameter sets exceed the SDP budget",
            ));
        }
        Ok(params)
    }

    /// Bind when receiver capabilities are meaningful. This implementation
    /// does not negotiate a receiver-selected layer, level or rate.
    pub fn to_video_config(&self) -> RtpResult<Option<codec_vvc::VvcConfig>> {
        if self.recv_ols_id.is_some() || self.recv_sublayer_id.is_some() {
            return Err(RtpError::VvcConfiguration(
                "output layer set or sublayer selection",
            ));
        }
        if self.max_recv_level_id.is_some() || self.max_lsr.is_some() || self.max_fps.is_some() {
            return Err(RtpError::VvcConfiguration(
                "receiver-specific level or rate selection",
            ));
        }
        self.to_declarative_video_config()
    }

    /// RFC 9328 §7.3.4: RTSP/SAP declarations describe only the bitstream.
    /// Retain all six receiver parameters for inspection and re-encoding,
    /// but never apply them to a declarative track.
    pub fn to_declarative_video_config(&self) -> RtpResult<Option<codec_vvc::VvcConfig>> {
        self.declarative_binding().map(|(config, _)| config)
    }

    /// Bind the operating point and the receive window from the same fmtp.
    pub fn declarative_binding(
        &self,
    ) -> RtpResult<(Option<codec_vvc::VvcConfig>, Option<VvcInterleaving>)> {
        Ok((self.declared_config()?, self.interleaving()?))
    }

    fn declared_config(&self) -> RtpResult<Option<codec_vvc::VvcConfig>> {
        if self.sprop_ols_id.is_some()
            || self.sprop_sublayer_id.is_some_and(|id| id != MAX_SUBLAYER)
        {
            return Err(RtpError::VvcConfiguration(
                "output layer set or sublayer selection",
            ));
        }
        if self
            .interop_constraints
            .as_ref()
            .is_some_and(|c| c.multilayer)
        {
            return Err(RtpError::VvcConfiguration("multilayer profile"));
        }
        if self.sprop_dci.is_some() || !self.sprop_sei.is_empty() {
            return Err(RtpError::VvcConfiguration("out-of-band DCI or SEI"));
        }
        if self.sprop_vps.is_empty() && self.sprop_sps.is_empty() && self.sprop_pps.is_empty() {
            // None carries only the RFC 9328 §7.2 defaults into the receiver.
            // Never discard an explicit operating point that requires an SPS.
            if self.effective_profile_id() != DEFAULT_PROFILE
                || self.effective_tier_flag()
                || self.effective_level_id() != DEFAULT_LEVEL
                || !self.sub_profile_id.is_empty()
                || self
                    .interop_constraints
                    .as_ref()
                    .is_some_and(|c| !c.frame_only || c.general.is_some())
            {
                return Err(RtpError::VvcConfiguration(
                    "non-default operating point without an SPS",
                ));
            }
            return Ok(None);
        }
        let ([sps], [pps]) = (self.sprop_sps.as_slice(), self.sprop_pps.as_slice()) else {
            return Err(RtpError::VvcConfiguration("expected one SPS and one PPS"));
        };
        if self.sprop_vps.len() > 1 {
            return Err(RtpError::VvcConfiguration("multiple video parameter sets"));
        }
        let config = codec_vvc::VvcConfig::try_new(
            self.sprop_vps.first().cloned(),
            sps.clone(),
            pps.clone(),
        )?;
        let ptl = profile(&config)?;
        let (frame_only, multilayer, general) = self
            .interop_constraints
            .as_ref()
            .map_or((true, false, None), |c| {
                (c.frame_only, c.multilayer, c.general.as_ref())
            });
        if self.effective_profile_id() != ptl.general_profile_idc
            || self.effective_tier_flag() != ptl.general_tier_flag
            || self.effective_level_id() != ptl.general_level_idc
            || self.sub_profile_id != ptl.general_sub_profile_idc
            || frame_only != ptl.ptl_frame_only_constraint_flag
            || multilayer != ptl.ptl_multilayer_enabled_flag
            || general != ptl.constraints.as_ref()
        {
            return Err(RtpError::VvcConfiguration(
                "SDP contradicts SPS profile-tier-level",
            ));
        }
        Ok(Some(config))
    }
}

/// A later in-band SPS may lower the level, but cannot widen the signalled
/// operating point. Without out-of-band sets the RFC 9328 §7.2 defaults apply.
pub(super) fn check_inband_profile(
    announced: Option<&codec_vvc::VvcConfig>,
    actual: &codec_vvc::VvcConfig,
) -> RtpResult<()> {
    let ptl = profile(actual)?;
    let allowed = if let Some(config) = announced {
        let expected = profile(config)?;
        ptl.general_profile_idc == expected.general_profile_idc
            && ptl.general_tier_flag == expected.general_tier_flag
            && ptl.general_level_idc <= expected.general_level_idc
            && ptl.general_sub_profile_idc == expected.general_sub_profile_idc
            && ptl.ptl_frame_only_constraint_flag == expected.ptl_frame_only_constraint_flag
            && ptl.constraints == expected.constraints
    } else {
        ptl.general_profile_idc == DEFAULT_PROFILE
            && !ptl.general_tier_flag
            && ptl.general_level_idc <= DEFAULT_LEVEL
            && ptl.general_sub_profile_idc.is_empty()
            && ptl.ptl_frame_only_constraint_flag
            && ptl.constraints.is_none()
    };
    if !allowed || ptl.ptl_multilayer_enabled_flag {
        return Err(RtpError::VvcConfiguration(
            "in-band SPS exceeds the negotiated profile-tier-level",
        ));
    }
    Ok(())
}
