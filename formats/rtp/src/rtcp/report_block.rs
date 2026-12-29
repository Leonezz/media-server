use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use crate::errors::RtpError;

use super::simple_ntp::SimpleShortNtp;

#[derive(Debug, Default, Clone, WireSchema)]
#[wire(name = "rtcp_report_block", spec = media_standards::RFC3550, syntax = "6.4.1")]
pub struct ReportBlock {
    /// Source being reported on.
    #[wire(domain = Identifier, hex)]
    pub ssrc: u32,
    /// Loss over this reporting interval. Divide the encoded octet by 256.
    #[wire(domain = Numeric, unit = "1/256", semantics = "6.4.1")]
    pub fraction_lost: f64,
    /// Signed total loss since reception began. Duplicates can make it negative.
    #[wire(domain = Numeric, unit = "packets")]
    pub cumulative_packet_lost: i32,
    /// Low 16 bits of the extended highest sequence number.
    #[wire(domain = Numeric)]
    pub highest_sequence_number_received: u16,
    /// High 16 bits of the extended highest sequence number.
    #[wire(domain = Numeric)]
    pub sequence_number_cycles: u16,
    /// Smoothed variation in relative packet transit time.
    #[wire(domain = Numeric, unit = "RTP clock ticks")]
    pub interarrival_jitter: u32,
    /// Middle 32 bits of the most recent sender report's NTP timestamp, or zero.
    #[wire(domain = Numeric, hex)]
    pub last_sender_report_timestamp: SimpleShortNtp,
    /// Time since receiving the last sender report, or zero if none was received.
    #[wire(domain = Numeric, unit = "1/65536 s", semantics = "6.4.1")]
    pub delay_since_last_sender_report: u32,
}

impl ReportBlock {
    pub const LEN: usize = 24;

    pub(super) fn validate(&self) -> Result<(), RtpError> {
        if !(0.0..=1.0).contains(&self.fraction_lost)
            || !(-8_388_608..=8_388_607).contains(&self.cumulative_packet_lost)
        {
            return Err(RtpError::InvalidLossReport);
        }
        Ok(())
    }

    pub fn builder() -> RtcpReportBlockBuilder {
        Default::default()
    }
}

impl WireInspect for ReportBlock {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let ssrc = cursor.u32_be(f.ssrc)?;
        let fraction_lost = cursor.u8(f.fraction_lost)?;
        let cumulative_packet_lost = cursor.i24_be(f.cumulative_packet_lost)?;
        let sequence_number_cycles = cursor.u16_be(f.sequence_number_cycles)?;
        let highest_sequence_number_received = cursor.u16_be(f.highest_sequence_number_received)?;
        let interarrival_jitter = cursor.u32_be(f.interarrival_jitter)?;
        let last_sender_report_timestamp = cursor.u32_be(f.last_sender_report_timestamp)?;
        let delay_since_last_sender_report = cursor.u32_be(f.delay_since_last_sender_report)?;
        Ok(Self {
            ssrc,
            fraction_lost: fraction_lost as f64 / 256.0,
            cumulative_packet_lost,
            highest_sequence_number_received,
            sequence_number_cycles,
            interarrival_jitter,
            last_sender_report_timestamp: last_sender_report_timestamp.into(),
            delay_since_last_sender_report,
        })
    }
}

impl WireDecode for ReportBlock {
    type Error = RtpError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for ReportBlock {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.validate()?;
        writer.write_u32_be(self.ssrc);
        writer.write_u8((self.fraction_lost * 256.0) as u8);
        writer.write_i24_be(self.cumulative_packet_lost)?;
        writer.write_u16_be(self.sequence_number_cycles);
        writer.write_u16_be(self.highest_sequence_number_received);
        writer.write_u32_be(self.interarrival_jitter);
        writer.write_u32_be(self.last_sender_report_timestamp.into());
        writer.write_u32_be(self.delay_since_last_sender_report);
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        Self::LEN
    }
}

#[derive(Debug, Default)]
pub struct RtcpReportBlockBuilder(ReportBlock);

impl RtcpReportBlockBuilder {
    pub fn ssrc(mut self, ssrc: u32) -> Self {
        self.0.ssrc = ssrc;
        self
    }

    pub fn fraction_lost(mut self, fraction_lost: f64) -> Self {
        self.0.fraction_lost = fraction_lost;
        self
    }

    pub fn cumulative_packet_lost(mut self, cumulative_packet_lost: i32) -> Self {
        self.0.cumulative_packet_lost = cumulative_packet_lost;
        self
    }

    pub fn highest_sequence_number_received(mut self, sequence_number: u16) -> Self {
        self.0.highest_sequence_number_received = sequence_number;
        self
    }

    pub fn highest_sequence_number_cycles(mut self, cycles: u16) -> Self {
        self.0.sequence_number_cycles = cycles;
        self
    }

    pub fn interarrival_jitter(mut self, jitter: u32) -> Self {
        self.0.interarrival_jitter = jitter;
        self
    }

    pub fn last_sr<T: Into<SimpleShortNtp>>(mut self, lsr: T) -> Self {
        self.0.last_sender_report_timestamp = lsr.into();
        self
    }

    pub fn delay_since_last_sr(mut self, dlsr: u32) -> Self {
        self.0.delay_since_last_sender_report = dlsr;
        self
    }

    pub fn build(self) -> ReportBlock {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use wire_codec::SyntaxValue;

    use super::*;

    #[test]
    fn raw_fraction_and_delay_keep_their_distinct_scales() {
        let mut raw = [0; ReportBlock::LEN];
        raw[4] = 64;
        raw[5..8].fill(0xff);
        raw[20..].copy_from_slice(&32768u32.to_be_bytes());
        let report = ReportBlock::inspect_slice(&raw);
        let parsed = report.parsed.unwrap();
        assert_eq!(parsed.fraction_lost, 0.25);
        assert_eq!(parsed.cumulative_packet_lost, -1);
        assert_eq!(parsed.delay_since_last_sender_report, 32768);

        let loss = report.tree.find_by_path("fraction_lost").unwrap();
        assert_eq!(loss.value, SyntaxValue::UInt(64));
        assert_eq!(loss.span.byte_range(), 4..5);
        assert_eq!(loss.desc.unit, Some("1/256"));
        let delay = report
            .tree
            .find_by_path("delay_since_last_sender_report")
            .unwrap();
        assert_eq!(delay.value, SyntaxValue::UInt(32768));
        assert_eq!(delay.span.byte_range(), 20..24);
        assert_eq!(delay.desc.unit, Some("1/65536 s"));
        assert_eq!(
            delay.semantics().refs().next().unwrap().citation(),
            "RFC 3550 §6.4.1"
        );
    }
}
