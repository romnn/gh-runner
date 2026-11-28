//! `gh-runner up` as a service manager runs it, with signals sent to its process and a fake
//! `gh` on its `PATH`.

#![cfg(unix)]

use rustix::process::{Pid, Signal, kill_process, test_kill_process};
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

// Clippy allows `unwrap` in tests only inside `#[test]` functions and `#[cfg(test)]` modules.
#[cfg(test)]
mod setup {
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
            std::fs::write(
                setup.path().join("gh-runner.toml"),
                "[[runners]]\nrepositories = [\"o/*\"]\nprovider = \"incus\"\nimage = \"i\"\n\
                 cpus = 2\nmemory = \"2GiB\"\n",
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
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        /// The data directory of `up`, as the platform's conventions place it under the home and
        /// state directories `up` gets.
        pub(crate) fn data_directory(&self) -> PathBuf {
            if cfg!(target_os = "macos") {
                self.path()
                    .join("home/Library/Application Support/gh-runner")
            } else {
                self.path().join("state/gh-runner")
            }
        }

        pub(crate) fn up(&self, stderr: Stdio) -> Child {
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
                .stdout(Stdio::null())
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
        &format!("echo $$ > '{}'\nexec sleep 30", pid_file.display()),
    );

    let mut up = setup.up(Stdio::inherit());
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

/// A second SIGTERM while `up` stops exits it with status 130 at once, even with its standard
/// error full, as it writes nothing first.
///
/// `up` takes its lock and binds its socket in this user's runtime directory before it gets
/// that far, so the test skips, saying so, while another `up` of this user answers there.
#[test]
fn a_second_sigterm_exits_at_once_with_stderr_full() {
    let temporary = if cfg!(target_os = "macos") {
        "/private/tmp"
    } else {
        "/tmp"
    };
    let euid = rustix::process::geteuid().as_raw();
    let socket = Path::new(temporary).join(format!("gh-runner-{euid}/ps.sock"));
    if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
        eprintln!("skipped: a `gh-runner up` of this user runs");
        return;
    }
    let setup = Setup::new();
    setup.command("gh", "echo a-token");
    let data_directory = setup.data_directory();
    std::fs::create_dir_all(&data_directory).unwrap();

    // A full standard error, and `up` held up by the lock of the SSH key it prepares
    let (reader, writer) = std::io::pipe().unwrap();
    let flags = rustix::fs::fcntl_getfl(&writer).unwrap();
    rustix::fs::fcntl_setfl(&writer, flags | rustix::fs::OFlags::NONBLOCK).unwrap();
    // Large writes first, then single bytes, so not even a short line fits
    while rustix::io::write(&writer, &[0; 4096]).is_ok() {}
    while rustix::io::write(&writer, &[0]).is_ok() {}
    rustix::fs::fcntl_setfl(&writer, flags).unwrap();
    let key_lock = std::fs::File::create(data_directory.join("id_ed25519.lock")).unwrap();
    key_lock.lock().unwrap();
    let mut up = setup.up(Stdio::from(writer));
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::os::unix::net::UnixStream::connect(&socket).is_err() {
        assert!(Instant::now() < deadline, "`up` did not serve its socket");
        std::thread::sleep(Duration::from_millis(20));
    }

    kill_process(Pid::from_child(&up), Signal::TERM).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    kill_process(Pid::from_child(&up), Signal::TERM).unwrap();
    let status = exit_status(&mut up, Duration::from_secs(3));

    // The forced exit leaves its socket, which the next `up` would replace.
    std::fs::remove_file(&socket).ok();
    drop((reader, key_lock));
    assert_eq!(status.and_then(|status| status.code()), Some(130));
}
