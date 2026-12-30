//! A bounded projection over an indexed sample. All links keep the identity
//! of the event they represent, including a display of an earlier picture.
use analyzer_core::{
    AnalysisEntity, AnalysisKey, AnalysisSession, FrameId, ViewKind,
    presentation::{
        ActionKind, AuxiliaryPlane, DisplayEvent, DisplayRelease, PictureId, PictureOutput,
    },
};
use rust_i18n::t;

impl crate::VideoPin {
    /// A reference-list slot names the reconstruction in a coded record.
    /// The same record can release an entirely different picture for display.
    pub fn for_reference(session: &AnalysisSession, frame: FrameId) -> Option<Self> {
        use analyzer_playback::VideoSelection;
        session.frame(frame)?;
        let graph = session.presentation();
        let mut pictures = graph
            .actions_for_record(frame)
            .filter_map(|a| match a.kind {
                ActionKind::Reconstruct(id) => Some(id),
                _ => None,
            });
        let selection = match pictures.next() {
            Some(_) if pictures.next().is_some() => return None,
            Some(id)
                if graph.picture(id)?.output != PictureOutput::Immediate
                    || !VideoSelection::Default.is_record_preview(session, frame) =>
            {
                VideoSelection::Picture(id)
            }
            _ => VideoSelection::Default,
        };
        Some(Self { frame, selection })
    }

    pub fn analysis_key(self, session: &AnalysisSession) -> Option<AnalysisKey> {
        crate::VideoStep {
            id: self.frame,
            selection: self.selection,
            at: None,
        }
        .analysis_key(session)
    }

    /// Fits labels that already supply the record's "#" prefix.
    pub fn label(self) -> String {
        use analyzer_playback::VideoSelection;
        let record = self.frame.0;
        match self.selection {
            VideoSelection::Default => record.to_string(),
            VideoSelection::Action(id) => {
                t!("video_id_action", record = record, id = id.0).into_owned()
            }
            VideoSelection::Picture(id) => {
                t!("video_id_picture", record = record, id = id.0).into_owned()
            }
            VideoSelection::Display(id) => {
                t!("video_id_display", record = record, id = id.0).into_owned()
            }
        }
    }
}

pub struct PresentationLink {
    pub key: AnalysisKey,
    pub label: String,
}
pub struct PresentationRow {
    pub action: PresentationLink,
    pub picture: Option<PresentationLink>,
    pub display: Option<PresentationLink>,
    /// Each coded input is a separate selection, including units contributed
    /// by a later record. Do not synthesize a range between disjoint inputs.
    pub units: Vec<PresentationLink>,
    pub units_omitted: usize,
    pub note: String,
}
pub struct PresentationPanel {
    pub title: &'static str,
    pub rows: Vec<PresentationRow>,
    pub omitted: usize,
}

impl PresentationPanel {
    /// Multiple displays can share the same trigger and byte anchor.
    pub fn row_for(&self, key: AnalysisKey) -> Option<&PresentationRow> {
        self.rows.iter().find(|row| {
            row.action.key == key
                || row.picture.as_ref().is_some_and(|link| link.key == key)
                || row.display.as_ref().is_some_and(|link| link.key == key)
        })
    }
}

