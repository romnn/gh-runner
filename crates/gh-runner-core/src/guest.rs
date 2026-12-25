//! The scripts that run in a guest: start the runner, check whether it started a job, and
//! read which.
//!
//! They run in the guest user's home directory, where the runner package was copied, and
//! the runner lives in `actions-runner/` there.
//! The runner's job-started hook writes the job's id in its workflow, `GITHUB_JOB`, to
//! `actions-runner/job-started`, which tells gh-runner that the runner took a job, and which.

use crate::provider::GuestOs;
use indoc::{formatdoc, indoc};

/// What [`job_started_script`] prints once the runner has started a job.
pub(crate) const JOB_STARTED: &str = "started";

/// The longest job id gh-runner takes from the guest; [`job_id_script`] prints one more
/// byte, so a longer id shows as too long rather than cut.
pub(crate) const MAX_JOB_LEN: usize = 100;

/// The folder where the runner checks out and builds a job's repositories, as its
/// registration names it: relative to the runner, or absolute.
///
/// On Windows it is `C:\a`, the counterpart of hosted runners' `D:\a`. Below
/// `actions-runner\_work` in the guest user's home, a path is 38 characters longer than on a
/// hosted runner, and MSBuild cannot create a file whose path exceeds 260 characters, which a
/// CMake sub-project of a Cargo build reaches.
pub(crate) fn work_folder(os: GuestOs) -> &'static str {
    match os {
        GuestOs::Windows => r"C:\a",
        GuestOs::Linux | GuestOs::MacOs => "_work",
    }
}

/// A value that cannot be embedded in a guest script safely.
#[derive(Debug, thiserror::Error)]
pub(crate) enum GuestError {
    #[error("the runner package name {0:?} is not a plain file name")]
    PackageName(String),
    #[error("the just-in-time runner configuration is not base64")]
    JitConfig,
}

/// How a runner starts in a guest: the command its SSH session runs, what gh-runner writes to
/// the session's standard input, and how gh-runner asks the runner to end its job.
#[derive(Debug)]
pub(crate) struct RunnerStart {
    /// The command the guest's SSH server runs.
    pub(crate) command: String,
    /// What gh-runner writes to the session's standard input first.
    pub(crate) input: String,
    /// The script whose run in the guest asks the runner to end its job, or `None` when
    /// closing the session's input does, which then stays open after `input`.
    pub(crate) stop_script: Option<&'static str>,
}

