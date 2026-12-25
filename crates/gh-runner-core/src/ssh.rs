//! SSH into guests through the system's `ssh` and `scp`, with gh-runner's own key.

use crate::guest::RunnerStart;
use crate::provider::{GuestOs, Vm};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::process::{Child, ChildStdin, Command};
use tokio::task::JoinSet;

/// The file that makes `ssh` forget host keys: guests are new on every launch, so their
/// keys are neither checked nor kept.
const NULL_DEVICE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// How long a login probe or a short guest script may take; a guest whose SSH server
/// accepts the connection but whose shell hangs would otherwise stall the runner.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// How much of each of a program's outputs gh-runner keeps, as a guest decides what its
/// scripts and its runner print.
const OUTPUT_LIMIT: u64 = 64 * 1024;

/// An `ssh`, `scp` or `ssh-keygen` call that failed.
#[derive(Debug, thiserror::Error)]
pub enum SshError {
    /// The program could not be started or its input not written.
    #[error("failed to run {program}")]
    Spawn {
        /// The program.
        program: &'static str,
        /// The error.
        #[source]
        source: std::io::Error,
    },
    /// The program did not finish in time and was stopped.
    #[error("{program} did not finish within {} seconds", PROBE_TIMEOUT.as_secs())]
    TimedOut {
        /// The program.
        program: &'static str,
    },
    /// The program exited with an error.
    #[error("{program} exited with {status}: {stderr}")]
    Failed {
        /// The program.
        program: &'static str,
        /// Its exit status.
        status: ExitStatus,
        /// What it printed to standard error.
        stderr: String,
    },
}

/// A runner's SSH session.
#[derive(Debug)]
pub(crate) struct RunnerSession {
    /// The `ssh` process, which ends when the runner does.
    pub(crate) child: Child,
    /// The tasks that copy the session's outputs to the runner's log.
    pub(crate) output: JoinSet<std::io::Result<()>>,
    /// How gh-runner asks the runner to end its job, until it asked.
    pub(crate) end: Option<EndRequest>,
}

impl RunnerSession {
    /// Returns the session of the `ssh` process `child`, with the first [`OUTPUT_LIMIT`] bytes of
    /// each of its outputs going to `log`.
    fn new(mut child: Child, log: std::fs::File) -> std::io::Result<Self> {
        let log_copy = log.try_clone()?;
        let mut output = JoinSet::new();
        output.spawn(capped(child.stdout.take(), tokio::fs::File::from_std(log)));
        output.spawn(capped(
            child.stderr.take(),
            tokio::fs::File::from_std(log_copy),
        ));
        Ok(Self {
            child,
            output,
            end: None,
        })
    }

    /// Waits until the runner ended and its output is in the log.
    pub(crate) async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        let status = self.child.wait().await?;
        // A log that could not be written, as on a full disk, stays short.
        while self.output.join_next().await.is_some() {}
        Ok(status)
    }
}

