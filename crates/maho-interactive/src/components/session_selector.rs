//! Port of components/session-selector.ts.
//!
//! senpi's SessionInfo/SessionTreeNode come from core/session-manager.ts (plan todo 21); the
//! search module carries the same field subset, and this component builds its own display tree from
//! parentSessionPath. Session loading and deletion are host callbacks, so the todo-35 mode owns
//! the filesystem and trash integration.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};

use maho_core::paths::{canonicalize_path, shorten_path_in};
use maho_core::session_summary_cache::clear_session_summary_cache;
use maho_tui::components::input::{Input, InputOptions};
use maho_tui::components::text::Text;
use maho_tui::keybindings::KeybindingsManager;
use maho_tui::tui::{Component, Focusable};
use maho_tui::utils::{truncate_to_width, visible_width};

use super::keybinding_hints::{key_hint, key_text};
use super::session_selector_search::{
    NameFilter, SessionInfo, SessionSearchText, SortMode, filter_and_sort_sessions_with_text,
    get_session_search_text, has_session_name,
};
use super::theme_selector::dynamic_border;
use crate::theme::theme::{Theme, ThemeBg, ThemeColor};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionScope {
    Current,
    All,
}

/// senpi's SessionListProgress: `(loaded, total, rows)`, where `rows` holds only the rows finished
/// since the previous publication (senpi passes the sorted cumulative list).
pub type SessionListProgress<'a> = &'a mut dyn FnMut(usize, usize, Option<Vec<SessionInfo>>);
/// senpi's SessionsLoader.
pub type SessionsLoader =
    Box<dyn FnMut(Option<SessionListProgress<'_>>) -> Vec<SessionInfo> + Send>;

pub type SessionPathHandler = Box<dyn FnMut(&str)>;
pub type VoidHandler = Box<dyn FnMut()>;
pub type BoolHandler = Box<dyn FnMut(bool)>;
pub type OptionalPathHandler = Box<dyn FnMut(Option<&str>)>;

enum LoadUpdate {
    Progress {
        scope: SessionScope,
        seq: Option<u64>,
        loaded: usize,
        total: usize,
        rows: Option<Vec<LoadedSession>>,
    },
    Finished {
        scope: SessionScope,
        seq: Option<u64>,
        sessions: Vec<LoadedSession>,
    },
}

/// A loaded row and its [`SessionSearchText`] carrier.
// PERF-DIVERGENCE(components/session-selector-search.ts): upstream builds each session's search
// text and its lower-cased copy on the UI thread when it filters; the loader thread builds both as
// rows are published, so the first search keystroke only matches.
#[derive(Clone)]
struct LoadedSession {
    info: SessionInfo,
    search_text: SessionSearchText,
}

impl LoadedSession {
    fn new(info: SessionInfo) -> Self {
        let search_text = SessionSearchText::new(get_session_search_text(&info));
        Self { info, search_text }
    }
}

fn loaded_sessions(sessions: Vec<SessionInfo>) -> Vec<LoadedSession> {
    sessions.into_iter().map(LoadedSession::new).collect()
}

/// UI-thread shared handle to a loaded row so cloning between the selector cache and `SessionList`
/// bumps `Rc` counts instead of deep-cloning every session's text on each progressive update.
#[derive(Clone)]
struct UiLoadedSession {
    info: Rc<SessionInfo>,
    search_text: Rc<SessionSearchText>,
}

impl From<LoadedSession> for UiLoadedSession {
    fn from(session: LoadedSession) -> Self {
        Self {
            info: Rc::new(session.info),
            search_text: Rc::new(session.search_text),
        }
    }
}

fn ui_loaded_sessions(sessions: Vec<LoadedSession>) -> Vec<UiLoadedSession> {
    sessions.into_iter().map(UiLoadedSession::from).collect()
}

fn idle_loader() -> SessionsLoader {
    Box::new(|_progress| Vec::new())
}

fn spawn_session_load(work: impl FnOnce() + Send + 'static) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        drop(handle.spawn_blocking(work));
        return;
    }
    drop(std::thread::spawn(work));
}

std::thread_local! {
    static NEXT_LOAD_FINISHED: RefCell<Option<Sender<()>>> = const { RefCell::new(None) };
}

/// One-shot test seam for the next [`SessionSelectorComponent::load_scope`].
///
/// `tx` is sent on the loader thread after that load's result is queued and before the
/// loader thread exits. Render after `recv` to apply it. Production frames drain in
/// `render` / `handle_input` and do not arm this.
pub fn arm_session_load_finished(tx: Sender<()>) {
    NEXT_LOAD_FINISHED.with(|slot| *slot.borrow_mut() = Some(tx));
}

fn take_load_finished_hook() -> Option<Sender<()>> {
    NEXT_LOAD_FINISHED.with(|slot| slot.borrow_mut().take())
}

/// senpi's formatSessionDate: a compact relative age.
pub fn format_session_date(modified_ms: i64, now_ms: i64) -> String {
    let diff_ms = (now_ms - modified_ms).max(0);
    let diff_mins = diff_ms / 60_000;
    let diff_hours = diff_ms / 3_600_000;
    let diff_days = diff_ms / 86_400_000;
    if diff_mins < 1 {
        "now".to_owned()
    } else if diff_mins < 60 {
        format!("{diff_mins}m")
    } else if diff_hours < 24 {
        format!("{diff_hours}h")
    } else if diff_days < 7 {
        format!("{diff_days}d")
    } else if diff_days < 30 {
        format!("{}w", diff_days / 7)
    } else if diff_days < 365 {
        format!("{}mo", diff_days / 30)
    } else {
        format!("{}y", diff_days / 365)
    }
}

/// Process time in epoch milliseconds (senpi reads new Date()).
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as i64)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSelectorStatusMessage {
    pub is_error: bool,
    pub message: String,
}

/// senpi's SessionSelectorHeader.
pub struct SessionSelectorHeader {
    theme: Theme,
    scope: SessionScope,
    sort_mode: SortMode,
    name_filter: NameFilter,
    loading: bool,
    load_progress: Option<(usize, usize)>,
    show_path: bool,
    confirming_delete_path: Option<String>,
    status_message: Option<SessionSelectorStatusMessage>,
    show_rename_hint: bool,
}

impl SessionSelectorHeader {
    pub fn new(
        theme: &Theme,
        scope: SessionScope,
        sort_mode: SortMode,
        name_filter: NameFilter,
    ) -> Self {
        Self {
            theme: theme.clone(),
            scope,
            sort_mode,
            name_filter,
            loading: false,
            load_progress: None,
            show_path: false,
            confirming_delete_path: None,
            status_message: None,
            show_rename_hint: false,
        }
    }

    pub fn set_scope(&mut self, scope: SessionScope) {
        self.scope = scope;
    }

    pub fn set_sort_mode(&mut self, sort_mode: SortMode) {
        self.sort_mode = sort_mode;
    }

    pub fn set_name_filter(&mut self, name_filter: NameFilter) {
        self.name_filter = name_filter;
    }

    pub fn set_loading(&mut self, loading: bool) {
        self.loading = loading;
        // Progress is scoped to the current load; clear whenever the loading state is set.
        self.load_progress = None;
    }

    pub fn set_progress(&mut self, loaded: usize, total: usize) {
        self.load_progress = Some((loaded, total));
    }

    pub fn set_show_path(&mut self, show_path: bool) {
        self.show_path = show_path;
    }

    pub fn set_show_rename_hint(&mut self, show: bool) {
        self.show_rename_hint = show;
    }

    pub fn set_confirming_delete_path(&mut self, path: Option<String>) {
        self.confirming_delete_path = path;
    }

    pub fn set_status_message(&mut self, message: Option<SessionSelectorStatusMessage>) {
        self.status_message = message;
    }
}

