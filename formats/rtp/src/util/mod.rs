use crate::header::RtpHeader;

pub(crate) mod padding;

pub trait RtpPacketTrait {
    fn get_header(&self) -> RtpHeader;
}

pub trait RtpPaddedPacketTrait {
    fn raw_encoded_len(&self) -> usize;
}
