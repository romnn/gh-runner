//! The provider abstraction: what the core needs from the crate that creates and deletes VMs.

use crate::config::{Label, Size};
use serde::{Deserialize, Serialize};
use std::error::Error;
use std::fmt;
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
    /// Resolves `configured`, the config's place for VMs or `None` for the provider's default,
    /// to the exact [`Location`] whose VMs one [`Provider::inventory`] lists.
    ///
    /// `gh-runner up` locates each provider once, at its start, and records the location before
    /// it launches a VM there; every later pass and start lists it for leftovers.
    ///
    /// # Errors
    ///
    /// Returns the provider's error when the place cannot be resolved.
    fn locate<'a>(
        &'a self,
        configured: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Location, ProviderError>>;

    /// Creates the VM `vm` describes from its image, starts it, and returns once it runs and
    /// has an address.
    ///
    /// The VM must carry its name in a way that [`Provider::inventory`] and
    /// [`Provider::destroy`] recognize as this installation's.
    /// An implementation may leave a half-created VM behind on failure: the core calls
    /// [`Provider::destroy`] after a failed launch.
    /// The core cancels a launch only when `gh-runner up` stops and the launch outlasts the
    /// stop's drain budget; the next listing of its location finds the VM.
    ///
    /// # Errors
    ///
    /// Returns [`LaunchError::NoCapacity`] when the provider cannot run another VM right now,
    /// whatever the budgets allow, and [`LaunchError::Other`] for every other failure.
    fn launch<'a>(&'a self, vm: &'a VmSpec) -> BoxFuture<'a, Result<Vm, LaunchError>>;

    /// Returns the names of the VMs in `location` that belong to `owner`, stopped ones
    /// included, and no other VM.
    ///
    /// # Errors
    ///
    /// Returns the provider's error when the location cannot be listed completely, such as an
    /// unreachable server or an unmounted disk; an empty list means there is no such VM.
    fn inventory<'a>(
        &'a self,
        location: &'a Location,
        owner: &'a Owner,
    ) -> BoxFuture<'a, Result<Vec<String>, ProviderError>>;

    /// Force-stops and deletes the VM named `name` in `location`, after checking right before
    /// that `claim` holds for it.
    ///
    /// A VM that does not exist counts as deleted, so destroying twice succeeds.
    ///
    /// # Errors
    ///
    /// Returns the provider's error when the VM exists but `claim` does not hold for it or it
    /// could not be deleted.
    fn destroy<'a>(
        &'a self,
        name: &'a str,
        location: &'a Location,
        claim: Claim<'a>,
    ) -> BoxFuture<'a, Result<(), ProviderError>>;
}

/// Where a provider keeps VMs, resolved to an exact place such as an incus remote and project,
/// or tart's home.
///
/// Only the provider that made it reads it; the core records it and shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Location(String);

impl Location {
    /// Returns `place` as a location; the provider decides its format.
    #[must_use]
    pub fn new(place: String) -> Self {
        Self(place)
    }

    /// Returns the location as the provider wrote it.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Location {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// How the core knows that a VM it asks to destroy is gh-runner's.
#[derive(Clone, Copy, Debug)]
pub enum Claim<'a> {
    /// The VM belongs to this installation: [`Owner::owns`] its name, and the provider's own
    /// mark, if it has one, says so.
    Owner(&'a Owner),
    /// A record of gh-runner 0.1, which named its VMs without an owner, names the VM.
    Record,
}

/// The identity of one gh-runner installation, which every VM name it creates carries.
///
/// It is distinct across the users and machines that share a provider, and stays the same
/// across restarts and changes of the host's name.
/// A VM name is `gh-runner-<host>-<label>-<owner><nonce>`, where the owner and the nonce are
/// [`Owner::LEN`] lowercase letters and digits each.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Owner(String);

impl Owner {
    /// The length of an owner id, and of the random nonce after it in a VM name.
    pub const LEN: usize = 6;

    /// Returns `id` as an owner when it is [`Owner::LEN`] lowercase letters and digits.
    #[must_use]
    pub fn parse(id: &str) -> Option<Self> {
        is_token(id).then(|| Self(id.to_owned()))
    }

    /// Returns a new random owner.
    pub(crate) fn generate() -> Self {
        Self(random_token())
    }

    /// Returns the owner id.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns whether `name` has the shape of this owner's VM names, as
    /// [`Owner::new_name`] creates them.
    #[must_use]
    pub fn owns(&self, name: &str) -> bool {
        let Some((description, suffix)) = name
            .strip_prefix(NAME_PREFIX)
            .and_then(|rest| rest.rsplit_once('-'))
        else {
            return false;
        };
        let Some(nonce) = suffix.strip_prefix(self.0.as_str()) else {
            return false;
        };
        !description.is_empty() && is_token(nonce)
    }

    /// Returns a new VM and runner name for a runner with `label` on `host`.
    pub(crate) fn new_name(&self, host: &str, label: &Label) -> String {
        self.name(host, label, &random_token())
    }

