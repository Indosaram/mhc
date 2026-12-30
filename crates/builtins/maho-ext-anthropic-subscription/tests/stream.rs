#![cfg(unix)]

use maho_ai::{
    auth::types::*,
    types::{ContentBlock, Context, Message, StopReason, UserContent, UserMessage},
};
use maho_ext_anthropic_subscription::{
    extension::AnthropicSubscriptionExtension, oauth_login::AnthropicSubscriptionOAuth,
};
use std::{collections::BTreeMap, os::unix::fs::PermissionsExt, sync::Arc};

struct Flow;
#[async_trait::async_trait]
impl OAuthAuth for Flow {
    fn name(&self) -> &str {
        "fixture"
    }
    async fn login(&self, _: &ProviderAuthInteraction) -> anyhow::Result<OAuthCredential> {
        panic!("no login")
    }
    async fn refresh(
        &self,
        _: &OAuthCredential,
        _: &maho_ai::utils::abort::AbortSignal,
    ) -> anyhow::Result<OAuthCredential> {
        panic!("ambient never refreshes")
    }
    async fn to_auth(&self, _: &OAuthCredential) -> anyhow::Result<ModelAuth> {
        Ok(ModelAuth::default())
    }
}

async fn turn(frame: serde_json::Value, resident: bool) -> maho_ai::types::AssistantMessage {
    turn_after(&[], frame, resident).await
}

/// One native turn whose fixture prints `prelude` after the replay and before `frame`.
async fn turn_after(
    prelude: &[serde_json::Value],
    mut frame: serde_json::Value,
    resident: bool,
) -> maho_ai::types::AssistantMessage {
    let directory = tempfile::tempdir().expect("directory");
    let executable = directory.path().join("claude");
    frame["user_message_uuid"] = serde_json::Value::Null;
    let script = format!(
        "#!/usr/bin/python3\nimport json,sys\nf=json.loads(sys.stdin.readline())\nassert f['request']['subtype']=='initialize'\nprint(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{}}}}}}),flush=True)\nf=json.loads(sys.stdin.readline())\nassert f['message']['content'][-1]['text']=='hello'\nif f.get('uuid'):\n print(json.dumps({{'type':'user','isReplay':True,'uuid':f['uuid']}}),flush=True)\nfor p in json.loads({}): print(json.dumps(p),flush=True)\nr=json.loads({})\nr['user_message_uuid']=f.get('uuid')\nprint(json.dumps(r),flush=True)\nfor line in sys.stdin: pass\n",
        serde_json::to_string(&serde_json::Value::from(prelude.to_vec()).to_string())
            .expect("literal"),
        serde_json::to_string(&frame.to_string()).expect("literal")
    );
    std::fs::write(&executable, script).expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let model = maho_ai::models_generated::MODELS["anthropic"]
        .values()
        .next()
        .expect("model")
        .clone();
    let settings = Arc::new(|| {
        maho_ext_anthropic_subscription::settings::load(
            &serde_json::json!({}),
            &serde_json::Value::Null,
            &Default::default(),
        )
    });
    let oauth = Arc::new(AnthropicSubscriptionOAuth::native(
        Arc::new(maho_ai::auth::credential_store::InMemoryCredentialStore::new()),
        settings,
        executable.clone(),
    ));
    let extension = AnthropicSubscriptionExtension::native(
        oauth,
        executable,
        None,
        directory.path().into(),
        directory.path().join("agent"),
        BTreeMap::new(),
    );
    let registry = extension.registry.clone();
    let options = resident.then(|| {
        let mut options = maho_ai::types::SimpleStreamOptions::default();
        options.stream.session_id = Some("resident".into());
        options.stream.request.stream_kind = Some(maho_ai::types::StreamKind::Main);
        options
    });
    let stream = (extension.stream)(
        &model,
        &Context {
            messages: vec![Message::User(UserMessage {
                details: None,
                content: UserContent::Text("hello".into()),
                timestamp: 1,
            })],
            ..Default::default()
        },
        options,
    );
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), stream.result())
        .await
        .expect("bounded native turn")
        .expect("output");
    if resident && output.stop_reason == StopReason::Error {
        assert!(registry.lock().await.entries.is_empty());
    }
    if resident
        && output
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("compactionOwner: \"senpi\""))
    {
        assert!(registry.lock().await.bindings.get("resident").is_none());
    }
    if resident && output.stop_reason == StopReason::Stop {
        assert_eq!(registry.lock().await.reapers.len(), 1);
    }
    registry.lock().await.close_all().await.expect("cleanup");
    assert!(registry.lock().await.reapers.is_empty());
    output
}

