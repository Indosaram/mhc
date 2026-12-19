//! Credential failures of a delegated run (`docs/cleanroom/specs/task.md` Delta D2/D3): whether a
//! failed run says the child's provider cannot authenticate at all, and the remedy line added to
//! the record's error.

use crate::record::{ModelRefusal, RefusalReason, TaskRecord};

/// Class of a failed run's text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialFailure {
    /// Not a credential failure.
    None,
    /// A credential was sent and refused, or can no longer be renewed.
    Rejected,
    /// No credential is stored or signed in.
    Missing,
}

impl CredentialFailure {
    pub fn is_credential(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Texts that say no credential exists (always, regardless of a model name).
const MISSING: &[&str] = &[
    "no api key found for",
    "no api key for",
    "no accounts:",
    "no accounts left",
    "not logged in",
    "access token is missing",
    "missing access token",
    "access token is required",
    "access token required",
    "no access token",
];

/// Texts that say the provider requires authentication; `missing` only when no model is named.
const AUTH_REQUIRED: &[&str] = &[
    "authentication is required",
    "authentication required",
    "requires authentication",
];

/// Texts that say a credential was refused or cannot be renewed.
const REJECTED: &[&str] = &[
    "unauthorized",
    "invalid api key",
    "incorrect api key",
    "api key is invalid",
    "api key not valid",
    "invalid x-api-key",
    "oauth refresh failed",
    "invalid_grant",
    "authentication failed for",
    "token was rejected",
    "token has been revoked",
    "token was revoked",
    "subscription required",
    "subscription is required",
    "requires a subscription",
    "requires an active subscription",
];

/// Session expiry texts; `rejected` only when the sentence directly after the expiry statement
/// tells the user to run `/login` (the engine's meta "session expired ... /login" text), so a
/// stray log line or a `/login` hint elsewhere is not evidence.
const SESSION_EXPIRED: &[&str] = &["session expired", "session has expired"];

/// Words that tie a 403 to the account or its credentials.
const ACCOUNT_WORDS: &[&str] = &[
    "account",
    "credential",
    "token",
    "key",
    "organization",
    "organisation",
    "subscription",
];

/// Whether `text` (lower case) contains `code` as a standalone number.
fn has_status(text: &str, code: &str) -> bool {
    let bytes = text.as_bytes();
    text.match_indices(code).any(|(start, _)| {
        let end = start + code.len();
        let before = start == 0 || !bytes[start - 1].is_ascii_digit();
        let after = end == bytes.len() || !bytes[end].is_ascii_digit();
        before && after
    })
}

/// Whether `text` (lower case) contains `word`, or its plural with a trailing `s`, with no letter
/// or digit on either side.
fn has_word(text: &str, word: &str) -> bool {
    let bytes = text.as_bytes();
    let boundary = |byte: u8| !byte.is_ascii_alphanumeric();
    text.match_indices(word).any(|(start, _)| {
        let mut end = start + word.len();
        if bytes.get(end) == Some(&b's') {
            end += 1;
        }
        (start == 0 || boundary(bytes[start - 1])) && (end == bytes.len() || boundary(bytes[end]))
    })
}

/// Whether `text` (lower case) names a model: the word model/models or the failed model id.
fn names_model(text: &str, model_id: Option<&str>) -> bool {
    has_word(text, "model")
        || model_id
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .is_some_and(|id| text.contains(&id.to_lowercase()))
}

fn ends_sentence(c: char) -> bool {
    matches!(c, '.' | '!' | '?' | '\n')
}

/// Whether `text` (lower case) has a session expiry statement whose directly following sentence
/// mentions `/login`.
fn expiry_followed_by_login(text: &str) -> bool {
    SESSION_EXPIRED.iter().any(|needle| {
        text.match_indices(needle).any(|(start, _)| {
            let after = &text[start + needle.len()..];
            let Some(end) = after.find(ends_sentence) else {
                return false;
            };
            let next =
                after[end..].trim_start_matches(|c: char| ends_sentence(c) || c.is_whitespace());
            let next = next.find(ends_sentence).map_or(next, |stop| &next[..stop]);
            next.contains("/login")
        })
    })
}

/// Classifies a failure `text` (record error plus log tail) of a run on `model_id` (the model
/// part after `provider/`). `rejected` wins when both classes match.
pub fn classify(text: &str, model_id: Option<&str>) -> CredentialFailure {
    let text = text.to_lowercase();
    let names_model = names_model(&text, model_id);
    let forbidden = has_status(&text, "403") || text.contains("forbidden");
    let rejected = has_status(&text, "401")
        || REJECTED.iter().any(|needle| text.contains(needle))
        || expiry_followed_by_login(&text)
        || (forbidden && !names_model && ACCOUNT_WORDS.iter().any(|word| has_word(&text, word)));
    if rejected {
        return CredentialFailure::Rejected;
    }
    let missing = MISSING.iter().any(|needle| text.contains(needle))
        || (!names_model && AUTH_REQUIRED.iter().any(|needle| text.contains(needle)));
    if missing {
        CredentialFailure::Missing
    } else {
        CredentialFailure::None
    }
}

/// `(provider, model id)` of `provider/id`; `None` without a provider part.
pub fn split_model(model: &str) -> Option<(&str, &str)> {
    let (provider, id) = model.trim().split_once('/')?;
    (!provider.is_empty() && !id.is_empty()).then_some((provider, id))
}

/// The remedy line for a credential failure of `provider`.
pub fn remedy_line(class: CredentialFailure, provider: &str) -> Option<String> {
    let first = match class {
        CredentialFailure::None => return None,
        CredentialFailure::Missing => format!(
            "Credentials missing: no credentials were found for provider `{provider}`. Sign in with `/login {provider}` in an interactive session or add the provider's API key"
        ),
        CredentialFailure::Rejected => format!(
            "Credentials rejected: the credentials of provider `{provider}` were rejected. Re-authenticate with `/login {provider}` or replace the provider's API key"
        ),
    };
    Some(format!(
        "{first}; alternatively point the category or agent at another provider in omo.jsonc."
    ))
}

/// The error of a failed run on `model` with the remedy line appended (once). `error` is the
/// record's error, `log_tail` the end of the run's stderr. `None` = keep the error unchanged.
pub fn annotate(error: Option<&str>, log_tail: &str, model: Option<&str>) -> Option<String> {
    let (provider, id) = split_model(model?)?;
    let error = error.unwrap_or_default();
    let text = format!("{error}\n{log_tail}");
    // A model the route does not serve is not a credential problem, a 401 in the same answer
    // included (omo #11355): no re-authentication hint.
    if is_model_not_found(&text) {
        return None;
    }
    let class = classify(&text, Some(id));
    let line = remedy_line(class, provider)?;
    if error.contains(&line) {
        return None;
    }
    let original = if error.trim().is_empty() {
        tail_chars(log_tail.trim(), 1_000)
    } else {
        error.trim_end().to_owned()
    };
    Some(if original.is_empty() {
        line
    } else {
        format!("{original}\n{line}")
    })
}

/// The last `max` characters of `text`.
pub(crate) fn tail_chars(text: &str, max: usize) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(max)).collect()
}

