//! Field-level MSF JSON. RawValue borrows *both* the quoted key and its value,
//! including escapes. No positions are reconstructed from decoded strings.
use super::{
    MSF_CATALOG_VERSION, MoqFormatError, MoqFormatResult, MsfCatalog, MsfCatalogDelta,
    MsfCatalogDocument, MsfSFrameConfig, MsfTrack, MsfTrackClone, MsfTrackRemoveRef,
};
use serde::{
    Deserialize, Deserializer,
    de::{Error as _, MapAccess, Visitor},
};
use serde_json::value::RawValue;
use std::{collections::HashSet, fmt};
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

fn ordinal(field: &'static str, index: usize) -> MoqFormatResult<u32> {
    u32::try_from(index).map_err(|_| MoqFormatError::FieldLengthExceeded {
        field,
        length: index as u64,
        max: u64::from(u32::MAX),
    })
}

fn object<'a, C: TextCursor<'a>>(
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
            // Use the member's position in this object for both its raw
            // key and any opaque value. Duplicate keys fail at their own index.
            let index = ordinal("catalog object", seen.len())?;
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

fn required<T>(value: Option<T>, key: &'static str) -> MoqFormatResult<T> {
    value.ok_or_else(|| serde_json::Error::missing_field(key).into())
}

fn extension<'a>(c: &mut impl TextCursor<'a>, index: u32, raw: &'a str) -> MoqFormatResult<()> {
    c.try_map_redacted_str_indexed(MsfCatalogDocument::F.extension, index, raw, |_| Ok(()))
}

fn private<'a, T: Deserialize<'a>>(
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

fn token<'a, T: Deserialize<'a> + InspectLabel>(
    c: &mut impl TextCursor<'a>,
    field: FieldSpec,
    raw: &'a str,
) -> MoqFormatResult<T> {
    let value = scalar(c, field, raw)?;
    c.try_map_str(field, raw, |_| Ok(value))
}

fn uint<'a, T: Deserialize<'a> + InspectLabel + Into<u64> + Copy>(
    c: &mut impl TextCursor<'a>,
    field: FieldSpec,
    raw: &'a str,
) -> MoqFormatResult<T> {
    let value: T = scalar(c, field, raw)?;
    c.try_map_uint_str(field, raw, |_| Ok((value.into(), value)))
}

fn rate<'a>(c: &mut impl TextCursor<'a>, field: FieldSpec, raw: &'a str) -> MoqFormatResult<f64> {
    let value = scalar(c, field, raw)?;
    c.try_map_float_str(field, raw, |_| Ok((value, value)))
}

fn optional<'a, C: TextCursor<'a>, T>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    read: impl FnOnce(&mut C, FieldSpec, &'a str) -> MoqFormatResult<T>,
) -> MoqFormatResult<Option<T>> {
    if raw == "null" {
        c.record_str(field, raw);
        Ok(None)
    } else {
        read(c, field, raw).map(Some)
    }
}

fn array<'a, C: TextCursor<'a>, T>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    read: impl Fn(&mut C, &'a str) -> MoqFormatResult<T>,
) -> MoqFormatResult<Vec<T>> {
    c.scope_str(field, raw, |c| {
        let items: Vec<&RawValue> = serde_json::from_str(raw)?;
        items
            .into_iter()
            .enumerate()
            .map(|(index, item)| {
                let index = ordinal("catalog array", index)?;
                c.scope_str_indexed(MsfCatalogDocument::F.item, index, item.get(), |c| {
                    read(c, item.get())
                })
            })
            .collect()
    })
}

fn strings<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
) -> MoqFormatResult<Vec<String>> {
    array(c, field, raw, |_, s| Ok(serde_json::from_str(s)?))
}

