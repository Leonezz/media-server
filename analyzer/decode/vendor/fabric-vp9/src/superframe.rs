//! Superframes (specification annex B): several frames in one packet, with an index of their sizes at its end. The
//! index starts and ends with the same byte, `0b110` in its top three bits, then the size bytes less one (2 bits) and
//! the frame count less one (3 bits); each frame's size is little-endian, in that many bytes.

/// The frames in a packet, in order: those its index lists, or the packet itself when it has no index. A size that
/// runs past the packet ends the list there.
pub fn split(packet: &[u8]) -> Vec<&[u8]> {
    let Some(&last) = packet.last() else {
        return Vec::new();
    };
    if last & 0xe0 == 0xc0 {
        let size_bytes = usize::from((last >> 3) & 3) + 1;
        let frames = usize::from(last & 7) + 1;
        let index_len = 2 + size_bytes * frames;
        if packet.len() >= index_len && packet[packet.len() - index_len] == last {
            let index = &packet[packet.len() - index_len + 1..packet.len() - 1];
            let data = &packet[..packet.len() - index_len];
            let mut out = Vec::with_capacity(frames);
            let mut at = 0usize;
            for size in index.chunks_exact(size_bytes) {
                let size = size
                    .iter()
                    .rev()
                    .fold(0usize, |v, &b| (v << 8) | usize::from(b));
                if size > data.len() - at {
                    break;
                }
                out.push(&data[at..at + size]);
                at += size;
            }
            return out;
        }
    }
    vec![packet]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_index_splits_the_packet() {
        // Two frames of 3 and 258 bytes, sizes in 2 bytes: marker 0b110_01_001
        let mut packet = vec![1u8, 2, 3];
        packet.extend(std::iter::repeat_n(9, 258));
        let marker = 0b1100_1001;
        packet.extend_from_slice(&[marker, 3, 0, 2, 1, marker]);
        let frames = split(&packet);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0], &[1, 2, 3]);
        assert_eq!(frames[1].len(), 258);
    }

    #[test]
    fn packets_without_an_index_are_one_frame() {
        assert_eq!(split(&[0x82, 0x49, 0x83]), vec![&[0x82, 0x49, 0x83][..]]);
        // A last byte that looks like a marker without a matching first byte
        assert_eq!(split(&[5, 6, 0xc0]).len(), 1);
        assert!(split(&[]).is_empty());
    }

    #[test]
    fn sizes_past_the_end_stop_the_list() {
        let marker = 0b1100_0001;
        let packet = [1, 2, marker, 1, 200, marker];
        let frames = split(&packet);
        assert_eq!(frames, vec![&[1][..]]);
    }
}
