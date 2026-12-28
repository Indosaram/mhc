//! Team runs (spec §1–§3): a named set of member tasks started through `maho-task`, a per-team
//! parallel limit, messages delivered as follow-up runs (queued while a run is active), wait and
//! collect, stop, and team updates to the lead. Team model after the MIT pi-agent-teams leader
//! (members, direct messages, completion notices with progress counters, an "all done" notice);
//! the mapping onto non-interactive task children is mhc's own (spec §1).
use crate::panes::PaneObserver;
use crate::settings::TeamLimits;
use maho_task::{CancelToken, ChangeListener, SpawnRequest, TaskManager, TaskRecord, TaskStatus};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// `custom_type` of team updates sent to the lead.
pub const UPDATE_MESSAGE_TYPE: &str = "team-update";
/// Longest team or member name.
pub const MAX_NAME_LEN: usize = 32;
const POLL: Duration = Duration::from_millis(250);
const RESULT_PREVIEW_CHARS: usize = 500;
/// Version of the files written now. Version 1 does not say what the lead was told.
const FILE_VERSION: u32 = 2;

/// Called once with how a handed-over update ended: `Ok` when the lead session durably recorded it.
pub type UpdateDone = Box<dyn FnOnce(Result<(), String>) + Send>;
/// Hands one team update (text, message details) to the lead session.
pub type UpdateSender = Arc<dyn Fn(String, Value, UpdateDone) + Send + Sync>;

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `^[a-z0-9-]+$`, at most [`MAX_NAME_LEN`] characters.
///
/// # Errors
/// The name does not match.
pub fn validate_name(kind: &str, name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "Invalid {kind} name \"{name}\": use lowercase letters, digits and '-' (at most {MAX_NAME_LEN})"
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamStatus {
    Running,
    Settled,
    Stopped,
    TimedOut,
}

impl TeamStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Settled => "settled",
            Self::Stopped => "stopped",
            Self::TimedOut => "timed out",
        }
    }
    fn is_final(self) -> bool {
        matches!(self, Self::Stopped | Self::TimedOut)
    }
}

/// One member as persisted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberEntry {
    pub name: String,
    /// First line of the assignment.
    pub summary: String,
    /// Backing task (`None` while pending).
    pub task_id: Option<String>,
    /// Messages waiting for the current run to settle.
    #[serde(default)]
    pub queue: Vec<String>,
    #[serde(default)]
    pub stopped: bool,
    /// Highest run whose result the lead has: its update was recorded, or `team_wait` returned it.
    #[serde(default)]
    pub seen_run: u32,
    /// What went wrong outside the member's task (it never started, its messages were lost), until
    /// the lead was told.
    #[serde(default)]
    pub failure: Option<String>,
}

/// `teams/<name>.json` in the task state directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamFile {
    pub version: u32,
    pub name: String,
    #[serde(default)]
    pub context: Option<String>,
    /// The session that leads the team.
    #[serde(default)]
    pub owner_session: Option<String>,
    pub created_at_ms: u64,
    pub status: TeamStatus,
    /// How the team ended (every member finished, or the time limit), until the lead was told or
    /// collected the results.
    #[serde(default)]
    pub ended: Option<String>,
    pub members: Vec<MemberEntry>,
}

/// A member to start: its name and a background spawn request built with the `task` rules.
#[derive(Clone, Debug)]
pub struct MemberSpec {
    pub name: String,
    pub request: SpawnRequest,
}

/// Derived member state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberState {
    Pending,
    Active(TaskStatus),
    Idle(TaskStatus),
    Stopped,
}

impl MemberState {
    pub fn label(self) -> String {
        match self {
            Self::Pending => "pending".into(),
            Self::Active(status) => status.as_str().into(),
            Self::Idle(status) => format!("idle ({})", status.as_str()),
            Self::Stopped => "stopped".into(),
        }
    }
}

/// What one update tells the lead. Once the update is recorded, exactly this is no longer news.
#[derive(Clone, Debug, PartialEq, Eq)]
enum News {
    /// `member` settled its run `run`.
    Run { member: String, run: u32 },
    /// The [`MemberEntry::failure`] of `member`.
    Failure { member: String, text: String },
    /// The [`TeamFile::ended`] of the work given up to `change` ([`Inner::changes`]).
    Ended { change: u64 },
}

/// News with the text and details of its message.
type TeamUpdate = (News, String, Value);

/// News that is with the lead session but not recorded there yet.
struct Handed {
    news: News,
    /// The session refused it: the next [`retry_updates`] has it handed over again.
    refused: bool,
}

struct Inner {
    file: TeamFile,
    pending: VecDeque<(String, SpawnRequest)>,
    handed: Vec<Handed>,
    /// Times the lead gave the team more work, so that a late receipt for an earlier end does not
    /// count for the next one.
    changes: u64,
    /// Members covered by an in-progress `team_wait`.
    waiting: HashMap<String, usize>,
    created: Instant,
    /// A later team took this one's name, and with it the file.
    replaced: bool,
}

impl Inner {
    fn member(&self, name: &str) -> Option<&MemberEntry> {
        self.file.members.iter().find(|m| m.name == name)
    }

    fn member_mut(&mut self, name: &str) -> Option<&mut MemberEntry> {
        self.file.members.iter_mut().find(|m| m.name == name)
    }

