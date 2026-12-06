use std::io;

use bitstream_io::BitRead;
use codec_bitstream::reader::BitstreamReader;

use crate::errors::H264CodecError;

pub trait RbspReadExt {
    type Error;
    fn more_rbsp_data(&mut self) -> Result<bool, Self::Error>;
}

impl<'a> RbspReadExt for BitstreamReader<'a> {
    type Error = H264CodecError;
    fn more_rbsp_data(&mut self) -> Result<bool, Self::Error> {
        let remaining = self.remaining_bits();
        if remaining > 8 {
            return Ok(true);
        }
        if remaining == 0 {
            return Ok(false);
        }
        let mut temp_reader = self.reader().clone();
        temp_reader.skip(1)?;
        match temp_reader.read_unary::<1>() {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
            Err(e) => Err(e.into()),
            Ok(_) => Ok(true),
        }
    }
}

/// for every 0 0 in rbsp, it should be transformed to 0 0 3
pub fn count_rbsp_bytes(value: &[u8]) -> usize {
    let len = value.len();
    if len < 3 {
        return len;
    }
    let mut extra: usize = 0;
    let limit = len - 2;
    let mut i = 0;
    while i < limit {
        let Some(rel) = value[i..limit].iter().position(|&b| b == 0) else {
            break;
        };
        let z = i + rel;
        if value[z + 1] != 0 {
            i = z + 2;
        } else if value[z + 2] < 4 {
            extra += 1;
            i = z + 2;
        } else {
            i = z + 3;
        }
    }
    extra.checked_add(len).unwrap()
}

pub fn write_rbsp_to_sodb<W: io::Write>(value: &[u8], writer: &mut W) -> io::Result<()> {
    let len = value.len();
    if len < 3 {
        return writer.write_all(value);
    }
    let limit = len - 2;
    let mut seg_start = 0;
    let mut i = 0;
    while i < limit {
        let Some(rel) = value[i..limit].iter().position(|&b| b == 0) else {
            break;
        };
        let z = i + rel;
        if value[z + 1] != 0 {
            i = z + 2;
        } else if value[z + 2] < 4 {
            writer.write_all(&value[seg_start..z + 2])?;
            writer.write_all(&[0x03])?;
            seg_start = z + 2;
            i = z + 2;
        } else {
            i = z + 3;
        }
    }
    writer.write_all(&value[seg_start..])
}

pub fn rbsp_to_sodb(value: &[u8]) -> Vec<u8> {
    if value.len() < 3 {
        return Vec::from(value);
    }
    let mut result = Vec::with_capacity(value.len() + 16);
    write_rbsp_to_sodb(value, &mut result).expect("Vec::write_all is infallible");
    result
}

pub fn need_escape(value: &[u8]) -> bool {
    let len = value.len();
    if len < 3 {
        return false;
    }
    let limit = len - 2;
    let mut i = 0;
    while i < limit {
        let Some(rel) = value[i..limit].iter().position(|&b| b == 0) else {
            return false;
        };
        let z = i + rel;
        if value[z + 1] != 0 {
            i = z + 2;
        } else if value[z + 2] < 4 {
            return true;
        } else {
            i = z + 3;
        }
    }
    false
}

pub fn rbsp_extract(sodb: &[u8]) -> Vec<u8> {
    let len = sodb.len();
    if len < 3 {
        return Vec::from(sodb);
    }
    let limit = len - 2;
    let mut result = Vec::with_capacity(len);
    let mut seg_start = 0;
    let mut i = 0;
    while i < limit {
        let Some(rel) = sodb[i..limit].iter().position(|&b| b == 0) else {
            break;
        };
        let z = i + rel;
        if sodb[z + 1] != 0 {
            i = z + 2;
        } else if sodb[z + 2] == 3 {
            result.extend_from_slice(&sodb[seg_start..z + 2]);
            seg_start = z + 3;
            i = z + 3;
        } else {
            i = z + 1;
        }
    }
    result.extend_from_slice(&sodb[seg_start..]);
    result
}

pub fn need_extract(rbsp: &[u8]) -> bool {
    let len = rbsp.len();
    if len < 3 {
        return false;
    }
    let limit = len - 2;
    let mut i = 0;
    while i < limit {
        let Some(rel) = rbsp[i..limit].iter().position(|&b| b == 0) else {
            return false;
        };
        let z = i + rel;
        if rbsp[z + 1] != 0 {
            i = z + 2;
        } else if rbsp[z + 2] == 3 {
            return true;
        } else {
            i = z + 1;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn naive_rbsp_to_sodb(value: &[u8]) -> Vec<u8> {
        if value.len() < 3 {
            return Vec::from(value);
        }
        let mut result = Vec::with_capacity(value.len());
        result.extend_from_slice(&value[0..2]);
        for v in &value[2..] {
            let result_len = result.len();
            if *v < 4 && result[result_len - 2..result_len] == [0, 0] {
                result.push(0x03);
            }
            result.push(*v);
        }
        result
    }

    fn naive_rbsp_extract(sodb: &[u8]) -> Vec<u8> {
        if sodb.len() < 3 {
            return Vec::from(sodb);
        }
        let mut result = Vec::with_capacity(sodb.len());
        result.extend_from_slice(&sodb[0..2]);
        for i in 2..sodb.len() {
            if sodb[i - 2..=i] == [0, 0, 3] {
                continue;
            }
            result.push(sodb[i]);
        }
        result
    }

    #[test]
    fn test_rbsp_simd_matches_naive_across_zero_runs() {
        let cases: &[&[u8]] = &[
            &[],
            &[0],
            &[0, 0],
            &[0, 0, 0],
            &[0, 0, 1],
            &[0, 0, 2],
            &[0, 0, 3],
            &[0, 0, 4],
            &[0, 0, 0, 0],
            &[0, 0, 0, 1],
            &[0, 0, 0, 0, 0],
            &[0, 0, 0, 0, 0, 0, 1, 9, 0, 0, 3, 0, 0, 4, 0, 0, 2],
        ];
        for &raw in cases {
            let expected = naive_rbsp_to_sodb(raw);
            let actual = rbsp_to_sodb(raw);
            assert_eq!(actual, expected, "escape mismatch on {raw:?}");
            assert_eq!(count_rbsp_bytes(raw), expected.len());
            assert_eq!(need_escape(raw), expected.len() != raw.len());
            assert_eq!(rbsp_extract(&actual), raw);
            assert_eq!(rbsp_extract(&actual), naive_rbsp_extract(&actual));
            assert_eq!(need_extract(&actual), expected.len() != raw.len());
        }
    }
}
