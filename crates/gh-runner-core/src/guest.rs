//! The scripts that run in a guest: start the runner, check whether it started a job, and
//! read which.
//!
//! They run in the guest user's home directory, where the runner package was copied, and
//! the runner lives in `actions-runner/` there.
//! The runner's job-started hook writes the job's id in its workflow, `GITHUB_JOB`, to
//! `actions-runner/job-started`, which tells gh-runner that the runner took a job, and which.

use crate::provider::GuestOs;
use indoc::formatdoc;

/// What [`job_started_script`] prints once the runner has started a job.
pub(crate) const JOB_STARTED: &str = "started";

/// The longest job id gh-runner takes from the guest; [`job_id_script`] prints one more
/// byte, so a longer id shows as too long rather than cut.
pub(crate) const MAX_JOB_LEN: usize = 100;

/// A value that cannot be embedded in a guest script safely.
#[derive(Debug, thiserror::Error)]
pub(crate) enum GuestError {
    #[error("the runner package name {0:?} is not a plain file name")]
    PackageName(String),
    #[error("the just-in-time runner configuration is not base64")]
    JitConfig,
}

/// Returns the script that unpacks `package` (a file in the home directory), installs the
/// job-started hook and runs the runner with `jit_config` until its job ends.
///
/// The runner runs through the upstream wrapper (`run.sh` or `run.cmd`), which restarts it
/// after a self-update.
/// On macOS it runs in the guest user's login shell, as macOS sets `PATH` and the variables of
/// the image's tools, such as Homebrew's, only in the profiles a login shell reads.
pub(crate) fn start_script(
    os: GuestOs,
    package: &str,
    jit_config: &str,
) -> Result<String, GuestError> {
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

    // The login shell gets the runner's directory, which its profile may leave, and the
    // config as arguments, which keeps them out of a second level of quotes.
    let run = if matches!(os, GuestOs::MacOs) {
        format!(
            r#"exec "$SHELL" -l -c 'cd "$1" && exec ./run.sh --jitconfig "$2"' "$SHELL" "$PWD" '{jit_config}'"#
        )
    } else {
        format!("exec ./run.sh --jitconfig '{jit_config}'")
    };
    Ok(match os {
        GuestOs::Linux | GuestOs::MacOs => formatdoc! {r#"
            set -e
            mkdir -p actions-runner
            tar -xzf '{package}' -C actions-runner
            rm '{package}'
            cd actions-runner
            printf '#!/bin/sh\nprintf %%s "$GITHUB_JOB" > "%s/job-started"\n' "$PWD" > job-started.sh
            chmod +x job-started.sh
            export ACTIONS_RUNNER_HOOK_JOB_STARTED="$PWD/job-started.sh"
            {run}
        "#},
        // PowerShell reading commands from standard input runs each complete statement as
        // it arrives, so the script is one script block, ended by a blank line, to stop at
        // the first error.
        GuestOs::Windows => formatdoc! {r#"
            & {{
            $ErrorActionPreference = 'Stop'
            $ProgressPreference = 'SilentlyContinue'
            New-Item -ItemType Directory -Force -Path actions-runner | Out-Null
            Expand-Archive -Path '{package}' -DestinationPath actions-runner
            Remove-Item '{package}'
            Set-Location actions-runner
            $marker = Join-Path $PWD 'job-started'
            Set-Content -Path job-started.ps1 -Value "[IO.File]::WriteAllText('$marker', [string]`$env:GITHUB_JOB)"
            $env:ACTIONS_RUNNER_HOOK_JOB_STARTED = Join-Path $PWD 'job-started.ps1'
            & .\run.cmd --jitconfig '{jit_config}'
            exit $LASTEXITCODE
            }}

        "#},
    })
}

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
    use super::{GuestError, start_script};
    use crate::provider::GuestOs;
    use googletest::prelude::*;

    #[test]
    fn start_script_runs_the_wrapper_with_the_config() {
        let script = start_script(
            GuestOs::Linux,
            "actions-runner-linux-x64-2.330.0.tar.gz",
            "abc+/=",
        )
        .unwrap();
        assert_that!(
            script,
            contains_substring("tar -xzf 'actions-runner-linux-x64-2.330.0.tar.gz'")
        );
        assert_that!(
            script,
            contains_substring("exec ./run.sh --jitconfig 'abc+/='")
        );

        let script = start_script(
            GuestOs::Windows,
            "actions-runner-win-x64-2.330.0.zip",
            "abc",
        )
        .unwrap();
        assert_that!(script, contains_substring("& .\\run.cmd --jitconfig 'abc'"));
        assert_that!(script, ends_with("}\n\n"));
    }

    /// Values that could break out of the script's quotes are refused.
    #[test]
    fn start_script_refuses_unsafe_values() {
        assert_that!(
            start_script(GuestOs::Linux, "x'; rm -rf ~; '", "abc"),
            err(matches_pattern!(GuestError::PackageName(_)))
        );
        assert_that!(
            start_script(GuestOs::Linux, "../x.tar.gz", "abc"),
            err(matches_pattern!(GuestError::PackageName(_)))
        );
        assert_that!(
            start_script(GuestOs::MacOs, "x.tar.gz", "abc'"),
            err(matches_pattern!(GuestError::JitConfig))
        );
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
        let executable = |path: &std::path::Path, contents: &str| {
            std::fs::write(path, contents).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        // A package whose wrapper records its arguments.
        let package = directory.path().join("package");
        std::fs::create_dir(&package).unwrap();
        executable(
            &package.join("run.sh"),
            "#!/bin/sh\nprintf '%s' \"$*\" > ran\n",
        );
        let status = std::process::Command::new("tar")
            .args(["-czf", "runner.tar.gz", "-C", "package", "run.sh"])
            .current_dir(directory.path())
            .status()
            .unwrap();
        assert!(status.success());
        // A shell that records its first option, leaves the directory as a profile may, and
        // runs the rest with `sh`.
        let shell = directory.path().join("login-shell");
        executable(
            &shell,
            "#!/bin/sh\nprintf '%s' \"$1\" > login\nshift\ncd /\nexec /bin/sh \"$@\"\n",
        );

        let script = start_script(GuestOs::MacOs, "runner.tar.gz", "abc+/=").unwrap();
        run_sh(
            &format!("SHELL='{}'\n{script}", shell.display()),
            directory.path(),
        );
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