/// The agent loop sends the prompt and tools as a leading transcript system message (`build_provider_context`), never
/// in `Context.tools`. senpi `index.ts` replays it through `toBuiltinProviderContext`, so Claude Code is spawned with
/// the built-in tools and the custom-tools MCP server.
#[tokio::test]
async fn a_transcript_system_message_exposes_its_tools_to_claude_code() {
    let directory = tempfile::tempdir().expect("directory");
    let executable = directory.path().join("claude");
    let script = "#!/usr/bin/python3\nimport json,sys\nf=json.loads(sys.stdin.readline())\nseen={'tools':sys.argv[sys.argv.index('--tools')+1],'sdkMcpServers':f['request'].get('sdkMcpServers')}\nprint(json.dumps({'type':'control_response','response':{'subtype':'success','request_id':f['request_id'],'response':{}}}),flush=True)\njson.loads(sys.stdin.readline())\nprint(json.dumps({'type':'result','subtype':'success','result':json.dumps(seen),'usage':{'input_tokens':1,'output_tokens':1},'stop_reason':'end_turn'}),flush=True)\nfor line in sys.stdin: pass\n";
    std::fs::write(&executable, script).expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let model = maho_ai::models_generated::MODELS["anthropic"]
        .values()
        .next()
        .expect("model")
        .clone();
    let oauth = Arc::new(AnthropicSubscriptionOAuth::native(
        Arc::new(maho_ai::auth::credential_store::InMemoryCredentialStore::new()),
        Arc::new(|| {
            maho_ext_anthropic_subscription::settings::load(
                &serde_json::json!({}),
                &serde_json::Value::Null,
                &Default::default(),
            )
        }),
        executable.clone(),
    ));
    let extension = AnthropicSubscriptionExtension::native(
        oauth,
        executable,
        None,
        directory.path().into(),
        directory.path().join("agent"),
        BTreeMap::new(),
    );
    let tool = |name: &str| {
        serde_json::from_value::<maho_ai::types::Tool>(serde_json::json!({"name":name,"description":name,"parameters":{"type":"object","properties":{}}}))
            .expect("tool")
    };
    let context = Context {
        messages: vec![
            Message::System(maho_ai::types::SystemMessage {
                content: UserContent::Text("session prompt".into()),
                sections: Default::default(),
                tools_added: vec![tool("read"), tool("bash"), tool("repoSearch")],
                tools_removed: Vec::new(),
                timestamp: 0,
            }),
            Message::User(UserMessage {
                details: None,
                content: UserContent::Text("hello".into()),
                timestamp: 1,
            }),
        ],
        ..Default::default()
    };
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        (extension.stream)(&model, &context, None).result(),
    )
    .await
    .expect("bounded native turn")
    .expect("output");
    let Some(ContentBlock::Text(text)) = output.content.first() else {
        panic!("no result text: {:?}", output.error_message);
    };
    let seen: serde_json::Value = serde_json::from_str(&text.text).expect("fixture report");
    assert_eq!(
        seen,
        serde_json::json!({"tools":"Read,Bash","sdkMcpServers":["custom-tools"]})
    );
}

#[tokio::test]
async fn native_turn_handshakes_projects_prompt_and_bills_result() {
    let output = turn(serde_json::json!({"type":"result","subtype":"success","result":"native","usage":{"input_tokens":3,"output_tokens":4},"stop_reason":"end_turn"}), false).await;
    assert_eq!(
        output.stop_reason,
        StopReason::Stop,
        "{:?}",
        output.error_message
    );
    assert_eq!(output.usage.total_tokens, 7);
    assert!(matches!(&output.content[0], ContentBlock::Text(text) if text.text == "native"));
}

#[tokio::test]
async fn structured_model_refusal_terminates_before_content() {
    let output = turn(serde_json::json!({"type":"system","subtype":"model_refusal_no_fallback","api_refusal_category":"cyber","api_refusal_explanation":"blocked","content":"Claude refused this request."}), false).await;
    assert_eq!(output.stop_reason, StopReason::Error);
    assert_eq!(
        output.error_message.as_deref(),
        Some("Claude refused this request (cyber): blocked")
    );
    assert!(output.content.is_empty());
}

