//! `/people [<name>] [--all] [--ask "<question>"]` (`docs/cleanroom/specs/memory-surface.md`
//! §3.9): the people records of the store, read from the working tree with HEAD as the fallback.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::{CommandScope, Reply, parse_args};
use crate::engine::MemoryStore;
use crate::facts_lane::TextModel;
use crate::people_store::{PeopleBook, book_from_files};
use crate::records::Person;

pub const GRAMMAR: &str = "/people [<name>] [--all] [--ask \"<question>\"]";
const PER_SECTION: usize = 25;
const CLOSEST: usize = 5;
const TRANSCRIPT_HITS: usize = 5;
/// The answer when there is nothing to answer from.
pub const ABSTENTION: &str = "Nothing is recorded about this person that answers that.";

const ASK_SYSTEM: &str = "You answer a question about one person using only the numbered evidence \
you are given. Cite the evidence numbers you rely on, like [2]. If the evidence does not settle the \
question, say so plainly instead of guessing.";

/// Every people file: the working tree first, HEAD for paths missing there.
pub(super) fn people_files(store: &MemoryStore) -> BTreeMap<String, String> {
    let mut files: BTreeMap<String, String> = store
        .working_files()
        .into_iter()
        .filter(|(path, _)| path.starts_with("people/"))
        .collect();
    if let Ok(committed) = store.committed_files() {
        for file in committed {
            if file.path.starts_with("people/")
                && let Some(content) = file.content
            {
                files.entry(file.path).or_insert(content);
            }
        }
    }
    files
}

fn linked_slug(rest: &str) -> Option<&str> {
    let end = rest.find(['/', ']', '|', '#']).unwrap_or(rest.len());
    Some(&rest[..end]).filter(|slug| !slug.is_empty())
}

/// Undirected links between people: `[[people/<slug>…]]` inside another person's files.
pub(super) fn edges(files: &BTreeMap<String, String>) -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    for (path, content) in files {
        let Some(owner) = path
            .strip_prefix("people/")
            .and_then(|rest| rest.split_once('/'))
            .map(|(slug, _)| slug)
        else {
            continue;
        };
        for (index, _) in content.match_indices("[[people/") {
            if let Some(target) = linked_slug(&content[index + "[[people/".len()..])
                && target != owner
            {
                let (a, b) = if owner < target {
                    (owner, target)
                } else {
                    (target, owner)
                };
                out.insert((a.to_owned(), b.to_owned()));
            }
        }
    }
    out
}

fn display_name(person: &Person) -> String {
    person
        .card
        .description
        .as_deref()
        .and_then(|description| description.split_once(" - "))
        .map(|(_, name)| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| person.slug.clone())
}

fn observation_count(person: &Person) -> usize {
    person
        .observations
        .sections
        .iter()
        .map(|section| section.entries.len())
        .sum()
}

fn last_observed(person: &Person) -> Option<String> {
    person
        .observations
        .sections
        .iter()
        .flat_map(|section| section.entries.iter())
        .map(|entry| entry.date.clone())
        .filter(|date| !date.is_empty())
        .max()
}

fn edit_distance(left: &str, right: &str) -> usize {
    let right: Vec<char> = right.chars().collect();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    for (i, lc) in left.chars().enumerate() {
        let mut current = vec![i + 1];
        for (j, rc) in right.iter().enumerate() {
            let cost = usize::from(lc != *rc);
            current.push(
                (previous[j] + cost)
                    .min(previous[j + 1] + 1)
                    .min(current[j] + 1),
            );
        }
        previous = current;
    }
    previous[right.len()]
}

fn resolve<'a>(book: &'a PeopleBook, name: &str) -> Option<&'a Person> {
    book.slugs()
        .into_iter()
        .find(|slug| slug.eq_ignore_ascii_case(name))
        .and_then(|slug| book.get(slug))
        .or_else(|| book.find_by_name(name))
        .or_else(|| {
            book.slugs()
                .into_iter()
                .filter_map(|slug| book.get(slug))
                .find(|person| display_name(person).to_lowercase() == name.to_lowercase())
        })
}

