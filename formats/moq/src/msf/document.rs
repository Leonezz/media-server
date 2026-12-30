//! Field-level MSF JSON. RawValue borrows *both* the quoted key and its value,
//! including escapes. No positions are reconstructed from decoded strings.
use super::*;
use crate::primitives::{GroupId, Location, ObjectId};
use serde::{
    Deserialize, Deserializer,
    de::{Error as _, MapAccess, SeqAccess, Visitor},
};
use serde_json::value::RawValue;
use std::{
    collections::{BTreeMap, HashSet},
    fmt,
};
use wire_codec::{FieldSpec, InspectLabel, StructSchema, TextCursor, TextInspect};

struct Members<'e, F> {
    apply: F,
    field_error: &'e mut Option<MoqFormatError>,
}

impl<'de, F> Visitor<'de> for Members<'_, F>
where
    F: FnMut(&'de str, &'de str) -> MoqFormatResult<()>,
{
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an MSF JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<(), A::Error> {
        while let Some((key, value)) = map.next_entry::<&'de RawValue, &'de RawValue>()? {
            if let Err(e) = (self.apply)(key.get(), value.get()) {
                *self.field_error = Some(e);
                return Err(A::Error::custom("invalid MSF field"));
            }
        }
        Ok(())
    }
}

pub(super) fn object<'a, C: TextCursor<'a>>(
    c: &mut C,
    raw: &'a str,
    mut visit: impl FnMut(&mut C, u32, &str, &'a str) -> MoqFormatResult<()>,
) -> MoqFormatResult<()> {
    let f = MsfCatalogDocument::F;
    let mut seen = HashSet::new();
    let mut field_error = None;
    let mut de = serde_json::Deserializer::from_str(raw);
    let members = Members {
        field_error: &mut field_error,
        apply: |key: &'a str, value: &'a str| {
            // Key and opaque value share the position in their own object.
            // A duplicate is diagnosed at the rejected key's position.
            let index =
                u32::try_from(seen.len()).map_err(|_| MoqFormatError::FieldLengthExceeded {
                    field: "catalog object",
                    length: seen.len() as u64,
                    max: u64::from(u32::MAX),
                })?;
            let name = c.try_map_redacted_str_indexed(f.member_name, index, key, |k| {
                let name: String = serde_json::from_str(k)?;
                if seen.contains(&name) {
                    return Err(MoqFormatError::InvalidCatalogJson(
                        serde_json::Error::custom("duplicate MSF member"),
                    ));
                }
                Ok(name)
            })?;
            visit(c, index, &name, value)?;
            seen.insert(name);
            Ok(())
        },
    };
    let result = de.deserialize_map(members).and_then(|()| de.end());
    if let Some(cause) = field_error {
        return Err(cause);
    }
    if let Err(error) = result {
        // serde_json reports a one-based byte column. At EOF the diagnostic is
        // a zero-length range immediately after the successfully read prefix.
        let offset = if error.is_eof() {
            raw.len()
        } else {
            let start = raw
                .split_inclusive('\n')
                .take(error.line().saturating_sub(1))
                .map(str::len)
                .sum::<usize>();
            raw.floor_char_boundary((start + error.column().saturating_sub(1)).min(raw.len()))
        };
        let end = raw.ceil_char_boundary((offset + 1).min(raw.len()));
        return c.try_map_redacted_str(f.invalid_json, &raw[offset..end], |_| {
            Err(MoqFormatError::InvalidCatalogJson(error))
        });
    }
    Ok(())
}

pub(super) fn required<T>(value: Option<T>, key: &'static str) -> MoqFormatResult<T> {
    value.ok_or_else(|| serde_json::Error::missing_field(key).into())
}

pub(super) fn extension<'a>(
    c: &mut impl TextCursor<'a>,
    index: u32,
    raw: &'a str,
) -> MoqFormatResult<()> {
    c.try_map_redacted_str_indexed(MsfCatalogDocument::F.extension, index, raw, |_| Ok(()))
}

pub(super) fn private<'a, T: Deserialize<'a>>(
    c: &mut impl TextCursor<'a>,
    field: FieldSpec,
    raw: &'a str,
) -> MoqFormatResult<T> {
    c.try_map_redacted_str(field, raw, |text| Ok(serde_json::from_str(text)?))
}

