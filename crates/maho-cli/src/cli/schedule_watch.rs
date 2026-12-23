use super::{
    schedule_delivery::ProcessDelivery,
    schedule_runner::{RunDueOptions, RunDueResult, run_due_jobs},
};
use maho_core::schedule::{
    Result, ScheduleError, native_probes::NativeProbes, runner_lease::*, store::*,
};
use notify::Watcher;
use std::{
    collections::HashMap,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Debug)]
pub struct RunOptions {
    pub watch: bool,
    pub exec: Option<String>,
    pub poll_seconds: u64,
    pub timeout_seconds: u64,
    pub concurrency: usize,
}
pub fn write_line(value: &serde_json::Value) -> Result<()> {
    use std::io::Write;
    writeln!(std::io::stdout().lock(), "{value}")?;
    Ok(())
}
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| {
            u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
        })
}
/// The process probes of this process, timed by the wall clock.
pub fn native_probes() -> Result<NativeProbes> {
    NativeProbes::new(std::sync::Arc::new(now_ms))
}
#[derive(Default)]
struct Reporter {
    deferred: HashMap<String, String>,
    invalid: HashMap<String, String>,
}
impl Reporter {
    fn report(&mut self, result: &RunDueResult) -> Result<bool> {
        let mut ok = true;
        let mut still_invalid = std::collections::HashSet::new();
        for event in &result.events {
            let id = event["id"].as_str().unwrap_or("").to_owned();
            match event["event"].as_str() {
                Some("deferred") => {
                    let reason = event["reason"].as_str().unwrap_or("").to_owned();
                    if self.deferred.insert(id, reason.clone()).as_ref() == Some(&reason) {
                        continue;
                    }
                }
                Some("invalid") => {
                    let file = event["file"].as_str().unwrap_or("").to_owned();
                    still_invalid.insert(file.clone());
                    let error = event["error"].as_str().unwrap_or("").to_owned();
                    if self.invalid.insert(file, error.clone()).as_ref() == Some(&error) {
                        continue;
                    }
                }
                Some("fired") => {
                    self.deferred.remove(&id);
                    if event["outcome"] == "failed" {
                        ok = false;
                    }
                }
                Some("error") => ok = false,
                _ => {}
            }
            write_line(event)?;
        }
        self.invalid.retain(|file, _| still_invalid.contains(file));
        Ok(ok)
    }
}
async fn guarded_pass<D: super::schedule_delivery::Delivery + ?Sized>(
    options: &RunDueOptions<'_, D>,
) -> RunDueResult {
    match run_due_jobs(options).await {
        Ok(result) => result,
        Err(error) => RunDueResult {
            events: vec![serde_json::json!({"event":"error","error":error.to_string()})],
            next_due_at: None,
        },
    }
}
pub async fn run_passes(
    dir: &Path,
    options: RunOptions,
    probes: &dyn maho_core::session_holder_records::SessionHolderProbes,
) -> Result<i32> {
    let delivery = ProcessDelivery {
        exec: options.exec.clone(),
        executable: std::env::current_exe()?,
    };
    let started = probes.now();
    write_runner_lease(dir, probes, started, options.watch, options.exec.as_deref())?;
    let pass_options = RunDueOptions {
        dir,
        probes,
        delivery: &delivery,
        concurrency: options.concurrency,
        delivery_timeout_ms: options.timeout_seconds * 1000,
        session_id: None,
    };
    let heartbeat = async {
        let mut timer = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_millis(RUNNER_HEARTBEAT_INTERVAL_MS),
            Duration::from_millis(RUNNER_HEARTBEAT_INTERVAL_MS),
        );
        let mut failing = false;
        loop {
            timer.tick().await;
            match write_runner_lease(dir, probes, started, options.watch, options.exec.as_deref()) {
                Ok(()) => failing = false,
                Err(error) => {
                    if !failing
                        && let Err(error) = write_line(
                            &serde_json::json!({"event":"lease_error","error":error.to_string()}),
                        )
                    {
                        break Err::<(), ScheduleError>(error);
                    }
                    failing = true;
                }
            }
        }
    };
    let run = async {
        let mut reporter = Reporter::default();
        if !options.watch {
            return Ok(if reporter.report(&guarded_pass(&pass_options).await)? {
                0
            } else {
                1
            });
        }
        ensure_dir(&dir.join("pending"))?;
        let (wake, mut events) = tokio::sync::mpsc::unbounded_channel();
        let mut watcher = notify::recommended_watcher(move |event| {
            let _ = wake.send(event);
        })
        .map_err(|error| ScheduleError::Invalid(error.to_string()))?;
        watcher
            .watch(&dir.join("pending"), notify::RecursiveMode::NonRecursive)
            .map_err(|error| ScheduleError::Invalid(error.to_string()))?;
        let stop = stop_signal()?;
        tokio::pin!(stop);
        write_line(
            &serde_json::json!({"event":"watching","pid":probes.own_identity().pid,"dir":dir,"pollSeconds":options.poll_seconds}),
        )?;
        loop {
            let result = guarded_pass(&pass_options).await;
            reporter.report(&result)?;
            let wait = options.poll_seconds.saturating_mul(1000).min(
                result
                    .next_due_at
                    .map_or(u64::MAX, |due| due.saturating_sub(probes.now())),
            );
            tokio::select! {
                signal = &mut stop => { signal?; break; },
                event = events.recv() => {
                    match event {
                        Some(Ok(_)) => {},
                        Some(Err(error)) => return Err(ScheduleError::Invalid(error.to_string())),
                        None => return Err(ScheduleError::Invalid("pending watcher closed".into())),
                    }
                    while let Ok(event) = events.try_recv() { event.map_err(|error| ScheduleError::Invalid(error.to_string()))?; }
                },
                () = tokio::time::sleep(Duration::from_millis(wait)) => {},
            }
        }
        write_line(&serde_json::json!({"event":"stopped","pid":probes.own_identity().pid}))?;
        Ok(0)
    };
    let result =
        tokio::select! { result = run => result, result = heartbeat => result.map(|()| 1) };
    remove_runner_lease(dir, &probes.own_identity())?;
    result
}
fn stop_signal() -> Result<std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>>>>> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut interrupt =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        Ok(Box::pin(async move {
            tokio::select! { _ = terminate.recv() => {}, _ = interrupt.recv() => {} }
            Ok(())
        }))
    }
    #[cfg(windows)]
    {
        Ok(Box::pin(async {
            tokio::signal::ctrl_c().await?;
            Ok(())
        }))
    }
}
