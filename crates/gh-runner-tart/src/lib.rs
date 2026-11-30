//! The tart provider of gh-runner.
//!
//! It runs every job in a fresh macOS VM cloned from the runner's base image with tart, and
//! deletes the VM when the job ends.
//! Apple's virtualization framework runs at most two macOS VMs per host, so the provider runs
//! at most two at a time.

use gh_runner_core::Reporter;
use gh_runner_core::provider::{
    Arch, BoxFuture, Destroyed, GuestOs, LaunchError, Provider, ProviderError, Vm, VmSpec,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::IpAddr;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::process::{Child, ChildStderr, Command};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The most macOS VMs one host runs at a time.
const MAX_VMS: usize = 2;

/// How long a started VM may take to get an address.
const ADDRESS_TIMEOUT: Duration = Duration::from_mins(10);

/// Creates and deletes tart VMs.
#[derive(Debug)]
pub struct Tart {
    /// One permit per VM this provider runs.
    permits: Arc<Semaphore>,
    /// The VMs this provider runs, by name.
    vms: Mutex<HashMap<String, RunningVm>>,
    /// Where tart's messages about running VMs go.
    reporter: Arc<Reporter>,
}

#[derive(Debug)]
struct RunningVm {
    /// The `tart run` process, which hosts the VM until it exits; `None` before the VM runs
    /// and once it is stopped.
    run: Option<Child>,
    #[expect(
        dead_code,
        reason = "held for its drop, which frees the VM's slot once the VM is deleted"
    )]
    permit: OwnedSemaphorePermit,
}

/// A tart call that failed.
#[derive(Debug, thiserror::Error)]
pub enum TartError {
    /// The `tart` program could not be started.
    #[error("failed to run tart; is it installed?")]
    Spawn(#[source] std::io::Error),
    /// A `tart` command failed.
    #[error("`tart {command}` failed: {stderr}")]
    Failed {
        /// The command's arguments.
        command: String,
        /// What tart printed to standard error.
        stderr: String,
    },
    /// `tart run` exited before the VM got an address.
    #[error("`tart run {name}` exited early: {stderr}")]
    RunExited {
        /// The VM's name.
        name: String,
        /// What `tart run` printed to standard error.
        stderr: String,
    },
    /// `tart ip` printed no address.
    #[error("`tart ip {name}` printed {output:?}, not an address")]
    Address {
        /// The VM's name.
        name: String,
        /// What `tart ip` printed.
        output: String,
    },
}

impl Tart {
    /// Returns a provider that runs no VM yet and reports what tart prints about its VMs to
    /// `reporter`.
    #[must_use]
    pub fn new(reporter: Arc<Reporter>) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(MAX_VMS)),
            vms: Mutex::new(HashMap::new()),
            reporter,
        }
    }
}

impl Provider for Tart {
    /// Clones, sizes and runs the VM, and refuses with [`LaunchError::NoCapacity`] while it
    /// already runs two VMs or when macOS refuses another VM, such as one tart runs for
    /// someone else.
    fn launch<'a>(&'a self, vm: &'a VmSpec) -> BoxFuture<'a, Result<Vm, LaunchError>> {
        Box::pin(async move {
            let permit = Arc::clone(&self.permits)
                .try_acquire_owned()
                .map_err(|_| LaunchError::NoCapacity {
                    reason: format!("tart already runs {MAX_VMS} VMs"),
                })?;
            self.launch_with(vm, permit).await
        })
    }

    /// Stops and deletes the VM, and frees its slot only once it is deleted.
    fn destroy<'a>(
        &'a self,
        name: &'a str,
        location: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Destroyed, ProviderError>> {
        Box::pin(async move {
            let run = self
                .vms
                .lock()
                .get_mut(name)
                .and_then(|running| running.run.take());
            if let Some(mut run) = run {
                if let Err(err) = run.kill().await {
                    self.reporter
                        .vm_eprint(name, format!("failed to stop `tart run`: {err}"));
                }
            } else if let Err(err) = tart(location, &["stop", name]).await {
                // A VM left by an earlier run may still run in a `tart run` that outlived it.
                if !is_missing(&err) && !is_stopped(&err) {
                    self.reporter.vm_eprint(name, err.to_string());
                }
            }
            let destroyed = match tart(location, &["delete", name]).await {
                Ok(_) => Destroyed::Deleted,
                Err(err) if is_missing(&err) => Destroyed::Absent,
                Err(err) => return Err(err.into()),
            };
            self.vms.lock().remove(name);
            Ok(destroyed)
        })
    }
}

