//! The scripts that run in a guest: start the runner, and check whether it started a job.
//!
//! Both run in the guest user's home directory, where the runner package was copied, and
//! the runner lives in `actions-runner/` there.
//! The runner's job-started hook writes the job's id in its workflow, `GITHUB_JOB`, to
//! `actions-runner/job-started`, which tells gh-runner that the runner took a job, and which.

use crate::provider::GuestOs;
use indoc::formatdoc;

/// What [`job_started_script`] prints on its first line once the runner has started a job.
pub(crate) const JOB_STARTED: &str = "started";

/// The longest job id gh-runner takes from the guest; [`job_started_script`] prints one more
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
            exec ./run.sh --jitconfig '{jit_config}'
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

/// Returns the script that prints [`JOB_STARTED`] once the runner has started a job, and on
/// the next line the job's id, at most one byte longer than [`MAX_JOB_LEN`].
///
/// The job can rewrite the marker, so the script reads no more of it than that, and a marker
/// it cannot read still shows that a job started.
pub(crate) fn job_started_script(os: GuestOs) -> String {
    let bytes = MAX_JOB_LEN + 1;
    match os {
        GuestOs::Linux | GuestOs::MacOs => format!(
            "if [ -e actions-runner/job-started ]; then echo {JOB_STARTED}; \
             head -c {bytes} actions-runner/job-started 2>/dev/null || true; fi\n"
        ),
        // One line, which PowerShell runs as one statement.
        GuestOs::Windows => format!(
            "if (Test-Path actions-runner\\job-started) {{ '{JOB_STARTED}'; try {{ \
             $file = [IO.File]::OpenRead((Join-Path $PWD 'actions-runner\\job-started')); \
             $bytes = New-Object byte[] {bytes}; $count = $file.Read($bytes, 0, {bytes}); \
             $file.Close(); [Text.Encoding]::UTF8.GetString($bytes, 0, $count) }} catch {{}} }}\n"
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
}