    /// Returns `gh-runner-<host>-<label>-<owner><nonce>`, cutting the host part short, or
    /// leaving it out, where the whole name would exceed [`MAX_NAME_LEN`].
    ///
    /// The nonce keeps one owner's names apart, so cutting the host part never makes two
    /// runners share a name; [`Label::MAX_LEN`] makes sure the rest fits.
    fn name(&self, host: &str, label: &Label, nonce: &str) -> String {
        let name = format!("{label}-{}{nonce}", self.0);
        // The host part and the dash after it take whatever room is left.
        let room = MAX_NAME_LEN.saturating_sub(NAME_PREFIX.len() + name.len() + 1);
        let host: String = host
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() {
                    character.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .take(room)
            .collect();
        match host.trim_matches('-') {
            "" => format!("{NAME_PREFIX}{name}"),
            host => format!("{NAME_PREFIX}{host}-{name}"),
        }
    }
}

/// The start of every VM name.
const NAME_PREFIX: &str = "gh-runner-";

/// The longest VM name: incus instance names are hostnames.
const MAX_NAME_LEN: usize = 63;

/// Returns whether `token` is [`Owner::LEN`] lowercase letters and digits.
fn is_token(token: &str) -> bool {
    token.len() == Owner::LEN
        && token
            .chars()
            .all(|character| character.is_ascii_digit() || character.is_ascii_lowercase())
}

/// Returns [`Owner::LEN`] random lowercase letters and digits, about 31 bits.
fn random_token() -> String {
    (0..Owner::LEN)
        .map(|_| char::from_digit(fastrand::u32(0..36), 36).unwrap_or('0'))
        .collect()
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
    /// Where the provider creates the VM, as [`Provider::locate`] resolved it.
    pub location: Location,
    /// The config's place for VMs that [`Provider::locate`] was given, such as an incus storage
    /// pool, which a location need not include.
    pub configured: Option<String>,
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
    #[error("the provider has no capacity for another VM")]
    NoCapacity,
    /// Any other failure.
    #[error(transparent)]
    Other(ProviderError),
}

#[cfg(test)]
mod tests {
    use super::{MAX_NAME_LEN, Owner};
    use crate::runner::tests::config;
    use googletest::prelude::*;

    #[test]
    fn runner_names_are_short_hostnames() {
        let owner = Owner::parse("abc123").unwrap();
        let label = config("ubuntu22", 32, "16GiB").runners[0].label.clone();
        assert_eq!(
            owner.name("Romans-MacBook.local", &label, "d4e5f6"),
            "gh-runner-romans-macbook-local-ubuntu22-32c-16g-abc123d4e5f6"
        );

        // A long host name is cut short, keeping the whole suffix.
        let shortened = owner.name(&"h".repeat(80), &label, "d4e5f6");
        assert_eq!(shortened.len(), MAX_NAME_LEN);
        assert_that!(shortened, ends_with("-ubuntu22-32c-16g-abc123d4e5f6"));

        // The longest label fits without the host part.
        let longest = config(&"x".repeat(32), 32, "16GiB").runners[0]
            .label
            .clone();
        let without_host = owner.name("myhost", &longest, "d4e5f6");
        assert_eq!(without_host.len(), MAX_NAME_LEN);
        assert_that!(without_host, starts_with("gh-runner-xxx"));

        // A host name without letters or digits leaves no host part.
        assert_eq!(
            owner.name("..", &label, "d4e5f6"),
            "gh-runner-ubuntu22-32c-16g-abc123d4e5f6"
        );
    }

    /// An owner owns exactly the names it creates: not another owner's, not a base image's
    /// build VM, and not a name that only resembles one.
    #[test]
    fn an_owner_owns_only_its_names() {
        let owner = Owner::parse("abc123").unwrap();
        let label = config("small", 2, "2GiB").runners[0].label.clone();
        for host in ["host", "", &"h".repeat(80)] {
            assert!(owner.owns(&owner.new_name(host, &label)), "{host}");
        }
        let other = Owner::parse("zzz999").unwrap();
        assert!(!other.owns(&owner.new_name("host", &label)));
        for name in [
            "gh-runner-build-ubuntu22",
            "gh-runner-build-macos-sequoia",
            "gh-runner-macos-sequoia",
            "gh-runner-host-small-2c-2g-mine",
            "gh-runner-abc123d4e5f6",
            "gh-runner--abc123d4e5f6",
            "gh-runner-host-abc123D4E5F6",
            "gh-runner-host-abc123d4e5f6x",
            "my-gh-runner-host-abc123d4e5f6",
        ] {
            assert!(!owner.owns(name), "{name}");
        }
    }

    /// An owner id is exactly six lowercase letters and digits.
    #[test]
    fn owner_ids_are_six_lowercase_letters_and_digits() {
        assert!(Owner::parse("a1b2c3").is_some());
        for id in ["", "a1b2c", "a1b2c3d", "A1B2C3", "a1-2c3"] {
            assert!(Owner::parse(id).is_none(), "{id}");
        }
        assert!(Owner::parse(Owner::generate().as_str()).is_some());
    }
}
