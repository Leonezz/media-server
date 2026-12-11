use serde::{Deserialize, Serialize};
use wire_codec::SyntaxValue;

use crate::{
    inspect::inspect_lineage_node,
    model::{AnalysisSession, MediaFrame, TrackKind},
    projection::EntityAnchor,
};

/// Logical category of an inspectable/queryable stream field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FieldCategory {
    Frame,
    Track,
    Packet,
    Signaling,
    Syntax,
}

/// Scalar type family exposed by a registered field descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FieldValueType {
    Int,
    Bool,
    Str,
    Enum,
    Timestamp,
    Dynamic,
}

/// Typed field value produced by schema evaluation and filter parsing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FieldValue {
    Int(i64),
    Bool(bool),
    Str(String),
}

/// Metadata describing a static or dynamic queryable field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldDescriptor {
    pub key: &'static str,
    pub category: FieldCategory,
    pub value_type: FieldValueType,
    pub description: &'static str,
    pub example: &'static str,
}

/// Autocomplete suggestion item returned by [`FieldRegistry::suggest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldSuggestion {
    pub key: String,
    pub category: FieldCategory,
    pub value_type: FieldValueType,
    pub description: String,
    pub example: String,
}

type BuiltinEvalFn = fn(&MediaFrame, &AnalysisSession) -> Option<FieldValue>;

#[derive(Clone, Copy)]
struct BuiltinFieldEntry {
    descriptor: FieldDescriptor,
    eval: BuiltinEvalFn,
}

/// Central metadata and evaluation registry for frame, track, packet, and wire syntax fields.
///
/// UI bars (filter autocomplete, column pickers, TUI completion) query [`FieldRegistry::suggest`]
/// instead of hardcoding field lists, while [`crate::filter::FilterExpr`] delegates evaluation
/// to [`FieldRegistry::eval`].
pub struct FieldRegistry {
    builtins: Vec<BuiltinFieldEntry>,
}