#[tokio::test]
async fn legacy_assistant_refusal_is_surfaced() {
    let output = turn(serde_json::json!({"type":"assistant","message":{"stop_reason":"refusal","stop_details":{"category":"cyber","explanation":"blocked"}}}), false).await;
    assert_eq!(output.stop_reason, StopReason::Error);
    assert_eq!(
        output.error_message.as_deref(),
        Some("Claude refused this request (cyber): blocked")
    );
    assert!(output.content.is_empty());
}

#[tokio::test]
async fn native_failure_bills_tokens_and_returns_error_event() {
    let output = turn(serde_json::json!({"type":"result","subtype":"error_during_execution","errors":["failed"],"is_error":true,"usage":{"input_tokens":5,"output_tokens":2}}), false).await;
    assert_eq!(output.stop_reason, StopReason::Error);
    assert_eq!(output.usage.total_tokens, 7);
    assert!(output.error_message.is_some());
}

#[tokio::test]
async fn resident_failure_bills_tokens_and_removes_closed_process() {
    let output = turn(serde_json::json!({"type":"result","subtype":"error_during_execution","errors":["failed"],"is_error":true,"usage":{"input_tokens":5,"output_tokens":2}}), true).await;
    assert_eq!(output.stop_reason, StopReason::Error);
    assert_eq!(output.usage.total_tokens, 7);
    assert_eq!(output.diagnostics.expect("continuity").len(), 1);
}

#[tokio::test]
async fn native_factory_shares_resident_registry_and_cancels_reaper_on_close() {
    let output = turn(serde_json::json!({"type":"result","subtype":"success","result":"native","usage":{"input_tokens":3,"output_tokens":4},"stop_reason":"end_turn"}), true).await;
    assert_eq!(output.stop_reason, StopReason::Stop);
    assert_eq!(output.diagnostics.expect("continuity").len(), 1);
}