impl Component for SessionSelectorHeader {
    fn render(&mut self, width: usize) -> Vec<String> {
        let title = match self.scope {
            SessionScope::Current => "Resume Session (Current Folder)",
            SessionScope::All => "Resume Session (All)",
        };
        let left_text = self.theme.bold(title);

        let sort_label = match self.sort_mode {
            SortMode::Threaded => "Threaded",
            SortMode::Recent => "Recent",
            SortMode::Relevance => "Fuzzy",
        };
        let sort_text = format!(
            "{}{}",
            self.theme.fg(ThemeColor::Muted, "Sort: "),
            self.theme.fg(ThemeColor::Accent, sort_label)
        );
        let name_label = match self.name_filter {
            NameFilter::All => "All",
            NameFilter::Named => "Named",
        };
        let name_text = format!(
            "{}{}",
            self.theme.fg(ThemeColor::Muted, "Name: "),
            self.theme.fg(ThemeColor::Accent, name_label)
        );

        let scope_text = if self.loading {
            let progress_text = match self.load_progress {
                Some((loaded, total)) => format!("{loaded}/{total}"),
                None => "...".to_owned(),
            };
            format!(
                "{}{}",
                self.theme.fg(ThemeColor::Muted, "○ Current Folder | "),
                self.theme
                    .fg(ThemeColor::Accent, &format!("Loading {progress_text}"))
            )
        } else {
            match self.scope {
                SessionScope::Current => format!(
                    "{}{}",
                    self.theme.fg(ThemeColor::Accent, "◉ Current Folder"),
                    self.theme.fg(ThemeColor::Muted, " | ○ All")
                ),
                SessionScope::All => format!(
                    "{}{}",
                    self.theme.fg(ThemeColor::Muted, "○ Current Folder | "),
                    self.theme.fg(ThemeColor::Accent, "◉ All")
                ),
            }
        };

        let right_text = truncate_to_width(
            &format!("{scope_text}  {name_text}  {sort_text}"),
            width,
            "",
            false,
        );
        let available_left = width
            .saturating_sub(visible_width(&right_text))
            .saturating_sub(1);
        let left = truncate_to_width(&left_text, available_left, "", false);
        let spacing = width
            .saturating_sub(visible_width(&left))
            .saturating_sub(visible_width(&right_text));

        let (hint_line1, hint_line2) = if self.confirming_delete_path.is_some() {
            let confirm_hint = format!(
                "Delete session? {} · {}",
                key_hint("tui.select.confirm", "confirm", &self.theme),
                key_hint("tui.select.cancel", "cancel", &self.theme)
            );
            (
                self.theme.fg(
                    ThemeColor::Error,
                    &truncate_to_width(&confirm_hint, width, "…", false),
                ),
                String::new(),
            )
        } else if let Some(status) = &self.status_message {
            let color = if status.is_error {
                ThemeColor::Error
            } else {
                ThemeColor::Accent
            };
            (
                self.theme.fg(
                    color,
                    &truncate_to_width(&status.message, width, "…", false),
                ),
                String::new(),
            )
        } else {
            let path_state = if self.show_path { "(on)" } else { "(off)" };
            let sep = self.theme.fg(ThemeColor::Muted, " · ");
            let hint1 = format!(
                "{}{}{}",
                key_hint("tui.input.tab", "scope", &self.theme),
                sep,
                self.theme
                    .fg(ThemeColor::Muted, "re:<pattern> regex · \"phrase\" exact")
            );
            let mut hint2_parts = vec![
                key_hint("app.session.toggleSort", "sort", &self.theme),
                key_hint("app.session.toggleNamedFilter", "named", &self.theme),
                key_hint("app.session.delete", "delete", &self.theme),
                key_hint(
                    "app.session.togglePath",
                    &format!("path {path_state}"),
                    &self.theme,
                ),
            ];
            if self.show_rename_hint {
                hint2_parts.push(key_hint("app.session.rename", "rename", &self.theme));
            }
            let hint2 = hint2_parts.join(&sep);
            (
                truncate_to_width(&hint1, width, "…", false),
                truncate_to_width(&hint2, width, "…", false),
            )
        };

        vec![
            format!("{left}{}{right_text}", " ".repeat(spacing)),
            hint_line1,
            hint_line2,
        ]
    }

    fn invalidate(&mut self) {}
}

/// A session tree node for hierarchical display.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionTreeNode {
    pub session: Rc<SessionInfo>,
    pub children: Vec<SessionTreeNode>,
    pub latest_activity: i64,
}

/// Flattened node for display with tree structure info.
#[derive(Debug, Clone, PartialEq)]
pub struct FlatSessionNode {
    pub session: Rc<SessionInfo>,
    pub depth: usize,
    pub is_last: bool,
    /// For each ancestor level, whether there are more siblings after it.
    pub ancestor_continues: Vec<bool>,
}

/// Build a tree from sessions based on parentSessionPath; roots sorted by modified desc.
pub fn build_session_tree(sessions: &[SessionInfo]) -> Vec<SessionTreeNode> {
    let sessions: Vec<Rc<SessionInfo>> = sessions.iter().cloned().map(Rc::new).collect();
    let sessions: Vec<&Rc<SessionInfo>> = sessions.iter().collect();
    build_session_tree_with(&sessions, &canonicalize_path)
}

/// [`build_session_tree`] over borrowed sessions, resolving canonical paths through `canonical`.
fn build_session_tree_with(
    sessions: &[&Rc<SessionInfo>],
    canonical: &dyn Fn(&str) -> String,
) -> Vec<SessionTreeNode> {
    // First session wins for a duplicated canonical path, as senpi's linear lookup does.
    let mut index_by_key: HashMap<String, usize> = HashMap::with_capacity(sessions.len());
    let mut nodes: Vec<Option<SessionTreeNode>> = Vec::with_capacity(sessions.len());
    for (index, session) in sessions.iter().enumerate() {
        index_by_key
            .entry(canonical(session.path.as_str()))
            .or_insert(index);
        nodes.push(Some(SessionTreeNode {
            session: Rc::clone(session),
            children: Vec::new(),
            latest_activity: session.modified_ms,
        }));
    }

    let mut children_by_parent: std::collections::BTreeMap<usize, Vec<usize>> =
        std::collections::BTreeMap::new();
    let mut roots: Vec<usize> = Vec::new();
    for (index, session) in sessions.iter().enumerate() {
        let parent_key = session.parent_session_path.as_deref().map(canonical);
        match parent_key.and_then(|key| index_by_key.get(&key).copied()) {
            Some(parent) => children_by_parent.entry(parent).or_default().push(index),
            None => roots.push(index),
        }
    }

    // Every session has at most one parent, so each node is taken at most once.
    fn build(
        index: usize,
        nodes: &mut [Option<SessionTreeNode>],
        children_by_parent: &std::collections::BTreeMap<usize, Vec<usize>>,
    ) -> Option<SessionTreeNode> {
        let mut node = nodes.get_mut(index)?.take()?;
        node.children = children_by_parent
            .get(&index)
            .map(|children| {
                children
                    .iter()
                    .filter_map(|child| build(*child, nodes, children_by_parent))
                    .collect()
            })
            .unwrap_or_default();
        node.latest_activity = node
            .children
            .iter()
            .fold(node.session.modified_ms, |latest, child| {
                latest.max(child.latest_activity)
            });
        Some(node)
    }

    fn sort_nodes(nodes: &mut [SessionTreeNode]) {
        nodes.sort_by_key(|node| std::cmp::Reverse(node.latest_activity));
        for node in nodes.iter_mut() {
            sort_nodes(&mut node.children);
        }
    }

    let mut tree: Vec<SessionTreeNode> = roots
        .iter()
        .filter_map(|root| build(*root, &mut nodes, &children_by_parent))
        .collect();
    sort_nodes(&mut tree);
    tree
}

/// Flatten a tree into a display list with tree structure metadata.
pub fn flatten_session_tree(roots: &[SessionTreeNode]) -> Vec<FlatSessionNode> {
    flatten_session_tree_owned(roots.to_vec())
}

/// [`flatten_session_tree`] that moves each session out of the tree instead of cloning it.
fn flatten_session_tree_owned(roots: Vec<SessionTreeNode>) -> Vec<FlatSessionNode> {
    fn walk(
        node: SessionTreeNode,
        depth: usize,
        ancestor_continues: &[bool],
        is_last: bool,
        result: &mut Vec<FlatSessionNode>,
    ) {
        result.push(FlatSessionNode {
            session: node.session,
            depth,
            is_last,
            ancestor_continues: ancestor_continues.to_vec(),
        });
        let child_count = node.children.len();
        for (index, child) in node.children.into_iter().enumerate() {
            let child_is_last = index == child_count - 1;
            // Only show a continuation line for non-root ancestors.
            let continues = depth > 0 && !is_last;
            let mut next = ancestor_continues.to_vec();
            next.push(continues);
            walk(child, depth + 1, &next, child_is_last, result);
        }
    }

    let mut result = Vec::new();
    let root_count = roots.len();
    for (index, root) in roots.into_iter().enumerate() {
        walk(root, 0, &[], index == root_count - 1, &mut result);
    }
    result
}

fn canonical_session_paths(sessions: &[Rc<SessionInfo>]) -> HashMap<String, String> {
    let mut canonical = HashMap::new();
    extend_canonical_session_paths(&mut canonical, sessions);
    canonical
}

fn extend_canonical_session_paths(
    canonical: &mut HashMap<String, String>,
    sessions: &[Rc<SessionInfo>],
) {
    let paths = sessions.iter().flat_map(|session| {
        std::iter::once(&session.path).chain(session.parent_session_path.as_ref())
    });
    for path in paths {
        if !canonical.contains_key(path.as_str()) {
            canonical.insert(path.clone(), canonicalize_path(path));
        }
    }
}

/// senpi's buildTreePrefix.
pub fn build_tree_prefix(node: &FlatSessionNode) -> String {
    if node.depth == 0 {
        return String::new();
    }
    let parts: String = node
        .ancestor_continues
        .iter()
        .map(|continues| if *continues { "│  " } else { "   " })
        .collect();
    let branch = if node.is_last { "└─ " } else { "├─ " };
    format!("{parts}{branch}")
}

/// Custom session list component with multi-line items and search.
pub struct SessionList {
    theme: Theme,
    /// Shared so filtering on each keystroke clones a pointer, not the session text.
    all_sessions: Vec<Rc<SessionInfo>>,
    /// Canonical path of each session in `all_sessions`, resolved once per session set.
    canonical_paths: HashMap<String, String>,
    /// Search text carrier of each session in `all_sessions`: built by the loader thread for
    /// loaded rows, else on the first non-empty query.
    search_texts: Option<Vec<Rc<SessionSearchText>>>,
    filtered_sessions: Vec<FlatSessionNode>,
    selected_index: usize,
    search_input: Input,
    show_cwd: bool,
    sort_mode: SortMode,
    name_filter: NameFilter,
    keybindings: Arc<KeybindingsManager>,
    show_path: bool,
    confirming_delete_path: Option<String>,
    current_session_canonical_path: Option<String>,
    max_visible: usize,
    home: Option<String>,
    focused: bool,
    pub on_select: Option<SessionPathHandler>,
    pub on_cancel: Option<VoidHandler>,
    pub on_toggle_scope: Option<VoidHandler>,
    pub on_toggle_sort: Option<VoidHandler>,
    pub on_toggle_name_filter: Option<VoidHandler>,
    pub on_toggle_path: Option<BoolHandler>,
    pub on_delete_confirmation_change: Option<OptionalPathHandler>,
    pub on_delete_session: Option<SessionPathHandler>,
    pub on_rename_session: Option<SessionPathHandler>,
    pub on_error: Option<SessionPathHandler>,
}