impl MsfCatalogDocument {
    fn read<'a, C: TextCursor<'a>>(c: &mut C, raw: &'a str) -> MoqFormatResult<Self> {
        let s = MsfCatalog::F;
        let d = MsfCatalogDelta::F;
        let (mut version, mut generated_at, mut is_complete, mut tracks) = (None, None, None, None);
        let mut delta_update = false;
        let (mut add_tracks, mut remove_tracks, mut clone_tracks) =
            (Vec::new(), Vec::new(), Vec::new());
        // The discriminator need not be the first JSON member.
        object(c, raw, |c, index, key, v| {
            match key {
                "deltaUpdate" => delta_update = token(c, d.delta_update, v)?,
                "version" => {
                    let n = scalar::<u32>(c, s.version, v)?;
                    version = Some(c.try_map_uint_str(s.version, v, |_| {
                        if n != MSF_CATALOG_VERSION {
                            return Err(MoqFormatError::CatalogVersion(n));
                        }
                        Ok((u64::from(n), n))
                    })?)
                }
                "generatedAt" => generated_at = optional(c, s.generated_at, v, uint)?,
                "isComplete" => is_complete = optional(c, s.is_complete, v, token)?,
                "tracks" => tracks = Some(array(c, s.tracks, v, MsfTrack::read)?),
                "addTracks" => add_tracks = array(c, d.add_tracks, v, MsfTrack::read)?,
                "removeTracks" => {
                    remove_tracks = array(c, d.remove_tracks, v, MsfTrackRemoveRef::read)?
                }
                "cloneTracks" => clone_tracks = array(c, d.clone_tracks, v, MsfTrackClone::read)?,
                _ => extension(c, index, v)?,
            }
            Ok(())
        })?;
        if delta_update {
            Ok(Self::Delta(MsfCatalogDelta {
                delta_update,
                generated_at,
                add_tracks,
                remove_tracks,
                clone_tracks,
            }))
        } else {
            Ok(Self::Snapshot(MsfCatalog {
                version: required(version, "version")?,
                generated_at,
                is_complete,
                tracks: required(tracks, "tracks")?,
            }))
        }
    }
}

impl MsfSFrameConfig {
    fn read<'a, C: TextCursor<'a>>(c: &mut C, raw: &'a str) -> MoqFormatResult<Self> {
        let f = Self::F;
        let (mut cipher_suite, mut key_id) = (None, None);
        object(c, raw, |c, index, key, v| {
            match key {
                "cipherSuite" => {
                    let suite = scalar(c, f.cipher_suite, v)?;
                    cipher_suite = Some(c.try_map_uint_str(f.cipher_suite, v, |_| {
                        let suite = Self::validate_suite(suite)?;
                        Ok::<_, MoqFormatError>((u64::from(suite), suite))
                    })?)
                }
                "keyId" => key_id = Some(uint(c, f.key_id, v)?),
                _ => extension(c, index, v)?,
            }
            Ok(())
        })?;
        Ok(Self {
            cipher_suite: required(cipher_suite, "cipherSuite")?,
            key_id: required(key_id, "keyId")?,
        })
    }
}

impl MsfTrack {
    fn read<'a, C: TextCursor<'a>>(c: &mut C, raw: &'a str) -> MoqFormatResult<Self> {
        let f = Self::F;
        let mut namespace = None;
        let mut name = None;
        let mut packaging = None;
        let mut role = None;
        let mut is_live = None;
        let mut stream_mapping = None;
        let mut codec = None;
        let mut width = None;
        let mut height = None;
        let mut framerate = None;
        let mut bitrate = None;
        let mut timescale = None;
        let mut samplerate = None;
        let mut channel_config = None;
        let mut init_data = None;
        let mut sframe = None;
        let mut render_group = None;
        let mut alt_group = None;
        let mut depends = Vec::new();
        object(c, raw, |c, index, key, v| {
            match key {
                "namespace" => namespace = optional(c, f.namespace, v, strings)?,
                "name" => name = Some(private(c, f.name, v)?),
                "packaging" => packaging = Some(private(c, f.packaging, v)?),
                "role" => role = optional(c, f.role, v, private)?,
                "isLive" => is_live = Some(token(c, f.is_live, v)?),
                "streamMapping" => stream_mapping = optional(c, f.stream_mapping, v, private)?,
                "codec" => codec = optional(c, f.codec, v, private)?,
                "width" => width = optional(c, f.width, v, uint)?,
                "height" => height = optional(c, f.height, v, uint)?,
                "framerate" => framerate = optional(c, f.framerate, v, rate)?,
                "bitrate" => bitrate = optional(c, f.bitrate, v, uint)?,
                "timescale" => timescale = optional(c, f.timescale, v, uint)?,
                "samplerate" => samplerate = optional(c, f.samplerate, v, uint)?,
                "channelConfig" => channel_config = optional(c, f.channel_config, v, private)?,
                "initData" => init_data = optional(c, f.init_data, v, private)?,
                "sframe" => {
                    sframe = optional(c, f.sframe, v, |c, f, v| {
                        c.scope_str(f, v, |c| MsfSFrameConfig::read(c, v))
                    })?
                }
                "renderGroup" => render_group = optional(c, f.render_group, v, uint)?,
                "altGroup" => alt_group = optional(c, f.alt_group, v, uint)?,
                "depends" => depends = strings(c, f.depends, v)?,
                _ => extension(c, index, v)?,
            }
            Ok(())
        })?;
        Ok(Self {
            namespace,
            name: required(name, "name")?,
            packaging: required(packaging, "packaging")?,
            role,
            is_live: required(is_live, "isLive")?,
            stream_mapping,
            codec,
            width,
            height,
            framerate,
            bitrate,
            timescale,
            samplerate,
            channel_config,
            init_data,
            sframe,
            render_group,
            alt_group,
            depends,
        })
    }
}

