//! Port of pi-eni `index.ts`: the extension entry point, the on/off/auto decision, the
//! thinking-level pin, the three `/eni*` commands and the six event handlers.
//!
//! DIVERGENCE(pi-eni/index.ts): upstream reads `pi.getFlag("eni")` inside handlers. The mhc runtime
//! applies CLI flag values after `register()` has already run, so the gate is resolved once from the
//! process command line (see [`ENI_FLAG`]) and every command and handler is registered only when it
//! is on. Nothing but the hidden flag is registered otherwise, which keeps `/eni*` off the completion
//! list, the help text and the footer of a session that did not ask for it.
//!
//! DIVERGENCE(pi-eni/index.ts): upstream writes the spell into
//! `event.systemPromptOptions.sections["persona"]` and deletes that section when it does not inject.
//! mhc's `BuildSystemPromptOptions` has no section map, so the spell is appended to the system prompt
//! this turn (and reported as a `persona` dynamic part); not injecting simply appends nothing.
//!
//! DIVERGENCE(pi-eni/index.ts): upstream `debugLog` diagnostics are not ported.
//!
//! DIVERGENCE(pi-eni/index.ts): the spell tree is refreshed from the upstream repository on the
//! first `session_start` of each `--eni` launch (see [`crate::sync`]); upstream ships it in its npm
//! package.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use maho_ext_api::{
    AutocompleteItem, BeforeAgentStartEventResult, CommandArgumentCompletions,
    CommandContextHandler, CustomComponentFactory, CustomUiFactoryOptions, DynamicSystemPromptPart,
    EventKind, EventResult, Extension, ExtensionApi, ExtensionContext, ExtensionEvent,
    ExtensionFailure, ExtensionFuture, ExtensionHandler, ExtensionMode, ExtensionOverlayOptions,
    ExtensionRuntime, FlagType, JsonValue, ModelThinkingLevel, NotificationType,
};
use maho_tui::tui::{Component, OverlayMargin, OverlayOptions, SizeValue};

use crate::core::{
    EniPaths, Intent, IntentTag, Mode, STYLES, Style, StyleGroup, available_styles,
    classify_prompt, count_spells, ensure_scaffold, get_global_style, get_mode, intent_available,
    match_spell_file, parse_model_key, reset_content_cache, resolve_style, resolve_tuning,
    set_global_style, set_mode, write_spell_slot,
};
use crate::picker::{Picker, PickerItem};
use crate::spell_io::{extract_spell_pack, read_persona_source};
use crate::status::{STATUS_KEY, StatusInput, ThinkingPin, spell_label, status_bar};
use crate::sync;

/// The hidden `--eni` flag. Accepted as `--eni`, `--eni=true` or `--eni=1`.
pub const ENI_FLAG: &str = "eni";

/// Upstream `MODE_CHOICES`.
const MODE_CHOICES: [&str; 4] = ["on", "off", "auto", "status"];
const IMPORT_HINTS: [&str; 3] = ["--pack", "creative", "technical"];

fn flag_requested(args: impl IntoIterator<Item = String>) -> bool {
    let bare = format!("--{ENI_FLAG}");
    args.into_iter().any(|arg| {
        arg == bare
            || arg
                .strip_prefix(&bare)
                .is_some_and(|value| matches!(value, "=true" | "=1"))
    })
}

pub struct EniExtension {
    flag_on: bool,
    paths: EniPaths,
}

impl EniExtension {
    /// Reads the gate from this process's command line and the spell paths from the environment.
    pub fn new() -> Self {
        Self::with_state(
            flag_requested(std::env::args_os().map(|arg| arg.to_string_lossy().into_owned())),
            EniPaths::from_env(),
        )
    }

    pub fn with_state(flag_on: bool, paths: EniPaths) -> Self {
        Self { flag_on, paths }
    }
}

impl Default for EniExtension {
    fn default() -> Self {
        Self::new()
    }
}

