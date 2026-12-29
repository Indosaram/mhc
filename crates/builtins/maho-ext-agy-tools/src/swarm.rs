//! The swarm: named workers around one message board. The board is a file every member's process
//! shares; the coordinator's process alone starts, wakes, switches and ends workers, and does so
//! for a worker that adds helpers of its own.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
    time::{Duration, Instant},
};

use maho_ai::utils::abort::AbortSignal;
use maho_ext_api::{ExtensionContext, ExtensionRuntime};
use maho_gateway::message::InboxWake;
use maho_task::{TaskManager, TaskScope, TaskStatus, control};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    child::{Assignment, Seat},
    models::{Models, full_name},
    output::{Priority, system_message},
    subagents::{Launch, Subagents, ended},
    tasks::{Tasks, go_json},
};

pub const COORDINATOR: &str = "coordinator";
const WORKER_INSTRUCTIONS: &str = include_str!("swarm_worker.md");
/// The group recorded on every worker.
const SWARM_GROUP: &str = "agy-swarm";
const WORKER_TOOLS: [&str; 12] = [
    "read_file",
    "run_command",
    "manage_task",
    "schedule",
    "write_file",
    "edit_file",
    "search_web",
    "run_workflow",
    "swarm",
    "post_message",
    "read_board",
    "swarm_wait",
];
const NAME_LIMIT: usize = 24;
const DEFAULT_READ: usize = 20;
/// How often a board is looked at when no file event arrives.
const FALLBACK: Duration = Duration::from_secs(1);
/// How long a worker waits for the coordinator's process to carry out its request.
const REPLY_LIMIT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct Park {
    since: u64,
    /// Whether any post wakes the member, not only one that names it.
    all: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct Member {
    name: String,
    /// The member that added it.
    added_by: String,
    /// `provider/id`, and the name shown for it.
    model: String,
    display: String,
    /// The model its background task runs on from its next wake on, when that changed.
    next_model: Option<String>,
    /// The background task that runs it.
    task: Option<String>,
    working: bool,
    killed: bool,
    last_read: u64,
    last_post: Option<(u64, String)>,
    park: Option<Park>,
    /// The newest post it was already woken for.
    woken: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Post {
    seq: u64,
    agent: String,
    text: String,
    time: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    request_id: String,
}

/// What a worker asks the coordinator's process to do.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Request {
    id: String,
    by: String,
    args: SwarmArgs,
    #[serde(default)]
    taken: bool,
    #[serde(default)]
    reply: Option<Result<String, String>>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct Board {
    title: String,
    posts: Vec<Post>,
    members: Vec<Member>,
    requests: Vec<Request>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SwarmArgs {
    action: String,
    name: Option<String>,
    n: Option<usize>,
    model: Option<String>,
    all: Option<bool>,
    brief: Option<String>,
    tasks: Option<Vec<String>>,
    workspace: Option<String>,
    fork: Option<String>,
    title: Option<String>,
}

#[derive(Deserialize)]
struct PostArgs {
    text: String,
}

#[derive(Deserialize)]
struct ReadArgs {
    limit: Option<usize>,
    seqs: Option<Vec<u64>>,
    since: Option<u64>,
    #[serde(default)]
    status: bool,
}

#[derive(Deserialize)]
struct WaitArgs {
    since: u64,
    mentions_only: Option<bool>,
}

/// What the coordinator's process starts and wakes workers with.
#[derive(Clone)]
struct Host {
    scope: TaskScope,
    models: Models,
    transcript: Option<PathBuf>,
}

pub struct Swarm {
    me: String,
    dir: Mutex<PathBuf>,
    host: Mutex<Option<Host>>,
    tasks: Arc<Tasks>,
    subagents: Arc<Subagents>,
    /// The board being watched, by its directory.
    watched: Mutex<Option<PathBuf>>,
    /// Whether the user started the current turn, which then owes them an answer.
    answering: Mutex<bool>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn parse<T: serde::de::DeserializeOwned>(args: Value) -> Result<T, String> {
    serde_json::from_value(args).map_err(|error| format!("invalid arguments: {error}"))
}

/// The model's own name, without the provider mhc reaches it through.
fn short_name(model: &str) -> &str {
    model.split_once('/').map_or(model, |(_, id)| id)
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_')
}

/// Whether `text` calls on `name`: by its name, by its group's (`parser` for `parser-2`), or @all.
/// The names a post calls on.
fn called(text: &str) -> impl Iterator<Item = &str> {
    text.split('@').skip(1).filter_map(|rest| {
        let end = rest.find(|c| !is_name_char(c)).unwrap_or(rest.len());
        Some(&rest[..end]).filter(|name| !name.is_empty())
    })
}

/// Whether a member hears a name: its own, its group's, or everyone's.
fn answers_to(member: &str, name: &str) -> bool {
    let group = member
        .rsplit_once('-')
        .filter(|(_, copy)| !copy.is_empty() && copy.bytes().all(|b| b.is_ascii_digit()))
        .map(|(group, _)| group);
    name == "all" || name == member || Some(name) == group
}

fn mentions(text: &str, member: &str) -> bool {
    called(text).any(|name| answers_to(member, name))
}

fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("name is required".into());
    }
    if name == "all" {
        return Err(format!(
            "{name:?} is the broadcast token: a worker named it would be woken by every post and could never be addressed alone"
        ));
    }
    if !name.chars().all(is_name_char) || !name.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        return Err(format!(
            "name {name:?} must be lowercase letters, digits, - or _, starting with a letter or digit, so that @{name} addresses it"
        ));
    }
    if name.len() > NAME_LIMIT {
        return Err(format!(
            "name {name:?} is longer than {NAME_LIMIT} characters; name a worker after its job"
        ));
    }
    if name.starts_with("coordinator-") {
        return Err(
            "names starting with \"coordinator-\" are reserved for coordinators; name a worker after its job"
                .into(),
        );
    }
    if name == COORDINATOR {
        return Err(format!(
            "{name:?} is the root conversation's roster name and cannot be given to a worker"
        ));
    }
    Ok(())
}

impl Board {
    fn head(&self) -> u64 {
        self.posts.last().map_or(0, |post| post.seq)
    }

    fn member(&self, name: &str) -> Option<&Member> {
        self.members.iter().find(|member| member.name == name)
    }

    fn member_mut(&mut self, name: &str) -> Option<&mut Member> {
        self.members.iter_mut().find(|member| member.name == name)
    }

    /// A warning for each name in a post that reaches no one.
    fn unheard(&self, text: &str) -> Vec<String> {
        let mut warnings = Vec::new();
        for name in called(text) {
            let mut addressed = self
                .members
                .iter()
                .filter(|member| answers_to(&member.name, name))
                .peekable();
            let reason = if addressed.peek().is_none() {
                "unknown"
            } else if addressed.all(|member| member.killed) {
                "killed"
            } else {
                continue;
            };
            let warning = format!("`@{name}` addressed nobody ({reason} member)");
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
        warnings
    }

    fn known(&self, name: &str) -> Result<&Member, String> {
        self.member(name)
            .ok_or_else(|| format!("no swarm member named {name:?}"))
    }

    fn post(&mut self, agent: &str, text: String, kind: Option<&str>) -> u64 {
        let before = self.head();
        let seq = before + 1;
        let time = jiff::Zoned::now().strftime("%Y-%m-%d %H:%M:%S").to_string();
        self.posts.push(Post {
            seq,
            agent: agent.to_owned(),
            text,
            time: time.clone(),
            kind: kind.map(str::to_owned),
            request_id: uuid::Uuid::new_v4().to_string(),
        });
        if let Some(member) = self.member_mut(agent) {
            // Its own post counts as read only when it had read everything before it.
            if member.last_read == before {
                member.last_read = seq;
            }
            member.last_post = Some((seq, time));
        }
        seq
    }

    /// The newest post that wakes `member`, when one arrived since it parked.
    fn wakes(&self, member: &Member) -> Option<u64> {
        if member.killed || member.working {
            return None;
        }
        let park = member.park.unwrap_or(Park {
            since: member.last_read,
            all: false,
        });
        let since = park.since.max(member.woken);
        self.posts
            .iter()
            .rev()
            .take_while(|post| post.seq > since)
            .find(|post| {
                post.agent != member.name && (park.all || mentions(&post.text, &member.name))
            })
            .map(|post| post.seq)
    }

    fn state(member: &Member) -> &'static str {
        match (member.killed, member.working) {
            (true, _) => "killed",
            (false, true) => "working",
            (false, false) => "waiting",
        }
    }

    fn status(&self) -> String {
        let members: Vec<Value> = self
            .members
            .iter()
            .map(|member| {
                let mut row = json!({
                    "name": member.name,
                    "role": if member.name == COORDINATOR { COORDINATOR } else { "worker" },
                    "model": short_name(&member.model),
                });
                if !member.display.is_empty() {
                    row["model_display_name"] = json!(member.display);
                }
                row["state"] = json!(Self::state(member));
                row["killed"] = json!(member.killed);
                row["last_read_seq"] = json!(member.last_read);
                if let Some((seq, time)) = &member.last_post {
                    row["last_post_seq"] = json!(seq);
                    row["last_post_time"] = json!(time);
                }
                row
            })
            .collect();
        let mut status = json!({});
        if !self.title.is_empty() {
            status["title"] = json!(self.title);
        }
        status["board"] = json!("local");
        status["head"] = json!(self.head());
        status["tail_from_seq"] = json!(1);
        status["members"] = json!(members);
        go_json(&status)
    }

    fn roster(&self) -> String {
        let mut text = format!(
            "head: #{} (tail_from_seq: #1)\n| member | state | parked on | read | last post |\n|---|---|---|---|---|\n",
            self.head()
        );
        for member in &self.members {
            let parked = match member.park {
                Some(park) if Self::state(member) == "waiting" => format!(
                    "{} after #{}",
                    if park.all { "any message" } else { "mentions" },
                    park.since
                ),
                _ => "—".to_owned(),
            };
            let last = member
                .last_post
                .as_ref()
                .map_or_else(|| "—".to_owned(), |(seq, time)| format!("#{seq} {time}"));
            text.push_str(&format!(
                "| {} | {} | {parked} | #{} | {last} |\n",
                member.name,
                Self::state(member),
                member.last_read
            ));
        }
        text
    }
}

fn load(dir: &Path) -> io::Result<Board> {
    match fs::read(dir.join("board.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Board::default()),
        Err(error) => Err(error),
    }
}

/// Runs `edit` on the board alone among all its members, then saves it if `edit` succeeded and
/// changed it (the watcher wakes on each save).
fn with_board<T>(
    dir: &Path,
    edit: impl FnOnce(&mut Board) -> Result<T, String>,
) -> Result<T, String> {
    let failed = |error: io::Error| format!("open swarm board: {error}");
    fs::create_dir_all(dir).map_err(failed)?;
    let guard = fs::File::create(dir.with_extension("lock")).map_err(failed)?;
    guard.lock().map_err(failed)?;
    let mut board = load(dir).map_err(failed)?;
    let before = serde_json::to_vec(&board).map_err(|error| failed(error.into()))?;
    let result = edit(&mut board)?;
    let after = serde_json::to_vec(&board).map_err(|error| failed(error.into()))?;
    if before != after {
        let draft = dir.join("board.json.new");
        fs::write(&draft, after)
            .and_then(|()| fs::rename(&draft, dir.join("board.json")))
            .map_err(failed)?;
    }
    Ok(result)
}

impl Swarm {
    pub fn new(seat: Option<Seat>, tasks: Arc<Tasks>, subagents: Arc<Subagents>) -> Self {
        let (me, dir) = seat.map_or_else(
            || (COORDINATOR.to_owned(), PathBuf::new()),
            |seat| (seat.name, seat.board),
        );
        Self {
            me,
            dir: Mutex::new(dir),
            host: Mutex::new(None),
            tasks,
            subagents,
            watched: Mutex::new(None),
            answering: Mutex::new(false),
        }
    }

    fn coordinates(&self) -> bool {
        self.me == COORDINATOR
    }

    fn dir(&self) -> PathBuf {
        lock(&self.dir).clone()
    }

    /// Whether this conversation has a board, and so the tools to use it.
    pub fn active(&self) -> bool {
        self.dir().join("board.json").is_file()
    }

    /// Whether the session of `ctx` already has a board from an earlier run.
    pub fn active_for(&self, ctx: &ExtensionContext) -> bool {
        self.tasks.bind(ctx);
        self.active() || self.coordinates() && self.tasks.dir().join("swarm/board.json").is_file()
    }

    /// Points the coordinator at its session's board and resumes looking after its workers.
    pub fn attach(self: &Arc<Self>, ctx: &ExtensionContext) -> Result<(), String> {
        if !self.coordinates() {
            return Ok(());
        }
        *lock(&self.dir) = self.tasks.dir().join("swarm");
        *lock(&self.host) = Some(Host {
            scope: self.subagents.scope(ctx)?,
            models: Models::of(ctx),
            transcript: ctx.session_manager.session_file().map(Path::to_path_buf),
        });
        if self.active() {
            self.watch()?;
        }
        Ok(())
    }

    fn host(&self) -> Result<Host, String> {
        lock(&self.host)
            .clone()
            .ok_or_else(|| "no swarm yet; only the coordinator can start one".to_owned())
    }

    /// Marks this member's turn as begun; returns what it must be told about the board.
    pub fn turn_started(&self, by_user: bool) -> Option<String> {
        *lock(&self.answering) = by_user;
        if !self.active() {
            return None;
        }
        let told = with_board(&self.dir(), |board| {
            let head = board.head();
            let Some(member) = board.member_mut(&self.me) else {
                return Ok(None);
            };
            member.working = true;
            member.park = None;
            Ok((head > member.last_read).then_some((head, member.last_read)))
        });
        match told {
            Ok(unread) => unread.map(|(head, read)| {
                format!(
                    "[board] the latest message is #{head} (you have read up to #{read}). Read anything you have missed, and wait for messages when you have nothing left to do."
                )
            }),
            Err(error) => {
                maho_ext_api::diagnostic(&format!("agy swarm: {error}"));
                None
            }
        }
    }

    /// Parks the coordinator; a worker is parked once its process has ended.
    pub fn turn_ended(&self) {
        *lock(&self.answering) = false;
        if self.coordinates() && self.active() {
            let parked = with_board(&self.dir(), |board| {
                if let Some(member) = board.member_mut(COORDINATOR) {
                    member.working = false;
                }
                Ok(())
            });
            if let Err(error) = parked {
                maho_ext_api::diagnostic(&format!("agy swarm: {error}"));
            }
        }
    }

    pub fn post_message(&self, args: Value) -> Result<String, String> {
        let args: PostArgs = parse(args)?;
        let (seq, warnings) = with_board(&self.dir(), |board| {
            let warnings = board.unheard(&args.text);
            Ok((board.post(&self.me, args.text, None), warnings))
        })?;
        let mut posted = json!({"status": "posted", "seq": seq});
        if !warnings.is_empty() {
            posted["warnings"] = json!(warnings);
        }
        Ok(go_json(&posted))
    }

    pub fn read_board(&self, args: Value) -> Result<String, String> {
        let args: ReadArgs = parse(args)?;
        with_board(&self.dir(), |board| {
            if args.status {
                return Ok(board.roster());
            }
            let limit = args.limit.filter(|n| *n > 0).unwrap_or(DEFAULT_READ);
            let posts: Vec<&Post> = match (&args.seqs, args.since) {
                (Some(seqs), _) => board
                    .posts
                    .iter()
                    .filter(|post| seqs.contains(&post.seq))
                    .collect(),
                (None, Some(since)) => board
                    .posts
                    .iter()
                    .filter(|post| post.seq > since)
                    .take(limit)
                    .collect(),
                (None, None) => board
                    .posts
                    .iter()
                    .skip(board.posts.len().saturating_sub(limit))
                    .collect(),
            };
            let read = posts
                .last()
                .filter(|_| args.seqs.is_none())
                .map(|post| post.seq);
            let text = go_json(&json!({"messages": posts, "head": board.head()}));
            if let (Some(read), Some(member)) = (read, board.member_mut(&self.me)) {
                member.last_read = member.last_read.max(read);
            }
            Ok(text)
        })
    }

    /// Parks this member. `true` with the text when the turn ends here.
    pub fn wait(&self, args: Value) -> Result<(String, bool), String> {
        let args: WaitArgs = parse(args)?;
        let answers = self.coordinates() && *lock(&self.answering);
        if answers {
            self.tasks.tell("[swarm] swarm_wait ends the turn without sending a visible reply to the user. Answer the user directly and end your turn without calling swarm_wait — ending your turn already parks you on the board.");
        }
        let all = args.mentions_only == Some(false);
        let since = with_board(&self.dir(), |board| {
            let head = board.head();
            let member = board
                .member_mut(&self.me)
                .ok_or("this conversation is not a member of the swarm")?;
            let since = args.since.max(member.last_read).min(head);
            member.park = Some(Park { since, all });
            Ok(since)
        })?;
        let what = if all {
            "any message"
        } else {
            "a message that calls on you by name, or on @all"
        };
        Ok((
            format!("Waiting for {what} posted after #{since}."),
            !answers,
        ))
    }

    pub async fn run(
        self: &Arc<Self>,
        runtime: &ExtensionRuntime,
        ctx: &ExtensionContext,
        signal: Option<AbortSignal>,
        args: Value,
    ) -> Result<String, String> {
        let args: SwarmArgs = parse(args)?;
        if !matches!(
            args.action.as_str(),
            "status" | "models" | "add" | "model" | "kill" | "title"
        ) {
            return Err(format!(
                "unknown action {:?}: want one of status, models, add, model, kill, title",
                args.action
            ));
        }
        self.attach(ctx)?;
        if args.action == "status" {
            return if self.active() {
                with_board(&self.dir(), |board| Ok(board.status()))
            } else {
                Ok(go_json(
                    &json!({"status": "no swarm yet; add a worker to start one"}),
                ))
            };
        }
        let own_model = args.model.clone().filter(|_| {
            args.action == "model"
                && args
                    .name
                    .as_deref()
                    .is_none_or(|name| name.is_empty() || name == self.me)
        });
        let swarm = Arc::clone(self);
        let reply = tokio::task::spawn_blocking(move || {
            if swarm.coordinates() {
                swarm.carry_out(COORDINATOR, args)
            } else {
                swarm.ask_coordinator(args, signal.as_ref())
            }
        })
        .await
        .map_err(|error| error.to_string())??;
        if let Some(wanted) = own_model {
            self.switch_session(runtime, &Models::of(ctx), &wanted)
                .await?;
        }
        Ok(reply)
    }

    /// Runs this session on the model the board now has it on, from the next step on.
    async fn switch_session(
        &self,
        runtime: &ExtensionRuntime,
        models: &Models,
        wanted: &str,
    ) -> Result<(), String> {
        let name = resolve(models, wanted)?;
        let model = models
            .all()
            .iter()
            .find(|model| full_name(model) == name)
            .cloned()
            .ok_or_else(|| format!("unknown model {wanted:?}"))?;
        let id = model.id.clone();
        let actions = runtime.session_actions().map_err(|error| error.message)?;
        if !actions
            .set_session_model(model)
            .await
            .map_err(|error| error.message)?
        {
            return Err(format!("no credentials for model {id:?}"));
        }
        let then = if self.coordinates() {
            "Continue coordinating the swarm from where you left off."
        } else {
            "If your assignment is unfinished, carry on with it where you left off; otherwise call swarm_wait."
        };
        self.tasks
            .tell(&format!("You switched to the model {id}. {then}"));
        Ok(())
    }

    fn ask_coordinator(
        &self,
        args: SwarmArgs,
        signal: Option<&AbortSignal>,
    ) -> Result<String, String> {
        let dir = self.dir();
        let id = uuid::Uuid::new_v4().to_string();
        let wake = InboxWake::watch(&dir);
        with_board(&dir, |board| {
            board.requests.push(Request {
                id: id.clone(),
                by: self.me.clone(),
                args,
                taken: false,
                reply: None,
            });
            Ok(())
        })?;
        let deadline = Instant::now() + REPLY_LIMIT;
        loop {
            let over = Instant::now() >= deadline || signal.is_some_and(AbortSignal::aborted);
            let reply = with_board(&dir, |board| {
                let Some(at) = board.requests.iter().position(|request| request.id == id) else {
                    return Err("the swarm request was lost".into());
                };
                let answered = board.requests[at].reply.is_some();
                Ok((answered || over).then(|| board.requests.remove(at).reply))
            })?;
            match reply {
                Some(Some(reply)) => return reply,
                Some(None) => return Err("the coordinator did not answer the swarm request".into()),
                None => wake.wait(FALLBACK),
            }
        }
    }

    /// One action other than `status`, for member `by`, in the coordinator's process.
    fn carry_out(self: &Arc<Self>, by: &str, args: SwarmArgs) -> Result<String, String> {
        match args.action.as_str() {
            "models" => self.models(args.all == Some(true)),
            "title" => {
                if by != COORDINATOR {
                    return Err("only the coordinator may do this".into());
                }
                let title = args
                    .title
                    .filter(|title| !title.trim().is_empty())
                    .ok_or("title is required")?;
                let host = self.host()?;
                with_board(&self.dir(), |board| {
                    self.seat_coordinator(board, &host);
                    board.title.clone_from(&title);
                    Ok(())
                })?;
                self.watch()?;
                Ok(go_json(&json!({"status": "titled", "title": title})))
            }
            "add" => self.add(by, args),
            "kill" => self.kill(by, args.name.as_deref()),
            _ => self.switch(by, args),
        }
    }

    fn seat_coordinator(&self, board: &mut Board, host: &Host) {
        let model = host.scope.parent_model().unwrap_or_default().to_owned();
        let display = host.models.display(&model);
        if let Some(member) = board.member_mut(COORDINATOR) {
            (member.model, member.display) = (model, display);
            return;
        }
        board.members.insert(
            0,
            Member {
                name: COORDINATOR.into(),
                model,
                display,
                working: true,
                ..Member::default()
            },
        );
    }

    fn models(&self, all: bool) -> Result<String, String> {
        let host = self.host()?;
        let mut models: Vec<_> = if all {
            host.models.all().iter().collect()
        } else {
            host.models.own().collect()
        };
        models.sort_by(|a, b| a.id.cmp(&b.id));
        models.dedup_by(|a, b| a.id == b.id);
        let names: serde_json::Map<String, Value> = models
            .iter()
            .map(|model| (model.id.clone(), json!(model.name)))
            .collect();
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        Ok(go_json(&json!({"models": ids, "display_names": names})))
    }

    fn add(self: &Arc<Self>, by: &str, args: SwarmArgs) -> Result<String, String> {
        let host = self.host()?;
        let brief = args
            .brief
            .filter(|brief| !brief.trim().is_empty())
            .ok_or("brief is required: a worker starts fresh and does nothing without one")?;
        let base = args.name.unwrap_or_default();
        check_name(&base)?;
        let slices = args.tasks.unwrap_or_default();
        let count = if slices.is_empty() {
            args.n.unwrap_or(1).max(1)
        } else {
            slices.len()
        };
        let names: Vec<String> = if count == 1 && slices.is_empty() {
            vec![base.clone()]
        } else {
            (1..=count).map(|k| format!("{base}-{k}")).collect()
        };
        for name in &names {
            check_name(name)?;
        }
        let workspace = args.workspace.filter(|workspace| workspace != "inherit");
        if let Some(other) = workspace
            .as_deref()
            .filter(|workspace| !matches!(*workspace, "share" | "branch"))
        {
            return Err(format!(
                "workspace must be inherit, share or branch, got {other:?}"
            ));
        }
        let starting = !self.active();
        let wanted = args.model.filter(|model| !model.is_empty());
        // Reserves the names and posts the brief in one step, so no other add can take them.
        let (seq, model, forked) = with_board(&self.dir(), |board| {
            self.seat_coordinator(board, &host);
            if let Some(taken) = names.iter().find(|name| board.member(name).is_some()) {
                return Err(format!("the swarm already has a member named {taken:?}"));
            }
            let forked = args
                .fork
                .as_deref()
                .filter(|name| !name.is_empty())
                .map(|name| {
                    board.member(name).cloned().ok_or_else(|| {
                        format!("cannot fork {name:?}: no swarm member with that name")
                    })
                })
                .transpose()?;
            let model = match &wanted {
                Some(model) => resolve(&host.models, model)?,
                None => board.known(by)?.model.clone(),
            };
            let mut text = format!("@{base} {brief}");
            if !slices.is_empty() {
                text.push_str("\n\nAssigned slices:");
                for (name, slice) in names.iter().zip(&slices) {
                    text.push_str(&format!("\n- @{name}: {slice}"));
                }
            }
            let seq = board.post(by, text, Some("brief"));
            for name in &names {
                board.members.push(Member {
                    name: name.clone(),
                    added_by: by.to_owned(),
                    model: model.clone(),
                    display: host.models.display(&model),
                    working: true,
                    last_read: seq,
                    woken: seq,
                    ..Member::default()
                });
            }
            Ok((seq, model, forked))
        })?;
        self.watch()?;
        let mut ids = Vec::new();
        for (index, name) in names.iter().enumerate() {
            let mut assignment = brief.clone();
            if let Some(slice) = slices.get(index) {
                assignment.push_str("\n\n");
                assignment.push_str(slice);
            }
            let text = format!(
                "You have just started. Your assignment (recorded on the board as #{seq} for @{name}):\n\n{assignment}"
            );
            match self.start(
                &host,
                name,
                text,
                &model,
                workspace.clone(),
                forked.as_ref(),
            ) {
                Ok(id) => ids.push(id),
                Err(error) => {
                    // The names that never started are free again.
                    with_board(&self.dir(), |board| {
                        board
                            .members
                            .retain(|member| !names[index..].contains(&member.name));
                        Ok(())
                    })?;
                    return Err(format!("failed to start worker {name:?}: {error}"));
                }
            }
        }
        let mut note = format!(
            "The brief is on the board as #{seq}, where every member of the swarm can read it."
        );
        if starting {
            note.push_str(" post_message, read_board and swarm_wait are not available until your next turn. Add the rest of the workers, then end your turn: a post that names @coordinator wakes you, so brief each worker to post to @coordinator when it is done.");
        }
        note.push_str(" There is no live board to open here, so don't point the user at one.");
        let mut result = json!({"status": "added"});
        if names.len() == 1 && slices.is_empty() {
            result["name"] = json!(names[0]);
        } else {
            result["names"] = json!(names);
        }
        result["model"] = json!(short_name(&model));
        let display = host.models.display(&model);
        if !display.is_empty() {
            result["model_display_name"] = json!(display);
        }
        if names.len() == 1 && slices.is_empty() {
            result["conversation_id"] = json!(ids[0]);
        } else {
            result["conversation_ids"] = json!(ids);
        }
        result["note"] = json!(note);
        Ok(go_json(&result))
    }

    /// Starts one worker and returns its conversation id.
    fn start(
        self: &Arc<Self>,
        host: &Host,
        name: &str,
        text: String,
        model: &str,
        workspace: Option<String>,
        forked: Option<&Member>,
    ) -> Result<String, String> {
        let dir = self.dir();
        let own = host.scope.session_id();
        let assignment = Assignment {
            seat: Some(Seat {
                board: dir.clone(),
                name: name.to_owned(),
            }),
            tools: Some(WORKER_TOOLS.map(str::to_owned).to_vec()),
            finish: None,
        };
        let mut request = self.subagents.request(
            &host.scope,
            &self.tasks,
            Launch {
                type_name: "self".into(),
                role: name.to_owned(),
                prompt: system_message(own, Priority::High, &text),
                workspace,
                model: Some(model.to_owned()),
                assignment: Some((
                    self.tasks
                        .dir()
                        .join("assignments")
                        .join(format!("swarm-{name}.json")),
                    assignment,
                )),
            },
        )?;
        request.group = Some(SWARM_GROUP.into());
        request.agent.system_prompt = WORKER_INSTRUCTIONS.trim_end().replace("{name}", name);
        let manager = host.scope.manager();
        if let Some(source) = forked {
            let id = uuid::Uuid::new_v4().to_string();
            copy_history(host, &manager, source, &id)?;
            request.task = format!("{}\n\n{}", fork_note(name, source), request.task);
            request.options.session_id = Some(id);
        }
        let record = manager.start(request)?;
        with_board(&dir, |board| {
            if let Some(member) = board.member_mut(name) {
                member.task = Some(record.id.clone());
            }
            Ok(())
        })?;
        Ok(record.session_id)
    }

    fn kill(&self, by: &str, name: Option<&str>) -> Result<String, String> {
        let name = name.unwrap_or_default();
        let host = self.host()?;
        let task = with_board(&self.dir(), |board| {
            let member = board.known(name)?;
            managed(member, by, "kill")?;
            if name == COORDINATOR {
                return Err("the coordinator is this conversation and cannot be killed".into());
            }
            Ok(member.task.clone())
        })?;
        if let Some(task) = task {
            host.scope.manager().try_cancel(&task)?;
        }
        with_board(&self.dir(), |board| {
            if let Some(member) = board.member_mut(name) {
                (member.killed, member.working, member.park) = (true, false, None);
            }
            Ok(())
        })?;
        Ok(go_json(&json!({"status": "killed", "name": name})))
    }

    fn switch(&self, by: &str, args: SwarmArgs) -> Result<String, String> {
        let host = self.host()?;
        let name = args
            .name
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| by.to_owned());
        let wanted = args.model.filter(|model| !model.is_empty());
        // An unknown model is reported before an unknown member.
        let wanted = wanted
            .map(|model| resolve(&host.models, &model))
            .transpose()?;
        let model = with_board(&self.dir(), |board| {
            let member = board.known(&name)?;
            if name != by {
                managed(member, by, "model")?;
            }
            if member.killed {
                return Err(format!(
                    "{name:?} was killed and cannot be revived; add a new worker instead"
                ));
            }
            let model = match &wanted {
                Some(model) => model.clone(),
                None if name == by => {
                    return Err("model is required when switching your own model".into());
                }
                None => board.known(by)?.model.clone(),
            };
            if member.working && name != by {
                return Err(format!(
                    "worker {name:?} is mid-turn; switch its model once status shows it waiting"
                ));
            }
            let display = host.models.display(&model);
            if let Some(member) = board.member_mut(&name) {
                // A member that switches itself does so at once in `run`; its task still has to be
                // told what to run on when it is next woken.
                member.next_model = (name != COORDINATOR).then(|| model.clone());
                (member.model, member.display) = (model.clone(), display);
            }
            Ok(model)
        })?;
        let mut result = json!({"status": "switched", "name": name, "model": short_name(&model)});
        let display = host.models.display(&model);
        if !display.is_empty() {
            result["model_display_name"] = json!(display);
        }
        Ok(go_json(&result))
    }

    /// Looks after the board on a thread of its own until this session lets go of the swarm.
    fn watch(self: &Arc<Self>) -> Result<(), String> {
        let dir = self.dir();
        if !self.coordinates() || lock(&self.watched).as_ref() == Some(&dir) {
            return Ok(());
        }
        fs::create_dir_all(&dir).map_err(|error| format!("open swarm board: {error}"))?;
        *lock(&self.watched) = Some(dir.clone());
        let wake = InboxWake::watch(&dir);
        let weak: Weak<Self> = Arc::downgrade(self);
        std::thread::Builder::new()
            .name("agy-swarm".into())
            .spawn(move || {
                while let Some(swarm) = weak.upgrade() {
                    if lock(&swarm.watched).as_ref() != Some(&dir) {
                        return;
                    }
                    if let Err(error) = swarm.look_after(&dir) {
                        maho_ext_api::diagnostic(&format!("agy swarm: {error}"));
                    }
                    drop(swarm);
                    wake.wait(FALLBACK);
                }
            })
            .map(drop)
            .map_err(|error| format!("cannot watch the swarm board: {error}"))
    }

    /// Stops looking after the board; its workers end with the session's other tasks.
    pub fn detach(&self) {
        *lock(&self.watched) = None;
        let host = lock(&self.host).take();
        let (Some(host), true) = (host, self.coordinates() && self.active()) else {
            return;
        };
        let running = with_board(&self.dir(), |board| {
            Ok(board
                .members
                .iter()
                .filter(|member| member.working)
                .filter_map(|member| member.task.clone())
                .collect::<Vec<_>>())
        });
        for task in running.unwrap_or_default() {
            if let Err(error) = host.scope.manager().try_cancel(&task) {
                maho_ext_api::diagnostic(&format!("agy swarm: {error}"));
            }
        }
    }

    fn look_after(self: &Arc<Self>, dir: &Path) -> Result<(), String> {
        let host = self.host()?;
        let manager = host.scope.manager();
        let workers = with_board(dir, |board| {
            Ok(board
                .members
                .iter()
                .filter(|member| member.working && !member.killed)
                .filter_map(|member| {
                    Some((member.name.clone(), manager.get(member.task.as_deref()?)?))
                })
                .collect::<Vec<_>>())
        })?;
        let over: Vec<_> = workers
            .into_iter()
            .filter(|(_, record)| !record.status.is_active())
            .collect();
        let (requests, wakes) = with_board(dir, |board| {
            for (name, _) in &over {
                if let Some(member) = board.member_mut(name) {
                    member.working = false;
                }
            }
            let mut requests = Vec::new();
            for request in board.requests.iter_mut().filter(|request| !request.taken) {
                request.taken = true;
                requests.push(request.clone());
            }
            let due: Vec<(String, u64)> = board
                .members
                .iter()
                .filter_map(|member| Some((member.name.clone(), board.wakes(member)?)))
                .collect();
            let mut wakes = Vec::new();
            for (name, seq) in due {
                if let Some(member) = board.member_mut(&name) {
                    member.woken = seq;
                    member.working = name != COORDINATOR;
                    let model = member.next_model.take();
                    wakes.push((name, seq, member.task.clone(), model));
                }
            }
            Ok((requests, wakes))
        })?;
        for (_, record) in &over {
            if record.status != TaskStatus::Completed && record.status != TaskStatus::Cancelled {
                self.tasks
                    .notify("system", Priority::High, &ended(record, ""));
            }
        }
        for request in requests {
            let reply = self.carry_out(&request.by, request.args);
            with_board(dir, |board| {
                if let Some(asked) = board.requests.iter_mut().find(|r| r.id == request.id) {
                    asked.reply = Some(reply);
                }
                Ok(())
            })?;
        }
        for (name, seq, task, model) in wakes {
            let text = format!("[swarm] new board message #{seq}");
            let Some(task) = task else {
                self.tasks.notify("system", Priority::High, &text);
                continue;
            };
            let woken = model
                .map_or(Ok(()), |model| manager.set_model(&task, &model))
                .and_then(|()| {
                    let outcome = control::send(
                        &manager,
                        &host.scope.caller(),
                        &task,
                        &system_message("system", Priority::High, &text),
                        false,
                    );
                    if outcome.is_error() || outcome.kind == "not_continuable" {
                        Err(outcome.text)
                    } else {
                        Ok(())
                    }
                });
            if let Err(error) = woken {
                with_board(dir, |board| {
                    if let Some(member) = board.member_mut(&name) {
                        member.working = false;
                    }
                    Ok(())
                })?;
                self.tasks.notify(
                    "system",
                    Priority::High,
                    &format!("[swarm] @{name} could not be woken for #{seq}: {error}"),
                );
            }
        }
        let at_work = with_board(dir, |board| {
            Ok(board
                .members
                .iter()
                .filter(|member| member.working && !member.killed)
                .filter_map(|member| manager.get(member.task.as_deref()?))
                .collect::<Vec<_>>())
        })?;
        self.tasks.set_agents(SWARM_GROUP, at_work.iter());
        Ok(())
    }
}

fn managed(member: &Member, by: &str, action: &str) -> Result<(), String> {
    if by == COORDINATOR || member.added_by == by {
        return Ok(());
    }
    Err(format!(
        "you may {action} only the workers you added, not {}; ask @{COORDINATOR} on the board",
        member.name
    ))
}

/// The `provider/id` of a model the user or the model named.
fn resolve(models: &Models, wanted: &str) -> Result<String, String> {
    models.find(wanted).ok_or_else(|| {
        let mut ids: Vec<&str> = models.all().iter().map(|model| model.id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        format!("unknown model {wanted:?}: name one of {}", ids.join(", "))
    })
}

/// Puts a copy of `source`'s conversation where the child with session `id` will open it.
fn copy_history(
    host: &Host,
    manager: &TaskManager,
    source: &Member,
    id: &str,
) -> Result<(), String> {
    let sessions = manager.state().sessions_dir();
    let from = match &source.task {
        None => host.transcript.clone(),
        Some(task) => manager
            .get(task)
            .and_then(|record| maho_task::steering::session_file(&sessions, &record.session_id)),
    }
    .ok_or_else(|| {
        format!(
            "cannot fork {:?}: its conversation is not saved",
            source.name
        )
    })?;
    let failed = |error: io::Error| format!("cannot fork {:?}: {error}", source.name);
    let text = fs::read_to_string(&from).map_err(failed)?;
    let (header, rest) = text.split_once('\n').unwrap_or((text.as_str(), ""));
    let mut header: Value =
        serde_json::from_str(header).map_err(|error| failed(io::Error::other(error)))?;
    header["id"] = json!(id);
    header["parentSession"] = json!(from);
    fs::create_dir_all(&sessions).map_err(failed)?;
    fs::write(
        sessions.join(format!("fork_{id}.jsonl")),
        format!("{header}\n{rest}"),
    )
    .map_err(failed)
}

fn fork_note(name: &str, source: &Member) -> String {
    let of = &source.name;
    if source.killed {
        format!(
            "You are @{name}. Everything before this turn is @{of}'s memory, copied when you were started. @{of} has been killed and is no longer running, so plans in that history are not automatic assignments to you, and anything @{of} was part-way through stopped when it was killed. Follow your assignment in this turn and coordinate on the board."
        )
    } else {
        format!(
            "You are @{name}. Everything before this turn is @{of}'s memory, copied when you were started, and @{of} is still working with its own copy — so the plans in it are not assignments to you, and anything it was part-way through it is still doing. Follow your assignment in this turn, coordinate on the board, and do not repeat @{of}'s work."
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn board() -> Board {
        let mut board = Board::default();
        for name in [COORDINATOR, "echo", "parser-1"] {
            board.members.push(Member {
                name: name.into(),
                ..Member::default()
            });
        }
        board
    }

    fn woken(board: &Board) -> Vec<&str> {
        board
            .members
            .iter()
            .filter(|member| board.wakes(member).is_some())
            .map(|member| member.name.as_str())
            .collect()
    }

    #[test]
    fn a_post_wakes_whom_it_names() {
        for (text, expected) in [
            ("@echo hi", vec!["echo"]),
            ("@parser split it", vec!["parser-1"]),
            ("(@parser-1)", vec!["parser-1"]),
            ("@echoes and echo", vec![]),
            ("@all stop", vec!["echo", "parser-1"]),
        ] {
            let mut board = board();
            board.post(COORDINATOR, text.into(), None);
            assert_eq!(woken(&board), expected, "{text}");
        }
    }

    #[test]
    fn a_working_or_killed_member_is_left_alone_and_a_free_one_hears_everything() {
        let mut board = board();
        board.members[0].working = true;
        board.members[1].killed = true;
        board.members[2].park = Some(Park {
            since: 0,
            all: true,
        });
        board.post("echo", "landed, @coordinator".into(), None);
        assert_eq!(woken(&board), ["parser-1"]);
        board.members[2].woken = 1;
        assert!(woken(&board).is_empty());
    }

    #[test]
    fn a_post_that_names_no_living_member_says_so() {
        let mut board = board();
        board.members[1].killed = true;
        assert_eq!(
            board.unheard("@echo and @nobody, @parser and @all"),
            [
                "`@echo` addressed nobody (killed member)",
                "`@nobody` addressed nobody (unknown member)"
            ]
        );
    }

    #[test]
    fn a_name_is_refused_in_agys_words() {
        for (name, error) in [
            ("", "name is required"),
            (
                "coordinator-x",
                "names starting with \"coordinator-\" are reserved for coordinators; name a worker after its job",
            ),
            (
                "abcdefghijklmnopqrstuvwxyz",
                "name \"abcdefghijklmnopqrstuvwxyz\" is longer than 24 characters; name a worker after its job",
            ),
        ] {
            assert_eq!(
                check_name(name).as_ref().err().map(String::as_str),
                Some(error)
            );
        }
    }

    #[test]
    fn a_post_reads_the_board_only_up_to_what_its_author_had_read() {
        let mut board = board();
        board.post("echo", "one".into(), None);
        board.post(COORDINATOR, "two".into(), None);
        assert_eq!(board.member("echo").map(|m| m.last_read), Some(1));
        assert_eq!(board.member(COORDINATOR).map(|m| m.last_read), Some(0));
    }

    #[test]
    fn names_that_cannot_be_addressed_are_refused() {
        assert!(check_name("flaky-test").is_ok());
        for name in ["", "all", "Echo", "-a", "coordinator", "coordinator-2"] {
            assert!(check_name(name).is_err(), "{name:?}");
        }
        assert!(check_name(&"a".repeat(25)).is_err());
    }
}
