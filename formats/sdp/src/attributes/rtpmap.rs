use std::{fmt, str::FromStr};

use wire_codec::{StructSchema, TextCursor, TextInspect, WireSchema};

use crate::errors::SDPError;

#[derive(Debug, Clone, WireSchema)]
#[wire(name = "rtpmap")]
pub struct RtpMap {
    pub payload_type: u8,
    pub encoding_name: String,
    #[wire(unit = "Hz")]
    pub clock_rate: u64,
    pub encoding_params: Option<u64>,
}

impl TextInspect for RtpMap {
    type Error = SDPError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let s = c.remaining_str();
        let (first, second) = s
            .split_once(' ')
            .ok_or_else(|| SDPError::InvalidAttributeLine(format!("invalid rtpmap: {}", s)))?;
        let payload_type = c.parse_uint_str::<u8, _, _>(f.payload_type, first, |err| {
            SDPError::InvalidAttributeLine(format!(
                "parse rtpmap payload type failed: {}, {}",
                first, err
            ))
        })?;
        let mut slash_it = second.split('/');
        let Some(enc_tok) = slash_it.next() else {
            return Err(SDPError::InvalidAttributeLine(format!(
                "rtpmap line is invalid: {}",
                second
            )));
        };
        let Some(clock_tok) = slash_it.next() else {
            return Err(SDPError::InvalidAttributeLine(format!(
                "rtpmap line is invalid: {}",
                second
            )));
        };
        let params_tok = slash_it.next();
        if slash_it.next().is_some() {
            return Err(SDPError::InvalidAttributeLine(format!(
                "rtpmap line is invalid: {}",
                second
            )));
        }

        let encoding_name = c.record_str(f.encoding_name, enc_tok).to_owned();
        let clock_rate = c.parse_uint_str::<u64, _, _>(f.clock_rate, clock_tok, |err| {
            SDPError::InvalidAttributeLine(format!(
                "parse rtpmap clock rate failed: {}, {}",
                clock_tok, err
            ))
        })?;
        let encoding_params = match params_tok {
            Some(ptok) => Some(
                c.parse_uint_str::<u64, _, _>(f.encoding_params, ptok, |err| {
                    SDPError::InvalidAttributeLine(format!(
                        "parse rtpmap encoding params failed: {}, {}",
                        ptok, err
                    ))
                })?,
            ),
            None => None,
        };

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