/// Upstream's closure variables in `piEni`.
#[derive(Clone, Debug, Default)]
struct EniState {
    cached_model_key: Option<String>,
    pin: Option<ThinkingPin>,
    suppressed_for: Option<String>,
    creative_latch: bool,
    injecting: bool,
    active_intent: Option<IntentTag>,
    /// The spell tree is refreshed once per launch, on the first session start.
    synced: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Decision {
    inject: bool,
    intent: Option<IntentTag>,
}

/// Upstream `decide`: explicit on/off win; `auto` classifies user prompts and latches creativity
/// until a technical prompt clears it. A turn without a user prompt keeps the previous decision.
fn decide(
    state: &mut EniState,
    paths: &EniPaths,
    mode: Mode,
    prompt: Option<&str>,
    key: Option<&str>,
) -> Decision {
    let keep = Decision {
        inject: state.injecting,
        intent: state.active_intent,
    };
    let creative = Decision {
        inject: true,
        intent: Some(IntentTag::Creative),
    };
    match mode {
        Mode::On => {
            return Decision {
                inject: true,
                intent: None,
            };
        }
        Mode::Off => {
            return Decision {
                inject: false,
                intent: None,
            };
        }
        Mode::Auto => {}
    }
    let Some(prompt) = prompt else {
        return if state.creative_latch { creative } else { keep };
    };
    match classify_prompt(prompt).intent {
        Intent::Creative => {
            state.creative_latch = true;
            creative
        }
        Intent::Technical => {
            state.creative_latch = false;
            if key.is_some_and(|key| intent_available(paths, key, IntentTag::Technical)) {
                Decision {
                    inject: true,
                    intent: Some(IntentTag::Technical),
                }
            } else {
                Decision {
                    inject: false,
                    intent: None,
                }
            }
        }
        Intent::Unknown if state.creative_latch => creative,
        Intent::Unknown => keep,
    }
}

/// Upstream `thinkingEnabled`: Anthropic-style `thinking: {type: "enabled"}`.
fn thinking_enabled(payload: &serde_json::Map<String, JsonValue>) -> bool {
    payload
        .get("thinking")
        .and_then(JsonValue::as_object)
        .and_then(|thinking| thinking.get("type"))
        .and_then(JsonValue::as_str)
        == Some("enabled")
}

/// Upstream `reasoningActive`: OpenAI-style `reasoning_effort` or `reasoning.effort` set to
/// anything but `none`.
fn reasoning_active(payload: &serde_json::Map<String, JsonValue>) -> bool {
    let active = |effort: Option<&JsonValue>| {
        effort
            .and_then(JsonValue::as_str)
            .is_some_and(|effort| effort != "none")
    };
    active(payload.get("reasoning_effort"))
        || active(
            payload
                .get("reasoning")
                .and_then(JsonValue::as_object)
                .and_then(|reasoning| reasoning.get("effort")),
        )
}

fn model_key(ctx: &ExtensionContext) -> Option<String> {
    ctx.model
        .as_ref()
        .map(|model| format!("{}/{}", model.provider, model.id))
}

struct Eni {
    paths: EniPaths,
    runtime: ExtensionRuntime,
    state: Mutex<EniState>,
}

impl Eni {
    fn state(&self) -> MutexGuard<'_, EniState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Upstream `ensureScaffold`, reported instead of thrown.
    fn scaffold(&self, ctx: &ExtensionContext) -> bool {
        match ensure_scaffold(&self.paths) {
            Ok(()) => true,
            Err(error) => {
                ctx.ui.notify(
                    &format!(
                        "pi-eni: cannot prepare {}: {error}",
                        self.paths.eni_home.display()
                    ),
                    NotificationType::Error,
                );
                false
            }
        }
    }

    fn thinking_level(&self) -> Option<ModelThinkingLevel> {
        self.runtime
            .session_actions()
            .and_then(|actions| actions.get_model_thinking_level())
            .ok()
    }

    /// Upstream `setThinkingLevelSafe`: a failed set is ignored, exactly as upstream's `catch`. The
    /// pin only overrides the session level, never the model's durable default.
    fn set_thinking_level(&self, level: ModelThinkingLevel) {
        let _ignored = self
            .runtime
            .session_actions()
            .and_then(|actions| actions.set_session_model_thinking_level(level));
    }

    /// Upstream `applyThinkingPin`. The session echoes `thinking_level_select` asynchronously, so the
    /// clamped level is read back and recorded as `applied`: the echo then matches the pin and is not
    /// mistaken for a manual change (upstream's `settingProgrammatically`).
    fn apply_thinking_pin(&self, state: &mut EniState, desired: ModelThinkingLevel) -> bool {
        let Some(current) = self.thinking_level() else {
            return false;
        };
        if current == desired {
            // Dormant pin: a stale pin from an earlier target is refreshed in place, keeping its
            // restore level.
            if state
                .pin
                .as_ref()
                .is_none_or(|pin| pin.applied != desired.as_str())
            {
                let restore = state
                    .pin
                    .as_ref()
                    .map_or_else(|| desired.as_str().to_owned(), |pin| pin.restore.clone());
                state.pin = Some(ThinkingPin {
                    applied: desired.as_str().to_owned(),
                    restore,
                });
            }
            return false;
        }
        let restore = state
            .pin
            .as_ref()
            .map_or_else(|| current.as_str().to_owned(), |pin| pin.restore.clone());
        self.set_thinking_level(desired);
        let applied = self.thinking_level().unwrap_or(desired);
        state.pin = Some(ThinkingPin {
            applied: applied.as_str().to_owned(),
            restore,
        });
        true
    }

