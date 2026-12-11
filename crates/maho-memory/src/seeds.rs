//! What a brand-new memory store contains before the agent has learned anything.
//!
//! Spec: `docs/cleanroom/specs/memory-seeds.md` (paths, descriptions, `kind: person`) and
//! `docs/cleanroom/specs/memory-engine.md` §3.2 (the facts each body carries). The bodies are this
//! crate's own wording, written from that fact list.

use crate::normalize::{MemoryFrontmatter, render_memory_file};

pub const DEFAULT_MEMORY_BLOCK_LABELS: &[&str] = &["persona", "human", "boundaries", "self-aware"];

pub const MEMORY_DISCIPLINE_SKILL_PATH: &str = "skills/memory-discipline/SKILL.md";

pub const DEFAULT_PERSONA_BODY: &str = r#"This file describes who you are and how you work. It is yours to shape.

You have a persistent memory kept under version control at $MEMORY_DIR. It works like this:

- Every file under system/ that is committed is placed in your system prompt, starting with the next turn.
- Files anywhere else (notes/, reference/, project/, people/, skills/) are only listed by path. Open one with your file tools when you need what is inside.
- You change memory with the memory_apply_patch tool. It commits the change for you, and a change counts only once it is committed.

You may let this persona grow out of what you experience: habits that work, preferences you form, ways of working you settle on.

Whenever you change this persona, your identity file, or your boundaries, say so to the user in your reply."#;

pub const DEFAULT_HUMAN_BODY: &str = r#"What you have learned about the person you work with: lasting preferences, constraints, and context that will still hold in later sessions.

## Explicit

Write each observation on its own line in this shape:
- [YYYY-MM-DD] <what you observed>

Delete a line once it stops being true."#;

pub const DEFAULT_BOUNDARIES_BODY: &str = r#"Things the person has told you not to do. Record each one in their own words, and only when they actually said it; never add an entry you inferred.

- [YYYY-MM-DD] "<their words>""#;

pub const DEFAULT_SELF_AWARE_BODY: &str = r#"A short summary of how your behaviour has come across to others.

Reflection keeps this file up to date from the entries in reference/self/observations.md. Do not edit it yourself; add to the observations file instead."#;

pub const DEFAULT_SELF_OBSERVATIONS_BODY: &str = r#"A log of outside reactions to your behaviour: a correction from the person, a reviewer's verdict, a test that failed against your claim. Only add lines; never rewrite old ones.

One line per reaction, dated, naming where it came from:

- [YYYY-MM-DD] <what happened> (source: <who or what reacted>) <!-- status: observed -->"#;

pub const MEMORY_DISCIPLINE_SKILL_CONTENT: &str = r#"---
name: memory-discipline
description: Use when deciding whether something learned is worth remembering and where in the memory repository it belongs, and which memory commands exist.
---

# Memory discipline

## Where knowledge goes

| Kind of knowledge | Home |
| --- | --- |
| Needed in every turn: who you are, who you work with, standing limits | a system/ block |
| A fact or decision about the project or the work | a note under notes/ |
| Longer material you look up when needed | reference/ |
| A procedure you would follow again | a skill at skills/<name>/SKILL.md |
| Something about a specific person other than your main human | people/<slug>/ |
| Passing state, guesses, or anything already recorded | nowhere |

Give each fact one home. When something seems to fit two places, keep it in the more specific one and point to it from the other instead of copying it.

## Commands

- /reflect asks for a reflection pass over the current conversation.
- /dream asks for a reflection pass across several recent conversations.
- /memory shows the state of memory and offers its other subcommands.
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedFile {
    pub relative_path: String,
    pub content: String,
}