#[tokio::test]
async fn managed_native_failure_rotates_only_before_visible_delta() {
    use maho_ext_anthropic_subscription::accounts::{
        AccountSlot, AccountSource, add_account, empty_credential,
    };
    for visible in [false, true] {
        let directory = tempfile::tempdir().expect("directory");
        let executable = directory.path().join("claude");
        let attempts = directory.path().join("attempts");
        let script = format!(
            "#!/usr/bin/python3\nimport json,sys,os\nf=json.loads(sys.stdin.readline())\nprint(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{}}}}}}),flush=True)\nf=json.loads(sys.stdin.readline())\nslot=os.environ['CLAUDE_CODE_OAUTH_TOKEN']\nwith open({},'a') as log: log.write(slot+'\\n')\nif slot=='fixture-a':\n if {}:\n  print(json.dumps({{'type':'stream_event','event':{{'type':'content_block_start','index':0,'content_block':{{'type':'text','text':''}}}}}}),flush=True)\n  print(json.dumps({{'type':'stream_event','event':{{'type':'content_block_delta','index':0,'delta':{{'type':'text_delta','text':'partial'}}}}}}),flush=True)\n print(json.dumps({{'type':'result','subtype':'error_during_execution','errors':['rate_limit'],'is_error':True}}),flush=True)\nelse:\n print(json.dumps({{'type':'result','subtype':'success','result':'rotated','usage':{{}},'stop_reason':'end_turn'}}),flush=True)\nfor line in sys.stdin: pass\n",
            serde_json::to_string(attempts.to_str().expect("path")).expect("literal"),
            if visible { "True" } else { "False" }
        );
        std::fs::write(&executable, script).expect("script");
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
            .expect("permissions");
        let store = Arc::new(maho_ai::auth::credential_store::InMemoryCredentialStore::new());
        let mut credential = empty_credential();
        for name in ["a", "b"] {
            credential = add_account(
                &credential,
                AccountSlot {
                    name: name.into(),
                    display_name: None,
                    refresh: "fixture".into(),
                    access: format!("fixture-{name}"),
                    expires: 9_000_000_000_000_000.0,
                    source: AccountSource::Login,
                    blocked_until: None,
                    block_reason: None,
                    ..Default::default()
                },
            )
            .expect("slot");
        }
        credential
            .extra
            .insert("pinned".into(), serde_json::json!("a"));
        store
            .modify(
                "anthropic-subscription",
                Box::new(move |_| Box::pin(async move { Ok(Some(Credential::OAuth(credential))) })),
                None,
            )
            .await
            .expect("seed");
        let settings = Arc::new(|| {
            maho_ext_anthropic_subscription::settings::load(
                &serde_json::json!({}),
                &serde_json::Value::Null,
                &Default::default(),
            )
        });
        let oauth = Arc::new(AnthropicSubscriptionOAuth::native(
            store.clone(),
            settings,
            executable.clone(),
        ));
        let agent_dir = directory.path().join("agent");
        let mut settings_manager = maho_core::settings_manager::SettingsManager::create(
            &agent_dir.to_string_lossy(),
            &agent_dir.to_string_lossy(),
            &agent_dir.to_string_lossy(),
            false,
        );
        maho_core::provider_consent::record_rotation_consent(
            &mut settings_manager,
            "anthropic-subscription",
        )
        .expect("record rotation consent");
        let extension = AnthropicSubscriptionExtension::native(
            oauth,
            executable,
            None,
            directory.path().into(),
            agent_dir,
            Default::default(),
        );
        let model = maho_ai::models_generated::MODELS["anthropic"]
            .values()
            .next()
            .expect("model")
            .clone();
        let stream = (extension.stream)(
            &model,
            &Context {
                messages: vec![Message::User(UserMessage {
                    details: None,
                    content: UserContent::Text("hello".into()),
                    timestamp: 1,
                })],
                ..Default::default()
            },
            None,
        );
        let output = tokio::time::timeout(std::time::Duration::from_secs(10), stream.result())
            .await
            .expect("bounded turn")
            .expect("output");
        assert_eq!(
            std::fs::read_to_string(attempts).expect("attempt log"),
            if visible {
                "fixture-a\n"
            } else {
                "fixture-a\nfixture-b\n"
            }
        );
        assert_eq!(
            output.stop_reason,
            if visible {
                StopReason::Error
            } else {
                StopReason::Stop
            }
        );
        if visible {
            assert!(
                output
                    .error_message
                    .expect("error")
                    .starts_with("senpi:no-turn-retry:")
            );
        } else {
            assert!(matches!(&output.content[0],ContentBlock::Text(text) if text.text=="rotated"));
        }
        let stored = store
            .read("anthropic-subscription", None)
            .await
            .expect("read")
            .expect("stored")
            .into_oauth()
            .expect("oauth");
        assert_eq!(stored.extra["accounts"][0]["blockReason"], "rate_limit");
    }
}

