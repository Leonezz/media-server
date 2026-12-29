//! ISO/IEC 14496-2 §§6.2.1–6.2.5 and 6.3.1–6.3.5. Bind a single
//! non-scalable VOP to the active video object and layer. A plan does
//! not parse the macroblocks or commit any caller's reference pictures.
use super::{
    CodingType, Context, Group, Header, Headers, Layer, Plane, ProfileLevel, Section, StartCode,
    Unit, VideoSignal, VisualObject,
    clock::{Clock, Origin},
    codes::{LayerId, ObjectId, ObjectType},
    picture::Combined,
};
use crate::{
    VideoError, VideoResult,
    error::{invalid, unsupported},
};
use std::{fmt, ops::Range, sync::Arc};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Object {
    profile: Option<ProfileLevel>,
    visual: Option<VisualObject>,
    id: Option<ObjectId>,
}

#[derive(PartialEq, Eq)]
struct Parameters {
    object: Object,
    id: LayerId,
    layer: Layer,
    combined: Combined,
}

/// A checked layer within the decoder's pixel budget. No sample bytes,
/// allocated pixels or parser cursor.
#[derive(Clone, PartialEq, Eq)]
pub struct Configuration(Arc<Parameters>);

impl fmt::Debug for Configuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Configuration")
            .field("object", &self.0.object.id)
            .field("layer", &self.0.id)
            .field("dimensions", &self.combined().dimensions())
            .finish_non_exhaustive()
    }
}

impl Configuration {
    /// Out-of-band initialization data must supply its own VOL and must
    /// not also contain a group, a VOP or a sequence end.
    pub fn from_headers(headers: &Headers) -> VideoResult<Self> {
        let (input, config) = Input::bind(headers, None)?;
        input.finish()?;
        Ok(config)
    }

    pub fn layer(&self) -> &Layer {
        &self.0.layer
    }

    pub fn combined(&self) -> Combined {
        self.0.combined
    }

    pub fn signal(&self) -> Option<VideoSignal> {
        self.0.object.visual.and_then(|v| v.signal)
    }

    /// Only the inherited fields needed by the header reader.
    pub fn context(&self) -> Context {
        Context {
            profile: self.0.object.profile,
            object_version: Context::version_of(self.0.object.visual.as_ref()),
            layout: self.0.layer.layout(),
        }
    }
}

/// Bitstream timing and configuration at a sample boundary. Cloning
/// captures the input for a later seek. Contains no pixels, vectors,
/// source bytes or container timestamps.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Timeline(pub(super) Option<(Configuration, Clock)>);

impl From<Configuration> for Timeline {
    fn from(config: Configuration) -> Self {
        let clock = Clock::new(config.combined().resolution());
        Self(Some((config, clock)))
    }
}

impl Timeline {
    pub fn configuration(&self) -> Option<&Configuration> {
        self.0.as_ref().map(|(config, _)| config)
    }

    /// Observe one coded sample in decode order. Changes timing only on
    /// success. An index cannot establish texture validity or the presence
    /// of decoded reference images.
    pub fn advance<'a>(&mut self, headers: &'a Headers) -> VideoResult<AccessUnit<'a>> {
        let unit = AccessUnit::for_replay(headers, self.configuration())?;
        let mut clock = self
            .0
            .as_ref()
            .filter(|_| !unit.configuration_changed())
            .map(|(_, clock)| *clock)
            .unwrap_or_else(|| Clock::new(unit.configuration().combined().resolution()));
        let origin = Origin::from(&unit);
        let plane = unit.plane();
        match plane.vop_coding_type {
            CodingType::Intra | CodingType::Predictive => clock = clock.reference(plane, origin)?,
            CodingType::Bidirectional => clock.advance_b(plane, origin)?,
            CodingType::Sprite => {
                return Err(unsupported("vop_coding_type", u8::from(CodingType::Sprite)));
            }
        }
        self.0 = unit.next_configuration().cloned().map(|c| (c, clock));
        Ok(unit)
    }
}

/// Exactly one VOP. Header-only inspection accepts a wider range of
/// streams, including several VOPs, unknown extensions or a missing VOL.
pub struct AccessUnit<'a> {
    configuration: Configuration,
    group: Option<&'a Group>,
    plane: &'a Plane,
    index: usize,
    range: &'a Range<usize>,
    starts_layer: bool,
    configuration_changed: bool,
    ended: bool,
}

impl<'a> AccessUnit<'a> {
    pub fn plan(headers: &'a Headers, current: Option<&Configuration>) -> VideoResult<Self> {
        let (mut input, configuration) = Input::bind(headers, current)?;
        let starts_layer = input.index != 0;
        let group = if let Some(Header::Group(group)) = input.peek() {
            input.advance_with_user_data();
            Some(available(group)?)
        } else {
            None
        };

        let index = input.index;
        let Some(unit) = input.units.get(index) else {
            return Err(VideoError::Missing {
                syntax: "video_object_plane",
            });
        };
        let Header::Plane(section) = &unit.header else {
            return Err(unexpected(unit));
        };
        let plane = available(section)?;
        if group.is_some() && plane.vop_coding_type != CodingType::Intra {
            return Err(unsupported(
                "first GOV vop_coding_type",
                u8::from(plane.vop_coding_type),
            ));
        }
        if group.is_some() && plane.coded.is_none() {
            return Err(unsupported("first GOV vop_coded", 0u8));
        }
        input.advance_with_user_data();
        // A packed VOP is a distinct framing tool. A picture in an
        // initialization segment or past sequence_end is malformed.
        if matches!(input.peek(), Some(Header::Plane(_))) {
            return Err(unsupported(
                "additional vop_start_code",
                u8::from(StartCode::Plane),
            ));
        }
        let ended = matches!(input.peek(), Some(Header::SequenceEnd));
        if ended {
            input.index += 1;
        }
        input.finish()?;
        // Repeated, identical in-band headers are common on open groups.
        // Their leading B pictures can still use the preceding reference.
        let configuration_changed = current != Some(&configuration);
        Ok(Self {
            configuration,
            group,
            plane,
            index,
            range: &unit.range,
            starts_layer,
            configuration_changed,
            ended,
        })
    }

