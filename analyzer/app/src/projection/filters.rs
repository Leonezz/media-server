//! Compare native samples across the same spatial window. A stage's delta
//! always comes from its two observations, including when they are equal.

use crate::tr;
use analyzer_core::{
    model::{BlockDetails, BlockRect, VideoBlock},
    prediction::PredictionTrace,
    reconstruction::{FilterRegion, FilterSettings, SaoMerge},
};

use super::{ReconstructionSelection, stage::describe_sao};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterStep {
    Deblock,
    Sao,
    Total,
}

impl FilterStep {
    pub fn label(self) -> &'static str {
        match self {
            Self::Deblock => tr!(filter_deblock),
            Self::Sao => "SAO",
            Self::Total => tr!(filter_net_change),
        }
    }
}

pub struct FilterMatrix {
    pub label: &'static str,
    pub values: Vec<i32>,
    pub signed: bool,
}

pub struct FilterReport {
    pub area: BlockRect,
    pub locked: usize,
    pub selected: usize,
    pub step: FilterStep,
    pub choices: &'static [FilterStep],
    pub matrices: [FilterMatrix; 3],
    pub changed: usize,
    /// Previous and next nonzero delta in raster order, wrapping at both ends.
    pub adjacent_changes: Option<[usize; 2]>,
    pub sample: String,
    pub path: String,
    /// This describes the locked probe. A neighboring sample can have a
    /// different filter configuration, even inside a single window.
    pub locked_settings: String,
}

pub fn project_filters(
    trace: &PredictionTrace,
    selection: ReconstructionSelection,
) -> Result<FilterReport, &'static str> {
    let data = trace.filters.as_ref().map_err(|&e| e)?;
    let c = selection.component as usize;
    let region = &data.planes[c];
    let locked = region
        .index_at(selection.component.point(trace.coded))
        .ok_or(tr!(filter_outside))?;
    let settings = describe_settings(trace.block, data.settings, c)?;
    compare(region, locked, selection, settings)
}

fn describe_settings(
    block: VideoBlock,
    settings: FilterSettings,
    c: usize,
) -> Result<String, &'static str> {
    match (block.details, settings) {
        (
            BlockDetails::Avc { .. },
            FilterSettings::Avc {
                disable_idc,
                alpha_c0,
                beta,
            },
        ) => {
            let mode = match disable_idc {
                0 => tr!(filter_enabled),
                1 => return Ok(tr!(filter_avc_off).into()),
                2 => tr!(filter_in_slice),
                _ => return Err(tr!(filter_unknown)),
            };
            Ok(tr!(filter_avc, mode, disable_idc, alpha_c0, beta))
        }
        (BlockDetails::Hevc { filters, .. }, FilterSettings::Hevc { merge, .. }) => {
            let mut label = tr!(filter_pinned_ctu, block.address);
            if filters.bypass {
                label.push_str(tr!(filter_bypass));
            }
            if let Some(d) = filters.deblock {
                label.push_str(&tr!(
                    filter_strength,
                    d.left_bs,
                    d.top_bs,
                    d.beta_offset_div2,
                    d.tc_offset_div2
                ));
            } else {
                label.push_str(tr!(filter_ctu_off));
            }
            label.push_str(" · SAO ");
            label.push_str(&describe_sao(filters.sao[c]));
            match merge {
                Some(SaoMerge::Left(addr)) => label.push_str(&tr!(filter_merge_left, addr)),
                Some(SaoMerge::Above(addr)) => label.push_str(&tr!(filter_merge_above, addr)),
                None => {}
            }
            Ok(label)
        }
        _ => Err(tr!(filter_mismatch)),
    }
}

fn compare(
    region: &FilterRegion,
    locked: usize,
    selection: ReconstructionSelection,
    locked_settings: String,
) -> Result<FilterReport, &'static str> {
    use FilterStep::*;
    let area = region.rect;
    let side = area.width as usize;
    let len = side * side;
    let pre = region.pre_filter.as_slice();
    let middle = region.deblocked.as_slice();
    let output = region.output();
    if side == 0
        || area.width != area.height
        || locked >= len
        || [pre.len(), middle.len(), output.len()] != [len; 3]
    {
        return Err(tr!(filter_incomplete));
    }
    let selected = selection.filter_cell.filter(|&i| i < len).unwrap_or(locked);
    let choices: &[_] = if region.after_sao.is_some() {
        &[Deblock, Sao, Total]
    } else {
        &[Deblock]
    };
    let default = if pre[locked] == middle[locked]
        && (middle[locked] != output[locked] || (pre == middle && middle != output))
    {
        Sao
    } else {
        Deblock
    };
    let step = selection
        .filter_step
        .filter(|s| choices.contains(s))
        .unwrap_or(default);
    let (from_label, from, to_label, to, change) = match step {
        Deblock => (
            tr!(dep_unfiltered),
            pre,
            tr!(dep_deblocked),
            middle,
            tr!(filter_deblock_delta),
        ),
        Sao => (
            tr!(dep_deblocked),
            middle,
            tr!(filter_after_sao),
            output,
            tr!(filter_sao_delta),
        ),
        Total => (
            tr!(dep_unfiltered),
            pre,
            tr!(filter_after_sao),
            output,
            tr!(filter_total_delta),
        ),
    };
    let delta: Vec<_> = to
        .iter()
        .zip(from)
        .map(|(&b, &a)| i32::from(b) - i32::from(a))
        .collect();
    let changed = delta.iter().filter(|&&d| d != 0).count();
    let mut others = (selected + 1..len)
        .chain(0..selected)
        .filter(|&i| delta[i] != 0);
    let adjacent_changes = others
        .clone()
        .next_back()
        .zip(others.next())
        .map(|(a, b)| [a, b]);
    let sample = tr!(
        filter_coded,
        ["Y", "Cb", "Cr"][selection.component as usize],
        area.x as usize + selected % side,
        area.y as usize + selected / side
    );
    let [a, b, z] = [pre[selected], middle[selected], output[selected]].map(i32::from);
    let mut path = tr!(filter_before, a, b, b - a);
    if region.after_sao.is_some() {
        path.push_str(&tr!(filter_after, z, z - b, z - a));
    }
    let matrix = |label: &'static str, values: &[u16]| FilterMatrix {
        label,
        values: values.iter().copied().map(i32::from).collect(),
        signed: false,
    };
    Ok(FilterReport {
        area,
        locked,
        selected,
        choices,
        step,
        matrices: [
            matrix(from_label, from),
            matrix(to_label, to),
            FilterMatrix {
                label: change,
                values: delta,
                signed: true,
            },
        ],
        changed,
        adjacent_changes,
        sample,
        path,
        locked_settings,
    })
}

