//! Hot-reload events go to the session log, never to stderr (spec profile-config-onboarding §3 D3).

use maho_config::ext::hot_reload::{CONFIG_WATCH_REJECTED, LOG_EVENT, REGISTRATION_ID};
use maho_config::ext::ConfigHotReload;
use maho_config::Env;
use maho_ext_api::{
    EventBus, Extension, ExtensionApi, ExtensionRuntime, ExtensionSessionProfile, LoadedExtension,
    SourceInfo,
};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};

fn records(agent_dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(agent_dir.join("logs/session.log"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("json line"))
        .collect()
}

#[test]
fn given_a_missing_home_and_a_rejection_when_registered_then_only_the_session_log_records_them() {
    let root = tempfile::tempdir().expect("root");
    let agent = root.path().join("agent");
    let cwd = root.path().join("work");
    std::fs::create_dir_all(&cwd).expect("cwd");
    let mut env = Env::new();
    env.insert(
        "HOME".into(),
        root.path()
            .join("missing-home")
            .to_string_lossy()
            .into_owned(),
    );

    let captured = Arc::new(Mutex::new(String::new()));
    let sink = Arc::clone(&captured);
    let previous = maho_tui::process_stdio::set_stderr_writer(Arc::new(move |t: &str| {
        sink.lock().expect("stderr").push_str(t)
    }));

    let mut api = ExtensionApi::new(
        LoadedExtension::new("config-hot-reload", cwd.clone(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    ConfigHotReload {
        env: Some(env),
        agent_dir: Some(agent.clone()),
    }
    .register(&mut api);
    api.events.emit(
        CONFIG_WATCH_REJECTED,
        &json!({
            "registrationId": REGISTRATION_ID,
            "paths": ["/x/.omo/omo.jsonc", "/y/.omo/omo.jsonc"],
            "errors": ["unknown key"],
        }),
    );

    maho_tui::process_stdio::set_stderr_writer(previous);
    assert_eq!(captured.lock().expect("stderr").as_str(), "");

    let records = records(&agent);
    let action = |name: &str| -> Vec<&Value> {
        records
            .iter()
            .filter(|r| r["event"] == LOG_EVENT && r["action"] == name)
            .collect()
    };
    assert_eq!(action("unwatched").len(), 1, "{records:?}");
    let rejected = action("rejected");
    assert_eq!(rejected.len(), 1, "{records:?}");
    assert_eq!(rejected[0]["count"], 2);
    let text = serde_json::to_string(&records).expect("records");
    assert!(!text.contains("/x/.omo"), "{text}");
    assert!(!text.contains("unknown key"), "{text}");
}