    pub(super) fn for_replay(
        headers: &'a Headers,
        current: Option<&Configuration>,
    ) -> VideoResult<Self> {
        let unit = Self::plan(headers, current)?;
        if unit.plane().coded.is_none() {
            return Err(unsupported("vop_coded", 0u8));
        }
        Ok(unit)
    }

    pub fn configuration(&self) -> &Configuration {
        &self.configuration
    }
    pub fn group(&self) -> Option<&'a Group> {
        self.group
    }
    pub fn plane(&self) -> &'a Plane {
        self.plane
    }
    /// Index in the original header list, with the configuration prefix.
    pub fn plane_index(&self) -> usize {
        self.index
    }
    /// Byte range in the original sample including the VOP start code.
    pub fn plane_range(&self) -> Range<usize> {
        self.range.clone()
    }
    /// A VOL was transmitted, even if its parameters are unchanged.
    pub fn starts_layer(&self) -> bool {
        self.starts_layer
    }
    /// Only a different configuration needs a replacement decoder.
    pub fn configuration_changed(&self) -> bool {
        self.configuration_changed
    }
    pub fn resets_references(&self) -> bool {
        self.configuration_changed || self.group.is_some_and(|g| g.closed_gov || g.broken_link)
    }
    /// Apply only if the entire sample was accepted.
    pub fn next_configuration(&self) -> Option<&Configuration> {
        (!self.ended).then_some(&self.configuration)
    }
}

fn available<T>(section: &Section<T>) -> VideoResult<&T> {
    section
        .available()
        .map_err(|reason| VideoError::DeferredLayer { reason })
}

fn unexpected(unit: &Unit) -> VideoError {
    let code = u8::from(unit.start_code);
    match unit.header {
        Header::Other(_) => unsupported("visual start_code", code),
        _ => invalid("visual start_code", code),
    }
}

struct Input<'a> {
    units: &'a [Unit],
    index: usize,
}

impl<'a> Input<'a> {
    fn bind(
        headers: &'a Headers,
        current: Option<&Configuration>,
    ) -> VideoResult<(Self, Configuration)> {
        let mut input = Self {
            units: headers.units(),
            index: 0,
        };
        // A new sequence resets the inherited syntax before the first
        // version-dependent field. Otherwise require the matching syntax context.
        if !matches!(input.peek(), Some(Header::Sequence(_)))
            && headers.initial != current.map(Configuration::context).unwrap_or_default()
        {
            return Err(VideoError::Missing {
                syntax: "matching visual header context",
            });
        }
        let configuration = input.configuration(current)?;
        Ok((input, configuration))
    }

    fn peek(&self) -> Option<&'a Header> {
        self.units.get(self.index).map(|u| &u.header)
    }

    fn advance_with_user_data(&mut self) {
        self.index += 1;
        while matches!(self.peek(), Some(Header::UserData(_))) {
            self.index += 1;
        }
    }

    fn finish(self) -> VideoResult<()> {
        match self.units.get(self.index) {
            Some(unit) => Err(unexpected(unit)),
            None => Ok(()),
        }
    }

    fn configuration(&mut self, current: Option<&Configuration>) -> VideoResult<Configuration> {
        let mut object = current.map(|c| c.0.object).unwrap_or_default();
        if let Some(Header::Sequence(sequence)) = self.peek() {
            object = Object {
                profile: Some(sequence.profile_and_level_indication),
                ..Object::default()
            };
            self.advance_with_user_data();
        }
        if let Some(Header::VisualObject(value)) = self.peek() {
            let visual = *available(value)?;
            if visual.visual_object_type != ObjectType::Video {
                return Err(unsupported(
                    "visual_object_type",
                    u8::from(visual.visual_object_type),
                ));
            }
            object.visual = Some(visual);
            object.id = None;
            self.advance_with_user_data();
        }
        if let Some(StartCode::VideoObject(id)) = self.units.get(self.index).map(|u| u.start_code) {
            object.id = Some(id);
            self.advance_with_user_data();
        }
        match self.units.get(self.index) {
            Some(Unit {
                start_code: StartCode::Layer(id),
                header: Header::Layer(layer),
                ..
            }) => {
                let combined = Combined::try_from(layer)?;
                combined.frame_layout()?;
                self.advance_with_user_data();
                Ok(Configuration(Arc::new(Parameters {
                    object,
                    id: *id,
                    combined,
                    layer: layer.clone(),
                })))
            }
            Some(unit) if !matches!(unit.header, Header::Group(_) | Header::Plane(_)) => {
                Err(unexpected(unit))
            }
            _ => current
                .filter(|_| self.index == 0)
                .cloned()
                .ok_or(VideoError::Missing {
                    syntax: "video_object_layer",
                }),
        }
    }
}
