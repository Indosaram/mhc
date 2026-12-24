//! Port of senpi `experimental/process.ts`.

pub const INTERNAL_PROCESS_ENV: &str = "__PI_INTERNAL_SPAWN";
pub const MAX_CONTROL_LINE_BYTES: usize = 128 * 1024 * 1024;
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InternalProcessRole {
    Coordinator,
    Server,
    SessionWorker,
    RpcSessionWorker,
}
/// The multi-session RPC host's per-session worker (senpi `modes/rpc/session-worker.ts`), distinct
/// from the experimental chord session worker.
pub const RPC_SESSION_WORKER_ROLE: &str = "rpc-session-worker";
pub fn parse_internal_process_role(
    value: Option<&str>,
) -> Result<Option<InternalProcessRole>, String> {
    match value {
        None => Ok(None),
        Some("coordinator") => Ok(Some(InternalProcessRole::Coordinator)),
        Some("server") => Ok(Some(InternalProcessRole::Server)),
        Some("session-worker") => Ok(Some(InternalProcessRole::SessionWorker)),
        Some(RPC_SESSION_WORKER_ROLE) => Ok(Some(InternalProcessRole::RpcSessionWorker)),
        Some(value) => Err(format!("Unsupported internal process role: {value}")),
    }
}
pub fn encode_control_line(message: &serde_json::Value) -> Result<String, String> {
    let line = format!(
        "{}\n",
        serde_json::to_string(message).map_err(|e| e.to_string())?
    );
    if line.len() > MAX_CONTROL_LINE_BYTES {
        return Err("Internal control message is too large".to_owned());
    }
    Ok(line)
}
pub fn normalize_agent_dir_lane(env: &mut std::collections::BTreeMap<String, String>) {
    if env.contains_key("PI_CODING_AGENT_DIR") {
        env.retain(|key, _| key == "PI_CODING_AGENT_DIR" || !key.ends_with("_CODING_AGENT_DIR"));
    }
}
pub fn consume_internal_process_role(
    env: &mut std::collections::BTreeMap<String, String>,
) -> Result<Option<InternalProcessRole>, String> {
    let role = parse_internal_process_role(env.get(INTERNAL_PROCESS_ENV).map(String::as_str))?;
    env.remove(INTERNAL_PROCESS_ENV);
    Ok(role)
}
/// senpi `getInternalProcessRole`: read and validate the role from the real process environment without consuming it.
pub fn get_internal_process_role() -> Result<Option<InternalProcessRole>, String> {
    parse_internal_process_role(std::env::var(INTERNAL_PROCESS_ENV).ok().as_deref())
}
/// senpi `consumeInternalProcessRole` over the real process environment: read, validate, then remove the role so
/// descendants do not inherit it. An invalid role is an error and stays set, as upstream throws before the delete.
/// Removing a variable is only sound while the process is single-threaded (see `maho_process_env`).
pub fn consume_process_internal_role() -> Result<Option<InternalProcessRole>, String> {
    let role = get_internal_process_role()?;
    maho_process_env::remove([INTERNAL_PROCESS_ENV]);
    Ok(role)
}
/// senpi `terminateInternalProcess`: force the child to exit (SIGKILL on Unix) and wait until it can no longer take ownership.
pub async fn terminate_internal_process(child: &mut tokio::process::Child) -> std::io::Result<()> {
    if child.try_wait()?.is_none() {
        child.start_kill()?;
        child.wait().await?;
    }
    Ok(())
}
pub fn spawn_internal_process(
    role: InternalProcessRole,
    args: &[String],
    cwd: &std::path::Path,
    env: &std::collections::BTreeMap<String, String>,
) -> std::io::Result<tokio::process::Child> {
    let mut env = env.clone();
    normalize_agent_dir_lane(&mut env);
    env.insert(
        INTERNAL_PROCESS_ENV.to_owned(),
        match role {
            InternalProcessRole::Coordinator => "coordinator",
            InternalProcessRole::Server => "server",
            InternalProcessRole::SessionWorker => "session-worker",
            InternalProcessRole::RpcSessionWorker => RPC_SESSION_WORKER_ROLE,
        }
        .to_owned(),
    );
    // The folder variables that `normalize_agent_dir_lane` drops from the text environment.
    let one_agent_dir = env.contains_key("PI_CODING_AGENT_DIR");
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(maho_support::non_utf8_env(|name| {
            !(one_agent_dir && name.ends_with("_CODING_AGENT_DIR"))
        }))
        .envs(env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(0x00000008 | 0x00000200 | 0x08000000);
    command.spawn()
}
