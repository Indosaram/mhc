//! Completion for the bare `/name` skill alias (`docs/cleanroom/specs/profile-config-onboarding.md`
//! §7). The input handler already expands `/name` to `/skill:name`; this wrapper makes the popup
//! offer `name` next to its `skill:name` row, so the alias is discoverable while typing.

use maho_ext_api::{Skill, SlashCommandInfo};
use maho_tui::autocomplete::{
    ApplyCompletionResult, AutocompleteItem, AutocompleteProvider, AutocompleteSignal,
    AutocompleteSuggestions, MentionRange, SuggestionRequest,
};
use std::sync::{Arc, mpsc};

/// A skill the bare alias would expand, with the description of its `skill:` catalog entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BareSkill {
    pub name: String,
    pub description: Option<String>,
}

/// The skills a bare `/name` may complete to: loaded, not disabled, and not owned by another
/// command (the same decision the input handler makes).
pub fn bare_candidates(
    skills: &[Skill],
    disabled: &[String],
    commands: &[SlashCommandInfo],
) -> Vec<BareSkill> {
    let mut out: Vec<BareSkill> = Vec::new();
    for skill in skills {
        let owned = commands
            .iter()
            .any(|command| !command.name.starts_with("skill:") && command.name == skill.name);
        if owned
            || disabled.contains(&skill.name)
            || out.iter().any(|known| known.name == skill.name)
        {
            continue;
        }
        let entry = format!("skill:{}", skill.name);
        out.push(BareSkill {
            name: skill.name.clone(),
            description: commands
                .iter()
                .find(|command| command.name == entry)
                .and_then(|command| command.description.clone()),
        });
    }
    out
}

/// The typed name when the text before the cursor is exactly `/` plus `[a-z0-9-]+` on the first
/// line and completion was not forced.
fn typed_name(
    lines: &[String],
    cursor_line: usize,
    cursor_col: usize,
    force: bool,
) -> Option<String> {
    if force || cursor_line != 0 {
        return None;
    }
    let before = lines.first()?.get(..cursor_col)?;
    let name = before.strip_prefix('/')?;
    let valid = !name.is_empty()
        && name.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        });
    valid.then(|| name.to_owned())
}

/// Adds a bare item for every candidate starting with `typed`, each directly before its own
/// `skill:name` row (after all items when that row is not on the page).
pub fn add_bare_items(
    inner: Option<AutocompleteSuggestions>,
    typed: &str,
    candidates: &[BareSkill],
) -> Option<AutocompleteSuggestions> {
    let matching: Vec<&BareSkill> = candidates
        .iter()
        .filter(|candidate| candidate.name.starts_with(typed))
        .collect();
    let present = |page: &Option<AutocompleteSuggestions>, value: &str| {
        page.as_ref()
            .is_some_and(|page| page.items.iter().any(|item| item.value == value))
    };
    let matching: Vec<&BareSkill> = matching
        .into_iter()
        .filter(|candidate| !present(&inner, &candidate.name))
        .collect();
    if matching.is_empty() {
        return inner;
    }
    let page = inner.unwrap_or_else(|| AutocompleteSuggestions {
        items: Vec::new(),
        prefix: format!("/{typed}"),
    });
    let mut placed = vec![false; matching.len()];
    let mut items = Vec::with_capacity(page.items.len() + matching.len());
    for item in page.items {
        if let Some(name) = item.value.strip_prefix("skill:")
            && let Some(index) = matching.iter().position(|candidate| candidate.name == name)
            && !placed[index]
        {
            placed[index] = true;
            items.push(bare_item(matching[index], item.description.clone()));
        }
        items.push(item);
    }
    for (index, candidate) in matching.iter().enumerate() {
        if !placed[index] {
            items.push(bare_item(candidate, None));
        }
    }
    Some(AutocompleteSuggestions {
        items,
        prefix: page.prefix,
    })
}

fn bare_item(candidate: &BareSkill, row_description: Option<String>) -> AutocompleteItem {
    AutocompleteItem {
        value: candidate.name.clone(),
        label: candidate.name.clone(),
        description: row_description.or_else(|| candidate.description.clone()),
    }
}

/// Wraps the editor's provider; everything but a bare `/name` request is delegated unchanged.
pub struct BareSkillCompletion {
    inner: Box<dyn AutocompleteProvider>,
    candidates: Arc<Vec<BareSkill>>,
}

impl BareSkillCompletion {
    pub fn new(inner: Box<dyn AutocompleteProvider>, candidates: Arc<Vec<BareSkill>>) -> Self {
        Self { inner, candidates }
    }
}

