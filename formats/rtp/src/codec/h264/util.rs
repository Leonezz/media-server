use codec_h264::{errors::H264CodecError, nalu::NalUnit, nalu_header::NaluHeader};
use num::ToPrimitive;
use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, ByteWriter, WireDecodeWith, WireEncode};

use super::errors::RtpH264Result;

pub fn read_aggregated_trivial_nal_units<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
) -> RtpH264Result<Vec<NalUnit>> {
    let mut result = Vec::new();
    while reader.has_remaining() {
        let nal_size = reader.read_u16_be()? as usize;
        if nal_size == 0 {
            return Err(H264CodecError::SyntaxError(
                "empty NALU in STAP aggregation packet".to_owned(),
            )
            .into());
        }
        let header: NaluHeader = reader.read_u8()?.try_into()?;
        let nal_unit = NalUnit::decode_with(reader, (header, nal_size - 1))?;
        result.push(nal_unit);
    }
    Ok(result)
}

pub fn read_aggregated_mtap16_nal_units<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
) -> RtpH264Result<Vec<(NalUnit, u8, u16)>> {
    let mut result = Vec::new();
    while reader.has_remaining() {
        let nal_size = reader.read_u16_be()? as usize;
        if nal_size < 4 {
            return Err(H264CodecError::SyntaxError(format!(
                "invalid MTAP16 nal_size: {nal_size}"
            ))
            .into());
        }
        let decode_order_number_diff = reader.read_u8()?;
        let timestamp_offset = reader.read_u16_be()?;
        let header: NaluHeader = reader.read_u8()?.try_into()?;
        let nal_unit = NalUnit::decode_with(reader, (header, nal_size - 4))?;
        result.push((nal_unit, decode_order_number_diff, timestamp_offset));
    }
    Ok(result)
}

pub fn read_aggregated_mtap24_nal_units<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
) -> RtpH264Result<Vec<(NalUnit, u8, u32)>> {
    let mut result = Vec::new();
    while reader.has_remaining() {
        let nal_size = reader.read_u16_be()? as usize;
        if nal_size < 5 {
            return Err(H264CodecError::SyntaxError(format!(
                "invalid MTAP24 nal_size: {nal_size}"
            ))
            .into());
        }
        let decode_order_number_diff = reader.read_u8()?;
        let timestamp_offset = reader.read_u24_be()?;
        let header: NaluHeader = reader.read_u8()?.try_into()?;
        let nal_unit = NalUnit::decode_with(reader, (header, nal_size - 5))?;
        result.push((nal_unit, decode_order_number_diff, timestamp_offset));
    }
    Ok(result)
}

pub fn write_aggregated_stap_nal_unit(
    writer: &mut ByteWriter<'_>,
    nal_unit: &NalUnit,
) -> RtpH264Result<()> {
    writer.write_u16_be(nal_unit.encoded_len().to_u16().unwrap());
    nal_unit.encode(writer)?;
    Ok(())
}

pub fn write_aggregated_mtap16_nal_unit(
    writer: &mut ByteWriter<'_>,
    nal_unit: &NalUnit,
    decode_order_number_diff: u8,
    timestamp_offset: u16,
) -> RtpH264Result<()> {
    writer.write_u16_be(nal_unit.encoded_len() as u16 + 1 + 2);
    writer.write_u8(decode_order_number_diff);
    writer.write_u16_be(timestamp_offset);
    nal_unit.encode(writer)?;
    Ok(())
}

pub fn write_aggregated_mtap24_nal_unit(
    writer: &mut ByteWriter<'_>,
    nal_unit: &NalUnit,
    decode_order_number_diff: u8,
    timestamp_offset: u32,
) -> RtpH264Result<()> {
    writer.write_u16_be(nal_unit.encoded_len() as u16 + 1 + 3);
    writer.write_u8(decode_order_number_diff);
    writer.write_u24_be(timestamp_offset)?;
    nal_unit.encode(writer)?;
    Ok(())
}

pub fn don_diff(m: u16, n: u16) -> i64 {
    if m == n {
        return 0;
    }

    if (m < n) && (n - m) < 32768 {
        return n as i64 - m as i64;
    }

    if (m > n) && (m - n) >= 32768 {
        return 65536 - m as i64 + n as i64;
    }

    if (m < n) && (n - m) >= 32768 {
        return -(m as i64 + 65536 - n as i64);
    }

    if (m > n) && (m - n) < 32768 {
        return -(m as i64 - n as i64);
    }

    unreachable!()
}
