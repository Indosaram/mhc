//! The `browser` and `computer` agent tools on the maho extension API.
//!
//! Behaviour follows `docs/cleanroom/specs/browser-tools.md`, written from the MIT sources: the
//! tool surface of oh-my-pi `tools/browser.ts` (open/close/tabs, named tabs with `main` as the
//! default, `wait_until`, viewport, `app.cdp_url`/`app.path`/`app.args`, headed override,
//! dialogs, idle close on session end) and `tools/computer.ts` (screenshot + coordinate actions,
//! close), the Playwright-shaped actions of omowright (`goto`, snapshot refs as action targets,
//! `click`, `fill`, `selectOption`, `press`, `type`, `hover`, `mouse.wheel`, `screenshot`), and
//! the `cua_*` tools of pi-cua-integration (screenshot, click, type, key, scroll, sandbox
//! start/stop/list). oh-my-pi runs its browser through model-written JavaScript in a worker; here
//! each operation is a discrete action, with `evaluate` for arbitrary page JavaScript.
use crate::browser::{Browser, DEFAULT_TAB, LaunchOptions, TransportKind};
use crate::computer::{
    ComputerBackend, DAEMON_STARTUP_TIMEOUT, DesktopDaemon, DesktopTarget, PageComputer, Point,
    SandboxRequest, default_python, install_daemon_script,
};
use crate::interrupt::{self, Calls, DesktopUse, Warn};
use crate::launch::{self, LaunchFeatures};
use crate::native_desktop::{self, CommandReply, ComputerConfig, NativeDesktop, StopHandle};
use crate::page::{SnapshotOptions, WaitUntil};
use base64::Engine as _;
use maho_ext_api::{
    AbortSignal, AutocompleteItem, EventKind, EventResult, Extension, ExtensionApi,
    ExtensionContext, NotificationType, ToolCall, ToolContent, ToolContext, ToolDefinition,
    ToolError, ToolExecutionMode, ToolResult,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// Tools this extension registers.
pub const TOOL_NAMES: &[&str] = &["browser", "computer"];

/// Reason of an action ended by the end of the session.
const SESSION_ENDED: &str = "The session ended while this action was running.";
/// Snapshot text above this size is cut (the tree stays usable through `selector`/`ref`).
const SNAPSHOT_LIMIT: usize = 60_000;
/// `evaluate` results above this size are cut.
const VALUE_LIMIT: usize = 30_000;

const BROWSER_DESCRIPTION: &str = "Drive a Chromium browser (headless by default) over the DevTools protocol.\n\nTypical loop: `open` a URL, `snapshot` to read the page as an accessibility tree whose interactive elements carry refs like `[ref=e12]`, then act on a ref (or a CSS selector) with `click`, `fill`, `select`, `hover`, `press`, `type` or `scroll`, and `snapshot` again to see the result. Refs come from the latest snapshot; after the page changes, take a new one. Pass `snapshot: true` on an action to get the fresh tree back in the same call.\n\nActions: open (start the browser if needed, open or reuse tab `name`, navigate to `url`), goto, back, forward, reload, snapshot, click, fill (replace a field's value), type (key-by-key into the focused element, or into `target` after focusing it), press (key or chord like `Enter`, `Control+a`), select (pick <select> options by value or label), hover, scroll (`dx`/`dy` pixels, default one screen down), screenshot (viewport, `full_page`, or one `target`; returned as an image and optionally saved to `path`), evaluate (JavaScript expression in the page; promises are awaited; the JSON value is returned), wait (for `target` to be visible, `text` to appear, or `timeout` seconds), tabs (list tabs), close (one tab, or `all: true` to close the browser).\n\nTabs are named (default `main`). JavaScript dialogs are accepted unless `dialogs: \"dismiss\"`. The browser stays open across calls until `close` or the end of the session.";

const COMPUTER_DESCRIPTION: &str = "Coordinate-level control of a screen: take a screenshot, then click, move, drag, scroll, type or press keys at pixel positions read from it.\n\nBackends: `browser` (the viewport of a browser tab opened with the browser tool; coordinates are CSS pixels of the screenshot), `native` (this machine's desktop through mhc's bundled desktop engine; only after the user runs /computer on) and `desktop` (a Cua sandbox, or the host desktop once the user ran /computer on, through a Python daemon; needs Python 3.12/3.13 with `pip install cua`). The default is `browser` when a browser tab is open, else `native` when computer use is on, else `desktop`.\n\nActions: screenshot, click (`button`, `clicks` 1-3, `modifiers` held during the click), double_click, move, drag (`path` of at least two points), scroll (`dx`/`dy` at `x`,`y`), type (`text`), key (`keys`: a chord like `ctrl+s` or a list of chords), and for the desktop backend sandbox_start (`mode` local|cloud, `os`, `runtime`, `kind`, `version`, `region`; cloud reads CUA_API_KEY), sandbox_stop, sandbox_list, status.\n\nThe native backend also has: windows, displays, capabilities, status (stop state), ax_snapshot (`max_depth`), ax_query (`query`: {role, title, value, limit}), ax_element_at (`x`,`y`: pixels of the latest screenshot of the same target, or logical desktop points when there is none yet; element bounds in results are always logical desktop points), clipboard_read, clipboard_write (`value`), raise_window (`window`), ax_click (`ref`), ax_set_value (`ref`, `value`) and close (ends the engine session; computer use stays on). Pass `window` (an id from `windows`) to target one window instead of the whole desktop; coordinates are pixels of the latest screenshot of the same target. Input to a `window` is delivered in the background; when an error asks for it, pass `delivery: foreground` to click, double_click, move, drag, scroll, type, key or ax_click, which brings the window to the front for that action. If the user stopped computer input, input actions fail until the user resumes; tools cannot resume it. Prefer the browser tool's refs for web pages; use this when the page or app has no usable accessibility tree (canvas, custom widgets, native apps).";

/// Host settings for the tools.
#[derive(Clone, Debug)]
pub struct BrowserExtension {
    pub launch: LaunchOptions,
    /// Existing DevTools endpoint to attach to instead of launching (`$MAHO_BROWSER_CDP_URL`).
    pub cdp_url: Option<String>,
    /// Python for the desktop daemon.
    pub python: String,
    /// Owner-only folder for the desktop daemon script and oversized desktop screenshots.
    pub daemon_dir: PathBuf,
    /// Native computer use on the bundled desktop engine.
    pub computer: ComputerConfig,
}

fn env_var(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn falsy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

impl BrowserExtension {
    /// Settings from the environment: `$MAHO_BROWSER_PATH` (and the other executable variables),
    /// `$MAHO_BROWSER_HEADLESS` (default on), `$MAHO_BROWSER_CDP_URL`, `$MAHO_BROWSER_TRANSPORT`
    /// (`pipe` | `port`), `$MAHO_COMPUTER_PYTHON`. The host names `daemon_dir`: there is no default,
    /// because a shared temporary folder would let another user replace the daemon script.
    pub fn from_env(daemon_dir: PathBuf) -> Self {
        let mut launch = LaunchOptions {
            // Only an explicit variable is resolved here; the system lookup and the Chrome for
            // Testing download happen lazily in `Browser::launch`.
            executable: launch::EXECUTABLE_ENV
                .iter()
                .find_map(|key| env_var(key))
                .map(|value| PathBuf::from(value.trim())),
            ..LaunchOptions::default()
        };
        if let Some(headless) = env_var("MAHO_BROWSER_HEADLESS") {
            launch.headless = !falsy(&headless);
        }
        if env_var("MAHO_BROWSER_TRANSPORT").is_some_and(|value| value.eq_ignore_ascii_case("port"))
        {
            launch.transport = TransportKind::Port;
        }
        Self {
            launch,
            cdp_url: env_var("MAHO_BROWSER_CDP_URL"),
            python: default_python(&env_var),
            daemon_dir,
            computer: ComputerConfig::default(),
        }
    }
}

/// Tool state for one session.
pub struct Session {
    settings: BrowserExtension,
    cwd: PathBuf,
    browser: Option<Browser>,
    desktop: Option<DesktopDaemon>,
    native: NativeDesktop,
    /// The running tool calls, which can be aborted while one of them holds this session.
    calls: Calls,
    launch_notice: LaunchNotice,
}

/// What the user has to know about a browser launch, until a call has told it. It does not belong to
/// the browser, which may be closed before.
#[derive(Clone, Default)]
struct LaunchNotice(Arc<Mutex<Option<&'static str>>>);

impl LaunchNotice {
    fn set(&self, notice: &'static str) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(notice);
    }

    fn take(&self) -> Option<&'static str> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl Session {
    pub fn new(settings: BrowserExtension, cwd: &Path) -> Self {
        Self {
            native: NativeDesktop::new(settings.computer.clone(), settings.daemon_dir.clone(), cwd),
            settings,
            cwd: cwd.to_path_buf(),
            browser: None,
            desktop: None,
            calls: Calls::default(),
            launch_notice: LaunchNotice::default(),
        }
    }

    /// Closes the browser and the desktop daemon.
    pub fn close_all(&mut self) {
        if let Some(mut browser) = self.browser.take() {
            browser.close();
        }
        if let Some(mut desktop) = self.desktop.take() {
            desktop.shutdown();
        }
        self.native.shutdown();
    }

    fn browser_or_start(&mut self, params: &Value) -> Result<&mut Browser, String> {
        if self
            .browser
            .as_ref()
            .is_some_and(|browser| !browser.is_connected())
        {
            self.browser = None;
        }
        if self.browser.is_none() {
            let app = params.get("app").cloned().unwrap_or(Value::Null);
            let cdp_url = str_param(&app, "cdp_url").or_else(|| self.settings.cdp_url.clone());
            let browser = match cdp_url {
                Some(url) => Browser::connect(&url)?,
                None => {
                    let mut options = self.settings.launch.clone();
                    if let Some(path) = str_param(&app, "path") {
                        options.executable = Some(resolve_path(&self.cwd, &path));
                    }
                    if let Some(args) = app.get("args").and_then(Value::as_array) {
                        options.args = args
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect();
                    }
                    if let Some(headed) = params.get("headed").and_then(Value::as_bool) {
                        options.headless = !headed;
                    }
                    if let Some(viewport) = params.get("viewport") {
                        let width = viewport.get("width").and_then(Value::as_u64);
                        let height = viewport.get("height").and_then(Value::as_u64);
                        if let (Some(width), Some(height)) = (width, height) {
                            options.viewport = (
                                width.clamp(200, 4096) as u32,
                                height.clamp(200, 4096) as u32,
                            );
                        }
                    }
                    options.features = LaunchFeatures {
                        ignore_https_errors: bool_param(params, "ignore_https_errors"),
                        allow_file_access: bool_param(params, "allow_file_access"),
                    };
                    let browser = Browser::launch(&options)?;
                    if options.is_root {
                        self.launch_notice.set(launch::ROOT_NOTICE);
                    }
                    browser
                }
            };
            self.browser = Some(browser);
        }
        if let (Some(browser), Some(dialogs)) = (&self.browser, str_param(params, "dialogs")) {
            browser.client().set_accept_dialogs(dialogs != "dismiss");
        }
        self.browser
            .as_mut()
            .ok_or_else(|| "browser unavailable".into())
    }

    /// Refuses a `desktop` backend action that would touch the host desktop while computer use is off
    /// or stopped. Sandboxes are exempt, and so is asking the daemon for its status by name.
    fn desktop_guard(
        &mut self,
        action: &str,
        params: &Value,
        backend_named: bool,
    ) -> Result<(), String> {
        let sandboxed = match action {
            "sandbox_start" | "sandbox_stop" | "sandbox_list" => true,
            "status" if backend_named => true,
            _ => {
                str_param(params, "sandbox").is_some()
                    || self
                        .desktop
                        .as_ref()
                        .is_some_and(|daemon| daemon.target != DesktopTarget::Localhost)
            }
        };
        if sandboxed {
            Ok(())
        } else {
            self.native.host_desktop_guard()
        }
    }

    fn desktop_or_start(&mut self) -> Result<&mut DesktopDaemon, String> {
        // Such as the one that was ended to stop an action.
        self.desktop.take_if(DesktopDaemon::has_exited);
        if self.desktop.is_none() {
            let script = install_daemon_script(&self.settings.daemon_dir)?;
            self.desktop = Some(DesktopDaemon::start(
                &self.settings.python,
                &script,
                DAEMON_STARTUP_TIMEOUT,
            )?);
        }
        self.desktop
            .as_mut()
            .ok_or_else(|| "desktop daemon unavailable".into())
    }
}

pub(crate) fn str_param(params: &Value, key: &str) -> Option<String> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn bool_param(params: &Value, key: &str) -> bool {
    params.get(key).and_then(Value::as_bool).unwrap_or(false)
}

pub(crate) fn number_param(params: &Value, key: &str) -> Option<f64> {
    params.get(key).and_then(Value::as_f64)
}

fn required(params: &Value, key: &str, action: &str) -> Result<String, String> {
    str_param(params, key).ok_or_else(|| format!("`{action}` needs `{key}`"))
}

fn resolve_path(cwd: &Path, value: &str) -> PathBuf {
    let path = PathBuf::from(value);
    if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    }
}

fn timeout_param(params: &Value, default: Duration) -> Duration {
    number_param(params, "timeout")
        .filter(|seconds| *seconds > 0.0)
        .map_or(default, |seconds| {
            Duration::from_secs_f64(seconds.min(300.0))
        })
}

pub(crate) fn clip(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut cut = limit;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "{}\n… [truncated {} of {} chars; narrow with `selector`, `ref` or `max_depth`]",
        &text[..cut],
        text.len() - cut,
        text.len()
    )
}

/// What a tool call produced.
#[derive(Debug, Default, PartialEq)]
pub struct Output {
    pub text: String,
    pub image_png: Option<Vec<u8>>,
    pub details: Value,
}

impl Output {
    fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            image_png: None,
            details: Value::Null,
        }
    }

    pub(crate) fn into_result(self) -> ToolResult {
        let mut content = Vec::new();
        if let Some(image) = self.image_png {
            // The native engine degrades large captures to JPEG.
            let mime_type = if image.starts_with(&[0xFF, 0xD8, 0xFF]) {
                "image/jpeg"
            } else {
                "image/png"
            };
            content.push(ToolContent::Image {
                data: base64::engine::general_purpose::STANDARD.encode(image),
                mime_type: mime_type.into(),
            });
        }
        content.push(ToolContent::text(self.text));
        ToolResult {
            content,
            details: (!self.details.is_null()).then_some(self.details),
            structured_content: None,
            is_error: None,
        }
    }
}