#[tokio::test]
async fn rotation_consent_gates_anthropic_subscription_stream() {
    use maho_ext_anthropic_subscription::accounts::{
        AccountSlot, AccountSource, add_account, empty_credential,
    };
    let directory = tempfile::tempdir().expect("directory");
    let executable = directory.path().join("claude");
    let attempts = directory.path().join("attempts");
    let script = format!(
        "#!/usr/bin/python3\nimport json,sys,os\nf=json.loads(sys.stdin.readline())\nprint(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{}}}}}}),flush=True)\nf=json.loads(sys.stdin.readline())\nslot=os.environ['CLAUDE_CODE_OAUTH_TOKEN']\nwith open({},'a') as log: log.write(slot+'\\n')\nif slot=='fixture-a':\n print(json.dumps({{'type':'result','subtype':'error_during_execution','errors':['rate_limit'],'is_error':True}}),flush=True)\nelse:\n print(json.dumps({{'type':'result','subtype':'success','result':'rotated','usage':{{}},'stop_reason':'end_turn'}}),flush=True)\nfor line in sys.stdin: pass\n",
        serde_json::to_string(attempts.to_str().expect("path")).expect("literal")
    );
    std::fs::write(&executable, script).expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");

    let agent_dir = directory.path().join("agent");
    let mut settings_manager = maho_core::settings_manager::SettingsManager::create(
        &agent_dir.to_string_lossy(),
        &agent_dir.to_string_lossy(),
        &agent_dir.to_string_lossy(),
        false,
    );

    let make_run = |store: Arc<dyn CredentialStore>| {
        let executable = executable.clone();
        let agent_dir = agent_dir.clone();
        let directory = directory.path().to_path_buf();
        async move {
            let settings = Arc::new(|| {
                maho_ext_anthropic_subscription::settings::load(
                    &serde_json::json!({}),
                    &serde_json::Value::Null,
                    &Default::default(),
                )
            });
            let oauth = Arc::new(AnthropicSubscriptionOAuth::native(
                store,
                settings,
                executable.clone(),
            ));
            let extension = AnthropicSubscriptionExtension::native(
                oauth,
                executable,
                None,
                directory,
                agent_dir,
                Default::default(),
            );
            let model = maho_ai::models_generated::MODELS["anthropic"]
                .values()
                .next()
                .expect("model")
                .clone();
            let stream = (extension.stream)(
                &model,
                &Context {
                    messages: vec![Message::User(UserMessage {
                        details: None,
                        content: UserContent::Text("hello".into()),
                        timestamp: 1,
                    })],
                    ..Default::default()
                },
                None,
            );
            tokio::time::timeout(std::time::Duration::from_secs(10), stream.result())
                .await
                .expect("bounded turn")
                .expect("output")
        }
    };

    let seed_store = || async {
        let store = Arc::new(maho_ai::auth::credential_store::InMemoryCredentialStore::new());
        let mut credential = empty_credential();
        for name in ["a", "b"] {
            credential = add_account(
                &credential,
                AccountSlot {
                    name: name.into(),
                    display_name: None,
                    refresh: "fixture".into(),
                    access: format!("fixture-{name}"),
                    expires: 9_000_000_000_000_000.0,
                    source: AccountSource::Login,
                    blocked_until: None,
                    block_reason: None,
                    ..Default::default()
                },
            )
            .expect("slot");
        }
        credential
            .extra
            .insert("pinned".into(), serde_json::json!("a"));
        store
            .modify(
                "anthropic-subscription",
                Box::new(move |_| Box::pin(async move { Ok(Some(Credential::OAuth(credential))) })),
                None,
            )
            .await
            .expect("seed");
        store
    };

    // 1. Two accounts and no consent -> exact attempt sequence [a1] and error text contains notice
    let _ = std::fs::remove_file(&attempts);
    let output1 = make_run(seed_store().await).await;
    assert_eq!(
        std::fs::read_to_string(&attempts).expect("attempts"),
        "fixture-a\n"
    );
    assert_eq!(output1.stop_reason, StopReason::Error);
    assert!(output1.error_message.as_deref().unwrap_or_default().contains("Automatic rotation across 2 accounts is off. Enable it with `mhc auth consent anthropic-subscription --rotation`."));

    // 2. With consent -> exact attempt sequence [a1, a2]
    let _ = std::fs::remove_file(&attempts);
    maho_core::provider_consent::record_rotation_consent(
        &mut settings_manager,
        "anthropic-subscription",
    )
    .expect("record");
    let output2 = make_run(seed_store().await).await;
    assert_eq!(
        std::fs::read_to_string(&attempts).expect("attempts"),
        "fixture-a\nfixture-b\n"
    );
    assert_eq!(output2.stop_reason, StopReason::Stop);

    // 3. After --revoke -> exact attempt sequence [a1] and error text contains notice
    let _ = std::fs::remove_file(&attempts);
    maho_core::provider_consent::revoke_rotation_consent(
        &mut settings_manager,
        "anthropic-subscription",
    )
    .expect("revoke");
    let output3 = make_run(seed_store().await).await;
    assert_eq!(
        std::fs::read_to_string(&attempts).expect("attempts"),
        "fixture-a\n"
    );
    assert_eq!(output3.stop_reason, StopReason::Error);
    assert!(output3.error_message.as_deref().unwrap_or_default().contains("Automatic rotation across 2 accounts is off. Enable it with `mhc auth consent anthropic-subscription --rotation`."));
}

