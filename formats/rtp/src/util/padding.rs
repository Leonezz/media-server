use wire_codec::ByteWriter;

#[inline]
pub(crate) fn rtp_need_padding(size: usize) -> bool {
    !size.is_multiple_of(4)
}

#[inline]
pub(crate) fn rtp_get_padding_size(size: usize) -> usize {
    (4 - (size % 4)) % 4
}

#[inline]
pub(crate) fn rtp_write_padding(writer: &mut ByteWriter<'_>, raw_size: usize) {
    let padding_size = rtp_get_padding_size(raw_size);
    if padding_size > 0 {
        writer.write_zeros(padding_size - 1);
        writer.write_u8(padding_size as u8);
    }
}