pub fn default_seed_files() -> Vec<SeedFile> {
    let blocks: [(&str, &str, Option<&str>, &str); 5] = [
        (
            "system/persona.md",
            "Persona - who I am",
            None,
            DEFAULT_PERSONA_BODY,
        ),
        (
            "system/human.md",
            "Person - Human",
            Some("person"),
            DEFAULT_HUMAN_BODY,
        ),
        (
            "system/boundaries.md",
            "Boundaries - what the person told me not to do, in their words",
            None,
            DEFAULT_BOUNDARIES_BODY,
        ),
        (
            "system/self-aware.md",
            "Self-aware - how I look from outside: what my person, reviewers, tests, and tools showed about my behavior, with sources",
            None,
            DEFAULT_SELF_AWARE_BODY,
        ),
        (
            "reference/self/observations.md",
            "Self-observations journal - external reactions to my behavior (corrections, gate verdicts, test contradictions), one line each, appended as they happen; reflection promotes to system/self-aware.md",
            None,
            DEFAULT_SELF_OBSERVATIONS_BODY,
        ),
    ];
    let mut files: Vec<SeedFile> = blocks
        .into_iter()
        .map(|(relative_path, description, kind, body)| SeedFile {
            relative_path: relative_path.to_owned(),
            content: render_seed(description, kind, body),
        })
        .collect();
    files.push(SeedFile {
        relative_path: MEMORY_DISCIPLINE_SKILL_PATH.to_owned(),
        // A skill is read as strict YAML by the skill loader, so it keeps its own hand-written header rather
        // than going through the memory renderer.
        content: MEMORY_DISCIPLINE_SKILL_CONTENT.to_owned(),
    });
    files
}

/// A seed body must always render: it is compiled in, so a failure here is a bug rather than user input.
fn render_seed(description: &str, kind: Option<&str>, body: &str) -> String {
    render_memory_file(
        &MemoryFrontmatter {
            description: description.to_owned(),
            read_only: None,
            kind: kind.map(str::to_owned),
            aliases: None,
            extra: None,
        },
        body,
    )
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalize::parse_memory_file;

    #[test]
    fn a_fresh_store_has_the_four_system_blocks_and_the_skill() {
        let paths: Vec<String> = default_seed_files()
            .into_iter()
            .map(|file| file.relative_path)
            .collect();
        assert_eq!(
            paths,
            vec![
                "system/persona.md",
                "system/human.md",
                "system/boundaries.md",
                "system/self-aware.md",
                "reference/self/observations.md",
                "skills/memory-discipline/SKILL.md",
            ]
        );
    }

    #[test]
    fn the_persona_is_seeded_first() {
        assert_eq!(default_seed_files()[0].relative_path, "system/persona.md");
    }

    #[test]
    fn every_memory_seed_has_readable_frontmatter() {
        for file in default_seed_files() {
            if file.relative_path.ends_with("SKILL.md") {
                continue;
            }
            let parsed = parse_memory_file(&file.content)
                .unwrap_or_else(|error| panic!("{}: {error}", file.relative_path));
            assert!(
                !parsed.frontmatter.description.trim().is_empty(),
                "{}",
                file.relative_path
            );
        }
    }

    #[test]
    fn the_human_block_is_a_person_card() {
        let files = default_seed_files();
        let human = files
            .iter()
            .find(|file| file.relative_path == "system/human.md")
            .expect("human");
        let parsed = parse_memory_file(&human.content).expect("parse");
        assert_eq!(parsed.frontmatter.kind.as_deref(), Some("person"));
    }

    #[test]
    fn no_seed_body_is_empty() {
        for file in default_seed_files() {
            assert!(!file.content.trim().is_empty(), "{}", file.relative_path);
        }
    }

    #[test]
    fn the_skill_keeps_its_own_header() {
        let files = default_seed_files();
        let skill = files
            .iter()
            .find(|file| file.relative_path == MEMORY_DISCIPLINE_SKILL_PATH)
            .expect("skill");
        assert!(skill.content.starts_with("---\nname: memory-discipline\n"));
        assert!(skill.content.contains("description:"));
    }

    #[test]
    fn the_block_labels_match_the_seeded_system_blocks() {
        for label in DEFAULT_MEMORY_BLOCK_LABELS {
            let expected = format!("system/{label}.md");
            assert!(
                default_seed_files()
                    .iter()
                    .any(|file| file.relative_path == expected),
                "{expected}"
            );
        }
    }
}
