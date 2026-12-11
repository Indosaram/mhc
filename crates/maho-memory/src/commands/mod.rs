//! The memory slash commands of `docs/cleanroom/specs/memory-surface.md` §3: `/remember`, `/init`,
//! `/recompile`, `/memfs`, `/memory-repository`, `/sleeptime`, `/search`, `/people`, `/facts` and
//! `/palace`. `/memory` itself, with its `doctor`, is [`crate::memory_command`].
//!
//! Every command is a function over a [`CommandScope`] (the session's store and config) and a
//! [`CommandHost`] (the dialogs and turn control of the session), returning a [`Reply`] that the
//! extension shows with `ctx.ui.notify`. Keeping the session behind a trait lets the tests drive the
//! commands without a running agent.
pub mod facts;
pub mod palace;
pub mod people;
pub mod search;
pub mod sleeptime;
pub mod store;

use std::collections::BTreeMap;
use std::path::PathBuf;

use maho_ext_api::{NotificationType, UiFuture};

use crate::engine::{EngineConfig, MemoryStore};

/// How a command's output is shown (§0.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Info,
    Warning,
    Error,
}

impl Level {
    pub fn notification(self) -> NotificationType {
        match self {
            Self::Info => NotificationType::Info,
            Self::Warning => NotificationType::Warning,
            Self::Error => NotificationType::Error,
        }
    }
}

/// What a command shows when it finishes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    pub text: String,
    pub level: Level,
}

impl Reply {
    pub fn info(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            level: Level::Info,
        }
    }

    pub fn warning(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            level: Level::Warning,
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            level: Level::Error,
        }
    }

    /// A usage error naming the accepted grammar.
    pub fn usage(grammar: &str, problem: &str) -> Self {
        Self::error(format!("{problem}\nUsage: {grammar}"))
    }
}

/// The store a command works on: the session's bound identity (§0.2).
#[derive(Clone, Debug)]
pub struct CommandScope {
    pub store: MemoryStore,
    pub config: EngineConfig,
    /// The current session id.
    pub session: String,
    /// The root of every identity (`<memory root>`).
    pub memory_root: PathBuf,
}

/// The parts of a session a command may use.
pub trait CommandHost: Send + Sync {
    /// Whether dialogs can be shown.
    fn has_ui(&self) -> bool;
    fn confirm<'a>(&'a self, title: &'a str, message: &'a str) -> UiFuture<'a, bool>;
    fn select<'a>(&'a self, title: &'a str, options: &'a [String]) -> UiFuture<'a, Option<String>>;
    fn wait_for_idle(&self) -> UiFuture<'_, ()>;
    /// Send one user message, which starts a turn.
    fn send_user_message(&self, text: String) -> Result<(), String>;
    /// Whether the session may not change memory (`memory_write=deny`, §0.4): every mutating path
    /// asks this before it writes and answers with [`denied`].
    fn write_denied(&self) -> bool;
}

/// The refusal a recall-only session gets for `action`.
pub fn denied(action: &str) -> Reply {
    Reply::error(crate::write_guard::refusal_text(action))
}

/// Arguments split into positionals and flags (§0.3).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Args {
    pub positionals: Vec<String>,
    flags: BTreeMap<String, Option<String>>,
}

impl Args {
    /// Whether a boolean flag (or a value flag) was given.
    pub fn has(&self, name: &str) -> bool {
        self.flags.contains_key(name)
    }

    /// The value of a value flag.
    pub fn value(&self, name: &str) -> Option<&str> {
        self.flags.get(name).and_then(Option::as_deref)
    }
}

/// Split `raw` into words; single or double quotes keep spaces inside one word.
pub fn split_words(raw: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    for ch in raw.chars() {
        match quote {
            Some(open) if ch == open => quote = None,
            Some(_) => current.push(ch),
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
                in_word = true;
            }
            None if ch.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            None => {
                current.push(ch);
                in_word = true;
            }
        }
    }
    if quote.is_some() {
        return Err("a quoted value is not closed".to_owned());
    }
    if in_word {
        words.push(current);
    }
    Ok(words)
}

/// Parse `raw` with the given boolean and value flags (names without `--`).
///
/// Unknown flags are errors; `--` ends flag parsing.
pub fn parse_args(raw: &str, booleans: &[&str], valued: &[&str]) -> Result<Args, String> {
    let words = split_words(raw)?;
    let mut args = Args::default();
    let mut iter = words.into_iter();
    while let Some(word) = iter.next() {
        if word == "--" {
            args.positionals.extend(iter.by_ref());
            break;
        }
        let Some(flag) = word.strip_prefix("--").filter(|flag| !flag.is_empty()) else {
            args.positionals.push(word);
            continue;
        };
        let (name, inline) = match flag.split_once('=') {
            Some((name, value)) => (name.to_owned(), Some(value.to_owned())),
            None => (flag.to_owned(), None),
        };
        if booleans.contains(&name.as_str()) {
            if inline.is_some() {
                return Err(format!("--{name} takes no value"));
            }
            args.flags.insert(name, None);
        } else if valued.contains(&name.as_str()) {
            let value = match inline {
                Some(value) => value,
                None => iter
                    .next()
                    .ok_or_else(|| format!("--{name} needs a value"))?,
            };
            args.flags.insert(name, Some(value));
        } else {
            return Err(format!("unknown flag --{name}"));
        }
    }
    Ok(args)
}

/// The first 7 characters of a commit id.
pub fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}