impl SessionList {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        theme: &Theme,
        sessions: Vec<SessionInfo>,
        show_cwd: bool,
        sort_mode: SortMode,
        name_filter: NameFilter,
        keybindings: Arc<KeybindingsManager>,
        current_session_file_path: Option<&str>,
        home: Option<String>,
    ) -> Self {
        let sessions: Vec<Rc<SessionInfo>> = sessions.into_iter().map(Rc::new).collect();
        let mut list = Self {
            theme: theme.clone(),
            canonical_paths: canonical_session_paths(&sessions),
            search_texts: None,
            all_sessions: sessions,
            filtered_sessions: Vec::new(),
            selected_index: 0,
            search_input: Input::new(InputOptions::default()),
            show_cwd,
            sort_mode,
            name_filter,
            keybindings,
            show_path: false,
            confirming_delete_path: None,
            current_session_canonical_path: current_session_file_path.map(canonicalize_path),
            max_visible: 10,
            home,
            focused: false,
            on_select: None,
            on_cancel: None,
            on_toggle_scope: None,
            on_toggle_sort: None,
            on_toggle_name_filter: None,
            on_toggle_path: None,
            on_delete_confirmation_change: None,
            on_delete_session: None,
            on_rename_session: None,
            on_error: None,
        };
        list.filter_sessions("");
        list
    }

    pub fn selected_session_path(&self) -> Option<&str> {
        self.filtered_sessions
            .get(self.selected_index)
            .map(|node| node.session.path.as_str())
    }

    pub fn selected_index(&self) -> usize {
        self.selected_index
    }

    pub fn filtered_session_paths(&self) -> Vec<String> {
        self.filtered_sessions
            .iter()
            .map(|node| node.session.path.clone())
            .collect()
    }

    pub fn show_path(&self) -> bool {
        self.show_path
    }

    pub fn confirming_delete_path(&self) -> Option<&str> {
        self.confirming_delete_path.as_deref()
    }

    pub fn set_sort_mode(&mut self, sort_mode: SortMode) {
        self.sort_mode = sort_mode;
        let query = self.search_input.get_value().to_owned();
        self.filter_sessions(&query);
    }

    pub fn set_name_filter(&mut self, name_filter: NameFilter) {
        self.name_filter = name_filter;
        let query = self.search_input.get_value().to_owned();
        self.filter_sessions(&query);
    }

    pub fn set_sessions(&mut self, sessions: Vec<SessionInfo>, show_cwd: bool) {
        let sessions: Vec<Rc<SessionInfo>> = sessions.into_iter().map(Rc::new).collect();
        self.install_sessions(sessions, None, show_cwd);
    }

    /// [`Self::set_sessions`] with the search texts the loader thread already built.
    fn set_loaded_sessions(&mut self, sessions: Vec<UiLoadedSession>, show_cwd: bool) {
        let (sessions, search_texts): (Vec<Rc<SessionInfo>>, Vec<Rc<SessionSearchText>>) = sessions
            .into_iter()
            .map(|session| (session.info, session.search_text))
            .unzip();
        self.install_sessions(sessions, Some(search_texts), show_cwd);
    }

    #[cfg(test)]
    fn set_loaded_sessions_legacy(&mut self, sessions: Vec<LoadedSession>, show_cwd: bool) {
        let (sessions, search_texts): (Vec<Rc<SessionInfo>>, Vec<Rc<SessionSearchText>>) = sessions
            .into_iter()
            .map(|session| (Rc::new(session.info), Rc::new(session.search_text)))
            .unzip();
        self.canonical_paths = canonical_session_paths(&sessions);
        self.search_texts = Some(search_texts);
        self.all_sessions = sessions;
        self.show_cwd = show_cwd;
        let query = self.search_input.get_value().to_owned();
        self.filter_sessions(&query);
    }

    fn install_sessions(
        &mut self,
        sessions: Vec<Rc<SessionInfo>>,
        search_texts: Option<Vec<Rc<SessionSearchText>>>,
        show_cwd: bool,
    ) {
        // PERF-DIVERGENCE(components/session-selector.ts): reuse canonical path resolutions across
        // progressive updates and scope switches instead of re-canonicalizing every path on each
        // batch.
        extend_canonical_session_paths(&mut self.canonical_paths, &sessions);
        self.search_texts = search_texts;
        self.all_sessions = sessions;
        self.show_cwd = show_cwd;
        let query = self.search_input.get_value().to_owned();
        self.filter_sessions(&query);
    }

    pub fn filter_sessions(&mut self, query: &str) {
        let trimmed = query.trim();
        let named_only = self.name_filter != NameFilter::All;

        if self.sort_mode == SortMode::Threaded && trimmed.is_empty() {
            let name_filtered: Vec<&Rc<SessionInfo>> = self
                .all_sessions
                .iter()
                .filter(|session| !named_only || has_session_name(session))
                .collect();
            let canonical_paths = &self.canonical_paths;
            let canonical = |path: &str| {
                canonical_paths
                    .get(path)
                    .cloned()
                    .unwrap_or_else(|| canonicalize_path(path))
            };
            let roots = build_session_tree_with(&name_filtered, &canonical);
            self.filtered_sessions = flatten_session_tree_owned(roots);
        } else {
            if !trimmed.is_empty() && self.search_texts.is_none() {
                self.search_texts = Some(
                    self.all_sessions
                        .iter()
                        .map(|session| {
                            Rc::new(SessionSearchText::new(get_session_search_text(session)))
                        })
                        .collect(),
                );
            }
            let search_texts = self.search_texts.as_deref();
            let candidates: Vec<(&Rc<SessionInfo>, &SessionSearchText)> = self
                .all_sessions
                .iter()
                .enumerate()
                .filter(|(_, session)| !named_only || has_session_name(session))
                .map(|(index, session)| {
                    (
                        session,
                        search_texts
                            .and_then(|texts| texts.get(index))
                            .map(Rc::as_ref)
                            .unwrap_or_else(|| SessionSearchText::empty()),
                    )
                })
                .collect();
            let filtered = filter_and_sort_sessions_with_text(candidates, query, self.sort_mode);
            self.filtered_sessions = filtered
                .into_iter()
                .map(|session| FlatSessionNode {
                    session: Rc::clone(session),
                    depth: 0,
                    is_last: true,
                    ancestor_continues: Vec::new(),
                })
                .collect();
        }
        self.selected_index = self
            .selected_index
            .min(self.filtered_sessions.len().saturating_sub(1));
    }

    fn set_confirming_delete_path(&mut self, path: Option<String>) {
        self.confirming_delete_path = path.clone();
        if let Some(callback) = &mut self.on_delete_confirmation_change {
            callback(path.as_deref());
        }
    }

    fn start_delete_confirmation_for_selected_session(&mut self) {
        let Some(selected) = self.filtered_sessions.get(self.selected_index) else {
            return;
        };
        if self.is_current_session_path(&selected.session.path) {
            if let Some(on_error) = &mut self.on_error {
                on_error("Cannot delete the currently active session");
            }
            return;
        }
        let path = selected.session.path.clone();
        self.set_confirming_delete_path(Some(path));
    }

    pub fn is_current_session_path(&self, path: &str) -> bool {
        let Some(current) = &self.current_session_canonical_path else {
            return false;
        };
        match self.canonical_paths.get(path) {
            Some(canonical) => canonical == current,
            None => canonicalize_path(path) == *current,
        }
    }

    fn render_row(&self, node: &FlatSessionNode, index: usize, width: usize, now: i64) -> String {
        let session = &node.session;
        let is_selected = index == self.selected_index;
        let is_confirming_delete =
            self.confirming_delete_path.as_deref() == Some(session.path.as_str());
        let is_current = self.is_current_session_path(&session.path);

        let prefix = build_tree_prefix(node);

        let has_name = session.name.is_some();
        let display_text = session
            .name
            .clone()
            .unwrap_or_else(|| session.first_message.clone());
        let normalized_message = display_text
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect::<String>()
            .trim()
            .to_owned();

        let age = format_session_date(session.modified_ms, now);
        let msg_count = session.message_count.to_string();
        let mut right_part = format!("{msg_count} {age}");
        let home = self.home.as_deref().unwrap_or_default();
        if self.show_cwd && !session.cwd.is_empty() {
            right_part = format!(
                "{} {right_part}",
                shorten_path_in(&session.cwd, home, cfg!(windows))
            );
        }
        if self.show_path {
            right_part = format!(
                "{} {right_part}",
                shorten_path_in(&session.path, home, cfg!(windows))
            );
        }

        let cursor = if is_selected {
            self.theme.fg(ThemeColor::Accent, "› ")
        } else {
            "  ".to_owned()
        };

        let prefix_width = visible_width(&prefix);
        let right_width = visible_width(&right_part) + 2;
        let available_for_msg = (width as i64) - 2 - prefix_width as i64 - right_width as i64;

        let truncated_msg = truncate_to_width(
            &normalized_message,
            available_for_msg.max(10) as usize,
            "…",
            false,
        );

        let message_color = if is_confirming_delete {
            Some(ThemeColor::Error)
        } else if is_current {
            Some(ThemeColor::Accent)
        } else if has_name {
            Some(ThemeColor::Warning)
        } else {
            None
        };
        let mut styled_msg = match message_color {
            Some(color) => self.theme.fg(color, &truncated_msg),
            None => truncated_msg,
        };
        if is_selected {
            styled_msg = self.theme.bold(&styled_msg);
        }

        let left_part = format!(
            "{cursor}{}{styled_msg}",
            self.theme.fg(ThemeColor::Dim, &prefix)
        );
        let left_width = visible_width(&left_part);
        let spacing = width
            .saturating_sub(left_width)
            .saturating_sub(visible_width(&right_part))
            .max(1);
        let styled_right = self.theme.fg(
            if is_confirming_delete {
                ThemeColor::Error
            } else {
                ThemeColor::Dim
            },
            &right_part,
        );

        let mut line = format!("{left_part}{}{styled_right}", " ".repeat(spacing));
        if is_selected {
            line = self.theme.bg(ThemeBg::SelectedBg, &line);
        }
        truncate_to_width(&line, width, "", false)
    }
}