#[cfg(test)]
mod tests {
    use analyzer_core::reconstruction::Component;

    use super::*;

    fn window() -> FilterRegion {
        FilterRegion {
            rect: BlockRect {
                x: 30,
                y: 48,
                width: 2,
                height: 2,
            },
            pre_filter: vec![101, 102, 103, 104],
            deblocked: vec![103, 100, 103, 104],
            after_sao: Some(vec![102, 102, 103, 103]),
        }
    }

    #[test]
    fn stages_share_a_cursor_and_keep_cancelling_changes_visible() {
        let region = window();
        let mut selection = ReconstructionSelection::default();
        let report = compare(&region, 0, selection, String::new()).unwrap();
        assert_eq!(report.step, FilterStep::Deblock);
        assert_eq!(report.matrices[2].values, [2, -2, 0, 0]);
        assert_eq!(report.adjacent_changes, Some([1, 1]));
        assert_eq!(report.changed, 2);

        selection.filter_cell = Some(1);
        selection.filter_step = Some(FilterStep::Sao);
        let report = compare(&region, 0, selection, String::new()).unwrap();
        assert_eq!(report.matrices[2].values, [-1, 2, 0, -1]);
        assert_eq!(report.adjacent_changes, Some([0, 3]));
        assert_eq!(report.changed, 3);
        assert_eq!(report.sample, "编码坐标 Y (31, 48)");
        assert_eq!(
            report.path,
            "滤波前 102 → 去块后 100 (-2) → SAO 102 (+2) · 净变化 +0"
        );

        selection.filter_step = Some(FilterStep::Total);
        let report = compare(&region, 0, selection, String::new()).unwrap();
        assert_eq!((report.locked, report.selected), (0, 1));
        assert_eq!(report.matrices[0].values, [101, 102, 103, 104]);
        assert_eq!(report.matrices[1].values, [102, 102, 103, 103]);
        assert_eq!(report.matrices[2].values, [1, 0, 0, -1]);
        assert_eq!(report.adjacent_changes, Some([0, 3]));
        let chroma = selection.component(Component::Cb);
        assert_eq!(chroma.filter_cell, None);
        assert_eq!(chroma.filter_step, Some(FilterStep::Total));
    }

    #[test]
    fn prefer_the_active_stage_and_wrap_to_other_changes_only() {
        let mut region = window();
        region.deblocked.clone_from(&region.pre_filter);
        let mut selection = ReconstructionSelection::default();
        let report = compare(&region, 2, selection, String::new()).unwrap();
        assert_eq!(report.step, FilterStep::Sao);
        assert_eq!(report.adjacent_changes, Some([0, 3]));
        selection.filter_cell = Some(3);
        let report = compare(&region, 2, selection, String::new()).unwrap();
        assert_eq!(report.adjacent_changes, Some([0, 0]));
        region.after_sao.as_mut().unwrap()[0] = 101;
        let report = compare(&region, 2, selection, String::new()).unwrap();
        assert_eq!(report.changed, 1);
        assert_eq!(report.adjacent_changes, None);
        assert_eq!(report.sample, "编码坐标 Y (31, 49)");
    }

    #[test]
    fn avc_has_no_sao_stage_and_rejects_incomplete_data() {
        let mut region = window();
        region.after_sao = None;
        let mut selection = ReconstructionSelection::default();
        selection.filter_step = Some(FilterStep::Sao);
        selection.filter_cell = Some(7);
        let report = compare(&region, 2, selection, String::new()).unwrap();
        assert_eq!(report.choices, &[FilterStep::Deblock]);
        assert_eq!(report.step, FilterStep::Deblock);
        assert_eq!(report.selected, 2);
        assert_eq!(report.path, "滤波前 103 → 去块后 103 (+0)");
        region.deblocked.pop();
        assert!(compare(&region, 2, selection, String::new()).is_err());
    }
}