pub fn project_presentation(
    session: &AnalysisSession,
    record: FrameId,
) -> Option<PresentationPanel> {
    let frame = session.frame(record)?;
    let graph = session.presentation();
    let view = session
        .queries()
        .analyzers()?
        .views(frame.codec.id()?)
        .iter()
        .find(|v| v.kind == ViewKind::Presentation)?;
    let link = |entity, label| {
        Some(PresentationLink {
            key: session.analysis_key(view.key, entity)?,
            label,
        })
    };
    let label_plane = |name: &mut String, role: Option<AuxiliaryPlane>| {
        let Some(role) = role else { return };
        let suffix = match role {
            AuxiliaryPlane::Alpha => t!("presentation_alpha"),
            AuxiliaryPlane::Depth => t!("presentation_depth"),
            AuxiliaryPlane::ObjectMask => t!("presentation_object_mask"),
            AuxiliaryPlane::Segmentation => t!("presentation_segmentation"),
            AuxiliaryPlane::GainMap => t!("presentation_gain_map"),
            AuxiliaryPlane::Unspecified(code) => t!("presentation_unspecified_plane", code = code),
            AuxiliaryPlane::Reserved(code) => t!("presentation_reserved_plane", code = code),
            AuxiliaryPlane::Conflicting => t!("presentation_conflicting_planes"),
        };
        name.push_str(&suffix);
    };
    let picture = |id: PictureId| {
        let picture = graph.picture(id)?;
        let producer = graph.action(picture.producer)?;
        let mut name = t!(
            "presentation_picture",
            id = id.0,
            record = producer.record.0
        )
        .into_owned();
        if let Some(layer) = picture.layer {
            if let Some(x) = layer.extended {
                name.push_str(&format!(" · T{} M{} X{x}", layer.temporal, layer.spatial));
            } else {
                name.push_str(&format!(" · T{} S{}", layer.temporal, layer.spatial));
            }
        }
        label_plane(&mut name, graph.picture_plane(id));
        link(AnalysisEntity::Picture(id), name)
    };
    let display = |event: &DisplayEvent| {
        let trigger = graph.action(event.trigger)?;
        let mut label = match event.release {
            DisplayRelease::Instruction => t!(
                "presentation_display",
                id = event.id.0,
                record = trigger.record.0
            ),
            DisplayRelease::EndOfBitstream => t!(
                "presentation_end_of_bitstream",
                id = event.id.0,
                record = trigger.record.0
            ),
        }
        .into_owned();
        label_plane(&mut label, graph.auxiliary_plane(event.id));
        link(AnalysisEntity::Display(event.id), label)
    };
    let mut rows = Vec::new();
    const MAX_ROWS: usize = 16;
    let mut omitted = 0;
    let entries = graph.actions_for_record(record).flat_map(|action| {
        // A deferred picture links to its display from the producer. Also
        // expose it on a later trigger record, once per occurrence.
        let events = graph.displays_for_action(action.id).filter(move |event| {
            action.display == Some(event.id)
                || event
                    .target
                    .ok()
                    .and_then(|id| graph.picture(id))
                    .and_then(|p| graph.action(p.producer))
                    .is_some_and(|producer| producer.record != record)
        });
        action
            .display
            .is_none()
            .then_some((action, None))
            .into_iter()
            .chain(events.map(move |event| (action, Some(event))))
    });
    for (action, event) in entries {
        if matches!(action.kind, ActionKind::Configure(_)) {
            continue;
        }
        if rows.len() == MAX_ROWS {
            omitted += 1;
            continue;
        }
        let (target, occurrence, note) = match action.kind {
            ActionKind::Reconstruct(id) => {
                let id = event.and_then(|e| e.target.ok()).unwrap_or(id);
                let output = graph.picture(id)?.output;
                let occurrence = event.or_else(|| match output {
                    // Leave a request in this record on its own row. A request
                    // in another record can still be reached from the producer.
                    PictureOutput::Hidden => graph
                        .first_display_for_picture(id)
                        .filter(|e| graph.action(e.trigger).is_some_and(|a| a.record != record)),
                    _ => graph.reconstruction_display(id),
                });
                let note = match output {
                    PictureOutput::Immediate => t!("presentation_visible"),
                    PictureOutput::Hidden => t!("presentation_hidden"),
                    PictureOutput::Implicit if occurrence.is_some() => {
                        t!("presentation_implicit_confirmed")
                    }
                    PictureOutput::Implicit => t!("presentation_implicit"),
                    PictureOutput::Unknown => t!("presentation_unconfirmed"),
                };
                (picture(id), occurrence, note.into_owned())
            }
            ActionKind::ShowExisting { slot } => {
                let target = event.and_then(|e| e.target.ok());
                let note = match event.map(|e| (e.id, e.target)) {
                    Some((_, Err(error))) => error.to_string(),
                    Some((id, _)) if graph.is_explicit_redisplay(id) => {
                        t!("presentation_repeat", slot = slot).into_owned()
                    }
                    Some(_) => t!("presentation_implicit_confirmed").into_owned(),
                    None => t!("presentation_slot_unconfirmed", slot = slot).into_owned(),
                };
                (target.and_then(picture), event, note)
            }
            ActionKind::Unresolved(reason) => (None, event, reason.to_string()),
            ActionKind::Configure(_) => continue,
        };
        const MAX_UNITS: usize = 8;
        let units = action
            .units
            .iter()
            .take(MAX_UNITS)
            .filter_map(|&id| {
                let unit = session.sub_unit(id)?;
                link(
                    AnalysisEntity::Unit(id),
                    format!("#{} · {}", unit.frame_id.0, unit.label),
                )
            })
            .collect::<Vec<_>>();
        rows.push(PresentationRow {
            units_omitted: action.units.len() - units.len(),
            units,
            action: link(
                AnalysisEntity::Action(action.id),
                t!(
                    "presentation_action",
                    id = action.id.0,
                    count = action.units.len()
                )
                .into_owned(),
            )?,
            picture: target,
            display: occurrence.and_then(display),
            note,
        });
    }
    (!rows.is_empty()).then_some(PresentationPanel {
        title: view.title,
        rows,
        omitted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppCommand, WorkspaceEngine};
    use analyzer_core::{
        AnalysisEntity, FrameId,
        presentation::{DisplayEventId, PictureId},
    };
    use analyzer_playback::VideoSelection;

    fn vp9() -> AnalysisSession {
        with_first_record(&[0x84, 0, 0x80])
    }

    fn with_first_record(first: &[u8]) -> AnalysisSession {
        // The first inter frame is hidden and fills slot 2. The following
        // record carries only show_existing_frame for that slot.
        let mut ivf = b"DKIF\0\0\x20\0VP90\0\x01\x90\0".to_vec();
        for n in [24_000_u32, 1001, 2, 0] {
            ivf.extend_from_slice(&n.to_le_bytes())
        }
        for (ts, data) in [(0_u64, first), (1, &[0x8a][..])] {
            ivf.extend_from_slice(&(data.len() as u32).to_le_bytes());
            ivf.extend_from_slice(&ts.to_le_bytes());
            ivf.extend_from_slice(data);
        }
        analyzer_inputs::Inputs::from_bytes("show.ivf", ivf.into(), None).unwrap()
    }

    #[test]
    fn auxiliary_planes_have_named_links_without_adding_playback_steps() {
        for (plane, suffix) in [
            (AuxiliaryPlane::Alpha, t!("presentation_alpha")),
            (AuxiliaryPlane::Depth, t!("presentation_depth")),
            (AuxiliaryPlane::GainMap, t!("presentation_gain_map")),
            (
                AuxiliaryPlane::Unspecified(137),
                t!("presentation_unspecified_plane", code = 137),
            ),
            (
                AuxiliaryPlane::Reserved(203),
                t!("presentation_reserved_plane", code = 203),
            ),
            (
                AuxiliaryPlane::Segmentation,
                t!("presentation_segmentation"),
            ),
        ] {
            let s = analyzer_inputs::Inputs::from_bytes(
                "planes.mp4",
                analyzer_inputs::demo::build_av2_auxiliary_mp4(plane),
                None,
            )
            .unwrap();
            let panel = project_presentation(&s, FrameId(2)).unwrap();
            let pictures: Vec<_> = panel
                .rows
                .iter()
                .filter_map(|r| r.picture.as_ref())
                .collect();
            assert_eq!(pictures.len(), 2);
            assert!(pictures[1].label.ends_with(suffix.as_ref()));
            assert!(!pictures[0].label.ends_with(suffix.as_ref()));
            let displays: Vec<_> = panel
                .rows
                .iter()
                .filter_map(|row| row.display.as_ref())
                .collect();
            assert_eq!(displays.len(), 2);
            assert_eq!(
                displays[1].key.entity,
                AnalysisEntity::Display(DisplayEventId(3))
            );
            assert!(
                displays[1].label.ends_with(suffix.as_ref()),
                "{}",
                displays[1].label
            );
            assert!(!displays[0].label.ends_with(suffix.as_ref()));

            let (mut engine, _) = WorkspaceEngine::new(vec![("planes".into(), None, s)]);
            engine.reduce(AppCommand::SetAnalysisView(crate::AnalysisView::Video));
            let tab = engine.active_tab();
            let track = tab.session.frame(FrameId(2)).unwrap().track_id;
            let steps: Vec<_> = tab.video_steps(track, None).collect();
            assert_eq!(steps.len(), 3);
            for (i, step) in steps.iter().enumerate() {
                assert_eq!(
                    *step,
                    crate::VideoStep::at_record(&tab.session, FrameId(i as u32 + 1))
                );
                assert_eq!(step.at, Some(i as i64 * 40_000));
                assert_eq!(
                    step.selection,
                    VideoSelection::Display(DisplayEventId(2 * i as u32))
                );
            }

            engine.reduce(AppCommand::SelectAnalysis(displays[1].key));
            let tab = engine.active_tab();
            assert_eq!(
                tab.decode_selection,
                VideoSelection::Display(DisplayEventId(3))
            );
            assert_eq!(tab.selection.selected_frame, Some(FrameId(2)));
            assert_eq!(tab.presentation_position(), Some((track, 40_000)));
        }
    }

    #[test]
    fn output_notes_follow_each_picture_even_when_an_ivf_record_contains_two() {
        let av2 = analyzer_inputs::Inputs::from_bytes(
            "sample.ivf",
            include_bytes!("../../../inputs/tests/svt-av2.ivf")
                .as_slice()
                .into(),
            None,
        )
        .unwrap();
        let panel = project_presentation(&av2, FrameId(1)).unwrap();
        assert_eq!(panel.rows.len(), 2);
        let deferred = &panel.rows[0];
        let shown = &panel.rows[1];
        assert_eq!(deferred.note, t!("presentation_implicit_confirmed"));
        assert_eq!(shown.note, t!("presentation_visible"));
        for (row, unit, event) in [(deferred, 4, 2), (shown, 6, 1)] {
            let key = row.picture.as_ref().unwrap().key;
            assert_eq!(
                av2.resolve_analysis(key),
                Some(analyzer_core::EntityAnchor::SubUnit(
                    analyzer_core::SubUnitId(unit)
                )),
            );
            let display = row.display.as_ref().unwrap().key;
            assert_eq!(panel.row_for(display).unwrap().note, row.note);
            assert_eq!(panel.row_for(key).unwrap().note, row.note);
            assert_eq!(
                display.entity,
                AnalysisEntity::Display(analyzer_core::presentation::DisplayEventId(event))
            );
            assert_eq!(
                av2.resolve_analysis(display),
                Some(analyzer_core::EntityAnchor::SubUnit(
                    analyzer_core::SubUnitId(6)
                ))
            );
        }
        let (mut engine, _) = WorkspaceEngine::new(vec![("sample.ivf".into(), None, av2)]);
        let mut previous = engine.active_tab().decode_gen;
        for (row, event) in [(shown, 1), (deferred, 2)] {
            let effects = engine.reduce(AppCommand::SelectAnalysis(
                row.display.as_ref().unwrap().key,
            ));
            assert_eq!(
                engine.active_tab().decode_selection,
                VideoSelection::Display(DisplayEventId(event))
            );
            assert_ne!(previous, engine.active_tab().decode_gen);
            assert_eq!(
                effects
                    .iter()
                    .filter(|e| matches!(e, crate::AppEffect::DecodeFrame { .. }))
                    .count(),
                1
            );
            previous = engine.active_tab().decode_gen;
        }
        for (command, event) in [
            (AppCommand::NavigateBack, 1),
            (AppCommand::NavigateForward, 2),
        ] {
            engine.reduce(command);
            assert_eq!(
                engine.active_tab().decode_selection,
                VideoSelection::Display(DisplayEventId(event))
            );
        }
        let vvc = analyzer_inputs::Inputs::from_bytes(
            "sample.vvc",
            include_bytes!("../../../inputs/tests/vtm.vvc")
                .as_slice()
                .into(),
            None,
        )
        .unwrap();
        let panel = project_presentation(&vvc, FrameId(5)).unwrap();
        assert_eq!(panel.rows[0].note, t!("presentation_visible"));
        assert_eq!(
            panel.rows[0].display.as_ref().unwrap().key.entity,
            AnalysisEntity::Display(DisplayEventId(0))
        );
        let (mut engine, _) = WorkspaceEngine::new(vec![("sample.vvc".into(), None, vvc)]);
        engine.reduce(AppCommand::SelectAnalysis(
            panel.rows[0].picture.as_ref().unwrap().key,
        ));
        assert_eq!(
            engine.active_tab().decode_selection,
            VideoSelection::Picture(PictureId(0))
        );
    }

    #[test]
    fn excluded_trigger_keeps_the_visible_step_only_for_an_explicit_display() {
        let input = analyzer_inputs::demo::edited_pair::edited_pair([(40, 7200); 2], 10_800);
        let s = analyzer_inputs::Inputs::from_bytes("edit.mp4", input, None).unwrap();
        let trigger = FrameId(7);
        let owner = FrameId(5);
        let event = s
            .presentation()
            .displays_for_record(trigger)
            .next()
            .unwrap()
            .id;
        let selection = VideoSelection::Display(event);
        let default = crate::VideoStep::at_record(&s, trigger);
        assert_eq!(
            (default.id, default.at, default.selection),
            (trigger, None, VideoSelection::Default)
        );
        assert!(default.selection.producer(&s, trigger).is_none());
        let step = crate::VideoStep::at_selection(&s, trigger, selection);
        assert_eq!(
            (step.id, step.at, step.selection),
            (trigger, Some(0), selection)
        );
        assert_eq!(selection.producer(&s, trigger).unwrap().record, owner);
        let track = s.frame(trigger).unwrap().track_id;
        let (engine, _) = WorkspaceEngine::new(vec![("edit.mp4".into(), None, s)]);
        assert!(
            engine
                .active_tab()
                .video_steps(track, None)
                .any(|item| item == step)
        );
    }

    #[test]
    fn terminal_display_in_its_own_record_keeps_an_explicit_selection() {
        let ivf = include_bytes!("../../../inputs/tests/svt-av2.ivf");
        let raw = [&ivf[44..286], &ivf[298..530]].concat();
        let session = analyzer_inputs::InputOptions::default()
            .with_av2_complete_stream()
            .open_source(
                analyzer_inputs::ByteSource::from_bytes("stream.av2", raw.into()),
                analyzer_inputs::formats::AV2_OBU,
            )
            .unwrap();
        let record = FrameId(4);
        let panel = project_presentation(&session, record).unwrap();
        assert_eq!(panel.rows.len(), 1);
        let link = panel.rows[0].display.as_ref().unwrap();
        assert_eq!(
            link.label,
            t!("presentation_end_of_bitstream", id = 1, record = 4)
        );
        let selection = VideoSelection::Display(DisplayEventId(1));
        assert_eq!(VideoSelection::for_record(&session, record), selection);
        assert!(!selection.is_record_preview(&session, record));
        let (mut engine, _) = WorkspaceEngine::new(vec![("stream.av2".into(), None, session)]);
        engine.reduce(AppCommand::SelectAnalysis(link.key));
        assert_eq!(engine.active_tab().decode_selection, selection);
    }

    #[test]
    fn implicit_picture_links_the_origin_and_trigger_without_inventing_an_eof_event() {
        let ivf = include_bytes!("../../../inputs/tests/svt-av2.ivf");
        let read = |end| {
            let bytes = [&ivf[44..286], &ivf[298..end]].concat();
            analyzer_inputs::Inputs::from_bytes("sample.av2", bytes.into(), None).unwrap()
        };
        let prefix = read(530);
        let pending = project_presentation(&prefix, FrameId(4)).unwrap();
        assert_eq!(pending.rows[0].note, t!("presentation_implicit"));
        assert!(pending.rows[0].display.is_none());

        let s = read(ivf.len());
        let origin = project_presentation(&s, FrameId(4)).unwrap();
        let trigger = project_presentation(&s, FrameId(6)).unwrap();
        assert_eq!(origin.rows.len(), 1);
        assert_eq!(trigger.rows.len(), 2);
        assert_eq!(trigger.rows[0].action.key, trigger.rows[1].action.key);
        let picture = origin.rows[0].picture.as_ref().unwrap().key;
        let display = origin.rows[0].display.as_ref().unwrap().key;
        assert_eq!(trigger.rows[1].picture.as_ref().unwrap().key, picture);
        assert_eq!(trigger.rows[1].display.as_ref().unwrap().key, display);
        assert_ne!(trigger.rows[0].display.as_ref().unwrap().key, display);
        assert_eq!(
            trigger.row_for(display).unwrap().note,
            t!("presentation_implicit_confirmed")
        );
        let (mut engine, _) = WorkspaceEngine::new(vec![("sample.av2".into(), None, s)]);
        for (key, frame) in [(picture, FrameId(4)), (display, FrameId(6))] {
            engine.reduce(AppCommand::SelectAnalysis(key));
            let selection = &engine.active_tab().selection;
            assert_eq!(selection.selected_frame, Some(frame));
            assert_eq!(selection.analysis, Some(key));
        }
    }

    #[test]
    fn av2_implicit_output_and_redisplay_at_one_trigger_keep_distinct_links() {
        use analyzer_inputs::{Inputs, demo::build_av2_repeat_ivf};

        for (hint, explicit, implicit) in [(1, 1, 2), (3, 2, 1)] {
            let s = Inputs::from_bytes("repeat.ivf", build_av2_repeat_ivf(hint), None).unwrap();
            let producer = project_presentation(&s, FrameId(1)).unwrap();
            let trigger = project_presentation(&s, FrameId(2)).unwrap();
            let origin = &producer.rows[0];
            let display = origin.display.as_ref().unwrap().key;
            assert_eq!(
                display.entity,
                AnalysisEntity::Display(DisplayEventId(implicit))
            );
            assert_eq!(trigger.rows.len(), 2);
            let (mut engine, _) = WorkspaceEngine::new(vec![("repeat".into(), None, s)]);
            engine.reduce(AppCommand::SetAnalysisView(crate::AnalysisView::Video));
            let tab = engine.active_tab();
            let track = tab.session.frame(FrameId(1)).unwrap().track_id;
            let steps: Vec<_> = tab.video_steps(track, None).collect();
            assert_eq!(steps.len(), 3);
            assert_eq!(
                crate::VideoStep::at_selection(
                    &tab.session,
                    FrameId(1),
                    VideoSelection::Picture(PictureId(1)),
                ),
                steps[implicit as usize]
            );
            for (index, row) in trigger.rows.iter().enumerate() {
                let event = DisplayEventId(index as u32 + 1);
                assert_eq!(row.action.key, trigger.rows[0].action.key);
                assert_eq!(
                    row.picture.as_ref().unwrap().key,
                    origin.picture.as_ref().unwrap().key
                );
                assert_eq!(
                    row.display.as_ref().unwrap().key.entity,
                    AnalysisEntity::Display(event)
                );
                if event.0 == explicit {
                    assert_eq!(row.note, t!("presentation_repeat", slot = 1));
                } else {
                    assert_eq!(row.note, t!("presentation_implicit_confirmed"));
                }
                engine.reduce(AppCommand::SelectAnalysis(
                    row.display.as_ref().unwrap().key,
                ));
                let tab = engine.active_tab();
                assert_eq!(tab.decode_selection, VideoSelection::Display(event));
                assert_eq!(tab.selection.selected_frame, Some(FrameId(2)));
                assert_eq!(tab.video_producer(), Some(FrameId(1)));
                assert_eq!(tab.presentation_position(), None);
            }
        }
    }

    #[test]
    fn vvc_lost_reference_exposes_only_the_unconfirmed_reconstruction() {
        let vtm = include_bytes!("../../../inputs/tests/vtm.vvc");
        // Remove the second AU so POC 2 has no confirmed reference chain.
        let bytes = [&vtm[..364], &vtm[462..]].concat();
        let session = analyzer_inputs::Inputs::from_bytes("lost.vvc", bytes.into(), None).unwrap();
        let graph = session.presentation();
        let picture = graph.picture(PictureId(1)).unwrap();
        assert_eq!(picture.output, PictureOutput::Unknown);
        let frame = graph.action(picture.producer).unwrap().record;
        assert!(graph.first_display_for_picture(picture.id).is_none());
        let panel = project_presentation(&session, frame).unwrap();
        assert_eq!(panel.rows[0].note, t!("presentation_unconfirmed"));
        assert!(panel.rows[0].display.is_none());
        let (mut engine, _) = WorkspaceEngine::new(vec![("lost".into(), None, session)]);
        engine.reduce(AppCommand::OpenInView {
            view: crate::AnalysisView::Video,
            anchor: analyzer_core::EntityAnchor::Frame(frame),
        });
        let tab = engine.active_tab();
        assert_eq!(tab.decode_selection, VideoSelection::Picture(PictureId(1)));
        assert_eq!(tab.video_producer(), Some(frame));
        assert!(tab.presentation_position().is_none());
        assert!(tab.video_location("display:1").is_none());
        assert!(!tab.decode_selection.is_record_preview(&tab.session, frame));
    }

    #[test]
    fn picture_and_display_commands_have_independent_selection_and_reject_stale_views() {
        let s = vp9();
        let hidden = project_presentation(&s, FrameId(0)).unwrap();
        let shown = project_presentation(&s, FrameId(1)).unwrap();
        assert_eq!(hidden.rows[0].note, t!("presentation_hidden"));
        assert_eq!(shown.rows[0].note, t!("presentation_repeat", slot = 2));
        let picture = shown.rows[0].picture.as_ref().unwrap().key;
        let display = shown.rows[0].display.as_ref().unwrap().key;
        assert!(matches!(picture.entity, AnalysisEntity::Picture(_)));
        assert_eq!(hidden.rows[0].display.as_ref().unwrap().key, display);
        let (mut engine, _) = WorkspaceEngine::new(vec![("sample".into(), None, s)]);
        for (key, frame) in [(picture, FrameId(0)), (display, FrameId(1))] {
            engine.reduce(AppCommand::SelectAnalysis(key));
            let selection = &engine.active_tab().selection;
            assert_eq!(selection.selected_frame, Some(frame));
            assert_eq!(selection.analysis, Some(key));
        }
        let stale = analyzer_core::AnalysisKey {
            source: vp9().source_id,
            ..picture
        };
        assert!(engine.reduce(AppCommand::SelectAnalysis(stale)).is_empty());
        assert_eq!(engine.active_tab().selection.analysis, Some(display));
    }

    #[test]
    fn an_avc_configuration_unit_cannot_select_the_picture_beside_it() {
        use analyzer_core::EntityAnchor;

        let bytes = include_bytes!("../../../decode/tests/paff-pps.mp4");
        let session =
            analyzer_inputs::Inputs::from_bytes("pps.mp4", bytes.as_slice().into(), None).unwrap();
        let second = session.frame(FrameId(3)).unwrap();
        let (update, field) = (second.sub_units[0], second.sub_units[1]);
        let (mut engine, _) = WorkspaceEngine::new(vec![("pps.mp4".into(), None, session)]);
        let effects = engine.reduce(AppCommand::SelectAnchor(EntityAnchor::SubUnit(update)));
        let tab = engine.active_tab();
        assert!(matches!(
            tab.stage_data,
            crate::StageDataKind::Config { .. }
        ));
        assert!(tab.pending_decode_frame.is_none());
        assert!(tab.current_video_pin().is_none());
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, crate::AppEffect::DecodeFrame { .. }))
        );
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::SubUnit(field)));
        let tab = engine.active_tab();
        assert_eq!(tab.current_video_pin().unwrap().frame, FrameId(1));
    }

    #[test]
    fn selecting_another_action_of_the_same_record_invalidates_pending_pixels() {
        use crate::{AppEffect, AppEvent, DecodeSummary};
        use analyzer_core::EntityAnchor;
        let s = with_first_record(&[0x84, 0, 0x80, 0x8a, 0xc1, 3, 1, 0xc1]);
        let panel = project_presentation(&s, FrameId(0)).unwrap();
        assert_eq!(panel.rows.len(), 2);
        for (row, range) in panel.rows.iter().zip([44..47, 47..48]) {
            assert_eq!(row.units_omitted, 0);
            assert_eq!(row.units.len(), 1);
            let EntityAnchor::SubUnit(id) = s.resolve_analysis(row.units[0].key).unwrap() else {
                panic!("missing input unit")
            };
            assert_eq!(s.sub_unit(id).unwrap().byte_range, range);
            assert_eq!(
                AnalysisEntity::Action(s.presentation().action_for_unit(id).unwrap().id),
                row.action.key.entity
            );
        }
        let picture = panel.rows[0].picture.as_ref().unwrap().key;
        let display = panel.rows[1].display.as_ref().unwrap().key;
        assert!(panel.rows[0].display.is_none());
        assert_eq!(
            panel.row_for(display).unwrap().action.key,
            panel.rows[1].action.key
        );
        let (mut engine, _) = WorkspaceEngine::new(vec![("sample".into(), None, s)]);
        let select = |engine: &mut WorkspaceEngine, key, expected| {
            let effects = engine.reduce(AppCommand::SelectAnalysis(key));
            assert!(effects.iter().any(|e|matches!(e,AppEffect::DecodeFrame{frame_id:FrameId(0),selection,..} if *selection == expected)));
            engine.active_tab().decode_gen
        };
        let old = select(&mut engine, picture, VideoSelection::Picture(PictureId(0)));
        let new = select(
            &mut engine,
            display,
            VideoSelection::Display(DisplayEventId(0)),
        );
        assert_ne!(old, new);
        engine.apply_event(AppEvent::FrameDecoded(DecodeSummary {
            session_id: engine.active_tab().id,
            frame_id: FrameId(0),
            decode_gen: old,
            width: 1,
            height: 1,
            corrupted: false,
            error: None,
        }));
        assert!(engine.active_tab().decode_summary.is_none());
        assert_eq!(engine.active_tab().pending_decode_frame, Some(FrameId(0)));
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(FrameId(0))));
        assert_eq!(
            engine.active_tab().decode_selection,
            VideoSelection::Default
        );
    }
}
