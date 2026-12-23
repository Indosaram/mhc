use crate::{
    bash::*,
    definition::{ToolDefinition, ToolError, ToolFuture},
    machine::ToolMachine,
};
use maho_agent::shell_lookup::find_on_system_windows_path;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
pub type PowerShellToolOptions = BashToolOptions;
const UTF8_OUTPUT_PREFIX: &str =
    "try { [Console]::OutputEncoding=[System.Text.Encoding]::UTF8 } catch {}\n";
pub const POWERSHELL_ARGS: [&str; 5] = [
    "-NoProfile",
    "-NonInteractive",
    "-ExecutionPolicy",
    "Bypass",
    "-Command",
];

/// senpi utils/shell.ts `getPowerShellConfig`: Windows only, preferring PowerShell 7 (`pwsh.exe`).
pub async fn get_powershell_config() -> Result<(String, Vec<String>), ToolError> {
    if !cfg!(windows) {
        return Err(ToolError::Message(
            "The powershell tool is only available on Windows.".into(),
        ));
    }
    let shell = find_on_system_windows_path("pwsh.exe")
        .or_else(|| find_on_system_windows_path("powershell.exe"))
        .ok_or_else(|| ToolError::Message("No PowerShell executable found. Install PowerShell or add powershell.exe/pwsh.exe to PATH.".into()))?;
    Ok((
        shell,
        POWERSHELL_ARGS.into_iter().map(str::to_owned).collect(),
    ))
}

struct LocalPowerShellOperations {
    machine: Option<ToolMachine>,
}

impl BashOperations for LocalPowerShellOperations {
    fn exec<'a>(
        &'a self,
        command: &'a str,
        cwd: &'a Path,
        options: BashExecOptions,
    ) -> ToolFuture<'a, BashExit> {
        Box::pin(async move {
            resolve_timeout_ms(options.timeout)?;
            if options.signal.is_aborted() {
                return Err(ToolError::Message("aborted".into()));
            }
            let (shell, args) = get_powershell_config().await?;
            let config = crate::shell::ShellConfig {
                shell,
                args,
                command_transport: None,
                kind: None,
            };
            let operations = create_local_shell_operations_with_machine(
                "PowerShell",
                Arc::new(move || Ok(config.clone())),
                self.machine.clone(),
            );
            operations
                .exec(&format!("{UTF8_OUTPUT_PREFIX}{command}"), cwd, options)
                .await
        })
    }
}

pub fn create_local_powershell_operations() -> Arc<dyn BashOperations> {
    Arc::new(LocalPowerShellOperations { machine: None })
}

pub fn create_local_powershell_operations_with_machine(
    machine: Option<ToolMachine>,
) -> Arc<dyn BashOperations> {
    Arc::new(LocalPowerShellOperations { machine })
}

pub fn create_powershell_tool_definition(
    cwd: PathBuf,
    mut options: PowerShellToolOptions,
) -> ToolDefinition {
    // The default PowerShell operations are local, not caller-injected: only a caller's own operations pin the tool.
    let server_pinned = options.operations.is_some() || options.spawn_hook.is_some();
    if options.operations.is_none() {
        options.operations = Some(create_local_powershell_operations_with_machine(
            options.machine.clone(),
        ));
    }
    let mut tool = create_shell_tool_definition(
        cwd,
        ShellToolConfig {
            name: "powershell".into(),
            label: "powershell".into(),
            shell_name: "PowerShell".into(),
            prompt: "PS>".into(),
            prompt_snippet: "Execute PowerShell commands".into(),
            prompt_guidelines: Some(vec![BASH_PROMPT_GUIDELINE.into()]),
            full_prompt_guidelines: Some(vec![BASH_PROMPT_GUIDELINE.into()]),
            temp_file_prefix: "pi-powershell".into(),
        },
        options,
    );
    tool.server_pinned = server_pinned.then_some(true);
    tool
}