#[tokio::test]
async fn cli_account_blocks_rotate_with_consent_and_survive_fresh_stream_state() {
    use crate::fixture_credential_store::DiskStore;
    use maho_ext_anthropic_subscription::accounts::{
        AccountSlot, AccountStore, add_account, empty_credential,
    };
    use serde_json::{Value, json};

    const PROVIDER: &str = "anthropic-subscription";
    const FIRST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SECOND: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    for (failure, reason) in [
        ("You've hit your session limit · resets 3pm", "rate_limit"),
        ("authentication_failed: token revoked", "auth_error"),
    ] {
        let fixture = tempfile::tempdir().expect("fixture");
        let agent_dir = fixture.path().join("agent");
        std::fs::create_dir(&agent_dir).expect("agent directory");
        let auth_path = agent_dir.join("auth.json");
        let account_root = agent_dir.join("anthropic-subscription-claude");
        assert_eq!(
            maho_core::config::claude_cli_account_root(&agent_dir),
            account_root,
            "run fixture without a host Claude account-root override"
        );
        let shared = fixture.path().join("shared");
        let executable = fixture.path().join("claude-fixture");
        let attempts = fixture.path().join("attempts");
        let script = format!(
            r#"#!/usr/bin/python3
import json, os, sys
f = json.loads(sys.stdin.readline())
print(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{'account':{{'apiProvider':'firstParty'}}}}}}}}),flush=True)
f = json.loads(sys.stdin.readline())
slot = os.path.basename(os.environ['CLAUDE_CONFIG_DIR'])
assert 'CLAUDE_CODE_OAUTH_TOKEN' not in os.environ
with open({}, 'a') as log:
    log.write(slot + '\n')
if slot == '{FIRST}':
    print(json.dumps({{'type':'result','subtype':'error_during_execution','errors':[{}],'is_error':True}}),flush=True)
else:
    assert slot == '{SECOND}'
    print(json.dumps({{'type':'result','subtype':'success','result':'rotated','usage':{{}},'stop_reason':'end_turn'}}),flush=True)
for line in sys.stdin: pass
"#,
            json!(attempts),
            json!(failure),
        );
        std::fs::write(&executable, script).expect("fixture script");
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
            .expect("executable fixture");
        let agent = agent_dir.to_string_lossy();
        let mut manager =
            maho_core::settings_manager::SettingsManager::create(&agent, &agent, &agent, false);
        maho_core::provider_consent::record_consent(&mut manager, PROVIDER)
            .expect("base provider consent");
        maho_core::provider_consent::record_rotation_consent(&mut manager, PROVIDER)
            .expect("rotation consent");
        let mut credential = empty_credential();
        for (name, dir_id) in [("fixture-first", FIRST), ("fixture-second", SECOND)] {
            credential = add_account(
                &credential,
                AccountSlot {
                    name: name.into(),
                    store: Some(AccountStore::ClaudeCli),
                    dir_id: Some(dir_id.into()),
                    ..Default::default()
                },
            )
            .expect("CLI account");
        }
        credential
            .extra
            .insert("pinned".into(), json!("fixture-first"));
        let model = maho_ai::models_generated::MODELS["anthropic"]
            .values()
            .next()
            .expect("model")
            .clone();
        let context = Context {
            messages: vec![Message::User(UserMessage {
                details: None,
                content: UserContent::Text("hello".into()),
                timestamp: 1,
            })],
            ..Default::default()
        };

        DiskStore::new(&auth_path)
            .modify(
                PROVIDER,
                Box::new(move |_| Box::pin(async move { Ok(Some(Credential::OAuth(credential))) })),
                None,
            )
            .await
            .expect("seed auth.json");
        for expected in [format!("{FIRST}\n{SECOND}\n"), format!("{SECOND}\n")] {
            let store = Arc::new(DiskStore::new(&auth_path));
            let deps = maho_ext_anthropic_subscription::stream::StreamDeps {
                executable: executable.clone(),
                source: None,
                cwd: fixture.path().to_owned(),
                agent_dir: agent_dir.clone(),
                environment: [
                    (
                        "CLAUDE_CONFIG_DIR".into(),
                        shared.to_string_lossy().into_owned(),
                    ),
                    ("HOME".into(), fixture.path().to_string_lossy().into_owned()),
                ]
                .into(),
                settings: maho_ext_anthropic_subscription::settings::load(
                    &json!({}),
                    &Value::Null,
                    &Default::default(),
                ),
                store: store.clone(),
                refresh: Arc::new(Flow),
                registry: Default::default(),
                watch: Default::default(),
                now: Arc::new(|| 1_700_000_000_000),
            };
            let stream = maho_ext_anthropic_subscription::stream::stream_anthropic_subscription(
                model.clone(),
                context.clone(),
                None,
                deps,
            );
            let output = tokio::time::timeout(std::time::Duration::from_secs(10), stream.result())
                .await
                .expect("bounded fixture")
                .expect("output");
            assert_eq!(
                output.stop_reason,
                StopReason::Stop,
                "{:?}",
                output.error_message
            );
            assert_eq!(
                std::fs::read_to_string(&attempts).expect("attempt paths"),
                expected
            );
            std::fs::remove_file(&attempts).expect("reset attempt log");

            let stored = store
                .read(PROVIDER, None)
                .await
                .expect("read")
                .expect("stored");
            let first = &stored.as_oauth().expect("oauth").extra["accounts"][0];
            assert_eq!(first["blockReason"], reason);
            assert_eq!(first["blockedAt"], json!(1_700_000_000_000_f64));
            if reason == "auth_error" {
                assert_eq!(first["authVerdict"]["dirId"], FIRST);
            }
            assert!(first.get("access").is_none() && first.get("refresh").is_none());
        }
        let log = std::fs::read_to_string(agent_dir.join("logs/session.log")).expect("session log");
        let blocks: Vec<Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).expect("log JSON"))
            .filter(|event: &Value| event["event"] == "account_blocked")
            .collect();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["reason"], reason);
        assert_eq!(blocks[0]["source"], "shared");
        assert!(blocks[0]["actor"].is_string());
        assert!(!blocks[0].to_string().contains("fixture-first"));
        assert!(!blocks[0].to_string().contains(failure));
    }
}