/// Whether the failure says the route does not serve the configured model (omo #11355, #10832:
/// `model_not_found`, "The model `<id>` does not exist", `unknown provider for model`,
/// Anthropic's `not_found_error` naming the model, Google's `models/<id> is not found`).
pub fn is_model_not_found(text: &str) -> bool {
    maho_ai::utils::provider_error::is_model_config_error(Some(text))
}

/// The digits at the start of `text` and what follows them (`None` without a digit).
fn skip_digits(text: &str) -> Option<&str> {
    let rest = text.trim_start_matches(|c: char| c.is_ascii_digit());
    (rest.len() < text.len()).then_some(rest)
}

/// Whether the failure is the engine's start-minimum refusal (omo #11343): "context window N
/// tokens is S tokens short of the R-token minimum" (senpi) or "... of the R-token requirement"
/// (mhc's engine, maho-core `agent_session.rs`).
pub fn is_context_too_small(text: &str) -> bool {
    let text = text.to_lowercase();
    text.match_indices("context window ")
        .any(|(start, needle)| {
            let shape = |rest: &str| -> Option<()> {
                let rest = skip_digits(rest)?.strip_prefix(" tokens is ")?;
                let rest = skip_digits(rest)?.strip_prefix(" tokens short of the ")?;
                let rest = skip_digits(rest)?;
                ["-token minimum", "-token requirement"]
                    .iter()
                    .any(|end| rest.starts_with(end))
                    .then_some(())
            };
            shape(&text[start + needle.len()..]).is_some()
        })
}