/// Returns how to start the runner in a guest: unpack `package` (a file in the home
/// directory), install the job-started hook, and run the runner with `jit_config` until its
/// job ends.
///
/// The runner runs through the upstream wrapper (`run.sh` or `run.cmd`), which restarts it
/// after a self-update.
/// On Linux and macOS, a supervisor in `bash` takes the config as the first line of its input
/// and asks the runner to end its job, through the wrapper, once the input ends; see
/// [`SUPERVISOR`].
/// On Windows, the guest's SSH server never passes the end of the input on, so the start
/// script reads the whole input and sends the runner Ctrl-C once [`WINDOWS_STOP_SCRIPT`]
/// has run.
/// On macOS the wrapper runs in the guest user's login shell, as macOS sets `PATH` and the
/// variables of the image's tools, such as Homebrew's, only in the profiles a login shell
/// reads.
///
/// With `sets_disk`, the VM's disk can be larger than its image's.
/// Linux and macOS guests grow their system partition by themselves, and on Windows the start
/// script does it.
pub(crate) fn runner_start(
    os: GuestOs,
    package: &str,
    jit_config: &str,
    sets_disk: bool,
) -> Result<RunnerStart, GuestError> {
    // Both values end up inside single quotes, so neither may contain a quote.
    let plain_file_name = !package.is_empty()
        && package.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_')
        });
    if !plain_file_name || package.starts_with('.') {
        return Err(GuestError::PackageName(package.to_owned()));
    }
    let base64 = !jit_config.is_empty()
        && jit_config.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '+' | '/' | '=')
        });
    if !base64 {
        return Err(GuestError::JitConfig);
    }
    let wrapper = match os {
        // The login shell gets the runner's directory, which its profile may leave, and the
        // config as arguments, which keeps them out of a second level of quotes.
        GuestOs::MacOs => {
            r#""$SHELL" -l -c "cd \"\$1\" && exec ./run.sh --jitconfig \"\$2\"" "$SHELL" "$PWD" "$jit_config""#
        }
        GuestOs::Linux => r#"./run.sh --jitconfig "$jit_config""#,
        // PowerShell reading commands from standard input runs each complete statement as
        // it arrives, so the script is one script block, ended by a blank line, to stop at
        // the first error.
        // The session starts with Ctrl-C turned off, which its processes inherit, so the
        // runner starts with it turned on, and this shell turns it off again: the Ctrl-C it
        // sends to its console then reaches only the runner and its wrapper.
        // Once the stop marker exists, it sends Ctrl-C every second, so that a listener the
        // wrapper starts again gets it too, and the listener takes a repeated one as the same
        // request. It looks for the marker before the start too, so a stop that comes while it
        // unpacks the runner is not lost.
        // Windows PowerShell keeps a process's exit code only once its handle was read.
        GuestOs::Windows => {
            // On a disk of the image's size, `diskpart` only says that no space is left.
            let grow_disk = if sets_disk {
                "'select volume C', 'extend' | diskpart\n"
            } else {
                ""
            };
            return Ok(RunnerStart {
                command: crate::ssh::shell(os).to_owned(),
                input: formatdoc! {r#"
                    & {{
                    $ErrorActionPreference = 'Stop'
                    $ProgressPreference = 'SilentlyContinue'
                    $stop = Join-Path $PWD 'stop-runner'
                    New-Item -ItemType Directory -Force -Path actions-runner | Out-Null
                    Expand-Archive -Path '{package}' -DestinationPath actions-runner
                    Remove-Item '{package}'
                    Set-Location actions-runner
                    {grow_disk}$marker = Join-Path $PWD 'job-started'
                    Set-Content -Path job-started.ps1 -Value "[IO.File]::WriteAllText('$marker', [string]`$env:GITHUB_JOB)"
                    $env:ACTIONS_RUNNER_HOOK_JOB_STARTED = Join-Path $PWD 'job-started.ps1'
                    {CONSOLE_API}
                    if (Test-Path $stop) {{ exit 0 }}
                    [void][GhRunner.Console]::SetConsoleCtrlHandler([IntPtr]::Zero, $false)
                    $runner = Start-Process cmd.exe -ArgumentList '/c', 'run.cmd', '--jitconfig', '{jit_config}' -NoNewWindow -PassThru
                    [void][GhRunner.Console]::SetConsoleCtrlHandler([IntPtr]::Zero, $true)
                    $null = $runner.Handle
                    while (-not $runner.WaitForExit(1000)) {{
                    if (Test-Path $stop) {{ [void][GhRunner.Console]::GenerateConsoleCtrlEvent(0, 0) }}
                    }}
                    exit $runner.ExitCode
                    }}

                "#},
                stop_script: Some(WINDOWS_STOP_SCRIPT),
            });
        }
    };
    let supervisor = SUPERVISOR.replace("WRAPPER", wrapper);
    Ok(RunnerStart {
        command: format!("bash -c '{supervisor}' gh-runner '{package}'"),
        input: format!("{jit_config}\n"),
        stop_script: None,
    })
}