async fn managed_turn(
    script_body: &str,
    settings: serde_json::Value,
    consent: bool,
) -> (maho_ai::types::AssistantMessage, String, String) {
    use maho_ext_anthropic_subscription::accounts::{
        AccountSlot, AccountSource, add_account, empty_credential,
    };
    let directory = tempfile::tempdir().expect("directory");
    let executable = directory.path().join("claude");
    let attempts = directory.path().join("attempts");
    let prompts = directory.path().join("prompts");
    let script = format!(
        "#!/usr/bin/python3\nimport json,sys,os\nf=json.loads(sys.stdin.readline())\nprint(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':f['request_id'],'response':{{}}}}}}),flush=True)\nf=json.loads(sys.stdin.readline())\nslot=os.environ['CLAUDE_CODE_OAUTH_TOKEN']\nwith open({},'a') as log: log.write(slot+'\\n')\nwith open({},'a') as log: log.write(json.dumps(f['message']['content'])+'\\n')\n{script_body}\nfor line in sys.stdin: pass\n",
        serde_json::to_string(attempts.to_str().expect("path")).expect("literal"),
        serde_json::to_string(prompts.to_str().expect("path")).expect("literal"),
    );
    std::fs::write(&executable, script).expect("script");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    let store = Arc::new(maho_ai::auth::credential_store::InMemoryCredentialStore::new());
    let mut credential = empty_credential();
    for name in ["a", "b"] {
        credential = add_account(
            &credential,
            AccountSlot {
                name: name.into(),
                refresh: "fixture".into(),
                access: format!("fixture-{name}"),
                expires: 9_000_000_000_000_000.0,
                source: AccountSource::Login,
                ..Default::default()
            },
        )
        .expect("slot");
    }
    credential
        .extra
        .insert("pinned".into(), serde_json::json!("a"));
    store
        .modify(
            "anthropic-subscription",
            Box::new(move |_| Box::pin(async move { Ok(Some(Credential::OAuth(credential))) })),
            None,
        )
        .await
        .expect("seed");
    let settings = Arc::new(move || {
        maho_ext_anthropic_subscription::settings::load(
            &settings,
            &serde_json::Value::Null,
            &Default::default(),
        )
    });
    let oauth = Arc::new(AnthropicSubscriptionOAuth::native(
        store.clone(),
        settings,
        executable.clone(),
    ));
    let agent_dir = directory.path().join("agent");
    if consent {
        let mut settings_manager = maho_core::settings_manager::SettingsManager::create(
            &agent_dir.to_string_lossy(),
            &agent_dir.to_string_lossy(),
            &agent_dir.to_string_lossy(),
            false,
        );
        maho_core::provider_consent::record_rotation_consent(
            &mut settings_manager,
            "anthropic-subscription",
        )
        .expect("record rotation consent");
    }
    let extension = AnthropicSubscriptionExtension::native(
        oauth,
        executable,
        None,
        directory.path().into(),
        agent_dir,
        Default::default(),
    );
    let model = maho_ai::models_generated::MODELS["anthropic"]
        .values()
        .next()
        .expect("model")
        .clone();
    let stream = (extension.stream)(
        &model,
        &Context {
            messages: vec![
                Message::User(UserMessage {
                    details: None,
                    content: UserContent::Text("earlier".into()),
                    timestamp: 1,
                }),
                Message::User(UserMessage {
                    details: None,
                    content: UserContent::Text("hello".into()),
                    timestamp: 2,
                }),
            ],
            ..Default::default()
        },
        None,
    );
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), stream.result())
        .await
        .expect("bounded turn")
        .expect("output");
    (
        output,
        std::fs::read_to_string(&attempts).unwrap_or_default(),
        std::fs::read_to_string(&prompts).unwrap_or_default(),
    )
}

