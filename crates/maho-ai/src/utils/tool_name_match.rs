use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

pub fn fold_tool_name(name: &str) -> String {
    name.to_lowercase().replace(['-', '_'], "")
}

pub fn tool_name_forms(name: &str) -> Vec<&str> {
    let mut forms = vec![name];
    if name
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("mcp__"))
    {
        let rest = &name[5..];
        let bytes = rest.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] != b'_' {
                index += 1;
                continue;
            }
            let start = index;
            while index < bytes.len() && bytes[index] == b'_' {
                index += 1;
            }
            if index - start >= 2 && start > 0 && index < bytes.len() {
                forms.push(&rest[index..]);
            }
        }
        return forms;
    }
    if name
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("mcp_"))
    {
        let rest = &name[4..];
        if let Some((server, tool)) = rest.split_once('_')
            && !server.is_empty()
            && !tool.is_empty()
        {
            forms.push(tool);
        }
    }
    forms
}

fn insert_unique<'a>(map: &mut HashMap<String, Option<&'a str>>, key: String, name: &'a str) {
    map.entry(key)
        .and_modify(|slot| {
            if *slot != Some(name) {
                *slot = None;
            }
        })
        .or_insert(Some(name));
}

/// Some OpenAI-compatible gateways rewrite a tool name to `<prefix>_<sha256(name)[..12]>` on the
/// way out. The prefix is arbitrary and sometimes corrupted (`clnt_`, `clint_`, `clit_`), but the
/// digest is stable, so a model that echoes the rewritten name back can still be routed to the
/// tool it meant instead of failing as an unknown tool.
fn digest_suffix(requested: &str) -> Option<String> {
    let (_, suffix) = requested.rsplit_once('_')?;
    (suffix.len() == 12 && suffix.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| suffix.to_ascii_lowercase())
}

fn digest_prefix(name: &str) -> String {
    hex::encode(Sha256::digest(name.as_bytes()))[..12].to_owned()
}

/// Pre-indexed borrowed tool name matcher preserving exact `resolve_tool_name_match` specificity
/// and ambiguity semantics: O(1) exact-match fast path (`HashSet<&'a str>`) with lazy `OnceLock`
/// folded, subform, and 12-hex SHA-256 digest maps (`None` = ambiguous collision tombstone).
pub struct ToolNameMatcher<'a> {
    exact: HashSet<&'a str>,
    folded: OnceLock<HashMap<String, Option<&'a str>>>,
    subforms: OnceLock<HashMap<String, Option<&'a str>>>,
    digests: OnceLock<HashMap<String, Option<&'a str>>>,
}

impl<'a> ToolNameMatcher<'a> {
    pub fn new(available: impl IntoIterator<Item = &'a str>) -> Self {
        Self {
            exact: available.into_iter().collect(),
            folded: OnceLock::new(),
            subforms: OnceLock::new(),
            digests: OnceLock::new(),
        }
    }

    fn folded(&self) -> &HashMap<String, Option<&'a str>> {
        self.folded.get_or_init(|| {
            let mut map = HashMap::with_capacity(self.exact.len());
            for &name in &self.exact {
                insert_unique(&mut map, fold_tool_name(name), name);
            }
            map
        })
    }

    fn subforms(&self) -> &HashMap<String, Option<&'a str>> {
        self.subforms.get_or_init(|| {
            let mut map = HashMap::new();
            for &name in &self.exact {
                for form in tool_name_forms(name).into_iter().skip(1) {
                    insert_unique(&mut map, fold_tool_name(form), name);
                }
            }
            map
        })
    }

    fn digests(&self) -> &HashMap<String, Option<&'a str>> {
        self.digests.get_or_init(|| {
            let mut map = HashMap::with_capacity(self.exact.len());
            for &name in &self.exact {
                insert_unique(&mut map, digest_prefix(name), name);
            }
            map
        })
    }

    pub fn resolve(&self, requested: &str) -> Option<&'a str> {
        if let Some(&exact) = self.exact.get(requested) {
            return Some(exact);
        }
        for form in tool_name_forms(requested) {
            if let Some(&exact) = self.exact.get(form) {
                return Some(exact);
            }
            let key = fold_tool_name(form);
            if let Some(Some(name)) = self.folded().get(&key) {
                return Some(name);
            }
            if let Some(Some(name)) = self.subforms().get(&key) {
                return Some(name);
            }
        }
        let suffix = digest_suffix(requested)?;
        self.digests().get(&suffix).copied().flatten()
    }
}

