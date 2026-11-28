//! `gh-runner up` as a service manager runs it, with signals sent to its process.

#![cfg(unix)]

use rustix::process::{Pid, Signal, kill_process, test_kill_process};
use std::os::unix::fs::PermissionsExt as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A SIGTERM while `gh auth token` hangs stops `up` before it starts, and takes `gh` with it.
#[test]
fn sigterm_during_the_token_lookup_kills_gh() {
    let directory = tempfile::tempdir().unwrap();
    let bin = directory.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let gh = bin.join("gh");
    let pid_file = directory.path().join("gh.pid");
    std::fs::write(
        &gh,
        format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
            pid_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let config = directory.path().join("gh-runner.toml");
    std::fs::write(
        &config,
        "[[runners]]\nrepositories = [\"o/*\"]\nprovider = \"incus\"\nimage = \"i\"\n\
         cpus = 2\nmemory = \"2GiB\"\n",
    )
    .unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());

    let mut up = Command::new(env!("CARGO_BIN_EXE_gh-runner"))
        .args(["up", "--config"])
        .arg(&config)
        .env("PATH", path)
        .env("XDG_STATE_HOME", directory.path().join("state"))
        .env_remove("GH_TOKEN")
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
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

    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = up.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            up.kill().ok();
            panic!("`up` did not stop");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "{status:?}");
    while test_kill_process(gh).is_ok() {
        assert!(Instant::now() < deadline, "`gh` outlived `up`");
        std::thread::sleep(Duration::from_millis(20));
    }
}