impl MsfTrackRemoveRef {
    fn read<'a, C: TextCursor<'a>>(c: &mut C, raw: &'a str) -> MoqFormatResult<Self> {
        let f = Self::F;
        let mut namespace = None;
        let mut name = None;
        object(c, raw, |c, index, key, v| {
            match key {
                "namespace" => namespace = optional(c, f.namespace, v, strings)?,
                "name" => name = Some(private(c, f.name, v)?),
                _ => extension(c, index, v)?,
            }
            Ok(())
        })?;
        Ok(Self {
            namespace,
            name: required(name, "name")?,
        })
    }
}

impl MsfTrackClone {
    fn read<'a, C: TextCursor<'a>>(c: &mut C, raw: &'a str) -> MoqFormatResult<Self> {
        let f = Self::F;
        let mut parent_name = None;
        let mut name = None;
        let mut codec = None;
        let mut width = None;
        let mut height = None;
        let mut framerate = None;
        let mut bitrate = None;
        let mut init_data = None;
        object(c, raw, |c, index, key, v| {
            match key {
                "parentName" => parent_name = Some(private(c, f.parent_name, v)?),
                "name" => name = Some(private(c, f.name, v)?),
                "codec" => codec = optional(c, f.codec, v, private)?,
                "width" => width = optional(c, f.width, v, uint)?,
                "height" => height = optional(c, f.height, v, uint)?,
                "framerate" => framerate = optional(c, f.framerate, v, rate)?,
                "bitrate" => bitrate = optional(c, f.bitrate, v, uint)?,
                "initData" => init_data = optional(c, f.init_data, v, private)?,
                _ => extension(c, index, v)?,
            }
            Ok(())
        })?;
        Ok(Self {
            parent_name: required(parent_name, "parentName")?,
            name: required(name, "name")?,
            codec,
            width,
            height,
            framerate,
            bitrate,
            init_data,
        })
    }
}

impl MsfCatalog {
    fn read<'a, C: TextCursor<'a>>(c: &mut C, raw: &'a str) -> MoqFormatResult<Self> {
        match MsfCatalogDocument::read(c, raw)? {
            MsfCatalogDocument::Snapshot(value) => Ok(value),
            MsfCatalogDocument::Delta(_) => {
                Err(serde_json::Error::custom("expected a catalog snapshot").into())
            }
        }
    }
}
impl MsfCatalogDelta {
    fn read<'a, C: TextCursor<'a>>(c: &mut C, raw: &'a str) -> MoqFormatResult<Self> {
        match MsfCatalogDocument::read(c, raw)? {
            MsfCatalogDocument::Delta(value) => Ok(value),
            MsfCatalogDocument::Snapshot(_) => Err(MoqFormatError::NotDelta),
        }
    }
}

// Direct serde_json callers and the byte-oriented transport use the same
// checked grammar. In particular, neither can skip SFrame or version checks.
macro_rules! catalog_text {
    ($($ty:ty),* $(,)?) => {$(
        impl TextInspect for $ty {
            type Error=MoqFormatError;
            const SCHEMA:&'static StructSchema=&Self::SCHEMA;
            fn decode_text<'a,C:TextCursor<'a>>(c:&mut C)->MoqFormatResult<Self>{
                let raw=c.remaining_str();
                let value=Self::read(c,raw)?;
                c.take_bytes(raw.len())?;
                Ok(value)
            }
        }
        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D:Deserializer<'de>>(deserializer:D)->Result<Self,D::Error>{
                let raw=Box::<RawValue>::deserialize(deserializer)?;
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
    MsfTrackRemoveRef,
    MsfTrackClone,
    MsfSFrameConfig
);