impl Component for SessionList {
    fn render(&mut self, width: usize) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        lines.extend(self.search_input.render(width));
        lines.push(String::new());

        if self.filtered_sessions.is_empty() {
            let empty_message = if self.name_filter == NameFilter::Named {
                let toggle_key = key_text("app.session.toggleNamedFilter");
                if self.show_cwd {
                    format!("  No named sessions found. Press {toggle_key} to show all.")
                } else {
                    format!(
                        "  No named sessions in current folder. Press {toggle_key} to show all, or Tab to view all."
                    )
                }
            } else if self.show_cwd {
                "  No sessions found".to_owned()
            } else {
                "  No sessions in current folder. Press Tab to view all.".to_owned()
            };
            lines.push(self.theme.fg(
                ThemeColor::Muted,
                &truncate_to_width(&empty_message, width, "…", false),
            ));
            return lines;
        }

        let start_index = self
            .selected_index
            .saturating_sub(self.max_visible / 2)
            .min(
                self.filtered_sessions
                    .len()
                    .saturating_sub(self.max_visible),
            );
        let end_index = (start_index + self.max_visible).min(self.filtered_sessions.len());

        let now = now_ms();
        for (offset, node) in self.filtered_sessions[start_index..end_index]
            .iter()
            .enumerate()
        {
            lines.push(self.render_row(node, start_index + offset, width, now));
        }

        if start_index > 0 || end_index < self.filtered_sessions.len() {
            let scroll_text = format!(
                "  ({}/{})",
                self.selected_index + 1,
                self.filtered_sessions.len()
            );
            lines.push(self.theme.fg(
                ThemeColor::Muted,
                &truncate_to_width(&scroll_text, width, "", false),
            ));
        }

        lines
    }

    fn handle_input(&mut self, data: &str) {
        let kb = Arc::clone(&self.keybindings);
        if self.confirming_delete_path.is_some() {
            if kb.matches(data, "tui.select.confirm") {
                let path = self.confirming_delete_path.take();
                self.set_confirming_delete_path(None);
                if let (Some(path), Some(callback)) = (path, &mut self.on_delete_session) {
                    callback(&path);
                }
                return;
            }
            if kb.matches(data, "tui.select.cancel") {
                self.set_confirming_delete_path(None);
                return;
            }
            return;
        }

        if kb.matches(data, "tui.input.tab") {
            if let Some(callback) = &mut self.on_toggle_scope {
                callback();
            }
            return;
        }
        if kb.matches(data, "app.session.toggleSort") {
            if let Some(callback) = &mut self.on_toggle_sort {
                callback();
            }
            return;
        }
        if kb.matches(data, "app.session.toggleNamedFilter") {
            if let Some(callback) = &mut self.on_toggle_name_filter {
                callback();
            }
            return;
        }
        if kb.matches(data, "app.session.togglePath") {
            self.show_path = !self.show_path;
            let show_path = self.show_path;
            if let Some(callback) = &mut self.on_toggle_path {
                callback(show_path);
            }
            return;
        }
        if kb.matches(data, "app.session.delete") {
            self.start_delete_confirmation_for_selected_session();
            return;
        }
        if kb.matches(data, "app.session.rename") {
            if let Some(selected) = self.filtered_sessions.get(self.selected_index) {
                let path = selected.session.path.clone();
                if let Some(callback) = &mut self.on_rename_session {
                    callback(&path);
                }
            }
            return;
        }
        if kb.matches(data, "app.session.deleteNoninvasive") {
            if !self.search_input.get_value().is_empty() {
                self.search_input.handle_input(data);
                let query = self.search_input.get_value().to_owned();
                self.filter_sessions(&query);
                return;
            }
            self.start_delete_confirmation_for_selected_session();
            return;
        }

        if kb.matches(data, "tui.select.up") {
            self.selected_index = self.selected_index.saturating_sub(1);
        } else if kb.matches(data, "tui.select.down") {
            self.selected_index =
                (self.selected_index + 1).min(self.filtered_sessions.len().saturating_sub(1));
        } else if kb.matches(data, "tui.select.pageUp") {
            self.selected_index = self.selected_index.saturating_sub(self.max_visible);
        } else if kb.matches(data, "tui.select.pageDown") {
            self.selected_index = (self.selected_index + self.max_visible)
                .min(self.filtered_sessions.len().saturating_sub(1));
        } else if kb.matches(data, "tui.select.confirm") {
            if let Some(selected) = self.filtered_sessions.get(self.selected_index) {
                let path = selected.session.path.clone();
                if let Some(callback) = &mut self.on_select {
                    callback(&path);
                }
            }
        } else if kb.matches(data, "tui.select.cancel") {
            if let Some(callback) = &mut self.on_cancel {
                callback();
            }
        } else {
            self.search_input.handle_input(data);
            let query = self.search_input.get_value().to_owned();
            self.filter_sessions(&query);
        }
    }

    fn has_input_handler(&self) -> bool {
        true
    }

    fn focusable_get(&self) -> Option<bool> {
        Some(self.focused)
    }

    fn focusable_set(&mut self, focused: bool) {
        self.focused = focused;
        self.search_input.set_focused(focused);
    }

    fn invalidate(&mut self) {
        self.search_input.invalidate();
    }
}

impl Focusable for SessionList {
    fn focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, value: bool) {
        self.focused = value;
        self.search_input.set_focused(value);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionSelectorMode {
    List,
    Rename,
}

/// What the list asked the selector to do; drained by [`SessionSelectorComponent::handle_input`]
/// so the list's callbacks can reach the component's own handlers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingAction {
    Select(String),
    Cancel,
    ToggleScope,
    ToggleSort,
    ToggleNameFilter,
    Rename(String),
    TogglePath(bool),
    DeleteConfirmationChange(Option<String>),
    Error(String),
}

pub type SessionSelectHandler = SessionPathHandler;
pub type SessionCancelHandler = VoidHandler;
pub type SessionRenameHandler = Box<dyn FnMut(&str, Option<&str>)>;
pub type RenderRequest = VoidHandler;

/// Component that renders a session selector.
pub struct SessionSelectorComponent {
    theme: Theme,
    session_list: Rc<RefCell<SessionList>>,
    header: SessionSelectorHeader,
    keybindings: Arc<KeybindingsManager>,
    scope: SessionScope,
    sort_mode: SortMode,
    name_filter: NameFilter,
    current_sessions: Option<Vec<UiLoadedSession>>,
    all_sessions: Option<Vec<UiLoadedSession>>,
    current_sessions_loader: SessionsLoader,
    all_sessions_loader: SessionsLoader,
    all_load_seq: u64,
    load_tx: Sender<LoadUpdate>,
    load_rx: Receiver<LoadUpdate>,
    /// Signals [`Self::wait_for_load`]. Test-only: production frames drain `load_rx`.
    #[cfg(test)]
    load_done_tx: Sender<()>,
    #[cfg(test)]
    load_done_rx: Receiver<()>,
    current_load_inflight: bool,
    all_load_inflight: bool,
    can_rename: bool,
    rename_input: Input,
    mode: SessionSelectorMode,
    rename_target_path: Option<String>,
    focused: bool,
    on_select: SessionSelectHandler,
    on_cancel: SessionCancelHandler,
    on_exit: SessionCancelHandler,
    request_render: RenderRequest,
    rename_session: Option<SessionRenameHandler>,
    pending: Rc<RefCell<Option<PendingAction>>>,
}

// PERF-DIVERGENCE(senpi session-summary-cache.ts): upstream keeps up to 64 MiB of other sessions'
// text for the life of the process; here it goes with the picker, and a reopened picker reads the
// on-disk summary index instead. Same rows.
impl Drop for SessionSelectorComponent {
    fn drop(&mut self) {
        // Disconnected first: a load that finishes from here on fails to send and clears the cache.
        self.load_rx = mpsc::channel().1;
        clear_session_summary_cache();
    }
}