pub fn resolve_tool_name_match(
    requested: &str,
    available: impl IntoIterator<Item = String>,
) -> Option<String> {
    let owned: Vec<String> = available.into_iter().collect();
    let matcher = ToolNameMatcher::new(owned.iter().map(String::as_str));
    matcher.resolve(requested).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::{ToolNameMatcher, resolve_tool_name_match};

    #[test]
    fn resolves_gateway_suffixes_and_registered_server_forms() {
        for (requested, available, expected) in [
            ("MCP__my_server__Memory", vec!["memory"], Some("memory")),
            (
                "mcp__my_srv__x__Tool",
                vec!["x__tool", "Tool"],
                Some("x__tool"),
            ),
            ("mcp__my_srv__x__Tool", vec!["tool"], Some("tool")),
            (
                "create_issue",
                vec!["mcp_github_create_issue"],
                Some("mcp_github_create_issue"),
            ),
            ("mcp__sandbox__run_bash", vec!["bash"], None),
            (
                "create_issue",
                vec!["mcp_a_create_issue", "mcp_b_create_issue"],
                None,
            ),
            ("mcp__a__READ", vec!["read", "Read"], None),
            (
                "mcp__a__READ",
                vec!["mcp__a__read", "READ"],
                Some("mcp__a__read"),
            ),
            ("Read", vec!["Read", "read"], Some("Read")),
            ("read", vec!["read", "read"], Some("read")),
            ("mcp__a___Read", vec!["read"], Some("read")),
            ("clnt_1bbd174404ef", vec!["eval"], Some("eval")),
            ("clit_1bbd174404ef", vec!["eval"], Some("eval")),
            ("clnt_1bbd174404ef", vec!["read"], None),
            ("clnt_1bbd174404e", vec!["eval"], None),
        ] {
            // Given: registered tools and a provider-emitted name.
            let matcher = ToolNameMatcher::new(available.iter().copied());
            let available_owned = available.into_iter().map(str::to_owned);
            // When: resolving the name through both the pre-indexed matcher and thin wrapper.
            let resolved_matcher = matcher.resolve(requested);
            let resolved_wrapper = resolve_tool_name_match(requested, available_owned);
            // Then: both agree and use the most specific unique match, never a guessed suffix.
            assert_eq!(resolved_matcher, expected, "{requested}");
            assert_eq!(resolved_wrapper.as_deref(), expected, "{requested}");
        }
    }

    #[test]
    fn matcher_handles_single_tool_duplicate_subform_and_collisions() {
        // A single tool whose multiple subforms fold to the same key ("b") is NOT ambiguous.
        let matcher = ToolNameMatcher::new(["mcp__a__-__b"]);
        assert_eq!(matcher.resolve("b"), Some("mcp__a__-__b"));
        assert_eq!(
            resolve_tool_name_match("b", vec!["mcp__a__-__b".to_owned()]).as_deref(),
            Some("mcp__a__-__b")
        );

        // Two distinct tools folding to the same key collide to a tombstone (`None`) unless
        // matched exactly.
        let matcher = ToolNameMatcher::new(["my_tool", "my-tool", "MYTOOL"]);
        assert_eq!(matcher.resolve("my_tool"), Some("my_tool"));
        assert_eq!(matcher.resolve("my-tool"), Some("my-tool"));
        assert_eq!(matcher.resolve("myTool"), None);

        // Ambiguous subform collision yields None while exact match still succeeds.
        let matcher = ToolNameMatcher::new(["mcp_a_search", "mcp_b_search", "mcp_c_other"]);
        assert_eq!(matcher.resolve("search"), None);
        assert_eq!(matcher.resolve("other"), Some("mcp_c_other"));
        assert_eq!(matcher.resolve("mcp_a_search"), Some("mcp_a_search"));
    }
}
