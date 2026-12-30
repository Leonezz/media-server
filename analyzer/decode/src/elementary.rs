//! Replay committed NAL/OBU groups, independently of container record count.
//! A later display selects the original producer. Decoding just the trigger
//! record would use the wrong picture for a reordered stream.

mod av2_blocks;
mod av2_references;
mod native;
mod vvc_blocks;
mod vvc_layered;

pub use native::native_samples;

use analyzer_core::{AnalysisSession, FrameId, FrameKind, MediaFrame, SubUnitId};
use analyzer_inputs::ingest::elementary::{AssemblyIndex, FrameAssembly, FrameSyntax, assemblies};
use analyzer_inputs::{Movie, MovieInventory};
use analyzer_playback::{
    BlockError, BlockMap, ColorConversion, DecodedVideoFrame, DefaultMatrix, FrameError,
    PictureHashCheck, PictureHashMethod, PlaneLayout, VideoPlanes,
};
use codec_av2::{
    assembly::{Av2OperatingPointAssembler, Av2TemporalAssembler, Av2TemporalUnit},
    decode as av2,
    metadata::{Av2DecodedFrameHash, Av2HashType},
    obu::Av2Obu,
    ops::Av2BufferRemovalTiming,
};
use codec_vvc::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcChromaFormat, VvcNalUnit, decode as vvc,
};
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

use crate::{
    errors::VideoIssue,
    replay::{Configuration, PictureTarget, Replay, ReplayGoal, ReplayPlan, Seek},
    video::{DecodePurpose, PictureDecoder, h26x_color},
};

/// Per selected picture. Neither reference slots nor thumbnails retain maps.
const MAX_BLOCK_BYTES: usize = 32 * 1024 * 1024;

#[derive(Default)]
pub(super) struct VvcDecoder(Option<Box<Replay<Vvc>>>);

#[derive(Default)]
pub(super) struct Av2Decoder {
    colour: Av2Cursor,
    alpha: Av2Cursor,
}

// Two independent coded sequences can start in the same IVF sample.
// A completed record for one branch is not a checkpoint for its sibling.
#[derive(Default)]
struct Av2Cursor {
    path: Av2Path,
    checkpoint: Option<Box<Replay<Av2>>>,
}

impl Av2Cursor {
    fn select(&mut self, path: &Av2Path) -> &mut Option<Box<Replay<Av2>>> {
        if self.path != *path {
            self.path.clone_from(path);
            self.checkpoint = None;
        }
        &mut self.checkpoint
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
struct Av2Path {
    anchor: Option<FrameId>,
    branches: Vec<SubUnitId>,
    ignore_points: bool,
}

impl Av2Path {
    fn resolve(
        s: &AnalysisSession,
        index: &AssemblyIndex,
        id: FrameId,
        selected: Option<SubUnitId>,
    ) -> Self {
        let mut branches = Vec::new();
        let mut ignore_points = false;
        for assembly in index.for_record(id) {
            if selected.is_some_and(|u| !assembly.coded.contains(&(u.0 as usize))) {
                continue;
            }
            let Some(link) = assembly.av2_pixel_branch() else {
                return Self::default();
            };
            ignore_points |= assembly.av2_branch().is_none();
            branches.push(link.restart);
        }
        // A scan consuming several branches needs the earlier physical
        // restart and reads all their groups in original order.
        branches.sort_unstable();
        branches.dedup();
        let Some(anchor) = branches
            .first()
            .and_then(|&u| s.sub_unit(u))
            .and_then(|u| s.nearest_restart_before(u.frame_id))
        else {
            return Self::default();
        };
        Self {
            anchor: Some(anchor),
            branches,
            ignore_points,
        }
    }

    fn includes(&self, assembly: &FrameAssembly) -> bool {
        self.branches.is_empty()
            || assembly
                .av2_pixel_branch()
                .is_some_and(|link| self.branches.binary_search(&link.restart).is_ok())
    }
}

struct Record<'a> {
    session: &'a AnalysisSession,
    index: &'a AssemblyIndex,
    assembly: &'a FrameAssembly,
    ignore_points: bool,
}

impl Record<'_> {
    fn bytes(&self, id: SubUnitId, budget: &mut usize) -> Result<Bytes, VideoIssue> {
        let unit = self.session.sub_unit(id).ok_or("Missing picture input")?;
        let bytes = self
            .session
            .source
            .gather_bytes(self.session.unit_ranges(unit), *budget)?;
        *budget = budget
            .checked_sub(bytes.len())
            .ok_or("Picture input exceeds byte limit")?;
        Ok(bytes)
    }
}

struct Image {
    planes: VideoPlanes,
    color: ColorConversion,
    label: String,
    hash: Option<PictureHashCheck>,
    blocks: Option<Result<BlockMap, BlockError>>,
}

/// Resolve once before either decoder advances. The display trigger,
/// composition clock and coded producer can be three different records.
#[derive(Clone, Copy)]
struct Selection<'a> {
    record: &'a MediaFrame,
    purpose: DecodePurpose,
    target: PictureTarget,
}

impl<'a> Selection<'a> {
    /// The VVC index owns a single picture unit per record. A reference
    /// scan addresses that reconstruction even when its output is hidden
    /// or the record releases an earlier picture.
    fn vvc_analysis(s: &AnalysisSession, record: &'a MediaFrame) -> Result<Self, FrameError> {
        use analyzer_core::presentation::ActionKind;

        let mut actions = s
            .presentation()
            .actions_for_record(record.id)
            .filter(|a| !matches!(a.kind, ActionKind::Configure(_)));
        let invalid = |message| VideoIssue::Invalid(message).at(record.id, "vvc.references");
        let (Some(ActionKind::Reconstruct(picture)), None) =
            (actions.next().map(|a| a.kind), actions.next())
        else {
            return Err(invalid("Expected a single VVC reconstruction"));
        };
        Ok(Self {
            record,
            purpose: DecodePurpose::Analysis,
            target: PictureTarget::reconstruction(s, picture).map_err(invalid)?,
        })
    }

    fn new(
        s: &AnalysisSession,
        record: &'a MediaFrame,
        purpose: DecodePurpose,
    ) -> Result<Self, FrameError> {
        let target = PictureTarget::display(s, record.id, purpose)
            .map_err(|e| e.at(record.id, "picture.select"))?;
        Ok(Self {
            record,
            purpose,
            target,
        })
    }

    fn av2_allows_preview(self, s: &AnalysisSession) -> bool {
        let graph = s.presentation();
        let action = match self.target.event {
            Some(event) => graph.display_instruction(event),
            None => graph.action(self.target.producer),
        };
        action
            .and_then(|a| assemblies(s)?.for_action(a))
            .is_some_and(|f| analyzer_inputs::ingest::av2_allows_colour_preview(s, f))
    }