const RATE_LIMIT_ON_A: &str = "if slot=='fixture-a':\n print(json.dumps({'type':'result','subtype':'error_during_execution','errors':['rate_limit'],'is_error':True}),flush=True)\nelse:\n print(json.dumps({'type':'result','subtype':'success','result':'rotated','usage':{},'stop_reason':'end_turn'}),flush=True)";

#[tokio::test]
async fn account_fallback_off_keeps_the_turn_on_the_selected_account() {
    let (output, attempts, _) = managed_turn(
        RATE_LIMIT_ON_A,
        serde_json::json!({"anthropicSubscriptionProvider":{"accountFallback":false}}),
        true,
    )
    .await;
    assert_eq!(attempts, "fixture-a\n");
    assert_eq!(output.stop_reason, StopReason::Error);
    let (output, attempts, _) = managed_turn(RATE_LIMIT_ON_A, serde_json::json!({}), true).await;
    assert_eq!(attempts, "fixture-a\nfixture-b\n");
    assert_eq!(output.stop_reason, StopReason::Stop);
}

#[tokio::test]
async fn a_native_compaction_while_senpi_owns_compaction_stops_the_turn() {
    let body = "print(json.dumps({'type':'system','subtype':'compact_boundary','compact_metadata':{'trigger':'auto','pre_tokens':10}}),flush=True)\nprint(json.dumps({'type':'result','subtype':'success','result':'compacted','usage':{},'stop_reason':'end_turn'}),flush=True)";
    let (output, attempts, _) = managed_turn(body, serde_json::json!({}), true).await;
    assert_eq!(attempts, "fixture-a\n");
    assert_eq!(output.stop_reason, StopReason::Error);
    assert!(
        output
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("compactionOwner: \"senpi\""))
    );
    let (output, _, _) = managed_turn(
        body,
        serde_json::json!({"anthropicSubscriptionProvider":{"compactionOwner":"sdk"}}),
        true,
    )
    .await;
    assert_eq!(output.stop_reason, StopReason::Stop);
}

#[tokio::test]
async fn a_native_compaction_on_the_resident_lane_stops_the_turn_and_drops_the_lineage() {
    let boundary = serde_json::json!({"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"auto","pre_tokens":10}});
    let result = serde_json::json!({"type":"result","subtype":"success","result":"compacted","usage":{},"stop_reason":"end_turn"});
    let output = turn_after(std::slice::from_ref(&boundary), result.clone(), true).await;
    assert_eq!(output.stop_reason, StopReason::Error);
    assert!(
        output
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("compactionOwner: \"senpi\""))
    );
    assert!(output.content.is_empty());
    let output = turn_after(&[], result, true).await;
    assert_eq!(output.stop_reason, StopReason::Stop);
}

#[tokio::test]
async fn a_managed_one_shot_prompt_marks_its_history_for_the_one_hour_cache() {
    let body = "print(json.dumps({'type':'result','subtype':'success','result':'ok','usage':{},'stop_reason':'end_turn'}),flush=True)";
    let (output, _, prompts) = managed_turn(body, serde_json::json!({}), true).await;
    assert_eq!(output.stop_reason, StopReason::Stop);
    let blocks: Vec<serde_json::Value> =
        serde_json::from_str(prompts.lines().next().expect("prompt")).expect("blocks");
    let marked: Vec<_> = blocks
        .iter()
        .filter_map(|block| block.get("cache_control"))
        .collect();
    assert_eq!(
        marked,
        [&serde_json::json!({"type":"ephemeral","ttl":"1h"})]
    );
}