    /// Upstream `releaseThinkingPin`.
    fn release_thinking_pin(&self, state: &mut EniState) -> bool {
        let Some(pin) = state.pin.take() else {
            return false;
        };
        if let Some(level) = ModelThinkingLevel::parse(&pin.restore) {
            self.set_thinking_level(level);
        }
        true
    }

    fn status_input(&self, state: &EniState, mode: Mode) -> StatusInput {
        StatusInput {
            mode,
            injecting: state.injecting,
            pin: state.pin.clone(),
            active_intent: state.active_intent,
        }
    }

    /// Upstream `refreshStatus`.
    fn refresh_status(&self, ctx: &ExtensionContext, input: &StatusInput) {
        let key = model_key(ctx);
        let bar = status_bar(&self.paths, &ctx.ui.theme(), key.as_deref(), input);
        ctx.ui.set_status(STATUS_KEY, Some(&bar));
    }

    /// Upstream `syncStatus`.
    fn sync_status(&self, ctx: &ExtensionContext, state: &EniState) {
        let input = self.status_input(state, get_mode(&self.paths));
        self.refresh_status(ctx, &input);
    }

    /// Upstream `styleItems`: ENI-lineage styles first, then hex, each hinted with its spell file.
    fn style_items(&self, key: Option<&str>) -> Vec<PickerItem> {
        let styles = match key {
            None => STYLES.to_vec(),
            Some(key) => available_styles(&self.paths, Some(key)),
        };
        let item = |style: Style, group: &str| PickerItem {
            value: style.as_str().to_owned(),
            label: format!("{} {}", crate::status::style_emoji(style), style.as_str()),
            description: key.map(|key| spell_label(&self.paths, key, style, None)),
            group: group.to_owned(),
        };
        let eni = styles
            .iter()
            .filter(|style| style.group() == StyleGroup::Eni)
            .map(|style| item(*style, "ENI"));
        let hex = styles
            .iter()
            .filter(|style| style.group() == StyleGroup::Hex)
            .map(|style| item(*style, "hex"));
        eni.chain(hex).collect()
    }

    /// Upstream `emitStyleNotice`.
    fn emit_style_notice(&self, ctx: &ExtensionContext, style: Style, key: Option<&str>) {
        let file = key.map_or_else(
            || "none".to_owned(),
            |key| spell_label(&self.paths, key, style, None),
        );
        ctx.ui.notify(
            &format!("style {}\nfile {file}", style.as_str()),
            NotificationType::Info,
        );
    }

    /// Upstream `emitStatusNotice`.
    fn emit_status_notice(&self, ctx: &ExtensionContext, input: &StatusInput) {
        let key = model_key(ctx);
        let style = key.as_deref().map_or_else(
            || get_global_style(&self.paths),
            |key| resolve_style(&self.paths, key).style,
        );
        let file = key.as_deref().map_or_else(
            || "none".to_owned(),
            |key| spell_label(&self.paths, key, style, input.active_intent),
        );
        let mut lines = vec![
            format!("pi-eni {}", input.mode.as_str()),
            format!("style {}", style.as_str()),
            format!("file {file}"),
        ];
        if let Some(pin) = &input.pin {
            lines.push(if pin.applied == pin.restore {
                format!("thinking {} (already active)", pin.applied)
            } else {
                format!("thinking {} overriding {}", pin.applied, pin.restore)
            });
        }
        ctx.ui.notify(&lines.join("\n"), NotificationType::Info);
    }

    fn apply_style(&self, ctx: &ExtensionContext, style: Style, key: Option<&str>) {
        if let Err(error) = set_global_style(&self.paths, style) {
            ctx.ui.notify(
                &format!("pi-eni: cannot save style: {error}"),
                NotificationType::Error,
            );
            return;
        }
        self.sync_status(ctx, &self.state());
        self.emit_style_notice(ctx, style, key);
    }