/// How gh-runner asks a runner to end its job.
#[derive(Debug)]
pub(crate) enum EndRequest {
    /// Closing the session's input, which the guest waits for.
    CloseInput(ChildStdin),
    /// Running this script in the guest, in a session of its own.
    Script(&'static str),
}

/// Runs `ssh` and `scp` against guests with gh-runner's key.
#[derive(Debug)]
pub(crate) struct Ssh {
    /// The private key; its public half is the same path with the extension `.pub`.
    pub(crate) key: PathBuf,
}

/// Returns gh-runner's SSH private key in `data_directory`, generating the key pair on first
/// use.
///
/// Base images authorize its public key, the same path with the extension `.pub`.
/// `gh-runner up` and `gh-runner image build` share the pair: a lock file keeps two of them
/// from generating it at once, and both halves are renamed into place only once complete.
/// A public key that is missing next to its private key is derived from it again.
///
/// # Errors
///
/// Returns [`SshError`] when the lock or the key files cannot be written, or `ssh-keygen`
/// cannot be run or fails.
pub fn ssh_key(data_directory: &Path) -> Result<PathBuf, SshError> {
    let key = data_directory.join("id_ed25519");
    let public = key.with_extension("pub");
    let io_error = |source| SshError::Spawn {
        program: "ssh-keygen",
        source,
    };
    let lock = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(key.with_extension("lock"))
        .map_err(io_error)?;
    lock.lock().map_err(io_error)?;

    if key.exists() && public.exists() {
        return Ok(key);
    }
    if key.exists() {
        // The public half went missing: derive it from the private key.
        let derived = keygen(&["-y".as_ref(), "-f".as_ref(), key.as_os_str()])?;
        let partial = public.with_extension("pub.partial");
        std::fs::write(&partial, derived).map_err(io_error)?;
        std::fs::rename(&partial, &public).map_err(io_error)?;
        return Ok(key);
    }
    let partial = key.with_extension("partial");
    for stale in [&partial, &partial.with_extension("partial.pub")] {
        if stale.exists() {
            std::fs::remove_file(stale).map_err(io_error)?;
        }
    }
    keygen(&[
        "-q".as_ref(),
        "-t".as_ref(),
        "ed25519".as_ref(),
        "-N".as_ref(),
        "".as_ref(),
        "-C".as_ref(),
        "gh-runner".as_ref(),
        "-f".as_ref(),
        partial.as_os_str(),
    ])?;
    // The public half goes first, so a crash in between leaves no private key without it
    // that a later start would take for a complete pair.
    std::fs::rename(partial.with_extension("partial.pub"), &public).map_err(io_error)?;
    std::fs::rename(&partial, &key).map_err(io_error)?;
    Ok(key)
}

/// Runs `ssh-keygen` with `args` and returns its standard output.
fn keygen(args: &[&std::ffi::OsStr]) -> Result<Vec<u8>, SshError> {
    let output = std::process::Command::new("ssh-keygen")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|source| SshError::Spawn {
            program: "ssh-keygen",
            source,
        })?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(SshError::Failed {
            program: "ssh-keygen",
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}

/// Returns the guest user that base images authorize gh-runner's key for.
///
/// Each is the user the image's own provisioning sets up: GitHub's `runner` with passwordless
/// sudo on Linux, the built-in `Administrator` on Windows, and the `admin` of Cirrus Labs'
/// images on macOS.
fn user(os: GuestOs) -> &'static str {
    match os {
        GuestOs::Linux => "runner",
        GuestOs::Windows => "Administrator",
        GuestOs::MacOs => "admin",
    }
}

impl Ssh {
    /// Uses the key pair in `data_directory`, generating it on first use.
    pub(crate) fn prepare(data_directory: &Path) -> Result<Self, SshError> {
        Ok(Self {
            key: ssh_key(data_directory)?,
        })
    }

    /// Returns the public key the images authorize.
    pub(crate) fn public_key_path(&self) -> PathBuf {
        self.key.with_extension("pub")
    }

    /// Returns whether the guest accepts an SSH login within [`PROBE_TIMEOUT`].
    pub(crate) async fn is_reachable(&self, vm: &Vm) -> bool {
        let mut command = self.ssh(vm, "exit");
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        matches!(
            tokio::time::timeout(PROBE_TIMEOUT, command.status()).await,
            Ok(Ok(status)) if status.success()
        )
    }

    /// Copies the local file `local` into the guest user's home directory as `remote_name`.
    pub(crate) async fn copy(
        &self,
        vm: &Vm,
        local: &Path,
        remote_name: &str,
    ) -> Result<(), SshError> {
        let host = match vm.address {
            IpAddr::V4(address) => address.to_string(),
            IpAddr::V6(address) => format!("[{address}]"),
        };
        let mut command = Command::new("scp");
        command
            .arg("-q")
            .args(self.options())
            .arg(local)
            .arg(format!("{}@{host}:{remote_name}", user(vm.os)));
        run(command, "scp", None).await.map(drop)
    }

    /// Runs the short `script` in the guest's shell and returns its standard output, stopping
    /// it after [`PROBE_TIMEOUT`].
    pub(crate) async fn run_script(&self, vm: &Vm, script: &str) -> Result<String, SshError> {
        tokio::time::timeout(
            PROBE_TIMEOUT,
            run(self.ssh(vm, shell(vm.os)), "ssh", Some(script)),
        )
        .await
        .unwrap_or(Err(SshError::TimedOut { program: "ssh" }))
    }

    /// Starts a runner in a session that lasts until the runner ends or the returned child is
    /// dropped, with the first [`OUTPUT_LIMIT`] bytes of each of the session's outputs going to
    /// `log`.
    ///
    /// The session's input carries secrets, such as the runner's config, so they never appear
    /// in a host process's arguments.
    /// When closing the input asks the runner to end its job, the input stays open in the
    /// returned session.
    pub(crate) async fn start_runner(
        &self,
        vm: &Vm,
        start: RunnerStart,
        log: std::fs::File,
    ) -> Result<RunnerSession, SshError> {
        let spawn_error = |source| SshError::Spawn {
            program: "ssh",
            source,
        };
        let mut command = self.ssh(vm, &start.command);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = command.spawn().map_err(spawn_error)?;
        let mut session = RunnerSession::new(child, log).map_err(spawn_error)?;
        let mut input = session.child.stdin.take();
        if let Some(stdin) = &mut input {
            stdin
                .write_all(start.input.as_bytes())
                .await
                .map_err(spawn_error)?;
        }
        session.end = match start.stop_script {
            Some(script) => Some(EndRequest::Script(script)),
            None => input.map(EndRequest::CloseInput),
        };
        Ok(session)
    }

