use super::AuHeader;
use crate::codec::mpeg4_generic::{
    errors::{RtpMpeg4Error, RtpMpeg4Result},
    parameters::rfc3640::RtpMpeg4Fmtp,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuPosition {
    First,
    Following,
    /// Every fragment starts a new RTP packet. Only the first can signal RAP.
    Fragment {
        first: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuHeaderLayout {
    pub(super) size: u8,
    pub(super) index: u8,
    pub(super) delta: u8,
    pub(super) cts: u8,
    pub(super) dts: u8,
    pub(super) rap: bool,
    pub(super) state: u8,
}

impl TryFrom<&RtpMpeg4Fmtp> for AuHeaderLayout {
    type Error = RtpMpeg4Error;

    fn try_from(params: &RtpMpeg4Fmtp) -> RtpMpeg4Result<Self> {
        fn width(value: Option<u64>) -> RtpMpeg4Result<u8> {
            u8::try_from(value.unwrap_or(0))
                .ok()
                .filter(|width| *width <= 64)
                .ok_or_else(|| RtpMpeg4Error::SyntaxError("AU field width exceeds 64 bits".into()))
        }
        Ok(Self {
            size: width(params.size_length)?,
            index: width(params.index_length)?,
            delta: width(params.index_delta_length)?,
            cts: width(params.cts_delta_length)?,
            dts: width(params.dts_delta_length)?,
            rap: params.random_access_indication.unwrap_or(false),
            state: width(params.stream_state_indication)?,
        })
    }
}

fn checked_field(width: u8, value: u64) -> RtpMpeg4Result<Option<u64>> {
    if width == 0 {
        return Ok(None);
    }
    if width < 64 && value >= 1u64 << width {
        return Err(RtpMpeg4Error::SyntaxError(format!(
            "AU value {value} exceeds {width} bits"
        )));
    }
    Ok(Some(value))
}

fn checked_delta(width: u8, value: i64) -> RtpMpeg4Result<Option<i64>> {
    if width == 0 || (width < 64 && ((value << (64 - width)) >> (64 - width)) != value) {
        return Err(RtpMpeg4Error::SyntaxError(format!(
            "signed AU delta {value} exceeds {width} bits"
        )));
    }
    Ok(Some(value))
}

impl AuHeaderLayout {
    /// The first header in each packet carries the absolute index, subsequent
    /// headers carry a delta. A zero width omits only the corresponding field.
    pub fn builder(
        self,
        position: AuPosition,
        size: u64,
        index_or_delta: u64,
    ) -> RtpMpeg4Result<AuHeaderBuilder> {
        let (au_index, au_index_delta) = match position {
            AuPosition::First | AuPosition::Fragment { .. } => {
                (checked_field(self.index, index_or_delta)?, None)
            }
            AuPosition::Following => (None, checked_field(self.delta, index_or_delta)?),
        };
        let header = AuHeader {
            layout: self,
            position,
            au_size: checked_field(self.size, size)?,
            au_index,
            au_index_delta,
            cts_delta: None,
            dts_delta: None,
            rap_flag: self.rap.then_some(false),
            stream_state: (self.state != 0).then_some(0),
        };
        if header.bits_len() == 0 {
            return Err(RtpMpeg4Error::SyntaxError("empty AU header layout".into()));
        }
        Ok(AuHeaderBuilder(header))
    }

    pub(super) fn index_width(self, position: AuPosition) -> u8 {
        match position {
            AuPosition::Following => self.delta,
            _ => self.index,
        }
    }
}

#[derive(Debug)]
pub struct AuHeaderBuilder(AuHeader);

impl AuHeaderBuilder {
    pub fn cts_delta(mut self, value: i64) -> RtpMpeg4Result<Self> {
        if self.0.position != AuPosition::Following {
            return Err(RtpMpeg4Error::SyntaxError(
                "the first AU cannot signal CTS-delta".into(),
            ));
        }
        self.0.cts_delta = checked_delta(self.0.layout.cts, value)?;
        Ok(self)
    }

    pub fn dts_delta(mut self, value: i64) -> RtpMpeg4Result<Self> {
        self.0.dts_delta = checked_delta(self.0.layout.dts, value)?;
        Ok(self)
    }

    pub fn rap_flag(mut self, value: bool) -> Self {
        self.0.rap_flag =
            self.0.layout.rap.then_some(
                value && !matches!(self.0.position, AuPosition::Fragment { first: false }),
            );
        self
    }

    pub fn stream_state(mut self, value: u64) -> RtpMpeg4Result<Self> {
        self.0.stream_state = checked_field(self.0.layout.state, value)?;
        Ok(self)
    }

    pub fn build(self) -> AuHeader {
        self.0
    }
}