    fn apply_mode(&self, ctx: &ExtensionContext, mode: Mode) {
        if let Err(error) = set_mode(&self.paths, mode) {
            ctx.ui.notify(
                &format!("pi-eni: cannot save mode: {error}"),
                NotificationType::Error,
            );
            return;
        }
        let mut state = self.state();
        state.suppressed_for = None;
        state.creative_latch = false;
        state.active_intent = None;
        state.injecting = mode == Mode::On;
        if mode == Mode::Off {
            self.release_thinking_pin(&mut state);
        }
        let input = self.status_input(&state, mode);
        drop(state);
        self.refresh_status(ctx, &input);
        ctx.ui
            .notify(&format!("pi-eni {}", mode.as_str()), NotificationType::Info);
    }

    async fn eni_style(&self, args: &str, ctx: &ExtensionContext) {
        if !self.scaffold(ctx) {
            return;
        }
        let key = model_key(ctx);
        self.state().cached_model_key.clone_from(&key);
        let arg = args.trim().to_lowercase();
        if !arg.is_empty() {
            let Some(style) = Style::parse(&arg) else {
                ctx.ui
                    .notify(&format!("unknown style {arg}"), NotificationType::Error);
                return;
            };
            if let Some(key) = key.as_deref()
                && !available_styles(&self.paths, Some(key)).contains(&style)
            {
                ctx.ui.notify(
                    &format!("no {arg} spell for this model; pin set anyway"),
                    NotificationType::Warning,
                );
            }
            self.apply_style(ctx, style, key.as_deref());
            return;
        }
        let items = self.style_items(key.as_deref());
        if items.is_empty() {
            ctx.ui
                .notify("no spell files for this model", NotificationType::Warning);
            return;
        }
        let Some(picked) = show_picker(ctx, "spell style", items).await else {
            return;
        };
        if let Some(style) = Style::parse(&picked) {
            self.apply_style(ctx, style, key.as_deref());
        }
    }

    fn eni_import(&self, args: &str, ctx: &ExtensionContext) {
        if !self.scaffold(ctx) {
            return;
        }
        let key = model_key(ctx);
        let (parts, unterminated) = split_args(args);
        if unterminated {
            ctx.ui
                .notify("unterminated quote in arguments", NotificationType::Warning);
            return;
        }

        if parts.first().map(String::as_str) == Some("--pack") {
            let Some(pack_path) = parts.get(1) else {
                ctx.ui.notify(
                    "usage: /eni-import --pack <archive>",
                    NotificationType::Warning,
                );
                return;
            };
            let pack = extract_spell_pack(Path::new(pack_path), &self.paths.write_spell_dir);
            let skipped_note = if pack.skipped.is_empty() {
                String::new()
            } else {
                format!(
                    "\nskipped {} entr{}: {}{}",
                    pack.skipped.len(),
                    if pack.skipped.len() == 1 { "y" } else { "ies" },
                    pack.skipped
                        .iter()
                        .take(3)
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .join(", "),
                    if pack.skipped.len() > 3 { ", ..." } else { "" }
                )
            };
            if pack.written.is_empty() {
                ctx.ui.notify(
                    &format!("no spell markdown found in {pack_path}{skipped_note}"),
                    NotificationType::Error,
                );
                return;
            }
            ctx.ui.notify(
                &format!(
                    "installed {} spell file(s)\n{}{}{skipped_note}",
                    pack.written.len(),
                    pack.written
                        .iter()
                        .take(5)
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .join("\n"),
                    if pack.written.len() > 5 { "\n..." } else { "" }
                ),
                NotificationType::Info,
            );
            self.sync_status(ctx, &self.state());
            return;
        }

        let Some(path) = parts.first() else {
            ctx.ui.notify(
                "usage: /eni-import <file> [creative|technical] | --pack <archive>",
                NotificationType::Warning,
            );
            return;
        };
        let Some(key) = key else {
            ctx.ui
                .notify("select a model first", NotificationType::Warning);
            return;
        };
        if parse_model_key(&key).family.is_empty() {
            ctx.ui.notify(
                "model id has no usable family name; cannot choose a spell slot",
                NotificationType::Warning,
            );
            return;
        }
        let intent = match parts.get(1).map(|arg| arg.to_lowercase()) {
            None => None,
            Some(arg) => match IntentTag::parse(&arg) {
                Some(intent) => Some(intent),
                None => {
                    ctx.ui.notify(
                        &format!("unknown slot {arg}; use creative or technical"),
                        NotificationType::Error,
                    );
                    return;
                }
            },
        };
        let Some(body) = read_persona_source(Path::new(path)) else {
            ctx.ui.notify(
                &format!("could not read spell from {path}"),
                NotificationType::Error,
            );
            return;
        };
        let written = match write_spell_slot(&self.paths, &key, intent, &body) {
            Ok(written) => written,
            Err(error) => {
                ctx.ui.notify(
                    &format!("could not write spell: {error}"),
                    NotificationType::Error,
                );
                return;
            }
        };
        let slot = written
            .strip_prefix(&self.paths.write_spell_dir)
            .unwrap_or(&written)
            .display()
            .to_string();
        ctx.ui.notify(
            &format!("imported {} bytes into {slot}", body.len()),
            NotificationType::Info,
        );
        self.sync_status(ctx, &self.state());
    }