impl SessionSelectorComponent {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        theme: &Theme,
        keybindings: Arc<KeybindingsManager>,
        current_sessions_loader: SessionsLoader,
        all_sessions_loader: SessionsLoader,
        on_select: SessionSelectHandler,
        on_cancel: SessionCancelHandler,
        on_exit: SessionCancelHandler,
        request_render: RenderRequest,
        rename_session: Option<SessionRenameHandler>,
        show_rename_hint: Option<bool>,
        current_session_file_path: Option<&str>,
        home: Option<String>,
    ) -> Self {
        let can_rename = rename_session.is_some();
        let session_list = Rc::new(RefCell::new(SessionList::new(
            theme,
            Vec::new(),
            false,
            SortMode::Threaded,
            NameFilter::All,
            Arc::clone(&keybindings),
            current_session_file_path,
            home,
        )));
        let mut header = SessionSelectorHeader::new(
            theme,
            SessionScope::Current,
            SortMode::Threaded,
            NameFilter::All,
        );
        header.set_show_rename_hint(show_rename_hint.unwrap_or(can_rename));
        let (load_tx, load_rx) = mpsc::channel();
        #[cfg(test)]
        let (load_done_tx, load_done_rx) = mpsc::channel();
        let mut component = Self {
            theme: theme.clone(),
            session_list,
            header,
            keybindings,
            scope: SessionScope::Current,
            sort_mode: SortMode::Threaded,
            name_filter: NameFilter::All,
            current_sessions: None,
            all_sessions: None,
            current_sessions_loader,
            all_sessions_loader,
            all_load_seq: 0,
            load_tx,
            load_rx,
            #[cfg(test)]
            load_done_tx,
            #[cfg(test)]
            load_done_rx,
            current_load_inflight: false,
            all_load_inflight: false,
            can_rename,
            rename_input: Input::new(InputOptions::default()),
            mode: SessionSelectorMode::List,
            rename_target_path: None,
            focused: false,
            on_select,
            on_cancel,
            on_exit,
            request_render,
            rename_session,
            pending: Rc::new(RefCell::new(None)),
        };
        component.wire_list_events();
        component.load_scope(SessionScope::Current);
        component
    }

    pub fn session_list(&self) -> &Rc<RefCell<SessionList>> {
        &self.session_list
    }

    pub fn header(&self) -> &SessionSelectorHeader {
        &self.header
    }

    pub fn scope(&self) -> SessionScope {
        self.scope
    }

    pub fn sort_mode(&self) -> SortMode {
        self.sort_mode
    }

    pub fn name_filter(&self) -> NameFilter {
        self.name_filter
    }

    pub fn mode(&self) -> SessionSelectorMode {
        self.mode
    }

    pub fn can_rename(&self) -> bool {
        self.can_rename
    }

    pub fn rename_input(&self) -> &Input {
        &self.rename_input
    }

    pub fn rename_input_mut(&mut self) -> &mut Input {
        &mut self.rename_input
    }

    /// senpi's onExit callback.
    pub fn exit(&mut self) {
        (self.on_exit)();
    }

    /// Wire the list's select/cancel callbacks to the pending-intent channel this component drains.
    fn wire_list_events(&mut self) {
        let pending_select = Rc::clone(&self.pending);
        let pending_cancel = Rc::clone(&self.pending);
        let mut list = self.session_list.borrow_mut();
        list.on_select = Some(Box::new(move |path| {
            *pending_select.borrow_mut() = Some(PendingAction::Select(path.to_owned()));
        }));
        list.on_cancel = Some(Box::new(move || {
            *pending_cancel.borrow_mut() = Some(PendingAction::Cancel);
        }));
        // senpi wires the list's toggle/rename callbacks to the component's own handlers
        // (`session-selector.ts:804-814`); without them Tab, sort, named-filter and rename are
        // unreachable keys.
        let pending_scope = Rc::clone(&self.pending);
        list.on_toggle_scope = Some(Box::new(move || {
            *pending_scope.borrow_mut() = Some(PendingAction::ToggleScope);
        }));
        let pending_sort = Rc::clone(&self.pending);
        list.on_toggle_sort = Some(Box::new(move || {
            *pending_sort.borrow_mut() = Some(PendingAction::ToggleSort);
        }));
        let pending_filter = Rc::clone(&self.pending);
        list.on_toggle_name_filter = Some(Box::new(move || {
            *pending_filter.borrow_mut() = Some(PendingAction::ToggleNameFilter);
        }));
        let pending_rename = Rc::clone(&self.pending);
        list.on_rename_session = Some(Box::new(move |path| {
            *pending_rename.borrow_mut() = Some(PendingAction::Rename(path.to_owned()));
        }));
        // The header owns the path toggle, the delete confirmation and the error line; the list only
        // reports that they changed. senpi wires these straight to the header
        // (`session-selector.ts:817-828`), and without them the header never leaves its defaults.
        let pending_path = Rc::clone(&self.pending);
        list.on_toggle_path = Some(Box::new(move |show_path| {
            *pending_path.borrow_mut() = Some(PendingAction::TogglePath(show_path));
        }));
        let pending_confirm = Rc::clone(&self.pending);
        list.on_delete_confirmation_change = Some(Box::new(move |path| {
            *pending_confirm.borrow_mut() = Some(PendingAction::DeleteConfirmationChange(
                path.map(str::to_owned),
            ));
        }));
        let pending_error = Rc::clone(&self.pending);
        list.on_error = Some(Box::new(move |message| {
            *pending_error.borrow_mut() = Some(PendingAction::Error(message.to_owned()));
        }));
    }

    fn drain_pending(&mut self) {
        let action = self.pending.borrow_mut().take();
        match action {
            Some(PendingAction::Select(path)) => (self.on_select)(&path),
            Some(PendingAction::Cancel) => (self.on_cancel)(),
            Some(PendingAction::ToggleScope) => self.toggle_scope(),
            Some(PendingAction::ToggleSort) => self.toggle_sort_mode(),
            Some(PendingAction::ToggleNameFilter) => self.toggle_name_filter(),
            Some(PendingAction::TogglePath(show_path)) => self.set_show_path(show_path),
            Some(PendingAction::DeleteConfirmationChange(path)) => {
                self.set_confirming_delete_path(path)
            }
            Some(PendingAction::Error(message)) => self.set_error_status(&message),
            Some(PendingAction::Rename(path)) => {
                // senpi only enters rename while the scope's load is settled.
                if self.load_inflight(self.scope) || !self.can_rename {
                    return;
                }
                let name = match self.scope {
                    SessionScope::All => self.all_sessions.as_ref(),
                    SessionScope::Current => self.current_sessions.as_ref(),
                }
                .and_then(|sessions| sessions.iter().find(|s| s.info.path == path))
                .and_then(|session| session.info.name.clone());
                self.enter_rename_mode(&path, name.as_deref());
            }
            None => {}
        }
    }

    /// Load one scope through its loader (senpi's loadScope).
    ///
    /// Returns immediately with the header in the loading state. The loader runs on
    /// `spawn_blocking` (or a worker thread when no runtime is entered) and the result is applied
    /// from [`Self::drain_load_updates`], which render and handle_input call.
    pub fn load_scope(&mut self, scope: SessionScope) {
        self.header.set_scope(scope);
        self.header.set_loading(true);
        (self.request_render)();
        if self.load_inflight(scope) {
            return;
        }
        let seq = (scope == SessionScope::All).then(|| {
            self.all_load_seq += 1;
            self.all_load_seq
        });
        self.set_load_inflight(scope, true);
        match scope {
            SessionScope::Current => self.current_sessions = None,
            SessionScope::All => self.all_sessions = None,
        }
        let mut loader = self.take_loader(scope);
        let tx = self.load_tx.clone();
        #[cfg(test)]
        let done = self.load_done_tx.clone();
        let finished = take_load_finished_hook();
        spawn_session_load(move || {
            let progress_tx = tx.clone();
            let mut on_progress =
                move |loaded: usize, total: usize, rows: Option<Vec<SessionInfo>>| {
                    let _ = progress_tx.send(LoadUpdate::Progress {
                        scope,
                        seq,
                        loaded,
                        total,
                        rows: rows.map(loaded_sessions),
                    });
                };
            let sessions = loaded_sessions(loader(Some(&mut on_progress)));
            let sent = tx.send(LoadUpdate::Finished {
                scope,
                seq,
                sessions,
            });
            if sent.is_err() {
                // The picker closed during the load, so its own release ran too early for this one.
                clear_session_summary_cache();
            }
            if let Some(finished) = finished {
                let _ = finished.send(());
            }
            #[cfg(test)]
            let _ = done.send(());
        });
    }

    fn load_inflight(&self, scope: SessionScope) -> bool {
        match scope {
            SessionScope::Current => self.current_load_inflight,
            SessionScope::All => self.all_load_inflight,
        }
    }

    fn set_load_inflight(&mut self, scope: SessionScope, inflight: bool) {
        match scope {
            SessionScope::Current => self.current_load_inflight = inflight,
            SessionScope::All => self.all_load_inflight = inflight,
        }
    }

    fn take_loader(&mut self, scope: SessionScope) -> SessionsLoader {
        match scope {
            SessionScope::Current => {
                std::mem::replace(&mut self.current_sessions_loader, idle_loader())
            }
            SessionScope::All => std::mem::replace(&mut self.all_sessions_loader, idle_loader()),
        }
    }

    fn load_update_applies(&self, scope: SessionScope, seq: Option<u64>) -> bool {
        scope == self.scope && seq.is_none_or(|seq| seq == self.all_load_seq)
    }

    /// Apply loader progress and results that arrived since the last frame. Does not run the loader.
    // PERF-DIVERGENCE(components/session-selector.ts): upstream applies every progress callback
    // directly to the list, sorting, cloning and rebuilding the tree per batch (quadratic in the
    // number of published batches). Here we coalesce all queued updates per scope in one drain
    // pass, skipping superseded progress batches when `Finished` is already queued, and update the
    // list at most once per scope per drain. Result order, search matches, selection and the final
    // list are identical.
    fn drain_load_updates(&mut self) {
        let updates: Vec<LoadUpdate> = self.load_rx.try_iter().collect();
        if updates.is_empty() {
            return;
        }
        self.apply_load_updates(updates);
    }

    fn apply_load_updates(&mut self, updates: Vec<LoadUpdate>) {
        #[derive(Default)]
        struct ScopeLoadBatch {
            progress_rows: Vec<LoadedSession>,
            latest_progress: Option<(usize, usize)>,
            finished: Option<(Option<u64>, Vec<LoadedSession>)>,
        }

        let mut current = ScopeLoadBatch::default();
        let mut all = ScopeLoadBatch::default();

        for update in updates {
            match update {
                LoadUpdate::Progress {
                    scope,
                    seq,
                    loaded,
                    total,
                    rows,
                } => {
                    if seq.is_some_and(|seq| seq != self.all_load_seq) {
                        continue;
                    }
                    let batch = match scope {
                        SessionScope::Current => &mut current,
                        SessionScope::All => &mut all,
                    };
                    if batch.finished.is_some() {
                        continue;
                    }
                    if let Some(rows) = rows {
                        batch.progress_rows.extend(rows);
                    }
                    if self.load_update_applies(scope, seq) {
                        batch.latest_progress = Some((loaded, total));
                    }
                }
                LoadUpdate::Finished {
                    scope,
                    seq,
                    sessions,
                } => {
                    let batch = match scope {
                        SessionScope::Current => &mut current,
                        SessionScope::All => &mut all,
                    };
                    batch.progress_rows.clear();
                    batch.latest_progress = None;
                    batch.finished = Some((seq, sessions));
                }
            }
        }

        let mut changed = false;
        for (scope, batch) in [(SessionScope::Current, current), (SessionScope::All, all)] {
            if let Some((seq, sessions)) = batch.finished {
                self.set_load_inflight(scope, false);
                let ui_sessions = ui_loaded_sessions(sessions);
                match scope {
                    SessionScope::Current => self.current_sessions = Some(ui_sessions.clone()),
                    SessionScope::All => self.all_sessions = Some(ui_sessions.clone()),
                }
                if self.load_update_applies(scope, seq) {
                    self.header.set_loading(false);
                    self.session_list
                        .borrow_mut()
                        .set_loaded_sessions(ui_sessions, scope == SessionScope::All);
                    changed = true;
                }
                continue;
            }
            if !batch.progress_rows.is_empty() {
                // senpi publishes partial lists while the load runs. The loaders start files
                // newest first (intentional mhc divergence, see
                // maho_core::session_discovery::session_files_newest_first), so the first rows
                // painted are the sessions most likely to be resumed.
                let partial = match scope {
                    SessionScope::Current => self.current_sessions.get_or_insert_with(Vec::new),
                    SessionScope::All => self.all_sessions.get_or_insert_with(Vec::new),
                };
                partial.extend(ui_loaded_sessions(batch.progress_rows));
                partial.sort_by_key(|session| std::cmp::Reverse(session.info.modified_ms));
                if scope == self.scope {
                    let sessions = partial.clone();
                    self.session_list
                        .borrow_mut()
                        .set_loaded_sessions(sessions, scope == SessionScope::All);
                }
            }
            if let Some((loaded, total)) = batch.latest_progress {
                self.header.set_progress(loaded, total);
                changed = true;
            }
        }
        if changed {
            (self.request_render)();
        }
    }

    /// Previous uncoalesced progress drain retained for parity checks and in-process benchmarks.
    #[cfg(test)]
    fn apply_load_updates_legacy(&mut self, updates: Vec<LoadUpdate>) {
        if updates.is_empty() {
            return;
        }
        let mut changed = false;
        let mut current_legacy: Option<Vec<LoadedSession>> =
            self.current_sessions.as_ref().map(|rows| {
                rows.iter()
                    .map(|row| LoadedSession {
                        info: (*row.info).clone(),
                        search_text: (*row.search_text).clone(),
                    })
                    .collect()
            });
        let mut all_legacy: Option<Vec<LoadedSession>> = self.all_sessions.as_ref().map(|rows| {
            rows.iter()
                .map(|row| LoadedSession {
                    info: (*row.info).clone(),
                    search_text: (*row.search_text).clone(),
                })
                .collect()
        });
        for update in updates {
            match update {
                LoadUpdate::Progress {
                    scope,
                    seq,
                    loaded,
                    total,
                    rows,
                } => {
                    if seq.is_some_and(|seq| seq != self.all_load_seq) {
                        continue;
                    }
                    if let Some(rows) = rows {
                        let partial = match scope {
                            SessionScope::Current => current_legacy.get_or_insert_with(Vec::new),
                            SessionScope::All => all_legacy.get_or_insert_with(Vec::new),
                        };
                        partial.extend(rows);
                        partial.sort_by_key(|session| std::cmp::Reverse(session.info.modified_ms));
                        if scope == self.scope {
                            let sessions = partial.clone();
                            self.session_list
                                .borrow_mut()
                                .set_loaded_sessions_legacy(sessions, scope == SessionScope::All);
                        }
                    }
                    if self.load_update_applies(scope, seq) {
                        self.header.set_progress(loaded, total);
                        changed = true;
                    }
                }
                LoadUpdate::Finished {
                    scope,
                    seq,
                    sessions,
                } => {
                    self.set_load_inflight(scope, false);
                    match scope {
                        SessionScope::Current => current_legacy = Some(sessions.clone()),
                        SessionScope::All => all_legacy = Some(sessions.clone()),
                    }
                    if self.load_update_applies(scope, seq) {
                        self.header.set_loading(false);
                        self.session_list
                            .borrow_mut()
                            .set_loaded_sessions_legacy(sessions, scope == SessionScope::All);
                        changed = true;
                    }
                }
            }
        }
        self.current_sessions = current_legacy.map(ui_loaded_sessions);
        self.all_sessions = all_legacy.map(ui_loaded_sessions);
        if changed {
            (self.request_render)();
        }
    }

    /// Block until the spawned loader has queued its result. Unit tests call this; frames drain
    /// from `render` / `handle_input` instead. `#[cfg(test)]` so the non-test lib build (integration
    /// tests) does not see an unused private method.
    #[cfg(test)]
    fn wait_for_load(&mut self) {
        let _ = self.load_done_rx.recv();
    }

    /// Report a loader failure in the header (senpi's catch branch).
    pub fn report_load_error(&mut self, message: &str) {
        self.header.set_loading(false);
        self.header
            .set_status_message(Some(SessionSelectorStatusMessage {
                is_error: true,
                message: format!("Failed to load sessions: {message}"),
            }));
        (self.request_render)();
    }

    pub fn toggle_sort_mode(&mut self) {
        self.sort_mode = match self.sort_mode {
            SortMode::Threaded => SortMode::Recent,
            SortMode::Recent => SortMode::Relevance,
            SortMode::Relevance => SortMode::Threaded,
        };
        self.header.set_sort_mode(self.sort_mode);
        self.session_list.borrow_mut().set_sort_mode(self.sort_mode);
        (self.request_render)();
    }

    pub fn toggle_name_filter(&mut self) {
        self.name_filter = match self.name_filter {
            NameFilter::All => NameFilter::Named,
            NameFilter::Named => NameFilter::All,
        };
        self.header.set_name_filter(self.name_filter);
        self.session_list
            .borrow_mut()
            .set_name_filter(self.name_filter);
        (self.request_render)();
    }

    pub fn toggle_scope(&mut self) {
        match self.scope {
            SessionScope::Current => {
                self.scope = SessionScope::All;
                self.header.set_scope(self.scope);
                if let Some(sessions) = self.all_sessions.clone() {
                    self.header.set_loading(self.all_load_inflight);
                    self.session_list
                        .borrow_mut()
                        .set_loaded_sessions(sessions, true);
                    (self.request_render)();
                    return;
                }
                self.load_scope(SessionScope::All);
            }
            SessionScope::All => {
                self.scope = SessionScope::Current;
                self.header.set_scope(self.scope);
                if let Some(sessions) = self.current_sessions.clone() {
                    self.header.set_loading(self.current_load_inflight);
                    self.session_list
                        .borrow_mut()
                        .set_loaded_sessions(sessions, false);
                } else {
                    self.header.set_loading(true);
                }
                (self.request_render)();
            }
        }
    }

    pub fn set_show_path(&mut self, show_path: bool) {
        self.header.set_show_path(show_path);
        (self.request_render)();
    }

    pub fn set_confirming_delete_path(&mut self, path: Option<String>) {
        self.header.set_confirming_delete_path(path.clone());
        self.session_list.borrow_mut().confirming_delete_path = path;
        (self.request_render)();
    }

    pub fn set_error_status(&mut self, message: &str) {
        self.header
            .set_status_message(Some(SessionSelectorStatusMessage {
                is_error: true,
                message: message.to_owned(),
            }));
        (self.request_render)();
    }

    pub fn enter_rename_mode(&mut self, session_path: &str, current_name: Option<&str>) {
        self.mode = SessionSelectorMode::Rename;
        self.rename_target_path = Some(session_path.to_owned());
        self.rename_input.set_value(current_name.unwrap_or(""));
        self.rename_input.set_focused(true);
        (self.request_render)();
    }

    pub fn exit_rename_mode(&mut self) {
        self.mode = SessionSelectorMode::List;
        self.rename_target_path = None;
        (self.request_render)();
    }

    pub fn confirm_rename(&mut self, value: &str) {
        let next = value.trim();
        if next.is_empty() {
            return;
        }
        let Some(target) = self.rename_target_path.clone() else {
            self.exit_rename_mode();
            return;
        };
        if let Some(rename_session) = &mut self.rename_session {
            rename_session(&target, Some(next));
        }
        self.exit_rename_mode();
    }
}

