//! Bind a suffix to its indexed base-layer picture in decode order. Alternate
//! views and spatial layers can carry their own hashes in the same record.

use analyzer_core::{AnalysisSession, MediaFrame, SubUnitId, SubUnitKind};
use analyzer_inputs::{HevcAccessUnit, IndexedNal};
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
    input: &HevcAccessUnit<'_>,
    image: &Image,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Option<PictureHashCheck>, VideoIssue> {
    match compare(session, frame, input, image, cancelled) {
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
    input: &HevcAccessUnit<'_>,
    image: &Image,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Option<PictureHashCheck>, VideoIssue> {
    let Some((declaration, unit)) = declaration(session, frame, input, cancelled)? else {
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

fn context(entry: IndexedNal<'_>, error: &impl Diagnostic) -> ContextFrame {
    frame!(
        "hevc.suffix",
        unit_id = entry.unit.id.0,
        offset = entry.unit.byte_range.start,
        bytes = entry.byte_len()
    )
    .with_reason(error.diagnostic())
}

// Only materialize the two-byte header for the last slice and skipped layers.
fn header(entry: IndexedNal<'_>, suffix: IndexedNal<'_>) -> Result<HevcNaluHeader, VideoIssue> {
    let bytes = entry
        .prefix(HevcNaluHeader::LEN)
        .ctx(VideoIssue::HevcSuffix, |e| {
            context(suffix, e).field("header_unit", entry.unit.id.0)
        })?;
    HevcNaluHeader::from_prefix(&bytes).ctx(VideoIssue::HevcSuffix, |e| {
        context(suffix, e).field("header_unit", entry.unit.id.0)
    })
}

fn bind(
    last: Option<(usize, IndexedNal<'_>)>,
    ordinal: usize,
    entry: IndexedNal<'_>,
    suffix: HevcNaluHeader,
) -> Result<(), VideoIssue> {
    let (slice_ordinal, last) = last
        .ok_or(BindingError::MissingSlice)
        .ctx(VideoIssue::HevcHash, |e| context(entry, e))?;
    let at_slice = |e: &BindingError| context(entry, e).field("slice_id", last.unit.id.0);
    if ordinal <= slice_ordinal || last.position().end > entry.position().start {
        return Err(BindingError::Order {
            slice_end: last.position().end,
            suffix_start: entry.position().start,
        })
        .ctx(VideoIssue::HevcHash, at_slice);
    }
    let vcl = header(last, entry)?;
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
    input: &'a HevcAccessUnit<'_>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Option<(Declaration, IndexedNal<'a>)>, VideoIssue> {
    let mut messages = PictureHashSei::default();
    let mut bound = None;
    let suffix = SubUnitKind::Tagged {
        schema: analyzer_inputs::units::HEVC_NALU,
        code: HevcNaluType::SuffixSeiNut.as_u8(),
    };
    let last_id = session
        .picture_references(frame.id)
        .and_then(|p| p.slices.last())
        .map(|s| s.sub_unit_id);
    // Locate the final VCL independently of the suffix. A premature hash
    // must report both units, even when the last slice has yet to arrive
    // in the scan. The scan below diagnoses missing units in source order.
    let last = last_id.and_then(|id| {
        input.ordered().enumerate().find_map(|(ordinal, entry)| {
            let entry = entry.ok()?;
            (entry.unit.id == id).then_some((ordinal, entry))
        })
    });
    for (ordinal, entry) in input.ordered().enumerate() {
        let entry = entry
            .map_err(|error| BindingError::MissingUnit(error.0))
            .ctx(VideoIssue::HevcSuffix, |e| {
                frame!("hevc.unit", frame_id = frame.id.0).with_reason(e.diagnostic())
            })?;
        let unit = entry.unit;
        if unit.kind != suffix {
            continue;
        }
        if cancelled() {
            return Err(VideoIssue::Cancelled);
        }
        let header = header(entry, entry)?;
        if header.nal_unit_type != HevcNaluType::SuffixSeiNut {
            return Err(BindingError::SuffixType {
                actual: header.nal_unit_type.as_u8(),
            })
            .ctx(VideoIssue::HevcSuffix, |e| context(entry, e));
        }
        if header.layer_id != HevcLayerId::BASE {
            continue;
        }
        // The complete header above proves the lower bound. Charge only
        // reassembled bytes, never the transport headers between fragments.
        codec_h26x::check_ebsp_len(entry.byte_len() - HevcNaluHeader::LEN)
            .ctx(VideoIssue::HevcSuffixLimit, |e| context(entry, e))?;
        let bytes = entry
            .bytes()
            .ctx(VideoIssue::HevcSuffix, |e| context(entry, e))?;
        let before = messages.declaration();
        let result = messages.read_suffix(&bytes[HevcNaluHeader::LEN..], cancelled);
        let issue = match result {
            Err(SuffixError::Cancelled) => return Err(VideoIssue::Cancelled),
            Err(SuffixError::Invalid { .. }) => VideoIssue::HevcHash,
            Err(SuffixError::Limit(_)) => VideoIssue::HevcSuffixLimit,
            _ => VideoIssue::HevcSuffix,
        };
        if !result.ctx(issue, |e| context(entry, e))? {
            continue;
        }
        bind(last, ordinal, entry, header)?;
        // A duplicate or an ignored reserved method cannot take ownership
        // of a previously accepted declaration.
        if before != messages.declaration() {
            bound = messages.declaration().map(|value| (value, entry));
        }
    }
    Ok(bound)
}