/// The Windows console functions the start script calls, as the PowerShell type
/// `GhRunner.Console`.
const CONSOLE_API: &str = indoc! {r#"
    Add-Type -TypeDefinition @'
    using System;
    using System.Runtime.InteropServices;
    namespace GhRunner {
        public static class Console {
            [DllImport("kernel32.dll")] public static extern bool SetConsoleCtrlHandler(IntPtr handler, bool add);
            [DllImport("kernel32.dll")] public static extern bool GenerateConsoleCtrlEvent(uint ctrlEvent, uint processGroupId);
        }
    }
    '@"#};

/// The script that asks a Windows guest's runner to end its job: it creates the stop marker
/// that the start script looks for.
const WINDOWS_STOP_SCRIPT: &str = "New-Item -ItemType File -Force -Path stop-runner | Out-Null\n";

/// The `bash` script that runs a runner on Linux and macOS guests, with the runner package's
/// file name as its argument and `WRAPPER` replaced by the command that runs the wrapper.
///
/// It reads the just-in-time config from the first line of its input, so the config never
/// appears in a host process's arguments.
/// Once the input ends, which gh-runner causes by closing it at a stop, it sends the wrapper a
/// TERM, which the wrapper, with `RUNNER_MANUALLY_TRAP_SIG` set, forwards to the runner as an
/// interrupt; the runner then ends its job and reports it ended.
/// It exits with the wrapper's status.
///
/// It travels inside single quotes, so it contains none.
/// It stops at the first error only while it sets up: the reader's `read` fails at the end of
/// input, which must still send the TERM.
/// Job control (`set -m`) keeps its background jobs from starting with SIGINT ignored, which
/// `bash` would otherwise do and the wrapper then could not forward.
const SUPERVISOR: &str = indoc! {r##"
    set -e
    IFS= read -r jit_config
    mkdir -p actions-runner
    tar -xzf "$1" -C actions-runner
    rm "$1"
    cd actions-runner
    printf "#!/bin/sh\nprintf %%s \"\$GITHUB_JOB\" > \"%s/job-started\"\n" "$PWD" > job-started.sh
    chmod +x job-started.sh
    export ACTIONS_RUNNER_HOOK_JOB_STARTED="$PWD/job-started.sh"
    export RUNNER_MANUALLY_TRAP_SIG=1
    set +e -m
    WRAPPER < /dev/null &
    runner=$!
    { read -r _; kill -TERM "$runner"; } &
    reader=$!
    wait "$runner"
    status=$?
    kill "$reader" 2> /dev/null
    exit "$status"
"##};

/// Returns the script that prints [`JOB_STARTED`] once the runner has started a job.
///
/// It only checks that the marker exists, which a job cannot keep it from answering;
/// [`job_id_script`] reads the marker.
pub(crate) fn job_started_script(os: GuestOs) -> String {
    match os {
        GuestOs::Linux | GuestOs::MacOs => {
            format!("if [ -e actions-runner/job-started ]; then echo {JOB_STARTED}; fi\n")
        }
        GuestOs::Windows => {
            format!("if (Test-Path actions-runner\\job-started) {{ '{JOB_STARTED}' }}\n")
        }
    }
}

/// Returns the script that prints the job's id from the marker, at most one byte longer than
/// [`MAX_JOB_LEN`].
///
/// The job can replace the marker, so the script reads it only as a regular file, which a
/// read never blocks on, as it could on a FIFO, and reads no more of it than that.
pub(crate) fn job_id_script(os: GuestOs) -> String {
    let bytes = MAX_JOB_LEN + 1;
    match os {
        GuestOs::Linux | GuestOs::MacOs => format!(
            "if [ -f actions-runner/job-started ]; then head -c {bytes} actions-runner/job-started; fi\n"
        ),
        // One line, which PowerShell runs as one statement.
        GuestOs::Windows => format!(
            "if (Test-Path -PathType Leaf actions-runner\\job-started) {{ \
             $file = [IO.File]::OpenRead((Join-Path $PWD 'actions-runner\\job-started')); \
             $bytes = New-Object byte[] {bytes}; $count = $file.Read($bytes, 0, {bytes}); \
             $file.Close(); [Text.Encoding]::UTF8.GetString($bytes, 0, $count) }}\n"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{GuestError, SUPERVISOR, WINDOWS_STOP_SCRIPT, runner_start};
    use crate::provider::GuestOs;
    use googletest::prelude::*;

    #[test]
    fn runner_start_runs_the_wrapper_with_the_config() {
        // Linux and macOS: the supervisor, with the config on its input, which stays open
        let start = runner_start(
            GuestOs::Linux,
            "actions-runner-linux-x64-2.330.0.tar.gz",
            "abc+/=",
            false,
        )
        .unwrap();
        assert_that!(start.command, starts_with("bash -c '"));
        assert_that!(
            start.command,
            ends_with("' gh-runner 'actions-runner-linux-x64-2.330.0.tar.gz'")
        );
        assert_that!(
            start.command,
            contains_substring(r#"./run.sh --jitconfig "$jit_config" < /dev/null &"#)
        );
        assert_that!(start.input, eq("abc+/=\n"));
        assert_that!(start.stop_script, none());

        // Windows: the whole script on the input, and a stop script that creates the marker
        // the start script looks for
        let windows_start = |sets_disk| {
            runner_start(
                GuestOs::Windows,
                "actions-runner-win-x64-2.330.0.zip",
                "abc",
                sets_disk,
            )
            .unwrap()
        };
        let start = windows_start(false);
        assert_that!(
            start.input,
            contains_substring("'/c', 'run.cmd', '--jitconfig', 'abc'")
        );
        assert_that!(start.input, contains_substring("\n'@\n"));
        assert_that!(start.input, ends_with("}\n\n"));
        assert_that!(start.stop_script, some(eq(WINDOWS_STOP_SCRIPT)));
        assert_that!(
            start.input,
            contains_substring("$stop = Join-Path $PWD 'stop-runner'")
        );
        assert_that!(
            WINDOWS_STOP_SCRIPT,
            contains_substring("-Path stop-runner ")
        );

        // A runner with a `disk` of its own also grows `C:`, and nothing else differs.
        let grow_disk = "'select volume C', 'extend' | diskpart\n";
        let larger = windows_start(true);
        assert_that!(larger.input, contains_substring(grow_disk));
        assert_eq!(larger.input.replace(grow_disk, ""), start.input);
    }

    /// The supervisor travels inside single quotes, so it may contain none.
    #[test]
    fn supervisor_contains_no_single_quote() {
        assert!(!SUPERVISOR.contains('\''));
    }

    /// Values that could break out of the script's quotes are refused.
    #[test]
    fn runner_start_refuses_unsafe_values() {
        assert_that!(
            runner_start(GuestOs::Linux, "x'; rm -rf ~; '", "abc", false),
            err(matches_pattern!(GuestError::PackageName(_)))
        );
        assert_that!(
            runner_start(GuestOs::Linux, "../x.tar.gz", "abc", false),
            err(matches_pattern!(GuestError::PackageName(_)))
        );
        assert_that!(
            runner_start(GuestOs::MacOs, "x.tar.gz", "abc'", false),
            err(matches_pattern!(GuestError::JitConfig))
        );
    }

    /// Starts the supervisor for `os` in `directory` with a runner package whose `run.sh` is
    /// `run_sh`, and writes the config to its input, which stays open.
    ///
    /// The supervisor finds the guest user's login shell in `login-shell` in `directory`.
    #[cfg(unix)]
    fn start_supervisor(
        directory: &std::path::Path,
        os: GuestOs,
        run_sh: &str,
    ) -> std::process::Child {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt as _;
        use std::process::{Command, Stdio};

        let package = directory.join("package");
        std::fs::create_dir(&package).unwrap();
        let wrapper = package.join("run.sh");
        std::fs::write(&wrapper, run_sh).unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let status = Command::new("tar")
            .args(["-czf", "runner.tar.gz", "-C", "package", "run.sh"])
            .current_dir(directory)
            .status()
            .unwrap();
        assert!(status.success());

        let start = runner_start(os, "runner.tar.gz", "abc+/=", false).unwrap();
        let mut child = Command::new("sh")
            .args(["-c", &start.command])
            .current_dir(directory)
            .env("SHELL", directory.join("login-shell"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(start.input.as_bytes())
            .unwrap();
        child
    }

    /// Waits for `child` to exit, failing the test when it does not within ten seconds.
    #[cfg(unix)]
    fn exit_status(child: &mut std::process::Child) -> std::process::ExitStatus {
        use std::time::{Duration, Instant};

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() > deadline {
                child.kill().unwrap();
                panic!("the supervisor did not exit");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A runner that ends by itself ends the supervisor with its status, although the input
    /// stays open.
    #[cfg(unix)]
    #[test]
    fn supervisor_exits_with_the_wrapper() {
        let directory = tempfile::tempdir().unwrap();
        let mut child = start_supervisor(
            directory.path(),
            GuestOs::Linux,
            indoc::indoc! {"
                #!/bin/sh
                exit 3
            "},
        );

        assert_that!(exit_status(&mut child).code(), some(eq(3)));
    }

    /// The end of the input reaches a job's process as the interrupt the upstream wrapper
    /// forwards to its runner's process group, so the runner ends its job.
    #[cfg(unix)]
    #[test]
    fn supervisor_stops_the_runner_at_the_end_of_input() {
        // The wrapper as upstream's `run.sh` runs with `RUNNER_MANUALLY_TRAP_SIG`: it forwards
        // a TERM as an interrupt to the process group of its runner, which here records that
        // it was interrupted.
        // The runner sleeps in short steps, as its shell runs the trap only between commands.
        let run_sh = indoc::indoc! {r#"
            #!/bin/bash
            set -m
            trap 'kill -INT -$PID' INT TERM
            sh -c 'trap "touch interrupted; exit 1" INT; touch started; while sleep 0.1; do :; done' &
            PID=$!
            wait $PID
            trap - INT TERM
            wait $PID
            exit $?
        "#};
        let directory = tempfile::tempdir().unwrap();
        let mut child = start_supervisor(directory.path(), GuestOs::Linux, run_sh);
        let runner = directory.path().join("actions-runner");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !runner.join("started").exists() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "the supervisor exited early"
            );
            if std::time::Instant::now() > deadline {
                child.kill().unwrap();
                panic!("the runner did not start");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        drop(child.stdin.take());

        assert_that!(exit_status(&mut child).code(), some(eq(1)));
        assert!(runner.join("interrupted").exists());
    }

    /// Runs `script` with `sh` in `directory` and returns what it prints, failing the test
    /// when it does not end within five seconds.
    #[cfg(unix)]
    fn run_sh(script: &str, directory: &std::path::Path) -> String {
        use std::io::Write as _;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let mut child = Command::new("sh")
            .arg("-s")
            .current_dir(directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                child.kill().unwrap();
                panic!("{script:?} blocked");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = child.wait_with_output().unwrap();
        String::from_utf8(output.stdout).unwrap()
    }

    /// On macOS the runner starts in the guest user's login shell, with the config intact,
    /// also when the shell's profile changes directory.
    #[cfg(unix)]
    #[test]
    fn the_macos_runner_starts_in_the_login_shell() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir().unwrap();
        // A shell that records its first option, leaves the directory as a profile may, and
        // runs the rest with `sh`.
        let shell = directory.path().join("login-shell");
        std::fs::write(
            &shell,
            indoc::indoc! {r#"
                #!/bin/sh
                printf '%s' "$1" > login
                shift
                cd /
                exec /bin/sh "$@"
            "#},
        )
        .unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A wrapper that records its arguments.
        let mut child = start_supervisor(
            directory.path(),
            GuestOs::MacOs,
            indoc::indoc! {r#"
                #!/bin/sh
                printf '%s' "$*" > ran
            "#},
        );

        assert_that!(exit_status(&mut child).code(), some(eq(0)));
        let runner = directory.path().join("actions-runner");
        assert_eq!(std::fs::read_to_string(runner.join("login")).unwrap(), "-l");
        assert_eq!(
            std::fs::read_to_string(runner.join("ran")).unwrap(),
            "--jitconfig abc+/="
        );
    }

    /// A marker the job turned into a FIFO still shows a started job, and its id is not read,
    /// which would block; a regular marker gives its id.
    #[cfg(unix)]
    #[test]
    fn the_marker_shows_a_started_job_even_when_it_cannot_be_read() {
        let directory = tempfile::tempdir().unwrap();
        let runner = directory.path().join("actions-runner");
        std::fs::create_dir(&runner).unwrap();
        let marker = runner.join("job-started");
        let status = std::process::Command::new("mkfifo")
            .arg(&marker)
            .status()
            .unwrap();
        assert!(status.success());

        let started = super::job_started_script(GuestOs::Linux);
        let id = super::job_id_script(GuestOs::Linux);
        assert_eq!(run_sh(&started, directory.path()), "started\n");
        assert_eq!(run_sh(&id, directory.path()), "");

        std::fs::remove_file(&marker).unwrap();
        std::fs::write(&marker, "build").unwrap();
        assert_eq!(run_sh(&id, directory.path()), "build");
    }
}
