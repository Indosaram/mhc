#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileInfo {
    pub status: String,
    pub status_label: String,
    /// The name from the root of the repository, with `/` separators.
    pub file: String,
    /// The name before a rename or copy.
    pub from: Option<String>,
}
impl FileInfo {
    /// The name to show; git reports it verbatim, so it may hold escape sequences.
    fn label(&self) -> String {
        maho_tui::terminal_text::sanitize_terminal_label(&match &self.from {
            Some(from) => format!("{from} -> {}", self.file),
            None => self.file.clone(),
        })
    }
}
/// Without `-z` git quotes and escapes names that are not plain ASCII. Without
/// `--no-optional-locks` it locks the index, and another git command can fail on that lock.
pub const STATUS_ARGS: [&str; 4] = ["--no-optional-locks", "status", "--porcelain", "-z"];
/// Prints the way from the working directory up to the root of the repository: `../` or nothing.
pub const TO_ROOT_ARGS: [&str; 2] = ["rev-parse", "--show-cdup"];
/// Parses the output of [`STATUS_ARGS`].
pub fn parse_status(stdout: &str) -> Vec<FileInfo> {
    let mut files = Vec::new();
    let mut entries = stdout.split('\0');
    while let Some(entry) = entries.next() {
        let (Some(status), Some(file)) = (entry.get(..2), entry.get(3..)) else {
            continue;
        };
        if file.is_empty() {
            continue;
        }
        let from = status
            .contains(['R', 'C'])
            .then(|| entries.next().map(str::to_owned))
            .flatten();
        let label = ['M', 'A', 'D', '?', 'R', 'C']
            .into_iter()
            .find(|c| status.contains(*c))
            .map(|c| c.to_string())
            .unwrap_or_else(|| {
                let trimmed = status.trim();
                if trimmed.is_empty() {
                    "~".into()
                } else {
                    trimmed.into()
                }
            });
        files.push(FileInfo {
            status: label.clone(),
            status_label: label,
            file: file.to_owned(),
            from,
        });
    }
    files
}
/// The path of a [`FileInfo::file`] from the working directory, given the output of [`TO_ROOT_ARGS`].
pub fn working_path(to_root: &str, file: &str) -> String {
    format!("{}{file}", to_root.trim_end_matches(['\r', '\n']))
}
pub fn windows_unsafe_cmd_path(path: &str) -> bool {
    path.contains(['&', '|', '<', '>', '^', '%', '\r', '\n'])
}