fn settle_note(settled: bool) -> &'static str {
    if settled { "" } else { " (still loading)" }
}

/// Runs one `browser` action.
pub fn run_browser(session: &mut Session, params: &Value) -> Result<Output, String> {
    let action = required(params, "action", "browser")?;
    let name = str_param(params, "name").unwrap_or_else(|| DEFAULT_TAB.to_owned());
    let wait = match str_param(params, "wait_until") {
        Some(value) => WaitUntil::parse(&value).ok_or_else(|| {
            format!(
                "unknown wait_until {value:?}: use load, domcontentloaded, networkidle or commit"
            )
        })?,
        None => WaitUntil::Load,
    };
    match action.as_str() {
        "tabs" => {
            let Some(browser) = session.browser.as_ref() else {
                return Ok(Output::text("No browser is open."));
            };
            let targets = browser.targets()?;
            let mut text = format!("{} tab(s):", targets.len());
            for target in &targets {
                text.push_str(&format!(
                    "\n- {}: {} {}",
                    target.name.as_deref().unwrap_or("(not opened here)"),
                    target.url,
                    if target.title.is_empty() {
                        String::new()
                    } else {
                        format!("— {}", target.title)
                    }
                ));
            }
            Ok(Output {
                text,
                image_png: None,
                details: json!({"tabs": targets.iter().map(|t| json!({"name": t.name, "url": t.url, "title": t.title, "id": t.id})).collect::<Vec<_>>()}),
            })
        }
        "close" => {
            if bool_param(params, "all") {
                let had = session.browser.is_some();
                if let Some(mut browser) = session.browser.take() {
                    browser.close();
                }
                return Ok(Output::text(if had {
                    "Browser closed."
                } else {
                    "No browser is open."
                }));
            }
            let Some(browser) = session.browser.as_mut() else {
                return Ok(Output::text("No browser is open."));
            };
            if browser.close_tab(&name)? {
                Ok(Output::text(format!("Closed tab {name}.")))
            } else {
                Ok(Output::text(format!(
                    "No tab named {name}. Open tabs: {}",
                    browser.tab_names().join(", ")
                )))
            }
        }
        "open" => {
            let url = str_param(params, "url");
            let browser = session.browser_or_start(params)?;
            if let Some(target) = str_param(params.get("app").unwrap_or(&Value::Null), "target")
                && browser.tab(&name).is_none()
            {
                let found = browser
                    .targets()?
                    .into_iter()
                    .find(|info| {
                        info.id == target
                            || info.url.contains(&target)
                            || info.title.contains(&target)
                    })
                    .ok_or_else(|| format!("no open page matches {target:?}"))?;
                browser.adopt(&name, &found.id)?;
            }
            let settled = browser.open(&name, url.as_deref(), wait)?;
            after_action(
                session,
                params,
                &name,
                &format!("Tab {name} open{}", settle_note(settled)),
            )
        }
        _ => {
            let has_tab = session
                .browser
                .as_mut()
                .is_some_and(|browser| browser.tab(&name).is_some());
            if !has_tab {
                if action == "goto" {
                    // `goto` without `open` opens the tab first.
                    session.browser_or_start(params)?.open(&name, None, wait)?;
                } else if session.browser.is_none() {
                    return Err(format!(
                        "No browser tab {name:?} is open. Call the browser tool with action \"open\" first."
                    ));
                } else {
                    let names = session
                        .browser
                        .as_ref()
                        .map(Browser::tab_names)
                        .unwrap_or_default();
                    return Err(format!(
                        "No tab named {name:?}. Open tabs: {}",
                        names.join(", ")
                    ));
                }
            }
            page_action(session, params, &action, &name, wait)
        }
    }
}