/// How far a spent usage limit reaches (omo #11383).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsageLimitScope {
    /// The text names a model, a model family or premium models.
    Model,
    /// The text proves the whole account is spent (money, the account or organization, a session
    /// window every model shares).
    Account,
    /// Any other limit.
    Ambiguous,
}

/// Texts of a spent usage, quota or billing limit (lower case, whitespace collapsed).
const USAGE_LIMIT: &[&str] = &[
    "quota",
    "usage limit",
    "usage_limit",
    "limit exhausted",
    "insufficient credit",
    "insufficient_credit",
    "insufficient balance",
    "insufficient_balance",
    "credit balance",
    "credit_balance",
    "credit required",
    "credit_required",
    "credits required",
    "credits_required",
    "billing",
    "blocking_limit",
];

/// Windows a limit is counted over (`<window> limit`).
const LIMIT_WINDOWS: &[&str] = &["session", "weekly", "monthly", "daily", "hourly"];

/// Model families whose name scopes a limit to them.
const MODEL_FAMILIES: &[&str] = &["premium", "opus", "sonnet", "haiku", "fable", "mythos"];

/// Texts that tie a limit to the account rather than to one model.
const ACCOUNT_LIMIT: &[&str] = &[
    "insufficient quota",
    "insufficient_quota",
    "insufficient credit",
    "insufficient_credit",
    "insufficient balance",
    "insufficient_balance",
    "credit balance",
    "credit_balance",
    "credit required",
    "credit_required",
    "credits required",
    "credits_required",
    "billing",
];

/// The engine writes this for every limit whose body names no model, so it proves no scope.
const ENGINE_ACCOUNT_REWRITE: &str = "account usage limit has been reached";

/// Whether `text` (lower case) contains `word` with no letter or digit on either side.
fn has_exact_word(text: &str, word: &str) -> bool {
    let bytes = text.as_bytes();
    let boundary = |byte: u8| !byte.is_ascii_alphanumeric() && byte != b'_';
    text.match_indices(word).any(|(start, _)| {
        let end = start + word.len();
        (start == 0 || boundary(bytes[start - 1])) && (end == bytes.len() || boundary(bytes[end]))
    })
}

/// `<window> limit`, `<n>-hour limit` / `<n> hour limit` and "hit your ... limit" (within one
/// sentence) in `text` (lower case, whitespace collapsed).
fn names_limit_window(text: &str) -> bool {
    let windowed = LIMIT_WINDOWS
        .iter()
        .any(|window| has_exact_word(text, &format!("{window} limit")));
    let hourly = text.match_indices("hour limit").any(|(start, _)| {
        let before = &text.as_bytes()[..start];
        matches!(before.last(), Some(b'-' | b' '))
            && before.len() >= 2
            && before[before.len() - 2].is_ascii_digit()
    });
    let hit = text.match_indices("hit your ").any(|(start, needle)| {
        let rest = &text[start + needle.len()..];
        let sentence = rest.find('.').map_or(rest, |end| &rest[..end]);
        has_exact_word(sentence, "limit")
    });
    windowed || hourly || hit
}

/// Whether `text` (lower case) names a model: the word model/models not right after a `/` (a
/// `/model` command hint names none), premium models or a model family.
fn limit_names_model(text: &str) -> bool {
    let bytes = text.as_bytes();
    let model = text.match_indices("model").any(|(start, needle)| {
        let mut end = start + needle.len();
        if bytes.get(end) == Some(&b's') {
            end += 1;
        }
        let before = start.checked_sub(1).map(|at| bytes[at]);
        let starts =
            before.is_none_or(|byte| !byte.is_ascii_alphanumeric() && byte != b'_' && byte != b'/');
        let ends = bytes
            .get(end)
            .is_none_or(|byte| !byte.is_ascii_alphanumeric() && *byte != b'_');
        starts && ends
    });
    model
        || MODEL_FAMILIES
            .iter()
            .any(|family| has_exact_word(text, family))
}

