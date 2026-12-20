//! A bounded projection over an indexed sample. All links keep the identity
//! of the event they represent, including a display of an earlier picture.
use analyzer_core::{
    AnalysisEntity, AnalysisKey, AnalysisSession, FrameId, ViewKind,
    presentation::{ActionKind, DisplayEvent, PictureId},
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
        let producer = graph.action(graph.picture(id)?.producer)?;
        link(
            AnalysisEntity::Picture(id),
            t!(
                "presentation_picture",
                id = id.0,
                record = producer.record.0
            )
            .into_owned(),
        )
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
                let note = if event.is_some() {
                    t!("presentation_visible")
                } else {
                    t!("presentation_hidden")
                };
                (picture(id), occurrence, note.into_owned())
            }
            ActionKind::ShowExisting { slot } => {
                let target = event.and_then(|e| e.target.ok());
                let note = match event.and_then(|e| e.target.err()) {
                    Some(error) => error.to_string(),
                    None => t!("presentation_repeat", slot = slot).into_owned(),
                };
                (target.and_then(picture), event, note)
            }
            ActionKind::Unresolved(reason) => (None, event, reason.to_string()),
            ActionKind::Configure(_) => continue,
        };
        rows.push(PresentationRow {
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
        // The first inter frame is hidden and fills slot 2. The following
        // record carries only show_existing_frame for that slot.
        let mut ivf = b"DKIF\0\0\x20\0VP90\0\x01\x90\0".to_vec();
        for n in [24_000_u32, 1001, 2, 0] {
            ivf.extend_from_slice(&n.to_le_bytes())
        }
        for (ts, data) in [(0_u64, &[0x84, 0, 0x80][..]), (1, &[0x8a][..])] {
            ivf.extend_from_slice(&(data.len() as u32).to_le_bytes());
            ivf.extend_from_slice(&ts.to_le_bytes());
            ivf.extend_from_slice(data);
        }
        analyzer_inputs::Inputs::from_bytes("show.ivf", ivf.into(), None).unwrap()
    }

    #[test]
    fn picture_and_display_commands_have_independent_selection_and_reject_stale_views() {
        let s = vp9();
        let hidden = project_presentation(&s, FrameId(0)).unwrap();
        let shown = project_presentation(&s, FrameId(1)).unwrap();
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
}
