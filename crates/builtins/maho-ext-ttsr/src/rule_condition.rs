pub struct CompiledCondition {
    pub regex: Option<regress::Regex>,
    pub flags: String,
    pub warning: Option<String>,
}
fn parse_inline_flags(condition: &str) -> Result<(String, &str), String> {
    let mut flags = String::new();
    let mut pattern = condition;
    if let Some(rest) = condition.strip_prefix("(?")
        && let Some(end) = rest.find(')')
    {
        let prefix = &rest[..end];
        if !prefix.is_empty() && prefix.bytes().all(|b| b.is_ascii_lowercase()) {
            if !prefix.bytes().all(|b| matches!(b, b'i' | b'm' | b's')) {
                return Err(format!(
                    "invalid condition \"{condition}\": unsupported inline flags"
                ));
            }
            for flag in prefix.chars() {
                if !flags.contains(flag) {
                    flags.push(flag);
                }
            }
            pattern = &rest[end + 1..];
        }
    }
    Ok((flags, pattern))
}
pub(crate) fn prefilter_pattern(condition: &str) -> Option<String> {
    let (flags, pattern) = parse_inline_flags(condition).ok()?;
    // JS multiline `^`/`$` also matches standalone `\r`, which Rust `regex` `(?m)` does not.
    if flags.contains('m') && (pattern.contains('^') || pattern.contains('$')) {
        return None;
    }
    if has_rust_regex_divergence(pattern) {
        return None;
    }
    if flags.is_empty() {
        Some(pattern.to_owned())
    } else {
        Some(format!("(?{flags}){pattern}"))
    }
}
fn has_rust_regex_divergence(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    let mut i = 0;
    let mut in_class = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            let Some(&next) = bytes.get(i + 1) else {
                return true;
            };
            if matches!(next, b'p' | b'P' | b'A' | b'z' | b'Z') {
                return true;
            }
            if matches!(next, b'u' | b'x') && bytes.get(i + 2) == Some(&b'{') {
                return true;
            }
            if in_class && next == b'b' {
                return true;
            }
            i += 2;
            continue;
        }
        if !in_class {
            if b == b'[' {
                // JS `[]` / `[^]` are empty/any classes; Rust `regex` treats leading `]` as literal.
                if bytes.get(i + 1) == Some(&b']')
                    || (bytes.get(i + 1) == Some(&b'^') && bytes.get(i + 2) == Some(&b']'))
                {
                    return true;
                }
                in_class = true;
            }
        } else {
            if b == b']' {
                in_class = false;
            } else if b == b'[' {
                // Rust `regex` treats unescaped `[` inside `[...]` as nested/POSIX class.
                return true;
            } else if matches!(b, b'&' | b'-' | b'~') && bytes.get(i + 1) == Some(&b) {
                // Rust `regex` treats `&&`, `--`, `~~` inside `[...]` as class set operators.
                return true;
            }
        }
        i += 1;
    }
    false
}
pub fn compile_rule_condition(condition: &str) -> CompiledCondition {
    let (flags, pattern) = match parse_inline_flags(condition) {
        Ok(parsed) => parsed,
        Err(warning) => {
            return CompiledCondition {
                regex: None,
                flags: String::new(),
                warning: Some(warning),
            };
        }
    };
    match regress::Regex::from_unicode(pattern.encode_utf16().map(u32::from), flags.as_str()) {
        Ok(regex) => CompiledCondition {
            regex: Some(regex),
            flags,
            warning: None,
        },
        Err(error) => CompiledCondition {
            regex: None,
            flags,
            warning: Some(format!(
                "invalid condition \"{condition}\": {}",
                javascript_regex_error(&error.to_string())
            )),
        },
    }
}
fn javascript_regex_error(error: &str) -> String {
    if error.contains("unclosed group")
        || error.contains("unterminated group")
        || error == "Unbalanced parenthesis"
    {
        return "Invalid regular expression: /(?:/: Unterminated group".into();
    }
    if error.contains("unclosed character class") {
        return "Invalid regular expression: /(?:/: Unterminated character class".into();
    }
    if error.contains("nothing to repeat") || error.contains("quantifier") {
        return "Invalid regular expression: /(?:/: Nothing to repeat".into();
    }
    error.into()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn leading_case_flag_is_translated() {
        let result = compile_rule_condition("(?i)pre.existing");
        assert_eq!(result.flags, "i");
        assert!(
            result
                .regex
                .unwrap()
                .find("These are Pre-existing failures")
                .is_some()
        );
    }
    #[test]
    fn unflagged_pattern_remains_case_sensitive() {
        let result = compile_rule_condition("pre.existing");
        let regex = result.regex.unwrap();
        assert!(regex.find("pre-existing").is_some());
        assert!(regex.find("PRE-EXISTING").is_none());
    }
    #[test]
    fn noncapturing_group_is_preserved() {
        let result = compile_rule_condition("foo(?:bar)");
        assert!(result.regex.unwrap().find("foobar").is_some());
    }
    #[test]
    fn combined_flags_enable_multiline_case_matching() {
        let result = compile_rule_condition("(?im)^fail");
        assert_eq!(result.flags, "im");
        assert!(result.regex.unwrap().find("ok\nFAIL here").is_some());
    }
    #[test]
    fn unsupported_inline_flags_are_rejected() {
        let result = compile_rule_condition("(?x)broken");
        assert!(result.regex.is_none());
        assert!(result.warning.is_some());
    }
    #[test]
    fn malformed_expression_is_rejected() {
        let result = compile_rule_condition("(unclosed");
        assert!(result.regex.is_none());
        assert!(result.warning.is_some());
    }
    #[test]
    fn malformed_group_diagnostic_uses_javascript_wording() {
        assert_eq!(
            compile_rule_condition("(unclosed").warning.as_deref(),
            Some(
                "invalid condition \"(unclosed\": Invalid regular expression: /(?:/: Unterminated group"
            )
        );
    }
    #[test]
    fn ecmascript_condition_matrix_matches_nonunicode_javascript() {
        for (pattern, text, expected) in [
            (r"^\w+$", "é", false),
            (r"^\d+$", "١", false),
            (r"^\s$", "\u{feff}", true),
            (r"^\s$", "\u{0085}", false),
            ("^.$", "😀", false),
            ("^..$", "😀", true),
            (r"^\q$", "q", true),
            (r"^(a|(b))\2$", "a", true),
            (r"(?<=a)b", "ab", true),
        ] {
            let regex = compile_rule_condition(pattern).regex.unwrap();
            let units = text.encode_utf16().collect::<Vec<_>>();
            assert_eq!(
                regex.find_from_ucs2(&units, 0).next().is_some(),
                expected,
                "{pattern} against {text}"
            );
        }
    }
}
