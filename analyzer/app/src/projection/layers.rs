//! The same per-source layer preferences apply to the syntax tree and the
//! interleaved record strip. Filtering a projection never removes source bytes.
use std::borrow::Cow;

use rust_i18n::t;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntaxLayer {
    Transport,
    Container,
    Codec,
}

impl SyntaxLayer {
    pub const ALL: [Self; 3] = [Self::Transport, Self::Container, Self::Codec];

    pub fn label(self) -> Cow<'static, str> {
        match self {
            Self::Transport => t!("layer_transport"),
            Self::Container => t!("layer_container"),
            Self::Codec => t!("stage_codec"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyntaxLayers(u8);

impl Default for SyntaxLayers {
    fn default() -> Self {
        Self::ALL
    }
}

impl SyntaxLayers {
    pub const NONE: Self = Self(0);
    pub const ALL: Self = Self(0b111);

    pub const fn contains(self, layer: SyntaxLayer) -> bool {
        self.0 & (1 << layer as u8) != 0
    }

    pub const fn with(self, layer: SyntaxLayer, enabled: bool) -> Self {
        let bit = 1 << layer as u8;
        Self(if enabled { self.0 | bit } else { self.0 & !bit })
    }

    /// A selection can move from e.g. an HTTP request to a raw access
    /// unit. Keep its only available layer readable without changing preferences.
    pub fn effective(self, available: Self) -> Self {
        let shown = Self(self.0 & available.0);
        if shown == Self::NONE {
            available
        } else {
            shown
        }
    }

    /// Return None if the action would hide the last available layer.
    pub fn toggled(self, layer: SyntaxLayer, available: Self) -> Option<Self> {
        if !available.contains(layer) {
            return None;
        }
        let shown = self.effective(available);
        let next = shown.with(layer, !shown.contains(layer));
        (next != Self::NONE).then_some(Self((self.0 & !available.0) | next.0))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyntaxScope {
    pub layers: SyntaxLayers,
    pub path_only: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimingMode {
    Track,
    #[default]
    Interleave,
    ByteMap,
}

#[cfg(test)]
mod tests {
    use super::*;
    use SyntaxLayer::*;

    #[test]
    fn switching_to_a_single_layer_never_empties_the_outline_or_loses_preferences() {
        let tag = SyntaxLayers::ALL.with(Transport, false);
        let codec = tag.with(Container, false);
        let preferred = SyntaxLayers::ALL.toggled(Codec, tag).unwrap();
        assert!(preferred.contains(Transport));
        assert_eq!(preferred.toggled(Container, tag), None);
        assert_eq!(preferred.toggled(Transport, tag), None);
        assert_eq!(preferred.effective(codec), codec);
        assert_eq!(preferred.toggled(Codec, codec), None);
        assert_eq!(preferred.effective(tag), tag.with(Codec, false));
    }
}