fn page_action(
    session: &mut Session,
    params: &Value,
    action: &str,
    name: &str,
    wait: WaitUntil,
) -> Result<Output, String> {
    let cwd = session.cwd.clone();
    let browser = session.browser.as_mut().ok_or("No browser is open.")?;
    let page = browser
        .tab(name)
        .ok_or_else(|| format!("No tab named {name:?}."))?;
    let timeout = timeout_param(params, crate::page::NAVIGATION_TIMEOUT);
    let message = match action {
        "goto" => {
            let url = required(params, "url", action)?;
            let settled = page.goto(&url, wait, timeout)?;
            format!("Navigated to {url}{}", settle_note(settled))
        }
        "back" => format!("Went back{}", settle_note(page.history(-1, wait, timeout)?)),
        "forward" => format!(
            "Went forward{}",
            settle_note(page.history(1, wait, timeout)?)
        ),
        "reload" => format!("Reloaded{}", settle_note(page.reload(wait, timeout)?)),
        "snapshot" => {
            let snapshot = page.snapshot(&SnapshotOptions {
                interactive: bool_param(params, "interactive"),
                selector: str_param(params, "selector"),
                ref_id: str_param(params, "ref"),
                max_depth: params
                    .get("max_depth")
                    .and_then(Value::as_u64)
                    .map(|depth| depth as u32),
                max_chars: None,
            })?;
            let text = format!(
                "Page: {} — {}\n{} ref(s)\n{}",
                snapshot.url,
                snapshot.title,
                snapshot.refs,
                clip(&snapshot.tree, SNAPSHOT_LIMIT)
            );
            return Ok(Output {
                text,
                image_png: None,
                details: json!({"url": snapshot.url, "title": snapshot.title, "refs": snapshot.refs}),
            });
        }
        "click" => {
            let button = str_param(params, "button").unwrap_or_else(|| "left".into());
            let button = crate::page::parse_button(&button)
                .ok_or_else(|| format!("unknown button {button:?}"))?;
            let count = params
                .get("count")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .clamp(1, 3) as u32;
            match (
                str_param(params, "target"),
                number_param(params, "x"),
                number_param(params, "y"),
            ) {
                (Some(target), _, _) => {
                    let element = page.click(&target, button, count)?;
                    format!(
                        "Clicked {target} (<{}>) at ({:.0}, {:.0})",
                        element.tag, element.x, element.y
                    )
                }
                (None, Some(x), Some(y)) => {
                    page.mouse_click(x, y, button, count)?;
                    format!("Clicked at ({x:.0}, {y:.0})")
                }
                _ => {
                    return Err(
                        "`click` needs `target` (a ref or CSS selector) or `x` and `y`".into(),
                    );
                }
            }
        }
        "hover" => {
            let target = required(params, "target", action)?;
            page.hover(&target)?;
            format!("Hovering {target}")
        }
        "fill" => {
            let target = required(params, "target", action)?;
            let text = params
                .get("text")
                .and_then(Value::as_str)
                .ok_or("`fill` needs `text`")?;
            page.fill(&target, text)?;
            format!("Filled {target} ({} chars)", text.chars().count())
        }
        "type" => {
            let text = params
                .get("text")
                .and_then(Value::as_str)
                .ok_or("`type` needs `text`")?;
            if let Some(target) = str_param(params, "target") {
                page.focus(&target)?;
            }
            page.type_text(text)?;
            format!("Typed {} chars", text.chars().count())
        }
        "press" => {
            let keys = required(params, "keys", action)?;
            page.press(&keys)?;
            format!("Pressed {keys}")
        }
        "select" => {
            let target = required(params, "target", action)?;
            let values: Vec<String> = match params.get("values") {
                Some(Value::Array(values)) => values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
                Some(Value::String(value)) => vec![value.clone()],
                _ => str_param(params, "text").into_iter().collect(),
            };
            if values.is_empty() {
                return Err("`select` needs `values`".into());
            }
            let selected = page.select_option(&target, &values)?;
            format!("Selected {} in {target}", selected.join(", "))
        }
        "scroll" => {
            let dx = number_param(params, "dx").unwrap_or(0.0);
            let dy = number_param(params, "dy").unwrap_or(if dx == 0.0 { 600.0 } else { 0.0 });
            page.scroll(str_param(params, "target").as_deref(), dx, dy)?;
            format!("Scrolled by ({dx:.0}, {dy:.0})")
        }
        "screenshot" => {
            let png = page.screenshot(
                bool_param(params, "full_page"),
                str_param(params, "target").as_deref(),
            )?;
            let (width, height) = crate::computer::png_dimensions(&png)?;
            let mut text = format!("Screenshot {width}x{height}");
            if let Some(path) = str_param(params, "path") {
                let path = resolve_path(&cwd, &path);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
                }
                std::fs::write(&path, &png)
                    .map_err(|error| format!("cannot save {}: {error}", path.display()))?;
                text.push_str(&format!(", saved to {}", path.display()));
            }
            return Ok(Output {
                text,
                image_png: Some(png),
                details: json!({"width": width, "height": height}),
            });
        }
        "evaluate" => {
            let expression = params
                .get("expression")
                .or_else(|| params.get("code"))
                .and_then(Value::as_str)
                .ok_or("`evaluate` needs `expression`")?;
            let evaluated = page.evaluate(expression);
            if evaluated.is_err() && interrupt::is_aborted() {
                page.stop_script();
            }
            let value = evaluated?;
            let rendered = match &value {
                Value::String(text) => text.clone(),
                other => serde_json::to_string_pretty(other).unwrap_or_default(),
            };
            return Ok(Output {
                text: clip(&rendered, VALUE_LIMIT),
                image_png: None,
                details: json!({"type": match value { Value::Null => "null", Value::Bool(_) => "boolean", Value::Number(_) => "number", Value::String(_) => "string", Value::Array(_) => "array", Value::Object(_) => "object" }}),
            });
        }
        "wait" => {
            let target = str_param(params, "target");
            let text = str_param(params, "text");
            let budget = timeout_param(
                params,
                if target.is_some() || text.is_some() {
                    Duration::from_secs(10)
                } else {
                    Duration::from_secs(1)
                },
            );
            let found = page.wait_for(target.as_deref(), text.as_deref(), budget)?;
            match (target, text, found) {
                (None, None, _) => format!("Waited {:.1}s", budget.as_secs_f64()),
                (_, _, true) => "Condition met".to_owned(),
                (_, _, false) => {
                    return Err(format!(
                        "Timed out after {:.1}s waiting",
                        budget.as_secs_f64()
                    ));
                }
            }
        }
        other => {
            return Err(format!(
                "unknown browser action {other:?}: use open, goto, back, forward, reload, snapshot, click, fill, type, press, select, hover, scroll, screenshot, evaluate, wait, tabs or close"
            ));
        }
    };
    after_action(session, params, name, &message)
}

/// Appends the location, and the fresh snapshot when `snapshot: true`.
fn after_action(
    session: &mut Session,
    params: &Value,
    name: &str,
    message: &str,
) -> Result<Output, String> {
    let page = session
        .browser
        .as_mut()
        .and_then(|browser| browser.tab(name))
        .ok_or_else(|| format!("No tab named {name:?}."))?;
    let (url, title) = page.location().unwrap_or_default();
    let mut text = format!(
        "{message}.\nPage: {url}{}",
        if title.is_empty() {
            String::new()
        } else {
            format!(" — {title}")
        }
    );
    if bool_param(params, "snapshot") {
        match page.snapshot(&SnapshotOptions {
            interactive: bool_param(params, "interactive"),
            ..SnapshotOptions::default()
        }) {
            Ok(snapshot) => text.push_str(&format!(
                "\n{} ref(s)\n{}",
                snapshot.refs,
                clip(&snapshot.tree, SNAPSHOT_LIMIT)
            )),
            Err(error) => text.push_str(&format!("\n(snapshot failed: {error})")),
        }
    }
    Ok(Output {
        text,
        image_png: None,
        details: json!({"tab": name, "url": url, "title": title}),
    })
}

fn point(params: &Value) -> Result<Point, String> {
    match (number_param(params, "x"), number_param(params, "y")) {
        (Some(x), Some(y)) => Ok(Point { x, y }),
        _ => Err("this action needs `x` and `y`".into()),
    }
}

