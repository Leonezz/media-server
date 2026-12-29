//! H.274 §8.15. Applicability is evaluated on release, after frame
//! packing. Only the GCMP-before-RWP test uses decoding order.
use super::{
    OutputError, OutputResult, VvcDisplayOutput, VvcDisplayState, VvcFramePackingOutput,
    VvcOrderSignal, VvcSeiSource, fields::Persistent,
};
use crate::access::{OmniGrid, OmniInput};
use VvcDisplayState::{Cancelled, Signalled, Unknown};
use codec_h26x::{
    VvcCubemapFaceIndex, VvcCubemapPacking, VvcCubemapRotation, VvcEquirectangularProjection,
    VvcGeneralizedCubemapProjection, VvcOmniViewport, VvcPackingType, VvcRegionWisePacking,
    VvcSeiPayload, VvcSphereRotation,
};
use std::sync::Arc;

/// Per-layer declarations for one actually released picture. Each
/// component retains the original target picture and AU-local source.
/// The viewport ID identifies its purpose, not a persistence slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VvcOmnidirectionalOutput<T> {
    pub id: T,
    pub equirectangular_projection: Option<VvcDisplayOutput<T, VvcEquirectangularProjection>>,
    pub generalized_cubemap_projection:
        Option<VvcDisplayOutput<T, Arc<VvcGeneralizedCubemapProjection>>>,
    pub sphere_rotation: Option<VvcDisplayOutput<T, VvcSphereRotation>>,
    pub regionwise_packing: Option<VvcDisplayOutput<T, Arc<VvcRegionWisePacking>>>,
    pub omni_viewport: Option<VvcDisplayOutput<T, Arc<VvcOmniViewport>>>,
}

type Change<S> = Option<(usize, u32, VvcDisplayState<S>)>;
type Slot<T, S> = Persistent<T, VvcDisplayState<S>>;

#[derive(Clone, Debug, Default)]
struct Changes {
    erp: Change<VvcEquirectangularProjection>,
    cubemap: Change<Arc<VvcGeneralizedCubemapProjection>>,
    rotation: Change<VvcSphereRotation>,
    regions: Change<Arc<VvcRegionWisePacking>>,
    viewport: Change<Arc<VvcOmniViewport>>,
    ordinal: u64,
}

fn capture<S>(
    local: Option<(usize, u32, Option<&VvcSeiPayload>)>,
    value: impl FnOnce(&VvcSeiPayload) -> Option<S>,
) -> Change<S> {
    local.map(|(nal, offset, payload)| {
        let state = payload.map_or(Unknown, |p| value(p).map_or(Cancelled, Signalled));
        (nal, offset, state)
    })
}

#[derive(Clone, Debug)]
pub(super) struct Queued {
    grid: Option<OmniGrid>,
    changes: Option<Box<Changes>>,
}

impl Queued {
    pub(super) fn capture(input: OmniInput<'_>, ordinal: &mut u64) -> Self {
        use VvcSeiPayload::*;
        let OmniInput {
            grid,
            erp,
            cubemap,
            rotation,
            regions,
            viewport,
        } = input;
        if [erp, cubemap, rotation, regions, viewport]
            .iter()
            .all(Option::is_none)
        {
            return Self {
                grid,
                changes: None,
            };
        }
        // At most one record per kind per queued picture. Variable
        // region/face/viewport lists share the original parser storage.
        *ordinal = ordinal.saturating_add(1);
        let changes = Changes {
            erp: capture(erp, |v| {
                let EquirectangularProjection(p) = v else {
                    unreachable!()
                };
                *p
            }),
            cubemap: capture(cubemap, |v| {
                let GeneralizedCubemapProjection(p) = v else {
                    unreachable!()
                };
                p.clone()
            }),
            rotation: capture(rotation, |v| {
                let SphereRotation(p) = v else { unreachable!() };
                *p
            }),
            regions: capture(regions, |v| {
                let RegionWisePacking(p) = v else {
                    unreachable!()
                };
                p.clone()
            }),
            viewport: capture(viewport, |v| {
                let OmniViewport(p) = v else { unreachable!() };
                p.omni_viewport_persistence_flag.map(|_| p.clone())
            }),
            ordinal: *ordinal,
        };
        Self {
            grid,
            changes: Some(Box::new(changes)),
        }
    }

