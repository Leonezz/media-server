use serde::{Deserialize, Serialize};
use wire_codec::SyntaxValue;

use crate::{
    inspect::inspect_lineage_node,
    lineage::EntityAnchor,
    model::{AnalysisSession, MediaFrame, TrackKind},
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
    pub enum_values: &'static [&'static str],
}

/// Autocomplete suggestion item returned by [`FieldRegistry::suggest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldSuggestion {
    pub key: String,
    pub insert_text: String,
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
/// UI bars (filter autocomplete, column pickers) query [`FieldRegistry::suggest`]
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
                        description: "Frame classification (key, delta, audio, config, metadata, unit)",
                        example: "frame.type == \"key\"",
                        enum_values: &[
                            "key",
                            "delta",
                            "audio",
                            "config",
                            "script",
                            "signaling",
                            "unit",
                        ],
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
                        enum_values: &["h264", "hevc", "av1", "vp8", "vp9", "aac", "opus"],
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
                        enum_values: &[],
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
                        enum_values: &[],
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
                        enum_values: &[],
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
                        enum_values: &[],
                    },
                    eval: |frame, session| {
                        Some(FieldValue::Int(session.frame_byte_len(frame.id) as i64))
                    },
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "frame.gop",
                        category: FieldCategory::Frame,
                        value_type: FieldValueType::Int,
                        description: "Zero-based GOP index",
                        example: "frame.gop == 0",
                        enum_values: &[],
                    },
                    eval: |frame, _| Some(FieldValue::Int(frame.gop_index as i64)),
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "frame.poc",
                        category: FieldCategory::Frame,
                        value_type: FieldValueType::Int,
                        description: "H.264 or HEVC picture order count within the coded sequence",
                        example: "frame.poc == 2",
                        enum_values: &[],
                    },
                    eval: |frame, session| {
                        Some(FieldValue::Int(session.picture_references(frame.id)?.poc))
                    },
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "frame.reference",
                        category: FieldCategory::Frame,
                        value_type: FieldValueType::Bool,
                        description: "Reference picture in H.264 or the current HEVC temporal sub-layer",
                        example: "frame.reference == true",
                        enum_values: &["true", "false"],
                    },
                    eval: |frame, session| {
                        Some(FieldValue::Bool(
                            session.picture_references(frame.id)?.is_reference,
                        ))
                    },
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "frame.missing_refs",
                        category: FieldCategory::Frame,
                        value_type: FieldValueType::Int,
                        description: "Unavailable active L0/L1 slots across slices, excluding skipped HEVC RASLs",
                        example: "frame.missing_refs > 0",
                        enum_values: &[],
                    },
                    eval: |frame, session| {
                        let picture = session.picture_references(frame.id)?;
                        (!picture.skipped_rasl())
                            .then(|| FieldValue::Int(picture.missing_slot_count() as i64))
                    },
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "frame.keyframe",
                        category: FieldCategory::Frame,
                        value_type: FieldValueType::Bool,
                        description: "True when the frame is a video keyframe",
                        example: "frame.keyframe == true",
                        enum_values: &["true", "false"],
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
                        enum_values: &["true", "false"],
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
                        enum_values: &["true", "false"],
                    },
                    eval: |frame, _| Some(FieldValue::Bool(frame.is_error_propagated)),
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "frame.has_issue",
                        category: FieldCategory::Frame,
                        value_type: FieldValueType::Bool,
                        description: "True when corrupted or flagged with an actionable error or warning by Stream Doctor",
                        example: "frame.has_issue == true",
                        enum_values: &["true", "false"],
                    },
                    eval: |frame, session| {
                        Some(FieldValue::Bool(
                            frame.is_corrupted || session.has_actionable_frame_issue(frame.id),
                        ))
                    },
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "frame.has_diagnostic",
                        category: FieldCategory::Frame,
                        value_type: FieldValueType::Bool,
                        description: "True when corrupted or associated with any Stream Doctor diagnostic (including info notes)",
                        example: "frame.has_diagnostic == true",
                        enum_values: &["true", "false"],
                    },
                    eval: |frame, session| {
                        Some(FieldValue::Bool(
                            frame.is_corrupted || session.has_frame_issue(frame.id),
                        ))
                    },
                },
                BuiltinFieldEntry {
                    descriptor: FieldDescriptor {
                        key: "track.kind",
                        category: FieldCategory::Track,
                        value_type: FieldValueType::Enum,
                        description: "Owning track media kind (video, audio, script, signaling, unknown)",
                        example: "track.kind == \"video\"",
                        enum_values: &["video", "audio", "script", "signaling", "unknown"],
                    },
                    eval: |frame, session| {
                        let k = session
                            .track(frame.track_id)
                            .map(|t| match t.kind {
                                TrackKind::Video => "video",
                                TrackKind::Audio => "audio",
                                TrackKind::Script => "script",
                                TrackKind::Signaling => "signaling",
                                TrackKind::Unknown => "unknown",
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
                        enum_values: &[],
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
                        enum_values: &[],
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
                        enum_values: &[],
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

    /// Suggest matching field descriptors or enum values given a partial filter expression.
    pub fn suggest(&self, query: &str) -> Vec<FieldSuggestion> {
        let mut clause_start = 0usize;
        for delim in ["&&", "||", "("] {
            if let Some(pos) = query.rfind(delim) {
                clause_start = clause_start.max(pos + delim.len());
            }
        }
        // Only treat `!` as unary NOT delimiter when not part of `!=`
        let q_bytes = query.as_bytes();
        for (i, &b) in q_bytes.iter().enumerate() {
            if b == b'!' && q_bytes.get(i + 1) != Some(&b'=') {
                clause_start = clause_start.max(i + 1);
            }
        }
        let active_raw = &query[clause_start..];
        let trimmed_ws = active_raw.len() - active_raw.trim_start().len();
        let active_offset = clause_start + trimmed_ws;
        let active = &query[active_offset..];

        // Check if active clause already contains a comparison operator (`<field> <op> <partial_val>`)
        let op_match = ["==", "!=", ">=", "<=", ">", "<"]
            .iter()
            .filter_map(|op| active.find(op).map(|pos| (pos, op.len())))
            .min_by_key(|(pos, _)| *pos);

        if let Some((op_pos, op_len)) = op_match {
            let field_name = active[..op_pos].trim();
            let after_op = &active[op_pos + op_len..];
            let val_ws = after_op.len() - after_op.trim_start().len();
            let val_offset = active_offset + op_pos + op_len + val_ws;
            let prefix_before_val = &query[..val_offset];
            let val_needle = after_op[val_ws..]
                .trim_start_matches(['"', '\''])
                .trim_end_matches(['"', '\''])
                .to_ascii_lowercase();

            if let Some(entry) = self
                .builtins
                .iter()
                .find(|e| e.descriptor.key == field_name)
                && !entry.descriptor.enum_values.is_empty()
            {
                return entry
                    .descriptor
                    .enum_values
                    .iter()
                    .filter(|val| {
                        val_needle.is_empty() || val.to_ascii_lowercase().starts_with(&val_needle)
                    })
                    .map(|val| {
                        let insert_token = match entry.descriptor.value_type {
                            FieldValueType::Bool => (*val).to_owned(),
                            _ => format!("\"{val}\""),
                        };
                        FieldSuggestion {
                            key: (*val).to_owned(),
                            insert_text: format!("{prefix_before_val}{insert_token}"),
                            category: entry.descriptor.category,
                            value_type: entry.descriptor.value_type,
                            description: format!("Value for {}", entry.descriptor.key),
                            example: entry.descriptor.example.to_owned(),
                        }
                    })
                    .collect();
            }
        }

        let needle = active.trim().to_ascii_lowercase();
        let field_prefix = &query[..active_offset];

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
            .map(|entry| {
                let insert_text = if needle.is_empty() && field_prefix.is_empty() {
                    entry.descriptor.example.to_owned()
                } else if entry.descriptor.value_type == FieldValueType::Dynamic {
                    format!("{field_prefix}syntax.")
                } else if matches!(
                    entry.descriptor.value_type,
                    FieldValueType::Enum | FieldValueType::Str
                ) {
                    format!("{field_prefix}{} == ", entry.descriptor.key)
                } else {
                    format!("{field_prefix}{} ", entry.descriptor.key)
                };
                FieldSuggestion {
                    key: entry.descriptor.key.to_owned(),
                    insert_text,
                    category: entry.descriptor.category,
                    value_type: entry.descriptor.value_type,
                    description: entry.descriptor.description.to_owned(),
                    example: entry.descriptor.example.to_owned(),
                }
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
        SyntaxValue::Group
        | SyntaxValue::Incomplete
        | SyntaxValue::BytesRange { .. }
        | SyntaxValue::OmittedRange { .. } => None,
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

        // Enum & bool value completion after operator
        let type_vals = registry.suggest("frame.type == ");
        assert!(
            type_vals
                .iter()
                .any(|s| s.key == "key" && s.insert_text == "frame.type == \"key\"")
        );
        let key_prefix = registry.suggest("frame.type == \"k");
        assert_eq!(key_prefix.len(), 1);
        assert_eq!(key_prefix[0].insert_text, "frame.type == \"key\"");

        let bool_vals = registry.suggest("frame.has_issue == ");
        assert!(
            bool_vals
                .iter()
                .any(|s| s.insert_text == "frame.has_issue == true")
        );

        let multi = registry.suggest("frame.codec == \"h264\" && frame.t");
        assert!(multi.iter().any(|s| s.key == "frame.type"
            && s.insert_text == "frame.codec == \"h264\" && frame.type == "));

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