impl AutocompleteProvider for BareSkillCompletion {
    fn trigger_characters(&self) -> Vec<String> {
        self.inner.trigger_characters()
    }

    fn get_suggestions(
        &mut self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        force: bool,
    ) -> Option<AutocompleteSuggestions> {
        let inner = self
            .inner
            .get_suggestions(lines, cursor_line, cursor_col, force);
        match typed_name(lines, cursor_line, cursor_col, force) {
            Some(typed) => add_bare_items(inner, &typed, &self.candidates),
            None => inner,
        }
    }

    fn request_suggestions(
        &mut self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        force: bool,
        signal: &AutocompleteSignal,
    ) -> SuggestionRequest {
        let request = self
            .inner
            .request_suggestions(lines, cursor_line, cursor_col, force, signal);
        let Some(typed) = typed_name(lines, cursor_line, cursor_col, force) else {
            return request;
        };
        match request {
            SuggestionRequest::Ready(inner) => {
                SuggestionRequest::Ready(add_bare_items(inner, &typed, &self.candidates))
            }
            SuggestionRequest::Pending(receiver) => {
                let candidates = Arc::clone(&self.candidates);
                let (sender, augmented) = mpsc::channel();
                std::thread::spawn(move || {
                    if let Ok(inner) = receiver.recv() {
                        // The editor may have dropped the request; nothing waits for it then.
                        let _ = sender.send(add_bare_items(inner, &typed, &candidates));
                    }
                });
                SuggestionRequest::Pending(augmented)
            }
        }
    }

    fn apply_completion(
        &self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        item: &AutocompleteItem,
        prefix: &str,
    ) -> ApplyCompletionResult {
        self.inner
            .apply_completion(lines, cursor_line, cursor_col, item, prefix)
    }

    fn should_trigger_file_completion(
        &self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
    ) -> bool {
        self.inner
            .should_trigger_file_completion(lines, cursor_line, cursor_col)
    }

    fn get_mention_ranges(&self, line: &str) -> Vec<MentionRange> {
        self.inner.get_mention_ranges(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ext_api::SourceInfo;

    fn skill(name: &str) -> Skill {
        Skill {
            name: name.into(),
            description: format!("does {name}"),
            file_path: format!("/opt/skills/{name}/SKILL.md"),
            base_dir: format!("/opt/skills/{name}"),
            source_info: SourceInfo::default(),
            disable_model_invocation: false,
            provenance: None,
            allowed_set: None,
        }
    }

    fn command(name: &str, description: Option<&str>) -> SlashCommandInfo {
        SlashCommandInfo {
            name: name.into(),
            description: description.map(str::to_owned),
            argument_hint: None,
            source_info: None,
        }
    }

    fn item(value: &str, description: Option<&str>) -> AutocompleteItem {
        AutocompleteItem {
            value: value.into(),
            label: value.into(),
            description: description.map(str::to_owned),
        }
    }

    struct Fixed(Option<AutocompleteSuggestions>);

    impl AutocompleteProvider for Fixed {
        fn get_suggestions(
            &mut self,
            _lines: &[String],
            _cursor_line: usize,
            _cursor_col: usize,
            _force: bool,
        ) -> Option<AutocompleteSuggestions> {
            self.0.clone()
        }

        fn apply_completion(
            &self,
            lines: &[String],
            cursor_line: usize,
            cursor_col: usize,
            _item: &AutocompleteItem,
            _prefix: &str,
        ) -> ApplyCompletionResult {
            ApplyCompletionResult {
                lines: lines.to_vec(),
                cursor_line,
                cursor_col,
            }
        }
    }

    fn release_page() -> AutocompleteSuggestions {
        AutocompleteSuggestions {
            items: vec![
                item("skill:release-check", Some("checks a release")),
                item("skill:release-notes", Some("writes notes")),
            ],
            prefix: "/rel".into(),
        }
    }

    fn release_candidates() -> Vec<BareSkill> {
        bare_candidates(
            &[skill("release-notes"), skill("release-check")],
            &[],
            &[
                command("skill:release-notes", Some("catalog notes")),
                command("skill:release-check", Some("catalog check")),
            ],
        )
    }

    fn values(page: &AutocompleteSuggestions) -> Vec<&str> {
        page.items.iter().map(|item| item.value.as_str()).collect()
    }

    fn wrapped(
        inner: Option<AutocompleteSuggestions>,
        candidates: Vec<BareSkill>,
    ) -> BareSkillCompletion {
        BareSkillCompletion::new(Box::new(Fixed(inner)), Arc::new(candidates))
    }

    fn lines(text: &str) -> Vec<String> {
        text.split('\n').map(str::to_owned).collect()
    }

    #[test]
    fn given_typed_rel_when_suggesting_then_each_bare_item_precedes_its_skill_row() {
        let mut provider = wrapped(Some(release_page()), release_candidates());
        let page = provider
            .get_suggestions(&lines("/rel"), 0, 4, false)
            .expect("page");
        assert_eq!(
            values(&page),
            vec![
                "release-check",
                "skill:release-check",
                "release-notes",
                "skill:release-notes"
            ]
        );
        assert_eq!(page.prefix, "/rel");
    }

    #[test]
    fn given_name_owned_by_a_command_when_listing_candidates_then_it_is_left_out() {
        let candidates = bare_candidates(
            &[skill("init-deep"), skill("release-notes")],
            &[],
            &[
                command("init-deep", Some("builtin")),
                command("skill:init-deep", None),
            ],
        );
        let names: Vec<&str> = candidates.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["release-notes"]);
    }

    #[test]
    fn given_disabled_skill_when_listing_candidates_then_it_is_left_out() {
        let candidates = bare_candidates(
            &[skill("release-notes"), skill("release-check")],
            &["release-check".to_owned()],
            &[],
        );
        let names: Vec<&str> = candidates.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["release-notes"]);
    }

