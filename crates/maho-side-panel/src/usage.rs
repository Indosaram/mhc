//! The plan usage reader (`docs/cleanroom/specs/tool-integrations.md` §8): the subscription limit
//! windows the process already holds (`maho_core::subscription_limits`), mapped to panel rows.

use crate::panel::{HostFuture, UsageReader};
use crate::sections::UsageWindow;
use chrono::{DateTime, Utc};
use maho_core::subscription_limits::limit_store::{AccountLimits, subscription_limits};
use std::sync::Arc;

fn parse(at: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

/// A short human duration: `<1m`, `45m`, `3h 12m`, `2d 4h`.
pub fn human_duration(seconds: i64) -> String {
    let minutes = seconds.max(0) / 60;
    if minutes < 1 {
        return "<1m".to_owned();
    }
    let (days, hours, minutes) = (minutes / 1440, (minutes / 60) % 24, minutes % 60);
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

fn short_name(account: &AccountLimits) -> &str {
    match account.account.as_str() {
        "" | "default" | "env" => &account.provider,
        name => name,
    }
}

/// The windows of every account with data, the accounts of `provider` (the session's current
/// model provider) first. Labels carry a short account name only when more than one account is
/// shown; no row mixes two accounts. `None` when no account reported anything.
pub fn usage_windows(
    accounts: &[AccountLimits],
    provider: Option<&str>,
    now: DateTime<Utc>,
) -> Option<Vec<UsageWindow>> {
    let mut shown: Vec<&AccountLimits> = accounts
        .iter()
        .filter(|account| !account.windows.is_empty() || account.error.is_some())
        .collect();
    if shown.is_empty() {
        return None;
    }
    shown.sort_by_key(|account| Some(account.provider.as_str()) != provider);
    let prefixed = shown.len() > 1;
    let mut rows = Vec::new();
    for account in shown {
        let updated_ago = parse(&account.reported_at)
            .map(|at| human_duration(now.signed_duration_since(at).num_seconds()));
        let label = |window_label: &str| {
            if prefixed {
                format!("{} {window_label}", short_name(account))
            } else {
                window_label.to_owned()
            }
        };
        if account.windows.is_empty() {
            rows.push(UsageWindow {
                label: label("").trim().to_owned(),
                percent: 0.0,
                resets_in: None,
                updated_ago: updated_ago.clone(),
                error: account.error.clone(),
            });
            continue;
        }
        for window in &account.windows {
            let resets_in = window
                .resets_at
                .as_deref()
                .and_then(parse)
                .filter(|at| *at > now)
                .map(|at| human_duration(at.signed_duration_since(now).num_seconds()));
            rows.push(UsageWindow {
                label: label(&window.label).trim().to_owned(),
                percent: window.used_percent,
                resets_in,
                updated_ago: updated_ago.clone(),
                error: account.error.clone(),
            });
        }
    }
    Some(rows)
}

/// A reader over the process's subscription limit store; it never touches the network.
pub fn subscription_usage_reader() -> UsageReader {
    Arc::new(|provider: Option<String>| {
        let windows = usage_windows(
            &subscription_limits().snapshot(),
            provider.as_deref(),
            Utc::now(),
        );
        Box::pin(async move { windows }) as HostFuture<Option<Vec<UsageWindow>>>
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_core::subscription_limits::limit_windows::LimitWindow;

    fn window(label: &str, percent: f64) -> LimitWindow {
        LimitWindow {
            id: format!("x:{label}"),
            label: label.to_owned(),
            window_minutes: None,
            used_percent: percent,
            resets_at: Some("2026-12-10T15:00:00Z".to_owned()),
        }
    }

    fn account(provider: &str, name: &str, windows: Vec<LimitWindow>) -> AccountLimits {
        AccountLimits {
            provider: provider.to_owned(),
            account: name.to_owned(),
            windows,
            reported_at: "2026-12-10T11:58:00Z".to_owned(),
            plan: None,
            error: None,
        }
    }

    fn now() -> DateTime<Utc> {
        parse("2026-12-10T12:00:00Z").unwrap()
    }

    #[test]
    fn one_account_has_unprefixed_windows() {
        // given one account with a 5h and a 7d window
        let accounts = [account(
            "anthropic",
            "default",
            vec![window("5h", 41.0), window("7d", 3.0)],
        )];
        // when the reader maps them
        let rows = usage_windows(&accounts, Some("anthropic"), now()).unwrap();
        // then both windows keep their labels and percents
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].label.as_str(), rows[0].percent), ("5h", 41.0));
        assert_eq!((rows[1].label.as_str(), rows[1].percent), ("7d", 3.0));
        assert_eq!(rows[0].resets_in.as_deref(), Some("3h 0m"));
        assert_eq!(rows[0].updated_ago.as_deref(), Some("2m"));
    }

    #[test]
    fn two_accounts_are_named_and_the_session_provider_comes_first() {
        let accounts = [
            account("openai", "work", vec![window("5h", 10.0)]),
            account("anthropic", "home", vec![window("5h", 50.0)]),
        ];
        let rows = usage_windows(&accounts, Some("anthropic"), now()).unwrap();
        assert_eq!(rows[0].label, "home 5h");
        assert_eq!(rows[0].percent, 50.0);
        assert_eq!(rows[1].label, "work 5h");
        assert_eq!(rows[1].percent, 10.0);
    }

    #[test]
    fn an_empty_store_hides_the_section() {
        assert_eq!(usage_windows(&[], None, now()), None);
    }
}