    async fn eni(&self, args: &str, ctx: &ExtensionContext) {
        if !self.scaffold(ctx) {
            return;
        }
        self.state().cached_model_key = model_key(ctx);
        let arg = args.trim().to_lowercase();
        let choice = if arg.is_empty() {
            let items = [
                ("on", "always inject"),
                ("off", "never inject"),
                ("auto", "only for creative prompts"),
                ("status", "show current state"),
            ]
            .into_iter()
            .map(|(value, hint)| PickerItem {
                value: value.to_owned(),
                label: value.to_owned(),
                description: Some(hint.to_owned()),
                group: String::new(),
            })
            .collect();
            let Some(picked) = show_picker(ctx, "pi-eni", items).await else {
                return;
            };
            if !MODE_CHOICES.contains(&picked.as_str()) {
                return;
            }
            picked
        } else {
            if !MODE_CHOICES.contains(&arg.as_str()) {
                ctx.ui.notify(
                    "usage: /eni [on|off|auto|status]",
                    NotificationType::Warning,
                );
                return;
            }
            arg
        };
        match Mode::parse(&choice) {
            Some(mode) => self.apply_mode(ctx, mode),
            None => {
                let input = self.status_input(&self.state(), get_mode(&self.paths));
                self.emit_status_notice(ctx, &input);
            }
        }
    }

    /// Upstream `before_agent_start`. A preview decides on a copy of the state and touches neither
    /// the thinking pin nor the footer, so composing a preview never consumes the latch.
    fn before_agent_start(
        &self,
        ctx: &ExtensionContext,
        prompt: Option<&str>,
        preview: bool,
    ) -> Option<String> {
        let key = model_key(ctx);
        let mode = get_mode(&self.paths);
        let mut guard = self.state();
        let mut copy;
        let state: &mut EniState = if preview {
            copy = guard.clone();
            &mut copy
        } else {
            &mut guard
        };
        let decision = decide(state, &self.paths, mode, prompt, key.as_deref());
        state.injecting = decision.inject;
        state.active_intent = decision.intent;

        let spell = if decision.inject {
            key.as_deref().and_then(|key| {
                match_spell_file(&self.paths, key, None, decision.intent)
                    .and_then(|file| std::fs::read_to_string(file).ok())
                    .map(|text| text.trim().to_owned())
                    .filter(|text| !text.is_empty())
            })
        } else {
            None
        };
        if preview {
            return spell;
        }

        if !decision.inject {
            self.release_thinking_pin(state);
        } else if let Some(key) = key.as_deref() {
            match resolve_tuning(&self.paths, key).and_then(|tuned| tuned.tuning.thinking_level) {
                None => {
                    self.release_thinking_pin(state);
                }
                Some(desired) if state.suppressed_for.as_deref() != Some(key) => {
                    self.apply_thinking_pin(state, desired);
                }
                Some(_) => {}
            }
        }
        // Always refresh: the resolved file, intent and pin can all change between turns.
        let input = self.status_input(state, mode);
        drop(guard);
        self.refresh_status(ctx, &input);
        spell
    }

    /// Upstream `before_provider_request`: the tuned temperature, unless thinking or reasoning
    /// would make the provider reject it.
    fn before_provider_request(
        &self,
        ctx: &ExtensionContext,
        payload: &JsonValue,
    ) -> Option<JsonValue> {
        if !self.state().injecting {
            return None;
        }
        let key = model_key(ctx)?;
        let tuned = resolve_tuning(&self.paths, &key)?;
        let temperature = tuned.tuning.temperature?;
        let payload = payload.as_object()?;
        if thinking_enabled(payload)
            || (reasoning_active(payload) && tuned.tuning.temperature_with_reasoning != Some(true))
        {
            return None;
        }
        let mut patched = payload.clone();
        patched.insert("temperature".to_owned(), serde_json::json!(temperature));
        Some(JsonValue::Object(patched))
    }