impl FieldRegistry {
    /// Return the built-in registry covering core media metadata plus dynamic `syntax.*` fallback.
    pub fn builtin() -> &'static Self {
        static BUILTIN: std::sync::OnceLock<FieldRegistry> = std::sync::OnceLock::new();
        BUILTIN.get_or_init(Self::build_builtin)
    }

    fn build_builtin() -> Self {
        Self {
            builtins: vec![
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "frame.type",
                        category: FieldCategory::Frame,
                        value_type: FieldValueType::Enum,
                        description: "Frame classification (key, delta, audio, config, metadata)",
                        example: "frame.type == \"key\"",
                    },
                    eval: |frame, _| Some(FieldValue::Str(frame.kind.filter_name().to_owned())),
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "frame.codec",
                        category: FieldCategory::Frame,
                        value_type: FieldValueType::Str,
                        description: "Short codec identifier (h264, hevc, av1, vp8, vp9, aac, opus)",
                        example: "frame.codec == \"h264\"",
                    },
                    eval: |frame, _| {
                        Some(FieldValue::Str(
                            frame.codec.short_name().to_ascii_lowercase(),
                        ))
                    },
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "frame.pts",
                        category: FieldCategory::Frame,
                        value_type: FieldValueType::Timestamp,
                        description: "Presentation timestamp in milliseconds",
                        example: "frame.pts >= 1000",
                    },
                    eval: |frame, _| Some(FieldValue::Int(frame.pts_ms)),
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "frame.dts",
                        category: FieldCategory::Frame,
                        value_type: FieldValueType::Timestamp,
                        description: "Decoding timestamp in milliseconds",
                        example: "frame.dts >= 0",
                    },
                    eval: |frame, _| Some(FieldValue::Int(frame.dts_ms)),
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "frame.cts",
                        category: FieldCategory::Frame,
                        value_type: FieldValueType::Int,
                        description: "Composition time offset (PTS - DTS) in milliseconds",
                        example: "frame.cts != 0",
                    },
                    eval: |frame, _| Some(FieldValue::Int(frame.cts_ms)),
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "frame.size",
                        category: FieldCategory::Frame,
                        value_type: FieldValueType::Int,
                        description: "Encoded frame payload size in bytes",
                        example: "frame.size > 8192",
                    },
                    eval: |frame, _| Some(FieldValue::Int(frame.byte_range.len() as i64)),
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "frame.gop",
                        category: FieldCategory::Frame,
                        value_type: FieldValueType::Int,
                        description: "Zero-based GOP index",
                        example: "frame.gop == 0",
                    },
                    eval: |frame, _| Some(FieldValue::Int(frame.gop_index as i64)),
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "frame.keyframe",
                        category: FieldCategory::Frame,
                        value_type: FieldValueType::Bool,
                        description: "True when the frame is a video keyframe",
                        example: "frame.keyframe == true",
                    },
                    eval: |frame, _| {
                        Some(FieldValue::Bool(
                            frame.kind == crate::model::FrameKind::VideoKey,
                        ))
                    },
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "frame.corrupted",
                        category: FieldCategory::Frame,
                        value_type: FieldValueType::Bool,
                        description: "True when the frame has a direct bitstream error",
                        example: "frame.corrupted == true",
                    },
                    eval: |frame, _| Some(FieldValue::Bool(frame.is_corrupted)),
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "frame.propagated",
                        category: FieldCategory::Frame,
                        value_type: FieldValueType::Bool,
                        description: "True when affected by an earlier reference corruption",
                        example: "frame.propagated == true",
                    },
                    eval: |frame, _| Some(FieldValue::Bool(frame.is_error_propagated)),
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "frame.has_issue",
                        category: FieldCategory::Frame,
                        value_type: FieldValueType::Bool,
                        description: "True when corrupted or flagged by Stream Doctor",
                        example: "frame.has_issue == true",
                    },
                    eval: |frame, session| {
                        Some(FieldValue::Bool(
                            frame.is_corrupted || !session.issues_for_frame(frame.id).is_empty(),
                        ))
                    },
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "track.kind",
                        category: FieldCategory::Track,
                        value_type: FieldValueType::Enum,
                        description: "Owning track media kind (video, audio, script, signaling)",
                        example: "track.kind == \"video\"",
                    },
                    eval: |frame, session| {
                        let k = session
                            .track(frame.track_id)
                            .map(|t| match t.kind {
                                TrackKind::Video => "video",
                                TrackKind::Audio => "audio",
                                TrackKind::Script => "script",
                                TrackKind::Signaling => "signaling",
                            })
                            .unwrap_or("unknown");
                        Some(FieldValue::Str(k.to_owned()))
                    },
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "track.id",
                        category: FieldCategory::Track,
                        value_type: FieldValueType::Int,
                        description: "Numeric track identifier",
                        example: "track.id == 1",
                    },
                    eval: |frame, _| Some(FieldValue::Int(i64::from(frame.track_id.0))),
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "packet.count",
                        category: FieldCategory::Packet,
                        value_type: FieldValueType::Int,
                        description: "Number of transport packets mapped to this frame",
                        example: "packet.count > 1",
                    },
                    eval: |frame, _| Some(FieldValue::Int(frame.packet_ids.len() as i64)),
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "syntax.<node_path>",
                        category: FieldCategory::Syntax,
                        value_type: FieldValueType::Dynamic,
                        description: "Dynamic lookup into the inspected protocol/bitstream SyntaxTree",
                        example: "syntax.nal_unit_type == 5",
                    },
                    eval: |_, _| None,
                },
            ],
        }
    }

    /// Return static field descriptors registered in the schema.
    pub fn descriptors(&self) -> Vec<&FieldDescriptor> {
        self.builtins.iter().map(|e| &e.descriptor).collect()
    }

    /// Evaluate a field key (static or dynamic `syntax.<node_path>`) on `frame`.
    pub fn eval(
        &self,
        field: &str,
        frame: &MediaFrame,
        session: &AnalysisSession,
    ) -> Option<FieldValue> {
        if let Some(node_path) = field.strip_prefix("syntax.") {
            return eval_syntax_field(node_path, frame, session);
        }
        self.builtins
            .iter()
            .find(|entry| entry.descriptor.key == field)
            .and_then(|entry| (entry.eval)(frame, session))
    }

    /// Suggest matching field descriptors for autocomplete given a partial prefix/query.
    pub fn suggest(&self, prefix: &str) -> Vec<FieldSuggestion> {
        let needle = prefix.trim().to_ascii_lowercase();
        self.builtins
            .iter()
            .filter(|entry| {
                needle.is_empty()
                    || entry.descriptor.key.to_ascii_lowercase().contains(&needle)
                    || entry
                        .descriptor
                        .description
                        .to_ascii_lowercase()
                        .contains(&needle)
            })
            .map(|entry| FieldSuggestion {
                key: entry.descriptor.key.to_owned(),
                category: entry.descriptor.category,
                value_type: entry.descriptor.value_type,
                description: entry.descriptor.description.to_owned(),
                example: entry.descriptor.example.to_owned(),
            })
            .collect()
    }
}

