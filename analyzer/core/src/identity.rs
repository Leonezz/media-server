//! Short, checked identities used at the composition boundary. IDs are not
//! inferred from track labels, format tags, Rust type names or UI text.
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// A bounded ASCII key. Inline storage keeps lookup and cloning allocation-free
/// even when the key came from a deserialized report.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key {
    bytes: [u8; 31],
    len: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("expected a 1-31 byte identifier with ASCII letters, digits, dots, underscores or hyphens")]
pub struct InvalidKey;

impl Key {
    pub const fn try_new(name: &str) -> Result<Self, InvalidKey> {
        let src = name.as_bytes();
        let mut bytes = [0; 31];
        if src.is_empty() || src.len() > bytes.len() {
            return Err(InvalidKey);
        }
        let mut i = 0;
        while i < src.len() {
            let ch = src[i];
            if !ch.is_ascii_alphanumeric() && !(i > 0 && matches!(ch, b'.' | b'_' | b'-')) {
                return Err(InvalidKey);
            }
            bytes[i] = ch;
            i += 1;
        }
        Ok(Self {
            bytes,
            len: src.len() as u8,
        })
    }

    /// Invalid built-in names fail constant evaluation.
    pub const fn literal(name: &'static str) -> Self {
        match Self::try_new(name) {
            Ok(key) => key,
            Err(_) => panic!("invalid analyzer identifier"),
        }
    }
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).expect("validated ASCII")
    }
}
impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl Serialize for Key {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}
impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let name = std::borrow::Cow::<'de, str>::deserialize(d)?;
        Key::try_new(&name).map_err(serde::de::Error::custom)
    }
}

/// Canonical codec identity. A foreign, unrecognized declaration stays
/// unregistered even if its display name equals a registered ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CodecId(pub Key);

impl CodecId {
    pub const fn literal(name: &'static str) -> Self {
        Self(Key::literal(name))
    }
}