pub(crate) fn string_list(params: &Value, key: &str) -> Vec<String> {
    match params.get(key) {
        Some(Value::String(value)) => vec![value.clone()],
        Some(Value::Array(values)) => values
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

fn computer_actions(
    backend: &mut dyn ComputerBackend,
    action: &str,
    params: &Value,
) -> Result<Output, String> {
    let label = backend.label();
    let text = match action {
        "screenshot" => {
            let shot = backend.screenshot()?;
            return Ok(Output {
                text: format!("Screenshot {}x{} ({label})", shot.width, shot.height),
                details: json!({"width": shot.width, "height": shot.height, "backend": label}),
                image_png: Some(shot.png),
            });
        }
        "click" | "double_click" => {
            let at = point(params)?;
            let button = str_param(params, "button").unwrap_or_else(|| "left".into());
            if !matches!(button.as_str(), "left" | "right" | "middle") {
                return Err(format!("unknown button {button:?}"));
            }
            let clicks = if action == "double_click" {
                2
            } else {
                params
                    .get("clicks")
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .clamp(1, 3) as u32
            };
            backend.click(at, &button, clicks, &string_list(params, "modifiers"))?;
            format!(
                "{button} click x{clicks} at ({:.0}, {:.0}) on {label}",
                at.x, at.y
            )
        }
        "move" => {
            let at = point(params)?;
            backend.move_to(at)?;
            format!("Moved to ({:.0}, {:.0}) on {label}", at.x, at.y)
        }
        "drag" => {
            let path: Vec<Point> = params
                .get("path")
                .and_then(Value::as_array)
                .map(|points| points.iter().filter_map(|p| point(p).ok()).collect())
                .unwrap_or_default();
            backend.drag(&path)?;
            format!("Dragged through {} points on {label}", path.len())
        }
        "scroll" => {
            let at = point(params)?;
            let dx = number_param(params, "dx").unwrap_or(0.0);
            let dy = number_param(params, "dy").unwrap_or(0.0);
            backend.scroll(at, dx, dy)?;
            format!(
                "Scrolled ({dx:.0}, {dy:.0}) at ({:.0}, {:.0}) on {label}",
                at.x, at.y
            )
        }
        "type" => {
            let text = params
                .get("text")
                .and_then(Value::as_str)
                .ok_or("`type` needs `text`")?;
            backend.type_text(text)?;
            format!("Typed {} chars on {label}", text.chars().count())
        }
        "key" => {
            let chords = string_list(params, "keys");
            if chords.is_empty() {
                return Err("`key` needs `keys`".into());
            }
            backend.keys(&chords)?;
            format!("Pressed {} on {label}", chords.join(", "))
        }
        other => {
            return Err(format!(
                "unknown computer action {other:?}: use screenshot, click, double_click, move, drag, scroll, type, key, sandbox_start, sandbox_stop, sandbox_list or status"
            ));
        }
    };
    Ok(Output::text(text))
}

/// Runs one `computer` action.
pub fn run_computer(session: &mut Session, params: &Value) -> Result<Output, String> {
    let action = required(params, "action", "computer")?;
    let name = str_param(params, "name").unwrap_or_else(|| DEFAULT_TAB.to_owned());
    let has_tab = session
        .browser
        .as_mut()
        .is_some_and(|browser| browser.tab(&name).is_some());
    let named = str_param(params, "backend");
    let backend_named = named.is_some();
    let backend = named.unwrap_or_else(|| {
        if has_tab {
            "browser"
        } else if session.native.is_on() {
            "native"
        } else {
            "desktop"
        }
        .to_owned()
    });
    if backend != "native"
        && params
            .get("delivery")
            .is_some_and(|delivery| !delivery.is_null())
    {
        return Err("`delivery` works only with backend: \"native\"".into());
    }
    if backend == "desktop" {
        session.desktop_guard(&action, params, backend_named)?;
    }
    match (backend.as_str(), action.as_str()) {
        ("native", _) => session.native.run(&action, params),
        ("browser", "status" | "sandbox_start" | "sandbox_stop" | "sandbox_list") => Err(format!(
            "`{action}` is a desktop backend action; pass backend: \"desktop\""
        )),
        ("browser", _) => {
            let page = session
                .browser
                .as_mut()
                .and_then(|browser| browser.tab(&name))
                .ok_or_else(|| format!("No browser tab {name:?} is open. Open one with the browser tool, or use backend: \"desktop\"."))?;
            computer_actions(&mut PageComputer { page }, &action, params)
        }
        ("desktop", "status") => {
            let daemon = session.desktop_or_start()?;
            let ready = daemon.ready.clone();
            let label = daemon.label();
            let sandboxes = daemon.list_sandboxes().unwrap_or_default();
            Ok(Output {
                text: format!(
                    "Desktop daemon {} ({}); cua {}; target: {label}; {} sandbox(es)",
                    ready.version,
                    session.settings.python,
                    match (&ready.cua_version, ready.cua_available) {
                        (Some(version), true) => format!("{version} available"),
                        (None, true) => "available".to_owned(),
                        _ => format!(
                            "unavailable ({})",
                            ready.cua_import_error.as_deref().unwrap_or("not installed")
                        ),
                    },
                    sandboxes.len()
                ),
                image_png: None,
                details: json!({"cuaAvailable": ready.cua_available, "target": label, "sandboxes": sandboxes}),
            })
        }
        ("desktop", "sandbox_start") => {
            let daemon = session.desktop_or_start()?;
            let mode = str_param(params, "mode").unwrap_or_else(|| "local".into());
            let api_key = if mode == "cloud" {
                env_var("CUA_API_KEY")
            } else {
                None
            };
            if mode == "cloud" && api_key.is_none() {
                return Err("cloud sandboxes need CUA_API_KEY in the environment".into());
            }
            let name = daemon.start_sandbox(&SandboxRequest {
                mode,
                name: str_param(params, "sandbox"),
                os: str_param(params, "os").unwrap_or_else(|| "linux".into()),
                version: str_param(params, "version"),
                kind: str_param(params, "kind"),
                runtime: str_param(params, "runtime"),
                api_key,
                region: str_param(params, "region"),
            })?;
            Ok(Output::text(format!(
                "Sandbox {name} started; it is now the desktop target."
            )))
        }
        ("desktop", "sandbox_stop") => {
            let daemon = session.desktop_or_start()?;
            let name = match str_param(params, "sandbox") {
                Some(name) => name,
                None => match &daemon.target {
                    DesktopTarget::Sandbox(name) => name.clone(),
                    DesktopTarget::Localhost => {
                        return Err("`sandbox_stop` needs `sandbox`".into());
                    }
                },
            };
            daemon.stop_sandbox(&name)?;
            Ok(Output::text(format!("Sandbox {name} stopped.")))
        }
        ("desktop", "sandbox_list") => {
            let sandboxes = session.desktop_or_start()?.list_sandboxes()?;
            let mut text = format!("{} sandbox(es)", sandboxes.len());
            for sandbox in &sandboxes {
                text.push_str(&format!(
                    "\n- {} ({}, {}, {})",
                    sandbox.get("name").and_then(Value::as_str).unwrap_or("?"),
                    sandbox.get("mode").and_then(Value::as_str).unwrap_or("?"),
                    sandbox
                        .get("os_type")
                        .and_then(Value::as_str)
                        .unwrap_or("?"),
                    sandbox.get("status").and_then(Value::as_str).unwrap_or("?"),
                ));
            }
            Ok(Output {
                text,
                image_png: None,
                details: json!({"sandboxes": sandboxes}),
            })
        }
        ("desktop", _) => {
            let daemon = session.desktop_or_start()?;
            if let Some(sandbox) = str_param(params, "sandbox") {
                daemon.target = DesktopTarget::Sandbox(sandbox);
            }
            computer_actions(daemon, &action, params)
        }
        (other, _) => Err(format!(
            "unknown computer backend {other:?}: use browser, native or desktop"
        )),
    }
}

fn browser_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {"type": "string", "enum": ["open", "goto", "back", "forward", "reload", "snapshot", "click", "fill", "type", "press", "select", "hover", "scroll", "screenshot", "evaluate", "wait", "tabs", "close"], "description": "operation"},
            "name": {"type": "string", "description": "tab name (default 'main')"},
            "url": {"type": "string", "description": "URL for open/goto"},
            "target": {"type": "string", "description": "element: a snapshot ref like e12 or a CSS selector"},
            "text": {"type": "string", "description": "text for fill/type, or text to wait for"},
            "keys": {"type": "string", "description": "key or chord for press, e.g. Enter, Control+a"},
            "values": {"type": "array", "items": {"type": "string"}, "description": "option values or labels for select"},
            "button": {"type": "string", "enum": ["left", "right", "middle"]},
            "count": {"type": "integer", "description": "click count (1-3)"},
            "x": {"type": "number", "description": "viewport x for a coordinate click"},
            "y": {"type": "number", "description": "viewport y for a coordinate click"},
            "dx": {"type": "number", "description": "horizontal scroll in pixels"},
            "dy": {"type": "number", "description": "vertical scroll in pixels (default 600)"},
            "expression": {"type": "string", "description": "JavaScript expression for evaluate"},
            "interactive": {"type": "boolean", "description": "snapshot only interactive elements"},
            "selector": {"type": "string", "description": "snapshot only this CSS subtree"},
            "ref": {"type": "string", "description": "snapshot only this ref's subtree"},
            "max_depth": {"type": "integer", "description": "snapshot depth limit"},
            "snapshot": {"type": "boolean", "description": "return a fresh snapshot after the action"},
            "full_page": {"type": "boolean", "description": "screenshot the whole page"},
            "path": {"type": "string", "description": "also save the screenshot PNG here (cwd-relative)"},
            "wait_until": {"type": "string", "enum": ["load", "domcontentloaded", "networkidle", "commit"], "description": "navigation wait condition"},
            "timeout": {"type": "number", "description": "timeout in seconds"},
            "dialogs": {"type": "string", "enum": ["accept", "dismiss"], "description": "how JavaScript dialogs are answered"},
            "headed": {"type": "boolean", "description": "show the browser window (first open only)"},
            "viewport": {"type": "object", "properties": {"width": {"type": "number"}, "height": {"type": "number"}}, "required": ["width", "height"]},
            "ignore_https_errors": {"type": "boolean"},
            "allow_file_access": {"type": "boolean"},
            "app": {"type": "object", "description": "browser to use (first open only)", "properties": {
                "path": {"type": "string", "description": "browser executable to launch"},
                "cdp_url": {"type": "string", "description": "existing DevTools endpoint (http://host:port or ws://...)"},
                "args": {"type": "array", "items": {"type": "string"}, "description": "extra browser switches"},
                "target": {"type": "string", "description": "URL/title substring or id of an existing page to drive"}
            }},
            "all": {"type": "boolean", "description": "close: close the whole browser"}
        },
        "required": ["action"]
    })
}