impl Tart {
    async fn launch_with(
        &self,
        vm: &VmSpec,
        permit: OwnedSemaphorePermit,
    ) -> Result<Vm, LaunchError> {
        let other = |err: TartError| LaunchError::Other(Box::new(err));
        let name = vm.name.as_str();
        let home = vm.location.as_deref();
        // The VM holds a slot until it is deleted, even when the launch fails from here on;
        // `tart clone` can create the VM and still fail.
        self.vms
            .lock()
            .insert(name.to_owned(), RunningVm { run: None, permit });
        tart(home, &["clone", &vm.image, name])
            .await
            .map_err(other)?;
        let cpus = vm.cpus.to_string();
        let memory = vm.memory.whole_mib().to_string();
        tart(home, &["set", name, "--cpu", &cpus, "--memory", &memory])
            .await
            .map_err(other)?;

        // Dropping the child on an early return kills the VM.
        let mut run = command(home);
        run.args(["run", "--no-graphics", name])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut run = run.spawn().map_err(|err| other(TartError::Spawn(err)))?;
        let launched = Arc::new(AtomicBool::new(false));
        let startup_output = tokio::spawn(forward_stderr(
            run.stderr.take(),
            name.to_owned(),
            Arc::clone(&launched),
            Arc::clone(&self.reporter),
        ));

        let wait_seconds = ADDRESS_TIMEOUT.as_secs().to_string();
        let ip = ["ip", "--wait", &wait_seconds, name];
        // An exit wins over an address that arrives at the same time.
        let address = tokio::select! {
            biased;
            _ = run.wait() => None,
            output = tart(home, &ip) => Some(output),
        };
        let address = match address {
            Some(output) if !matches!(run.try_wait(), Ok(Some(_))) => output.map_err(other)?,
            _ => {
                let stderr = startup_output.await.unwrap_or_default();
                // macOS refuses another VM while its limit runs elsewhere, too.
                return Err(if stderr.contains("exceeds the system limit") {
                    LaunchError::NoCapacity {
                        reason: "macOS runs as many VMs as it allows".to_owned(),
                    }
                } else {
                    other(TartError::RunExited {
                        name: name.to_owned(),
                        stderr: stderr.trim().to_owned(),
                    })
                });
            }
        };
        let address: IpAddr = address.trim().parse().map_err(|_| {
            other(TartError::Address {
                name: name.to_owned(),
                output: address.trim().to_owned(),
            })
        })?;

        launched.store(true, Ordering::Relaxed);
        if let Some(running) = self.vms.lock().get_mut(name) {
            running.run = Some(run);
        }
        Ok(Vm {
            address,
            os: GuestOs::MacOs,
            arch: Arch::Arm64,
        })
    }
}

/// Reads `tart run`'s standard error until it closes: lines from before the VM launched
/// are returned, to explain a failed launch, and later ones go to `reporter`.
async fn forward_stderr(
    stderr: Option<ChildStderr>,
    name: String,
    launched: Arc<AtomicBool>,
    reporter: Arc<Reporter>,
) -> String {
    let mut startup = String::new();
    let Some(stderr) = stderr else {
        return startup;
    };
    let mut lines = BufReader::new(stderr).lines();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) if launched.load(Ordering::Relaxed) => {
                reporter.vm_eprint(&name, format!("tart run: {line}"));
            }
            Ok(Some(line)) => {
                startup.push_str(&line);
                startup.push('\n');
            }
            Ok(None) => return startup,
            Err(err) => {
                reporter.vm_eprint(
                    &name,
                    format!("failed to read the output of `tart run`: {err}"),
                );
                return startup;
            }
        }
    }
}

/// Returns whether tart refused because the VM does not exist.
fn is_missing(err: &TartError) -> bool {
    matches!(err, TartError::Failed { stderr, .. } if stderr.contains("does not exist"))
}

/// Returns whether tart refused to stop a VM that does not run.
fn is_stopped(err: &TartError) -> bool {
    matches!(err, TartError::Failed { stderr, .. } if stderr.contains("is not running"))
}

/// Returns a `tart` command that keeps its VMs in `home`, or in tart's default home.
///
/// It runs in a process group of its own: a terminal's Ctrl-C reaches its whole foreground
/// process group, and gh-runner stops its VMs itself, after a launch has settled.
fn command(home: Option<&str>) -> Command {
    let mut command = Command::new("tart");
    command.stdin(Stdio::null());
    #[cfg(unix)]
    command.process_group(0);
    if let Some(home) = home {
        command.env("TART_HOME", home);
    }
    command
}

/// Runs `tart` with `args` and returns its standard output.
async fn tart(home: Option<&str>, args: &[&str]) -> Result<String, TartError> {
    let output = command(home)
        .args(args)
        .kill_on_drop(true)
        .output()
        .await
        .map_err(TartError::Spawn)?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(TartError::Failed {
            command: args.join(" "),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}