// A malformed number or flag may be an arbitrary string. Preserve its span
// without copying that string into the diagnostic or a syntax value.
fn scalar<'a, T: Deserialize<'a>>(
    c: &mut impl TextCursor<'a>,
    field: FieldSpec,
    raw: &'a str,
) -> MoqFormatResult<T> {
    match serde_json::from_str(raw) {
        Ok(value) => Ok(value),
        Err(e) => {
            c.try_map_redacted_str(field, raw, |_| Err(MoqFormatError::InvalidCatalogJson(e)))
        }
    }
}

pub(super) fn token<'a, T: Deserialize<'a> + InspectLabel>(
    c: &mut impl TextCursor<'a>,
    field: FieldSpec,
    raw: &'a str,
) -> MoqFormatResult<T> {
    let value = scalar(c, field, raw)?;
    c.try_map_str(field, raw, |_| Ok(value))
}

pub(super) fn uint<'a, T: Deserialize<'a> + InspectLabel + Into<u64> + Copy>(
    c: &mut impl TextCursor<'a>,
    field: FieldSpec,
    raw: &'a str,
) -> MoqFormatResult<T> {
    let value: T = scalar(c, field, raw)?;
    c.try_map_uint_str(field, raw, |_| Ok((value.into(), value)))
}

pub(super) fn group_id<'a>(
    c: &mut impl TextCursor<'a>,
    field: FieldSpec,
    raw: &'a str,
) -> MoqFormatResult<MsfGroupId> {
    let group: MsfGroupId = scalar(c, field, raw)?;
    c.try_map_int_str(field, raw, |_| {
        Ok::<_, MoqFormatError>((group.get(), group.get()))
    })?;
    Ok(group)
}

pub(super) fn number<'a>(
    c: &mut impl TextCursor<'a>,
    field: FieldSpec,
    raw: &'a str,
) -> MoqFormatResult<f64> {
    let value = scalar(c, field, raw)?;
    c.try_map_float_str(field, raw, |_| Ok((value, value)))
}

pub(super) fn name<'a>(
    c: &mut impl TextCursor<'a>,
    field: FieldSpec,
    raw: &'a str,
) -> MoqFormatResult<String> {
    c.try_map_redacted_str(field, raw, |raw| {
        let name = serde_json::from_str::<String>(raw)?;
        track::valid_name(&name)?;
        Ok(name)
    })
}

pub(super) fn namespace<'a>(
    c: &mut impl TextCursor<'a>,
    field: FieldSpec,
    raw: &'a str,
) -> MoqFormatResult<Vec<String>> {
    c.try_map_redacted_str(field, raw, |raw| {
        track::parse_namespace(&serde_json::from_str::<String>(raw)?)
    })
}

// Stream items from the original JSON. Limit the count before allocating
// or descending into the next object, including unknown vendor extensions.
struct Elements<'e, F> {
    apply: F,
    field_error: &'e mut Option<MoqFormatError>,
}

impl<'de, F, T> Visitor<'de> for Elements<'_, F>
where
    F: FnMut(u32, &'de str) -> MoqFormatResult<T>,
{
    type Value = Vec<T>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an MSF array")
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<Vec<T>, A::Error> {
        let mut result = Vec::new();
        while let Some(value) = seq.next_element::<&'de RawValue>()? {
            if result.len() >= MAX_TRACKS {
                *self.field_error = Some(invalid("catalog array budget exceeded"));
                return Err(A::Error::custom("catalog array budget exceeded"));
            }
            match (self.apply)(result.len() as u32, value.get()) {
                Ok(value) => result.push(value),
                Err(error) => {
                    *self.field_error = Some(error);
                    return Err(A::Error::custom("invalid array element"));
                }
            }
        }
        Ok(result)
    }
}

fn array<'a, C: TextCursor<'a>, T>(
    c: &mut C,
    field: impl wire_codec::ScopeTarget,
    raw: &'a str,
    mut read: impl FnMut(&mut C, &'a str) -> MoqFormatResult<T>,
) -> MoqFormatResult<Vec<T>> {
    c.scope_str(field, raw, |c| {
        let mut field_error = None;
        let mut de = serde_json::Deserializer::from_str(raw);
        let value = de.deserialize_seq(Elements {
            field_error: &mut field_error,
            apply: |index, raw| {
                c.scope_str_indexed(MsfCatalogDocument::F.item, index, raw, |c| read(c, raw))
            },
        });
        if let Some(cause) = field_error {
            return Err(cause);
        }
        Ok(value?)
    })
}

pub(super) fn dependencies<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
) -> MoqFormatResult<Vec<MsfDependency>> {
    array(c, field, raw, |_, s| {
        let value = serde_json::from_str(s)?;
        if let MsfDependency::Track(name) = &value {
            track::valid_name(name)?;
        }
        Ok(value)
    })
}