    /// Whether a `team_wait` in progress returns `news` to the lead itself.
    fn covered(&self, news: &News) -> bool {
        let waited = |name: &str| self.waiting.get(name).is_some_and(|count| *count > 0);
        match news {
            News::Run { member, .. } | News::Failure { member, .. } => waited(member),
            News::Ended { .. } => self.file.members.iter().all(|m| waited(&m.name)),
        }
    }

    /// Records that the lead has `news`.
    fn told(&mut self, news: &News) {
        match news {
            News::Run { member, run } => {
                if let Some(entry) = self.member_mut(member) {
                    entry.seen_run = entry.seen_run.max(*run);
                }
            }
            News::Failure { member, text } => {
                if let Some(entry) = self.member_mut(member)
                    && entry.failure.as_ref() == Some(text)
                {
                    entry.failure = None;
                }
            }
            News::Ended { change } => {
                if *change == self.changes {
                    self.file.ended = None;
                }
            }
        }
    }
}

/// A live team (driven in this process).
pub struct Team {
    root: PathBuf,
    manager: Arc<TaskManager>,
    limits: TeamLimits,
    inner: Mutex<Inner>,
    wake: tokio::sync::Notify,
}

impl std::fmt::Debug for Team {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = lock(&self.inner);
        f.debug_struct("Team")
            .field("name", &inner.file.name)
            .field("status", &inner.file.status)
            .finish_non_exhaustive()
    }
}

type Key = (PathBuf, String);
static TEAMS: Mutex<Option<HashMap<Key, Arc<Team>>>> = Mutex::new(None);
/// The lead sessions attached to this process, by session id.
static LEADS: Mutex<Option<HashMap<String, Lead>>> = Mutex::new(None);

#[derive(Clone)]
struct Lead {
    sender: UpdateSender,
    /// Called when [`awaited`] may have changed.
    changed: ChangeListener,
}

/// The live teams that `session` leads.
fn led_by(session: &str) -> Vec<Arc<Team>> {
    lock(&TEAMS)
        .iter()
        .flat_map(|teams| teams.values())
        .filter(|team| lock(&team.inner).file.owner_session.as_deref() == Some(session))
        .cloned()
        .collect()
}

/// Sends the updates of every team `session` leads through `sender` from now on, starting with what
/// the session was not told while it had no sender or a refusing one. `changed` is called when
/// [`awaited`] may have changed.
pub fn attach_lead(session: &str, sender: UpdateSender, changed: ChangeListener) {
    lock(&LEADS)
        .get_or_insert_with(HashMap::new)
        .insert(session.to_owned(), Lead { sender, changed });
    retry_updates(session);
}

/// `session` left this process: its teams keep their news until it is attached again.
pub fn detach_lead(session: &str) {
    if let Some(leads) = lock(&LEADS).as_mut() {
        leads.remove(session);
    }
}

/// Has the teams of `session` hand over what is due now, with the updates it refused, except what it
/// collected with `team_wait` since.
pub fn retry_updates(session: &str) {
    for team in led_by(session) {
        lock(&team.inner).handed.retain(|handed| !handed.refused);
        team.wake.notify_one();
    }
}

/// One mark per team that `session` hears from again, with how far the team is: members are at work
/// or wait for a slot, or the session does not have all updates yet. None while the session is held:
/// nothing is sent then.
pub fn awaited(session: &str) -> Vec<String> {
    led_by(session)
        .iter()
        .filter(|team| !team.manager.is_held())
        .filter_map(|team| {
            let inner = lock(&team.inner);
            let (done, total, ..) = team.progress(&inner);
            let untold = team.untold(&inner).len();
            (done < total || untold > 0).then(|| format!("{}:{done}:{untold}", inner.file.name))
        })
        .collect()
}

/// Releases the members a `wait` covers when it returns or its future is dropped mid-wait, and wakes
/// the driver: what the wait did not return is news again.
struct WaitingGuard<'a> {
    team: &'a Team,
    members: Vec<String>,
}

impl Drop for WaitingGuard<'_> {
    fn drop(&mut self) {
        let mut inner = lock(&self.team.inner);
        for name in &self.members {
            if let Some(count) = inner.waiting.get_mut(name) {
                *count = count.saturating_sub(1);
            }
        }
        drop(inner);
        self.team.wake.notify_one();
    }
}

fn teams_dir(root: &Path) -> PathBuf {
    root.join("teams")
}

fn file_path(root: &Path, name: &str) -> PathBuf {
    teams_dir(root).join(format!("{name}.json"))
}

/// Reads `teams/<name>.json` of a state directory.
pub fn load_file(root: &Path, name: &str) -> Option<TeamFile> {
    serde_json::from_slice(&std::fs::read(file_path(root, name)).ok()?).ok()
}

/// Names of the teams of a state directory (live and persisted), sorted.
pub fn team_names(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(teams_dir(root))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .strip_suffix(".json")
                .map(str::to_owned)
        })
        .collect();
    if let Some(map) = lock(&TEAMS).as_ref() {
        names.extend(
            map.keys()
                .filter(|(r, _)| r == root)
                .map(|(_, n)| n.clone()),
        );
    }
    names.sort();
    names.dedup();
    names
}

fn tail_lines(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.trim_end().lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

fn preview(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max).collect();
    cut.push('…');
    cut
}

