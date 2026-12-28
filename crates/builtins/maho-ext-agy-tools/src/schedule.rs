//! `schedule`: one-shot timers and cron jobs that wake the model with a prompt.

use std::{
    sync::{Arc, Mutex, PoisonError, Weak},
    time::{Duration, Instant},
};

use jiff::{ToSpan, Zoned, civil::Weekday};
use serde::Deserialize;
use serde_json::Value;
use tokio::task::AbortHandle;

use crate::{
    output::{Priority, duration},
    tasks::{NewTask, TaskControl, Tasks},
};

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Args {
    duration_seconds: Option<i64>,
    cron_expression: Option<String>,
    max_iterations: Option<i64>,
    timer_condition: Option<String>,
    prompt: String,
    #[serde(default)]
    is_daemon: bool,
    #[serde(default)]
    exact_timing: bool,
}

/// Which arriving message ends a timer before its time.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Condition {
    Never,
    Any,
    From(String),
}

impl Condition {
    fn parse(text: Option<&str>) -> Self {
        match text {
            None | Some("" | "never") => Self::Never,
            Some("any") => Self::Any,
            Some(sender) => Self::From(sender.to_owned()),
        }
    }

    fn matches(&self, sender: &str) -> bool {
        match self {
            Self::Never => false,
            Self::Any => true,
            Self::From(wanted) => wanted == sender,
        }
    }
}

/// The spawned wait of a schedule, filled in once it runs.
#[derive(Default)]
struct Wait(Mutex<Option<AbortHandle>>);

impl TaskControl for Wait {
    fn stop(&self) {
        if let Some(handle) = self.0.lock().unwrap_or_else(PoisonError::into_inner).take() {
            handle.abort();
        }
    }
}

struct Timer {
    id: String,
    condition: Condition,
    wait: Arc<Wait>,
}

#[derive(Default)]
pub struct Schedules {
    timers: Mutex<Vec<Timer>>,
}

impl Schedules {
    /// Lets messages to the model end the timers waiting for them.
    pub fn listen(self: &Arc<Self>, tasks: &Arc<Tasks>) {
        let (schedules, weak): (Arc<Self>, Weak<Tasks>) = (Arc::clone(self), Arc::downgrade(tasks));
        tasks.on_arrival(Arc::new(move |sender| {
            if let Some(tasks) = weak.upgrade() {
                schedules.arrived(&tasks, sender);
            }
        }));
    }

    fn timers(&self) -> std::sync::MutexGuard<'_, Vec<Timer>> {
        self.timers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn arrived(&self, tasks: &Tasks, sender: &str) {
        let ended: Vec<Timer> = self
            .timers()
            .extract_if(.., |timer| timer.condition.matches(sender))
            .collect();
        for timer in ended {
            timer.wait.stop();
            tasks.close(&timer.id);
        }
    }

    pub fn run(self: &Arc<Self>, tasks: &Arc<Tasks>, args: Value) -> Result<String, String> {
        let args: Args =
            serde_json::from_value(args).map_err(|error| format!("invalid arguments: {error}"))?;
        match (args.duration_seconds, args.cron_expression.as_deref()) {
            (Some(_), Some(_)) => {
                Err("DurationSeconds and CronExpression are mutually exclusive".into())
            }
            (None, None) => Err(
                "exactly one of DurationSeconds (a positive integer) or CronExpression is required"
                    .into(),
            ),
            (Some(seconds), None) => self.timer(tasks, seconds, &args),
            (None, Some(expression)) => {
                if args.timer_condition.is_some() {
                    return Err("TimerCondition cannot be used with CronExpression".into());
                }
                cron(tasks, expression, &args)
            }
        }
    }