impl Component for SessionSelectorComponent {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.drain_load_updates();
        let mut lines = vec![
            String::new(),
            dynamic_border(&self.theme, ThemeColor::Accent, width),
            String::new(),
        ];
        match self.mode {
            SessionSelectorMode::List => {
                lines.extend(self.header.render(width));
                lines.push(String::new());
                lines.extend(self.session_list.borrow_mut().render(width));
            }
            SessionSelectorMode::Rename => {
                lines.extend(
                    Text::with_padding(self.theme.bold("Rename Session"), 1, 0).render(width),
                );
                lines.push(String::new());
                lines.extend(self.rename_input.render(width));
                lines.push(String::new());
                let hint = format!(
                    "{} to save · {} to cancel",
                    key_text("tui.select.confirm"),
                    key_text("tui.select.cancel")
                );
                lines.extend(
                    Text::with_padding(self.theme.fg(ThemeColor::Muted, &hint), 1, 0).render(width),
                );
            }
        }
        lines.push(String::new());
        lines.push(dynamic_border(&self.theme, ThemeColor::Accent, width));
        lines
    }

    fn handle_input(&mut self, data: &str) {
        self.drain_load_updates();
        if self.mode == SessionSelectorMode::Rename {
            if self.keybindings.matches(data, "tui.select.cancel") {
                self.exit_rename_mode();
                return;
            }
            if self.keybindings.matches(data, "tui.select.confirm") {
                let value = self.rename_input.get_value().to_owned();
                self.confirm_rename(&value);
                return;
            }
            self.rename_input.handle_input(data);
            return;
        }
        self.session_list.borrow_mut().handle_input(data);
        self.drain_pending();
    }

    fn has_input_handler(&self) -> bool {
        true
    }

    /// A session list load runs on a worker thread and is drained on the next frame, so the
    /// host keeps the frame cadence while it is in flight and idles once it lands.
    fn is_animating(&self) -> bool {
        self.current_load_inflight || self.all_load_inflight
    }

    fn focusable_get(&self) -> Option<bool> {
        Some(self.focused)
    }

    fn focusable_set(&mut self, focused: bool) {
        self.focused = focused;
        self.session_list.borrow_mut().set_focused(focused);
    }

    fn invalidate(&mut self) {
        self.session_list.borrow_mut().invalidate();
    }
}

