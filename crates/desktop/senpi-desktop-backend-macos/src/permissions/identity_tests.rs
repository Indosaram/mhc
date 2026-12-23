use std::path::PathBuf;

use super::*;

fn error_for(identity: Option<ResponsibleProcess>) -> DesktopError {
    denial_with_identity(
        TccPermission::ScreenRecording,
        "QA App".to_owned(),
        true,
        true,
        || identity,
    )
}

#[test]
fn without_a_host_name_the_responsible_process_is_named() {
    for (executable, name) in [
        (
            "/System/Applications/Utilities/Terminal.app/Contents/MacOS/Terminal",
            "Terminal",
        ),
        (
            "/Applications/Visual Studio Code.app/Contents/MacOS/Electron",
            "Visual Studio Code",
        ),
        ("/usr/libexec/sshd-keygen-wrapper", "sshd-keygen-wrapper"),
    ] {
        let responsible = || {
            Some(ResponsibleProcess {
                pid: 42,
                executable: PathBuf::from(executable),
                bundle_id: None,
            })
        };
        assert_eq!(launcher_name(None, responsible), name);
    }
}

#[test]
fn self_responsible_identity_names_the_engine() {
    let identity = ResponsibleProcess {
        pid: 41,
        executable: PathBuf::from("/tmp/engine"),
        bundle_id: None,
    };
    let error = error_for(Some(identity));
    assert!(error
        .message
        .ends_with("(TCC identity: responsible=/tmp/engine, pid=41)"));
}

#[test]
fn app_responsible_identity_names_the_app_and_bundle() {
    let identity = ResponsibleProcess {
        pid: 42,
        executable: PathBuf::from("/Applications/QA.app/Contents/MacOS/QA"),
        bundle_id: Some("org.example.qa".to_owned()),
    };
    let error = error_for(Some(identity));
    assert!(error.message.ends_with(
        "(TCC identity: responsible=/Applications/QA.app/Contents/MacOS/QA bundle=org.example.qa, pid=42)"
    ));
}

#[test]
fn unresolved_identity_labels_the_engine_without_guessing() {
    let error = error_for(None);
    let engine = std::env::current_exe().unwrap();
    assert!(error.message.ends_with(&format!(
        "(TCC identity: unresolved (engine executable={}))",
        engine.display()
    )));
}