    pub(super) fn release<T: Copy>(
        self,
        id: T,
        packing: Option<VvcFramePackingOutput<T>>,
        slot: &mut Option<Box<History<T>>>,
        out: &mut Vec<VvcOmnidirectionalOutput<T>>,
    ) -> OutputResult<T, ()> {
        if self.changes.is_none() && slot.is_none() {
            return Ok(());
        }
        let history = slot.get_or_insert_with(|| Box::new(History::new()));
        let local = self.changes.map(|c| *c).unwrap_or_default();
        let (projection, layout) = layout(packing);
        let erp = apply(&mut history.erp, id, local.erp, projection, |v| {
            v.erp_persistence_flag
        });
        if local.cubemap.is_some() && projection != Gate::Ignore {
            history.cube_order = local.ordinal;
        }
        let cubemap = apply(&mut history.cubemap, id, local.cubemap, projection, |v| {
            v.gcmp_persistence_flag
        });
        let dependent = match (
            erp.as_ref().map(|e| &e.state),
            cubemap.as_ref().map(|c| &c.state),
        ) {
            (Some(Signalled(_)), _) | (_, Some(Signalled(_))) => Gate::Apply,
            (Some(Unknown), _) | (_, Some(Unknown)) => Gate::Unknown,
            _ => Gate::Ignore,
        };
        if local.regions.is_some() && dependent != Gate::Ignore {
            history.region_order = local.ordinal;
            history.validated = None;
        }
        // §§8.15.4–6 ignore non-cancelling dependent messages only.
        let sphere_rotation = apply(
            &mut history.rotation,
            id,
            local.rotation,
            dependent.for_child(&local.rotation),
            |v| v.sphere_rotation_persistence_flag,
        );
        let region_gate = dependent.for_child(&local.regions);
        let regionwise_packing = apply(&mut history.regions, id, local.regions, region_gate, |v| {
            v.rwp_persistence_flag
        });
        let viewport_gate = dependent.for_child(&local.viewport);
        let omni_viewport = apply(
            &mut history.viewport,
            id,
            local.viewport,
            viewport_gate,
            |v| v.omni_viewport_persistence_flag == Some(true),
        );
        if erp.is_none()
            && cubemap.is_none()
            && sphere_rotation.is_none()
            && regionwise_packing.is_none()
            && omni_viewport.is_none()
        {
            return Ok(());
        }
        let event = VvcOmnidirectionalOutput {
            id,
            equirectangular_projection: erp,
            generalized_cubemap_projection: cubemap,
            sphere_rotation,
            regionwise_packing,
            omni_viewport,
        };
        history.check(&event, self.grid, layout)?;
        out.push(event);
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Gate {
    Apply,
    Ignore,
    Unknown,
}

impl Gate {
    fn for_child<S>(self, change: &Change<S>) -> Self {
        // Partial scope can include a cancellation. Keep its source
        // and invalidate a previous whole-picture claim, even if no
        // projection applies at the time of this update.
        if matches!(change, Some((_, _, Cancelled | Unknown))) {
            Self::Apply
        } else {
            self
        }
    }
}

// §§8.15.2.2 and 8.15.3.2 use the four syntax values, not the
// default sample positions derived from (0, 0) by §8.6.2.
fn layout<T>(packing: Option<VvcFramePackingOutput<T>>) -> (Gate, Option<VvcPackingType>) {
    use VvcPackingType::{SideBySide, TemporalInterleaving, TopBottom};
    let p = match packing.map(|event| event.state) {
        Some(Signalled(v)) => v.arrangement.expect("non-cancelled FP"),
        Some(Unknown) => return (Gate::Unknown, None),
        None | Some(Cancelled) => return (Gate::Apply, None),
    };
    if matches!(
        p.fp_arrangement_type,
        SideBySide | TopBottom | TemporalInterleaving
    ) && !p.fp_quincunx_sampling_flag
        // §8.6.2 requires decoders to ignore the reserved field-views
        // bit and spatial flipping on temporal constituents.
        && p.flipped_frame().is_none()
        && p.grid.is_none_or(|g| {
            [
                g.fp_frame0_grid_position_x,
                g.fp_frame0_grid_position_y,
                g.fp_frame1_grid_position_x,
                g.fp_frame1_grid_position_y,
            ] == [0; 4]
        })
    {
        (Gate::Apply, Some(p.fp_arrangement_type))
    } else {
        (Gate::Ignore, None)
    }
}

fn apply<T: Copy, S: Clone>(
    slot: &mut Slot<T, S>,
    id: T,
    local: Change<S>,
    gate: Gate,
    flag: impl Fn(&S) -> bool,
) -> Option<VvcDisplayOutput<T, S>> {
    if gate == Gate::Ignore {
        return None;
    }
    let persists = |state: &VvcDisplayState<S>| match state {
        Signalled(p) => flag(p),
        Unknown => true,
        Cancelled => false,
    };
    // With partial parent scope, a possible replacement precludes
    // resuming an older whole-picture claim. Do not turn an uncertain
    // one-picture update into a permanent one when no claim preceded it.
    let retain = slot.0.is_some();
    let local = local.map(|(n, o, v)| {
        let state = if gate == Gate::Unknown && (retain || persists(&v)) {
            Unknown
        } else {
            v
        };
        (n, o, state)
    });
    let (source, state) = slot.release(id, local, persists)?;
    Some(VvcDisplayOutput {
        id,
        source,
        state: if gate == Gate::Unknown {
            Unknown
        } else {
            state
        },
    })
}

#[derive(Clone, Debug)]
pub(super) struct History<T> {
    erp: Slot<T, VvcEquirectangularProjection>,
    cubemap: Slot<T, Arc<VvcGeneralizedCubemapProjection>>,
    rotation: Slot<T, VvcSphereRotation>,
    regions: Slot<T, Arc<VvcRegionWisePacking>>,
    viewport: Slot<T, Arc<VvcOmniViewport>>,
    cube_order: u64,
    region_order: u64,
    validated: Option<(OmniGrid, Option<VvcPackingType>)>,
}

impl<T: Copy> History<T> {
    fn new() -> Self {
        Self {
            erp: Persistent(None),
            cubemap: Persistent(None),
            rotation: Persistent(None),
            regions: Persistent(None),
            viewport: Persistent(None),
            cube_order: 0,
            region_order: 0,
            validated: None,
        }
    }

    fn check(
        &mut self,
        event: &VvcOmnidirectionalOutput<T>,
        grid: Option<OmniGrid>,
        layout: Option<VvcPackingType>,
    ) -> OutputResult<T, ()> {
        use codec_h26x::VvcOmnidirectionalKind as Kind;
        let error = |source: VvcSeiSource<T>, kind, reason| OutputError::Signal {
            id: source.id,
            signal: VvcOrderSignal::Omnidirectional(source.nal, kind),
            reason,
        };
        let erp = active(&event.equirectangular_projection);
        let cube = active(&event.generalized_cubemap_projection);
        if let Some(g) = grid {
            if let Some((s, p)) = erp {
                g.check(&VvcSeiPayload::EquirectangularProjection(Some(*p)))
                    .map_err(|why| error(s, Kind::EquirectangularProjection, why))?;
            }
            if let Some((s, p)) = cube {
                g.check(&VvcSeiPayload::GeneralizedCubemapProjection(Some(
                    p.clone(),
                )))
                .map_err(|why| error(s, Kind::GeneralizedCubemapProjection, why))?;
            }
        }
        let Some((r, regions)) = active(&event.regionwise_packing) else {
            return Ok(());
        };
        let invalid_regions = |why| error(r, Kind::RegionWisePacking, why);
        if erp.is_some_and(|(_, p)| p.guard_band.is_some()) {
            return Err(invalid_regions(
                "RWP conflicts with guarded equirectangular projection",
            ));
        }
        if let Some((c, p)) = cube
            && (self.cube_order < self.region_order
                || self.cube_order == self.region_order
                    && self.cube_order != u64::MAX
                    && (c.nal, c.rbsp_offset) < (r.nal, r.rbsp_offset))
            && !rwp_compatible(p)
        {
            return Err(invalid_regions(
                "RWP conflicts with preceding generalized cubemap",
            ));
        }
        if let Some(g) = grid
            && self.validated != Some((g, layout))
        {
            g.check_layout(regions, layout).map_err(invalid_regions)?;
            self.validated = Some((g, layout));
        }
        Ok(())
    }
}

fn active<T: Copy, S>(event: &Option<VvcDisplayOutput<T, S>>) -> Option<(VvcSeiSource<T>, &S)> {
    let event = event.as_ref()?;
    let Signalled(v) = &event.state else {
        return None;
    };
    Some((event.source, v))
}

fn rwp_compatible(p: &VvcGeneralizedCubemapProjection) -> bool {
    use VvcCubemapFaceIndex::{Back, Bottom, Front, Left, Right, Top};
    p.gcmp_packing_type == VvcCubemapPacking::ThreeByTwo
        && p.guard_band.is_none()
        && p.faces
            .iter()
            .all(|face| face.gcmp_face_rotation == VvcCubemapRotation::None)
        && p.faces
            .iter()
            .map(|face| face.gcmp_face_index)
            .eq([Left, Front, Right, Bottom, Back, Top])
}
