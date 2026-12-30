//! UUID-based unregistered user data common to AVC, HEVC and VVC.
//! Unrecognised bytes stay visible in the enclosing payload.

use wire_codec::{BitRead, SyntaxValue, WireCodecResult, WireSchema};

use super::{SeiReader, byte_range, skip_bytes};

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(
    doc = "Unregistered SEI user data identified by a 128-bit UUID.",
    spec = media_standards::H264_V15,
    informative = "Annex D.1",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = informative),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = informative),
    reference(spec = media_standards::H274_V4, clause = "8.4", role = informative)
)]
pub struct UserData {
    #[wire(domain = Identifier, doc = "128-bit UUID identifying the syntax and owner of an unregistered SEI user-data payload.",
    spec = media_standards::H264_V15,
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics),
    reference(spec = media_standards::H266_V4, clause = "Annex D.2.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.4.1", role = syntax),
    reference(spec = media_standards::H274_V4, clause = "8.4.2", role = semantics)
)]
    pub uuid_iso_iec_11578: u128,
    #[wire(
        local,
        doc = "Private UTF-8 encoder parameter string emitted by x264 or x265 after its unregistered SEI UUID."
    )]
    pub encoder_info: Option<Vec<u8>>,
}

impl std::fmt::Debug for UserData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserData")
            .field("uuid_iso_iec_11578", &self.uuid_iso_iec_11578)
            .field(
                "encoder_preview_len",
                &self.encoder_info.as_ref().map(Vec::len),
            )
            .finish()
    }
}

pub(super) fn unregistered(c: &mut SeiReader<'_>, size: u32) -> WireCodecResult<UserData> {
    const X264: u128 = 0xdc45e9bd_e6d9_48b7_962c_d820d923eeef;
    const X265: u128 = 0x2ca2de09_b517_47db_bb55_a4fe7fc2fc4e;
    let f = UserData::F;
    let uuid = c.byte_field(
        f.uuid_iso_iec_11578,
        |source| {
            let hi = u128::from(source.read_bits(64)?);
            Ok((hi << 64) | u128::from(source.read_bits(64)?))
        },
        |&id, _| {
            let text = format!(
                "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
                id >> 96,
                (id >> 80) & 0xffff,
                (id >> 64) & 0xffff,
                (id >> 48) & 0xffff,
                id & 0xffff_ffff_ffff
            );
            let encoder = match id {
                X264 => Some("x264".into()),
                X265 => Some("x265".into()),
                _ => None,
            };
            (SyntaxValue::Text(text.into()), encoder)
        },
    )?;
    // The UUID, not printable-looking bytes, identifies encoder metadata.
    // Cap the preview and keep the original range, including any terminating
    // NUL and emulation prevention bytes. Never allocate by declared length.
    let encoder_info = if matches!(uuid, X264 | X265) && size > 16 {
        Some(c.byte_field(
            f.encoder_info,
            |source| {
                let len = size - 16;
                let preview = source.read_bytes_vec(len.min(192) as usize)?;
                skip_bytes(source, len - preview.len() as u32)?;
                Ok(preview)
            },
            |bytes, span| {
                let (range, _) = byte_range(&(), span);
                let preview = bytes.strip_suffix(&[0]).unwrap_or(bytes);
                let text = std::str::from_utf8(preview)
                    .ok()
                    .filter(|s| !s.is_empty() && !s.contains(char::is_control))
                    .map(|s| {
                        if size - 16 > bytes.len() as u32 {
                            format!("{s}…").into()
                        } else {
                            s.to_owned().into()
                        }
                    });
                (range, text)
            },
        )?)
    } else {
        None
    };
    Ok(UserData {
        uuid_iso_iec_11578: uuid,
        encoder_info,
    })
}