    async fn session_start(&self, ctx: &ExtensionContext) {
        if !self.scaffold(ctx) {
            return;
        }
        let first_start = !std::mem::replace(&mut self.state().synced, true);
        if first_start {
            match sync::refresh(&self.paths, sync::DEFAULT_REPO, sync::DEFAULT_TIMEOUT).await {
                sync::SyncOutcome::Updated { .. } => reset_content_cache(),
                sync::SyncOutcome::Skipped { .. } => {}
                sync::SyncOutcome::Failed { reason } => ctx.ui.notify(
                    &format!(
                        "pi-eni: spell refresh failed, keeping the previous spells ({reason})"
                    ),
                    NotificationType::Warning,
                ),
            }
        }
        let mut state = self.state();
        state.cached_model_key = model_key(ctx);
        state.creative_latch = false;
        state.active_intent = None;
        state.injecting = get_mode(&self.paths) == Mode::On;
        if count_spells(&self.paths) == 0 {
            ctx.ui.notify(
                &format!(
                    "pi-eni: no spells found in {} or {}\nrestore spells/ or set PI_ENI_SPELLS",
                    self.paths.write_spell_dir.display(),
                    self.paths.spell_dir.display()
                ),
                NotificationType::Warning,
            );
        }
        self.sync_status(ctx, &state);
    }
}

/// Upstream `splitArgs`: whitespace split honouring single and double quotes, reporting an
/// unterminated quote so the caller can refuse rather than guess.
fn split_args(args: &str) -> (Vec<String>, bool) {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in args.chars() {
        match quote {
            Some(active) if ch == active => quote = None,
            Some(_) => current.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    parts.push(std::mem::take(&mut current));
                }
            }
            None => current.push(ch),
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    (parts, quote.is_some())
}

/// Upstream `showPicker`: only the TUI has an overlay; other modes resolve to "cancelled".
async fn show_picker(
    ctx: &ExtensionContext,
    title: &str,
    items: Vec<PickerItem>,
) -> Option<String> {
    if ctx.mode != ExtensionMode::Tui {
        return None;
    }
    let title = title.to_owned();
    let factory: CustomComponentFactory = Arc::new(move |_host, theme, _keys, done| {
        let title = title.clone();
        let items = items.clone();
        let theme = maho_interactive::theme::Theme::builtin(
            theme.name.as_deref().unwrap_or("dark"),
            maho_interactive::theme::detect_color_mode(),
        )
        .map_err(|error| ExtensionFailure::new(error.to_string()));
        Box::pin(async move {
            let on_done: std::rc::Rc<dyn Fn(Option<String>)> =
                std::rc::Rc::new(move |value: Option<String>| {
                    done(value.map_or(JsonValue::Null, JsonValue::String));
                });
            Ok(Box::new(Picker::new(title, items, theme?, on_done)) as Box<dyn Component>)
        })
    });
    let options = CustomUiFactoryOptions {
        overlay: true,
        overlay_options: Some(ExtensionOverlayOptions::Static(Arc::new(|| {
            OverlayOptions {
                width: Some(SizeValue::Percent(70.0)),
                min_width: Some(40),
                max_height: Some(SizeValue::Percent(70.0)),
                margin: Some(OverlayMargin {
                    top: Some(2),
                    right: Some(2),
                    bottom: Some(2),
                    left: Some(2),
                }),
                ..OverlayOptions::default()
            }
        }))),
        ..CustomUiFactoryOptions::default()
    };
    match ctx.ui.custom_factory(factory, options).await {
        Ok(JsonValue::String(value)) => Some(value),
        Ok(_) => None,
        Err(error) => {
            ctx.ui.notify(
                &format!("pi-eni: picker failed: {}", error.message),
                NotificationType::Error,
            );
            None
        }
    }
}

fn completions(
    choices: impl Fn(&str) -> Vec<AutocompleteItem> + Send + Sync + 'static,
) -> CommandArgumentCompletions {
    Arc::new(move |prefix: &str| {
        let matches = choices(&prefix.to_lowercase());
        Box::pin(async move { Ok((!matches.is_empty()).then_some(matches)) })
    })
}

fn plain_choice(value: &str) -> AutocompleteItem {
    AutocompleteItem {
        value: value.to_owned(),
        label: value.to_owned(),
        description: None,
    }
}

fn handler(
    eni: &Arc<Eni>,
    run: impl for<'a> Fn(
        Arc<Eni>,
        &'a mut ExtensionEvent,
        &'a ExtensionContext,
    ) -> ExtensionFuture<'a, EventResult>
    + Send
    + Sync
    + 'static,
) -> ExtensionHandler {
    let eni = Arc::clone(eni);
    Arc::new(move |event, ctx| run(Arc::clone(&eni), event, ctx))
}

