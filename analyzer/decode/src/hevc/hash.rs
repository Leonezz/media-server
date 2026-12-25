//! Bind a suffix to its indexed base-layer picture in decode order. Alternate
//! views and spatial layers can carry their own hashes in the same record.

use analyzer_core::{AnalysisSession, MediaFrame, SubUnitKind};
use analyzer_playback::{PictureHashCheck, PictureHashMethod};
use codec_hevc::{
    decode::{DecodeError, Image},
    nalu::{HevcLayerId, HevcNaluHeader, HevcNaluType},
    picture_hash::{Components, Declaration, PictureHash, PictureHashSei},
};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::errors::VideoIssue;

pub(super) fn check(
    session: &AnalysisSession,
    frame: &MediaFrame,
    image: &Image,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Option<PictureHashCheck>, VideoIssue> {
    match compare(session, frame, image, cancelled) {
        Ok(check) => Ok(check),
        Err(VideoIssue::Cancelled) => Err(VideoIssue::Cancelled),
        Err(issue) => Ok(Some(PictureHashCheck::Invalid(Box::new(
            issue.at(frame.id, "hevc.picture_hash"),
        )))),
    }
}

fn compare(
    session: &AnalysisSession,
    frame: &MediaFrame,
    image: &Image,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Option<PictureHashCheck>, VideoIssue> {
    let Some(declaration) = declaration(session, frame, cancelled)? else {
        return Ok(None);
    };
    let expected = match declaration {
        Declaration::Reserved(hash_type) => {
            return Ok(Some(PictureHashCheck::Unsupported { hash_type }));
        }
        Declaration::Known(hash) => hash,
    };
    let method = match expected {
        PictureHash::Md5(_) => PictureHashMethod::Md5,
        PictureHash::Crc(_) => PictureHashMethod::Crc,
        PictureHash::Checksum(_) => PictureHashMethod::Checksum,
    };
    let matches = image
        .verify_picture_hash(&expected, cancelled)
        .map_err(|error| match error {
            DecodeError::Cancelled => VideoIssue::Cancelled,
            error => VideoIssue::from(error),
        })?;
    let (y, chroma) = match matches {
        Components::Monochrome(y) => (y, None),
        Components::Colour([y, cb, cr]) => (y, Some([cb, cr])),
    };
    Ok(Some(PictureHashCheck::Compared { method, y, chroma }))
}

fn declaration(
    session: &AnalysisSession,
    frame: &MediaFrame,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Option<Declaration>, VideoIssue> {
    let mut messages = PictureHashSei::default();
    let suffix = SubUnitKind::Tagged {
        schema: analyzer_inputs::units::HEVC_NALU,
        code: HevcNaluType::SuffixSeiNut.as_u8(),
    };
    for &id in &frame.sub_units {
        let unit = session
            .sub_unit(id)
            .filter(|u| u.frame_id == frame.id)
            .ok_or("Missing HEVC unit in the selected picture")?;
        if unit.kind != suffix {
            continue;
        }
        if cancelled() {
            return Err(VideoIssue::Cancelled);
        }
        let nal = session.source.slice_bytes(unit.byte_range.clone())?;
        let context = || {
            frame!(
                "hevc.suffix",
                unit_id = id.0,
                offset = unit.byte_range.start,
                bytes = nal.len()
            )
        };
        let header = HevcNaluHeader::from_prefix(&nal).ctx(VideoIssue::HevcSuffix, |error| {
            context().with_reason(error.diagnostic())
        })?;
        if header.nal_unit_type != HevcNaluType::SuffixSeiNut {
            return Err("HEVC suffix disagrees with the index".into());
        }
        if header.layer_id != HevcLayerId::BASE
            || !messages
                .read_suffix(&nal[HevcNaluHeader::LEN..])
                .ctx(VideoIssue::HevcSuffix, |error| {
                    context().with_reason(error.diagnostic())
                })?
        {
            continue;
        }
        let last = session
            .picture_references(frame.id)
            .and_then(|p| p.slices.last())
            .and_then(|s| session.sub_unit(s.sub_unit_id))
            .filter(|u| u.frame_id == frame.id && u.byte_range.end <= unit.byte_range.start)
            .ok_or("HEVC picture hash must follow the last slice")?;
        let bytes = session.source.slice_bytes(last.byte_range.clone())?;
        let vcl = HevcNaluHeader::from_prefix(&bytes).map_err(DecodeError::Header)?;
        if !vcl.is_base_vcl() || vcl.temporal_id_plus1 != header.temporal_id_plus1 {
            return Err(
                "HEVC picture hash does not match the selected layer and temporal ID".into(),
            );
        }
    }
    Ok(messages.declaration())
}