pub(super) fn accessibility<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
) -> MoqFormatResult<Vec<MsfAccessibility>> {
    array(c, field, raw, |c, s| {
        let f = MsfAccessibility::F;
        let (mut scheme, mut value) = (None, None);
        object(c, s, |c, index, key, raw| {
            match key {
                "scheme" => scheme = Some(private(c, f.scheme, raw)?),
                "value" => value = Some(private(c, f.value, raw)?),
                _ => extension(c, index, raw)?,
            }
            Ok(())
        })?;
        Ok(MsfAccessibility {
            scheme: required(scheme, "scheme")?,
            value: required(value, "value")?,
        })
    })
}

pub(super) fn buffers<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
) -> MoqFormatResult<MsfBuffers> {
    c.scope_str(field, raw, |c| {
        let f = MsfBuffers::F;
        let mut buffers = MsfBuffers::default();
        object(c, raw, |c, index, key, raw| {
            match key {
                "min" => buffers.min = Some(uint(c, f.min, raw)?),
                "max" => buffers.max = Some(uint(c, f.max, raw)?),
                "target" => buffers.target = Some(uint(c, f.target, raw)?),
                _ => extension(c, index, raw)?,
            }
            Ok(())
        })?;
        Ok(buffers)
    })
}

pub(super) fn auth_info<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
) -> MoqFormatResult<BTreeMap<String, serde_json::Value>> {
    c.scope_str(field, raw, |c| {
        let mut schemes = BTreeMap::new();
        object(c, raw, |c, index, key, raw| {
            // The value syntax belongs to the authorization scheme. Both
            // the scheme identifier and its opaque configuration are private.
            let value = c.try_map_redacted_str_indexed(
                MsfCatalogDocument::F.extension,
                index,
                raw,
                |text| -> MoqFormatResult<_> { Ok(serde_json::from_str(text)?) },
            )?;
            schemes.insert(key.to_owned(), value);
            Ok(())
        })?;
        Ok(schemes)
    })
}

pub(super) fn template<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
) -> MoqFormatResult<MsfTimelineTemplate> {
    c.scope_str(field, raw, |c| MsfTimelineTemplate::read(c, raw))
}

impl MsfTimelineTemplate {
    fn read<'a, C: TextCursor<'a>>(c: &mut C, raw: &'a str) -> MoqFormatResult<Self> {
        fn location<'a, C: TextCursor<'a>>(
            c: &mut C,
            field: FieldSpec,
            raw: &'a str,
        ) -> MoqFormatResult<Location> {
            c.scope_str(field, raw, |c| {
                let [group, object]: [&RawValue; 2] = serde_json::from_str(raw)?;
                Ok(Location {
                    group: GroupId(uint(c, Location::F.group, group.get())?),
                    object: ObjectId(uint(c, Location::F.object, object.get())?),
                })
            })
        }
        let [media, delta_media, start, delta, wall, delta_wall]: [&RawValue; 6] =
            serde_json::from_str(raw)?;
        let f = Self::F;
        Ok(Self {
            start_media_time: number(c, f.start_media_time, media.get())?,
            delta_media_time: number(c, f.delta_media_time, delta_media.get())?,
            start_location: location(c, f.start_location, start.get())?,
            delta_location: location(c, f.delta_location, delta.get())?,
            start_wallclock: number(c, f.start_wallclock, wall.get())?,
            delta_wallclock: number(c, f.delta_wallclock, delta_wall.get())?,
        })
    }
}