    fn timer(
        self: &Arc<Self>,
        tasks: &Arc<Tasks>,
        seconds: i64,
        args: &Args,
    ) -> Result<String, String> {
        let wait_for = u64::try_from(seconds)
            .ok()
            .filter(|seconds| *seconds > 0)
            .map(Duration::from_secs)
            .ok_or_else(|| format!("DurationSeconds must be a positive integer, got {seconds}"))?;
        if args.max_iterations.is_some() {
            return Err("MaxIterations cannot be used with DurationSeconds".into());
        }
        if args.is_daemon {
            return Err("IsDaemon cannot be used with DurationSeconds".into());
        }
        let condition = Condition::parse(args.timer_condition.as_deref());
        {
            let timers = self.timers();
            if condition != Condition::Never
                && let Some(other) = timers.iter().find(|timer| {
                    timer.condition != Condition::Never && timer.condition != condition
                })
            {
                let other_condition = match &other.condition {
                    Condition::From(sender) => sender.as_str(),
                    Condition::Any | Condition::Never => "any",
                };
                return Err(format!(
                    "another active schedule task {:?} has a conflicting early termination condition {other_condition:?}",
                    other.id
                ));
            }
        }
        if tasks.has_undelivered(|sender| condition.matches(sender)) {
            return Ok("Wait cancelled (agent already has undelivered messages).".into());
        }
        let wait = Arc::new(Wait::default());
        let slot = tasks
            .register(NewTask {
                tool_name: "schedule",
                summary: "Timer".into(),
                description: format!("Timer: {}, Prompt: {}", go_duration(wait_for), args.prompt),
                awaited: true,
                control: Arc::clone(&wait) as Arc<dyn TaskControl>,
                started: Instant::now(),
            })
            .map_err(|error| error.to_string())?;
        self.timers().push(Timer {
            id: slot.id.clone(),
            condition,
            wait: Arc::clone(&wait),
        });
        let (schedules, tasks_in, id, prompt) = (
            Arc::clone(self),
            Arc::clone(tasks),
            slot.id.clone(),
            args.prompt.clone(),
        );
        let handle = tokio::spawn(async move {
            tokio::time::sleep(wait_for).await;
            schedules.timers().retain(|timer| timer.id != id);
            tasks_in.close(&id);
            tasks_in.notify(&id, Priority::High, &prompt);
        });
        *wait.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(handle.abort_handle());
        Ok(tasks.started_text(&slot))
    }
}

fn cron(tasks: &Arc<Tasks>, expression: &str, args: &Args) -> Result<String, String> {
    let schedule = Cron::parse(expression)?;
    let left = match args.max_iterations {
        None => None,
        Some(count) => Some(
            u64::try_from(count)
                .ok()
                .filter(|count| *count > 0)
                .ok_or_else(|| format!("MaxIterations must be a positive integer, got {count}"))?,
        ),
    };
    let wait = Arc::new(Wait::default());
    let slot = tasks
        .register(NewTask {
            tool_name: "schedule",
            summary: "Cron".into(),
            description: format!("Cron: {expression}, Prompt: {}", args.prompt),
            awaited: !args.is_daemon,
            control: Arc::clone(&wait) as Arc<dyn TaskControl>,
            started: Instant::now(),
        })
        .map_err(|error| error.to_string())?;
    let (tasks_in, id, prompt, exact) = (
        Arc::clone(tasks),
        slot.id.clone(),
        args.prompt.clone(),
        args.exact_timing,
    );
    let handle = tokio::spawn(async move {
        let mut after = Zoned::now();
        let mut fired = 0;
        while left.is_none_or(|left| fired < left) {
            let Some(due) = schedule.next_after(&after) else {
                break;
            };
            let mut delay = due.duration_since(&Zoned::now());
            if !exact {
                delay += jitter(&schedule, &due);
            }
            tokio::time::sleep(Duration::try_from(delay).unwrap_or_default()).await;
            fired += 1;
            if left == Some(fired) {
                tasks_in.close(&id);
            }
            tasks_in.notify(&id, Priority::High, &prompt);
            after = due;
        }
        tasks_in.close(&id);
    });
    *wait.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(handle.abort_handle());
    Ok(tasks.started_text(&slot))
}

/// Up to a tenth of the gap to the following trigger, at most 30 seconds.
fn jitter(schedule: &Cron, due: &Zoned) -> jiff::SignedDuration {
    let gap = schedule
        .next_after(due)
        .map_or(30, |next| next.duration_since(due).as_secs() / 10)
        .clamp(1, 30);
    jiff::SignedDuration::from_millis(i64::from(due.subsec_nanosecond().unsigned_abs()) % 1000)
        + jiff::SignedDuration::from_millis(
            (Zoned::now().timestamp().as_nanosecond() % i128::from(gap * 1000)) as i64,
        )
}

/// `3m`, `1h30m`, `45s`: Go's duration text without its zero units.
fn go_duration(value: Duration) -> String {
    let mut text = duration(value);
    for zero in ["m0s", "h0m"] {
        if text.ends_with(zero) {
            text.truncate(text.len() - 2);
        }
    }
    text
}

