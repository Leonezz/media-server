use tokio_util::bytes::Buf;
use wire_codec::ByteReader;

use crate::{
    consts::common::{CR, LF},
    errors::RtspMessageError,
};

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
        if let Some(pos) = chunk.iter().position(|&b| b == LF) {
            line_len += pos + 1;
            found = true;
            break;
        }
        let n = chunk.len();
        line_len += n;
        scan.advance(n)?;
    }
    if !found {
        return Ok(None);
    }
    let bytes = reader.read_bytes(line_len)?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

pub(crate) fn skip_empty_lines<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
) -> Result<(), RtspMessageError> {
    while matches!(reader.peek_u8(), Ok(CR | LF)) {
        reader.advance(1)?;
    }
    Ok(())
}
