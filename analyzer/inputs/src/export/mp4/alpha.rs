//! A selected colour sample owns its linked opacity sample irrespective of
//! mdat interleaving. The two parameter histories can require different preroll.
use super::{
    AnalysisSession, AnalyzerError, AnalyzerResult, Av2AlphaEntry, Av2PairSample, Av2PairValidator,
    Av2RemuxEntry, BTreeMap, Entry, ExportRange, FrameId, FrameKind, Movie, Mp4Av2Alpha, TrackId,
    TrackIndex, av2_entry, check_av2_range, missing, video_sample,
};
use yams_diagnostics::ResultExt;

pub(super) struct Linked<'a> {
    binding: &'a Mp4Av2Alpha,
    auxiliary: &'a TrackIndex,
    track: TrackId,
}

impl<'a> Linked<'a> {
    pub(super) fn new(
        binding: &'a Mp4Av2Alpha,
        index: &'a imbl::HashMap<TrackId, TrackIndex>,
    ) -> AnalyzerResult<Self> {
        let &[track] = &*binding.related_tracks else {
            return Err(missing());
        };
        Ok(Self {
            binding,
            auxiliary: index.get(&track).ok_or_else(missing)?,
            track,
        })
    }

    /// Walk both sparse parameter histories backwards just once. A key
    /// that inherited a parameter before the cut is not a common restart.
    pub(super) fn start(
        &self,
        session: &AnalysisSession,
        colour: &TrackIndex,
        range: ExportRange,
        checkpoint: &mut dyn FnMut() -> AnalyzerResult<()>,
    ) -> AnalyzerResult<usize> {
        let (first, last, _) = colour.within(range).ok_or_else(missing)?;
        let pairs = self.binding.samples();
        let end = pairs.partition_point(|&(id, _)| id <= last);
        let mut earliest = (
            first,
            self.binding.coded_auxiliary(first).ok_or_else(missing)?,
        );
        let previous = |track: &TrackIndex, id: FrameId| {
            let order = &track.av2_preroll;
            let next = order.partition_point(|&(a, _)| a < id);
            order
                .get(next)
                .filter(|&&(a, _)| a == id)
                .map(|&(_, source)| source)
        };
        let key = |id| {
            session
                .frame(id)
                .is_some_and(|f| f.kind == FrameKind::VideoKey)
        };
        for &(c, a) in pairs[..end].iter().rev() {
            checkpoint()?;
            if c < first && !range.snap_to_gop_idr {
                break;
            }
            if let Some(source) = previous(colour, c) {
                earliest.0 = earliest.0.min(source);
            }
            if let Some(source) = previous(self.auxiliary, a) {
                earliest.1 = earliest.1.min(source);
            }
            if c <= earliest.0 && a <= earliest.1 && key(c) && key(a) {
                return Ok(range.start_frame.min(c.0 as usize));
            }
        }
        Err(AnalyzerError::InvalidRange(
            "AV2 colour and alpha require a common closed random access point".into(),
        ))
    }

    pub(super) fn prepare(
        &self,
        session: &AnalysisSession,
        range: ExportRange,
        colour: &BTreeMap<u32, Av2RemuxEntry>,
        alpha: &mut BTreeMap<u32, Av2AlphaEntry>,
        video_edit: Option<mp4_adapter::mux::VideoPresentation>,
        checkpoint: &mut dyn FnMut() -> AnalyzerResult<()>,
    ) -> AnalyzerResult<(usize, usize)> {
        let pairs = self.binding.samples();
        let begin = pairs.partition_point(|&(id, _)| (id.0 as usize) < range.start_frame);
        let end = pairs.partition_point(|&(id, _)| id.0 as usize <= range.end_frame);
        let pairs = &pairs[begin..end];
        let &(_, first) = pairs.first().ok_or_else(missing)?;
        let &(_, last) = pairs.last().ok_or_else(missing)?;
        self.auxiliary.check(first, last)?;
        check_av2_range(session, self.track, first, last)?;
        let mut state = Av2PairValidator::default();
        let mut bytes = 0_usize;
        let mut configs = 0;
        let mut previous = None;
        for &(c, a) in pairs {
            checkpoint()?;
            if let Some((id, kind)) = self.binding.visual_issue(c) {
                return Err(super::group_error(id, kind));
            }
            let (declaration, desc) = av2_entry(session, a)?;
            if previous.replace(declaration) != Some(declaration) {
                configs += 1;
            }
            if let Entry::Vacant(slot) = alpha.entry(desc.index) {
                slot.insert(
                    Av2AlphaEntry::decode_exact(
                        session.source.slice_bytes(desc.range.clone())?,
                        desc.index,
                    )
                    .diagnose(AnalyzerError::Container)?,
                );
            }
            let input = pair(session, c, a, colour, alpha)?;
            bytes = bytes
                .checked_add(input.alpha.payload.len())
                .ok_or_else(missing)?;
            state.validate(input).diagnose(AnalyzerError::Container)?;
        }
        state
            .finish_with_presentation(video_edit)
            .diagnose(AnalyzerError::Container)?;
        Ok((bytes, configs))
    }
}

pub(super) fn pair<'a>(
    session: &'a AnalysisSession,
    c: FrameId,
    a: FrameId,
    colour: &'a BTreeMap<u32, Av2RemuxEntry>,
    alpha: &'a BTreeMap<u32, Av2AlphaEntry>,
) -> AnalyzerResult<Av2PairSample<'a>> {
    let (slot, _, video) = video_sample(session, c)?;
    let (aux, _, mask) = video_sample(session, a)?;
    // The same two physical records are supplied to preflight and mux.
    // Reaching the end of the selected range alone cannot release a DPB.
    let end_of_bitstream = crate::ingest::elementary::assemblies(session).is_some_and(|index| {
        index.av2_end_outputs(c).is_some() && index.av2_end_outputs(a).is_some()
    });
    Ok(Av2PairSample {
        end_of_bitstream,
        colour_entry: colour.get(&slot).ok_or_else(missing)?,
        colour_config: session.mp4_config(c).ok_or_else(missing)?,
        colour: video,
        alpha_entry: alpha.get(&aux).ok_or_else(missing)?,
        alpha: mask,
    })
}