    #[test]
    fn given_other_contexts_when_suggesting_then_inner_result_is_unchanged() {
        let inner = Some(release_page());
        let cases: [(&str, usize, usize, bool); 4] = [
            ("x\n/rel", 1, 4, false),
            ("/rel", 0, 4, true),
            ("/rel x", 0, 6, false),
            ("/REL", 0, 4, false),
        ];
        for (text, line, col, force) in cases {
            let mut provider = wrapped(inner.clone(), release_candidates());
            assert_eq!(
                provider.get_suggestions(&lines(text), line, col, force),
                inner,
                "{text:?}"
            );
        }
    }

    #[test]
    fn given_prefix_matching_no_skill_when_suggesting_then_inner_result_is_unchanged() {
        let inner = Some(release_page());
        let mut provider = wrapped(inner.clone(), release_candidates());
        assert_eq!(provider.get_suggestions(&lines("/zz"), 0, 3, false), inner);
    }

    #[test]
    fn given_no_inner_page_when_a_skill_matches_then_a_page_with_typed_prefix_is_built() {
        let mut provider = wrapped(None, release_candidates());
        let page = provider
            .get_suggestions(&lines("/rel"), 0, 4, false)
            .expect("page");
        assert_eq!(page.prefix, "/rel");
        assert_eq!(values(&page), vec!["release-notes", "release-check"]);
        assert_eq!(page.items[0].description.as_deref(), Some("catalog notes"));
    }

    #[test]
    fn given_skill_row_on_page_when_suggesting_then_its_description_is_copied() {
        let mut provider = wrapped(Some(release_page()), release_candidates());
        let page = provider
            .get_suggestions(&lines("/rel"), 0, 4, false)
            .expect("page");
        assert_eq!(
            page.items[0].description.as_deref(),
            Some("checks a release")
        );
        assert_eq!(page.items[2].description.as_deref(), Some("writes notes"));
    }

    #[test]
    fn given_pending_inner_request_when_resolved_then_bare_items_are_added() {
        struct Later;
        impl AutocompleteProvider for Later {
            fn get_suggestions(
                &mut self,
                _lines: &[String],
                _cursor_line: usize,
                _cursor_col: usize,
                _force: bool,
            ) -> Option<AutocompleteSuggestions> {
                None
            }
            fn request_suggestions(
                &mut self,
                _lines: &[String],
                _cursor_line: usize,
                _cursor_col: usize,
                _force: bool,
                _signal: &AutocompleteSignal,
            ) -> SuggestionRequest {
                let (sender, receiver) = mpsc::channel();
                sender.send(Some(release_page())).expect("send");
                SuggestionRequest::Pending(receiver)
            }
            fn apply_completion(
                &self,
                lines: &[String],
                cursor_line: usize,
                cursor_col: usize,
                _item: &AutocompleteItem,
                _prefix: &str,
            ) -> ApplyCompletionResult {
                ApplyCompletionResult {
                    lines: lines.to_vec(),
                    cursor_line,
                    cursor_col,
                }
            }
        }
        let mut provider =
            BareSkillCompletion::new(Box::new(Later), Arc::new(release_candidates()));
        let SuggestionRequest::Pending(receiver) =
            provider.request_suggestions(&lines("/rel"), 0, 4, false, &AutocompleteSignal::new())
        else {
            panic!("expected a pending request");
        };
        let page = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("resolved")
            .expect("page");
        assert_eq!(values(&page).len(), 4);
    }
}