fn computer_schema() -> Value {
    let point = json!({"type": "object", "properties": {"x": {"type": "number"}, "y": {"type": "number"}}, "required": ["x", "y"]});
    json!({
        "type": "object",
        "properties": {
            "action": {"type": "string", "enum": ["screenshot", "click", "double_click", "move", "drag", "scroll", "type", "key", "sandbox_start", "sandbox_stop", "sandbox_list", "status", "windows", "displays", "capabilities", "ax_snapshot", "ax_query", "ax_element_at", "clipboard_read", "clipboard_write", "raise_window", "ax_click", "ax_set_value", "close"]},
            "backend": {"type": "string", "enum": ["browser", "native", "desktop"], "description": "default: browser when a browser tab is open, else native when computer use is on, else desktop"},
            "window": {"type": "string", "description": "native: window id (from windows) to target instead of the whole desktop"},
            "delivery": {"type": "string", "enum": ["background", "foreground"], "description": "native: background (default), or foreground to bring the window to the front for this action"},
            "ref": {"type": "string", "description": "native: accessibility element ref for ax_click/ax_set_value"},
            "value": {"type": "string", "description": "native: text for ax_set_value or clipboard_write"},
            "query": {"type": "object", "description": "native ax_query filter", "properties": {"role": {"type": "string"}, "title": {"type": "string"}, "value": {"type": "string"}, "limit": {"type": "integer"}}},
            "max_depth": {"type": "integer", "description": "native ax_snapshot depth limit"},
            "timeout": {"type": "number", "description": "native: per-request timeout in seconds (default 60, more for long text; at most 300)"},
            "name": {"type": "string", "description": "browser tab (default 'main')"},
            "x": {"type": "number"},
            "y": {"type": "number"},
            "button": {"type": "string", "enum": ["left", "right", "middle"]},
            "clicks": {"type": "integer", "description": "1-3"},
            "modifiers": {"type": "array", "items": {"type": "string"}, "description": "keys held during a click (browser backend)"},
            "path": {"type": "array", "items": point, "description": "drag path, at least two points"},
            "dx": {"type": "number"},
            "dy": {"type": "number"},
            "text": {"type": "string"},
            "keys": {"description": "chord like ctrl+s, or a list of chords", "anyOf": [{"type": "string"}, {"type": "array", "items": {"type": "string"}}]},
            "sandbox": {"type": "string", "description": "sandbox name"},
            "mode": {"type": "string", "enum": ["local", "cloud"]},
            "os": {"type": "string", "enum": ["linux", "macos", "windows", "android"]},
            "runtime": {"type": "string", "enum": ["auto", "docker", "qemu", "lume", "tart"]},
            "kind": {"type": "string", "enum": ["vm", "container"]},
            "version": {"type": "string"},
            "region": {"type": "string"}
        },
        "required": ["action"]
    })
}

type Runner = fn(&mut Session, &Value) -> Result<Output, String>;

/// Runs one action on a blocking thread. It ends when `signal` is aborted; `warn` hears when it may
/// go on all the same. A launch notice joins the result or the error; `warn` tells it when nobody
/// reads them because the call was aborted.
async fn run_blocking(
    session: Arc<Mutex<Session>>,
    calls: &Calls,
    notice: &LaunchNotice,
    params: Value,
    runner: Runner,
    signal: &AbortSignal,
    warn: &Warn,
) -> Result<ToolResult, ToolError> {
    let call = calls.begin();
    let (launched, warn_aborted) = (notice.clone(), Arc::clone(warn));
    let job = move || {
        let mut session = session.lock().unwrap_or_else(PoisonError::into_inner);
        // The call may have been aborted while it waited for the session.
        interrupt::check()?;
        let outcome = runner(&mut session, &params).map(Output::into_result);
        drop(session);
        if interrupt::is_aborted()
            && let Some(notice) = launched.take()
        {
            warn_aborted(notice);
        }
        outcome
    };
    let outcome = call
        .run(signal, warn, job)
        .await
        .and_then(|outcome| outcome.map_err(ToolError::Message));
    // Taken only now: a call that was dropped before leaves the notice to the next one.
    let Some(notice) = notice.take() else {
        return outcome;
    };
    match outcome {
        Ok(mut result) => {
            result.content.push(ToolContent::text(notice));
            Ok(result)
        }
        Err(ToolError::Message(message)) => Err(ToolError::Message(format!("{message}\n{notice}"))),
        Err(error) => {
            warn(notice);
            Err(error)
        }
    }
}

/// Warns the user of the call with this `context`, also after the call.
fn user_warning(context: Option<&dyn ToolContext>) -> Warn {
    let context = context
        .and_then(ToolContext::as_any)
        .and_then(|any| any.downcast_ref::<ExtensionContext>());
    let ui = context
        .filter(|context| context.has_ui)
        .map(|context| Arc::clone(&context.ui));
    Arc::new(move |message: &str| match &ui {
        Some(ui) => ui.notify(message, NotificationType::Warning),
        None => maho_ext_api::diagnostic(message),
    })
}

fn calls_of(session: &Mutex<Session>) -> Calls {
    session
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .calls
        .clone()
}

fn launch_notice_of(session: &Mutex<Session>) -> LaunchNotice {
    session
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .launch_notice
        .clone()
}

fn define(
    session: &Arc<Mutex<Session>>,
    name: &str,
    label: &str,
    description: &str,
    parameters: Value,
    runner: Runner,
) -> ToolDefinition {
    let calls = calls_of(session);
    let notice = launch_notice_of(session);
    let session = Arc::clone(session);
    let mut definition = ToolDefinition::new(
        name,
        description,
        parameters,
        Arc::new(move |call: ToolCall<'_>| {
            let session = Arc::clone(&session);
            let calls = calls.clone();
            let notice = notice.clone();
            Box::pin(async move {
                let warn = user_warning(call.context);
                run_blocking(
                    session,
                    &calls,
                    &notice,
                    call.params,
                    runner,
                    &call.signal,
                    &warn,
                )
                .await
            })
        }),
    );
    label.clone_into(&mut definition.label);
    definition.execution_mode = Some(ToolExecutionMode::Sequential);
    definition
}

const COMPUTER_ACTIONS_DESCRIPTION: &str = "Coordinate-only control of this machine's desktop through mhc's bundled desktop engine (available after the user runs /computer on). Actions: screenshot, click/double_click (`x`, `y`, `button`), move (`x`, `y`), drag (`x`, `y` to `to_x`, `to_y`), scroll (`scroll_x`/`scroll_y` in pixels at `x`, `y`; positive is right/down, one wheel notch is about 40 px), type (`text`), keypress (`keys`: keys pressed together), wait (`ms`, at most 30000), batch (`actions`: up to 50 of the other actions, run in order, stopping at the first failure, when the call is cancelled, or when the user stops computer input). `include_screenshot` captures the screen after the action; `timeout` limits each action in seconds. Coordinates are pixels of the latest screenshot. Fields an action does not use are refused with COMPUTER_INVALID_ARGUMENTS before any input.";

fn computer_actions_schema() -> Value {
    let step = json!({
        "action": {"type": "string", "enum": ["screenshot", "click", "double_click", "move", "drag", "scroll", "type", "keypress", "wait"]},
        "x": {"type": "number"},
        "y": {"type": "number"},
        "button": {"type": "string", "enum": ["left", "right", "middle"], "default": "left"},
        "to_x": {"type": "number"},
        "to_y": {"type": "number"},
        "scroll_x": {"type": "number"},
        "scroll_y": {"type": "number"},
        "text": {"type": "string"},
        "keys": {"type": "array", "items": {"type": "string"}, "minItems": 1},
        "ms": {"type": "integer", "minimum": 0, "maximum": native_desktop::MAX_WAIT_MS},
        "timeout": {"type": "number", "exclusiveMinimum": 0},
        "include_screenshot": {"type": "boolean"}
    });
    let mut properties = step.clone();
    properties["action"] = json!({"type": "string", "enum": ["screenshot", "click", "double_click", "move", "drag", "scroll", "type", "keypress", "wait", "batch"]});
    properties["actions"] = json!({"type": "array", "maxItems": native_desktop::MAX_BATCH_STEPS, "items": {"type": "object", "properties": step, "required": ["action"]}});
    json!({"type": "object", "properties": properties, "required": ["action"]})
}

fn native_of(session: &mut Session) -> &mut NativeDesktop {
    &mut session.native
}