/// The scope of the spent usage limit `text` reports; `None` when it reports none (omo
/// credential-failure.ts `usageLimitScope`).
pub fn usage_limit_scope(text: &str) -> Option<UsageLimitScope> {
    let text = text
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let limited =
        USAGE_LIMIT.iter().any(|needle| text.contains(needle)) || names_limit_window(&text);
    if !limited {
        return None;
    }
    if limit_names_model(&text) {
        return Some(UsageLimitScope::Model);
    }
    let text = text.replace(ENGINE_ACCOUNT_REWRITE, "");
    let account = ACCOUNT_LIMIT.iter().any(|needle| text.contains(needle))
        || has_exact_word(&text, "session limit")
        || has_exact_word(&text, "account")
        || has_exact_word(&text, "organization")
        || has_exact_word(&text, "organisation");
    Some(if account {
        UsageLimitScope::Account
    } else {
        UsageLimitScope::Ambiguous
    })
}

/// What a failed run's text says about its model, for the designated-chain walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub reason: RefusalReason,
    /// Every model of the failed provider would fail the same way (a credential failure, an
    /// account-wide limit), so the walk drops the whole provider.
    pub provider_wide: bool,
    /// The scope of a spent usage limit.
    pub limit: Option<UsageLimitScope>,
}

impl Refusal {
    /// Whether the walk drops every model of `provider`, the provider of the refused model.
    /// `earlier` are the task's refusals before this one. An ambiguous limit walks in list order,
    /// so the next rung on the same provider is tried once; when that probe hits a limit too, the
    /// provider counts as spent (omo credential-failure.ts `runtimeFallbackCandidates`, #11383).
    pub fn drops_provider(&self, provider: &str, earlier: &[ModelRefusal]) -> bool {
        self.provider_wide
            || (self.limit == Some(UsageLimitScope::Ambiguous)
                && earlier.last().is_some_and(|previous| {
                    previous.reason == RefusalReason::UsageLimit
                        && split_model(&previous.model).is_some_and(|(p, _)| p == provider)
                }))
    }
}

/// The refusal `text` (record error plus log tail) reports for a run on `model_id`; `None` for
/// a failure another designated model would not fix. A model the route does not serve outranks
/// every other class, a 401 in the same answer included (omo #11355); a credential failure
/// outranks a usage limit (omo credential-failure.ts `runtimeFallbackCandidates`).
pub fn refusal_of(text: &str, model_id: Option<&str>) -> Option<Refusal> {
    let (reason, provider_wide, limit) = if is_model_not_found(text) {
        (RefusalReason::ModelNotFound, false, None)
    } else if is_context_too_small(text) {
        (RefusalReason::ModelContextTooSmall, false, None)
    } else if classify(text, model_id).is_credential() {
        (RefusalReason::NotSignedIn, true, None)
    } else {
        let scope = usage_limit_scope(text)?;
        (
            RefusalReason::UsageLimit,
            scope == UsageLimitScope::Account,
            Some(scope),
        )
    };
    Some(Refusal {
        reason,
        provider_wide,
        limit,
    })
}

/// Longest refusal detail kept on a record.
const DETAIL_MAX: usize = 200;

/// The first non-empty line of `text`, at most [`DETAIL_MAX`] characters.
pub fn refusal_detail(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    Some(line.chars().take(DETAIL_MAX).collect())
}

