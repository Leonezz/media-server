//! Bind a suffix to its indexed base-layer picture in decode order. Alternate
//! views and spatial layers can carry their own hashes in the same record.

use analyzer_core::{AnalysisSession, MediaFrame, SubUnit, SubUnitId, SubUnitKind};
use analyzer_playback::{PictureHashCheck, PictureHashMethod};
use codec_hevc::{
    decode::{DecodeError, Image},
    nalu::{HevcLayerId, HevcNaluHeader, HevcNaluType},
    picture_hash::{Components, Declaration, PictureHash, PictureHashSei, SuffixError},
};
use yams_diagnostics::{ContextFrame, Diagnostic, Reason, ResultExt, frame, reason};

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
        Err(issue) => {
            let outcome = match issue {
                VideoIssue::HevcHash(_) => PictureHashCheck::Invalid,
                VideoIssue::HevcSuffixLimit(_) => PictureHashCheck::Limit,
                _ => PictureHashCheck::Incomplete,
            };
            Ok(Some(outcome(Box::new(
                issue.at(frame.id, "hevc.picture_hash"),
            ))))
        }
    }
}

fn compare(
    session: &AnalysisSession,
    frame: &MediaFrame,
    image: &Image,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Option<PictureHashCheck>, VideoIssue> {
    let Some((declaration, unit)) = declaration(session, frame, cancelled)? else {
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
    let matches = image.verify_picture_hash(&expected, cancelled);
    let issue = match matches {
        Err(DecodeError::Cancelled) => return Err(VideoIssue::Cancelled),
        Err(DecodeError::HashComponents { .. }) => VideoIssue::HevcHash,
        _ => VideoIssue::HevcSuffix,
    };
    let matches = matches.ctx(issue, |e| context(unit, e))?;
    let (y, chroma) = match matches {
        Components::Monochrome(y) => (y, None),
        Components::Colour([y, cb, cr]) => (y, Some([cb, cr])),
    };
    Ok(Some(PictureHashCheck::Compared { method, y, chroma }))
}

#[derive(Debug, thiserror::Error)]
enum BindingError {
    #[error("missing indexed HEVC unit")]
    MissingUnit(SubUnitId),
    #[error("expected an HEVC suffix unit")]
    SuffixType { actual: u8 },
    #[error("missing last slice of the selected picture")]
    MissingSlice,
    #[error("picture hash precedes the end of the last slice")]
    Order {
        slice_end: usize,
        suffix_start: usize,
    },
    #[error("last HEVC slice is not a base-layer VCL unit")]
    SliceType { layer: u8, nal_type: u8 },
    #[error("picture hash temporal ID differs from the last slice")]
    TemporalId { expected: u8, actual: u8 },
}

impl Diagnostic for BindingError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::MissingUnit(id) => reason!("hevc.missing_unit", unit_id = id.0),
            Self::SuffixType { actual } => reason!("hevc.suffix_type", actual),
            Self::MissingSlice => reason!("hevc.hash_missing_slice"),
            Self::Order {
                slice_end,
                suffix_start,
            } => reason!("hevc.hash_order", slice_end, suffix_start),
            Self::SliceType { layer, nal_type } => reason!("hevc.hash_slice_type", layer, nal_type),
            Self::TemporalId { expected, actual } => {
                reason!("hevc.hash_temporal_id", expected, actual)
            }
        })
    }
}

fn context(unit: &SubUnit, error: &impl Diagnostic) -> ContextFrame {
    frame!(
        "hevc.suffix",
        unit_id = unit.id.0,
        offset = unit.byte_range.start,
        bytes = unit.byte_range.len()
    )
    .with_reason(error.diagnostic())
}

// Only materialize the two-byte header for the last slice and skipped layers.
fn header(
    session: &AnalysisSession,
    unit: &SubUnit,
    suffix: &SubUnit,
) -> Result<HevcNaluHeader, VideoIssue> {
    let start = unit.byte_range.start;
    let end = unit
        .byte_range
        .end
        .min(start.saturating_add(HevcNaluHeader::LEN));
    let bytes = session
        .source
        .slice_bytes(start..end)
        .ctx(VideoIssue::HevcSuffix, |e| {
            context(suffix, e).field("header_unit", unit.id.0)
        })?;
    HevcNaluHeader::from_prefix(&bytes).ctx(VideoIssue::HevcSuffix, |e| {
        context(suffix, e).field("header_unit", unit.id.0)
    })
}