fn roster(book: &PeopleBook, links: &BTreeSet<(String, String)>) -> String {
    let mut lines = vec![format!("{} people:", book.len())];
    for slug in book.slugs() {
        let Some(person) = book.get(slug) else {
            continue;
        };
        let aliases = person.card.alias_list();
        lines.push(format!(
            "- {} ({slug}){} - {} observations, last {}",
            display_name(person),
            if aliases.is_empty() {
                String::new()
            } else {
                format!(", aliases: {}", aliases.join(", "))
            },
            observation_count(person),
            last_observed(person).unwrap_or_else(|| "never".to_owned())
        ));
    }
    if !links.is_empty() {
        lines.push("Links:".to_owned());
        lines.extend(links.iter().map(|(a, b)| format!("  {a} - {b}")));
    }
    lines.join("\n")
}

fn clip(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// The card's lines, capped by `people.max_entries` × `people.max_entry_chars`.
fn card_lines(person: &Person, max_entries: usize, max_chars: usize) -> Vec<String> {
    let card = &person.card;
    card.description
        .iter()
        .map(|description| format!("description: {description}"))
        .chain(
            card.body
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned),
        )
        .take(max_entries)
        .map(|line| clip(&line, max_chars))
        .collect()
}

fn person_card(
    person: &Person,
    links: &BTreeSet<(String, String)>,
    all: bool,
    max_entries: usize,
    max_chars: usize,
) -> String {
    let mut lines = vec![format!("{} ({})", display_name(person), person.slug)];
    let aliases = person.card.alias_list();
    if !aliases.is_empty() {
        lines.push(format!("aliases: {}", aliases.join(", ")));
    }
    lines.extend(card_lines(person, max_entries, max_chars));
    for section in &person.observations.sections {
        let mut entries: Vec<_> = section.entries.iter().collect();
        entries.sort_by(|left, right| right.date.cmp(&left.date));
        lines.push(String::new());
        lines.push(format!("## {} ({})", section.name, entries.len()));
        let shown = if all {
            entries.len()
        } else {
            entries.len().min(PER_SECTION)
        };
        for entry in &entries[..shown] {
            lines.push(format!("- [{}] {}", entry.date, entry.text));
        }
        if shown < entries.len() {
            lines.push(format!(
                "  ({} more; /people {} --all shows them)",
                entries.len() - shown,
                person.slug
            ));
        }
    }
    let own: Vec<String> = links
        .iter()
        .filter_map(|(a, b)| {
            if a == &person.slug {
                Some(b.clone())
            } else if b == &person.slug {
                Some(a.clone())
            } else {
                None
            }
        })
        .collect();
    if !own.is_empty() {
        lines.push(String::new());
        lines.push(format!("Linked with: {}", own.join(", ")));
    }
    lines.join("\n")
}

