//! The provider abstraction: what the core needs from the crate that creates and deletes VMs.

use crate::config::Size;
use std::error::Error;
use std::future::Future;
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::pin::Pin;

/// A boxed future, which keeps [`Provider`] usable as a trait object.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A provider's own error, which the core reports but never inspects.
pub type ProviderError = Box<dyn Error + Send + Sync>;

/// Creates and deletes the VMs that run jobs.
pub trait Provider: Send + Sync {
    /// Returns the [`VmSpec::location`] of a VM launched now, given the location the config names,
    /// if any.
    ///
    /// The core records it before the launch and passes it to [`Provider::destroy`], so it names
    /// everything the provider needs to find the VM again, also in a later run of `gh-runner up`.
    ///
    /// # Errors
    ///
    /// Returns the provider's error when it cannot tell, and nothing is launched then.
    fn location<'a>(
        &'a self,
        configured: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<String>, ProviderError>> {
        Box::pin(async move { Ok(configured.map(str::to_owned)) })
    }

    /// Creates the VM `vm` describes from its image, starts it, and returns once it runs and
    /// has an address.
    ///
    /// An implementation may leave a half-created VM behind on failure: the core calls
    /// [`Provider::destroy`] after a failed launch.
    /// The core cancels a launch only when `gh-runner up` stops and the launch outlasts the
    /// stop's drain budget.
    /// The VM's record then stays until [`Provider::destroy`] deletes the VM, or for a day if
    /// the VM never appears, as the cancelled call may still create it.
    /// A launch that returns, with either result, must leave no creation under way: a VM
    /// that appears later has no record.
    ///
    /// # Errors
    ///
    /// Returns [`LaunchError::NoCapacity`] when the provider cannot run another VM right now,
    /// whatever the budgets allow, and [`LaunchError::Other`] for every other failure.
    fn launch<'a>(&'a self, vm: &'a VmSpec) -> BoxFuture<'a, Result<Vm, LaunchError>>;

    /// Force-stops and deletes the VM named `name` in `location`, and says whether it existed.
    ///
    /// Destroying twice returns [`Destroyed::Deleted`], then [`Destroyed::Absent`].
    /// `location` is the [`VmSpec::location`] the VM was launched with.
    ///
    /// # Errors
    ///
    /// Returns the provider's error when the VM exists but could not be deleted, or when
    /// whether it exists is not known.
    fn destroy<'a>(
        &'a self,
        name: &'a str,
        location: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Destroyed, ProviderError>>;
}

/// What [`Provider::destroy`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Destroyed {
    /// The VM existed and is deleted now.
    Deleted,
    /// No VM of that name exists.
    Absent,
}

/// The VM to launch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmSpec {
    /// The VM's name, which is also its runner's name on GitHub.
    pub name: String,
    /// The local base image to create the VM from.
    pub image: String,
    /// The VM's CPUs.
    pub cpus: NonZeroU32,
    /// The VM's memory.
    pub memory: Size,
    /// The size of the root disk, or `None` for the image's own size.
    pub disk: Option<Size>,
    /// Where the provider keeps the VM, as [`Provider::location`] returned it: tart's home, or
    /// an incus remote, project and storage pool, or `None` for the provider's default.
    pub location: Option<String>,
}

/// A running VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vm {
    /// The address the host reaches the VM's SSH server at.
    pub address: IpAddr,
    /// The guest's operating system.
    pub os: GuestOs,
    /// The guest's CPU architecture.
    pub arch: Arch,
}

/// A guest operating system, which decides the runner package and how commands run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestOs {
    /// Linux, with a POSIX shell.
    Linux,
    /// macOS, with a POSIX shell.
    MacOs,
    /// Windows, with PowerShell.
    Windows,
}

/// A guest CPU architecture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arch {
    /// 64-bit x86.
    X64,
    /// 64-bit ARM.
    Arm64,
}

/// A launch that failed.
#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    /// The provider cannot run another VM right now; the core retries on a later poll.
    #[error("the provider has no capacity for another VM: {reason}")]
    NoCapacity {
        /// Why, as a clause such as "tart already runs two VMs".
        reason: String,
    },
    /// Any other failure.
    #[error(transparent)]
    Other(ProviderError),
}