impl MsfInitData {
    fn read<'a, C: TextCursor<'a>>(c: &mut C, raw: &'a str) -> MoqFormatResult<Self> {
        let f = Self::F;
        let (mut id, mut kind, mut data) = (None, None, None);
        object(c, raw, |c, index, key, v| {
            match key {
                "id" => id = Some(private(c, f.id, v)?),
                "type" => {
                    kind = Some(c.try_map_redacted_str(MsfInitSource::F.kind, v, |raw| {
                        let kind = serde_json::from_str::<String>(raw)?;
                        if !matches!(
                            kind.as_str(),
                            "inline" | "track-property" | "object-property"
                        ) {
                            return Err(invalid("unknown initialization source"));
                        }
                        Ok(kind)
                    })?)
                }
                "data" => data = Some(private::<String>(c, f.source, v)?),
                _ => extension(c, index, v)?,
            }
            Ok(())
        })?;
        let data = required(data, "data")?;
        let source = match required(kind, "type")?.as_str() {
            "inline" => MsfInitSource::Inline(Bytes::from(BASE64.decode(data)?)),
            kind => {
                let hex = data
                    .strip_prefix("0x")
                    .or_else(|| data.strip_prefix("0X"))
                    .unwrap_or(&data);
                if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(invalid("invalid hexadecimal initialization property"));
                }
                let id = u64::from_str_radix(hex, 16)
                    .map_err(|_| invalid("initialization property exceeds vi64"))?;
                if kind == "track-property" {
                    MsfInitSource::TrackProperty(id)
                } else {
                    MsfInitSource::ObjectProperty(id)
                }
            }
        };
        Ok(Self {
            id: required(id, "id")?,
            source,
        })
    }
}

impl MsfTrack {
    fn read<'a, C: TextCursor<'a>>(c: &mut C, raw: &'a str) -> MoqFormatResult<Self> {
        MsfTrackPatch::read(c, raw)?.0.into_track()
    }
}

impl MsfOperation {
    fn read<'a, C: TextCursor<'a>>(c: &mut C, raw: &'a str) -> MoqFormatResult<Self> {
        const REMOVE: &[(FieldSpec, FieldSpec)] = &[
            (MsfTrack::F.name, MsfTrackRemoveRef::F.name),
            (MsfTrack::F.namespace, MsfTrackRemoveRef::F.namespace),
        ];
        c.select_fields(
            |c| Self::read_members(c, raw),
            |op| match op {
                Self::Add(_) => &[],
                Self::Remove(_) => REMOVE,
                Self::Clone(_) | Self::Update(_) => MsfTrackPatch::TRACK_FIELDS,
            },
        )
    }

    fn read_members<'a, C: TextCursor<'a>>(c: &mut C, raw: &'a str) -> MoqFormatResult<Self> {
        let f = Self::F;
        let (mut op, mut entries) = (None, None);
        // The op discriminator may follow the tracks array. Parse all fields
        // in physical order, then commit exactly one legal variant.
        object(c, raw, |c, index, key, v| {
            match key {
                "op" => {
                    op = Some(c.try_map_redacted_str(f.op, v, |raw| {
                        let op = serde_json::from_str::<String>(raw)?;
                        if !matches!(op.as_str(), "add" | "remove" | "clone" | "update") {
                            return Err(invalid("unknown delta operation"));
                        }
                        Ok(op)
                    })?)
                }
                "tracks" => entries = Some(array(c, f.tracks, v, MsfTrackPatch::read)?),
                _ => extension(c, index, v)?,
            }
            Ok(())
        })?;
        let entries = required(entries, "tracks")?;
        Ok(match required(op, "op")?.as_str() {
            "add" => Self::Add(
                entries
                    .into_iter()
                    .map(|(patch, _)| patch.into_track())
                    .collect::<MoqFormatResult<_>>()?,
            ),
            "remove" => Self::Remove(
                entries
                    .into_iter()
                    .map(|(mut patch, unknown)| {
                        let name = required(patch.name.take(), "name")?;
                        let namespace = patch.namespace.take();
                        if unknown || patch != MsfTrackPatch::default() {
                            return Err(invalid("remove permits only name and namespace"));
                        }
                        Ok(MsfTrackRemoveRef { name, namespace })
                    })
                    .collect::<MoqFormatResult<_>>()?,
            ),
            "clone" => Self::Clone(entries.into_iter().map(|(patch, _)| patch).collect()),
            "update" => Self::Update(entries.into_iter().map(|(patch, _)| patch).collect()),
            _ => unreachable!("operation was checked while reading its discriminator"),
        })
    }
}

impl MsfCatalogDocument {
    fn read<'a, C: TextCursor<'a>>(c: &mut C, raw: &'a str) -> MoqFormatResult<Self> {
        const DELTA: &[(FieldSpec, FieldSpec)] =
            &[(MsfCatalog::F.generated_at, MsfCatalogDelta::F.generated_at)];
        c.select_fields(
            |c| Self::read_members(c, raw),
            |document| match document {
                Self::Snapshot(_) => &[],
                Self::Delta(_) => DELTA,
            },
        )
    }