impl Team {
    /// Creates and starts a team (spec §2.1). Its updates go to the session that owns the members
    /// ([`attach_lead`]).
    ///
    /// # Errors
    /// Invalid names, too many or no members, an unfinished team of the same name, or a member that
    /// cannot be started.
    pub fn create(
        manager: Arc<TaskManager>,
        name: &str,
        context: Option<String>,
        members: Vec<MemberSpec>,
        limits: TeamLimits,
    ) -> Result<Arc<Self>, String> {
        validate_name("team", name)?;
        if members.is_empty() {
            return Err("A team needs at least one member".into());
        }
        if members.len() > limits.max_members {
            return Err(format!(
                "A team has at most {} members (task.team.max_members); got {}",
                limits.max_members,
                members.len()
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for member in &members {
            validate_name("member", &member.name)?;
            if !seen.insert(member.name.clone()) {
                return Err(format!("Duplicate member name \"{}\"", member.name));
            }
        }
        if let Some(existing) = Self::find(&manager, name, &limits) {
            let inner = lock(&existing.inner);
            if inner.file.status == TeamStatus::Running {
                return Err(format!(
                    "Team \"{name}\" is still running; stop it or pick another name"
                ));
            }
            if !existing.untold(&inner).is_empty() {
                return Err(format!(
                    "Team \"{name}\" has results you did not get yet; collect them with team_wait or pick another name"
                ));
            }
        }
        let file = TeamFile {
            version: FILE_VERSION,
            name: name.to_owned(),
            context: context.clone(),
            owner_session: members
                .first()
                .and_then(|member| member.request.owner_session.clone()),
            created_at_ms: maho_task::record::now_ms(),
            status: TeamStatus::Running,
            ended: None,
            members: members
                .iter()
                .map(|member| MemberEntry {
                    name: member.name.clone(),
                    summary: member
                        .request
                        .task
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .chars()
                        .take(120)
                        .collect(),
                    task_id: None,
                    queue: Vec::new(),
                    stopped: false,
                    seen_run: 0,
                    failure: None,
                })
                .collect(),
        };
        let pending = members
            .into_iter()
            .map(|member| {
                let mut request = member.request;
                request.name = Some(format!("{name}-{}", member.name));
                request.group = Some(name.to_owned());
                request.quiet = true;
                request.owner_kind = Some(maho_task::OwnerKind::Team);
                request.background = true;
                if request.context.is_none() {
                    request.context.clone_from(&context);
                }
                (member.name, request)
            })
            .collect();
        let team = Self::new(&manager, &limits, file, pending);
        {
            let mut inner = lock(&team.inner);
            team.start_pending(&mut inner);
            let members = &inner.file.members;
            if let Some(error) = members.iter().find_map(|m| m.failure.clone()) {
                // There will be no team to report the members that did start.
                for id in members.iter().filter_map(|m| m.task_id.as_deref()) {
                    manager.cancel(id);
                }
                return Err(error);
            }
        }
        let key = (team.root.clone(), name.to_owned());
        if let Some(earlier) = lock(&TEAMS)
            .get_or_insert_with(HashMap::new)
            .insert(key, Arc::clone(&team))
        {
            lock(&earlier.inner).replaced = true;
        }
        team.persist(&lock(&team.inner));
        team.drive();
        Ok(team)
    }

    fn new(
        manager: &Arc<TaskManager>,
        limits: &TeamLimits,
        file: TeamFile,
        pending: VecDeque<(String, SpawnRequest)>,
    ) -> Arc<Self> {
        Arc::new(Self {
            root: manager.state().root.clone(),
            manager: Arc::clone(manager),
            limits: limits.clone(),
            inner: Mutex::new(Inner {
                file,
                pending,
                handed: Vec::new(),
                changes: 0,
                waiting: HashMap::new(),
                created: Instant::now(),
                replaced: false,
            }),
            wake: tokio::sync::Notify::new(),
        })
    }

    /// The persisted team `name` as an ended lead process left it. Members nobody can report on any
    /// more are failures: those that process never started, and those whose task record is gone.
    fn load(manager: &TaskManager, name: &str) -> Option<TeamFile> {
        let mut file = load_file(&manager.state().root, name)?;
        let running = file.status == TeamStatus::Running;
        let untracked = file.version < FILE_VERSION;
        file.version = FILE_VERSION;
        for member in &mut file.members {
            let record = member.task_id.as_ref().and_then(|id| manager.get(id));
            if untracked {
                if file.owner_session.is_none() {
                    file.owner_session = record.as_ref().and_then(|r| r.owner_session.clone());
                }
                // A team that had ended had sent its updates. What a running one had sent is
                // unknown, so all of it is told.
                if !running {
                    member.seen_run = record.as_ref().map_or(1, |r| r.runs);
                }
            }
            let unreported = running || member.seen_run == 0;
            if member.stopped || record.is_some() || !unreported {
                continue;
            }
            member.failure = Some(match &member.task_id {
                None => format!(
                    "{} was never started: the session ended before a slot was free",
                    member.name
                ),
                Some(id) => format!(
                    "{} is gone: the record of task {id} was removed (task.ttl_ms), and with it any result you did not get",
                    member.name
                ),
            });
            member.queue.clear();
            member.stopped = true;
        }
        Some(file)
    }

    /// The live team `name` of `manager`'s state directory, else the persisted one when `wanted`
    /// accepts it, driven from now on.
    fn open(
        manager: &Arc<TaskManager>,
        name: &str,
        limits: &TeamLimits,
        wanted: impl FnOnce(&mut TeamFile) -> bool,
    ) -> Option<Arc<Self>> {
        let key = (manager.state().root.clone(), name.to_owned());
        // Held until the team is in the map: a second one would tell the lead everything twice.
        let mut teams = lock(&TEAMS);
        let teams = teams.get_or_insert_with(HashMap::new);
        if let Some(team) = teams.get(&key) {
            return Some(Arc::clone(team));
        }
        let mut file = Self::load(manager, name)?;
        if !wanted(&mut file) {
            return None;
        }
        let team = Self::new(manager, limits, file, VecDeque::new());
        teams.insert(key, Arc::clone(&team));
        team.drive();
        Some(team)
    }

    /// The live team `name` of `manager`'s state directory, else the persisted one.
    pub fn find(manager: &Arc<TaskManager>, name: &str, limits: &TeamLimits) -> Option<Arc<Self>> {
        Self::open(manager, name, limits, |_| true)
    }

    /// Drives the teams that `session` led in an ended process again, after
    /// `TaskManager::recover` settled or re-attached their members: the session hears what it was
    /// not told, and of runs that `task_send` starts on a member later.
    pub fn revive(manager: &Arc<TaskManager>, session: &str, limits: &TeamLimits) {
        for name in team_names(&manager.state().root) {
            Self::open(manager, &name, limits, |file| {
                // Version 1 files name their lead only through the task records, which may be gone.
                let lead = file.owner_session.get_or_insert_with(|| session.to_owned());
                lead.as_str() == session
            });
        }
    }

    /// Makes `session`, which gives the team work, its lead when the lead it had is not attached to
    /// this process.
    pub fn adopt(&self, session: &str) {
        let mut inner = lock(&self.inner);
        let attached = inner.file.owner_session.as_ref().is_some_and(|owner| {
            lock(&LEADS)
                .as_ref()
                .is_some_and(|leads| leads.contains_key(owner))
        });
        if !attached {
            inner.file.owner_session = Some(session.to_owned());
        }
    }

    pub fn name(&self) -> String {
        lock(&self.inner).file.name.clone()
    }

    pub fn file(&self) -> TeamFile {
        lock(&self.inner).file.clone()
    }

    fn persist(&self, inner: &Inner) {
        if inner.replaced {
            return;
        }
        let path = file_path(&self.root, &inner.file.name);
        let temp = path.with_extension("json.tmp");
        let saved = std::fs::create_dir_all(teams_dir(&self.root))
            .and_then(|()| std::fs::write(&temp, serde_json::to_vec_pretty(&inner.file)?))
            .and_then(|()| std::fs::rename(&temp, path));
        if let Err(error) = saved {
            maho_ext_api::diagnostic(&format!(
                "team {}: its state was not saved: {error}",
                inner.file.name
            ));
        }
    }

    fn record(&self, member: &MemberEntry) -> Option<TaskRecord> {
        member.task_id.as_ref().and_then(|id| self.manager.get(id))
    }

    fn state_of(&self, inner: &Inner, member: &MemberEntry) -> MemberState {
        if member.stopped {
            return MemberState::Stopped;
        }
        if inner.pending.iter().any(|(name, _)| *name == member.name) {
            return MemberState::Pending;
        }
        match self.record(member) {
            Some(record) if record.status.is_active() => MemberState::Active(record.status),
            Some(record) => MemberState::Idle(record.status),
            None => MemberState::Stopped,
        }
    }

    /// Starts pending members while the parallel limit allows; one that cannot be started is a
    /// failure to tell. Returns whether a member changed.
    fn start_pending(&self, inner: &mut Inner) -> bool {
        let mut active = inner
            .file
            .members
            .iter()
            .filter(|m| matches!(self.state_of(inner, m), MemberState::Active(_)))
            .count();
        let mut changed = false;
        while active < self.limits.max_parallel {
            let Some((name, request)) = inner.pending.pop_front() else {
                break;
            };
            let started = self.manager.start(request);
            let Some(member) = inner.member_mut(&name) else {
                continue;
            };
            match started {
                Ok(record) => {
                    member.task_id = Some(record.id);
                    active += 1;
                }
                Err(error) => {
                    member.failure = Some(format!("{name} could not be started: {error}"));
                    member.queue.clear();
                    member.stopped = true;
                }
            }
            changed = true;
        }
        changed
    }

    /// The lead gave the team more work: how it ended before is no longer news.
    fn mark_changed(inner: &mut Inner) {
        if !inner.file.status.is_final() {
            inner.file.status = TeamStatus::Running;
            inner.file.ended = None;
            inner.changes += 1;
        }
    }

    fn progress(&self, inner: &Inner) -> (usize, usize, usize, usize) {
        let (mut done, mut running, mut pending) = (0, 0, 0);
        for member in &inner.file.members {
            match self.state_of(inner, member) {
                MemberState::Idle(_) | MemberState::Stopped if member.queue.is_empty() => done += 1,
                MemberState::Pending => pending += 1,
                _ => running += 1,
            }
        }
        (done, inner.file.members.len(), running, pending)
    }

    /// One driver pass (spec §3): ends a team that ran too long, continues members with queued
    /// messages, starts pending members and notices when everyone is done. Returns whether everyone
    /// is.
    fn step(&self) -> bool {
        let late = {
            let inner = lock(&self.inner);
            inner.file.status == TeamStatus::Running
                && inner.created.elapsed() >= self.limits.max_wall_clock
        };
        if late {
            self.stop_members(None, TeamStatus::TimedOut);
        }
        let mut inner = lock(&self.inner);
        let mut changed = false;
        for index in 0..inner.file.members.len() {
            let member = inner.file.members[index].clone();
            let Some(id) = &member.task_id else {
                continue;
            };
            let active = || {
                self.manager
                    .get(id)
                    .is_some_and(|record| record.status.is_active())
            };
            if member.queue.is_empty() || active() {
                continue;
            }
            let resumed = self
                .manager
                .resume(id, Some(&member.queue.join("\n\n")), true);
            let entry = &mut inner.file.members[index];
            entry.queue.clear();
            if let Err(error) = resumed {
                entry.failure = Some(format!(
                    "could not deliver queued messages to {}: {error}",
                    member.name
                ));
            }
            changed = true;
        }
        changed |= self.start_pending(&mut inner);
        let (done, total, ..) = self.progress(&inner);
        let settled = done == total;
        if settled && inner.file.status == TeamStatus::Running {
            let succeeded = inner
                .file
                .members
                .iter()
                .filter(|m| self.state_of(&inner, m) == MemberState::Idle(TaskStatus::Completed))
                .count();
            inner.file.status = TeamStatus::Settled;
            inner.file.ended = Some(format!(
                "all {total} members finished ({succeeded} succeeded, {} failed). Use team_wait to collect the results.",
                total - succeeded
            ));
            changed = true;
        } else if !settled && inner.file.status == TeamStatus::Settled {
            // A member runs again without `message`: `task_send` went to its task.
            Self::mark_changed(&mut inner);
            changed = true;
        }
        if changed {
            self.persist(&inner);
        }
        settled
    }

    /// What the lead has not been told yet.
    fn untold(&self, inner: &Inner) -> Vec<News> {
        let mut news = Vec::new();
        for member in &inner.file.members {
            if let Some(text) = &member.failure {
                news.push(News::Failure {
                    member: member.name.clone(),
                    text: text.clone(),
                });
            }
            // With messages queued the member goes on at once: only its last run is news. That a
            // stopped member's run was cancelled, stopping it said.
            if member.queue.is_empty()
                && let Some(record) = self.record(member)
                && !record.status.is_active()
                && record.runs > member.seen_run
                && !(member.stopped && record.status == TaskStatus::Cancelled)
            {
                news.push(News::Run {
                    member: member.name.clone(),
                    run: record.runs,
                });
            }
        }
        if inner.file.ended.is_some() {
            news.push(News::Ended {
                change: inner.changes,
            });
        }
        news
    }

    /// The text and message details that tell `news` (spec §3.5).
    fn describe_news(&self, inner: &Inner, news: &News) -> Option<(String, Value)> {
        let team = &inner.file.name;
        match news {
            News::Run { member, run } => {
                let record = self.record(inner.member(member)?)?;
                let mut text = format!(
                    "[team {team}] {member} {} (task {}, run {run})",
                    record.status.as_str(),
                    record.id
                );
                let output = self.manager.state().read_output(&record.id);
                let shown = if output.trim().is_empty() {
                    record.error.unwrap_or_default()
                } else {
                    output
                };
                if !shown.trim().is_empty() {
                    text.push('\n');
                    text.push_str(&preview(&shown, RESULT_PREVIEW_CHARS));
                }
                let (done, total, running, pending) = self.progress(inner);
                text.push_str(&format!(
                    "\nProgress: {done}/{total} done ({running} running, {pending} pending)"
                ));
                let details = json!({"team": team, "member": member, "id": record.id, "status": record.status.as_str()});
                Some((text, details))
            }
            News::Failure { member, text } => {
                let event = match inner.member(member)?.task_id {
                    Some(_) => "delivery_failed",
                    None => "start_failed",
                };
                let details = json!({"team": team, "member": member, "event": event});
                Some((format!("[team {team}] {text}"), details))
            }
            News::Ended { .. } => {
                let event = match inner.file.status {
                    TeamStatus::TimedOut => "timed_out",
                    _ => "settled",
                };
                let details = json!({"team": team, "event": event});
                Some((
                    format!("[team {team}] {}", inner.file.ended.as_deref()?),
                    details,
                ))
            }
        }
    }

    /// The next update to hand over, noted as handed over.
    fn next_update(&self) -> Option<TeamUpdate> {
        let mut inner = lock(&self.inner);
        let news = self.untold(&inner).into_iter().find(|news| {
            !inner.covered(news) && !inner.handed.iter().any(|handed| handed.news == *news)
        })?;
        let (text, details) = self.describe_news(&inner, &news)?;
        inner.handed.push(Handed {
            news: news.clone(),
            refused: false,
        });
        Some((news, text, details))
    }

    /// Hands the lead session what is due, when that session is attached to this process and not
    /// held (task-integration.md §6): what it collects until then needs no update.
    fn hand_over(self: &Arc<Self>) {
        let owner = lock(&self.inner).file.owner_session.clone();
        let Some(lead) = owner.and_then(|owner| lock(&LEADS).as_ref()?.get(&owner).cloned()) else {
            return;
        };
        while !self.manager.is_held()
            && let Some((news, text, details)) = self.next_update()
        {
            let team = Arc::clone(self);
            (lead.sender)(
                text,
                details,
                Box::new(move |outcome| team.update_done(&news, outcome)),
            );
        }
        (lead.changed)();
    }

    /// The update about `news` was recorded in the lead session, or refused: then it stays news
    /// and waits for [`retry_updates`].
    fn update_done(&self, news: &News, outcome: Result<(), String>) {
        let mut inner = lock(&self.inner);
        match outcome {
            Ok(()) => {
                inner.handed.retain(|handed| handed.news != *news);
                inner.told(news);
                self.persist(&inner);
                self.wake.notify_one();
            }
            Err(error) => {
                maho_ext_api::diagnostic(&format!(
                    "team {}: the lead session refused an update, it is sent again later: {error}",
                    inner.file.name
                ));
                for handed in &mut inner.handed {
                    handed.refused |= handed.news == *news;
                }
            }
        }
    }

    /// Starts the driver. It polls while a member has something to do and otherwise sleeps until it
    /// is woken, also by a run that starts or settles on a member's task without the team.
    fn drive(self: &Arc<Self>) {
        let (name, woken) = (self.name(), Arc::downgrade(self));
        self.manager.set_change_listener(
            &maho_task::unique_listener_key("team"),
            Some(Arc::new(move |record: &TaskRecord| {
                if record.status != TaskStatus::Running
                    && record.group.as_deref() == Some(name.as_str())
                    && let Some(team) = woken.upgrade()
                {
                    team.wake.notify_one();
                }
            })),
        );
        let team = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                let settled = team.step();
                team.hand_over();
                if settled {
                    team.wake.notified().await;
                } else {
                    tokio::select! {
                        () = tokio::time::sleep(POLL) => {}
                        () = team.wake.notified() => {}
                    }
                }
            }
        });
    }

