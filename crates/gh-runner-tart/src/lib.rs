//! The tart provider of gh-runner.
//!
//! It runs every job in a fresh macOS VM cloned from the runner's base image with tart, and
//! deletes the VM when the job ends.
//! Apple's virtualization framework runs at most two macOS VMs per host, so the provider runs
//! at most two at a time.
//! A VM's location is tart's home, as an absolute path, and the shape of its name alone marks
//! it as this gh-runner installation's: tart keeps no other mark on a VM.

use gh_runner_core::Reporter;
use gh_runner_core::provider::{
    Arch, BoxFuture, Claim, GuestOs, LaunchError, Location, Owner, Provider, ProviderError, Vm,
    VmSpec,
};
use parking_lot::Mutex;
use serde::Deserialize;
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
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
    /// No home is configured, and the user's home directory is unknown.
    #[error("cannot find the home directory for tart's default home ~/.tart")]
    NoHome,
    /// The home could not be made an absolute path.
    #[error("failed to resolve tart's home {}", home.display())]
    Home {
        /// The home.
        home: PathBuf,
        /// The error.
        #[source]
        source: std::io::Error,
    },
    /// The home has no directory of VMs, as when the disk it is on is not mounted.
    #[error("{} has no `vms` directory; is the disk it is on mounted?", home.display())]
    NoVms {
        /// The home.
        home: PathBuf,
    },
    /// `tart list` printed JSON of an unexpected shape.
    #[error("unexpected output from `tart list`")]
    Json(#[source] serde_json::Error),
    /// A VM to delete does not have this installation's name shape.
    #[error("VM {name} is not this gh-runner installation's; not deleting it")]
    NotOwned {
        /// The VM's name.
        name: String,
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
    /// Resolves the home to an absolute path: `configured`, or tart's default `~/.tart`.
    fn locate<'a>(
        &'a self,
        configured: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Location, ProviderError>> {
        Box::pin(async move {
            let home = match configured {
                Some(home) => PathBuf::from(home),
                None => std::env::home_dir().ok_or(TartError::NoHome)?.join(".tart"),
            };
            let home =
                std::path::absolute(&home).map_err(|source| TartError::Home { home, source })?;
            Ok(Location::new(home.to_string_lossy().into_owned()))
        })
    }

    /// Clones, sizes and runs the VM, and refuses with [`LaunchError::NoCapacity`] while it
    /// already runs two VMs or when macOS refuses another VM, such as one tart runs for
    /// someone else.
    fn launch<'a>(&'a self, vm: &'a VmSpec) -> BoxFuture<'a, Result<Vm, LaunchError>> {
        Box::pin(async move {
            let permit = Arc::clone(&self.permits)
                .try_acquire_owned()
                .map_err(|_| LaunchError::NoCapacity)?;
            self.launch_with(vm, permit).await
        })
    }

    /// Lists the local VMs in the home whose names have the owner's shape, after checking that
    /// the home holds a directory of VMs, so an unmounted disk does not look empty.
    fn inventory<'a>(
        &'a self,
        location: &'a Location,
        owner: &'a Owner,
    ) -> BoxFuture<'a, Result<Vec<String>, ProviderError>> {
        Box::pin(async move {
            let home = location.as_str();
            let vms = Path::new(home).join("vms");
            if !vms.is_dir() {
                return Err(TartError::NoVms { home: home.into() }.into());
            }
            let listed = tart(home, &["list", "--format", "json"]).await?;
            Ok(owned(&listed, owner)?)
        })
    }

    /// Stops and deletes the VM, and frees its slot only once it is deleted.
    fn destroy<'a>(
        &'a self,
        name: &'a str,
        location: &'a Location,
        claim: Claim<'a>,
    ) -> BoxFuture<'a, Result<(), ProviderError>> {
        Box::pin(async move {
            if let Claim::Owner(owner) = claim
                && !owner.owns(name)
            {
                return Err(TartError::NotOwned {
                    name: name.to_owned(),
                }
                .into());
            }
            let location = location.as_str();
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
            match tart(location, &["delete", name]).await {
                Ok(_) => {}
                Err(err) if is_missing(&err) => {}
                Err(err) => return Err(err.into()),
            }
            self.vms.lock().remove(name);
            Ok(())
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
        let home = vm.location.as_str();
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
                    LaunchError::NoCapacity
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

/// A VM as `tart list --format json` describes it.
#[derive(Debug, Deserialize)]
struct Listed {
    /// `local` for a VM in the home's `vms` directory, `OCI` for a pulled image.
    #[serde(rename = "Source")]
    source: String,
    #[serde(rename = "Name")]
    name: String,
}

/// Returns the local VMs in `listed`, the output of `tart list --format json`, whose names
/// have `owner`'s shape.
fn owned(listed: &str, owner: &Owner) -> Result<Vec<String>, TartError> {
    let listed: Vec<Listed> = serde_json::from_str(listed).map_err(TartError::Json)?;
    Ok(listed
        .into_iter()
        .filter(|vm| vm.source == "local" && owner.owns(&vm.name))
        .map(|vm| vm.name)
        .collect())
}

/// Returns whether tart refused because the VM does not exist.
fn is_missing(err: &TartError) -> bool {
    matches!(err, TartError::Failed { stderr, .. } if stderr.contains("does not exist"))
}

/// Returns whether tart refused to stop a VM that does not run.
fn is_stopped(err: &TartError) -> bool {
    matches!(err, TartError::Failed { stderr, .. } if stderr.contains("is not running"))
}

/// Returns a `tart` command that keeps its VMs in `home`.
///
/// It runs in a process group of its own: a terminal's Ctrl-C reaches its whole foreground
/// process group, and gh-runner stops its VMs itself, after a launch has settled.
fn command(home: &str) -> Command {
    let mut command = Command::new("tart");
    command.stdin(Stdio::null()).env("TART_HOME", home);
    #[cfg(unix)]
    command.process_group(0);
    command
}

/// Runs `tart` with `args` and returns its standard output.
async fn tart(home: &str, args: &[&str]) -> Result<String, TartError> {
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

#[cfg(test)]
mod tests {
    use super::owned;
    use gh_runner_core::provider::Owner;

    /// Only the local VMs with the owner's name shape are the owner's: not a pulled image, a
    /// user's VM with a similar name, the base image or its build VM, nor another owner's VM.
    #[test]
    fn only_the_owners_local_vms_are_listed() {
        let owner = Owner::parse("abc123").unwrap();
        let listed = r#"[
            {"Source": "local", "Name": "gh-runner-mac-macos-sequoia-4c-8g-abc123x9y8z7", "Running": false},
            {"Source": "OCI", "Name": "gh-runner-mac-macos-sequoia-4c-8g-abc123aaaaaa", "Running": false},
            {"Source": "local", "Name": "gh-runner-mac-macos-sequoia-4c-8g-mine", "Running": true},
            {"Source": "local", "Name": "gh-runner-macos-sequoia", "Running": false},
            {"Source": "local", "Name": "gh-runner-build-macos-sequoia", "Running": false},
            {"Source": "local", "Name": "gh-runner-mac-macos-sequoia-4c-8g-zzz999x9y8z7", "Running": false}
        ]"#;
        assert_eq!(
            owned(listed, &owner).unwrap(),
            ["gh-runner-mac-macos-sequoia-4c-8g-abc123x9y8z7"]
        );
    }
}
