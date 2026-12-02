use query_segmentation::{Segment, SegmentConcrete};
use regex::{Regex, RegexBuilder};
use std::borrow::Cow;
use unicode_normalization::{IsNormalized, UnicodeNormalization, is_nfc_quick, is_nfd_quick};

#[derive(Debug, Clone, Copy, Default)]
pub struct SearchOptions {
    pub case_insensitive: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum SegmentKind {
    Substr,
    Prefix,
    Suffix,
    Exact,
}

#[derive(Clone, Debug)]
pub(crate) enum SegmentMatcher {
    Concrete(SegmentMatcherConcrete),
    Star,
    GlobStar,
}

#[derive(Clone, Debug)]
pub(crate) enum SegmentMatcherConcrete {
    Plain {
        kind: SegmentKind,
        needle: String,
    },
    PlainNormalized {
        kind: SegmentKind,
        variants: Vec<String>,
        nfc: String,
    },
    Regex {
        regex: Regex,
    },
    RegexNormalized {
        raw: Regex,
        nfc: Regex,
    },
}

pub(crate) fn is_normalization_inert(value: &str) -> bool {
    value.is_ascii()
        || (matches!(is_nfc_quick(value.chars()), IsNormalized::Yes)
            && matches!(is_nfd_quick(value.chars()), IsNormalized::Yes))
}

pub(crate) fn normalization_variants(value: &str) -> Vec<String> {
    if is_normalization_inert(value) {
        return vec![value.to_string()];
    }
    let mut variants = vec![value.to_string()];
    let nfc: String = value.nfc().collect();
    if !variants.contains(&nfc) {
        variants.push(nfc);
    }
    let nfd: String = value.nfd().collect();
    if !variants.contains(&nfd) {
        variants.push(nfd);
    }
    variants
}

fn match_plain(kind: SegmentKind, candidate: &str, needle: &str) -> bool {
    match kind {
        SegmentKind::Substr => candidate.contains(needle),
        SegmentKind::Prefix => candidate.starts_with(needle),
        SegmentKind::Suffix => candidate.ends_with(needle),
        SegmentKind::Exact => candidate == needle,
    }
}

impl SegmentMatcherConcrete {
    pub(crate) fn matches(&self, candidate: &str) -> bool {
        match self {
            SegmentMatcherConcrete::Plain { kind, needle } => match_plain(*kind, candidate, needle),
            SegmentMatcherConcrete::PlainNormalized {
                kind,
                variants,
                nfc,
            } => {
                if variants.iter().any(|v| match_plain(*kind, candidate, v)) {
                    return true;
                }
                if !candidate.is_ascii() {
                    let candidate_nfc: String = candidate.nfc().collect();
                    return match_plain(*kind, &candidate_nfc, nfc);
                }
                false
            }
            SegmentMatcherConcrete::Regex { regex } => regex.is_match(candidate),
            SegmentMatcherConcrete::RegexNormalized { raw, nfc } => {
                if raw.is_match(candidate) {
                    return true;
                }
                if !candidate.is_ascii() {
                    let candidate_nfc: String = candidate.nfc().collect();
                    return nfc.is_match(&candidate_nfc);
                }
                false
            }
        }
    }
}

pub(crate) fn build_regex_matcher(
    pattern: &str,
    options: SearchOptions,
) -> Result<SegmentMatcherConcrete, regex::Error> {
    let mut builder = RegexBuilder::new(pattern);
    builder.case_insensitive(options.case_insensitive);
    let regex = builder.build()?;
    if is_normalization_inert(pattern) {
        return Ok(SegmentMatcherConcrete::Regex { regex });
    }
    let nfc_pattern: String = pattern.nfc().collect();
    let nfc = if nfc_pattern == pattern {
        Some(regex.clone())
    } else {
        let mut nfc_builder = RegexBuilder::new(&nfc_pattern);
        nfc_builder.case_insensitive(options.case_insensitive);
        nfc_builder.build().ok()
    };
    Ok(match nfc {
        Some(nfc) => SegmentMatcherConcrete::RegexNormalized { raw: regex, nfc },
        None => SegmentMatcherConcrete::Regex { regex },
    })
}

fn wildcard_to_regex(pattern: &str) -> String {
    let mut regex = String::with_capacity(pattern.len() + 3);
    regex.push('^');
    for ch in pattern.chars() {
        match ch {
            '*' => regex.push_str(".*"),
            '?' => regex.push('.'),
            _ => {
                let mut buf = [0u8; 4];
                let encoded = ch.encode_utf8(&mut buf);
                regex.push_str(&regex::escape(encoded));
            }
        }
    }
    regex.push('$');
    regex
}

pub(crate) fn build_segment_matchers(
    segments: &[Segment<'_>],
    options: SearchOptions,
) -> Result<Vec<SegmentMatcher>, regex::Error> {
    segments
        .iter()
        .map(|segment| match segment {
            Segment::GlobStar => Ok(SegmentMatcher::GlobStar),
            Segment::Star => Ok(SegmentMatcher::Star),
            Segment::Concrete(concrete) => build_concrete_segment_matcher(concrete, options),
        })
        .collect()
}

fn concrete_regex_pattern(kind: SegmentKind, value: &str, is_wildcard: bool) -> String {
    if is_wildcard {
        // Wildcard pattern is /exact/ by default, so we don't need to
        // adjust it based on SegmentKind.
        wildcard_to_regex(value)
    } else {
        let base = regex::escape(value);
        match kind {
            SegmentKind::Substr => base,
            SegmentKind::Prefix => format!("^(?:{base})"),
            SegmentKind::Suffix => format!("(?:{base})$"),
            SegmentKind::Exact => format!("^(?:{base})$"),
        }
    }
}

pub(crate) fn decomposed_name(name: &str) -> Cow<'_, str> {
    if matches!(is_nfd_quick(name.chars()), IsNormalized::Yes) {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(name.nfd().collect())
    }
}

/// A literal path component. Compile its Unicode case fold once across siblings,
/// and only when an ASCII comparison cannot decide the match.
pub(crate) fn literal_name_matcher(name: &str, case_insensitive: bool) -> impl Fn(&str) -> bool {
    // Decompose before folding so an accented capital such as İ retains its dot.
    let normalized = decomposed_name(name);
    let folded = std::cell::OnceCell::new();
    move |candidate| {
        if candidate == name {
            return true;
        }
        if name.is_ascii() && candidate.is_ascii() {
            return case_insensitive && candidate.eq_ignore_ascii_case(name);
        }
        let candidate = decomposed_name(candidate);
        if !case_insensitive {
            return candidate == normalized;
        }
        let regex = folded.get_or_init(|| {
            let pattern = concrete_regex_pattern(SegmentKind::Exact, &normalized, false);
            RegexBuilder::new(&pattern)
                .case_insensitive(true)
                .build()
                .ok()
        });
        regex.as_ref().is_some_and(|re| re.is_match(&candidate))
    }
}

fn build_concrete_segment_matcher(
    segment: &SegmentConcrete<'_>,
    options: SearchOptions,
) -> Result<SegmentMatcher, regex::Error> {
    let kind = segment_kind(segment);
    let value = segment.as_value();
    let is_wildcard = value.contains('*') || value.contains('?');
    let inert = is_normalization_inert(value);
    if options.case_insensitive || is_wildcard {
        let pattern = concrete_regex_pattern(kind, value, is_wildcard);
        let mut builder = RegexBuilder::new(&pattern);
        builder.case_insensitive(options.case_insensitive);
        let regex = builder.build()?;
        if inert {
            Ok(SegmentMatcher::Concrete(SegmentMatcherConcrete::Regex {
                regex,
            }))
        } else {
            let nfc_value: String = value.nfc().collect();
            let nfc = if nfc_value == value {
                regex.clone()
            } else {
                let nfc_pattern = concrete_regex_pattern(kind, &nfc_value, is_wildcard);
                let mut nfc_builder = RegexBuilder::new(&nfc_pattern);
                nfc_builder.case_insensitive(options.case_insensitive);
                nfc_builder.build()?
            };
            Ok(SegmentMatcher::Concrete(
                SegmentMatcherConcrete::RegexNormalized { raw: regex, nfc },
            ))
        }
    } else if inert {
        Ok(SegmentMatcher::Concrete(SegmentMatcherConcrete::Plain {
            kind,
            needle: value.to_string(),
        }))
    } else {
        let variants = normalization_variants(value);
        let nfc = value.nfc().collect();
        Ok(SegmentMatcher::Concrete(
            SegmentMatcherConcrete::PlainNormalized {
                kind,
                variants,
                nfc,
            },
        ))
    }
}

fn segment_kind(segment: &SegmentConcrete<'_>) -> SegmentKind {
    match segment {
        SegmentConcrete::Substr(_) => SegmentKind::Substr,
        SegmentConcrete::Prefix(_) => SegmentKind::Prefix,
        SegmentConcrete::Suffix(_) => SegmentKind::Suffix,
        SegmentConcrete::Exact(_) => SegmentKind::Exact,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        SearchOptions, SegmentKind, SegmentMatcher, SegmentMatcherConcrete, build_segment_matchers,
        segment_kind, wildcard_to_regex,
    };
    use query_segmentation::{Segment, SegmentConcrete};

    // --- wildcard_to_regex edge cases ---

    #[test]
    fn wildcard_glob_tokens_are_converted() {
        assert_eq!(wildcard_to_regex("foo*bar?baz"), "^foo.*bar.baz$");
    }

    #[test]
    fn wildcard_only_star() {
        assert_eq!(wildcard_to_regex("*"), "^.*$");
    }

    #[test]
    fn wildcard_only_question() {
        assert_eq!(wildcard_to_regex("?"), "^.$");
    }

    #[test]
    fn wildcard_mixed_starts_ends() {
        assert_eq!(wildcard_to_regex("*foo?"), "^.*foo.$");
        assert_eq!(wildcard_to_regex("?foo*"), "^.foo.*$");
    }

    #[test]
    fn wildcard_escapes_regex_characters() {
        assert_eq!(wildcard_to_regex("file.+(1)"), "^file\\.\\+\\(1\\)$");
    }

    #[test]
    fn wildcard_escapes_unicode() {
        // '?' acts as a wildcard (single character), not a literal, so it becomes '.' in the regex.
        assert_eq!(wildcard_to_regex("café*(a?)"), "^café.*\\(a.\\)$");
    }

    #[test]
    fn wildcard_empty_string() {
        assert_eq!(wildcard_to_regex(""), "^$");
    }

    // --- segment_kind mapping ---

    #[test]
    fn segment_kind_mapping() {
        let substr = Segment::substr("abc");
        assert!(matches!(
            segment_kind(expect_concrete(&substr)),
            SegmentKind::Substr
        ));
        let prefix = Segment::prefix("abc");
        assert!(matches!(
            segment_kind(expect_concrete(&prefix)),
            SegmentKind::Prefix
        ));
        let suffix = Segment::suffix("abc");
        assert!(matches!(
            segment_kind(expect_concrete(&suffix)),
            SegmentKind::Suffix
        ));
        let exact = Segment::exact("abc");
        assert!(matches!(
            segment_kind(expect_concrete(&exact)),
            SegmentKind::Exact
        ));
    }

    #[test]
    fn globstar_segment_builds_globstar_matcher() {
        let segments = [Segment::GlobStar, Segment::prefix("foo")];
        let opts = SearchOptions::default();
        let matchers = build_segment_matchers(&segments, opts).expect("ok");
        assert!(matches!(matchers[0], SegmentMatcher::GlobStar));
        assert!(matches!(
            matchers[1],
            SegmentMatcher::Concrete(SegmentMatcherConcrete::Regex { .. })
                | SegmentMatcher::Concrete(SegmentMatcherConcrete::Plain { .. })
        ));
    }

    #[test]
    fn star_segment_builds_star_matcher() {
        let segments = [Segment::Star];
        let opts = SearchOptions::default();
        let matchers = build_segment_matchers(&segments, opts).expect("ok");
        assert!(matches!(matchers[0], SegmentMatcher::Star));
    }

    // --- build_segment_matchers (plain, no wildcard, case-sensitive) ---

    #[test]
    fn build_plain_matchers_without_case_insensitive() {
        let segments = [
            Segment::substr("mid"),
            Segment::prefix("pre"),
            Segment::suffix("suf"),
            Segment::exact("exact"),
        ];
        let opts = SearchOptions {
            case_insensitive: false,
        };
        let matchers = build_segment_matchers(&segments, opts).expect("ok");
        assert_eq!(matchers.len(), 4);
        // All should be Plain
        for (m, s) in matchers.iter().zip(segments.iter()) {
            match m {
                SegmentMatcher::Concrete(SegmentMatcherConcrete::Plain { kind, needle }) => {
                    assert_eq!(needle, expect_concrete(s).as_value());
                    assert_eq!(*kind as u8, segment_kind(expect_concrete(s)) as u8);
                }
                _ => panic!("Expected Plain matcher"),
            }
        }
    }

    // --- build_segment_matchers with case_insensitive true (regex) ---

    #[test]
    fn build_regex_matchers_case_insensitive() {
        let segments = [
            Segment::substr("mid"),
            Segment::prefix("pre"),
            Segment::suffix("suf"),
            Segment::exact("exact"),
        ];
        let opts = SearchOptions {
            case_insensitive: true,
        };
        let matchers = build_segment_matchers(&segments, opts).expect("ok");
        assert_eq!(matchers.len(), 4);
        let patterns: Vec<_> = matchers
            .iter()
            .map(|m| match m {
                SegmentMatcher::Concrete(SegmentMatcherConcrete::Regex { regex }) => {
                    regex.as_str().to_string()
                }
                _ => panic!("Expected Regex matcher"),
            })
            .collect();
        assert_eq!(patterns[0], "mid"); // substr
        assert_eq!(patterns[1], "^(?:pre)"); // prefix
        assert_eq!(patterns[2], "(?:suf)$"); // suffix
        assert_eq!(patterns[3], "^(?:exact)$"); // exact
    }

    // --- wildcard forces regex even when case_sensitive ---

    #[test]
    fn wildcard_forces_regex_exact_anchor() {
        let segments = [Segment::exact("foo*bar?baz")];
        let opts = SearchOptions {
            case_insensitive: false,
        };
        let matchers = build_segment_matchers(&segments, opts).expect("ok");
        assert_eq!(matchers.len(), 1);
        match &matchers[0] {
            SegmentMatcher::Concrete(SegmentMatcherConcrete::Regex { regex }) => {
                assert_eq!(regex.as_str(), "^foo.*bar.baz$");
            }
            _ => panic!("Expected regex for wildcard segment"),
        }
    }

    #[test]
    fn wildcard_case_sensitive() {
        let segments = [Segment::substr("A*B")];
        let opts = SearchOptions {
            case_insensitive: false,
        };
        let matchers = build_segment_matchers(&segments, opts).expect("ok");
        match &matchers[0] {
            SegmentMatcher::Concrete(SegmentMatcherConcrete::Regex { regex }) => {
                assert!(!regex.is_match("aXXb"));
                assert!(regex.is_match("AXXB"));
            }
            _ => panic!("Expected regex matcher"),
        }
    }

    #[test]
    fn wildcard_case_insensitive() {
        let segments = [Segment::substr("A*B")];
        let opts = SearchOptions {
            case_insensitive: true,
        };
        let matchers = build_segment_matchers(&segments, opts).expect("ok");
        match &matchers[0] {
            SegmentMatcher::Concrete(SegmentMatcherConcrete::Regex { regex }) => {
                assert!(regex.is_match("aXXb"));
                assert!(regex.is_match("AXXB"));
            }
            _ => panic!("Expected regex matcher"),
        }
    }

    // --- SegmentMatcher.matches for Plain variants ---

    #[test]
    fn plain_substr_matches() {
        let m = SegmentMatcherConcrete::Plain {
            kind: SegmentKind::Substr,
            needle: "abc".into(),
        };
        assert!(m.matches("zzzabczzz"));
        assert!(!m.matches("abz"));
    }

    #[test]
    fn plain_prefix_matches() {
        let m = SegmentMatcherConcrete::Plain {
            kind: SegmentKind::Prefix,
            needle: "start".into(),
        };
        assert!(m.matches("start_of_line"));
        assert!(!m.matches("line_start"));
    }

    #[test]
    fn plain_suffix_matches() {
        let m = SegmentMatcherConcrete::Plain {
            kind: SegmentKind::Suffix,
            needle: "tail".into(),
        };
        assert!(m.matches("segment_tail"));
        assert!(!m.matches("tail_segment"));
    }

    #[test]
    fn plain_exact_matches() {
        let m = SegmentMatcherConcrete::Plain {
            kind: SegmentKind::Exact,
            needle: "only".into(),
        };
        assert!(m.matches("only"));
        assert!(!m.matches("only1"));
    }

    // --- SegmentMatcher.matches for Regex variants ---

    #[test]
    fn regex_substr_equivalent() {
        let segments = [Segment::substr("abc")];
        let opts = SearchOptions {
            case_insensitive: true,
        };
        let m = build_segment_matchers(&segments, opts).unwrap().remove(0);
        match m {
            SegmentMatcher::Concrete(SegmentMatcherConcrete::Regex { regex }) => {
                assert!(regex.is_match("zzzAbCzzz"));
            }
            _ => panic!("Expected regex matcher"),
        }
    }

    #[test]
    fn regex_prefix_equivalent() {
        let segments = [Segment::prefix("abc")];
        let opts = SearchOptions {
            case_insensitive: true,
        };
        let m = build_segment_matchers(&segments, opts).unwrap().remove(0);
        match m {
            SegmentMatcher::Concrete(SegmentMatcherConcrete::Regex { regex }) => {
                assert!(regex.is_match("AbCzzz"));
                assert!(!regex.is_match("zzzabc"));
            }
            _ => panic!("Expected regex matcher"),
        }
    }

    #[test]
    fn regex_suffix_equivalent() {
        let segments = [Segment::suffix("abc")];
        let opts = SearchOptions {
            case_insensitive: true,
        };
        let m = build_segment_matchers(&segments, opts).unwrap().remove(0);
        match m {
            SegmentMatcher::Concrete(SegmentMatcherConcrete::Regex { regex }) => {
                assert!(regex.is_match("zzzAbC"));
                assert!(!regex.is_match("AbCzzz"));
            }
            _ => panic!("Expected regex matcher"),
        }
    }

    #[test]
    fn regex_exact_equivalent() {
        let segments = [Segment::exact("abc")];
        let opts = SearchOptions {
            case_insensitive: true,
        };
        let m = build_segment_matchers(&segments, opts).unwrap().remove(0);
        match m {
            SegmentMatcher::Concrete(SegmentMatcherConcrete::Regex { regex }) => {
                assert!(regex.is_match("AbC"));
                assert!(!regex.is_match("xabc"));
            }
            _ => panic!("Expected regex matcher"),
        }
    }

    // --- Mixed segments producing both Plain and Regex ---

    #[test]
    fn mixed_segments_plain_and_regex() {
        let segments = [
            Segment::substr("abc"),   // plain
            Segment::prefix("pre"),   // plain
            Segment::suffix("*wild"), // wildcard => regex
            Segment::exact("ex?act"), // wildcard => regex
        ];
        let opts = SearchOptions {
            case_insensitive: false,
        };
        let matchers = build_segment_matchers(&segments, opts).unwrap();
        assert_eq!(matchers.len(), 4);
        assert!(matches!(
            matchers[0],
            SegmentMatcher::Concrete(SegmentMatcherConcrete::Plain { .. })
        ));
        assert!(matches!(
            matchers[1],
            SegmentMatcher::Concrete(SegmentMatcherConcrete::Plain { .. })
        ));
        assert!(matches!(
            matchers[2],
            SegmentMatcher::Concrete(SegmentMatcherConcrete::Regex { .. })
        ));
        assert!(matches!(
            matchers[3],
            SegmentMatcher::Concrete(SegmentMatcherConcrete::Regex { .. })
        ));
    }

    #[test]
    fn mixed_segments_all_regex_when_case_insensitive() {
        let segments = [
            Segment::substr("abc"),
            Segment::prefix("pre"),
            Segment::suffix("suf"),
            Segment::exact("exact"),
        ];
        let opts = SearchOptions {
            case_insensitive: true,
        };
        let matchers = build_segment_matchers(&segments, opts).unwrap();
        for m in matchers {
            assert!(matches!(
                m,
                SegmentMatcher::Concrete(SegmentMatcherConcrete::Regex { .. })
            ));
        }
    }

    // --- Wildcard escaping ensures metacharacters are literal ---

    #[test]
    fn wildcard_metacharacters_literal() {
        let segments = [Segment::exact("a+b*(c?)")];
        let opts = SearchOptions {
            case_insensitive: false,
        };
        let matchers = build_segment_matchers(&segments, opts).unwrap();
        match &matchers[0] {
            SegmentMatcher::Concrete(SegmentMatcherConcrete::Regex { regex }) => {
                // '?' is treated as wildcard -> '.'
                assert_eq!(regex.as_str(), "^a\\+b.*\\(c.\\)$");
                assert!(regex.is_match("a+bZZZ(c?)"));
                assert!(!regex.is_match("abZZZ(c?)"));
            }
            _ => panic!("Expected regex"),
        }
    }

    // --- Unicode handling inside regex (no case folding when insensitive=false) ---

    #[test]
    fn unicode_case_sensitive() {
        let segments = [Segment::substr("Café")];
        let opts = SearchOptions {
            case_insensitive: false,
        };
        let matchers = build_segment_matchers(&segments, opts).unwrap();
        match &matchers[0] {
            SegmentMatcher::Concrete(concrete @ SegmentMatcherConcrete::PlainNormalized { .. }) => {
                assert!(concrete.matches("Café"));
                assert!(concrete.matches("Cafe\u{0301}"));
                assert!(!concrete.matches("café"));
            }
            _ => panic!("Expected normalized plain matcher"),
        }
    }

    #[test]
    fn unicode_case_insensitive() {
        let segments = [Segment::exact("Café")];
        let opts = SearchOptions {
            case_insensitive: true,
        };
        let matchers = build_segment_matchers(&segments, opts).unwrap();
        match &matchers[0] {
            SegmentMatcher::Concrete(concrete @ SegmentMatcherConcrete::RegexNormalized { .. }) => {
                assert!(concrete.matches("café"));
                assert!(concrete.matches("cafe\u{0301}"));
            }
            _ => panic!("Expected normalized regex matcher"),
        }
    }

    // --- Ensure anchoring semantics for prefix/suffix/exact patterns ---

    #[test]
    fn anchoring_prefix_suffix_exact_patterns() {
        let segments = [
            Segment::prefix("pre"),
            Segment::suffix("suf"),
            Segment::exact("all"),
        ];
        let opts = SearchOptions {
            case_insensitive: true,
        };
        let matchers = build_segment_matchers(&segments, opts).unwrap();
        assert_eq!(matchers.len(), 3);
        match &matchers[0] {
            SegmentMatcher::Concrete(SegmentMatcherConcrete::Regex { regex }) => {
                assert!(regex.as_str().starts_with("^(?:"))
            }
            _ => panic!("regex expected"),
        }
        match &matchers[1] {
            SegmentMatcher::Concrete(SegmentMatcherConcrete::Regex { regex }) => {
                assert!(regex.as_str().ends_with(")$"))
            }
            _ => panic!("regex expected"),
        }
        match &matchers[2] {
            SegmentMatcher::Concrete(SegmentMatcherConcrete::Regex { regex }) => {
                assert!(regex.as_str().starts_with("^(?:"));
                assert!(regex.as_str().ends_with(")$"));
            }
            _ => panic!("regex expected"),
        }
    }

    // --- Large pattern capacity (sanity, does not panic) ---

    #[test]
    fn large_pattern_build() {
        let long = "a".repeat(10_000);
        let segments = [Segment::exact(&long)];
        let opts = SearchOptions {
            case_insensitive: true,
        };
        let matchers = build_segment_matchers(&segments, opts).unwrap();
        assert_eq!(matchers.len(), 1);
        match &matchers[0] {
            SegmentMatcher::Concrete(SegmentMatcherConcrete::Regex { regex }) => {
                assert!(regex.as_str().starts_with("^(?:"));
            }
            _ => panic!("Expected regex"),
        }
    }

    // --- Multiple wildcards in one segment ---

    #[test]
    fn multiple_wildcards_match() {
        let segments = [Segment::exact("a*b*c?d")];
        let opts = SearchOptions {
            case_insensitive: false,
        };
        let matchers = build_segment_matchers(&segments, opts).unwrap();
        match &matchers[0] {
            SegmentMatcher::Concrete(SegmentMatcherConcrete::Regex { regex }) => {
                assert!(regex.is_match("aZZbYYcXd"));
                assert!(!regex.is_match("abYcXdX"));
            }
            _ => panic!("Expected regex"),
        }
    }

    // --- Ensure plain Substr acts like contains ---

    #[test]
    fn substr_plain_contains_behavior() {
        let segments = [Segment::substr("mid")];
        let opts = SearchOptions {
            case_insensitive: false,
        };
        let matchers = build_segment_matchers(&segments, opts).unwrap();
        match &matchers[0] {
            SegmentMatcher::Concrete(SegmentMatcherConcrete::Plain { needle, .. }) => {
                assert_eq!(needle, "mid");
                assert!(
                    SegmentMatcherConcrete::Plain {
                        kind: SegmentKind::Substr,
                        needle: needle.clone()
                    }
                    .matches("xxmidxx")
                );
            }
            _ => panic!("Expected plain matcher"),
        }
    }

    fn expect_concrete<'a>(segment: &'a Segment<'a>) -> &'a SegmentConcrete<'a> {
        match segment {
            Segment::Concrete(concrete) => concrete,
            Segment::GlobStar => panic!("expected concrete segment"),
            Segment::Star => panic!("expected concrete segment"),
        }
    }
}