    fn select<'a>(&self, inner: &'a Inner, member: &str) -> Result<Vec<&'a MemberEntry>, String> {
        if member == "*" {
            return Ok(inner.file.members.iter().collect());
        }
        inner
            .file
            .members
            .iter()
            .find(|m| m.name == member)
            .map(|m| vec![m])
            .ok_or_else(|| {
                format!(
                    "Unknown member \"{member}\" of team {}. Members: {}",
                    inner.file.name,
                    inner
                        .file
                        .members
                        .iter()
                        .map(|m| m.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
    }

    /// Sends `message` to `member` (`*` = everyone) (spec §2.3); one line per member.
    ///
    /// # Errors
    /// Unknown or stopped member, empty message, or a resume that fails.
    pub fn message(&self, member: &str, message: &str) -> Result<Vec<String>, String> {
        let message = message.trim();
        if message.is_empty() {
            return Err("Missing required parameter: message".into());
        }
        let mut inner = lock(&self.inner);
        let names: Vec<String> = self
            .select(&inner, member)?
            .iter()
            .map(|m| m.name.clone())
            .collect();
        let mut lines = Vec::new();
        for name in names {
            let Some(index) = inner.file.members.iter().position(|m| m.name == name) else {
                continue;
            };
            let entry = inner.file.members[index].clone();
            match self.state_of(&inner, &entry) {
                MemberState::Stopped => {
                    if member == "*" {
                        lines.push(format!("{name}: stopped, not delivered"));
                        continue;
                    }
                    return Err(format!("Member \"{name}\" is stopped"));
                }
                MemberState::Idle(_) if entry.queue.is_empty() => {
                    let id = entry.task_id.clone().unwrap_or_default();
                    let record = self.manager.resume(&id, Some(message), true)?;
                    lines.push(format!(
                        "{name}: delivered (task {id}, run {} started)",
                        record.runs
                    ));
                }
                _ => {
                    inner.file.members[index].queue.push(message.to_owned());
                    lines.push(format!(
                        "{name}: queued ({} waiting for the current run to finish)",
                        inner.file.members[index].queue.len()
                    ));
                }
            }
        }
        Self::mark_changed(&mut inner);
        self.persist(&inner);
        drop(inner);
        self.wake.notify_one();
        Ok(lines)
    }

    fn stop_members(&self, member: Option<&str>, final_status: TeamStatus) -> Vec<String> {
        self.stop_members_with(member, final_status, |id| self.manager.try_cancel(id))
    }

    /// A member whose cancel is refused is not stopped: its line says why, and a later stop tries
    /// again.
    fn stop_members_with(
        &self,
        member: Option<&str>,
        final_status: TeamStatus,
        cancel: impl Fn(&str) -> Result<String, String>,
    ) -> Vec<String> {
        let mut inner = lock(&self.inner);
        let names: Vec<String> = match member {
            Some(member) => match self.select(&inner, member) {
                Ok(selected) => selected.iter().map(|m| m.name.clone()).collect(),
                Err(error) => return vec![error],
            },
            None => inner.file.members.iter().map(|m| m.name.clone()).collect(),
        };
        let mut lines = Vec::new();
        for name in names {
            let was_pending = inner.pending.iter().any(|(n, _)| *n == name);
            inner.pending.retain(|(n, _)| *n != name);
            let Some(index) = inner.file.members.iter().position(|m| m.name == name) else {
                continue;
            };
            let entry = inner.file.members[index].clone();
            inner.file.members[index].queue.clear();
            if entry.stopped {
                lines.push(format!("{name}: already stopped"));
                continue;
            }
            let stopped = if was_pending {
                Ok("not started".to_owned())
            } else {
                match self.record(&entry) {
                    Some(record) if record.status.is_active() => cancel(&record.id),
                    Some(record) => Ok(format!("idle ({})", record.status.as_str())),
                    None => Ok("no task".to_owned()),
                }
            };
            inner.file.members[index].stopped = stopped.is_ok();
            let line = stopped.unwrap_or_else(|refused| refused);
            lines.push(format!("{name}: {line}"));
        }
        // The time limit ends the team also when a member could not be stopped.
        if final_status == TeamStatus::TimedOut || inner.file.members.iter().all(|m| m.stopped) {
            inner.file.status = final_status;
        }
        if final_status == TeamStatus::TimedOut {
            inner.file.ended = Some(format!(
                "stopped after the wall-clock limit (task.team.max_wall_clock_minutes).\n{}",
                lines.join("\n")
            ));
        }
        self.persist(&inner);
        drop(inner);
        self.wake.notify_one();
        lines
    }

    /// Stops one member or all (spec §2.5); one line per member.
    pub fn stop(&self, member: Option<&str>) -> Vec<String> {
        self.stop_members(member, TeamStatus::Stopped)
    }

    fn all_done(&self, selected: &[String]) -> bool {
        let inner = lock(&self.inner);
        inner
            .file
            .members
            .iter()
            .filter(|m| selected.contains(&m.name))
            .all(|m| {
                m.queue.is_empty()
                    && matches!(
                        self.state_of(&inner, m),
                        MemberState::Idle(_) | MemberState::Stopped
                    )
            })
    }

    /// Waits for the selected members (all when `None`) and returns the summary line and their
    /// result envelopes (spec §2.4). The driver announces nothing this returned, and everything a
    /// cancelled wait did not return.
    ///
    /// # Errors
    /// Unknown member names, or `cancel`.
    pub async fn wait(
        &self,
        members: Option<Vec<String>>,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        let selected: Vec<String> = {
            let inner = lock(&self.inner);
            match members.filter(|m| !m.is_empty()) {
                Some(names) => {
                    for name in &names {
                        self.select(&inner, name)?;
                    }
                    names
                }
                None => inner.file.members.iter().map(|m| m.name.clone()).collect(),
            }
        };
        {
            let mut inner = lock(&self.inner);
            for name in &selected {
                *inner.waiting.entry(name.clone()).or_default() += 1;
            }
        }
        // Held until what this wait returns is marked as told below.
        let _waiting = WaitingGuard {
            team: self,
            members: selected.clone(),
        };
        let deadline = Instant::now() + timeout;
        let mut timed_out = false;
        loop {
            if cancel.is_cancelled() {
                return Err("aborted".into());
            }
            if self.all_done(&selected) {
                break;
            }
            if Instant::now() >= deadline {
                timed_out = true;
                break;
            }
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(100)) => {}
                () = cancel.cancelled() => {}
            }
        }
        let mut inner = lock(&self.inner);
        let mut done = 0;
        let mut failed = 0;
        let mut sections = Vec::new();
        for index in 0..inner.file.members.len() {
            let member = inner.file.members[index].clone();
            if !selected.contains(&member.name) {
                continue;
            }
            let state = self.state_of(&inner, &member);
            // Read after the state and before the text: a run that settles in between stays news.
            let settled = self
                .record(&member)
                .filter(|record| !record.status.is_active());
            match state {
                MemberState::Idle(TaskStatus::Completed) => done += 1,
                MemberState::Idle(_) => {
                    done += 1;
                    failed += 1;
                }
                MemberState::Stopped => done += 1,
                _ => {}
            }
            let entry = &mut inner.file.members[index];
            let mut body = match member
                .task_id
                .as_deref()
                .and_then(|id| self.manager.result_text(id))
            {
                Some(text) if !matches!(state, MemberState::Active(_)) => {
                    if let Some(record) = settled {
                        entry.seen_run = record.runs;
                    }
                    text
                }
                _ => format!("({} is {})", member.name, state.label()),
            };
            if let Some(failure) = entry.failure.take() {
                body = format!("{failure}\n{body}");
            }
            sections.push(format!("## {}\n{body}", member.name));
        }
        let mut summary = format!("team {}: {done}/{} done", inner.file.name, selected.len());
        if failed > 0 {
            summary.push_str(&format!(", {failed} failed"));
        }
        if timed_out {
            summary.push_str(&format!(
                ", timed out after {}",
                maho_task::summary::format_duration(
                    u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)
                )
            ));
        }
        let everyone = inner
            .file
            .members
            .iter()
            .all(|m| selected.contains(&m.name));
        if everyone && !timed_out {
            if inner.file.status == TeamStatus::Running {
                inner.file.status = TeamStatus::Settled;
            }
            let ended = inner.file.ended.take();
            if inner.file.status == TeamStatus::TimedOut
                && let Some(ended) = ended
            {
                summary.push_str(&format!("\nThe team {ended}"));
            }
        }
        self.persist(&inner);
        drop(inner);
        Ok(format!("{summary}\n\n{}", sections.join("\n\n")))
    }

    /// The member listing (spec §2.2).
    pub fn describe(&self, tail: usize, panes: Option<&PaneObserver>) -> String {
        let inner = lock(&self.inner);
        let file = &inner.file;
        let mut lines = vec![format!(
            "team {} ({}, {} members)",
            file.name,
            file.status.as_str(),
            file.members.len()
        )];
        for member in &file.members {
            let state = self.state_of(&inner, member);
            let record = self.record(member);
            let mut line = format!("- {}: {}", member.name, state.label());
            if let Some(id) = &member.task_id {
                line.push_str(&format!(", task {id}"));
            }
            if let Some(record) = &record {
                line.push_str(&format!(
                    ", agent {}, model {}, runs {}",
                    record.agent,
                    record.model.as_deref().unwrap_or("(default)"),
                    record.runs
                ));
            }
            if !member.queue.is_empty() {
                line.push_str(&format!(", messages {}", member.queue.len()));
            }
            if let (Some(panes), Some(id)) = (panes, &member.task_id) {
                if let Some(handle) = panes.pane_of(id) {
                    line.push_str(&format!(", pane {}", handle.id));
                } else if let Some(error) = panes.error_of(id) {
                    line.push_str(&format!(", pane unavailable ({error})"));
                }
            }
            line.push_str(&format!(" — {}", member.summary));
            lines.push(line);
            if tail > 0
                && let Some(id) = &member.task_id
            {
                let state = self.manager.state();
                let output = state.read_output(id);
                let text = if output.trim().is_empty() {
                    state.read_log_tail(id, 16_000)
                } else {
                    output
                };
                let shown = tail_lines(&text, tail);
                if !shown.is_empty() {
                    for row in shown.lines() {
                        lines.push(format!("    | {row}"));
                    }
                }
            }
        }
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_task::runner::BoxFuture;
    use maho_task::{
        ModelChoice, RunOutcome, RunSpec, StateDir, TaskManagerOptions, TaskRunner, TaskSettings,
        bundled_agents,
    };

    #[test]
    fn names_and_helpers() {
        assert!(validate_name("team", "a-1").is_ok());
        assert!(validate_name("team", "A").is_err());
        assert!(validate_name("team", "").is_err());
        assert!(validate_name("team", &"a".repeat(33)).is_err());
        assert_eq!(tail_lines("a\nb\nc\n", 2), "b\nc");
        assert_eq!(preview("abcdef", 3), "abc…");
    }

    /// A child that finishes at once.
    struct InstantRunner;

    impl TaskRunner for InstantRunner {
        fn run<'a>(
            &'a self,
            spec: &'a RunSpec,
            _cancel: CancelToken,
            on_start: Box<dyn FnOnce(Option<u32>) + Send + 'a>,
        ) -> BoxFuture<'a, RunOutcome> {
            on_start(None);
            Box::pin(async move {
                std::fs::write(&spec.output_path, format!("echo:{}", spec.prompt)).expect("output");
                RunOutcome {
                    exit_code: Some(0),
                    ..RunOutcome::default()
                }
            })
        }
    }

    fn manager(dir: &Path) -> Arc<TaskManager> {
        TaskManager::new(TaskManagerOptions {
            state: StateDir::new(dir.join("state")),
            settings: TaskSettings::default(),
            runner: Arc::new(InstantRunner) as Arc<dyn TaskRunner>,
            isolation: None,
            observers: Vec::new(),
            hooks: maho_lsp::hooks::HookChain::default(),
            depth: 0,
        })
    }

    fn member(dir: &Path, name: &str, task: &str) -> MemberSpec {
        MemberSpec {
            name: name.to_owned(),
            request: SpawnRequest {
                agent: bundled_agents().remove(0),
                task: task.to_owned(),
                context: None,
                name: None,
                choice: ModelChoice::default(),
                cwd: dir.to_path_buf(),
                background: true,
                isolated: false,
                group: None,
                pane: None,
                quiet: false,
                owner_session: None,
                root_session: None,
                owner_kind: None,
                options: Default::default(),
            },
        }
    }

    /// Nothing is awaited before the last stop, so the member's run is still active at each one.
    #[tokio::test]
    async fn a_member_that_could_not_be_stopped_is_stopped_by_the_next_try() {
        let dir = tempfile::tempdir().expect("tmp");
        let team = Team::create(
            manager(dir.path()),
            "crew",
            None,
            vec![member(dir.path(), "a", "work")],
            TeamLimits::default(),
        )
        .expect("create");
        let refuse = |_: &str| Err("refused".to_owned());

        let lines = team.stop_members_with(None, TeamStatus::Stopped, refuse);
        assert_eq!(lines, ["a: refused"]);
        assert!(!team.file().members[0].stopped);
        assert_eq!(team.file().status, TeamStatus::Running);

        let lines = team.stop(None);
        assert!(lines[0].starts_with("a: Cancelling"), "{lines:?}");
        assert!(team.file().members[0].stopped);
        assert_eq!(team.file().status, TeamStatus::Stopped);
    }

    /// The time limit is final, or the team would run into it again and again.
    #[tokio::test]
    async fn the_time_limit_ends_a_team_with_a_member_that_goes_on() {
        let dir = tempfile::tempdir().expect("tmp");
        let team = Team::create(
            manager(dir.path()),
            "crew",
            None,
            vec![member(dir.path(), "a", "work")],
            TeamLimits::default(),
        )
        .expect("create");
        team.stop_members_with(None, TeamStatus::TimedOut, |_| Err("refused".to_owned()));
        assert_eq!(team.file().status, TeamStatus::TimedOut);
        assert!(!team.file().members[0].stopped);
    }
}