    fn supports_thumbnail(self, s: &AnalysisSession) -> bool {
        let p = self.target;
        s.nearest_restart_before(p.record).is_some()
            && s.frame(p.record)
                .is_some_and(|f| !f.is_corrupted && !f.is_error_propagated)
            && s.presentation()
                .action(p.producer)
                .and_then(|action| assemblies(s)?.for_action(action))
                .is_some_and(|f| f.reconstruction_supported)
    }
}

/// The replay owner commits a checkpoint only after all pictures in the
/// record are consumed. For an early selection the remaining bytes belong
/// to a different picture and are never needed to decode this one.
fn replay<'a, D: Default + 'a>(
    session: &AnalysisSession,
    Selection {
        record,
        purpose,
        target: selection,
    }: Selection<'_>,
    cursor: impl FnOnce(&Av2Path) -> &'a mut Option<Box<Replay<D>>>,
    cancelled: impl FnMut() -> bool,
    blocked: &mut Option<FrameId>,
    mut push: impl FnMut(
        &mut D,
        Record<'_>,
        Option<PictureTarget>,
        &mut dyn FnMut() -> bool,
    ) -> Result<Option<Image>, VideoIssue>,
) -> Result<DecodedVideoFrame, FrameError> {
    let invalid = |summary| VideoIssue::Invalid(summary).at(record.id, "picture.select");
    let target = session
        .frame(selection.record)
        .filter(|f| f.track_id == record.track_id && f.codec == record.codec)
        .ok_or_else(|| invalid("Missing picture producer on the selected track"))?;
    let first = session
        .presentation()
        .action(selection.producer)
        .and_then(|a| a.units.first())
        .ok_or_else(|| invalid("Producer has no physical input"))?;
    let index = assemblies(session).ok_or_else(|| invalid("Missing picture assembly index"))?;
    // A VVC suffix APS belongs to an earlier picture even when a later IDR
    // itself has no need for it. Seek from the original delivery in that case.
    let path = if target.codec == analyzer_inputs::codecs::VVC {
        // An unsupported AU has no checkpoint. Report the rejecting PU
        // before a seek can turn that absence into a generic input error.
        if let Some((frame, error)) = index.vvc_preflight_error(target.id) {
            return Err(VideoIssue::from(error).at(frame, "picture.preflight"));
        }
        let anchor = session
            .reference_lists(target.id)
            .and_then(|lists| lists.replay_start(session, target.id))
            .filter(|&start| {
                session
                    .nearest_restart_before(target.id)
                    .is_some_and(|key| start < key)
            });
        Av2Path {
            anchor,
            ..Default::default()
        }
    } else {
        Av2Path::resolve(session, index, target.id, Some(*first))
    };
    let goal = ReplayGoal::Picture(purpose);
    let seek = Seek {
        session,
        target,
        observe_from: target.id,
        goal,
    };
    let mut selected = None;
    seek.run_from(
        ReplayPlan {
            configuration: Configuration::PerUnit,
            anchor: path.anchor,
            fork: None,
        },
        cursor(&path),
        cancelled,
        blocked,
        |decoder, frame, stop| {
            let mut frames = index.for_record(frame.id).peekable();
            if frames.peek().is_none() {
                if matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta) {
                    return Err("Unresolved picture on the replay path".into());
                }
                return Ok(true);
            }
            while let Some(assembly) = frames.next() {
                if stop() {
                    return Err(VideoIssue::Cancelled);
                }
                if !path.includes(assembly) {
                    continue;
                }
                let chosen = frame.id == target.id && assembly.coded.contains(&(first.0 as usize));
                let input = Record {
                    session,
                    index,
                    assembly,
                    ignore_points: path.ignore_points,
                };
                let image = push(decoder, input, chosen.then_some(selection), stop)?;
                if chosen {
                    selected = image;
                    return Ok(frames.peek().is_none());
                }
            }
            Ok(true)
        },
    )?;
    let image =
        selected.ok_or_else(|| invalid("Missing reconstruction for the selected picture"))?;
    let clock = selection
        .event
        .and_then(|e| session.display_clock_record(e))
        .and_then(|id| session.frame(id))
        .unwrap_or(target);
    let (blocks, block_error) = match image.blocks {
        None => (None, None),
        Some(Ok(map)) => (Some(map), None),
        Some(Err(error)) => (None, Some(error)),
    };
    Ok(DecodedVideoFrame {
        planes: image.planes,
        color: image.color,
        blocks,
        block_error,
        picture_hash: image.hash,
        pts_ms: clock.pts_ms,
        label: image.label,
    })
}

fn supports_thumbnail(s: &AnalysisSession, id: FrameId) -> bool {
    s.frame(id).is_some_and(|f| {
        Selection::new(s, f, DecodePurpose::Thumbnail).is_ok_and(|p| p.supports_thumbnail(s))
    })
}

#[derive(Default)]
enum Vvc {
    #[default]
    Cold,
    Independent(Box<Independent>),
    Layered(Box<vvc_layered::Layered>),
}

struct Independent {
    assembler: Option<(FrameId, VvcAccessUnitAssembler)>,
    decoder: vvc::Decoder,
}

impl Default for Independent {
    fn default() -> Self {
        Self {
            assembler: None,
            decoder: vvc::Decoder::with_block_maps(MAX_BLOCK_BYTES),
        }
    }
}

/// The playback surface shows one verdict. A valid checksum must never
/// mask an invalid declaration or a failing digest of the same picture.
fn retain_verdict(
    result: &mut Option<PictureHashCheck>,
    check: PictureHashCheck,
    require_all: bool,
) {
    let priority = |check: &PictureHashCheck| match check {
        PictureHashCheck::Invalid(_) => 4,
        PictureHashCheck::Unsupported { .. } if !require_all => 0,
        PictureHashCheck::Unsupported { .. }
        | PictureHashCheck::Limit(_)
        | PictureHashCheck::Incomplete(_) => 2,
        _ if check.is_verified() => 1,
        _ => 3,
    };
    if result
        .as_ref()
        .is_none_or(|old| priority(&check) > priority(old))
    {
        *result = Some(check);
    }
}

