use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use crate::errors::RtpError;

use super::simple_ntp::SimpleShortNtp;

#[derive(Debug, Default, Clone)]
pub struct ReportBlock {
    pub ssrc: u32,
    pub fraction_lost: f64,
    pub cumulative_packet_lost: i32,
    pub highest_sequence_number_received: u16,
    pub sequence_number_cycles: u16,
    pub interarrival_jitter: u32,
    pub last_sender_report_timestamp: SimpleShortNtp,
    /// The delay, expressed in units of 1/65536 seconds,
    /// between receiving the last SR packet from source SSRC n
    /// and sending this reception report block.
    /// If no SR packet has been received yet from SSRC n,
    /// the DLSR field is set to zero.
    pub delay_since_last_sender_report: u32,
}

impl ReportBlock {
    pub const LEN: usize = 24;

    pub fn builder() -> RtcpReportBlockBuilder {
        Default::default()
    }
}

#[derive(WireSchema)]
#[wire(name = "rtcp_report_block")]
#[wire_transient(ssrc, hex)]
#[wire_transient(fraction_lost)]
#[wire_transient(cumulative_packet_lost)]
#[wire_transient(sequence_number_cycles)]
#[wire_transient(highest_sequence_number_received)]
#[wire_transient(interarrival_jitter)]
#[wire_transient(last_sender_report_timestamp, hex)]
#[wire_transient(delay_since_last_sender_report)]
struct ReportBlockSchema;

impl WireInspect for ReportBlock {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &ReportBlockSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &ReportBlockSchema::F;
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
