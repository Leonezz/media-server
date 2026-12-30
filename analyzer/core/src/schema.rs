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
                        description: "Codec identifier of the encoded record",
                        example: "frame.codec == \"h264\"",
                        enum_values: &[],
                    },
                    eval: |frame, _| {
                        Some(FieldValue::Str(
                            frame.codec.id()?.0.as_str().to_ascii_lowercase(),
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
                    eval: |frame, session| {
                        session
                            .frame_time(frame.id)
                            .and_then(|time| time.checked_micros())?;
                        Some(FieldValue::Int(frame.pts_ms))
                    },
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
                    eval: |frame, session| {
                        session.decode_time_us(frame.id)?;
                        Some(FieldValue::Int(frame.dts_ms))
                    },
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
                    eval: |frame, session| {
                        session.decode_time_us(frame.id)?;
                        session
                            .frame_time(frame.id)
                            .and_then(|time| time.checked_micros())?;
                        Some(FieldValue::Int(frame.cts_ms))
                    },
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
                        description: "Picture order count within the coded sequence",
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
                        description: "Reference picture in the current layer",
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
                        description: "Unresolved active L0/L1 slots across slices, excluding generated references and skipped leading pictures",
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
                        example: "syntax.unit[0].type == 5",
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
            return match lookup_syntax(node_path, frame, session) {
                SyntaxLookup::Value(v) => Some(v),
                SyntaxLookup::Missing | SyntaxLookup::Ambiguous => None,
            };
        }
        self.builtins
            .iter()
            .find(|entry| entry.descriptor.key == field)
            .and_then(|entry| (entry.eval)(frame, session))
    }

    /// Suggest matching field descriptors or enum values given a partial filter expression.
    pub fn suggest(&self, query: &str) -> Vec<FieldSuggestion> {
        self.suggest_for(query, &[])
    }

    /// Codec completions come from declared track identities, including
    /// records for which the host has no preview decoder.
    pub fn suggest_for(&self, query: &str, tracks: &[crate::MediaTrack]) -> Vec<FieldSuggestion> {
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
                && (!entry.descriptor.enum_values.is_empty() || field_name == "frame.codec")
            {
                let mut names = Vec::new();
                if field_name == "frame.codec" {
                    for track in tracks {
                        if let Some(id) = track.codec.id() {
                            names.push(id.0.as_str().to_ascii_lowercase());
                        }
                    }
                    names.sort_unstable();
                    names.dedup();
                }
                return entry
                    .descriptor
                    .enum_values
                    .iter()
                    .copied()
                    .chain(names.iter().map(String::as_str))
                    .filter(|val| {
                        val_needle.is_empty() || val.to_ascii_lowercase().starts_with(&val_needle)
                    })
                    .map(|val| {
                        let insert_token = match entry.descriptor.value_type {
                            FieldValueType::Bool => val.to_owned(),
                            _ => format!("\"{val}\""),
                        };
                        FieldSuggestion {
                            key: val.to_owned(),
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

/// Unqualified lookups never silently choose between different occurrences.
/// Unit indices are local to the current record, not session-wide IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyntaxLookup {
    Missing,
    Ambiguous,
    Value(FieldValue),
}

pub(crate) fn split_unit(path: &str) -> Option<(Option<usize>, &str)> {
    let Some(tail) = path.strip_prefix("unit[") else {
        return Some((None, path));
    };
    let (index, field) = tail.split_once("].")?;
    if field.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((Some(index.parse().ok()?), field))
}

pub fn lookup_syntax(path: &str, frame: &MediaFrame, session: &AnalysisSession) -> SyntaxLookup {
    let Some((index, path)) = split_unit(path) else {
        return SyntaxLookup::Missing;
    };
    let unit = if let Some(index) = index {
        let Some(id) = frame.sub_units.get(index) else {
            return SyntaxLookup::Missing;
        };
        Some(*id)
    } else {
        None
    };
    let Some(leaf) = path.rsplit('.').next().filter(|s| !s.is_empty()) else {
        return SyntaxLookup::Missing;
    };
    let anchor = unit.map_or(EntityAnchor::Frame(frame.id), EntityAnchor::SubUnit);
    let stack = session.resolve_lineage(anchor);
    let mut hit = None;
    for node in stack.slots.iter().flat_map(|s| &s.siblings) {
        if unit.is_some() && node.sub_unit_id != unit {
            continue;
        }
        let Ok(view) = inspect_lineage_node(session, node) else {
            continue;
        };
        let query = view
            .tree
            .root()
            .and_then(|r| path.strip_prefix(r.name())?.strip_prefix('.'))
            .unwrap_or(path);
        for field in view.tree.nodes.iter().skip(1) {
            if field.display_name() != leaf {
                continue;
            }
            let full = view.tree.node_path(field.id);
            if full != query
                && !full
                    .strip_suffix(query)
                    .is_some_and(|prefix| prefix.ends_with('.'))
            {
                continue;
            }
            let Some(value) = syntax_value_to_field(&field.value) else {
                continue;
            };
            // The same physical field can appear both mounted in a packet and
            // in its unit tree. Separate buffers and derived values do not alias.
            let span = match &view.backing {
                crate::ByteBacking::StreamSlice { layer_range, .. }
                    if field.span.start != field.span.end =>
                {
                    let start = (layer_range.start as u128) * 8;
                    Some((
                        start + u128::from(field.span.start.to_wire_bits()),
                        start + u128::from(field.span.end.to_wire_bits()),
                    ))
                }
                _ => None,
            };
            match &hit {
                Some((previous, old)) if span.is_some() && *previous == span && *old == value => {
                    continue;
                }
                Some(_) => return SyntaxLookup::Ambiguous,
                None => hit = Some((span, value)),
            }
        }
    }
    hit.map_or(SyntaxLookup::Missing, |(_, value)| {
        SyntaxLookup::Value(value)
    })
}

fn syntax_value_to_field(value: &SyntaxValue) -> Option<FieldValue> {
    match value {
        SyntaxValue::Bool(v) => Some(FieldValue::Bool(*v)),
        SyntaxValue::UInt(v) => Some(FieldValue::Int(i64::try_from(*v).ok()?)),
        SyntaxValue::Int(v) => Some(FieldValue::Int(*v)),
        SyntaxValue::Float(v) => Some(FieldValue::Str(format!("{v}"))),
        SyntaxValue::Text(s) => Some(FieldValue::Str(s.to_string())),
        SyntaxValue::Group
        | SyntaxValue::Incomplete
        | SyntaxValue::BytesRange { .. }
        | SyntaxValue::OmittedRange { .. } => None,
    }
}