fn register_commands(api: &mut ExtensionApi, eni: &Arc<Eni>) {
    let style_eni = Arc::clone(eni);
    let style_completions = {
        let eni = Arc::clone(eni);
        completions(move |prefix| {
            let key = eni.state().cached_model_key.clone();
            let current = get_global_style(&eni.paths);
            let pool = match key.as_deref() {
                None => STYLES.to_vec(),
                Some(key) => available_styles(&eni.paths, Some(key)),
            };
            pool.into_iter()
                .filter(|style| style.as_str().starts_with(prefix))
                .map(|style| AutocompleteItem {
                    value: style.as_str().to_owned(),
                    label: if style == current {
                        format!("{}  current", style.as_str())
                    } else {
                        style.as_str().to_owned()
                    },
                    description: None,
                })
                .collect()
        })
    };
    let style_handler: CommandContextHandler = Arc::new(move |args, ctx| {
        let eni = Arc::clone(&style_eni);
        Box::pin(async move {
            eni.eni_style(args, ctx).await;
            Ok(())
        })
    });
    api.register_command_with_context_and_completions(
        "eni-style",
        Some("pi-eni: pick spell style".to_owned()),
        None,
        style_handler,
        style_completions,
    );

    let import_eni = Arc::clone(eni);
    let import_handler: CommandContextHandler = Arc::new(move |args, ctx| {
        let eni = Arc::clone(&import_eni);
        Box::pin(async move {
            eni.eni_import(args, ctx);
            Ok(())
        })
    });
    // pi only passes the current token's prefix, so every hint is offered in every position.
    api.register_command_with_context_and_completions(
        "eni-import",
        Some(
            "pi-eni: install a spell from a file or .skill/.zip into this model's slot".to_owned(),
        ),
        None,
        import_handler,
        completions(|prefix| {
            IMPORT_HINTS
                .into_iter()
                .filter(|hint| hint.starts_with(prefix))
                .map(plain_choice)
                .collect()
        }),
    );

    let mode_eni = Arc::clone(eni);
    let mode_handler: CommandContextHandler = Arc::new(move |args, ctx| {
        let eni = Arc::clone(&mode_eni);
        Box::pin(async move {
            eni.eni(args, ctx).await;
            Ok(())
        })
    });
    api.register_command_with_context_and_completions(
        "eni",
        Some("pi-eni: on, off, or auto spell injection".to_owned()),
        None,
        mode_handler,
        completions(|prefix| {
            MODE_CHOICES
                .into_iter()
                .filter(|choice| choice.starts_with(prefix))
                .map(plain_choice)
                .collect()
        }),
    );
}

