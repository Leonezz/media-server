use tokio_util::bytes::Buf;
use wire_codec::ByteReader;

use crate::{consts::common::LF, errors::RtspMessageError};

pub(crate) const MAX_LINE_BYTES: usize = 8 * 1024;
pub(crate) const MAX_HEADER_BYTES: usize = 64 * 1024;
pub(crate) const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Non-destructively scan `reader` for `\n` (`0x0A`) and consume through `\n`,
/// returning `Ok(None)` without mutating `reader` if a complete line has not arrived yet.
pub(crate) fn try_read_line<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
) -> Result<Option<String>, RtspMessageError> {
    let mut scan = reader.fork();
    let mut line_len = 0usize;
    let mut found = false;
    while scan.has_remaining() {
        let chunk = scan.inner().chunk();
        let chunk = &chunk[..chunk.len().min(MAX_LINE_BYTES + 1 - line_len)];
        if let Some(pos) = chunk.iter().position(|&b| b == LF) {
            line_len += pos + 1;
            found = true;
            break;
        }
        let n = chunk.len();
        line_len += n;
        if line_len >= MAX_LINE_BYTES {
            return Err(RtspMessageError::LimitExceeded("line"));
        }
        scan.advance(n)?;
    }
    if line_len > MAX_LINE_BYTES {
        return Err(RtspMessageError::LimitExceeded("line"));
    }
    if !found {
        return Ok(None);
    }
    let bytes = reader.read_bytes(line_len)?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}