fn evidence(
    person: &Person,
    sessions_dir: Option<&Path>,
    max_entries: usize,
    max_chars: usize,
) -> Vec<String> {
    let mut items = card_lines(person, max_entries, max_chars);
    for section in &person.observations.sections {
        for entry in &section.entries {
            items.push(format!(
                "[{}] ({}) {}",
                entry.date, section.name, entry.text
            ));
        }
    }
    if let Some(dir) = sessions_dir.filter(|dir| dir.is_dir()) {
        let mut names = person.names();
        names.push(person.slug.clone());
        names.sort();
        names.dedup();
        let mut hits = Vec::new();
        let mut seen = BTreeSet::new();
        for name in names {
            for hit in super::search::search_sessions(dir, &name, false) {
                if seen.insert(hit.message_id.clone()) {
                    hits.push(hit);
                }
            }
        }
        hits.sort_by(|left, right| {
            right
                .score
                .partial_cmp(&left.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        for hit in hits.into_iter().take(TRANSCRIPT_HITS) {
            items.push(format!(
                "session {} at {}: {}",
                hit.conversation_id,
                hit.created_at,
                clip(
                    &crate::transcript_search::searchable_text(&hit.document),
                    max_chars
                )
            ));
        }
    }
    items
}

async fn ask(
    person: &Person,
    question: &str,
    sessions_dir: Option<&Path>,
    model: Option<&dyn TextModel>,
    max_entries: usize,
    max_chars: usize,
) -> Reply {
    let (about, dir) = (person.clone(), sessions_dir.map(Path::to_path_buf));
    let gathered =
        crate::engine::off_worker(move || evidence(&about, dir.as_deref(), max_entries, max_chars))
            .await;
    let items = match gathered {
        Ok(items) => items,
        Err(error) => return Reply::error(error),
    };
    if items.is_empty() {
        return Reply::info(ABSTENTION);
    }
    let Some(model) = model else {
        return Reply::error("No model is available to answer the question.");
    };
    let numbered: Vec<String> = items
        .iter()
        .enumerate()
        .map(|(index, item)| format!("[{}] {item}", index + 1))
        .collect();
    let user = format!(
        "Person: {} ({})\nQuestion: {question}\n\nEvidence:\n{}",
        display_name(person),
        person.slug,
        crate::redact::redact_secret_like_material(&numbered.join("\n"))
    );
    match model.complete(ASK_SYSTEM.to_owned(), user).await {
        Ok(answer) if !answer.trim().is_empty() => Reply::info(answer.trim().to_owned()),
        Ok(_) => Reply::info(ABSTENTION),
        Err(error) => Reply::error(format!("The model could not answer: {error}")),
    }
}

/// `/people` (§3.9).
pub async fn people(
    scope: &CommandScope,
    raw: &str,
    sessions_dir: Option<&Path>,
    model: Option<&dyn TextModel>,
) -> Reply {
    if !scope.config.flag("/people/enabled", false) {
        return Reply::error("People records are turned off; set memory.people.enabled to true.");
    }
    let args = match parse_args(raw, &["all"], &["ask"]) {
        Ok(args) => args,
        Err(error) => return Reply::usage(GRAMMAR, &error),
    };
    if args.positionals.len() > 1 {
        return Reply::usage(
            GRAMMAR,
            "Name one person at a time (quote a name with spaces).",
        );
    }
    let max_entries = usize::try_from(scope.config.number("/people/max_entries", 40)).unwrap_or(40);
    let max_chars =
        usize::try_from(scope.config.number("/people/max_entry_chars", 200)).unwrap_or(200);
    let files = people_files(&scope.store);
    let book = book_from_files(files.clone());
    let links = edges(&files);
    let Some(name) = args.positionals.first() else {
        if args.has("ask") || args.has("all") {
            return Reply::usage(GRAMMAR, "--ask and --all need a person's name.");
        }
        if book.is_empty() {
            return Reply::info("No people are recorded yet.");
        }
        return Reply::info(roster(&book, &links));
    };
    let Some(person) = resolve(&book, name) else {
        if book.is_empty() {
            return Reply::error(format!("No person '{name}': no people are recorded yet."));
        }
        let lower = name.to_lowercase();
        let mut slugs: Vec<&str> = book.slugs();
        slugs.sort_by_key(|slug| (edit_distance(&lower, &slug.to_lowercase()), *slug));
        slugs.truncate(CLOSEST);
        return Reply::error(format!(
            "No person '{name}'. Closest: {}.",
            slugs.join(", ")
        ));
    };
    if let Some(question) = args.value("ask") {
        if question.trim().is_empty() {
            return Reply::usage(GRAMMAR, "--ask needs a question.");
        }
        return ask(
            person,
            question,
            sessions_dir,
            model,
            max_entries,
            max_chars,
        )
        .await;
    }
    Reply::info(person_card(
        person,
        &links,
        args.has("all"),
        max_entries,
        max_chars,
    ))
}

#[cfg(test)]
mod tests {
    use super::super::testing::{block, scope};
    use super::*;
    use crate::facts_lane::ModelFuture;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingModel(AtomicUsize);

    impl TextModel for CountingModel {
        fn complete(&self, _system: String, _user: String) -> ModelFuture {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok("She uses fish [1].".to_owned()) })
        }
    }

    fn enabled() -> serde_json::Value {
        json!({"memory": {"people": {"enabled": true}}})
    }

    fn person(repo: &Path, slug: &str, card: &str, observations: &str) {
        let dir = repo.join("people").join(slug);
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("card.md"), card).expect("card");
        std::fs::write(dir.join("observations.md"), observations).expect("observations");
    }

    #[test]
    fn disabled_people_is_an_error() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), json!({}));
        let reply = block(people(&scope, "", None, None));
        assert_eq!(reply.level, super::super::Level::Error);
        assert!(reply.text.contains("memory.people.enabled"));
    }

    #[test]
    fn roster_lists_both_people_and_their_link() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), enabled());
        let repo = &scope.store.paths.repo;
        person(
            repo,
            "ada",
            "---\ndescription: Person - Ada\nkind: person\naliases: [\"countess\"]\n---\n",
            "---\ndescription: Observations - Ada\n---\n## Explicit\n\n- [2026-11-02] Works with [[people/bob]] on compilers.\n",
        );
        person(
            repo,
            "bob",
            "---\ndescription: Person - Bob\nkind: person\n---\n",
            "---\ndescription: Observations - Bob\n---\n## Explicit\n\n- [2026-10-01] Prefers tabs.\n",
        );
        let reply = block(people(&scope, "", None, None));
        assert!(
            reply.text.contains("Ada (ada), aliases: countess"),
            "{}",
            reply.text
        );
        assert!(reply.text.contains("Bob (bob)"));
        assert!(reply.text.contains("ada - bob"));
    }

    #[test]
    fn all_shows_every_observation() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), enabled());
        let mut observations =
            String::from("---\ndescription: Observations - Cy\n---\n## Explicit\n\n");
        for day in 1..=30 {
            observations.push_str(&format!("- [2026-11-{day:02}] Fact number {day}.\n"));
        }
        person(
            &scope.store.paths.repo,
            "cy",
            "---\ndescription: Person - Cy\nkind: person\n---\n",
            &observations,
        );
        let count = |text: &str| text.lines().filter(|line| line.starts_with("- [")).count();
        let short = block(people(&scope, "cy", None, None));
        assert_eq!(count(&short.text), 25);
        assert!(short.text.starts_with("Cy (cy)"));
        let all = block(people(&scope, "cy --all", None, None));
        assert_eq!(count(&all.text), 30);
    }

    #[test]
    fn ask_without_evidence_abstains_without_a_model_call() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), enabled());
        person(
            &scope.store.paths.repo,
            "dee",
            "---\nkind: person\n---\n",
            "",
        );
        let model = CountingModel(AtomicUsize::new(0));
        let reply = block(people(
            &scope,
            "dee --ask \"what shell\"",
            None,
            Some(&model),
        ));
        assert_eq!(reply.text, ABSTENTION);
        assert_eq!(model.0.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn ask_with_evidence_calls_the_model_once() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), enabled());
        person(
            &scope.store.paths.repo,
            "eve",
            "---\ndescription: Person - Eve\nkind: person\n---\n",
            "---\ndescription: Observations - Eve\n---\n## Explicit\n\n- [2026-11-02] Uses fish.\n",
        );
        let model = CountingModel(AtomicUsize::new(0));
        let reply = block(people(&scope, "Eve --ask shell", None, Some(&model)));
        assert_eq!(reply.text, "She uses fish [1].");
        assert_eq!(model.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_miss_names_the_closest_slugs() {
        let dir = tempfile::tempdir().expect("dir");
        let scope = scope(dir.path(), enabled());
        person(
            &scope.store.paths.repo,
            "frank",
            "---\nkind: person\n---\n",
            "",
        );
        let reply = block(people(&scope, "frnk", None, None));
        assert_eq!(reply.level, super::super::Level::Error);
        assert!(reply.text.contains("frank"));
    }
}
