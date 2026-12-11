//! The `<builtin:context-files>` extension: `/init-deep [update]` (only while the shipped
//! `init-deep` skill is absent, so the bare skill alias owns the name otherwise) and the
//! session-start init-deep advisor.

use crate::advisor::{AdvisorHost, DISABLE_FLAG, Gates, LOG_EVENT, RUN_TYPE, gates_open, now_ms};
use crate::advisor_state::AdvisorState;
use crate::plan::{Settings, plan};
use crate::prompt::session_request;
use maho_ext_api::{
    CustomMessage, DeliverAs, EventKind, EventResult, Extension, ExtensionApi, ExtensionEvent,
    ExtensionUi, ExtensionUiDialogOptions, FlagType, FlagValue, NotificationType,
    SendMessageOptions, SendUserMessageOptions, SessionReason, ToolContent, UiFuture,
    UserMessageContent,
};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Command name.
pub const COMMAND: &str = "init-deep";

/// Answers, for an agent directory, whether onboarding happened in an earlier process.
pub type OnboardedEarlier = Arc<dyn Fn(&Path) -> bool + Send + Sync>;
/// Writes one content-free record to the session log.
pub type AdvisorLog = Arc<dyn Fn(&str, &Map<String, Value>) + Send + Sync>;

/// The extension. `skills_root` is the bundled skill root; without `init-deep/SKILL.md` there the
/// in-process `/init-deep` command stays and the advisor has nothing to run.
#[derive(Clone, Default)]
pub struct ContextFilesExtension {
    pub skills_root: Option<PathBuf>,
    pub onboarded_earlier: Option<OnboardedEarlier>,
    pub log: Option<AdvisorLog>,
}

impl ContextFilesExtension {
    /// `<skills root>/init-deep/SKILL.md` when it is shipped.
    pub fn shipped_skill(&self) -> Option<PathBuf> {
        let skill = self.skills_root.as_ref()?.join(COMMAND).join("SKILL.md");
        skill.is_file().then_some(skill)
    }
}

struct SessionHost {
    ui: Arc<dyn ExtensionUi>,
    sender: Arc<ExtensionApi>,
}

impl AdvisorHost for SessionHost {
    fn editor_text(&self) -> String {
        self.ui.get_editor_text()
    }

    fn select<'a>(
        &'a self,
        title: &'a str,
        options: &'a [String],
        timeout_ms: u64,
    ) -> UiFuture<'a, Option<String>> {
        self.ui.select(
            title,
            options,
            ExtensionUiDialogOptions {
                timeout_ms: Some(timeout_ms),
                ..ExtensionUiDialogOptions::default()
            },
        )
    }

    fn send_run(&self, text: String, details: Value) -> Result<(), String> {
        self.sender
            .send_message(
                CustomMessage {
                    custom_type: RUN_TYPE.to_owned(),
                    content: vec![ToolContent::text(text)],
                    display: false,
                    details: Some(details),
                },
                SendMessageOptions {
                    trigger_turn: true,
                    deliver_as: Some(DeliverAs::FollowUp),
                },
            )
            .map_err(|error| error.to_string())
    }

    fn append_proposed(&self, data: Value) -> Result<(), String> {
        self.sender
            .append_entry(crate::advisor::PROPOSED_TYPE, Some(data))
            .map_err(|error| error.to_string())
    }
}

fn read_existing(root: PathBuf) -> impl Fn(&str, &str) -> Option<String> {
    move |rel, name| {
        let dir = if rel == "." {
            root.clone()
        } else {
            rel.split('/').fold(root.clone(), |p, c| p.join(c))
        };
        std::fs::read_to_string(dir.join(name)).ok()
    }
}

impl Extension for ContextFilesExtension {
    fn register(&self, api: &mut ExtensionApi) {
        // A legacy OmO switch name: accepted on the command line, never advertised.
        api.register_flag_hidden(
            DISABLE_FLAG,
            FlagType::Boolean {
                default: Some(false),
            },
            Some("Do not offer to run init-deep at session start.".into()),
        );
        let sender = Arc::new(ExtensionApi::new(
            api.registered.clone(),
            api.profile.clone(),
            api.events.clone(),
            api.runtime.clone(),
        ));
        let skill = self.shipped_skill();
        if skill.is_none() {
            register_init_deep_command(api, Arc::clone(&sender));
        }
        let this = self.clone();
        api.on(
            EventKind::SessionStart,
            Arc::new(move |event, ctx| {
                let this = this.clone();
                let sender = Arc::clone(&sender);
                let skill = skill.clone();
                let startup = matches!(
                    event,
                    ExtensionEvent::SessionStart(start) if matches!(start.reason, SessionReason::Startup)
                );
                Box::pin(async move {
                    let gates = Gates {
                        has_ui: ctx.has_ui,
                        startup,
                        advise: Settings::load(&ctx.cwd).advise,
                        disabled_by_flag: sender.runtime.get_flag(DISABLE_FLAG)
                            == Some(FlagValue::Boolean(true)),
                        onboarded_earlier: this
                            .onboarded_earlier
                            .as_ref()
                            .is_some_and(|check| check(&ctx.agent_dir)),
                        skill_shipped: skill.is_some(),
                    };
                    let (true, Some(skill)) = (gates_open(&gates), skill) else {
                        return Ok(EventResult::None);
                    };
                    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
                        return Ok(EventResult::None);
                    };
                    let host: Arc<dyn AdvisorHost> = Arc::new(SessionHost {
                        ui: Arc::clone(&ctx.ui),
                        sender,
                    });
                    let cwd = ctx.cwd.clone();
                    let state = AdvisorState::in_agent_dir(&ctx.agent_dir);
                    let log = this.log.clone();
                    runtime.spawn(async move {
                        if let Err(error) = crate::advisor::run(host, cwd, state, skill, now_ms).await
                            && let Some(log) = log
                        {
                            let mut record = Map::new();
                            record.insert("action".into(), Value::String("failed".into()));
                            record.insert("error".into(), Value::String(error));
                            log(LOG_EVENT, &record);
                        }
                    });
                    Ok(EventResult::None)
                })
            }),
        );
    }
}

fn register_init_deep_command(api: &mut ExtensionApi, sender: Arc<ExtensionApi>) {
    api.register_command(
        COMMAND,
        Some(
            "Write AGENTS.md context files for this repository, one per significant directory"
                .into(),
        ),
        Some("[update]".into()),
        Arc::new(move |args, ctx| {
            let sender = Arc::clone(&sender);
            Box::pin(async move {
                let update = args.trim() == "update";
                let settings = Settings::load(&ctx.cwd);
                let root = crate::analyze::project_root(&ctx.cwd);
                let analysis = crate::analyze::analyze(&root);
                let plan = plan(&analysis, &settings, update, &read_existing(root.clone()));
                let text = session_request(&plan);
                if let Err(error) = sender.send_user_message(
                    UserMessageContent::Text(text),
                    SendUserMessageOptions::default(),
                ) {
                    ctx.ui
                        .notify(&format!("/init-deep: {error}"), NotificationType::Error);
                }
                Ok(())
            })
        }),
    );
}
