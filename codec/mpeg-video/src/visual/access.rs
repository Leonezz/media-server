//! ISO/IEC 14496-2 §§6.2.1–6.2.5 and 6.3.1–6.3.5. Bind a single
//! non-scalable VOP to the active video object and layer. A plan does
//! not parse the macroblocks or commit any caller's reference pictures.
use super::{
    CodingType, Context, Group, Header, Headers, Layer, Object, Plane, Section, StartCode, Unit,
    VideoSignal,
    clock::{Clock, Origin},
    codes::{LayerId, ObjectType},
    picture::Combined,
};
use crate::{
    VideoError, VideoResult,
    error::{invalid, unsupported},
};
use std::{fmt, ops::Range, sync::Arc};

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
        let (input, config) = Input::bind(headers, None, Context::default())?;
        input.finish()?;
        Ok(config)
    }

    /// Recognize a complete, standalone in-band layer. Excerpts such as a
    /// layer followed by a GOV or sequence end are still valid headers.
    /// They are not out-of-band decoder initialization records.
    pub fn in_band(headers: &Headers) -> VideoResult<Option<Self>> {
        let mut input = Input::new(headers);
        let config = input.layer(headers.initial)?;
        Ok(config.filter(|_| input.peek().is_none()))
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
            object: self.0.object,
            layout: self.0.layer.layout(),
        }
    }
}

/// Before an explicit layer, only header syntax survives a discontinuity.
/// In particular a retained VOP layout is never a replay configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LayerState<T> {
    Headers(Context),
    Active(Configuration, T),
}

impl<T> Default for LayerState<T> {
    fn default() -> Self {
        Self::Headers(Context::default())
    }
}

impl<T> LayerState<T> {
    pub(super) fn configuration(&self) -> Option<&Configuration> {
        match self {
            Self::Headers(_) => None,
            Self::Active(config, _) => Some(config),
        }
    }
    pub(super) fn context(&self) -> Context {
        match self {
            Self::Headers(context) => *context,
            Self::Active(config, _) => config.context(),
        }
    }
    pub(super) fn for_replay<'a>(&self, headers: &'a Headers) -> VideoResult<AccessUnit<'a>> {
        let unit = AccessUnit::bind(headers, self.configuration(), self.context())?;
        if unit.plane().coded.is_none() {
            return Err(unsupported("vop_coded", 0u8));
        }
        Ok(unit)
    }
}

/// Bitstream timing and configuration at a sample boundary. Cloning
/// captures the input for a later seek. Contains no pixels, vectors,
/// source bytes or container timestamps.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Timeline(pub(super) LayerState<Clock>);

impl From<Configuration> for Timeline {
    fn from(config: Configuration) -> Self {
        let clock = Clock::new(config.combined().resolution());
        Self(LayerState::Active(config, clock))
    }
}

impl Timeline {
    /// Keep probe context after an unsupported sample without granting
    /// playback access to the old layer, clock or reference pictures.
    pub fn after_gap(context: Context) -> Self {
        Self(LayerState::Headers(context))
    }
    pub fn context(&self) -> Context {
        self.0.context()
    }
    pub fn configuration(&self) -> Option<&Configuration> {
        self.0.configuration()
    }

    /// Observe one coded sample in decode order. Changes timing only on
    /// success. An index cannot establish texture validity or the presence
    /// of decoded reference images.
    pub fn advance<'a>(&mut self, headers: &'a Headers) -> VideoResult<AccessUnit<'a>> {
        let unit = self.0.for_replay(headers)?;
        let mut clock = match self.0 {
            LayerState::Active(_, clock) if !unit.configuration_changed() => clock,
            _ => Clock::new(unit.configuration().combined().resolution()),
        };
        let origin = Origin::from(&unit);
        let plane = unit.plane();
        match plane.vop_coding_type {
            CodingType::Intra | CodingType::Predictive => clock = clock.reference(plane, origin)?,
            CodingType::Bidirectional => clock.advance_b(plane, origin)?,
            CodingType::Sprite => {
                return Err(unsupported("vop_coding_type", u8::from(CodingType::Sprite)));
            }
        }
        self.0 = match unit.next_configuration() {
            Some(c) => LayerState::Active(c.clone(), clock),
            None => LayerState::default(),
        };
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
        Self::bind(
            headers,
            current,
            current.map(Configuration::context).unwrap_or_default(),
        )
    }

    fn bind(
        headers: &'a Headers,
        current: Option<&Configuration>,
        context: Context,
    ) -> VideoResult<Self> {
        let (mut input, configuration) = Input::bind(headers, current, context)?;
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
    fn new(headers: &'a Headers) -> Self {
        Self {
            units: headers.units(),
            index: 0,
        }
    }

    fn bind(
        headers: &'a Headers,
        current: Option<&Configuration>,
        context: Context,
    ) -> VideoResult<(Self, Configuration)> {
        let mut input = Self::new(headers);
        // A new sequence resets the inherited syntax before the first
        // version-dependent field. Otherwise require the matching syntax context.
        if !matches!(input.peek(), Some(Header::Sequence(_))) && headers.initial != context {
            return Err(VideoError::Missing {
                syntax: "matching visual header context",
            });
        }
        let configuration = match input.layer(context)? {
            Some(config) => config,
            None => match input.units.get(input.index) {
                Some(unit) if !matches!(unit.header, Header::Group(_) | Header::Plane(_)) => {
                    return Err(unexpected(unit));
                }
                _ => current
                    .filter(|_| input.index == 0)
                    .cloned()
                    .ok_or(VideoError::Missing {
                        syntax: "video_object_layer",
                    })?,
            },
        };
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

    fn advance_object(&mut self, context: &mut Context) {
        context.apply(&self.units[self.index]);
        self.advance_with_user_data();
    }

    // Initialization, standalone layers and VOPs share object prefix
    // ordering and the syntax reader's version and colour inheritance.
    fn layer(&mut self, mut context: Context) -> VideoResult<Option<Configuration>> {
        if matches!(self.peek(), Some(Header::Sequence(_))) {
            self.advance_object(&mut context);
        }
        if let Some(Header::VisualObject(value)) = self.peek() {
            available(value)?;
            self.advance_object(&mut context);
        }
        if matches!(self.peek(), Some(Header::VideoObject)) {
            self.advance_object(&mut context);
        }
        let Some(Unit {
            start_code: StartCode::Layer(id),
            header: Header::Layer(layer),
            ..
        }) = self.units.get(self.index)
        else {
            return Ok(None);
        };
        let object = context.object;
        if let Some(visual) = object.visual
            && visual.visual_object_type != ObjectType::Video
        {
            return Err(unsupported(
                "visual_object_type",
                u8::from(visual.visual_object_type),
            ));
        }
        let combined = Combined::try_from(layer)?;
        combined.frame_layout()?;
        self.advance_with_user_data();
        Ok(Some(Configuration(Arc::new(Parameters {
            object,
            id: *id,
            combined,
            layer: layer.clone(),
        }))))
    }
}