fn eval_syntax_field(
    node_path: &str,
    frame: &MediaFrame,
    session: &AnalysisSession,
) -> Option<FieldValue> {
    if node_path.is_empty() {
        return None;
    }
    let stack = session.resolve_lineage(EntityAnchor::Frame(frame.id));
    for slot in &stack.slots {
        for node in &slot.siblings {
            let Ok(view) = inspect_lineage_node(session, node) else {
                continue;
            };
            if let Some(found) = view.tree.find_by_path(node_path) {
                return syntax_value_to_field(&found.value);
            }
        }
    }
    None
}

fn syntax_value_to_field(value: &SyntaxValue) -> Option<FieldValue> {
    match value {
        SyntaxValue::Bool(v) => Some(FieldValue::Bool(*v)),
        SyntaxValue::UInt(v) => Some(FieldValue::Int(i64::try_from(*v).unwrap_or(i64::MAX))),
        SyntaxValue::Int(v) => Some(FieldValue::Int(*v)),
        SyntaxValue::Float(v) => Some(FieldValue::Str(format!("{v}"))),
        SyntaxValue::Text(s) => Some(FieldValue::Str(s.to_string())),
        SyntaxValue::Group | SyntaxValue::Incomplete | SyntaxValue::BytesRange { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::build_demo_flv_bytes;

    #[test]
    fn field_registry_evaluates_builtin_and_syntax_fields() {
        let session = AnalysisSession::from_bytes("demo.flv", build_demo_flv_bytes(), None)
            .expect("demo session builds");
        let frame = session.frames.first().expect("demo has frames");
        let registry = FieldRegistry::builtin();

        assert_eq!(
            registry.eval("track.kind", frame, &session),
            Some(FieldValue::Str("script".to_owned()))
        );

        let suggestions = registry.suggest("frame.");
        assert!(suggestions.iter().any(|s| s.key == "frame.pts"));
        assert!(suggestions.iter().any(|s| s.key == "frame.size"));

        // Ensure syntax.* dynamic lookup traverses inspected lineage nodes cleanly.
        let has_avc_profile = session.frames.iter().any(|f| {
            registry.eval("syntax.AVCProfileIndication", f, &session) == Some(FieldValue::Int(100))
        });
        assert!(has_avc_profile);
        // Also verify filter integration with dynamic syntax.* expression.
        let expr = crate::filter::FilterExpr::parse("syntax.AVCProfileIndication == 100")
            .unwrap()
            .unwrap();
        assert!(session.frames.iter().any(|f| expr.matches(f, &session)));
    }
}
