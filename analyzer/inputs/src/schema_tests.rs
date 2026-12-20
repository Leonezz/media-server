use crate::*;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::build_demo_flv_bytes;

    #[test]
    fn field_registry_evaluates_builtin_and_syntax_fields() {
        let session = crate::Inputs::from_bytes("demo.flv", build_demo_flv_bytes(), None)
            .expect("demo session builds");
        let frame = session.frames.first().expect("demo has frames");
        let registry = FieldRegistry::builtin();

        assert_eq!(
            registry.eval("track.kind", frame, &session),
            Some(FieldValue::Str("script".to_owned()))
        );

        let by_id = FilterExpr::parse(r#"frame.codec == "h264""#)
            .unwrap()
            .unwrap();
        assert!(session.frames.iter().any(|f| by_id.matches(f, &session)));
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
