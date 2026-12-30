//! Syntax checks for IETF RFC 5646 language tags shared by media formats.

use oxilangtag::LanguageTag;
use std::collections::HashSet;

/// Check the §2.1 grammar, including private-use and grandfathered tags,
/// and the case-insensitive uniqueness rules in §§2.2.5–2.2.6. This does
/// not consult the IANA registry, canonicalize or change the original text.
pub fn is_well_formed(tag: &str) -> bool {
    let Ok(parsed) = LanguageTag::parse(tag) else {
        return false;
    };

    let mut variants = HashSet::new();
    for variant in parsed.variant_subtags() {
        // The ABNF restricts each subtag to at most eight ASCII bytes.
        let mut key = [0; 8];
        key[..variant.len()].copy_from_slice(variant.as_bytes());
        key.make_ascii_lowercase();
        if !variants.insert(key) {
            return false;
        }
    }

    let mut extensions = 0u64;
    for (singleton, _) in parsed.extension_subtags() {
        let Some(id) = singleton.to_digit(36) else {
            return false;
        };
        let bit = 1u64 << id;
        if extensions & bit != 0 {
            return false;
        }
        extensions |= bit;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::is_well_formed;

    #[test]
    fn language_tag_grammar_is_distinct_from_registration_and_canonical_form() {
        for valid in [
            "en",
            "zh-cmn-Hans-CN",
            "sl-rozaj-biske-1994",
            "de-DE-u-co-phonebk",
            "i-klingon",
            "en-GB-oed",
            "X-x-X",
            "de-1901-x-1901",
            "en-a-aa-b-bb-x-a-aa",
            "en-0-a1-1-b2",
            "en-Zzzz-QM",
            "qaa",
        ] {
            assert!(is_well_formed(valid), "{valid}");
        }
        for invalid in [
            "",
            "en-US ",
            "en_US",
            "x",
            "i",
            "de-1901-1901",
            "sl-rozaj-biske-ROZAJ",
            "en-a",
            "zh--Hans",
            "zh-汉字",
            "en-0-one-0-two",
            "en-A-foo-b-bar-a-BAZ",
            "en-US\0",
            "en-abcdefghi",
        ] {
            assert!(!is_well_formed(invalid), "{invalid}");
        }
    }
}