/// Copy a directory tree. Symlinks are copied as links and never followed, so a link loop or a
/// link to a large directory outside the tree cannot make a backup recurse without end or copy
/// unrelated data.
pub fn copy_tree(from: &std::path::Path, to: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|error| format!("{}: {error}", to.display()))?;
    let entries =
        std::fs::read_dir(from).map_err(|error| format!("{}: {error}", from.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        let source = entry.path();
        let target = to.join(entry.file_name());
        let kind = entry
            .file_type()
            .map_err(|error| format!("{}: {error}", source.display()))?;
        if kind.is_symlink() {
            copy_link(&source, &target)?;
        } else if kind.is_dir() {
            copy_tree(&source, &target)?;
        } else if kind.is_file() {
            std::fs::copy(&source, &target)
                .map_err(|error| format!("{}: {error}", source.display()))?;
        }
    }
    Ok(())
}

/// Recreate the symlink `source` at `target` with the same link text.
fn copy_link(source: &std::path::Path, target: &std::path::Path) -> Result<(), String> {
    let link =
        std::fs::read_link(source).map_err(|error| format!("{}: {error}", source.display()))?;
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(&link, target);
    #[cfg(windows)]
    let made = if source.is_dir() {
        std::os::windows::fs::symlink_dir(&link, target)
    } else {
        std::os::windows::fs::symlink_file(&link, target)
    };
    #[cfg(not(any(unix, windows)))]
    let made: std::io::Result<()> = Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "symlinks are not supported here",
    ));
    made.map_err(|error| format!("{}: {error}", target.display()))
}

#[cfg(test)]
pub(crate) mod testing {
    //! A scripted [`CommandHost`] and a seeded store for the command tests.
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    pub struct FakeHost {
        pub ui: bool,
        pub confirm_answer: bool,
        pub select_answer: Option<String>,
        pub denied: bool,
        pub sent: Mutex<Vec<String>>,
        pub idle_waits: Mutex<usize>,
    }

    impl CommandHost for FakeHost {
        fn has_ui(&self) -> bool {
            self.ui
        }
        fn confirm<'a>(&'a self, _title: &'a str, _message: &'a str) -> UiFuture<'a, bool> {
            let answer = self.confirm_answer;
            Box::pin(async move { answer })
        }
        fn select<'a>(
            &'a self,
            _title: &'a str,
            _options: &'a [String],
        ) -> UiFuture<'a, Option<String>> {
            let answer = self.select_answer.clone();
            Box::pin(async move { answer })
        }
        fn wait_for_idle(&self) -> UiFuture<'_, ()> {
            *self
                .idle_waits
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
            Box::pin(async {})
        }
        fn send_user_message(&self, text: String) -> Result<(), String> {
            self.sent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(text);
            Ok(())
        }
        fn write_denied(&self) -> bool {
            self.denied
        }
    }

    impl FakeHost {
        pub fn sent(&self) -> Vec<String> {
            self.sent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    /// A freshly seeded store under `dir` for identity `proj-12345678`.
    pub fn scope(dir: &std::path::Path, view: serde_json::Value) -> CommandScope {
        let store = MemoryStore::new(dir, "proj-12345678");
        store.open().expect("open store");
        CommandScope {
            config: EngineConfig::for_identity(&view, &store.identity),
            store,
            session: "session-1".to_owned(),
            memory_root: dir.to_path_buf(),
        }
    }

    /// Run a future to completion on a current-thread runtime.
    pub fn block<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(future)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_values_flags_and_double_dash() {
        let args = parse_args(
            "alice --ask \"what does she use\" --all -- --not-a-flag",
            &["all"],
            &["ask"],
        )
        .expect("parse");
        assert_eq!(args.positionals, vec!["alice", "--not-a-flag"]);
        assert_eq!(args.value("ask"), Some("what does she use"));
        assert!(args.has("all"));
    }

    #[test]
    fn equals_form_and_unknown_flags() {
        let args = parse_args("--conversation=a1 retry", &[], &["conversation"]).expect("parse");
        assert_eq!(args.value("conversation"), Some("a1"));
        assert_eq!(args.positionals, vec!["retry"]);
        assert!(parse_args("--bogus", &[], &[]).is_err());
        assert!(parse_args("--ask", &[], &["ask"]).is_err());
        assert!(parse_args("'open", &[], &[]).is_err());
        assert!(parse_args("--all=1", &["all"], &[]).is_err());
    }

    /// Given a store tree with a directory link back to itself and a link outside the tree, when
    /// it is copied, then the copy finishes and both links are copied as links.
    #[cfg(unix)]
    #[test]
    fn copy_tree_keeps_symlinks_as_links_and_survives_a_loop() {
        let dir = tempfile::tempdir().expect("dir");
        let from = dir.path().join("repo");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(from.join("notes")).expect("notes");
        std::fs::create_dir_all(&outside).expect("outside");
        std::fs::write(outside.join("big.bin"), "not memory").expect("outside file");
        std::fs::write(from.join("notes/a.md"), "a").expect("note");
        std::os::unix::fs::symlink(".", from.join("notes/loop")).expect("loop");
        std::os::unix::fs::symlink(&outside, from.join("home")).expect("home");
        let to = dir.path().join("copy");
        copy_tree(&from, &to).expect("copy");
        assert_eq!(
            std::fs::read_to_string(to.join("notes/a.md")).expect("a"),
            "a"
        );
        let looped = std::fs::symlink_metadata(to.join("notes/loop")).expect("loop");
        assert!(looped.file_type().is_symlink());
        assert_eq!(
            std::fs::read_link(to.join("notes/loop")).expect("link"),
            std::path::Path::new(".")
        );
        let home = std::fs::symlink_metadata(to.join("home")).expect("home");
        assert!(home.file_type().is_symlink());
    }
}
