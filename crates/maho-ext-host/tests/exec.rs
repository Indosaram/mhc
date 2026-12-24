#[cfg(unix)]
mod unix {
    use maho_ext_api::{AbortSignal, ExecOptions};
    use maho_ext_host::exec::exec_command;
    use std::{path::Path, time::Duration};

    #[tokio::test]
    async fn captures_output_and_nonzero_exit() {
        let result = exec_command(
            "sh",
            &["-c".into(), "printf out; printf err >&2; exit 3".into()],
            Path::new("/tmp"),
            Default::default(),
        )
        .await;
        assert_eq!(
            (
                result.stdout.as_str(),
                result.stderr.as_str(),
                result.code,
                result.killed
            ),
            ("out", "err", 3, false)
        );
    }

    #[tokio::test]
    async fn pre_aborted_exec_reports_termination() {
        let signal = AbortSignal::default();
        signal.abort();
        let result = exec_command(
            "sh",
            &["-c".into(), "while :; do :; done".into()],
            Path::new("/tmp"),
            ExecOptions {
                signal: Some(signal),
                ..Default::default()
            },
        )
        .await;
        assert!(result.killed);
    }

    #[tokio::test]
    async fn quiet_inherited_pipe_releases_after_exit_idle_grace() {
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            exec_command(
                "sh",
                &["-c".into(), "sleep 60 & printf '%s' $!".into()],
                Path::new("/tmp"),
                Default::default(),
            ),
        )
        .await
        .expect("inherited pipe must not hold execution open");
        let pid = result.stdout.parse::<i32>().expect("background process id");
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        )
        .expect("terminate inherited pipe owner");
        assert_eq!(result.code, 0);
        assert!(!result.killed);
    }

    #[tokio::test]
    async fn timeout_terminates_running_process() {
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            exec_command(
                "sh",
                &["-c".into(), "while :; do :; done".into()],
                Path::new("/tmp"),
                ExecOptions {
                    timeout_ms: Some(50),
                    ..Default::default()
                },
            ),
        )
        .await
        .expect("timeout must terminate the process");
        assert!(result.killed);
    }
}

#[cfg(windows)]
mod windows {
    use maho_ext_api::ExecOptions;
    use maho_ext_host::exec::exec_command;
    use std::time::Duration;
    use tokio::{io::AsyncReadExt, net::TcpListener};

    #[tokio::test]
    async fn captures_output_and_nonzero_exit() {
        let result = exec_command(
            "cmd.exe",
            &[
                "/d".into(),
                "/c".into(),
                "echo out& echo err>&2& exit 3".into(),
            ],
            &std::env::temp_dir(),
            Default::default(),
        )
        .await;
        assert_eq!(
            (
                result.stdout.trim_end(),
                result.stderr.trim_end(),
                result.code,
                result.killed
            ),
            ("out", "err", 3, false)
        );
    }

    /// The process below cmd.exe holds a connection to this test, so its end is the end of the stream.
    #[tokio::test]
    async fn timeout_ends_the_processes_below_the_direct_child() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("listen");
        let port = listener.local_addr().expect("listener address").port();
        let script = format!(
            "$client = New-Object Net.Sockets.TcpClient('127.0.0.1', {port}); [void]$client.GetStream().ReadByte()"
        );
        let args = [
            "/d",
            "/c",
            "powershell.exe",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &script,
        ]
        .map(String::from);
        let cwd = std::env::temp_dir();
        let timeout_ms = 60_000;
        let exec = exec_command(
            "cmd.exe",
            &args,
            &cwd,
            ExecOptions {
                timeout_ms: Some(timeout_ms),
                ..Default::default()
            },
        );
        let grandchild = async {
            let (stream, _) = tokio::time::timeout(Duration::from_secs(50), listener.accept())
                .await
                .expect("the grandchild must start")
                .expect("accept the grandchild");
            // The timeout comes now, never before. A paused clock does not move by itself here: the
            // reads of the child's pipes are blocking tasks, and those hold it.
            tokio::time::pause();
            tokio::time::advance(Duration::from_millis(timeout_ms)).await;
            tokio::time::resume();
            stream
        };
        let (result, mut stream) = tokio::join!(exec, grandchild);
        assert!(result.killed);
        let end = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut [0; 1]))
            .await
            .expect("the timeout must end the grandchild");
        // Windows reports the connection of an ended process as closed or as reset.
        assert!(matches!(end, Ok(0) | Err(_)), "{end:?}");
    }
}