/// The tool definitions over one session.
pub fn tool_definitions(session: &Arc<Mutex<Session>>) -> Vec<ToolDefinition> {
    let (native_on, cua_adapter) = {
        let session = session.lock().unwrap_or_else(PoisonError::into_inner);
        (session.native.active_flag(), session.native.cua_adapter())
    };
    let mut computer = define(
        session,
        "computer",
        "Computer",
        COMPUTER_DESCRIPTION,
        computer_schema(),
        run_computer,
    );
    computer.permission_parser = Some(Arc::new(move |params: &Value, _cwd: &Path| {
        native_desktop::computer_permission(params, native_on.load(Ordering::SeqCst))
    }));
    let mut definitions = vec![
        define(
            session,
            "browser",
            "Browser",
            BROWSER_DESCRIPTION,
            browser_schema(),
            run_browser,
        ),
        computer,
    ];
    if cua_adapter {
        let shared = Arc::clone(session);
        let calls = calls_of(session);
        let mut actions = ToolDefinition::new(
            "computer_actions",
            COMPUTER_ACTIONS_DESCRIPTION,
            computer_actions_schema(),
            Arc::new(move |call: ToolCall<'_>| {
                let (shared, calls) = (Arc::clone(&shared), calls.clone());
                Box::pin(async move {
                    let warn = user_warning(call.context);
                    native_desktop::run_cua(
                        shared,
                        native_of,
                        call.params,
                        call.signal,
                        &calls,
                        &warn,
                    )
                    .await
                })
            }),
        );
        "Computer actions".clone_into(&mut actions.label);
        actions.execution_mode = Some(ToolExecutionMode::Sequential);
        actions.permission_parser = Some(Arc::new(|params: &Value, _cwd: &Path| {
            native_desktop::cua_permission(params)
        }));
        definitions.push(actions);
    }
    definitions
}

fn computer_completions(prefix: &str) -> Vec<AutocompleteItem> {
    let prefix = prefix.trim();
    native_desktop::SUBCOMMANDS
        .iter()
        .filter(|word| word.starts_with(prefix))
        .map(|word| AutocompleteItem {
            value: (*word).to_owned(),
            label: (*word).to_owned(),
            description: None,
        })
        .collect()
}

/// Runs one `/computer` command given when `stops_seen` stops had been made. `stop` does not wait
/// for the session, which a running action holds, and `off` ends that action first.
fn run_computer_command(
    session: &Mutex<Session>,
    stop: &StopHandle,
    calls: &Calls,
    stops_seen: u64,
    args: &str,
    session_dir: Option<&Path>,
) -> CommandReply {
    match args.trim() {
        "stop" => {
            let reply = stop.stop();
            // The engine stops its own action; the daemon does not hear of the stop.
            calls.abort_desktop(&[DesktopUse::Daemon], native_desktop::USER_STOPPED);
            return reply;
        }
        "off" => calls.abort_desktop(
            &[DesktopUse::Engine, DesktopUse::Daemon],
            native_desktop::TURNED_OFF,
        ),
        _ => {}
    }
    session
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .native
        .command_after(stops_seen, args, session_dir)
}

/// `/computer on|off|status|stop|resume`, on hosts the desktop engine supports.
fn register_computer_command(api: &mut ExtensionApi, session: &Arc<Mutex<Session>>) {
    let stop = {
        let session = session.lock().unwrap_or_else(PoisonError::into_inner);
        if !session.native.host_supported() {
            return;
        }
        session.native.stop_handle()
    };
    let calls = calls_of(session);
    let session = Arc::clone(session);
    api.register_command_with_completions(
        "computer",
        Some("Native computer use: on, off, status, stop or resume".into()),
        Some("on|off|status|stop|resume".into()),
        Arc::new(move |args, ctx| {
            let session = Arc::clone(&session);
            let stop = stop.clone();
            let calls = calls.clone();
            let stops_seen = stop.stops();
            let args = args.to_owned();
            let session_dir = ctx.session_manager.get_session_dir();
            Box::pin(async move {
                let job = move || {
                    run_computer_command(
                        &session,
                        &stop,
                        &calls,
                        stops_seen,
                        &args,
                        session_dir.as_deref(),
                    )
                };
                let reply = match tokio::runtime::Handle::try_current() {
                    Ok(handle) => handle.spawn_blocking(job).await.unwrap_or_else(|error| {
                        CommandReply::Warning(format!("/computer failed: {error}"))
                    }),
                    Err(_) => job(),
                };
                let kind = match &reply {
                    CommandReply::Info(_) => NotificationType::Info,
                    CommandReply::Warning(_) => NotificationType::Warning,
                };
                ctx.ui.notify(reply.text(), kind);
                if !ctx.has_ui {
                    maho_ext_api::diagnostic(reply.text());
                }
                Ok(())
            })
        }),
        Arc::new(|prefix| {
            let items = computer_completions(prefix);
            Box::pin(async move { Ok(Some(items)) })
        }),
    );
}

/// Closes the browser and the desktop connections. A running action holds the session until it ends,
/// so it is ended first.
fn end_session(session: &Mutex<Session>, calls: &Calls) {
    calls.abort_all(SESSION_ENDED);
    session
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .close_all();
}