/// A standard five-field cron expression in local time.
struct Cron {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    /// With both day fields restricted, either one matching is enough.
    either_day: bool,
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const WEEKDAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

impl Cron {
    fn parse(expression: &str) -> Result<Self, String> {
        let fields: Vec<&str> = expression.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields[..] else {
            return Err(format!(
                "invalid CronExpression {expression:?}: expected exactly 5 fields, found {}",
                fields.len()
            ));
        };
        let field = |text, low, high, names, base| {
            parse_field(text, low, high, names, base)
                .ok_or_else(|| format!("invalid CronExpression {expression:?}: bad field {text:?}"))
        };
        let mut weekdays = field(weekday, 0, 7, &WEEKDAYS[..], 0)?;
        if weekdays & (1 << 7) != 0 {
            weekdays = weekdays & !(1 << 7) | 1;
        }
        Ok(Self {
            minutes: field(minute, 0, 59, &[], 0)?,
            hours: field(hour, 0, 23, &[], 0)?,
            days: field(day, 1, 31, &[], 0)?,
            months: field(month, 1, 12, &MONTHS[..], 1)?,
            weekdays,
            either_day: !day.starts_with('*') && !weekday.starts_with('*'),
        })
    }

    fn day_matches(&self, date: jiff::civil::Date) -> bool {
        let day = self.days & (1 << date.day()) != 0;
        let weekday = self.weekdays & (1 << date.weekday().since(Weekday::Sunday)) != 0;
        self.months & (1 << date.month()) != 0
            && if self.either_day {
                day || weekday
            } else {
                day && weekday
            }
    }

    /// The first trigger after `now`; `None` when no date in the next five years matches.
    fn next_after(&self, now: &Zoned) -> Option<Zoned> {
        let mut date = now.date();
        for _ in 0..366 * 5 {
            if self.day_matches(date) {
                for hour in (0..24).filter(|hour| self.hours & (1 << hour) != 0) {
                    for minute in (0..60).filter(|minute| self.minutes & (1 << minute) != 0) {
                        // A local time skipped by a clock change resolves to the moment after it.
                        let at = date
                            .at(hour, minute, 0, 0)
                            .to_zoned(now.time_zone().clone())
                            .ok()?;
                        if at > *now {
                            return Some(at);
                        }
                    }
                }
            }
            date = date.checked_add(1.day()).ok()?;
        }
        None
    }
}

fn parse_field(text: &str, low: u32, high: u32, names: &[&str], base: u32) -> Option<u64> {
    let value = |text: &str| -> Option<u32> {
        names
            .iter()
            .position(|name| name.eq_ignore_ascii_case(text))
            .map(|index| index as u32 + base)
            .or_else(|| text.parse().ok())
            .filter(|value| (low..=high).contains(value))
    };
    let mut bits = 0;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, step.parse().ok().filter(|step| *step > 0)?),
            None => (part, 1),
        };
        let (from, to) = match range.split_once('-') {
            _ if range == "*" => (low, high),
            Some((from, to)) => (value(from)?, value(to)?),
            None if part.contains('/') => (value(range)?, high),
            None => (value(range)?, value(range)?),
        };
        if from > to {
            return None;
        }
        for bit in (from..=to).step_by(step) {
            bits |= 1 << bit;
        }
    }
    Some(bits)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next(expression: &str, now: &str) -> String {
        let now: Zoned = now.parse().expect("time");
        Cron::parse(expression)
            .expect("cron")
            .next_after(&now)
            .expect("trigger")
            .strftime("%F %H:%M")
            .to_string()
    }

    #[test]
    fn cron_finds_the_next_trigger() {
        let now = "2026-12-28T17:19:29[UTC]";
        for (expression, expected) in [
            ("*/5 * * * *", "2026-12-28 17:20"),
            ("0 9 * * 1-5", "2026-12-29 09:00"),
            ("30 0 1 jan *", "2027-01-01 00:30"),
            ("0 0 29 2 *", "2028-02-29 00:00"),
            ("0 12 1 * sun", "2027-01-01 12:00"),
            ("19 17 * * 7", "2027-01-03 17:19"),
        ] {
            assert_eq!(next(expression, now), expected, "{expression}");
        }
    }

    #[test]
    fn malformed_cron_is_refused() {
        for expression in [
            "* * * *",
            "60 * * * *",
            "*/0 * * * *",
            "5-1 * * * *",
            "0 0 31 2 * *",
        ] {
            assert!(Cron::parse(expression).is_err(), "{expression}");
        }
    }

    #[test]
    fn timer_descriptions_drop_zero_units() {
        for (seconds, text) in [
            (180, "3m"),
            (45, "45s"),
            (3600, "1h"),
            (5400, "1h30m"),
            (200, "3m20s"),
        ] {
            assert_eq!(go_duration(Duration::from_secs(seconds)), text);
        }
    }
}