fn vvc_hash(
    picture: &vvc::Picture,
    record: FrameId,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Option<PictureHashCheck>, VideoIssue> {
    let mut result = None;
    let mut checks = picture.hash_checks();
    loop {
        if stop() {
            return Err(VideoIssue::Cancelled);
        }
        let Some(check) = checks.next() else { break };
        let check = match check {
            vvc::HashCheck::Invalid(error) => PictureHashCheck::Invalid(Box::new(
                VideoIssue::from(error).at(record, "vvc.picture_hash"),
            )),
            vvc::HashCheck::Unsupported { hash_type } => {
                PictureHashCheck::Unsupported { hash_type }
            }
            vvc::HashCheck::Compared { method, y, chroma } => {
                let method = match method {
                    vvc::HashMethod::Md5 => PictureHashMethod::Md5,
                    vvc::HashMethod::Crc => PictureHashMethod::Crc,
                    vvc::HashMethod::Checksum => PictureHashMethod::Checksum,
                };
                PictureHashCheck::Compared { method, y, chroma }
            }
        };
        retain_verdict(&mut result, check, false);
    }
    Ok(result)
}

/// Compare all declarations for one set of cropped samples in a single pass.
fn av2_hash<'a>(
    picture: &av2::Picture,
    record: FrameId,
    declarations: impl Iterator<Item = &'a Av2DecodedFrameHash>,
    require_raw: bool,
    result: &mut Option<PictureHashCheck>,
    stop: &mut dyn FnMut() -> bool,
) -> Result<(), VideoIssue> {
    use av2::hash::HashCheck;
    let mut hashes = None;
    for expected in declarations {
        if stop() {
            return Err(VideoIssue::Cancelled);
        }
        // AV2 declarations can cover different planes or grain stages.
        // A verified digest cannot attest to the scope of a reserved one.
        if let Av2HashType::Reserved(_) = expected.hash_type {
            retain_verdict(
                result,
                PictureHashCheck::Unsupported {
                    hash_type: expected.hash_type.as_u8(),
                },
                true,
            );
            continue;
        }
        let actual = match &hashes {
            Some(value) => value,
            None => hashes.insert(picture.frame_hashes(stop)?.ok_or(VideoIssue::Cancelled)?),
        };
        let method = PictureHashMethod::Md5;
        let comparison = if require_raw && !expected.has_grain {
            actual
                .verify_required_raw(expected)
                .map_err(|error| VideoIssue::from(error).in_record(record))?
        } else {
            actual.verify(expected)
        };
        let check = match comparison {
            HashCheck::Frame { matches } => PictureHashCheck::Frame { method, matches },
            HashCheck::Planes { y, chroma } => PictureHashCheck::Compared { method, y, chroma },
            HashCheck::Unsupported { hash_type } => PictureHashCheck::Unsupported { hash_type },
            HashCheck::WrongPlaneCount | HashCheck::WrongOutputMode => {
                PictureHashCheck::Invalid(Box::new(
                    VideoIssue::Invalid("AV2 hash does not describe this output")
                        .at(record, "av2.picture_hash"),
                ))
            }
        };
        retain_verdict(result, check, true);
    }
    Ok(())
}

impl Record<'_> {
    fn vvc_restart_sets(
        &self,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Vec<(Option<SubUnitId>, VvcNalUnit)>, VideoIssue> {
        use analyzer_inputs::ingest::elementary::VvcRestartParameter;
        let mut sets = Vec::new();
        let mut remaining = codec_vvc::VvcConfig::MAX_PARAMETER_BYTES;
        for parameter in self.index.vvc_restart_parameters(self.assembly) {
            if stop() {
                return Err(VideoIssue::Cancelled);
            }
            sets.push(match parameter {
                VvcRestartParameter::Unit(id) => {
                    let bytes = self.bytes(id, &mut remaining)?;
                    (
                        Some(id),
                        VvcNalUnit::decode_exact(bytes).map_err(vvc::DecodeError::from)?,
                    )
                }
                VvcRestartParameter::Declared { nal, .. } => {
                    remaining = remaining
                        .checked_sub(nal.encoded_len())
                        .ok_or("VVC restart parameter sets exceed byte limit")?;
                    (None, nal.clone())
                }
            });
        }
        Ok(sets)
    }

    fn vvc_group(
        &self,
        stop: &mut dyn FnMut() -> bool,
        mut push: impl FnMut(SubUnitId, VvcNalUnit) -> Result<(), VideoIssue>,
    ) -> Result<(), VideoIssue> {
        use analyzer_inputs::ingest::{elementary::VvcProjection, mpegts::vvc_source};
        let frame = self.assembly;
        let mut remaining = VvcAccessUnitAssembler::<()>::MAX_UNIT_BYTES;
        let transport = vvc_source(self.session, frame.record);
        for (index, i) in frame.group.clone().enumerate() {
            if stop() {
                return Err(VideoIssue::Cancelled);
            }
            // MPEG-TS can repeat an AUD and its parameter sets. Keep those
            // bytes inspectable, but replay exactly the demuxer's logical AU.
            if let Some(ts) = transport
                && ts
                    .nals
                    .get(index)
                    .ok_or("Missing VVC NAL source")?
                    .unit_index
                    .is_none()
            {
                continue;
            }
            let id = SubUnitId(i as u32);
            let projection = self.index.vvc_projection(id);
            if projection == VvcProjection::Excluded {
                continue;
            }
            let bytes = self.bytes(id, &mut remaining)?;
            let mut nal = VvcNalUnit::decode_exact(bytes).map_err(vvc::DecodeError::from)?;
            if let VvcProjection::Rewritten(rewrite) = projection {
                nal = rewrite.apply(&nal).map_err(vvc::DecodeError::from)?;
            }
            push(id, nal)?;
        }
        Ok(())
    }
}

impl Independent {
    fn assemble(
        &mut self,
        record: &Record<'_>,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<VvcAccessUnit, VideoIssue> {
        use analyzer_inputs::ingest::elementary::VvcRestartParameter;

        let frame = record.assembly;
        let FrameSyntax::Vvc {
            operating_point,
            declaration,
            ..
        } = frame.syntax
        else {
            return Err("Expected a VVC access unit".into());
        };
        let parser = if let Some((previous, mut parser)) = self.assembler.take() {
            // A newly selected PPS can have been declared between these
            // two AUs, for example when capture began after its original
            // transmission. Older slots are already in the live assembler.
            if let Some(id) = declaration
                && id > previous
            {
                let updates = record
                    .index
                    .vvc_active_parameters(frame)
                    .filter_map(|p| match p {
                        VvcRestartParameter::Declared { record, nal } if record == id => Some(nal),
                        _ => None,
                    });
                parser
                    .supply_missing_parameters(updates)
                    .map_err(vvc::DecodeError::from)?;
            }
            parser
        } else {
            // Restore earlier slots, including those an IDR does not itself
            // activate. These parameters do not precede the AUD on the wire.
            let sets = record.vvc_restart_sets(stop)?;
            VvcAccessUnitAssembler::try_with_parameter_sets(sets.iter().map(|(_, nal)| nal))
                .map_err(vvc::DecodeError::from)?
        };
        // A seek can start after the original OPI. Use each AU's actual
        // selection so a later CVS may supersede the initial choice.
        let mut parser = parser.with_operating_point(operating_point);
        record.vvc_group(stop, |_, nal| {
            if parser
                .push(nal, ())
                .map_err(vvc::DecodeError::from)?
                .is_some()
            {
                return Err("Multiple pictures in one indexed VVC access unit".into());
            }
            Ok(())
        })?;
        let unit = parser
            .finish_access_unit()
            .map_err(vvc::DecodeError::from)?
            .ok_or("Expected a complete VVC picture")?;
        if unit.operating_point() != operating_point {
            return Err("Replayed VVC operating point changed".into());
        }
        self.assembler = Some((frame.record, parser));
        Ok(unit)
    }
}