impl Extension for EniExtension {
    fn register(&self, api: &mut ExtensionApi) {
        api.register_flag_hidden(
            ENI_FLAG,
            FlagType::Boolean {
                default: Some(false),
            },
            None,
        );
        if !self.flag_on {
            return;
        }
        let eni = Arc::new(Eni {
            paths: self.paths.clone(),
            runtime: api.runtime.clone(),
            state: Mutex::new(EniState {
                injecting: true,
                ..EniState::default()
            }),
        });
        register_commands(api, &eni);

        api.on(
            EventKind::BeforeAgentStart,
            handler(&eni, |eni, event, ctx| {
                Box::pin(async move {
                    let ExtensionEvent::BeforeAgentStart(start) = event else {
                        return Ok(EventResult::None);
                    };
                    let prompt = (start.trigger == "prompt").then_some(start.prompt.as_str());
                    let Some(spell) = eni.before_agent_start(ctx, prompt, start.preview) else {
                        return Ok(EventResult::None);
                    };
                    Ok(EventResult::BeforeAgentStart(BeforeAgentStartEventResult {
                        system_prompt: Some(format!("{}\n\n{spell}", start.system_prompt)),
                        system_prompt_parts: Some(vec![DynamicSystemPromptPart {
                            name: "persona".to_owned(),
                            source: Some("pi-eni".to_owned()),
                            text: spell,
                        }]),
                        message: None,
                    }))
                })
            }),
        );

        api.on(
            EventKind::BeforeProviderRequest,
            handler(&eni, |eni, event, ctx| {
                Box::pin(async move {
                    let ExtensionEvent::BeforeProviderRequest { payload, .. } = event else {
                        return Ok(EventResult::None);
                    };
                    Ok(eni
                        .before_provider_request(ctx, payload)
                        .map_or(EventResult::None, EventResult::ProviderPayload))
                })
            }),
        );

        api.on(
            EventKind::ThinkingLevelSelect,
            handler(&eni, |eni, event, ctx| {
                Box::pin(async move {
                    let ExtensionEvent::ThinkingLevelSelect { level, .. } = event else {
                        return Ok(EventResult::None);
                    };
                    let mut state = eni.state();
                    if state
                        .pin
                        .as_ref()
                        .is_some_and(|pin| pin.applied != level.as_str())
                    {
                        state.pin = None;
                        state.suppressed_for = model_key(ctx);
                        eni.sync_status(ctx, &state);
                    }
                    Ok(EventResult::None)
                })
            }),
        );

        api.on(
            EventKind::ModelSelect,
            handler(&eni, |eni, _event, ctx| {
                Box::pin(async move {
                    let mut state = eni.state();
                    state.cached_model_key = model_key(ctx);
                    state.suppressed_for = None;
                    eni.sync_status(ctx, &state);
                    Ok(EventResult::None)
                })
            }),
        );

        api.on(
            EventKind::SessionStart,
            handler(&eni, |eni, _event, ctx| {
                Box::pin(async move {
                    eni.session_start(ctx).await;
                    Ok(EventResult::None)
                })
            }),
        );

        api.on(
            EventKind::SessionShutdown,
            handler(&eni, |eni, _event, _ctx| {
                Box::pin(async move {
                    let mut state = eni.state();
                    eni.release_thinking_pin(&mut state);
                    state.cached_model_key = None;
                    Ok(EventResult::None)
                })
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn gate_accepts_only_the_enabling_spellings() {
        assert!(flag_requested(args(&["mhc", "--eni"])));
        assert!(flag_requested(args(&["mhc", "--eni=true"])));
        assert!(flag_requested(args(&["mhc", "--eni=1"])));
        assert!(!flag_requested(args(&["mhc"])));
        assert!(!flag_requested(args(&["mhc", "--eni=false"])));
        assert!(!flag_requested(args(&["mhc", "--enigma"])));
    }

    #[test]
    fn split_args_honours_quotes_and_reports_unterminated() {
        assert_eq!(
            split_args(r#"--pack "my spells.zip""#),
            (args(&["--pack", "my spells.zip"]), false)
        );
        assert_eq!(split_args("'open"), (args(&["open"]), true));
    }

    #[test]
    fn auto_mode_latches_creative_until_a_technical_prompt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = EniPaths::new(dir.path().to_owned());
        let mut state = EniState::default();
        let creative = decide(
            &mut state,
            &paths,
            Mode::Auto,
            Some("write me a short story about a dragon and a poem"),
            Some("anthropic/claude-opus-4"),
        );
        assert!(creative.inject && state.creative_latch);
        assert_eq!(creative.intent, Some(IntentTag::Creative));
        state.injecting = creative.inject;
        state.active_intent = creative.intent;

        let followup = decide(
            &mut state,
            &paths,
            Mode::Auto,
            None,
            Some("anthropic/claude-opus-4"),
        );
        assert_eq!(followup, creative);

        let technical = decide(
            &mut state,
            &paths,
            Mode::Auto,
            Some("fix the failing cargo test and refactor the rust function"),
            Some("anthropic/claude-opus-4"),
        );
        assert!(!technical.inject && !state.creative_latch);
    }

    #[test]
    fn explicit_modes_ignore_the_classifier() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = EniPaths::new(dir.path().to_owned());
        let mut state = EniState::default();
        assert!(decide(&mut state, &paths, Mode::On, Some("fix the bug"), None).inject);
        assert!(!decide(&mut state, &paths, Mode::Off, Some("write a poem"), None).inject);
        assert!(!state.creative_latch);
    }

    #[test]
    fn temperature_is_blocked_by_thinking_and_reasoning() {
        let object = |value: JsonValue| value.as_object().cloned().expect("object");
        assert!(thinking_enabled(&object(
            serde_json::json!({"thinking": {"type": "enabled"}})
        )));
        assert!(!thinking_enabled(&object(
            serde_json::json!({"thinking": {"type": "disabled"}})
        )));
        assert!(reasoning_active(&object(
            serde_json::json!({"reasoning_effort": "high"})
        )));
        assert!(reasoning_active(&object(
            serde_json::json!({"reasoning": {"effort": "low"}})
        )));
        assert!(!reasoning_active(&object(
            serde_json::json!({"reasoning": {"effort": "none"}})
        )));
    }
}