impl Focusable for SessionSelectorComponent {
    fn focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, value: bool) {
        self.focused = value;
        self.session_list.borrow_mut().set_focused(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::session_selector_search::SessionInfo;
    use crate::theme::theme::Theme;
    use maho_tui::keybindings::KeybindingsManager;
    use maho_tui::tui::Component;
    use std::future::Future;
    use std::sync::Arc;
    use std::sync::mpsc::{self, Sender};

    struct Release(Option<Sender<()>>);

    impl Drop for Release {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }

    fn keybindings() -> Arc<KeybindingsManager> {
        Arc::new(KeybindingsManager::new(
            maho_core::keybindings::keybindings().clone(),
            maho_tui::keybindings::KeybindingsConfig::default(),
        ))
    }

    fn theme() -> Theme {
        Theme::builtin("dark", crate::theme::ColorMode::Truecolor).expect("builtin dark theme")
    }

    fn loaded_session() -> SessionInfo {
        SessionInfo {
            path: "/s/loaded.jsonl".to_owned(),
            id: "loaded".to_owned(),
            cwd: "/work".to_owned(),
            name: Some("SESSION-LOADED-MARKER".to_owned()),
            parent_session_path: None,
            modified_ms: 1_000,
            message_count: 1,
            first_message: "SESSION-LOADED-MARKER".to_owned(),
            all_messages_text: String::new(),
        }
    }

    #[test]
    fn only_paths_inside_the_home_are_shortened_in_a_row() {
        let session = SessionInfo {
            cwd: "/home/u2/work".to_owned(),
            path: "/home/u/loaded.jsonl".to_owned(),
            ..loaded_session()
        };
        let mut list = SessionList::new(
            &theme(),
            vec![session],
            true,
            SortMode::Recent,
            NameFilter::All,
            keybindings(),
            None,
            Some("/home/u".to_owned()),
        );
        list.show_path = true;
        let rows = list.render(200).join("\n");
        assert!(rows.contains(" /home/u2/work "), "{rows}");
        assert!(rows.contains("~/loaded.jsonl "), "{rows}");
    }

    /// On a8ac6196 `SessionSelectorComponent::new` calls `load_scope`, which runs the loader inline
    /// before returning. A never-released loader gate therefore never lets the open poll become
    /// Ready, and the loading line cannot paint first.
    #[test]
    fn session_picker_paints_loading_before_loader_is_released() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let _entered = runtime.enter();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let mut release = Release(Some(release_tx));
        let loader: SessionsLoader = Box::new(move |_progress| {
            let _ = release_rx.recv();
            vec![loaded_session()]
        });
        let mut opened = std::pin::pin!(async {
            SessionSelectorComponent::new(
                &theme(),
                keybindings(),
                loader,
                idle_loader(),
                Box::new(|_| {}),
                Box::new(|| {}),
                Box::new(|| {}),
                Box::new(|| {}),
                None,
                None,
                None,
                None,
            )
        });
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let mut component = match opened.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(component) => component,
            std::task::Poll::Pending => {
                panic!("picker open awaited the session loader before paint")
            }
        };
        let loading = component.render(120).join("\n");
        assert!(
            loading.contains("Loading"),
            "loading line must paint before the loader gate is released: {loading}"
        );
        assert!(
            !loading.contains("SESSION-LOADED-MARKER"),
            "loader result painted before the gate was released: {loading}"
        );
        let sender = release.0.take();
        if let Some(sender) = sender {
            let _ = sender.send(());
        }
        component.wait_for_load();
        let loaded = component.render(120).join("\n");
        assert!(
            loaded.contains("SESSION-LOADED-MARKER"),
            "later frame did not apply the loader result: {loaded}"
        );
        assert!(!loaded.contains("Loading"), "{loaded}");
    }

    /// senpi's `wireListEvents` forwards the list's path toggle, delete confirmation and error
    /// callbacks to the header (`session-selector.ts:817-828`). Without the wiring those three
    /// header states can never change from their defaults.
    #[test]
    fn list_events_reach_the_header_through_the_pending_channel() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let _entered = runtime.enter();
        let mut component = SessionSelectorComponent::new(
            &theme(),
            keybindings(),
            idle_loader(),
            idle_loader(),
            Box::new(|_| {}),
            Box::new(|| {}),
            Box::new(|| {}),
            Box::new(|| {}),
            None,
            None,
            None,
            None,
        );
        component.wait_for_load();
        assert!(
            component.render(120).join("\n").contains("path (off)"),
            "path hint must start off"
        );

        component
            .session_list()
            .borrow_mut()
            .on_toggle_path
            .as_mut()
            .expect("toggle-path wired")(true);
        component.handle_input("\u{0}");
        assert!(
            component.render(120).join("\n").contains("path (on)"),
            "a list path toggle must reach the header"
        );

        component
            .session_list()
            .borrow_mut()
            .on_delete_confirmation_change
            .as_mut()
            .expect("delete-confirmation wired")(Some("/s/loaded.jsonl"));
        component.handle_input("\u{0}");
        assert!(
            component.render(120).join("\n").contains("Delete session?"),
            "a delete confirmation must reach the header"
        );

        // The confirmation outranks the status line in the header, so clear it before asserting
        // that an error reaches the status line.
        component
            .session_list()
            .borrow_mut()
            .on_delete_confirmation_change
            .as_mut()
            .expect("delete-confirmation wired")(None);
        component.handle_input("\u{0}");
        component
            .session_list()
            .borrow_mut()
            .on_error
            .as_mut()
            .expect("error wired")("CANNOT-DELETE-ACTIVE");
        component.handle_input("\u{0}");
        assert!(
            component
                .render(120)
                .join("\n")
                .contains("CANNOT-DELETE-ACTIVE"),
            "a list error must reach the header status line"
        );
    }

    #[test]
    fn closing_the_picker_releases_the_session_summaries() {
        use maho_core::session_summary_cache::{
            read_cached_session_summary, session_summary_cache_size,
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("a.jsonl");
        std::fs::write(
            &path,
            "{\"type\":\"session\",\"id\":\"s1\",\"timestamp\":\"2020-01-01T00:00:00.000Z\"}\n",
        )
        .expect("session file");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let _entered = runtime.enter();
        let path = path.to_string_lossy().into_owned();
        let loader: SessionsLoader = Box::new(move |_progress| {
            read_cached_session_summary(&path).expect("summary");
            vec![loaded_session()]
        });
        let mut component = SessionSelectorComponent::new(
            &theme(),
            keybindings(),
            loader,
            idle_loader(),
            Box::new(|_| {}),
            Box::new(|| {}),
            Box::new(|| {}),
            Box::new(|| {}),
            None,
            None,
            None,
            None,
        );
        component.wait_for_load();
        assert_eq!(session_summary_cache_size(), 1);
        drop(component);
        assert_eq!(session_summary_cache_size(), 0);
    }

    /// The loader thread builds each row's search text, so the first non-empty query only
    /// matches; the texts equal what the list would build itself.
    #[test]
    fn loaded_rows_carry_their_search_text_before_the_first_query() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let _entered = runtime.enter();
        let mut session = loaded_session();
        session.all_messages_text = "Needle in the transcript".to_owned();
        let expected = get_session_search_text(&session);
        let loader: SessionsLoader = Box::new(move |_progress| vec![session.clone()]);
        let mut component = SessionSelectorComponent::new(
            &theme(),
            keybindings(),
            loader,
            idle_loader(),
            Box::new(|_| {}),
            Box::new(|| {}),
            Box::new(|| {}),
            Box::new(|| {}),
            None,
            None,
            None,
            None,
        );
        component.wait_for_load();
        component.render(120);
        let list = component.session_list();
        assert_eq!(
            list.borrow().search_texts.as_deref(),
            Some(&[Rc::new(SessionSearchText::new(expected))][..]),
            "loaded rows must arrive with their search text carrier"
        );
        list.borrow_mut().filter_sessions("needle");
        assert_eq!(
            list.borrow().filtered_session_paths(),
            vec!["/s/loaded.jsonl".to_owned()]
        );
        list.borrow_mut().filter_sessions("absent-token");
        assert!(list.borrow().filtered_session_paths().is_empty());
    }

    fn synthetic_session(index: usize, modified_ms: i64, parent: Option<String>) -> SessionInfo {
        SessionInfo {
            path: format!("/s/session-{index:04}.jsonl"),
            id: format!("sess-{index:04}"),
            cwd: "/work".to_owned(),
            name: index.is_multiple_of(7).then(|| format!("named-{index:04}")),
            parent_session_path: parent,
            modified_ms,
            message_count: (index % 5) + 1,
            first_message: format!("first-message-{index:04}"),
            all_messages_text: format!(
                "body-{index:04} {} {}",
                if index == 100 { "needle-mid" } else { "common" },
                "x".repeat(400)
            ),
        }
    }

    fn build_progress_and_finish_updates(
        sessions: &[SessionInfo],
        batch_size: usize,
        include_finish: bool,
    ) -> Vec<LoadUpdate> {
        let total = sessions.len();
        let mut updates = Vec::new();
        for (chunk_idx, chunk) in sessions.chunks(batch_size).enumerate() {
            let loaded = ((chunk_idx + 1) * batch_size).min(total);
            updates.push(LoadUpdate::Progress {
                scope: SessionScope::Current,
                seq: None,
                loaded,
                total,
                rows: Some(loaded_sessions(chunk.to_vec())),
            });
        }
        if include_finish {
            updates.push(LoadUpdate::Finished {
                scope: SessionScope::Current,
                seq: None,
                sessions: loaded_sessions(sessions.to_vec()),
            });
        }
        updates
    }

    fn idle_selector() -> SessionSelectorComponent {
        let mut component = SessionSelectorComponent::new(
            &theme(),
            keybindings(),
            idle_loader(),
            idle_loader(),
            Box::new(|_| {}),
            Box::new(|| {}),
            Box::new(|| {}),
            Box::new(|| {}),
            None,
            None,
            None,
            None,
        );
        component.wait_for_load();
        component.render(120);
        component
    }

    #[test]
    fn drain_load_updates_coalesces_progress_to_match_legacy_order_and_search() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let _entered = runtime.enter();

        // Include timestamp ties and parent-child links so stable sorting and tree flattening are exercised.
        let sessions: Vec<SessionInfo> = (0usize..200)
            .map(|i| {
                let parent = (i > 0 && i.is_multiple_of(11))
                    .then(|| format!("/s/session-{:04}.jsonl", i - 1));
                let modified_ms = 1_000_000 - ((i / 3) as i64) * 1_000;
                synthetic_session(i, modified_ms, parent)
            })
            .collect();

        let mut legacy = idle_selector();
        let mut coalesced = idle_selector();

        // Phase 1: mid-load progress batch without Finished.
        let first_half = build_progress_and_finish_updates(&sessions[..100], 10, false);
        let first_half_for_coalesced =
            build_progress_and_finish_updates(&sessions[..100], 10, false);
        legacy.apply_load_updates_legacy(first_half);
        coalesced.apply_load_updates(first_half_for_coalesced);

        assert_eq!(
            coalesced.session_list().borrow().filtered_session_paths(),
            legacy.session_list().borrow().filtered_session_paths(),
            "mid-load row order must match legacy"
        );
        assert_eq!(
            coalesced.session_list().borrow().selected_session_path(),
            legacy.session_list().borrow().selected_session_path(),
        );

        // Move selection down while loading.
        legacy.handle_input("\x1b[B");
        legacy.handle_input("\x1b[B");
        coalesced.handle_input("\x1b[B");
        coalesced.handle_input("\x1b[B");
        assert_eq!(
            coalesced.session_list().borrow().selected_index(),
            legacy.session_list().borrow().selected_index(),
        );
        assert_eq!(
            coalesced.session_list().borrow().selected_session_path(),
            legacy.session_list().borrow().selected_session_path(),
        );

        // Type a search query while loading, then deliver the remaining progress + Finished.
        for ch in "needle-mid".chars() {
            let s = ch.to_string();
            legacy.handle_input(&s);
            coalesced.handle_input(&s);
        }
        assert!(
            coalesced
                .session_list()
                .borrow()
                .filtered_session_paths()
                .is_empty()
        );

        let mut second_half_legacy = build_progress_and_finish_updates(&sessions[100..], 10, false);
        second_half_legacy.push(LoadUpdate::Finished {
            scope: SessionScope::Current,
            seq: None,
            sessions: loaded_sessions(sessions.clone()),
        });
        let mut second_half_coalesced =
            build_progress_and_finish_updates(&sessions[100..], 10, false);
        second_half_coalesced.push(LoadUpdate::Finished {
            scope: SessionScope::Current,
            seq: None,
            sessions: loaded_sessions(sessions.clone()),
        });

        legacy.apply_load_updates_legacy(second_half_legacy);
        coalesced.apply_load_updates(second_half_coalesced);

        assert_eq!(
            coalesced.session_list().borrow().filtered_session_paths(),
            legacy.session_list().borrow().filtered_session_paths(),
            "search matches after finish must match legacy"
        );
        assert_eq!(
            coalesced.session_list().borrow().filtered_session_paths(),
            vec!["/s/session-0100.jsonl".to_owned()]
        );

        // Clear search and confirm final list order and selection match legacy.
        legacy.handle_input("\x15");
        coalesced.handle_input("\x15");
        assert_eq!(
            coalesced.session_list().borrow().filtered_session_paths(),
            legacy.session_list().borrow().filtered_session_paths(),
            "final unfiltered list must match legacy"
        );
        assert_eq!(
            coalesced.session_list().borrow().selected_session_path(),
            legacy.session_list().borrow().selected_session_path(),
        );
    }

    #[test]
    fn typing_and_moving_selection_while_loading_stays_correct() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let _entered = runtime.enter();

        let (step_tx, step_rx) = mpsc::sync_channel::<&'static str>(0);
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let selected_path: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let selected_sink = Rc::clone(&selected_path);

        let batch1: Vec<SessionInfo> = (0..5)
            .map(|i| synthetic_session(i, 50_000 - (i as i64) * 1_000, None))
            .collect();
        let batch2 = vec![synthetic_session(100, 10_000, None)];
        let mut final_list = batch1.clone();
        final_list.extend(batch2.clone());

        let loader: SessionsLoader = Box::new(move |on_progress| {
            let progress = on_progress.expect("progress callback");
            progress(5, 6, Some(batch1.clone()));
            step_tx.send("batch1").expect("step1");
            go_rx.recv().expect("go1");
            progress(6, 6, Some(batch2.clone()));
            step_tx.send("batch2").expect("step2");
            go_rx.recv().expect("go2");
            final_list.clone()
        });

        let mut component = SessionSelectorComponent::new(
            &theme(),
            keybindings(),
            loader,
            idle_loader(),
            Box::new(move |path| *selected_sink.borrow_mut() = Some(path.to_owned())),
            Box::new(|| {}),
            Box::new(|| {}),
            Box::new(|| {}),
            None,
            None,
            None,
            None,
        );

        assert_eq!(step_rx.recv().expect("batch1"), "batch1");
        component.render(120);
        assert_eq!(
            component
                .session_list()
                .borrow()
                .filtered_session_paths()
                .len(),
            5
        );

        // Move selection down twice while still loading.
        component.handle_input("\x1b[B");
        component.handle_input("\x1b[B");
        assert_eq!(component.session_list().borrow().selected_index(), 2);
        assert_eq!(
            component.session_list().borrow().selected_session_path(),
            Some("/s/session-0002.jsonl")
        );

        // Type a query that only matches a row arriving in batch2.
        for ch in "needle-mid".chars() {
            component.handle_input(&ch.to_string());
        }
        assert!(
            component
                .session_list()
                .borrow()
                .filtered_session_paths()
                .is_empty()
        );

        go_tx.send(()).expect("go1");
        assert_eq!(step_rx.recv().expect("batch2"), "batch2");
        component.render(120);
        assert_eq!(
            component.session_list().borrow().filtered_session_paths(),
            vec!["/s/session-0100.jsonl".to_owned()]
        );

        go_tx.send(()).expect("go2");
        component.wait_for_load();
        component.render(120);
        assert_eq!(
            component.session_list().borrow().filtered_session_paths(),
            vec!["/s/session-0100.jsonl".to_owned()]
        );

        // Confirm selection fires for the matched session.
        component.handle_input("\r");
        assert_eq!(
            selected_path.borrow().as_deref(),
            Some("/s/session-0100.jsonl")
        );
    }

    #[test]
    fn bench_drain_load_updates_legacy_vs_coalesced() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let _entered = runtime.enter();

        let count = 500;
        let sessions: Vec<SessionInfo> = (0..count)
            .map(|i| synthetic_session(i, 1_000_000 - (i as i64) * 1_000, None))
            .collect();

        let legacy_updates = build_progress_and_finish_updates(&sessions, 10, true);
        let coalesced_updates = build_progress_and_finish_updates(&sessions, 10, true);

        let mut legacy = idle_selector();
        let t0 = std::time::Instant::now();
        legacy.apply_load_updates_legacy(legacy_updates);
        let legacy_elapsed = t0.elapsed();

        let mut coalesced = idle_selector();
        let t1 = std::time::Instant::now();
        coalesced.apply_load_updates(coalesced_updates);
        let coalesced_elapsed = t1.elapsed();

        assert_eq!(
            coalesced.session_list().borrow().filtered_session_paths(),
            legacy.session_list().borrow().filtered_session_paths(),
        );
        eprintln!(
            "session_selector drain benchmark ({count} sessions, 50 batches + finish): legacy={legacy_elapsed:?}, coalesced={coalesced_elapsed:?}"
        );
    }
}