use maho_ext_api::*;
use std::sync::{Arc, Mutex};
pub struct Diff {
    pub render_binding: crate::files::RenderBinding,
}
impl Extension for Diff {
    fn register(&self, api: &mut ExtensionApi) {
        let sender = Arc::new(ExtensionApi::new(
            api.registered.clone(),
            api.profile.clone(),
            api.events.clone(),
            api.runtime.clone(),
        ));
        let render_binding = self.render_binding.clone();
        api.register_command("diff",Some("Show git changes and open in VS Code diff view".into()),None,Arc::new(move|_,ctx|{let sender=sender.clone();let render_binding=render_binding.clone();Box::pin(async move{
            if !ctx.has_ui{ctx.ui.notify("No UI available",NotificationType::Error);return Ok(());}
            let status=sender.exec("git",&STATUS_ARGS.map(String::from),ExecOptions{cwd:Some(ctx.cwd.clone()),..Default::default()}).await?;
            if status.code!=0{ctx.ui.notify(&format!("git status failed: {}",status.stderr),NotificationType::Error);return Ok(());}
            if status.stdout.trim().is_empty(){ctx.ui.notify("No changes in working tree",NotificationType::Info);return Ok(());}
            let to_root=sender.exec("git",&TO_ROOT_ARGS.map(String::from),ExecOptions{cwd:Some(ctx.cwd.clone()),..Default::default()}).await?;
            if to_root.code!=0{ctx.ui.notify(&format!("git rev-parse failed: {}",to_root.stderr),NotificationType::Error);return Ok(());}
            let to_root=to_root.stdout;
            let files=parse_status(&status.stdout);if files.is_empty(){ctx.ui.notify("No changes found",NotificationType::Info);return Ok(());}
            let tasks=Arc::new(Mutex::new(Vec::<tokio::task::JoinHandle<()>>::new()));let pending=tasks.clone();let owner=ctx.clone();let runtime=tokio::runtime::Handle::current();
            let result=ctx.ui.custom_factory(Arc::new(move|host,theme,_,done|{
                let render=render_binding(host);let owner=owner.clone();let sender=sender.clone();let pending=pending.clone();let selected=files.clone();let to_root=to_root.clone();let runtime=runtime.clone();
                let items=files.iter().enumerate().map(|(index,file)|{let color=match file.status.as_str(){"M"=>"warning","A"=>"success","D"=>"error","?"=>"muted",_=>"dim"};maho_tui::components::select_list::SelectItem{value:index.to_string(),label:format!("{}{}\x1b[39m {}",theme.colors.get(color).map_or("\x1b[39m",String::as_str),file.status_label,file.label()),description:None}}).collect();
                let open=Arc::new(move|index:usize|{if let Some(file)=selected.get(index){let file=file.clone();let path=working_path(&to_root,&file.file);let sender=sender.clone();let owner=owner.clone();pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(runtime.spawn(async move{
                    let result=async{
                        if file.status!="?"{
                            let result=sender.exec("git",&["difftool".into(),"-y".into(),"--tool=vscode".into(),path.clone()],ExecOptions{cwd:Some(owner.cwd.clone()),..Default::default()}).await?;
                            if result.code==0{return Ok(());}
                            owner.ui.notify(&format!("Failed to show diff with vscode for {} (exit {}){}",file.label(),result.code,if result.stderr.trim().is_empty(){String::new()}else{format!(": {}",result.stderr.trim())}),NotificationType::Error);
                            owner.ui.notify("Troubleshooting: check git difftool config (e.g. `git config --get difftool.vscode.cmd`).",NotificationType::Info);
                        }
                        crate::files::open_code(&sender,&owner,&path).await
                    }.await;
                    if let Err(error)=result{owner.ui.notify(&format!("Failed to open {}: {}",file.label(),error.message),NotificationType::Error);}
                }));}});
                let panel=crate::files::FilePicker::new("Select file to diff",items,theme.clone(),render,done,open);Box::pin(async move{Ok(Box::new(panel) as Box<dyn Component>)})
            }),Default::default()).await;
            let tasks=std::mem::take(&mut *tasks.lock().unwrap_or_else(std::sync::PoisonError::into_inner));for task in tasks{let _result=task.await;}
            result?;Ok(())
        })}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn status_priority_and_renames_match_porcelain_policy() {
        let files = parse_status("AM file\0?? new\0R  now\0before\0!! ignored\0x\0");
        assert_eq!(files[0].status, "M");
        assert_eq!(files[1].status, "?");
        assert_eq!(files[2].file, "now");
        assert_eq!(files[2].from.as_deref(), Some("before"));
        assert_eq!(files[2].label(), "before -> now");
        assert_eq!(files[3].status, "!!");
        assert_eq!(files.len(), 4);
    }
    #[test]
    fn names_are_kept_verbatim_and_shown_without_escape_sequences() {
        let files = parse_status(" M 한글 이름.txt\0??  \"a\\b\"\0?? \u{1b}[31mred\0");
        assert_eq!(files[0].label(), "한글 이름.txt");
        assert_eq!(files[1].file, " \"a\\b\"");
        assert_eq!(files[2].file, "\u{1b}[31mred");
        assert_eq!(files[2].label(), "red");
    }
    async fn git(cwd: &std::path::Path, args: &[&str]) -> String {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let result =
            maho_ext_host::exec::exec_command("git", &args, cwd, ExecOptions::default()).await;
        assert_eq!(result.code, 0, "{args:?}: {}", result.stderr);
        result.stdout
    }
    #[tokio::test]
    async fn korean_name_from_a_subdirectory_is_unquoted_and_reachable() {
        let root = tempfile::tempdir().expect("repository");
        let sub = root.path().join("sub");
        std::fs::create_dir(&sub).expect("subdirectory");
        std::fs::write(root.path().join("한글 이름.txt"), "").expect("file");
        git(root.path(), &["init", "--quiet"]).await;
        let files = parse_status(&git(&sub, &STATUS_ARGS).await);
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0].file, "한글 이름.txt");
        let path = working_path(&git(&sub, &TO_ROOT_ARGS).await, &files[0].file);
        assert_eq!(path, "../한글 이름.txt");
        assert!(sub.join(path).is_file());
    }
    #[tokio::test]
    async fn listing_changes_does_not_rewrite_the_index() {
        let root = tempfile::tempdir().expect("repository");
        let file = root.path().join("same.txt");
        std::fs::write(&file, "same\n").expect("file");
        git(root.path(), &["init", "--quiet"]).await;
        git(root.path(), &["add", "."]).await;
        // Same content with another time: git wants to store the new time in the index.
        std::fs::File::options()
            .write(true)
            .open(&file)
            .and_then(|file| {
                file.set_modified(
                    std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000),
                )
            })
            .expect("touch");
        let index = || std::fs::read(root.path().join(".git").join("index")).expect("index");
        let before = index();
        let files = parse_status(&git(root.path(), &STATUS_ARGS).await);
        assert_eq!(files.len(), 1, "{files:?}");
        assert!(index() == before, "/diff rewrote the index");
        // Without the option the same state does rewrite it.
        git(root.path(), &["status", "--porcelain", "-z"]).await;
        assert!(index() != before, "the touched file was not out of date");
    }
    #[test]
    fn cmd_metacharacters_are_unsafe_and_spaces_are_not() {
        assert!(windows_unsafe_cmd_path("a%b"));
        assert!(windows_unsafe_cmd_path("a&b"));
        assert!(!windows_unsafe_cmd_path("a b"));
    }
}