impl Extension for BrowserExtension {
    fn register(&self, api: &mut ExtensionApi) {
        let session = Arc::new(Mutex::new(Session::new(self.clone(), &api.cwd)));
        for definition in tool_definitions(&session) {
            if let Err(error) = api.try_register_tool(definition) {
                maho_ext_api::diagnostic(&format!("browser: {error}"));
            }
        }
        register_computer_command(api, &session);
        crate::skill_bridge::register(api);
        let calls = calls_of(&session);
        api.on(
            EventKind::SessionShutdown,
            Arc::new(move |_event, _ctx| {
                let session = Arc::clone(&session);
                let calls = calls.clone();
                Box::pin(async move {
                    let close = move || end_session(&session, &calls);
                    match tokio::runtime::Handle::try_current() {
                        Ok(handle) => {
                            let _ = handle.spawn_blocking(close).await;
                        }
                        Err(_) => close(),
                    }
                    Ok(EventResult::None)
                })
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> Session {
        Session::new(
            BrowserExtension {
                launch: LaunchOptions {
                    executable: Some(PathBuf::from("/nonexistent/chromium")),
                    ..LaunchOptions::default()
                },
                cdp_url: None,
                python: "python3".into(),
                daemon_dir: std::env::temp_dir().join("maho-computer-test"),
                computer: ComputerConfig::default(),
            },
            Path::new("/tmp"),
        )
    }

    #[test]
    fn actions_without_a_browser_explain_what_to_do() {
        let mut session = session();
        assert_eq!(
            run_browser(&mut session, &json!({"action": "tabs"})).map(|o| o.text),
            Ok("No browser is open.".into())
        );
        assert_eq!(
            run_browser(&mut session, &json!({"action": "close", "all": true})).map(|o| o.text),
            Ok("No browser is open.".into())
        );
        let error = run_browser(&mut session, &json!({"action": "click", "target": "e1"}))
            .err()
            .unwrap_or_default();
        assert!(error.contains("action \"open\" first"), "{error}");
        assert!(run_browser(&mut session, &json!({})).is_err());
        let launch = run_browser(
            &mut session,
            &json!({"action": "open", "url": "about:blank"}),
        )
        .err()
        .unwrap_or_default();
        assert!(launch.contains("/nonexistent/chromium"), "{launch}");
        let bad_wait = run_browser(
            &mut session,
            &json!({"action": "goto", "url": "x", "wait_until": "soon"}),
        )
        .err()
        .unwrap_or_default();
        assert!(bad_wait.contains("wait_until"), "{bad_wait}");
    }

    #[test]
    fn computer_browser_backend_needs_a_tab() {
        let mut session = session();
        let error = run_computer(
            &mut session,
            &json!({"action": "screenshot", "backend": "browser"}),
        )
        .err()
        .unwrap_or_default();
        assert!(error.contains("No browser tab"), "{error}");
        let error = run_computer(
            &mut session,
            &json!({"action": "status", "backend": "browser"}),
        )
        .err()
        .unwrap_or_default();
        assert!(error.contains("desktop backend action"), "{error}");
        assert!(
            run_computer(&mut session, &json!({"action": "click", "backend": "moon"})).is_err()
        );
    }

    #[test]
    fn the_host_desktop_is_refused_until_computer_use_is_on() {
        // Given computer use is off, no browser tab is open and no daemon ran
        let dir = tempfile::tempdir().expect("tempdir");
        let mut settings = session().settings;
        settings.computer.host_supported = true;
        settings.python = "/nonexistent/python3".into();
        settings.daemon_dir = dir.path().join("computer-use");
        let daemon_dir = settings.daemon_dir.clone();
        let mut session = Session::new(settings, dir.path());
        // When the agent acts on the host desktop, by name or by default
        for params in [
            json!({"action": "click", "x": 1, "y": 2, "backend": "desktop"}),
            json!({"action": "screenshot", "backend": "desktop"}),
            json!({"action": "type", "text": "a"}),
            json!({"action": "status"}),
        ] {
            let refused = run_computer(&mut session, &params).err();
            // Then it is refused before the daemon script is written or Python starts
            assert_eq!(
                refused.as_deref(),
                Some(native_desktop::HOST_DESKTOP_OFF),
                "{params}"
            );
        }
        assert!(!daemon_dir.exists());
        // And sandbox actions, and the daemon's status by name, still get as far as Python
        for params in [
            json!({"action": "sandbox_start"}),
            json!({"action": "sandbox_list"}),
            json!({"action": "status", "backend": "desktop"}),
            json!({"action": "click", "x": 1, "y": 2, "backend": "desktop", "sandbox": "sb"}),
        ] {
            let error = run_computer(&mut session, &params)
                .err()
                .unwrap_or_default();
            assert!(
                error.contains("cannot start the desktop daemon"),
                "{params}: {error}"
            );
        }
    }

    /// Answers every request like a working daemon and logs it beside the script. Run as
    /// `sh -u SCRIPT`, the way the real one is run by Python.
    #[cfg(unix)]
    const FAKE_DAEMON: &str = r#"
printf '%s\n' '{"type":"ready","version":"fake","cuaAvailable":true}'
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$0.log"
  id=${line#*'"id":'}
  printf '{"id":%s,"result":{"name":"sb"}}\n' "${id%%,*}"
  case $line in *'"method":"shutdown"'*) exit 0 ;; esac
done
"#;

    #[cfg(unix)]
    #[test]
    fn host_desktop_actions_reach_the_daemon_only_while_computer_use_is_on() {
        // Given a running daemon and computer use turned on by the user
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("daemon.sh");
        std::fs::write(&script, FAKE_DAEMON).expect("fake daemon");
        let log = dir.path().join("daemon.sh.log");
        let clicks = || -> Vec<Value> {
            std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|request| request["method"] == "click")
                .map(|request| request["params"]["target_kind"].clone())
                .collect()
        };
        let mut native = native_desktop::tests::fixture(json!({}), &[]);
        native_desktop::tests::turn_on(&mut native);
        let mut session = session();
        session.native = native.desktop;
        session.desktop = Some(
            DesktopDaemon::start("sh", &script, DAEMON_STARTUP_TIMEOUT)
                .unwrap_or_else(|error| panic!("{error}")),
        );
        let click = json!({"action": "click", "x": 1, "y": 2, "backend": "desktop"});
        // When the agent clicks on the host desktop
        let clicked = run_computer(&mut session, &click).map(|output| output.text);
        // Then the daemon receives the click
        assert_eq!(clicked, Ok("left click x1 at (1, 2) on desktop".into()));
        assert_eq!(clicks(), [json!("localhost")]);

        // When the user stops computer input, then turns computer use off
        session.native.command("stop", None);
        let stopped = run_computer(&mut session, &click).err();
        session.native.command("off", None);
        let off = run_computer(&mut session, &click).err();
        // Then both clicks are refused and never sent
        assert_eq!(stopped.as_deref(), Some(native_desktop::USER_STOPPED));
        assert_eq!(off.as_deref(), Some(native_desktop::HOST_DESKTOP_OFF));
        assert_eq!(clicks().len(), 1);

        // When a sandbox becomes the target while computer use is off
        run_computer(&mut session, &json!({"action": "sandbox_start"})).expect("sandbox");
        let sandboxed = run_computer(&mut session, &click).map(|output| output.text);
        // Then the click goes to the sandbox, and the host is refused again once it is stopped
        assert_eq!(
            sandboxed,
            Ok("left click x1 at (1, 2) on sandbox sb".into())
        );
        assert_eq!(clicks(), [json!("localhost"), json!("sandbox")]);
        run_computer(&mut session, &json!({"action": "sandbox_stop"})).expect("sandbox stop");
        let host = run_computer(&mut session, &click).err();
        assert_eq!(host.as_deref(), Some(native_desktop::HOST_DESKTOP_OFF));
        assert_eq!(clicks().len(), 2);
    }

    /// What an action on its own thread did: its outcome and the warnings to the user.
    type Ended = (Result<ToolResult, ToolError>, Vec<String>);

    const WAIT: Duration = Duration::from_secs(30);

    fn start(
        session: &Arc<Mutex<Session>>,
        runner: Runner,
        params: Value,
        signal: &AbortSignal,
    ) -> std::sync::mpsc::Receiver<Ended> {
        let (sender, ended) = std::sync::mpsc::channel();
        let (session, signal) = (Arc::clone(session), signal.clone());
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .expect("runtime");
            let warnings = Arc::new(Mutex::new(Vec::new()));
            let warned = Arc::clone(&warnings);
            let warn: Warn = Arc::new(move |message: &str| {
                warned
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(message.to_owned());
            });
            let calls = calls_of(&session);
            let notice = launch_notice_of(&session);
            let outcome = runtime.block_on(run_blocking(
                session, &calls, &notice, params, runner, &signal, &warn,
            ));
            let warnings =
                std::mem::take(&mut *warnings.lock().unwrap_or_else(PoisonError::into_inner));
            let _ = sender.send((outcome, warnings));
        });
        ended
    }

    #[test]
    fn a_cancelled_native_action_is_stopped_in_the_engine() {
        // Given an engine that runs a click until it is told to give it up
        let mut native = native_desktop::tests::fixture(json!({}), &["hold-click"]);
        native_desktop::tests::turn_on(&mut native);
        let (desktop, engine) = native.split();
        let mut session = session();
        session.native = desktop;
        let session = Arc::new(Mutex::new(session));
        let signal = AbortSignal::default();
        let click = json!({"action": "click", "x": 1, "y": 1, "backend": "native"});
        let ended = start(&session, run_computer, click, &signal);
        engine.wait_for("click");
        // When the user presses Esc
        signal.abort();
        // Then the engine is told, and the call ends once the engine answers again
        let (outcome, warnings) = ended.recv_timeout(WAIT).expect("the action ends");
        assert!(matches!(outcome, Err(ToolError::Aborted)), "{outcome:?}");
        assert_eq!(warnings, Vec::<String>::new());
        engine.wait_for("$/cancel");
        engine.wait_for("displays");
    }

    #[test]
    fn an_aborted_launch_warns_of_its_notice_once() {
        static LAUNCHED: Mutex<Option<std::sync::mpsc::Sender<()>>> = Mutex::new(None);
        fn launch_and_wait(session: &mut Session, _: &Value) -> Result<Output, String> {
            session.launch_notice.set(launch::ROOT_NOTICE);
            if let Some(launched) = LAUNCHED.lock().expect("sender").take() {
                launched.send(()).expect("the test waits");
            }
            interrupt::sleep(WAIT)?;
            Ok(Output::text("not aborted"))
        }
        // Given a call that started a browser as root and still works
        let (sender, launched) = std::sync::mpsc::channel();
        *LAUNCHED.lock().expect("sender") = Some(sender);
        let session = Arc::new(Mutex::new(session()));
        let signal = AbortSignal::default();
        let ended = start(&session, launch_and_wait, json!({}), &signal);
        launched.recv_timeout(WAIT).expect("the launch");
        // When the user presses Esc
        signal.abort();
        // Then the user hears of it, because nobody reads the result
        let (outcome, warnings) = ended.recv_timeout(WAIT).expect("the action ends");
        assert!(matches!(outcome, Err(ToolError::Aborted)), "{outcome:?}");
        assert_eq!(warnings, [launch::ROOT_NOTICE]);
        let tabs = json!({"action": "tabs"});
        let ended = start(&session, run_browser, tabs, &AbortSignal::default());
        let (outcome, warnings) = ended.recv_timeout(WAIT).expect("the action ends");
        assert_eq!(outcome.expect("tabs").content.len(), 1);
        assert_eq!(warnings, Vec::<String>::new());
    }

    #[test]
    fn a_notice_nobody_told_joins_the_next_call_of_either_tool() {
        for runner in [run_browser as Runner, run_computer] {
            let session = Arc::new(Mutex::new(session()));
            launch_notice_of(&session).set(launch::ROOT_NOTICE);
            for told in [true, false] {
                let click = json!({"action": "click", "x": 1, "y": 1, "backend": "browser"});
                let ended = start(&session, runner, click, &AbortSignal::default());
                let (outcome, warnings) = ended.recv_timeout(WAIT).expect("the action ends");
                let error = outcome.expect_err("no tab is open").to_string();
                assert_eq!(error.ends_with(launch::ROOT_NOTICE), told, "{error}");
                assert_eq!(warnings, Vec::<String>::new());
            }
        }
    }

    #[test]
    fn an_action_is_stopped_although_the_agent_drops_the_call() {
        // Given a click that the engine runs until it is told to give it up
        let mut native = native_desktop::tests::fixture(json!({}), &["hold-click"]);
        native_desktop::tests::turn_on(&mut native);
        let (desktop, engine) = native.split();
        let mut session = session();
        session.native = desktop;
        let calls = session.calls.clone();
        let session = Arc::new(Mutex::new(session));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_time()
            .build()
            .expect("runtime");
        let warn: Warn = Arc::new(|message: &str| panic!("{message}"));
        let signal = AbortSignal::default();
        let click = json!({"action": "click", "x": 1, "y": 1, "backend": "native"});
        let notice = LaunchNotice::default();
        let mut call = Box::pin(run_blocking(
            session,
            &calls,
            &notice,
            click,
            run_computer,
            &signal,
            &warn,
        ));
        runtime.block_on(std::future::poll_fn(|context| {
            assert!(call.as_mut().poll(context).is_pending());
            std::task::Poll::Ready(())
        }));
        engine.wait_for("click");
        // When the agent drops the call, as it does at once when its signal is aborted
        drop(call);
        // Then the engine is told all the same
        engine.wait_for("$/cancel");
        engine.wait_for("displays");
    }

    #[test]
    fn computer_off_and_the_end_of_the_session_end_the_running_action() {
        for ends_session in [false, true] {
            // Given an action that the engine runs until it is told to give it up
            let mut native = native_desktop::tests::fixture(json!({}), &["hold-click"]);
            native_desktop::tests::turn_on(&mut native);
            let (desktop, engine) = native.split();
            let mut session = session();
            session.native = desktop;
            let stop = session.native.stop_handle();
            let calls = session.calls.clone();
            let session = Arc::new(Mutex::new(session));
            let click = json!({"action": "click", "x": 1, "y": 1, "backend": "native"});
            let ended = start(&session, run_computer, click, &AbortSignal::default());
            engine.wait_for("click");
            // When computer use is turned off, or the session ends
            let shared = Arc::clone(&session);
            let (closed, closes) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                if ends_session {
                    end_session(&shared, &calls);
                } else {
                    run_computer_command(&shared, &stop, &calls, stop.stops(), "off", None);
                }
                let _ = closed.send(());
            });
            // Then the action is cancelled before the engine session is closed
            closes.recv_timeout(WAIT).expect("the engine is closed");
            let (outcome, _) = ended.recv_timeout(WAIT).expect("the action ends");
            let reason = if ends_session {
                SESSION_ENDED
            } else {
                native_desktop::TURNED_OFF
            };
            assert!(
                matches!(&outcome, Err(ToolError::Message(message)) if message == reason),
                "{outcome:?}"
            );
            engine.wait_for("$/cancel");
            engine.wait_for("session.close");
        }
    }

    /// Says through the FIFO `$0.fifo` that a request arrived, and never answers it.
    #[cfg(unix)]
    const SILENT_DAEMON: &str = r#"