    fn read_members<'a, C: TextCursor<'a>>(c: &mut C, raw: &'a str) -> MoqFormatResult<Self> {
        let s = MsfCatalog::F;
        let d = MsfCatalogDelta::F;
        let (mut version, mut generated_at, mut is_complete, mut tracks) = (None, None, None, None);
        let (mut publish_tracks, mut init_data_list, mut delta_update) = (None, None, None);
        let mut extra = false;
        object(c, raw, |c, index, key, v| {
            match key {
                "version" => {
                    version = Some(c.try_map_redacted_str(s.version, v, |raw| {
                        if serde_json::from_str::<String>(raw)? != "draft-02" {
                            return Err(MoqFormatError::CatalogVersion);
                        }
                        Ok(MSF_CATALOG_VERSION)
                    })?)
                }
                "generatedAt" => generated_at = Some(uint(c, s.generated_at, v)?),
                "isComplete" => {
                    is_complete = Some(c.try_map_redacted_str(s.is_complete, v, |raw| {
                        if !serde_json::from_str::<bool>(raw)? {
                            return Err(invalid("isComplete may only be true"));
                        }
                        Ok(true)
                    })?)
                }
                "tracks" => tracks = Some(array(c, s.tracks, v, MsfTrack::read)?),
                "publishTracks" => {
                    publish_tracks = Some(array(c, s.publish_tracks, v, MsfTrack::read)?)
                }
                "initDataList" => {
                    init_data_list = Some(array(c, s.init_data_list, v, MsfInitData::read)?)
                }
                "deltaUpdate" => {
                    delta_update = Some(array(c, d.delta_update, v, MsfOperation::read)?)
                }
                _ => {
                    extra = true;
                    extension(c, index, v)?;
                }
            }
            Ok(())
        })?;
        if let Some(delta_update) = delta_update {
            if extra
                || version.is_some()
                || is_complete.is_some()
                || tracks.is_some()
                || publish_tracks.is_some()
                || init_data_list.is_some()
            {
                return Err(invalid("delta permits only generatedAt and deltaUpdate"));
            }
            let delta = MsfCatalogDelta {
                generated_at: required(generated_at, "generatedAt")?,
                delta_update,
            };
            delta.validate()?;
            Ok(Self::Delta(delta))
        } else {
            let snapshot = MsfCatalog {
                version: required(version, "version")?,
                generated_at,
                is_complete,
                tracks: required(tracks, "tracks")?,
                publish_tracks: publish_tracks.unwrap_or_default(),
                init_data_list: init_data_list.unwrap_or_default(),
            };
            snapshot.validate()?;
            Ok(Self::Snapshot(snapshot))
        }
    }
}

impl MsfCatalog {
    fn read<'a, C: TextCursor<'a>>(c: &mut C, raw: &'a str) -> MoqFormatResult<Self> {
        match MsfCatalogDocument::read(c, raw)? {
            MsfCatalogDocument::Snapshot(value) => Ok(value),
            MsfCatalogDocument::Delta(_) => Err(invalid("expected independent catalog")),
        }
    }
}

impl MsfCatalogDelta {
    fn read<'a, C: TextCursor<'a>>(c: &mut C, raw: &'a str) -> MoqFormatResult<Self> {
        match MsfCatalogDocument::read(c, raw)? {
            MsfCatalogDocument::Delta(value) => Ok(value),
            MsfCatalogDocument::Snapshot(_) => Err(invalid("expected catalog delta")),
        }
    }
}

macro_rules! catalog_text {
    ($($ty:ty),* $(,)?) => {$(
        impl TextInspect for $ty {
            type Error = MoqFormatError;

            const SCHEMA: &'static StructSchema = &Self::SCHEMA;

            fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> MoqFormatResult<Self> {
                let raw = c.remaining_str();
                check_size(raw.len())?;
                let value = Self::read(c, raw)?;
                c.take_bytes(raw.len())?;
                Ok(value)
            }
        }

        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = Box::<RawValue>::deserialize(deserializer)?;
                Self::parse_text(raw.get()).map_err(D::Error::custom)
            }
        }
    )*};
}

catalog_text!(
    MsfCatalogDocument,
    MsfCatalog,
    MsfCatalogDelta,
    MsfTrack,
    MsfTimelineTemplate
);