    /// Returns an `ssh` command that runs `remote_command` in the guest.
    ///
    /// It runs in a process group of its own: a terminal's Ctrl-C reaches its whole foreground
    /// process group, and the session that runs a runner must outlive it, so the runner can
    /// end its job before gh-runner deletes the VM.
    fn ssh(&self, vm: &Vm, remote_command: &str) -> Command {
        let mut command = Command::new("ssh");
        command
            .arg("-T")
            .args(self.options())
            .arg(format!("{}@{}", user(vm.os), vm.address))
            .arg(remote_command)
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        command
    }

    /// Returns the options of `ssh` and `scp`, which ignore the user's SSH configuration:
    /// settings meant for trusted hosts, such as agent or port forwarding, must not reach
    /// a guest that runs untrusted jobs.
    fn options(&self) -> Vec<std::ffi::OsString> {
        let mut options: Vec<std::ffi::OsString> = vec![
            "-F".into(),
            "none".into(),
            "-i".into(),
            self.key.clone().into(),
        ];
        for option in [
            "IdentitiesOnly=yes".to_owned(),
            "IdentityAgent=none".to_owned(),
            "ForwardAgent=no".to_owned(),
            "ForwardX11=no".to_owned(),
            "ClearAllForwardings=yes".to_owned(),
            "BatchMode=yes".to_owned(),
            "StrictHostKeyChecking=no".to_owned(),
            format!("UserKnownHostsFile={NULL_DEVICE}"),
            "LogLevel=ERROR".to_owned(),
            "ConnectTimeout=10".to_owned(),
            // A guest that stops answering ends its session within a minute.
            "ServerAliveInterval=15".to_owned(),
            "ServerAliveCountMax=4".to_owned(),
        ] {
            options.push("-o".into());
            options.push(option.into());
        }
        options
    }
}

/// Returns the remote command that runs a script read from standard input.
pub(crate) fn shell(os: GuestOs) -> &'static str {
    match os {
        GuestOs::Linux | GuestOs::MacOs => "sh -s",
        GuestOs::Windows => "powershell -NoProfile -NonInteractive -Command -",
    }
}

/// Runs `command` to completion with `stdin` as its input and returns its standard output.
async fn run(
    mut command: Command,
    program: &'static str,
    stdin: Option<&str>,
) -> Result<String, SshError> {
    let spawn_error = |source| SshError::Spawn { program, source };
    command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(spawn_error)?;
    if let (Some(input), Some(mut child_stdin)) = (stdin, child.stdin.take()) {
        child_stdin
            .write_all(input.as_bytes())
            .await
            .map_err(spawn_error)?;
    }
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    tokio::try_join!(
        capped(child.stdout.take(), &mut stdout),
        capped(child.stderr.take(), &mut stderr)
    )
    .map_err(spawn_error)?;
    let status = child.wait().await.map_err(spawn_error)?;
    if status.success() {
        Ok(String::from_utf8_lossy(&stdout).into_owned())
    } else {
        Err(SshError::Failed {
            program,
            status,
            stderr: String::from_utf8_lossy(&stderr).trim().to_owned(),
        })
    }
}

/// Reads `output` to its end and writes the first [`OUTPUT_LIMIT`] bytes of it to `kept`.
///
/// The rest, or all of it once a write failed, is read and dropped, so the program never waits
/// for room in a full pipe.
async fn capped(
    output: Option<impl AsyncRead + Unpin>,
    mut kept: impl AsyncWrite + Unpin,
) -> std::io::Result<()> {
    let Some(mut output) = output else {
        return Ok(());
    };
    let written = tokio::io::copy(&mut (&mut output).take(OUTPUT_LIMIT), &mut kept).await;
    tokio::io::copy(&mut output, &mut tokio::io::sink()).await?;
    written.map(drop)
}

#[cfg(all(test, unix))]
mod tests {
    use super::{OUTPUT_LIMIT, RunnerSession};
    use std::process::Stdio;
    use tokio::process::Command;

    /// A runner that prints more than the limit still runs to its end, and then its log holds the
    /// start of what it printed.
    #[tokio::test]
    async fn a_log_holds_the_start_of_a_long_output() {
        let log = tempfile::NamedTempFile::new().unwrap();
        let child = Command::new("sh")
            .args(["-c", "echo first; head -c 1000000 /dev/zero"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();

        let mut session = RunnerSession::new(child, log.reopen().unwrap()).unwrap();

        assert!(session.wait().await.unwrap().success());
        let kept = std::fs::read(log.path()).unwrap();
        assert_eq!(u64::try_from(kept.len()).unwrap(), OUTPUT_LIMIT);
        assert!(kept.starts_with(b"first\n"));
    }
}