fn bind(
    session: &AnalysisSession,
    frame: &MediaFrame,
    unit: &SubUnit,
    suffix: HevcNaluHeader,
) -> Result<(), VideoIssue> {
    let last = session
        .picture_references(frame.id)
        .and_then(|p| p.slices.last())
        .and_then(|s| session.sub_unit(s.sub_unit_id))
        .filter(|u| u.frame_id == frame.id)
        .ok_or(BindingError::MissingSlice)
        .ctx(VideoIssue::HevcHash, |e| context(unit, e))?;
    let at_slice = |e: &BindingError| context(unit, e).field("slice_id", last.id.0);
    if last.byte_range.end > unit.byte_range.start {
        return Err(BindingError::Order {
            slice_end: last.byte_range.end,
            suffix_start: unit.byte_range.start,
        })
        .ctx(VideoIssue::HevcHash, at_slice);
    }
    let vcl = header(session, last, unit)?;
    if !vcl.is_base_vcl() {
        return Err(BindingError::SliceType {
            layer: vcl.layer_id.get(),
            nal_type: vcl.nal_unit_type.as_u8(),
        })
        .ctx(VideoIssue::HevcHash, at_slice);
    }
    if vcl.temporal_id_plus1 != suffix.temporal_id_plus1 {
        return Err(BindingError::TemporalId {
            expected: vcl.temporal_id_plus1.temporal_id(),
            actual: suffix.temporal_id_plus1.temporal_id(),
        })
        .ctx(VideoIssue::HevcHash, at_slice);
    }
    Ok(())
}

fn declaration<'a>(
    session: &'a AnalysisSession,
    frame: &MediaFrame,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Option<(Declaration, &'a SubUnit)>, VideoIssue> {
    let mut messages = PictureHashSei::default();
    let mut bound = None;
    let suffix = SubUnitKind::Tagged {
        schema: analyzer_inputs::units::HEVC_NALU,
        code: HevcNaluType::SuffixSeiNut.as_u8(),
    };
    for &id in &frame.sub_units {
        let unit = session
            .sub_unit(id)
            .filter(|u| u.frame_id == frame.id)
            .ok_or(BindingError::MissingUnit(id))
            .ctx(VideoIssue::HevcSuffix, |e| {
                frame!("hevc.unit", unit_id = id.0).with_reason(e.diagnostic())
            })?;
        if unit.kind != suffix {
            continue;
        }
        if cancelled() {
            return Err(VideoIssue::Cancelled);
        }
        let header = header(session, unit, unit)?;
        if header.nal_unit_type != HevcNaluType::SuffixSeiNut {
            return Err(BindingError::SuffixType {
                actual: header.nal_unit_type.as_u8(),
            })
            .ctx(VideoIssue::HevcSuffix, |e| context(unit, e));
        }
        if header.layer_id != HevcLayerId::BASE {
            continue;
        }
        let body = unit.byte_range.start + HevcNaluHeader::LEN..unit.byte_range.end;
        codec_h26x::check_ebsp_len(body.len())
            .ctx(VideoIssue::HevcSuffixLimit, |e| context(unit, e))?;
        let bytes = session
            .source
            .slice_bytes(body)
            .ctx(VideoIssue::HevcSuffix, |e| context(unit, e))?;
        let before = messages.declaration();
        let result = messages.read_suffix(&bytes, cancelled);
        let issue = match result {
            Err(SuffixError::Cancelled) => return Err(VideoIssue::Cancelled),
            Err(SuffixError::Invalid { .. }) => VideoIssue::HevcHash,
            Err(SuffixError::Limit(_)) => VideoIssue::HevcSuffixLimit,
            _ => VideoIssue::HevcSuffix,
        };
        if !result.ctx(issue, |e| context(unit, e))? {
            continue;
        }
        bind(session, frame, unit, header)?;
        // A duplicate or an ignored reserved method cannot take ownership
        // of a previously accepted declaration.
        if before != messages.declaration() {
            bound = messages.declaration().map(|value| (value, unit));
        }
    }
    Ok(bound)
}
