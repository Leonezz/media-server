use std::{fmt, str::FromStr};

use wire_codec::{StructSchema, TextCursor, TextInspect, WireSchema};

use crate::errors::SDPError;

#[derive(Clone, WireSchema)]
#[wire(name = "rtpmap", spec = media_standards::RFC8866, syntax = "6.6")]
#[wire_transient(
    space,
    domain = Fixed,
    doc = "Single ASCII space separating the payload type from the encoding specification."
)]
#[wire_transient(
    slash,
    domain = Fixed,
    doc = "Slash delimiter separating encoding name, clock rate, and optional encoding parameters."
)]
#[wire_transient(
    extra,
    domain = Text,
    doc = "Extra slash-delimited token beyond the optional encoding parameters."
)]
pub struct RtpMap {
    /// Payload type bound within this media description.
    #[wire(domain = Negotiated)]
    pub payload_type: u8,
    /// Encoding subtype interpreted under the enclosing media type (for example, audio/opus).
    #[wire(domain = Contextual)]
    pub encoding_name: String,
    /// Frequency of the RTP timestamp clock for this binding.
    #[wire(unit = "Hz", domain = Numeric)]
    pub clock_rate: u64,
    /// Optional numeric encoding parameter following the clock rate, such as the audio channel count.
    #[wire(domain = Numeric)]
    pub encoding_params: Option<u64>,
}

impl fmt::Debug for RtpMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RtpMap")
            .field("payload_type", &self.payload_type)
            .field("encoding_name_bytes", &self.encoding_name.len())
            .field("clock_rate", &self.clock_rate)
            .field("encoding_params", &self.encoding_params)
            .finish()
    }
}

impl TextInspect for RtpMap {
    type Error = SDPError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let s = c.remaining_str();
        let (first, second) = s
            .split_once(' ')
            .ok_or(SDPError::InvalidAttributeLine("rtpmap"))?;
        let payload_type = super::parse_uint(c, f.payload_type, first, "rtpmap_payload_type")?;
        c.record_str(f.space, &s[first.len()..first.len() + 1]);
        let mut fields = wire_codec::DelimitedFields::new(second, '/', f.slash);
        let enc = fields.required(c);
        let encoding_name = c.record_str(f.encoding_name, enc).to_owned();
        let clock = fields
            .next(c)
            .ok_or(SDPError::InvalidAttributeLine("rtpmap"))?;
        let clock_rate = super::parse_uint(c, f.clock_rate, clock, "rtpmap_clock_rate")?;
        let encoding_params = fields
            .next(c)
            .map(|token| super::parse_uint(c, f.encoding_params, token, "rtpmap_encoding_params"))
            .transpose()?;
        if let Some(extra) = fields.next(c) {
            c.try_map_str::<(), _, _>(f.extra, extra, |_| {
                Err(SDPError::InvalidAttributeLine("rtpmap"))
            })?;
        }
        Ok(Self {
            payload_type,
            encoding_name,
            clock_rate,
            encoding_params,
        })
    }
}

impl FromStr for RtpMap {
    type Err = SDPError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

impl fmt::Display for RtpMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {}/{}",
            self.payload_type, self.encoding_name, self.clock_rate
        )?;
        if let Some(param) = self.encoding_params {
            write!(f, "/{}", param)?;
        }
        Ok(())
    }
}
