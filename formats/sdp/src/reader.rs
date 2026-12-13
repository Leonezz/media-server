use std::{
    net::{Ipv4Addr, Ipv6Addr},
    str::FromStr,
};

use url::Url;
use wire_codec::{InspectLabel, PlainTextReader, TextCursor};

struct ParsedValue<T>(T);
impl<T> InspectLabel for ParsedValue<T> {}

use crate::{
    attributes::{
        SDPAttribute,
        extension::{NoopSdpExtensionInspector, SdpExtensionInspector},
    },
    errors::{SDPError, SDPResult},
    session::{
        SDPAddrType, SDPBandWidthInformation, SDPBandwidthType, SDPConnectionInformation,
        SDPEncryptionKeys, SDPMediaDescription, SDPMediaLine, SDPMediaProtocol, SDPMediaType,
        SDPNetType, SDPOrigin, SDPRangedPort, SDPRepeatTime, SDPTimeInformation,
        SDPTimeZoneAdjustment, Sdp,
    },
};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum SessionDescriptionReadState {
    #[default]
    Version,
    Origin,
    SessionName,
    SessionInformation,
    SessionUri,
    SessionEmail,
    SessionPhone,
    SessionConnection,
    SessionBandwidth,
    SessionTime,
    SessionKey,
    SessionAttribute,
    MediaField,
    Finished,
}

pub struct SessionDescriptionReader {
    session_description: Sdp,
    read_state: SessionDescriptionReadState,
}

impl SessionDescriptionReader {
    pub fn new() -> Self {
        Self {
            session_description: Default::default(),
            read_state: Default::default(),
        }
    }

    pub fn read_from(self, text: &str) -> SDPResult<Sdp> {
        let mut reader = PlainTextReader::new(text);
        self.read_from_cursor(&mut reader, &NoopSdpExtensionInspector)
    }

    pub fn read_from_cursor<'a, C: TextCursor<'a>>(
        mut self,
        c: &mut C,
        ext: &dyn SdpExtensionInspector,
    ) -> SDPResult<Sdp> {
        let text = c.remaining_str();
        if text.is_empty() {
            return Err(SDPError::InvalidPayload(format!(
                "payload is empty: {}",
                text
            )));
        }

        let mut line_count = 0usize;
        for raw_line in text.split('\n') {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.len() < 3 && raw_line.trim_start().trim_end_matches('\r') != "s= " {
                return Err(SDPError::InvalidPayload(format!(
                    "too short lines found in payload, {}",
                    text
                )));
            }
            line_count += 1;
        }
        if line_count < 4 {
            return Err(SDPError::InvalidPayload(format!(
                "too few lines: {}, {}",
                line_count, text
            )));
        }

        let mut session_attr_idx = 0u32;
        let mut media_idx = 0u32;

        loop {
            match self.read_state {
                SessionDescriptionReadState::Version => self.read_version_line(c)?,
                SessionDescriptionReadState::Origin => self.read_origin_line(c)?,
                SessionDescriptionReadState::SessionName => self.read_session_name_line(c)?,
                SessionDescriptionReadState::SessionInformation => {
                    self.read_session_information_line(c)?;
                }
                SessionDescriptionReadState::SessionUri => self.read_session_uri_line(c)?,
                SessionDescriptionReadState::SessionEmail => self.read_session_email_line(c)?,
                SessionDescriptionReadState::SessionPhone => self.read_session_phone_line(c)?,
                SessionDescriptionReadState::SessionConnection => {
                    self.read_session_connection_line(c)?;
                }
                SessionDescriptionReadState::SessionBandwidth => {
                    self.read_session_bandwidth_line(c)?;
                }
                SessionDescriptionReadState::SessionTime => self.read_session_time_line(c)?,
                SessionDescriptionReadState::SessionKey => self.read_session_key_line(c)?,
                SessionDescriptionReadState::SessionAttribute => {
                    self.read_session_attribute_line(c, ext, session_attr_idx)?;
                    session_attr_idx += 1;
                }
                SessionDescriptionReadState::MediaField => {
                    self.read_media_section(c, ext, media_idx)?;
                    media_idx += 1;
                }
                SessionDescriptionReadState::Finished => break,
            }
        }

        Ok(self.session_description)
    }