impl Vvc {
    fn push(
        &mut self,
        input: Record<'_>,
        chosen: bool,
        target: FrameId,
        verify: bool,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Option<Image>, VideoIssue> {
        // Reassembling only committed pictures creates fresh, contiguous
        // positions even across a damaged NAL. Require the original DPB
        // transition and its proven restart before touching the decoder.
        let id = input.assembly.record;
        let lists = input
            .session
            .reference_lists(id)
            .ok_or("Missing VVC reference index")?;
        if let Some(error) = lists.failure(id) {
            return Err(error.clone().into());
        }
        let FrameSyntax::Vvc {
            poc: Some(expected),
            ref metadata,
            ..
        } = input.assembly.syntax
        else {
            return Err("Unresolved VVC picture order count".into());
        };
        let start = lists
            .replay_start(input.session, id)
            .ok_or("No verified VVC restart point")?;
        if matches!(self, Self::Cold) {
            if start != id {
                return Err("Incomplete VVC replay history".into());
            }
            *self = if input.index.vvc_layered_restart(start).is_some() {
                Self::Layered(Box::new(vvc_layered::Layered::new(start)))
            } else {
                Self::Independent(Box::default())
            };
        }
        let (picture, signal) = match self {
            Self::Cold => unreachable!("selected a VVC replay mode"),
            Self::Layered(replay) => replay.push(&input, start, target, verify, stop)?,
            Self::Independent(replay) => {
                let au = replay.assemble(&input, stop)?;
                // Select the observation-capable backend at refresh, retaining a
                // map only for the inspected picture. Thumbnails need pixels alone.
                let picture = if chosen && verify {
                    replay.decoder.decode(&au)?
                } else {
                    replay.decoder.decode_without_block_map(&au)?
                };
                let signal = au.config().sequence().vui.as_ref().and_then(|v| v.signal());
                (picture, signal)
            }
        };
        if lists.picture(id).is_some_and(|p| p.skipped_rasl()) {
            if picture.is_some() || chosen {
                return Err("Skipped VVC RASL has no reconstruction".into());
            }
            return Ok(None);
        }
        let pic = picture.ok_or("Unexpectedly skipped VVC picture")?;
        if pic.poc() != expected {
            return Err("Reconstructed VVC picture has a different POC".into());
        }
        if !chosen {
            return Ok(None);
        }
        let layout = match pic.chroma_format() {
            VvcChromaFormat::Monochrome => PlaneLayout::Monochrome,
            VvcChromaFormat::Yuv420 => PlaneLayout::Yuv420,
            VvcChromaFormat::Yuv422 => PlaneLayout::Yuv422,
            VvcChromaFormat::Yuv444 => PlaneLayout::Yuv444,
        };
        let planes = VideoPlanes::try_from_rows(
            pic.size(),
            layout,
            pic.bit_depth(),
            |c| pic.rows(c as usize),
            &mut *stop,
        )?;
        Ok(Some(Image {
            planes,
            blocks: verify.then(|| vvc_blocks::capture(input.session, id, &pic)),
            hash: if verify {
                vvc_hash(&pic, input.assembly.record, stop)?
            } else {
                None
            },
            color: h26x_color(
                signal.filter(|_| metadata.as_ref().is_none_or(|m| m.permits_vui_colour())),
            ),
            label: format!(
                "VVC · {} · {}b · POC {}",
                layout.label(),
                pic.bit_depth(),
                pic.poc()
            ),
        }))
    }
}

#[derive(Default)]
struct Av2 {
    assembler: Option<Av2TemporalAssembler>,
    operating_point: Option<Box<Av2PointReplay>>,
    decoder: av2::Decoder,
    last: Option<SubUnitId>,
    last_by_x: std::collections::BTreeMap<u8, SubUnitId>,
    pending: Option<PendingAv2>,
}

struct Av2PointReplay {
    selection: Av2OperatingPointAssembler,
    next_input: usize,
}

struct PendingAv2 {
    physical: std::ops::Range<usize>,
    // Indices in the original TU, including any skipped prefix OBUs.
    selected: Option<Vec<usize>>,
    unit: Av2TemporalUnit,
    next: usize,
}

impl PendingAv2 {
    fn coded(&self, i: usize) -> Result<std::ops::Range<usize>, VideoIssue> {
        let mut range = self
            .unit
            .frames()
            .get(i)
            .ok_or("Missing AV2 frame")?
            .obu_range();
        if let Some(source) = &self.selected {
            let kept = source
                .get(range)
                .filter(|v| !v.is_empty())
                .ok_or("Missing selected AV2 frame")?;
            range = kept[0]..kept[kept.len() - 1] + 1;
        }
        Ok(self.physical.start + range.start..self.physical.start + range.end)
    }
}

struct Av2Reconstruction {
    picture: av2::Picture,
    blocks: Option<Result<av2_blocks::Observation, BlockError>>,
    prediction: Option<av2_references::Prediction>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Inspection {
    Thumbnail,
    Hashes,
    BlocksAndHashes,
}

#[derive(Clone, Copy)]
enum Av2Render<'a> {
    Reconstruction,
    Display,
    Redisplay(&'a FrameAssembly),
}

impl<'a> Av2Render<'a> {
    fn resolve(s: &'a AnalysisSession, target: PictureTarget) -> Result<Self, VideoIssue> {
        let Some(event) = target.event else {
            return Ok(Self::Reconstruction);
        };
        let graph = s.presentation();
        // An implicit output released by an SEF still uses its own producer's
        // grain and metadata. Only the explicit occurrence uses the SEF.
        if !graph.is_explicit_redisplay(event) {
            return Ok(Self::Display);
        }
        let action = target
            .trigger
            .and_then(|id| graph.action(id))
            .ok_or("Missing AV2 show-existing action")?;
        let frame = assemblies(s)
            .and_then(|index| index.for_action(action))
            .ok_or("Missing AV2 show-existing syntax")?;
        // Direct replay stops at the producer, so the decoder never sees
        // this instruction. Check its admission and active declarations too.
        if !frame.reconstruction_supported {
            return Err("Unsupported AV2 show-existing instruction or raw hash declaration".into());
        }
        Ok(Self::Redisplay(frame))
    }
}

// §6.10.1: an unfiltered decoder may ignore all OPS. When an independent
// X skipped another stream's global update, a partial OPS bank would be
// wrong. Leave point-dependent BRT (§6.11), colours and level checks to
// the original, complete assembly. Preserve physical offsets for errors
// from the contiguous external-unit API.
#[derive(Default)]
struct OmittedPoints {
    holes: Vec<std::ops::Range<usize>>,
    projected_end: usize,
}

impl OmittedPoints {
    fn omit(&mut self, record: &Record<'_>, span: &std::ops::Range<usize>, obu: &Av2Obu) -> bool {
        if !record.ignore_points {
            return false;
        }
        if obu.operating_point_set().is_some()
            || matches!(
                obu.buffer_removal_timing(),
                Some(Av2BufferRemovalTiming::OperatingPoints(_))
            )
        {
            if self.holes.is_empty() {
                self.projected_end = span.start;
            }
            self.holes.push(span.clone());
            return true;
        }
        if !self.holes.is_empty() {
            self.projected_end += obu.encoded_len();
        }
        false
    }

