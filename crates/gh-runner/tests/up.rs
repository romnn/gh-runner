//! `gh-runner up` as a service manager runs it, with signals sent to its process and a fake
//! `gh` on its `PATH`.

#![cfg(unix)]

use indoc::formatdoc;
use rustix::process::{Pid, Signal, kill_process, test_kill_process};
use std::process::Stdio;
use std::time::{Duration, Instant};

// Clippy allows `unwrap` in tests only inside `#[test]` functions and `#[cfg(test)]` modules.
#[cfg(test)]
mod setup {
    use indoc::formatdoc;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::time::{Duration, Instant};

    /// A directory with a config, a data directory and fake commands for `up`.
    pub(crate) struct Setup {
        directory: tempfile::TempDir,
    }

    impl Setup {
        pub(crate) fn new() -> Self {
            let setup = Self {
                directory: tempfile::tempdir().unwrap(),
            };
            std::fs::create_dir(setup.bin()).unwrap();
            // A runner of the provider that runs on this host, so `up` gets to the token lookup
            let provider = if cfg!(target_os = "macos") {
                "tart"
            } else {
                "incus"
            };
            std::fs::write(
                setup.path().join("gh-runner.toml"),
                formatdoc! {r#"
                    [[runners]]
                    repositories = ["o/*"]
                    provider = "{provider}"
                    image = "i"
                    cpus = 2
                    memory = "2GiB"
                "#},
            )
            .unwrap();
            setup
        }

        pub(crate) fn path(&self) -> &Path {
            self.directory.path()
        }

        fn bin(&self) -> PathBuf {
            self.path().join("bin")
        }

        /// Puts the shell script `body` on the `PATH` of `up` as `name`.
        pub(crate) fn command(&self, name: &str, body: &str) {
            let path = self.bin().join(name);
            let script = formatdoc! {"
                #!/bin/sh
                {body}
            "};
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        pub(crate) fn up(&self, stdout: Stdio, stderr: Stdio) -> Child {
            let path = format!(
                "{}:{}",
                self.bin().display(),
                std::env::var("PATH").unwrap()
            );
            Command::new(env!("CARGO_BIN_EXE_gh-runner"))
                .args(["up", "--config"])
                .arg(self.path().join("gh-runner.toml"))
                .env("PATH", path)
                .env("HOME", self.path().join("home"))
                .env("XDG_STATE_HOME", self.path().join("state"))
                .env_remove("GH_TOKEN")
                .stdin(Stdio::null())
                .stdout(stdout)
                .stderr(stderr)
                .spawn()
                .unwrap()
        }
    }

    /// Waits up to `timeout` for `child` to exit; kills it when it does not.
    pub(crate) fn exit_status(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait().unwrap() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        child.kill().ok();
        child.wait().ok();
        None
    }
}

use setup::{Setup, exit_status};

/// A SIGTERM while `gh auth token` hangs stops `up` before it starts, and takes `gh` with it.
#[test]
fn sigterm_during_the_token_lookup_kills_gh() {
    let setup = Setup::new();
    let pid_file = setup.path().join("gh.pid");
    setup.command(
        "gh",
        &formatdoc! {"
            echo $$ > '{}'
            exec sleep 30",
            pid_file.display()
        },
    );

    let mut up = setup.up(Stdio::null(), Stdio::inherit());
    let deadline = Instant::now() + Duration::from_secs(10);
    let gh = loop {
        if let Some(pid) = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|pid| pid.trim().parse().ok())
            .and_then(Pid::from_raw)
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "`gh` did not start");
        std::thread::sleep(Duration::from_millis(20));
    };

    kill_process(Pid::from_child(&up), Signal::TERM).unwrap();

    let status = exit_status(&mut up, Duration::from_secs(5));
    assert!(status.is_some_and(|status| status.success()), "{status:?}");
    let deadline = Instant::now() + Duration::from_secs(5);
    while test_kill_process(gh).is_ok() {
        assert!(Instant::now() < deadline, "`gh` outlived `up`");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Output that no one reads any more, such as a closed pipe, does not panic `up`, which
/// fails here at the token lookup as usual.
#[test]
fn closed_output_does_not_panic() {
    let setup = Setup::new();
    setup.command("gh", "exit 1");
    let (stdout_reader, stdout) = std::io::pipe().unwrap();
    let (stderr_reader, stderr) = std::io::pipe().unwrap();
    drop((stdout_reader, stderr_reader));

    let mut up = setup.up(stdout.into(), stderr.into());

    let status = exit_status(&mut up, Duration::from_secs(10));
    assert_eq!(status.and_then(|status| status.code()), Some(1));
}