printf '%s\n' '{"type":"ready","version":"fake","cuaAvailable":true}'
while IFS= read -r line; do
  printf '%s\n' "$line" > "$0.fifo"
done
"#;

    #[cfg(unix)]
    #[test]
    fn a_cancelled_daemon_action_ends_the_daemon_or_admits_that_it_may_go_on() {
        for (params, stops) in [
            (json!({"action": "type", "text": "a"}), true),
            (json!({"action": "sandbox_start"}), false),
        ] {
            // Given a daemon that does not answer, and an action it received
            let dir = tempfile::tempdir().expect("tempdir");
            let script = dir.path().join("daemon.sh");
            std::fs::write(&script, SILENT_DAEMON).expect("fake daemon");
            let fifo = dir.path().join("daemon.sh.fifo");
            let made = std::process::Command::new("mkfifo").arg(&fifo).status();
            assert!(made.expect("mkfifo runs").success());
            let mut native = native_desktop::tests::fixture(json!({}), &[]);
            native_desktop::tests::turn_on(&mut native);
            let (desktop, _engine) = native.split();
            let mut session = session();
            session.native = desktop;
            let daemon = DesktopDaemon::start("sh", &script, DAEMON_STARTUP_TIMEOUT)
                .unwrap_or_else(|error| panic!("{error}"));
            session.desktop = Some(daemon);
            let session = Arc::new(Mutex::new(session));
            let signal = AbortSignal::default();
            let mut params = params;
            params["backend"] = json!("desktop");
            let ended = start(&session, run_computer, params.clone(), &signal);
            std::fs::read_to_string(&fifo).expect("the daemon got the request");
            // When the call is cancelled
            signal.abort();
            // Then the action is stopped, or the user is told that it may not be
            let (outcome, warnings) = ended.recv_timeout(WAIT).expect("the action ends");
            assert_eq!(
                matches!(outcome, Err(ToolError::Aborted)),
                stops,
                "{params}: {outcome:?}"
            );
            assert_eq!(warnings.is_empty(), stops, "{params}: {warnings:?}");
            let mut session = session.lock().unwrap_or_else(PoisonError::into_inner);
            let exited = session.desktop.as_mut().map(DesktopDaemon::has_exited);
            assert_eq!(exited, Some(stops), "{params}");
        }
    }

    #[test]
    fn clip_marks_truncation() {
        assert_eq!(clip("short", 10), "short");
        let clipped = clip(&"é".repeat(20), 7);
        assert!(clipped.starts_with("ééé\n… [truncated"), "{clipped}");
    }

    #[test]
    fn schemas_list_every_action() {
        let browser = browser_schema();
        let actions = browser
            .pointer("/properties/action/enum")
            .and_then(Value::as_array)
            .map(Vec::len);
        assert_eq!(actions, Some(18));
        let computer = computer_schema();
        assert_eq!(computer.pointer("/required/0"), Some(&json!("action")));
        assert_eq!(
            computer.pointer("/properties/delivery/enum"),
            Some(&json!(["background", "foreground"]))
        );
    }

    #[test]
    fn delivery_is_refused_by_the_other_backends() {
        let mut session = session();
        for backend in ["browser", "desktop"] {
            let refused = run_computer(
                &mut session,
                &json!({"action": "click", "x": 1, "y": 1, "backend": backend, "delivery": "foreground"}),
            )
            .err()
            .unwrap_or_default();
            assert!(refused.contains("`delivery`"), "{backend}: {refused}");
        }
    }

    #[test]
    fn outputs_put_the_image_first() {
        let result = Output {
            text: "shot".into(),
            image_png: Some(vec![1, 2, 3]),
            details: json!({"w": 1}),
        }
        .into_result();
        assert!(
            matches!(result.content.first(), Some(ToolContent::Image { mime_type, .. }) if mime_type == "image/png")
        );
        assert_eq!(result.content.len(), 2);
        assert_eq!(result.details, Some(json!({"w": 1})));
    }

    fn native_session(section: Value) -> Arc<Mutex<Session>> {
        let mut settings = session().settings;
        settings.computer = ComputerConfig {
            load: Arc::new(move |_: &Path| -> Result<Option<Value>, Vec<String>> {
                Ok(Some(section.clone()))
            }),
            host_supported: true,
            ..ComputerConfig::default()
        };
        Arc::new(Mutex::new(Session::new(settings, Path::new("/tmp"))))
    }

    #[test]
    fn computer_actions_is_offered_only_with_the_cua_adapter() {
        // Given the CUA adapter is on
        let names = |session: &Arc<Mutex<Session>>| -> Vec<String> {
            tool_definitions(session)
                .into_iter()
                .map(|definition| definition.name)
                .collect()
        };
        // Then computer_actions joins the tools, and not otherwise
        assert_eq!(
            names(&native_session(json!({"cua_adapter": true}))),
            ["browser", "computer", "computer_actions"]
        );
        assert_eq!(names(&native_session(json!({}))), ["browser", "computer"]);
    }

    #[test]
    fn the_native_backend_is_refused_while_computer_use_is_disabled() {
        // Given computer.enabled is false
        let session = native_session(json!({"enabled": false}));
        let mut session = session.lock().unwrap_or_else(PoisonError::into_inner);
        // When the agent asks for the native backend
        let error = run_computer(
            &mut session,
            &json!({"action": "screenshot", "backend": "native"}),
        )
        .err()
        .unwrap_or_default();
        // Then the call is refused and names the setting
        assert!(error.contains("computer.enabled"), "{error}");
    }

    #[test]
    fn computer_stop_answers_while_an_action_holds_the_session() {
        // Given an action that holds the session, and a /computer resume given before the stop
        let session = native_session(json!({}));
        let running = session.lock().unwrap_or_else(PoisonError::into_inner);
        let stop = running.native.stop_handle();
        let stops_seen = stop.stops();
        // When the user runs /computer stop
        let (sender, replies) = std::sync::mpsc::channel();
        let shared = Arc::clone(&session);
        let handle = stop.clone();
        std::thread::spawn(move || {
            let calls = Calls::default();
            let reply =
                run_computer_command(&shared, &handle, &calls, handle.stops(), " stop ", None);
            let _ = sender.send(reply);
        });
        // Then it answers although the action has not ended
        let reply = replies
            .recv_timeout(Duration::from_secs(10))
            .expect("/computer stop answers during the action");
        assert!(matches!(reply, CommandReply::Info(_)), "{reply:?}");
        // And the older resume, which had to wait for the action, does not lift the newer stop
        drop(running);
        let calls = Calls::default();
        let resume = run_computer_command(&session, &stop, &calls, stops_seen, "resume", None);
        assert!(matches!(resume, CommandReply::Warning(_)), "{resume:?}");
        let resume = run_computer_command(&session, &stop, &calls, stop.stops(), "resume", None);
        assert!(matches!(resume, CommandReply::Info(_)), "{resume:?}");
    }

    #[test]
    fn registration_adds_the_computer_command_and_the_bridge() {
        let mut api = ExtensionApi::new(
            maho_ext_api::LoadedExtension::new(
                "<browser-test>",
                PathBuf::from("/tmp"),
                maho_ext_api::SourceInfo::default(),
            ),
            maho_ext_api::ExtensionSessionProfile::default(),
            maho_ext_api::EventBus::default(),
            maho_ext_api::ExtensionRuntime::default(),
        );
        let mut extension = session().settings;
        extension.computer.host_supported = true;
        extension.register(&mut api);
        let tools: Vec<&str> = api
            .registered
            .tools
            .iter()
            .map(|tool| tool.definition.name.as_str())
            .collect();
        assert_eq!(tools, ["browser", "computer", "omo_browser_bridge"]);
        assert!(
            api.registered
                .commands
                .iter()
                .any(|command| command.name == "computer")
        );
        assert!(api.registered.rpc_handlers.contains_key("omo.browser.stop"));
    }
}