    fn error(&self, mut error: codec_av2::errors::Av2CodecError) -> av2::DecodeError {
        use codec_av2::errors::Av2CodecError;
        // Errors about a previous declaration (e.g. av2C after mdat)
        // already have a position outside this compacted sample.
        if let Av2CodecError::Assembly { offset, .. } | Av2CodecError::FrameHeader { offset, .. } =
            &mut error
            && *offset < self.projected_end
        {
            for range in &self.holes {
                if *offset < range.start {
                    break;
                }
                *offset += range.len();
            }
        }
        error.into()
    }
}

impl Av2 {
    fn read_group(
        assembler: &mut Av2TemporalAssembler,
        record: &Record<'_>,
        group: std::ops::Range<usize>,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<(Av2TemporalUnit, Option<Vec<usize>>), VideoIssue> {
        let mut selected = None;
        let mut omitted = OmittedPoints::default();
        let external = record
            .session
            .mp4_av2_declaration(record.assembly.record)
            .is_some();
        let mut remaining = Av2TemporalAssembler::MAX_UNIT_BYTES;
        let mut obus = Vec::new();
        let mut sample = None;
        for i in group.clone() {
            if stop() {
                return Err(VideoIssue::Cancelled);
            }
            let id = SubUnitId(i as u32);
            let bytes = record.bytes(id, &mut remaining)?;
            let obu = Av2Obu::decode_exact(bytes).map_err(av2::DecodeError::from)?;
            let span = &record
                .session
                .sub_unit(id)
                .ok_or("Missing AV2 OBU")?
                .byte_range;
            let offset = span.start;
            if i == group.start
                && (external
                    || obu.header().obu_type != codec_av2::obu::Av2ObuType::TemporalDelimiter)
            {
                sample = Some(offset);
            }
            if omitted.omit(record, span, &obu) {
                selected.get_or_insert_with(|| (0..i - group.start).collect::<Vec<_>>());
                continue;
            }
            if let Some(indices) = &mut selected {
                indices.push(i - group.start);
            }
            if sample.is_some() {
                obus.push(obu);
            } else if assembler
                .push(offset, obu)
                .map_err(av2::DecodeError::from)?
                .is_some()
            {
                return Err("Multiple temporal units in an AV2 group".into());
            }
        }
        let unit = if let Some(offset) = sample {
            assembler
                .assemble_external_unit(offset, obus)
                .map_err(|error| omitted.error(error))?
        } else {
            assembler
                .finish()
                .map_err(av2::DecodeError::from)?
                .ok_or("Missing complete AV2 temporal unit")?
        };
        if group.len() != unit.obus().len() + omitted.holes.len() {
            return Err(av2::DecodeError::MissingReference.into());
        }
        Ok((unit, selected))
    }

    fn preceding_units(
        assembler: &mut Av2TemporalAssembler,
        record: &Record<'_>,
        start: usize,
        mut check: impl FnMut(&Av2TemporalAssembler, Av2TemporalUnit) -> Result<(), VideoIssue>,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<(), VideoIssue> {
        let end = record.assembly.group.start;
        if start > end {
            return Err(av2::DecodeError::MissingReference.into());
        }
        if start == end {
            return Ok(());
        }
        // Replay the original global OBUs, including their physical offsets.
        // The assembler bounds each TU separately and checks every delimiter.
        // A sample boundary is authoritative, including when the entire
        // TU was filtered. Do not feed interleaved audio, configuration
        // records or another track into this description's assembler.
        if let Some(declaration) = record.session.mp4_av2_declaration(record.assembly.record) {
            let mut next = start;
            while next < end {
                if stop() {
                    return Err(VideoIssue::Cancelled);
                }
                let id = SubUnitId(next as u32);
                let unit = record
                    .session
                    .sub_unit(id)
                    .ok_or("Missing AV2 sample input")?;
                let sample = record
                    .session
                    .frame(unit.frame_id)
                    .ok_or("Missing AV2 sample")?;
                if record.index.av2_point_binding(id).is_none()
                    || record.session.mp4_av2_declaration(sample.id) != Some(declaration)
                {
                    next += 1;
                    continue;
                }
                let limit = next
                    .checked_add(sample.sub_units.len())
                    .filter(|&n| n <= end)
                    .ok_or("AV2 sample exceeds the replay interval")?;
                if sample.sub_units.first() != Some(&id)
                    || sample.sub_units.last().map(|i| i.0 as usize) != limit.checked_sub(1)
                {
                    return Err("Disjoint AV2 sample input".into());
                }
                let (tu, _) = Self::read_group(assembler, record, next..limit, stop)?;
                check(assembler, tu)?;
                next = limit;
            }
            return Ok(());
        }
        for i in start..end {
            if stop() {
                return Err(VideoIssue::Cancelled);
            }
            let id = SubUnitId(i as u32);
            let offset = record
                .session
                .sub_unit(id)
                .ok_or("Missing AV2 OBU")?
                .byte_range
                .start;
            let mut budget = Av2TemporalAssembler::MAX_UNIT_BYTES;
            let obu = Av2Obu::decode_exact(record.bytes(id, &mut budget)?)
                .map_err(av2::DecodeError::from)?;
            if let Some(tu) = assembler
                .push(offset, obu)
                .map_err(av2::DecodeError::from)?
            {
                check(assembler, tu)?;
            }
        }
        let last = assembler
            .finish()
            .map_err(av2::DecodeError::from)?
            .ok_or("Missing waiting AV2 temporal unit")?;
        check(assembler, last)
    }

    fn assemble(
        &mut self,
        record: &Record<'_>,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<PendingAv2, VideoIssue> {
        let frame = record.assembly;
        let FrameSyntax::Av2 {
            previous,
            header,
            step,
            recording_start,
            ..
        } = frame.syntax
        else {
            return Err("Expected an AV2 temporal unit".into());
        };
        // Only the original index can distinguish intentionally skipped
        // siblings from a gap in the selected stream.
        let branch = frame.av2_pixel_branch();
        if step == codec_av2::assembly::Av2DecodeStep::Restart {
            if previous.is_none() || branch.is_none() {
                *self = Self::default();
            }
        } else if previous.is_none()
            || (previous != self.last
                && !branch
                    .and_then(|link| link.previous)
                    .is_some_and(|id| self.last_by_x.get(&header.xlayer_id()) == Some(&id)))
        {
            return Err(av2::DecodeError::MissingReference.into());
        }
        if self.assembler.is_none() {
            let point = record.index.requested_av2_operating_point();
            if let Some(choice) = point {
                let binding = record
                    .index
                    .av2_point_binding(SubUnitId(frame.group.start as u32))
                    .ok_or("Missing AV2 operating point binding")?;
                self.operating_point = Some(Box::new(Av2PointReplay {
                    selection: Av2OperatingPointAssembler::new(choice),
                    next_input: binding.replay_start.0 as usize,
                }));
            }
            let declaration = record.session.mp4_av2_declaration(frame.record);
            let mut assembler = if declaration.is_none()
                && !record.index.av2_complete_stream()
                && (recording_start.is_some() || point.is_some())
            {
                Av2TemporalAssembler::for_random_access()
            } else {
                Av2TemporalAssembler::default()
            };
            // Replay the declaration as a whole. A parameter unselected at
            // the key can be activated by a later producer. Its provenance
            // belongs to the sample description, even in a moov after mdat.
            if let Some(config) = declaration {
                let declaration = record
                    .session
                    .frame(config)
                    .ok_or("Missing AV2 declaration")?;
                // Individual declarations have distinct limits checked by
                // the assembler (including the larger limit for QM OBUs).
                let mut remaining = Av2TemporalAssembler::MAX_UNIT_BYTES;
                let mut external = Vec::new();
                let mut omitted = OmittedPoints::default();
                let mut start = None;
                let mut end = None;
                for &id in &declaration.sub_units {
                    if stop() {
                        return Err(VideoIssue::Cancelled);
                    }
                    let unit = record.session.sub_unit(id).ok_or("Missing AV2 parameter")?;
                    let begin = unit.byte_range.start;
                    if unit.frame_id != config || end.is_some_and(|prev| prev != begin) {
                        return Err("Disjoint external AV2 parameter sources".into());
                    }
                    start.get_or_insert(begin);
                    end = Some(unit.byte_range.end);
                    let obu = Av2Obu::decode_exact(record.bytes(id, &mut remaining)?)
                        .map_err(av2::DecodeError::from)?;
                    if !omitted.omit(record, &unit.byte_range, &obu) {
                        external.push(obu);
                    }
                }
                if let Some(offset) = start {
                    assembler
                        .install_external_parameters(offset, &external)
                        .map_err(|error| omitted.error(error))?;
                    if let Some(point) = &mut self.operating_point {
                        point
                            .selection
                            .install_external_parameters(offset, &external)
                            .map_err(av2::DecodeError::from)?;
                    }
                }
            }
            self.assembler = Some(assembler);
        }
        let assembler = self.assembler.as_mut().ok_or("AV2 assembler unavailable")?;
        if let Some(point) = &mut self.operating_point {
            // Even a filtered TU may carry changes for later pictures. Cold
            // replay also restores inherited OPS declarations before a key.
            Self::preceding_units(
                assembler,
                record,
                point.next_input,
                |full, tu| {
                    point
                        .selection
                        .select(full, &tu)
                        .map_err(av2::DecodeError::from)?;
                    Ok(())
                },
                stop,
            )?;
        } else if let Some(start) = recording_start {
            Self::preceding_units(
                assembler,
                record,
                start.0 as usize,
                |_, tu| {
                    if !tu.frames().is_empty() || tu.waiting_xlayers() == 0 {
                        return Err("Unexpected AV2 picture in a waiting interval".into());
                    }
                    Ok(())
                },
                stop,
            )?;
        }
        let (unit, selected) = Self::read_group(assembler, record, frame.group.clone(), stop)?;
        let (unit, selected) = if let Some(point) = &mut self.operating_point {
            let selection = point
                .selection
                .select(assembler, &unit)
                .map_err(av2::DecodeError::from)?;
            let extracted = selection.unit.ok_or("Missing AV2 operating point frame")?;
            point.next_input = frame.group.end;
            (extracted, Some(selection.obu_indices))
        } else {
            (unit, selected)
        };
        // The first instruction can be leading even when a peer in the
        // same temporal unit is active. Check its own reconstruction step.
        let first = if unit
            .frames()
            .first()
            .ok_or("Missing AV2 instruction")?
            .is_discarded()
        {
            codec_av2::assembly::Av2DecodeStep::DiscardLeading
        } else {
            unit.decode_step()
        };
        if first != step {
            return Err(av2::DecodeError::MissingReference.into());
        }
        Ok(PendingAv2 {
            physical: frame.group.clone(),
            selected,
            unit,
            next: 0,
        })
    }

    fn advance(
        &mut self,
        input: &Record<'_>,
        observe: bool,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Option<Av2Reconstruction>, VideoIssue> {
        // Multiple producers may share an IVF/MP4 record or occupy separate
        // raw OBU records. Commit the assembler exactly once, and advance
        // the pixel decoder once for each physical instruction in that TU.
        let mut pending = match self.pending.take() {
            Some(pending) => pending,
            None => self.assemble(input, stop)?,
        };
        let tu = &pending.unit;
        let index = pending.next;
        let frame = tu.frames().get(index).ok_or("Missing AV2 instruction")?;
        if input.assembly.group != pending.physical
            || input.assembly.coded != pending.coded(index)?
        {
            return Err(av2::DecodeError::MissingReference.into());
        }
        let reconstruction = if observe {
            self.decoder
                .decode_frame_with_blocks(tu, index, MAX_BLOCK_BYTES)?
                .map(|observed| Av2Reconstruction {
                    blocks: Some(av2_blocks::capture(
                        input,
                        frame,
                        pending.selected.as_deref(),
                        &observed.picture,
                        observed.blocks,
                    )),
                    picture: observed.picture,
                    prediction: av2_references::prediction(input, frame),
                })
        } else {
            self.decoder
                .decode_frame(tu, index)?
                .map(|picture| Av2Reconstruction {
                    picture,
                    blocks: None,
                    prediction: av2_references::prediction(input, frame),
                })
        };
        if index + 1 == tu.frames().len() {
            let first = SubUnitId(pending.coded(0)?.start as u32);
            self.last = Some(first);
            if input.assembly.av2_pixel_branch().is_some() {
                self.last_by_x.insert(frame.header().xlayer_id(), first);
            } else {
                self.last_by_x.clear();
            }
        } else {
            pending.next += 1;
            self.pending = Some(pending);
        }
        Ok(reconstruction)
    }

    fn push(
        &mut self,
        input: Record<'_>,
        selected: Option<Av2Render<'_>>,
        inspection: Inspection,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Option<Image>, VideoIssue> {
        let verify = inspection != Inspection::Thumbnail;
        let observe = selected.is_some() && inspection == Inspection::BlocksAndHashes;
        let decoded = self.advance(&input, observe, stop)?;
        let Some(selected) = selected else {
            return Ok(None);
        };
        let decoded = decoded.ok_or("An AV2 show-existing action has no new reconstruction")?;
        Self::render(input, selected, verify, decoded, stop)
    }

    fn render(
        input: Record<'_>,
        selected: Av2Render<'_>,
        verify: bool,
        decoded: Av2Reconstruction,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Option<Image>, VideoIssue> {
        let Av2Reconstruction {
            picture: pic,
            blocks,
            ..
        } = decoded;
        let blocks = blocks.map(|b| b.map(BlockMap::new));
        let (output, display, require_raw) = match selected {
            Av2Render::Reconstruction => (input.assembly, false, false),
            Av2Render::Display => (input.assembly, true, false),
            Av2Render::Redisplay(frame) => (frame, true, pic.checks_redisplay_hashes()),
        };
        let FrameSyntax::Av2 {
            color, film_grain, ..
        } = output.syntax
        else {
            return Err("Expected an AV2 temporal unit".into());
        };
        // Thumbnails omit optional inspection, never required raw checks.
        let declarations = (verify || require_raw)
            .then(|| {
                input
                    .index
                    .av2_metadata(SubUnitId(output.coded.start as u32))
            })
            .flatten()
            .map_or(&[][..], |metadata| &metadata.hashes)
            .iter()
            .filter(|h| verify || !h.has_grain);
        let mut hash = None;
        let layout = match pic.chroma_format() {
            codec_av2::seq::Av2ChromaFormat::Monochrome => PlaneLayout::Monochrome,
            codec_av2::seq::Av2ChromaFormat::Yuv420 => PlaneLayout::Yuv420,
            codec_av2::seq::Av2ChromaFormat::Yuv422 => PlaneLayout::Yuv422,
            codec_av2::seq::Av2ChromaFormat::Yuv444 => PlaneLayout::Yuv444,
        };
        let need_display = display
            || declarations
                .clone()
                .any(|h| h.has_grain && h.hash_type == Av2HashType::Md5);
        // A picture request returns the reconstruction even if its declaration
        // covers the grained output. Save it before consuming the picture.
        let before = if !display && need_display && film_grain.is_some() {
            Some(av2_planes(&pic, layout, stop)?)
        } else {
            None
        };
        // An unchanged display accepts both hash stages in the same traversal.
        let split = need_display && film_grain.is_some();
        if split {
            av2_hash(
                &pic,
                output.record,
                declarations.clone().filter(|h| !h.has_grain),
                require_raw,
                &mut hash,
                stop,
            )?;
        }
        let pic = match (need_display, film_grain) {
            (false, _) => pic,
            (true, None) => pic.into_display(None)?,
            (true, Some(source)) => {
                let mut remaining = Av2TemporalAssembler::MAX_PARAMETER_BYTES;
                let obu = Av2Obu::decode_exact(input.bytes(source.obu, &mut remaining)?)
                    .map_err(av2::DecodeError::from)?;
                let grain = obu.film_grain().ok_or("Missing AV2 film grain model")?;
                pic.into_display(Some((grain, source.slot, source.seed)))?
            }
        };
        av2_hash(
            &pic,
            output.record,
            declarations.filter(|h| !split || h.has_grain),
            require_raw,
            &mut hash,
            stop,
        )?;
        let planes = match before {
            Some(planes) => planes,
            None => av2_planes(&pic, layout, stop)?,
        };
        let signal = color.map(analyzer_inputs::av2_signal).unwrap_or_default();
        let conversion =
            if analyzer_inputs::ingest::av2_allows_colour_preview(input.session, output) {
                ColorConversion::new(signal, DefaultMatrix::Bt709)
            } else {
                ColorConversion::components_only(signal)
            };
        Ok(Some(Image {
            planes,
            hash: if verify { hash } else { None },
            blocks,
            color: conversion.with_container(analyzer_inputs::ingest::av2_container_color(
                input.session,
                output,
            )),
            label: format!("AV2 · {} · {}b", layout.label(), pic.bit_depth()),
        }))
    }
}

fn av2_planes(
    pic: &av2::Picture,
    layout: PlaneLayout,
    stop: &mut dyn FnMut() -> bool,
) -> Result<VideoPlanes, VideoIssue> {
    Ok(if pic.bit_depth() == 8 {
        VideoPlanes::try_from_rows(
            pic.size(),
            layout,
            pic.bit_depth(),
            |c| pic.rows_u8(c as usize),
            stop,
        )?
    } else {
        VideoPlanes::try_from_rows(
            pic.size(),
            layout,
            pic.bit_depth(),
            |c| pic.rows_u16(c as usize),
            stop,
        )?
    })
}

impl PictureDecoder for VvcDecoder {
    fn supports_thumbnail(&self, s: &AnalysisSession, id: FrameId) -> bool {
        supports_thumbnail(s, id)
    }

    fn decode(
        &mut self,
        s: &AnalysisSession,
        frame: &MediaFrame,
        purpose: DecodePurpose,
        _capture: Option<&mut crate::prediction::Capture>,
        cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<DecodedVideoFrame, FrameError> {
        let selection = if purpose == DecodePurpose::Analysis {
            Selection::vvc_analysis(s, frame)?
        } else {
            Selection::new(s, frame, purpose)?
        };
        replay(
            s,
            selection,
            |_| &mut self.0,
            cancelled,
            blocked,
            |decoder, input, chosen, stop| {
                decoder.push(
                    input,
                    chosen.is_some(),
                    selection.target.record,
                    !matches!(purpose, DecodePurpose::Thumbnail),
                    stop,
                )
            },
        )
    }
}

fn av2_replay(
    s: &AnalysisSession,
    selection: Selection<'_>,
    inspection: Inspection,
    cursor: &mut Av2Cursor,
    cancelled: &mut dyn FnMut() -> bool,
    blocked: &mut Option<FrameId>,
) -> Result<DecodedVideoFrame, FrameError> {
    let render = Av2Render::resolve(s, selection.target)
        .map_err(|error| error.at(selection.record.id, "av2.show_existing"))?;
    replay(
        s,
        selection,
        |path| cursor.select(path),
        cancelled,
        blocked,
        |decoder, input, chosen, stop| {
            decoder.push(input, chosen.map(|_| render), inspection, stop)
        },
    )
}

/// In MP4, implicit output uses its own coded sample clock. A show-existing
/// action uses its own CTS even if it also releases its original producer.
fn opacity<'a>(
    s: &'a AnalysisSession,
    colour: Selection<'_>,
) -> Result<Option<Selection<'a>>, FrameError> {
    use analyzer_inputs::ingest::mp4::Mp4Av2Plane;
    let clock = colour
        .target
        .event
        .and_then(|e| s.display_clock_record(e))
        .unwrap_or(colour.target.record);
    let graph = s.presentation();
    let invalid = || VideoIssue::SeparateAlpha.at(clock, "av2.alpha");
    // Raw picture requests keep the original coded planes. The occurrence,
    // including an explicit SEF, supplies its own layer association.
    let (id, event) = match colour.target.event.map(|e| s.mp4_av2_plane(e)) {
        Some(Mp4Av2Plane::Colour { opacity }) => {
            (clock, graph.display(opacity).ok_or_else(invalid)?)
        }
        Some(Mp4Av2Plane::MissingOrAmbiguousOpacity) => {
            return Err(
                VideoIssue::Invalid("Missing or ambiguous AV2 embedded alpha output")
                    .at(clock, "av2.alpha"),
            );
        }
        Some(Mp4Av2Plane::Auxiliary(_)) => {
            return Ok(None);
        }
        _ if s.mp4_av2_alpha(colour.record.track_id).is_some() => {
            let id = s.mp4_av2_preview_alpha(clock).ok_or_else(invalid)?;
            let event = graph
                .actions_for_record(id)
                .find_map(|a| graph.instruction_display(a.id))
                .filter(|d| s.display_clock_record(d.id) == Some(id))
                .ok_or_else(invalid)?;
            (id, event)
        }
        _ => return Ok(None),
    };
    let record = graph
        .action(event.trigger)
        .and_then(|a| s.frame(a.record))
        .ok_or_else(invalid)?;
    let mut target = PictureTarget::reconstruction(s, event.target.map_err(|_| invalid())?)
        .map_err(|e| VideoIssue::Invalid(e).at(id, "av2.alpha"))?;
    target.trigger = Some(event.trigger);
    target.event = colour.target.event.map(|_| event.id);
    Ok(Some(Selection {
        record,
        purpose: colour.purpose,
        target,
    }))
}

impl PictureDecoder for Av2Decoder {
    fn scan_pictures(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<analyzer_playback::regions::PictureUses> {
        Some(av2_references::scan(
            s,
            s.frame(id)?,
            &mut self.colour,
            cancelled,
        ))
    }

    fn accepts_separate_alpha(
        &self,
        s: &AnalysisSession,
        frame: &MediaFrame,
        purpose: DecodePurpose,
    ) -> bool {
        match purpose {
            DecodePurpose::Display(id) => s
                .display_clock_record(id)
                .and_then(|clock| s.mp4_av2_preview_alpha(clock)),
            DecodePurpose::Picture(_) | DecodePurpose::Preview(Some(_)) => {
                s.mp4_av2_preview_alpha(frame.id)
            }
            DecodePurpose::Preview(None) | DecodePurpose::Thumbnail | DecodePurpose::Analysis => {
                s.mp4_av2_default_alpha(frame.id)
            }
        }
        .is_some()
    }

    fn supports_thumbnail(&self, s: &AnalysisSession, id: FrameId) -> bool {
        let supported = |selection: Selection<'_>| {
            selection.supports_thumbnail(s)
                && Av2Render::resolve(s, selection.target).is_ok()
                && selection.av2_allows_preview(s)
        };
        s.frame(id).is_some_and(|f| {
            Selection::new(s, f, DecodePurpose::Thumbnail)
                .is_ok_and(|c| supported(c) && opacity(s, c).is_ok_and(|a| a.is_none_or(supported)))
        })
    }

    fn decode(
        &mut self,
        s: &AnalysisSession,
        frame: &MediaFrame,
        purpose: DecodePurpose,
        _capture: Option<&mut crate::prediction::Capture>,
        mut cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<DecodedVideoFrame, FrameError> {
        let colour = Selection::new(s, frame, purpose)?;
        let thumbnail = matches!(purpose, DecodePurpose::Thumbnail);
        if thumbnail && !colour.av2_allows_preview(s) {
            return Err(VideoIssue::Invalid(
                "AV2 pixel channel declarations do not define an RGB image",
            )
            .at(frame.id, "av2.pixi"));
        }
        let alpha = opacity(s, colour)?;
        let mut image = av2_replay(
            s,
            colour,
            if thumbnail {
                Inspection::Thumbnail
            } else {
                Inspection::BlocksAndHashes
            },
            &mut self.colour,
            &mut cancelled,
            blocked,
        )?;
        let Some(alpha) = alpha else {
            self.alpha = Av2Cursor::default();
            return Ok(image);
        };
        // Never use the mask's failure to mark a colour GOP as damaged.
        let id = alpha.record.id;
        // A composited image owns only the colour producer's block map.
        // Selecting the mask itself obtains the mask's own observation.
        let mask = av2_replay(
            s,
            alpha,
            if thumbnail {
                Inspection::Thumbnail
            } else {
                Inspection::Hashes
            },
            &mut self.alpha,
            &mut cancelled,
            &mut None,
        )?;
        if mask.picture_hash.as_ref().is_some_and(|h| {
            matches!(
                h,
                PictureHashCheck::Invalid(_)
                    | PictureHashCheck::Frame { matches: false, .. }
                    | PictureHashCheck::Compared { y: false, .. }
            )
        }) {
            return Err(VideoIssue::Invalid("AV2 opacity hash mismatch").at(id, "av2.alpha"));
        }
        image.planes = if alpha.record.track_id == colour.record.track_id {
            image.planes.with_opacity_luma(mask.planes, cancelled)
        } else {
            image.planes.with_opacity_from(mask.planes, cancelled)
        }
        .map_err(|e| VideoIssue::from(e).at(id, "av2.alpha"))?;
        image.label.push_str(" + alpha");
        Ok(image)
    }
}
