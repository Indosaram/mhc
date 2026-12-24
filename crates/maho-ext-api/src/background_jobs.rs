//! Background jobs a session started (delegated tasks), reachable by other extensions without a
//! dependency on the crate that runs them. The crate that owns the jobs registers a provider once
//! per process; `thread_interrupt` uses [`stop_background_jobs`] to stop the jobs of the turn it
//! aborts.

use serde::Serialize;
use std::sync::{Arc, Mutex, PoisonError};

/// One running background job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BackgroundJob {
    pub id: String,
    pub description: String,
    /// When the job was started (Unix ms).
    pub started_at_ms: u64,
}

/// Lists and stops the background jobs of one kind.
pub trait BackgroundJobs: Send + Sync {
    /// Running jobs that `session_id` started at or after `since_ms`.
    fn running(&self, session_id: &str, since_ms: u64) -> Vec<BackgroundJob>;
    /// Stops job `job_id` of `session_id`; `false` when it is not a running job of that session or
    /// could not be stopped.
    fn stop(&self, session_id: &str, job_id: &str) -> bool;
}

type Providers = Vec<(String, Arc<dyn BackgroundJobs>)>;

static PROVIDERS: Mutex<Providers> = Mutex::new(Vec::new());

fn providers() -> Providers {
    PROVIDERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Registers the provider for `kind`, replacing an earlier one of the same kind.
pub fn register_background_jobs(kind: &str, provider: Arc<dyn BackgroundJobs>) {
    let mut registered = PROVIDERS.lock().unwrap_or_else(PoisonError::into_inner);
    match registered.iter_mut().find(|(name, _)| name == kind) {
        Some(entry) => entry.1 = provider,
        None => registered.push((kind.to_owned(), provider)),
    }
}

/// Running jobs that `session_id` started at or after `since_ms`, over every provider.
pub fn running_background_jobs(session_id: &str, since_ms: u64) -> Vec<BackgroundJob> {
    providers()
        .iter()
        .flat_map(|(_, provider)| provider.running(session_id, since_ms))
        .collect()
}

/// Stops the running jobs that `session_id` started at or after `since_ms`; returns the ones that
/// were stopped.
pub fn stop_background_jobs(session_id: &str, since_ms: u64) -> Vec<BackgroundJob> {
    providers()
        .iter()
        .flat_map(|(_, provider)| {
            provider
                .running(session_id, since_ms)
                .into_iter()
                .filter(|job| provider.stop(session_id, &job.id))
                .collect::<Vec<_>>()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        jobs: Mutex<Vec<(String, BackgroundJob)>>,
        stopped: Mutex<Vec<String>>,
    }

    impl BackgroundJobs for Fake {
        fn running(&self, session_id: &str, since_ms: u64) -> Vec<BackgroundJob> {
            self.jobs
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .filter(|(owner, job)| owner == session_id && job.started_at_ms >= since_ms)
                .map(|(_, job)| job.clone())
                .collect()
        }
        fn stop(&self, session_id: &str, job_id: &str) -> bool {
            let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
            let before = jobs.len();
            jobs.retain(|(owner, job)| !(owner == session_id && job.id == job_id));
            let stopped = jobs.len() < before;
            if stopped {
                self.stopped
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(job_id.to_owned());
            }
            stopped
        }
    }

    fn job(id: &str, started_at_ms: u64) -> BackgroundJob {
        BackgroundJob {
            id: id.to_owned(),
            description: format!("job {id}"),
            started_at_ms,
        }
    }

    #[test]
    fn given_jobs_of_two_sessions_when_one_turn_is_stopped_then_only_its_new_jobs_stop() {
        let session = "bgjobs-test-session";
        let fake = Arc::new(Fake {
            jobs: Mutex::new(vec![
                (session.to_owned(), job("old", 10)),
                (session.to_owned(), job("new", 20)),
                ("someone-else".to_owned(), job("other", 30)),
            ]),
            stopped: Mutex::new(Vec::new()),
        });
        register_background_jobs("bgjobs-test", Arc::clone(&fake) as Arc<dyn BackgroundJobs>);
        assert_eq!(running_background_jobs(session, 15), vec![job("new", 20)]);
        assert_eq!(stop_background_jobs(session, 15), vec![job("new", 20)]);
        assert_eq!(
            *fake.stopped.lock().unwrap_or_else(PoisonError::into_inner),
            vec!["new".to_owned()]
        );
        assert!(running_background_jobs(session, 15).is_empty());
        assert_eq!(running_background_jobs(session, 0), vec![job("old", 10)]);
    }
}
