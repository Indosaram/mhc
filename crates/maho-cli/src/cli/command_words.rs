//! The public command words: every phrase the `Commands:` section of `help.txt` lists. A request
//! for help on one of them belongs to that command's own handler, never to the top-level help or the
//! chat prompt parser (docs/cleanroom/specs/cli-surface.md section 1). `tests/help_fast_path.rs`
//! keeps this table and `help.txt` equal.

/// Each entry is a command phrase exactly as printed in help; multi-word phrases are space-separated.
pub const COMMAND_WORDS: &[&str] = &[
    "install",
    "remove",
    "uninstall",
    "update",
    "list",
    "config",
    "host",
    "auth",
    "doctor",
    "ulw-loop",
    "schedule",
    "models discover",
    "senpi-install",
    "import-omo",
    "memory",
    "gateway",
    "usage",
    "home",
    "setup",
    "init-deep",
];

/// The listed phrase `argv` starts with, if any.
pub fn leading_command_phrase(argv: &[String]) -> Option<&'static str> {
    COMMAND_WORDS.iter().copied().find(|phrase| {
        let words: Vec<&str> = phrase.split(' ').collect();
        argv.len() >= words.len()
            && words
                .iter()
                .zip(argv)
                .all(|(word, arg)| *word == arg.as_str())
    })
}

#[cfg(test)]
mod tests {
    use super::leading_command_phrase;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn a_listed_word_or_phrase_at_the_front_is_recognised() {
        // Given argv starting with a one-word command, a two-word phrase, and a chat message.
        // When looking up the leading phrase.
        // Then only the listed phrases match, and a lone first word of a phrase does not.
        assert_eq!(
            leading_command_phrase(&argv(&["doctor", "--help"])),
            Some("doctor")
        );
        assert_eq!(
            leading_command_phrase(&argv(&["models", "discover", "-h"])),
            Some("models discover")
        );
        assert_eq!(leading_command_phrase(&argv(&["models", "--help"])), None);
        assert_eq!(
            leading_command_phrase(&argv(&["no-such-command", "--help"])),
            None
        );
        assert_eq!(leading_command_phrase(&argv(&["--help", "doctor"])), None);
    }
}