/// The lines added to the error of a task whose designated models all refused it (omo
/// model-refusals.ts `describeExhaustedChain`). `parent_model` is the delegating session's
/// model: after a credential failure it is the last candidate (task.md Delta D4), so when it was
/// tried too the lines say so instead of upstream's "never runs on any other model".
pub fn describe_exhausted_chain(
    record: &TaskRecord,
    refusals: &[ModelRefusal],
    parent_model: Option<&str>,
) -> String {
    let subject = match record.model_source.strip_prefix("category:") {
        Some(rest) => format!(
            "category \"{}\"",
            rest.split_whitespace().next().unwrap_or(rest)
        ),
        None => format!("agent \"{}\"", record.agent),
    };
    let parent_tried =
        parent_model.filter(|parent| refusals.iter().any(|refusal| refusal.model == *parent));
    let mut lines = vec![match parent_tried {
        Some(parent) => format!(
            "Every designated model for {subject} was refused, and so was this session's model {parent}:"
        ),
        None => format!(
            "Every designated model for {subject} was refused, and a child never runs on any other model:"
        ),
    }];
    for refusal in refusals {
        let detail = refusal
            .detail
            .as_deref()
            .filter(|_| refusal.reason != RefusalReason::UsageLimit)
            .map(|detail| format!(" ({detail})"))
            .unwrap_or_default();
        lines.push(format!(
            "- {}: {}{detail}",
            refusal.model,
            refusal.reason.label()
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::CredentialFailure::{Missing, None as NoFailure, Rejected};
    use super::*;

    #[test]
    fn missing_credentials() {
        assert_eq!(classify("No API key found for zeta.", None), Missing);
        assert_eq!(classify("No API key for provider: zeta", None), Missing);
        assert_eq!(
            classify("No API key for zeta/zeta-large", Some("zeta-large")),
            Missing
        );
        assert_eq!(classify("no accounts: run /login zeta-cli", None), Missing);
        assert_eq!(classify("zeta: not logged in", None), Missing);
        assert_eq!(classify("zeta access token is missing", None), Missing);
    }

    #[test]
    fn authentication_required_only_without_a_model() {
        assert_eq!(
            classify("zeta authentication is required", Some("m1")),
            Missing
        );
        assert_eq!(
            classify(
                "authentication is required for zeta-large",
                Some("zeta-large")
            ),
            NoFailure
        );
        assert_eq!(
            classify("authentication is required to use this model", Some("m1")),
            NoFailure
        );
    }

    #[test]
    fn rejected_credentials() {
        assert_eq!(classify("HTTP 401 from zeta", None), Rejected);
        assert_eq!(classify("OAuth refresh failed for zeta", None), Rejected);
        assert_eq!(
            classify(
                "Authentication failed for \"zeta\". Credentials may have expired or network is unavailable. Run '/login zeta' to re-authenticate.",
                None
            ),
            Rejected
        );
        assert_eq!(
            classify(
                "Meta session expired (status 401). Run `/login meta` to sign in again.",
                None
            ),
            Rejected
        );
        assert_eq!(classify("error: invalid_grant", None), Rejected);
        assert_eq!(classify("4010 items", None), NoFailure);
    }

    #[test]
    fn forbidden_only_about_the_account() {
        assert_eq!(
            classify("403: the key of this account was disabled", None),
            Rejected
        );
        assert_eq!(
            classify("403: plan does not include zeta-large", Some("zeta-large")),
            NoFailure
        );
        assert_eq!(classify("403 access denied", None), NoFailure);
        // Account words count on word boundaries only.
        assert_eq!(
            classify("403: keyword filter blocked the request", None),
            NoFailure
        );
        assert_eq!(classify("forbidden: monkey business", None), NoFailure);
        assert_eq!(classify("403 forbidden: invalid token", None), Rejected);
        assert_eq!(classify("403: api_key disabled", None), Rejected);
        assert_eq!(classify("403 (key revoked)", None), Rejected);
        // Plurals count too.
        assert_eq!(
            classify("403 forbidden: invalid credentials", None),
            Rejected
        );
        assert_eq!(classify("403 forbidden: tokens revoked", None), Rejected);
        assert_eq!(classify("403: accounts are suspended", None), Rejected);
        assert_eq!(classify("forbidden: keys disabled", None), Rejected);
    }

    #[test]
    fn expiry_needs_the_engine_texts() {
        assert_eq!(
            classify("cache session expired, reconnecting", None),
            NoFailure
        );
        assert_eq!(classify("upstream session has expired", None), NoFailure);
        assert_eq!(
            classify("Your session has expired. Run /login meta.", None),
            Rejected
        );
        assert_eq!(
            classify("refresh: token expired, retrying", None),
            NoFailure
        );
        assert_eq!(classify("csrf token has expired", None), NoFailure);
        assert_eq!(classify("OAuth token was rejected by zeta", None), Rejected);
    }

    // task.md Delta D2 test 10 (matching rules clarified 2026-11-01: whole words, plurals).
    #[test]
    fn d2_test_10_account_words_are_whole_words() {
        assert_eq!(
            classify("403 forbidden: invalid credentials", None),
            Rejected
        );
        assert_eq!(classify("403: tokens revoked", None), Rejected);
        assert_eq!(classify("403: invalid keyword in request", None), NoFailure);
    }

    // task.md Delta D2 test 11 (expiry counts only with `/login` in the next sentence).
    #[test]
    fn d2_test_11_expiry_needs_login_in_the_next_sentence() {
        assert_eq!(classify("session expired", None), NoFailure);
        assert_eq!(classify("token expired", None), NoFailure);
        assert_eq!(
            classify(
                "Session expired. Please contact support. Run /login zeta",
                None
            ),
            NoFailure
        );
        assert_eq!(classify("Session expired. Run /login zeta", None), Rejected);
        assert_eq!(
            classify("session expired\nRun /login zeta to sign in again.", None),
            Rejected
        );
        assert_eq!(
            classify("Run /login zeta. Later: session expired.", None),
            NoFailure
        );
    }

    // task.md Delta D2: "the word model/models" is a whole word as well.
    #[test]
    fn model_is_matched_as_a_word() {
        assert_eq!(
            classify("zeta authentication is required for remodeling", Some("m1")),
            Missing
        );
        assert_eq!(
            classify("zeta authentication is required for all models", Some("m1")),
            NoFailure
        );
    }

    #[test]
    fn unrelated_failures() {
        assert_eq!(
            classify(
                "No model selected.\n\nUse /login to sign in to a provider, or set a provider's API key in the environment.",
                None
            ),
            NoFailure
        );
        assert_eq!(
            classify("daily limit reached, try again tomorrow", None),
            NoFailure
        );
        assert_eq!(classify("500 internal error", None), NoFailure);
    }

    #[test]
    fn rejected_wins_over_missing() {
        assert_eq!(
            classify("401 unauthorized; no accounts: run /login zeta", None),
            Rejected
        );
    }

    #[test]
    fn remedy_lines() {
        let error = annotate(None, "No API key found for zeta.\n", Some("zeta/m1")).expect("line");
        assert!(error.starts_with("No API key found for zeta."), "{error}");
        for needle in ["zeta", "missing", "/login zeta", "omo.jsonc"] {
            assert!(error.contains(needle), "{needle}: {error}");
        }
        let error = annotate(Some("HTTP 401 from acme"), "", Some("acme/m2")).expect("line");
        assert!(
            error.contains("rejected") && error.contains("/login acme"),
            "{error}"
        );
        assert_eq!(annotate(Some("401"), "", Some("m3")), None);
        assert_eq!(annotate(Some("exit 1"), "", Some("a/b")), None);
        // Added once.
        assert_eq!(annotate(Some(&error), "", Some("acme/m2")), None);
        // A model the route does not serve gets no re-authentication hint, a 401 included.
        assert_eq!(
            annotate(Some("401 model_not_found"), "", Some("acme/m2")),
            None
        );
    }

    #[test]
    fn usage_limit_scopes() {
        use UsageLimitScope::{Account, Ambiguous, Model};
        assert_eq!(
            usage_limit_scope("Weekly usage limit reached for Opus models"),
            Some(Model)
        );
        assert_eq!(
            usage_limit_scope("You exceeded your current quota: insufficient_quota"),
            Some(Account)
        );
        assert_eq!(
            usage_limit_scope("You have hit your weekly limit. Resets at 9."),
            Some(Ambiguous)
        );
        assert_eq!(usage_limit_scope("5-hour limit reached"), Some(Ambiguous));
        // The engine's account rewrite and a `/model` hint prove nothing about scope.
        assert_eq!(
            usage_limit_scope("The zeta account usage limit has been reached. Switch with /model"),
            Some(Ambiguous)
        );
        assert_eq!(usage_limit_scope("500 internal error"), None);
        assert_eq!(usage_limit_scope("rate limit, retry later"), None);
    }

    #[test]
    fn refusal_classes_and_their_order() {
        let not_found =
            refusal_of("401 unauthorized: model_not_found", Some("m")).expect("refusal");
        assert_eq!(not_found.reason, RefusalReason::ModelNotFound);
        assert!(!not_found.provider_wide);
        let small = refusal_of(
            "Model \"a/m\" cannot start: context window 8000 tokens is 2000 tokens short of the 10000-token minimum (x).",
            Some("m"),
        )
        .expect("refusal");
        assert_eq!(small.reason, RefusalReason::ModelContextTooSmall);
        assert!(!small.provider_wide);
        let signed_out = refusal_of("No API key found for zeta.", None).expect("refusal");
        assert_eq!(signed_out.reason, RefusalReason::NotSignedIn);
        assert!(signed_out.provider_wide);
        let account = refusal_of("insufficient_quota for this account", None).expect("refusal");
        assert_eq!(account.reason, RefusalReason::UsageLimit);
        assert!(account.provider_wide);
        assert_eq!(refusal_of("500 internal error", None), None);
        assert!(!is_context_too_small("context window 8000 tokens is fine"));
    }

    /// mhc's engine words the start minimum as a requirement (maho-core `agent_session.rs`).
    #[test]
    fn the_engines_context_requirement_is_too_small() {
        let text = format!(
            "Model \"{}/{}\" cannot {}: context window {} tokens is {} tokens short of the {}-token requirement.",
            "a", "m", "start", 8000, 2000, 10000
        );
        assert!(is_context_too_small(&text));
        assert_eq!(
            refusal_of(&text, Some("m")).map(|refusal| refusal.reason),
            Some(RefusalReason::ModelContextTooSmall)
        );
        assert!(!is_context_too_small(
            "context window 8000 tokens is 2000 tokens short of the 10000-token budget."
        ));
    }

    /// omo #11383: an ambiguous limit drops only its model until the same-provider probe hits a
    /// limit too; then the provider counts as spent.
    #[test]
    fn an_ambiguous_limit_spends_the_provider_after_one_probe() {
        let ambiguous = refusal_of("You have hit your weekly limit.", None).expect("refusal");
        assert_eq!(ambiguous.limit, Some(UsageLimitScope::Ambiguous));
        assert!(!ambiguous.drops_provider("a", &[]));
        let earlier = |model: &str, reason| ModelRefusal {
            model: model.into(),
            reason,
            detail: None,
        };
        assert!(ambiguous.drops_provider("a", &[earlier("a/one", RefusalReason::UsageLimit)]));
        assert!(!ambiguous.drops_provider("a", &[earlier("b/one", RefusalReason::UsageLimit)]));
        assert!(!ambiguous.drops_provider("a", &[earlier("a/one", RefusalReason::ModelNotFound)]));
        let scoped =
            refusal_of("Weekly usage limit reached for Opus models", None).expect("refusal");
        assert!(!scoped.drops_provider("a", &[earlier("a/one", RefusalReason::UsageLimit)]));
    }

    #[test]
    fn the_exhausted_chain_names_a_tried_parent_model() {
        let record = TaskRecord {
            model_source: "category:c (fallback: a credentials rejected)".into(),
            ..crate::record::sample("T1")
        };
        let refusals = [
            ModelRefusal {
                model: "a/one".into(),
                reason: RefusalReason::NotSignedIn,
                detail: None,
            },
            ModelRefusal {
                model: "p/main".into(),
                reason: RefusalReason::ModelNotFound,
                detail: None,
            },
        ];
        let text = describe_exhausted_chain(&record, &refusals, Some("p/main"));
        assert!(text.contains("category \"c\""), "{text}");
        assert!(
            text.contains("so was this session's model p/main"),
            "{text}"
        );
        assert!(!text.contains("never runs"), "{text}");
        let text = describe_exhausted_chain(&record, &refusals[..1], Some("p/main"));
        assert!(text.contains("never runs on any other model"), "{text}");
    }
}
