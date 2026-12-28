//! A bounded projection over an indexed sample. All links keep the identity
//! of the event they represent, including a display of an earlier picture.
use analyzer_core::{
    AnalysisEntity, AnalysisKey, AnalysisSession, FrameId, ViewKind,
    presentation::{ActionKind, DisplayEvent, PictureId, PictureOutput},
};
use rust_i18n::t;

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
            name.push_str(&format!(" · T{} S{}", layer.temporal, layer.spatial));
        }
        link(AnalysisEntity::Picture(id), name)
    };
    let display = |event: &DisplayEvent| {
        let trigger = graph.action(event.trigger)?;
        link(
            AnalysisEntity::Display(event.id),
            t!(
                "presentation_display",
                id = event.id.0,
                record = trigger.record.0
            )
            .into_owned(),
        )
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
                let occurrence = event.or_else(|| graph.first_display_for_picture(id));
                let note = match graph.picture(id)?.output {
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
                let note = match event.map(|e| e.target) {
                    Some(Err(error)) => error.to_string(),
                    Some(Ok(_)) => t!("presentation_repeat", slot = slot).into_owned(),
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
    use analyzer_core::{AnalysisEntity, FrameId};

    fn vp9() -> AnalysisSession {
        with_first_record(&[0x84, 0, 0x80, 1, 0])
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
        let vvc = analyzer_inputs::Inputs::from_bytes(
            "sample.vvc",
            include_bytes!("../../../inputs/tests/vtm.vvc")
                .as_slice()
                .into(),
            None,
        )
        .unwrap();
        let panel = project_presentation(&vvc, FrameId(5)).unwrap();
        assert_eq!(panel.rows[0].note, t!("presentation_unconfirmed"));
        assert!(panel.rows[0].display.is_none());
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
    fn selecting_another_action_of_the_same_record_invalidates_pending_pixels() {
        use crate::{AppEffect, AppEvent, DecodeSummary};
        use analyzer_core::{EntityAnchor, presentation::DecodeActionId};
        let s = with_first_record(&[0x84, 0, 0x80, 1, 0, 0x8a, 0xc1, 5, 1, 0xc1]);
        let panel = project_presentation(&s, FrameId(0)).unwrap();
        assert_eq!(panel.rows.len(), 2);
        for (row, range) in panel.rows.iter().zip([44..49, 49..50]) {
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
        let (mut engine, _) = WorkspaceEngine::new(vec![("sample".into(), None, s)]);
        let select = |engine: &mut WorkspaceEngine, key, id| {
            let effects = engine.reduce(AppCommand::SelectAnalysis(key));
            assert!(effects.iter().any(|e|matches!(e,AppEffect::DecodeFrame{frame_id:FrameId(0),action:Some(a),..} if *a == DecodeActionId(id))));
            engine.active_tab().decode_gen
        };
        let old = select(&mut engine, picture, 0);
        let new = select(&mut engine, display, 1);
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
        assert_eq!(engine.active_tab().decode_action, None);
    }
}
