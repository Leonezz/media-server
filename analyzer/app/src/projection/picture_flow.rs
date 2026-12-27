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
    for action in graph.actions_for_record(record) {
        if matches!(action.kind, ActionKind::Configure(_)) {
            continue;
        }
        if rows.len() == MAX_ROWS {
            omitted += 1;
            continue;
        }
        let event = action.display.and_then(|id| graph.display(id));
        let (target, occurrence, note) = match action.kind {
            ActionKind::Reconstruct(id) => {
                let occurrence = event.or_else(|| graph.redisplays(id).next());
                let note = match graph.picture(id)?.output {
                    PictureOutput::Immediate => t!("presentation_visible"),
                    PictureOutput::Hidden => t!("presentation_hidden"),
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
        let pending = &panel.rows[0];
        let shown = &panel.rows[1];
        assert_eq!(pending.note, t!("presentation_implicit"));
        assert!(pending.display.is_none());
        assert_eq!(shown.note, t!("presentation_visible"));
        assert!(shown.display.is_some());
        for (row, unit) in [(pending, 4), (shown, 6)] {
            let key = row.picture.as_ref().unwrap().key;
            assert_eq!(
                av2.resolve_analysis(key),
                Some(analyzer_core::EntityAnchor::SubUnit(
                    analyzer_core::SubUnitId(unit)
                )),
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