    fn expect_prefix<'a>(line: &'a str, expected: &[u8; 2]) -> SDPResult<&'a str> {
        let bytes = line.as_bytes();
        if bytes.len() < 2 || &bytes[..2] != expected {
            let (g0, g1) = (
                bytes.first().copied().unwrap_or(b'?'),
                bytes.get(1).copied().unwrap_or(b'?'),
            );
            return Err(SDPError::SyntaxError(format!(
                "expect line type: {}{}, got: {}{}",
                std::ascii::escape_default(expected[0]),
                std::ascii::escape_default(expected[1]),
                std::ascii::escape_default(g0),
                std::ascii::escape_default(g1),
            )));
        }
        Ok(&line[2..])
    }

    fn peek_prefix<'a, C: TextCursor<'a>>(c: &C) -> Option<[u8; 2]> {
        let line = c.peek_non_empty_trimmed_line()?;
        let b = line.as_bytes();
        if b.len() < 2 {
            return None;
        }
        Some([b[0], b[1]])
    }

    fn next_line_with_prefix<'a, C: TextCursor<'a>>(
        c: &mut C,
        expected: &[u8; 2],
    ) -> SDPResult<(&'a str, &'a str)> {
        let line = c.next_non_empty_trimmed_line().ok_or_else(|| {
            SDPError::InvalidPayload("unexpected EOF while reading SDP line".to_owned())
        })?;
        let val = Self::expect_prefix(line, expected)?;
        Ok((line, val))
    }

    fn transition_session_state<'a, C: TextCursor<'a>>(
        &mut self,
        c: &C,
        expected_types: &[&[u8; 2]],
    ) -> SDPResult<()> {
        let Some(line_type) = Self::peek_prefix(c) else {
            self.read_state = SessionDescriptionReadState::Finished;
            return Ok(());
        };
        if !expected_types.contains(&&line_type) {
            return Err(SDPError::SyntaxError(format!(
                "invalid line type: {}{} in current context",
                std::ascii::escape_default(line_type[0]),
                std::ascii::escape_default(line_type[1])
            )));
        }
        self.read_state = match &line_type {
            b"i=" => SessionDescriptionReadState::SessionInformation,
            b"u=" => SessionDescriptionReadState::SessionUri,
            b"e=" => SessionDescriptionReadState::SessionEmail,
            b"p=" => SessionDescriptionReadState::SessionPhone,
            b"c=" => SessionDescriptionReadState::SessionConnection,
            b"b=" => SessionDescriptionReadState::SessionBandwidth,
            b"t=" => SessionDescriptionReadState::SessionTime,
            b"k=" => SessionDescriptionReadState::SessionKey,
            b"a=" => SessionDescriptionReadState::SessionAttribute,
            b"m=" => SessionDescriptionReadState::MediaField,
            t => {
                return Err(SDPError::SyntaxError(format!(
                    "invalid line type: {}{} in current context",
                    std::ascii::escape_default(t[0]),
                    std::ascii::escape_default(t[1])
                )));
            }
        };
        Ok(())
    }

    fn read_version_line<'a, C: TextCursor<'a>>(&mut self, c: &mut C) -> SDPResult<()> {
        let f = &Sdp::F;
        let (_line, val) = Self::next_line_with_prefix(c, b"v=")?;
        self.session_description.version =
            c.parse_uint_str::<u32, _, _>(f.version, val, |err| {
                SDPError::SyntaxError(format!("parse version failed: {}, {}", val, err))
            })?;
        self.read_state = SessionDescriptionReadState::Origin;
        Ok(())
    }

    fn read_origin_line<'a, C: TextCursor<'a>>(&mut self, c: &mut C) -> SDPResult<()> {
        let f = &Sdp::F;
        let of = &SDPOrigin::F;
        let (line, val) = Self::next_line_with_prefix(c, b"o=")?;
        let origin = c.scope_str(f.origin, line, |oc| {
            let fields: Vec<&'a str> = val.split_whitespace().collect();
            if fields.len() != 6 {
                return Err(SDPError::SyntaxError(format!(
                    "invalid origin line, fields count is not 6: {}",
                    val,
                )));
            }
            let user_name = oc.record_str(of.user_name, fields[0]).to_owned();
            let session_id = oc.parse_uint_str::<u64, _, _>(of.session_id, fields[1], |err| {
                SDPError::SyntaxError(format!("parse session id failed: {}, {}", fields[1], err))
            })?;
            let session_version =
                oc.parse_uint_str::<u64, _, _>(of.session_version, fields[2], |err| {
                    SDPError::SyntaxError(format!(
                        "parse session version failed: {}, {}",
                        fields[2], err
                    ))
                })?;
            let net_type = oc.try_map_str(of.net_type, fields[3], |s| {
                Ok::<_, SDPError>(SDPNetType::from(s))
            })?;
            let addr_type = oc.try_map_str(of.addr_type, fields[4], |s| {
                Ok::<_, SDPError>(SDPAddrType::from(s))
            })?;
            let unicast_address = oc.record_str(of.unicast_address, fields[5]).to_owned();
            Ok(crate::session::SDPOrigin {
                user_name,
                session_id,
                session_version,
                net_type,
                addr_type,
                unicast_address,
            })
        })?;
        self.session_description.origin = origin;
        self.read_state = SessionDescriptionReadState::SessionName;
        Ok(())
    }

    fn read_session_name_line<'a, C: TextCursor<'a>>(&mut self, c: &mut C) -> SDPResult<()> {
        let f = &Sdp::F;
        let remaining = c.remaining_str().trim_start();
        let (_line, val) = Self::next_line_with_prefix(c, b"s=")?;
        // Preserve the RFC 8866 single-space session name and its original span.
        let val = if val.is_empty() && remaining.starts_with("s= ") {
            &remaining[2..3]
        } else {
            val
        };
        self.session_description.session_name = c.record_str(f.session_name, val).to_owned();
        self.transition_session_state(c, &[b"i=", b"u=", b"e=", b"p=", b"c=", b"b=", b"t="])
    }

    fn read_session_information_line<'a, C: TextCursor<'a>>(&mut self, c: &mut C) -> SDPResult<()> {
        let f = &Sdp::F;
        let (_line, val) = Self::next_line_with_prefix(c, b"i=")?;
        self.session_description.session_information =
            Some(c.record_str(f.session_information, val).to_owned());
        self.transition_session_state(c, &[b"u=", b"e=", b"p=", b"c=", b"b=", b"t="])
    }

    fn read_session_uri_line<'a, C: TextCursor<'a>>(&mut self, c: &mut C) -> SDPResult<()> {
        let f = &Sdp::F;
        let (_line, val) = Self::next_line_with_prefix(c, b"u=")?;
        let parsed = c
            .try_map_str(f.uri, val, |v| {
                Url::parse(v).map(ParsedValue).map_err(SDPError::from)
            })?
            .0;
        self.session_description.uri = Some(parsed);
        self.transition_session_state(c, &[b"e=", b"p=", b"c=", b"b=", b"t="])
    }

    fn read_session_email_line<'a, C: TextCursor<'a>>(&mut self, c: &mut C) -> SDPResult<()> {
        let f = &Sdp::F;
        let (_line, val) = Self::next_line_with_prefix(c, b"e=")?;
        let idx = self.session_description.email_address.len() as u32;
        self.session_description
            .email_address
            .push(c.record_str_indexed(f.email_address, idx, val).to_owned());
        self.transition_session_state(c, &[b"e=", b"p=", b"c=", b"b=", b"t="])
    }

    fn read_session_phone_line<'a, C: TextCursor<'a>>(&mut self, c: &mut C) -> SDPResult<()> {
        let f = &Sdp::F;
        let (_line, val) = Self::next_line_with_prefix(c, b"p=")?;
        let idx = self.session_description.phone_number.len() as u32;
        self.session_description
            .phone_number
            .push(c.record_str_indexed(f.phone_number, idx, val).to_owned());
        self.transition_session_state(c, &[b"p=", b"c=", b"b=", b"t="])
    }

    fn parse_connection_info<'a, C: TextCursor<'a>>(
        c: &mut C,
        text: &'a str,
    ) -> SDPResult<SDPConnectionInformation> {
        let cf = &SDPConnectionInformation::F;
        let fields: Vec<&'a str> = text.split_whitespace().collect();
        if fields.len() < 3 {
            return Err(SDPError::SyntaxError(format!(
                "invalid connection information line, too few fields: {}",
                text
            )));
        }

        let net_type = c.try_map_str(cf.net_type, fields[0], |s| {
            Ok::<_, SDPError>(SDPNetType::from(s))
        })?;
        let addr_type = c.try_map_str(cf.addr_type, fields[1], |s| {
            Ok::<_, SDPError>(SDPAddrType::from(s))
        })?;
        let mut result = SDPConnectionInformation {
            net_type,
            addr_type,
            connection_address: Default::default(),
        };

        if !fields[2].contains('/') {
            result.connection_address.address = c.record_str(cf.address, fields[2]).to_owned();
            return Ok(result);
        }
        let addr_parts: Vec<&'a str> = fields[2].split('/').collect();
        if addr_parts.len() < 2 || addr_parts.len() > 3 {
            return Err(SDPError::SyntaxError(format!(
                "invalid connection address field: {}, full line: {}",
                fields[2], text
            )));
        }
        result.connection_address.address = c.record_str(cf.address, addr_parts[0]).to_owned();
        if result
            .connection_address
            .address
            .parse::<Ipv4Addr>()
            .is_ok()
        {
            let ttl = c.parse_uint_str::<u8, _, _>(cf.ttl, addr_parts[1], |err| {
                SDPError::SyntaxError(format!(
                    "parse connection ttl failed: {}, {}",
                    addr_parts[1], err
                ))
            })?;
            result.connection_address.ttl = Some(ttl.into());
            if addr_parts.len() == 3 {
                let number_addr =
                    c.parse_uint_str::<u64, _, _>(cf.range, addr_parts[2], |err| {
                        SDPError::SyntaxError(format!(
                            "parse connection address range failed: {}, {}",
                            addr_parts[2], err
                        ))
                    })?;
                result.connection_address.range = Some(number_addr);
            }
        } else if result
            .connection_address
            .address
            .parse::<Ipv6Addr>()
            .is_ok()
        {
            if addr_parts.len() == 3 {
                return Err(SDPError::SyntaxError(format!(
                    "invalid connection address field: {}, full line: {}",
                    fields[2], text
                )));
            }
            let number_addr = c.parse_uint_str::<u64, _, _>(cf.range, addr_parts[1], |err| {
                SDPError::SyntaxError(format!(
                    "parse connection address range failed: {}, {}",
                    addr_parts[1], err
                ))
            })?;
            result.connection_address.range = Some(number_addr);
        }

        Ok(result)
    }

    fn read_session_connection_line<'a, C: TextCursor<'a>>(&mut self, c: &mut C) -> SDPResult<()> {
        let f = &Sdp::F;
        let (line, val) = Self::next_line_with_prefix(c, b"c=")?;
        let info = c.scope_str(f.connection_information, line, |cc| {
            Self::parse_connection_info(cc, val)
        })?;
        self.session_description.connection_information = Some(info);
        self.transition_session_state(c, &[b"b=", b"t="])
    }

    fn parse_bandwidth<'a, C: TextCursor<'a>>(
        c: &mut C,
        text: &'a str,
    ) -> SDPResult<SDPBandWidthInformation> {
        let bf = &SDPBandWidthInformation::F;
        let parts: Vec<&'a str> = text.split(':').collect();
        if parts.len() != 2 {
            return Err(SDPError::SyntaxError(format!(
                "invalid bandwidth line: {}",
                text
            )));
        }
        let bw_type = c.parse_from_str::<SDPBandwidthType, _, _>(bf.bw_type, parts[0], |e| e)?;
        let bandwidth = c.parse_uint_str::<u64, _, _>(bf.bandwidth, parts[1], |err| {
            SDPError::SyntaxError(format!("parse bandwidth failed: {}, {}", parts[1], err))
        })?;
        Ok(SDPBandWidthInformation { bw_type, bandwidth })
    }

    fn read_session_bandwidth_line<'a, C: TextCursor<'a>>(&mut self, c: &mut C) -> SDPResult<()> {
        let f = &Sdp::F;
        let (line, val) = Self::next_line_with_prefix(c, b"b=")?;
        let idx = self.session_description.bandwidth_information.len() as u32;
        let bw = c.scope_str_indexed(f.bandwidth_information, idx, line, |bc| {
            Self::parse_bandwidth(bc, val)
        })?;
        self.session_description.bandwidth_information.push(bw);
        self.transition_session_state(c, &[b"b=", b"t="])
    }

    fn parse_typed_time(text: &str) -> SDPResult<i64> {
        if text.is_empty() {
            return Err(SDPError::SyntaxError(
                "empty str should not be typed time".to_owned(),
            ));
        }
        const TYPED_TIME_OFFSETS: [char; 4] = ['d', 'h', 'm', 's'];
        let last_char = text.chars().last().unwrap();
        if !TYPED_TIME_OFFSETS.contains(&last_char) {
            return text.parse().map_err(|err| {
                SDPError::SyntaxError(format!("parse time field failed: {}, {}", text, err))
            });
        }

        let unit_number: i64 = text
            .strip_suffix(TYPED_TIME_OFFSETS)
            .unwrap()
            .parse()
            .map_err(|err| {
                SDPError::SyntaxError(format!("parse time unit number failed: {}, {}", text, err))
            })?;

        match last_char {
            'd' => unit_number.checked_mul(86400).ok_or_else(|| {
                SDPError::IntegerOverflow(format!(
                    "multiply {} with {} as i64 overflow",
                    unit_number, 86400
                ))
            }),
            'h' => unit_number.checked_mul(3600).ok_or_else(|| {
                SDPError::IntegerOverflow(format!(
                    "multiply {} with {} as i64 overflow",
                    unit_number, 3600
                ))
            }),
            'm' => unit_number.checked_mul(60).ok_or_else(|| {
                SDPError::IntegerOverflow(format!(
                    "multiply {} with {} as i64 overflow",
                    unit_number, 60
                ))
            }),
            's' => Ok(unit_number),
            _ => unreachable!(),
        }
    }

    fn parse_repeat(text: &str) -> SDPResult<SDPRepeatTime> {
        let repeat_fields: Vec<&str> = text.split_whitespace().collect();
        if repeat_fields.len() < 2 {
            return Err(SDPError::SyntaxError(format!(
                "invalid repeat description line: {}",
                text
            )));
        }
        let mut offsets: Vec<i64> = Vec::with_capacity(repeat_fields.len() - 2);
        for item in &repeat_fields[2..] {
            offsets.push(Self::parse_typed_time(item)?);
        }
        Ok(SDPRepeatTime {
            interval: Self::parse_typed_time(repeat_fields[0])?,
            duration: Self::parse_typed_time(repeat_fields[1])?,
            offsets,
            time_zone_adjustment: Vec::new(),
        })
    }

    fn parse_zone(text: &str) -> SDPResult<Vec<SDPTimeZoneAdjustment>> {
        let zone_fields: Vec<&str> = text.split_whitespace().collect();
        if zone_fields.len() % 2 != 0 {
            return Err(SDPError::SyntaxError(format!(
                "invalid zone line: {}",
                text
            )));
        }
        let mut result: Vec<SDPTimeZoneAdjustment> = Vec::with_capacity(zone_fields.len() / 2);
        for item in zone_fields.chunks(2) {
            let adjust: i64 = item[0].parse().map_err(|err| {
                SDPError::SyntaxError(format!(
                    "parse time zone adjustment failed: {}, {}",
                    item[0], err
                ))
            })?;
            result.push(SDPTimeZoneAdjustment {
                adjustment_time: adjust,
                offset: Self::parse_typed_time(item[1])?,
            });
        }
        Ok(result)
    }

    fn read_session_time_line<'a, C: TextCursor<'a>>(&mut self, c: &mut C) -> SDPResult<()> {
        let f = &Sdp::F;
        let idx = self.session_description.time_information.len() as u32;
        let (t_line, val) = Self::next_line_with_prefix(c, b"t=")?;
        let mut time = c.scope_str_indexed(f.time_information, idx, t_line, |tc| {
            let time_fields: Vec<&'a str> = val.split_whitespace().collect();
            if time_fields.len() != 2 {
                return Err(SDPError::SyntaxError(format!("invalid time line: {}", val)));
            }
            let start_time =
                tc.parse_uint_str::<u64, _, _>(f.start_time, time_fields[0], |err| {
                    SDPError::SyntaxError(format!(
                        "parse start time failed: {}, {}",
                        time_fields[0], err
                    ))
                })?;
            let stop_time = tc.parse_uint_str::<u64, _, _>(f.stop_time, time_fields[1], |err| {
                SDPError::SyntaxError(format!(
                    "parse stop time failed: {}, {}",
                    time_fields[1], err
                ))
            })?;
            Ok(SDPTimeInformation {
                start_time,
                stop_time,
                repeat_times: Vec::new(),
            })
        })?;

        while let Some(next_prefix) = Self::peek_prefix(c) {
            match &next_prefix {
                b"r=" => {
                    let (_r_line, r_val) = Self::next_line_with_prefix(c, b"r=")?;
                    let rep_idx = time.repeat_times.len() as u32;
                    let rep = c
                        .try_map_str_indexed(f.repeat_times, rep_idx, r_val, |rv| {
                            Self::parse_repeat(rv).map(ParsedValue)
                        })?
                        .0;
                    time.repeat_times.push(rep);
                }
                b"z=" => {
                    if time.repeat_times.is_empty() {
                        return Err(SDPError::SyntaxError(
                            "got zone line without time information or repeat lines".to_owned(),
                        ));
                    }
                    if !time
                        .repeat_times
                        .last()
                        .unwrap()
                        .time_zone_adjustment
                        .is_empty()
                    {
                        return Err(SDPError::SyntaxError(
                            "got multiple zone line for one repeat line".to_owned(),
                        ));
                    }
                    let (_z_line, z_val) = Self::next_line_with_prefix(c, b"z=")?;
                    let zone_idx = (time.repeat_times.len() - 1) as u32;
                    let zones = c
                        .try_map_str_indexed(f.time_zones, zone_idx, z_val, |zv| {
                            Self::parse_zone(zv).map(ParsedValue)
                        })?
                        .0;
                    time.repeat_times.last_mut().unwrap().time_zone_adjustment = zones;
                }
                _ => break,
            }
        }

        self.session_description.time_information.push(time);
        self.transition_session_state(c, &[b"t=", b"k=", b"a=", b"m="])
    }

    fn parse_key(text: &str) -> SDPResult<SDPEncryptionKeys> {
        let key_fields: Vec<&str> = text.split(':').collect();
        if key_fields.len() == 1 {
            return Ok(SDPEncryptionKeys {
                method: key_fields[0].to_owned(),
                key: None,
            });
        }
        if key_fields.len() == 2 {
            return Ok(SDPEncryptionKeys {
                method: key_fields[0].to_owned(),
                key: Some(key_fields[1].to_owned()),
            });
        }
        Err(SDPError::SyntaxError(format!("invalid key line: {}", text)))
    }

    fn read_session_key_line<'a, C: TextCursor<'a>>(&mut self, c: &mut C) -> SDPResult<()> {
        let f = &Sdp::F;
        let (_line, val) = Self::next_line_with_prefix(c, b"k=")?;
        let key = c
            .try_map_str(f.encryption_keys, val, |v| {
                Self::parse_key(v).map(ParsedValue)
            })?
            .0;
        self.session_description.encryption_keys = Some(key);
        self.transition_session_state(c, &[b"a=", b"m="])
    }

    fn read_session_attribute_line<'a, C: TextCursor<'a>>(
        &mut self,
        c: &mut C,
        ext: &dyn SdpExtensionInspector,
        attr_idx: u32,
    ) -> SDPResult<()> {
        let f = &Sdp::F;
        let (_line, val) = Self::next_line_with_prefix(c, b"a=")?;
        let attr = c.scope_str_indexed(f.attributes, attr_idx, val, |ac| {
            SDPAttribute::decode_text_with(ac, ext, &|_| None)
        })?;
        self.session_description.attributes.push(attr);
        self.transition_session_state(c, &[b"a=", b"m="])
    }

    /// Find the slice of `rem` covering the current `m=` media section up to (but excluding)
    /// the next `m=` line, and advance `c` past that block.
    fn take_media_block_slice<'a, C: TextCursor<'a>>(c: &mut C) -> SDPResult<&'a str> {
        let rem = c.remaining_str();
        let mut scan_offset = 0usize;
        let mut first_m_seen = false;
        let mut end_offset = rem.len();
        let mut last_non_empty_end = 0usize;

        while scan_offset < rem.len() {
            let tail = &rem[scan_offset..];
            let (raw_line, next_off) = match tail.find('\n') {
                Some(nl) => (&tail[..nl], scan_offset + nl + 1),
                None => (tail, rem.len()),
            };
            let trimmed = raw_line.trim();
            if !trimmed.is_empty() {
                if trimmed.starts_with("m=") {
                    if first_m_seen {
                        end_offset = scan_offset;
                        break;
                    }
                    first_m_seen = true;
                }
                let trimmed_rel_end =
                    (trimmed.as_ptr() as usize - rem.as_ptr() as usize) + trimmed.len();
                last_non_empty_end = trimmed_rel_end;
            }
            scan_offset = next_off;
        }

        let _ = c.take_bytes(end_offset)?;
        let span_end = if last_non_empty_end > 0 {
            last_non_empty_end
        } else {
            end_offset
        };
        Ok(&rem[..span_end])
    }

    fn read_media_section<'a, C: TextCursor<'a>>(
        &mut self,
        c: &mut C,
        ext: &dyn SdpExtensionInspector,
        media_idx: u32,
    ) -> SDPResult<()> {
        let f = &Sdp::F;
        let mf = &SDPMediaDescription::F;
        let mlf = &SDPMediaLine::F;

        let block_slice = Self::take_media_block_slice(c)?;
        // Only an inspector needs the codec name. Build its media-local index
        // lazily so fmtp and rtpmap may appear in either order.
        let codecs = std::cell::OnceCell::new();
        let media = c.scope_str_indexed(f.media_description, media_idx, block_slice, |mc| {
            let (m_line, m_val) = Self::next_line_with_prefix(mc, b"m=")?;
            let media_line = mc.scope_str(mf.media_line, m_line, |mlc| {
                let fields: Vec<&'a str> = m_val.split_whitespace().collect();
                if fields.len() < 4 {
                    return Err(SDPError::SyntaxError(format!(
                        "invalid media field line: {}",
                        m_val
                    )));
                }
                let media_type = mlc.try_map_str(mlf.media_type, fields[0], |s| {
                    Ok::<_, SDPError>(SDPMediaType::from(s))
                })?;
                let port = mlc.parse_from_str::<SDPRangedPort, _, _>(mlf.port, fields[1], |e| e)?;
                let protocol = mlc.try_map_str(mlf.protocol, fields[2], |s| {
                    Ok::<_, SDPError>(SDPMediaProtocol::from(s))
                })?;
                let mut format = Vec::with_capacity(fields.len() - 3);
                for (fidx, fmt_tok) in fields[3..].iter().enumerate() {
                    format.push(
                        mlc.record_str_indexed(mlf.format, fidx as u32, fmt_tok)
                            .to_owned(),
                    );
                }
                Ok(SDPMediaLine {
                    media_type,
                    port,
                    protocol,
                    format,
                })
            })?;

            let mut media_desc = SDPMediaDescription {
                media_line,
                ..Default::default()
            };

            let mut allowed: &[&[u8; 2]] = &[b"i=", b"c=", b"b=", b"k=", b"a="];
            let mut attr_idx = 0u32;
            while let Some(prefix) = Self::peek_prefix(mc) {
                if !allowed.contains(&&prefix) {
                    return Err(SDPError::SyntaxError(format!(
                        "invalid line type: {}{} in current context",
                        std::ascii::escape_default(prefix[0]),
                        std::ascii::escape_default(prefix[1])
                    )));
                }
                match &prefix {
                    b"i=" => {
                        let (_l, val) = Self::next_line_with_prefix(mc, b"i=")?;
                        media_desc.media_title =
                            Some(mc.record_str(mf.media_title, val).to_owned());
                        allowed = &[b"c=", b"b=", b"k=", b"a="];
                    }
                    b"c=" => {
                        let (l, val) = Self::next_line_with_prefix(mc, b"c=")?;
                        let ci_idx = media_desc.connection_information.len() as u32;
                        let ci =
                            mc.scope_str_indexed(mf.connection_information, ci_idx, l, |cc| {
                                Self::parse_connection_info(cc, val)
                            })?;
                        media_desc.connection_information.push(ci);
                        allowed = &[b"c=", b"b=", b"k=", b"a="];
                    }
                    b"b=" => {
                        let (l, val) = Self::next_line_with_prefix(mc, b"b=")?;
                        let bw_idx = media_desc.bandwidth.len() as u32;
                        let bw = mc.scope_str_indexed(mf.bandwidth, bw_idx, l, |bc| {
                            Self::parse_bandwidth(bc, val)
                        })?;
                        media_desc.bandwidth.push(bw);
                        allowed = &[b"b=", b"k=", b"a="];
                    }
                    b"k=" => {
                        let (_l, val) = Self::next_line_with_prefix(mc, b"k=")?;
                        let key = mc
                            .try_map_str(mf.encryption_key, val, |v| {
                                Self::parse_key(v).map(ParsedValue)
                            })?
                            .0;
                        media_desc.encryption_key = Some(key);
                        allowed = &[b"a="];
                    }
                    b"a=" => {
                        let (_l, val) = Self::next_line_with_prefix(mc, b"a=")?;
                        let attr = mc.scope_str_indexed(mf.attributes, attr_idx, val, |ac| {
                            SDPAttribute::decode_text_with(ac, ext, &|pt| {
                                let by_pt = codecs.get_or_init(|| {
                                    let mut names = std::collections::HashMap::new();
                                    for line in block_slice.lines() {
                                        if let Some(value) = line.trim().strip_prefix("a=rtpmap:")
                                            && let Ok(map) =
                                                value.parse::<crate::attributes::rtpmap::RtpMap>()
                                        {
                                            names
                                                .entry(map.payload_type)
                                                .or_insert(map.encoding_name);
                                        }
                                    }
                                    names
                                });
                                by_pt.get(&pt).cloned()
                            })
                        })?;
                        media_desc.attributes.push(attr);
                        attr_idx += 1;
                        allowed = &[b"a="];
                    }
                    _ => unreachable!(),
                }
            }

            Ok(media_desc)
        })?;

        self.session_description.media_description.push(media);
        if Self::peek_prefix(c).is_some() {
            self.transition_session_state(c, &[b"m="])?;
        } else {
            self.read_state = SessionDescriptionReadState::Finished;
        }
        Ok(())
    }
}

impl Default for SessionDescriptionReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FromStr for Sdp {
    type Err = SDPError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::reader().read_from(s)
    }
}
