//! The incus provider of gh-runner.
//!
//! It runs every job in a fresh incus VM created from the runner's base image, and deletes the VM
//! when the job ends.
//! It drives incus through the `incus` command line with `--format json`, so it uses the user's
//! incus remotes, projects and permissions.

use gh_runner_core::provider::{
    Arch, BoxFuture, Destroyed, GuestOs, LaunchError, Provider, ProviderError, Vm, VmSpec,
};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::Instant;

/// How long a started VM may take to get an IPv4 address.
const ADDRESS_TIMEOUT: Duration = Duration::from_mins(10);

/// How often to look for the address while the VM boots.
const ADDRESS_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// The config key that marks an instance as created by gh-runner.
const MARKER_KEY: &str = "user.gh-runner";

/// [`MARKER_KEY`] as `incus init` sets it.
const MARKER: &str = "user.gh-runner=1";

/// How long a command that only reads may take.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// The directory of a local incus daemon's state, where it unpacks images and keeps its `dir`
/// pools.
const INCUS_DIRECTORY: &str = "/var/lib/incus";

/// The space a launch into a `dir` pool leaves free on each filesystem it writes to.
const SPARE_SPACE: u64 = 10 * GIB;

const GIB: u64 = 1024 * 1024 * 1024;

/// Creates and deletes incus VMs.
#[derive(Debug, Default)]
pub struct Incus {
    /// Held by a launch into a `dir` pool from its check of the free space until incus created
    /// the VM, so that one launch at a time copies an image.
    copying: tokio::sync::Mutex<()>,
}

/// An incus call that failed.
#[derive(Debug, thiserror::Error)]
pub enum IncusError {
    /// The `incus` program could not be started.
    #[error("failed to run incus; is it installed?")]
    Spawn(#[source] std::io::Error),
    /// incus refused access to its socket.
    #[error(
        "incus denied access to its socket; add your user to the incus-admin group, then log in again"
    )]
    NoAccess,
    /// An `incus` command failed.
    #[error("`incus {command}` failed: {stderr}")]
    Failed {
        /// The command's arguments.
        command: String,
        /// What incus printed to standard error.
        stderr: String,
    },
    /// An `incus` command printed JSON of an unexpected shape.
    #[error("unexpected output from `incus {command}`")]
    Json {
        /// The command's arguments.
        command: String,
        /// The parse error.
        #[source]
        source: serde_json::Error,
    },
    /// A command that only reads did not finish in time.
    #[error("`incus {command}` did not finish within {} seconds", READ_TIMEOUT.as_secs())]
    TimedOut {
        /// The command's arguments.
        command: String,
    },
    /// An instance to delete lacks gh-runner's marker, so gh-runner did not create it.
    #[error("instance {name} was not created by gh-runner; not deleting it")]
    NotCreatedByGhRunner {
        /// The instance's name.
        name: String,
    },
    /// The instance is still being created, as by an `incus init` whose client gave up while
    /// the server went on.
    #[error("incus is still creating the instance")]
    Creating,
    /// The instance vanished after it was created.
    #[error("instance {name} disappeared")]
    Missing {
        /// The instance's name.
        name: String,
    },
    /// The instance has no network interface on an incus network.
    #[error("instance {name} has no network interface")]
    NoNetwork {
        /// The instance's name.
        name: String,
    },
    /// The storage pool is not among incus's pools.
    #[error("incus has no storage pool {name}")]
    NoPool {
        /// The pool's name.
        name: String,
    },
    /// The free space of a filesystem incus writes to could not be read.
    #[error("failed to read the free space of {path}")]
    Space {
        /// The directory on the filesystem.
        path: String,
        /// The error.
        #[source]
        source: std::io::Error,
    },
    /// The instance got no IPv4 address in time.
    #[error("instance {name} got no IPv4 address within {} minutes", ADDRESS_TIMEOUT.as_secs() / 60)]
    NoAddress {
        /// The instance's name.
        name: String,
    },
    /// The instance's architecture has no runner package.
    #[error("instance {name} has the unsupported architecture {architecture}")]
    Architecture {
        /// The instance's name.
        name: String,
        /// incus's name for the architecture.
        architecture: String,
    },
}

impl Provider for Incus {
    /// Creates and starts the VM, and returns once it has an address.
    ///
    /// A `dir` pool copies the whole image for every VM, so a launch into one refuses with
    /// [`LaunchError::NoCapacity`] while incus creates another VM in such a pool, or when a
    /// filesystem incus writes the copies to lacks the space for them.
    fn launch<'a>(&'a self, vm: &'a VmSpec) -> BoxFuture<'a, Result<Vm, LaunchError>> {
        Box::pin(async move {
            let other = |err| LaunchError::Other(Box::new(err));
            let pool = pool(vm.location.as_deref()).await.map_err(other)?;
            let copying = if pool.driver == "dir" {
                let Ok(copying) = self.copying.try_lock() else {
                    return Err(LaunchError::NoCapacity {
                        reason: "it creates another VM in a dir pool, one at a time".to_owned(),
                    });
                };
                if let Some(reason) = lacking_space(&pool.name, &vm.image).await.map_err(other)? {
                    return Err(LaunchError::NoCapacity { reason });
                }
                Some(copying)
            } else {
                None
            };
            create(vm).await.map_err(other)?;
            // Another launch may copy its image once incus created this VM, before it boots.
            // ast-grep-ignore: no-explicit-drop
            drop(copying);
            start(vm).await.map_err(other)
        })
    }

    /// Deletes the instance by name, which knows its own storage pool, and only when it
    /// carries gh-runner's marker.
    fn destroy<'a>(
        &'a self,
        name: &'a str,
        _location: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Destroyed, ProviderError>> {
        Box::pin(async move {
            match instance(name).await {
                Ok(instance)
                    if instance.expanded_config.get(MARKER_KEY).map(String::as_str)
                        == Some("1") => {}
                Ok(_) => {
                    return Err(IncusError::NotCreatedByGhRunner {
                        name: name.to_owned(),
                    }
                    .into());
                }
                Err(IncusError::Missing { .. }) => return Ok(Destroyed::Absent),
                Err(err) => return Err(err.into()),
            }
            match incus(&["delete", "--force", name]).await {
                Ok(_) => Ok(Destroyed::Deleted),
                Err(IncusError::Failed { stderr, .. }) if stderr.contains("Instance not found") => {
                    Ok(Destroyed::Absent)
                }
                Err(IncusError::Failed { stderr, .. })
                    if stderr.contains(r#"busy running a "create" operation"#) =>
                {
                    Err(IncusError::Creating.into())
                }
                Err(err) => Err(err.into()),
            }
        })
    }
}

/// Returns whether the VMs' disks go to a pool with the `dir` driver, which copies the whole
/// image for every VM; see [`pool`] for which pool.
///
/// A pool that cannot be looked up counts as not `dir`, as this only decides a hint.
pub async fn pool_copies_images(name: Option<&str>) -> bool {
    pool(name).await.is_ok_and(|pool| pool.driver == "dir")
}

/// Returns the storage pool the VMs' disks go to: the pool `name`, or the default profile's
/// root disk pool when `name` is `None` or empty, as gh-runner's images carry the `default`
/// profile.
async fn pool(name: Option<&str>) -> Result<Pool, IncusError> {
    let name = match name.filter(|name| !name.is_empty()) {
        Some(name) => name.to_owned(),
        None => read(&["profile", "device", "get", "default", "root", "pool"])
            .await?
            .trim()
            .to_owned(),
    };
    let command = ["storage", "list", "--format", "json"];
    let pools: Vec<Pool> = parse(&command, &read(&command).await?)?;
    pools
        .into_iter()
        .find(|listed| listed.name == name)
        .ok_or(IncusError::NoPool { name })
}

/// Returns why the filesystems that a launch of `image` into the `dir` pool `pool` writes to
/// lack the space it needs, or `None` when they have it.
///
/// incus unpacks the image's archive in its image store, then converts it into the VM's disk
/// in the pool, so it writes about two copies of the archive. Each of the two filesystems
/// needs room for both, and [`SPARE_SPACE`] more, as they may share their space without
/// showing it, as Btrfs subvolumes do.
/// The check is an estimate from the archive's size, and skips what it cannot measure: an
/// image incus does not list locally, and a daemon on another machine or with its state
/// elsewhere.
async fn lacking_space(pool: &str, image: &str) -> Result<Option<String>, IncusError> {
    if read(&["remote", "get-default"]).await?.trim() != "local" {
        return Ok(None);
    }
    let Some(image_size) = image_size(image).await? else {
        return Ok(None);
    };
    let incus = Path::new(INCUS_DIRECTORY);
    let paths = [incus.join("storage-pools").join(pool), incus.join("images")];
    // Both directories exist only for a daemon with its state in `INCUS_DIRECTORY`.
    let mut spaces = Vec::new();
    for path in &paths {
        let available = cfg_select! {
            unix => free_space(path)?,
            // An incus daemon runs on Linux only, so none is local here.
            _ => None,
        };
        let Some(available) = available else {
            return Ok(None);
        };
        spaces.push((path, available));
    }
    Ok(spaces
        .into_iter()
        .find_map(|(path, available)| missing_space(image, image_size, path, available)))
}

/// Returns the size of the archive of the local image `image`, an alias or a fingerprint or
/// its prefix, with or without the remote `local:`, or `None` when incus lists no such image.
async fn image_size(image: &str) -> Result<Option<u64>, IncusError> {
    let image = image.strip_prefix("local:").unwrap_or(image);
    // An empty name stands for an image incus resolves itself.
    if image.is_empty() {
        return Ok(None);
    }
    let command = ["image", "list", image, "--format", "json"];
    let images: Vec<Image> = parse(&command, &read(&command).await?)?;
    // The listing also has images whose aliases contain `image`.
    let by_alias = images
        .iter()
        .find(|listed| listed.aliases.iter().any(|alias| alias.name == image));
    let by_fingerprint = || {
        images
            .iter()
            .find(|listed| listed.fingerprint.starts_with(image))
    };
    Ok(by_alias.or_else(by_fingerprint).map(|listed| listed.size))
}

/// Returns why the filesystem of `path`, with `available` bytes free, lacks the space for a
/// launch of `image`, whose archive is `image_size` bytes; see [`lacking_space`].
fn missing_space(image: &str, image_size: u64, path: &Path, available: u64) -> Option<String> {
    let copies = 2 * image_size;
    (available < copies + SPARE_SPACE).then(|| {
        format!(
            "the filesystem of {} has {} GiB free, and a VM of {image} needs {} GiB there, \
             and {} GiB to spare",
            path.display(),
            available / GIB,
            copies.div_ceil(GIB),
            SPARE_SPACE / GIB,
        )
    })
}

/// Returns the bytes that users other than root may still write to the filesystem of `path`,
/// or `None` when `path` does not exist.
#[cfg(unix)]
fn free_space(path: &Path) -> Result<Option<u64>, IncusError> {
    match rustix::fs::statvfs(path) {
        Ok(stat) => Ok(Some(stat.f_bavail.saturating_mul(stat.f_frsize))),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(err) => Err(IncusError::Space {
            path: path.display().to_string(),
            source: err.into(),
        }),
    }
}

/// Creates the VM, with gh-runner's marker, from its image.
async fn create(vm: &VmSpec) -> Result<(), IncusError> {
    let name = vm.name.as_str();
    let cpus = format!("limits.cpu={}", vm.cpus);
    let memory = format!("limits.memory={}MiB", vm.memory.whole_mib());
    // Secure Boot is off because the Windows image turns on test signing, as GitHub's does, and
    // incus refuses to start an image that requires it off while it is on.
    // Autostart is off because incus otherwise starts every VM that was running when the host
    // went down, as soon as its daemon starts.
    // The next `gh-runner up` then deletes a VM that is still booting, which incus refuses.
    let mut init = vec![
        "init",
        &vm.image,
        name,
        "--vm",
        "-c",
        &cpus,
        "-c",
        &memory,
        "-c",
        "security.secureboot=false",
        "-c",
        "boot.autostart=false",
        "-c",
        MARKER,
    ];
    if let Some(pool) = &vm.location {
        init.extend(["-s", pool]);
    }
    let root = vm
        .disk
        .map(|disk| format!("root,size={}MiB", disk.whole_mib()));
    if let Some(root) = &root {
        init.extend(["-d", root]);
    }
    incus(&init).await.map(drop)
}

/// Starts the created VM, and returns once it has an address.
async fn start(vm: &VmSpec) -> Result<Vm, IncusError> {
    let name = vm.name.as_str();
    incus(&["start", name]).await?;

    // Wait for an address
    let deadline = Instant::now() + ADDRESS_TIMEOUT;
    loop {
        let instance = instance(name).await?;
        let nic = instance.nic().ok_or_else(|| IncusError::NoNetwork {
            name: name.to_owned(),
        })?;
        let mut address = instance.agent_address(&nic);
        if address.is_none()
            && let Some(network) = &nic.network
        {
            // Guests without the incus agent, such as Windows, report no addresses; the managed
            // network's DHCP lease for the interface's MAC address has it instead.
            let command = [
                "network",
                "list-leases",
                network.as_str(),
                "--format",
                "json",
            ];
            let leases: Vec<Lease> = parse(&command, &read(&command).await?)?;
            address = lease_address(&leases, &nic);
        }
        if let Some(address) = address {
            return Ok(Vm {
                address: IpAddr::V4(address),
                os: instance.os(),
                arch: instance.arch()?,
            });
        }
        if Instant::now() >= deadline {
            return Err(IncusError::NoAddress {
                name: name.to_owned(),
            });
        }
        tokio::time::sleep(ADDRESS_POLL_INTERVAL).await;
    }
}

async fn instance(name: &str) -> Result<Instance, IncusError> {
    let command = ["list", name, "--format", "json"];
    let instances: Vec<Instance> = parse(&command, &read(&command).await?)?;
    // `incus list <name>` also lists instances whose names start with `name`.
    instances
        .into_iter()
        .find(|instance| instance.name == name)
        .ok_or_else(|| IncusError::Missing {
            name: name.to_owned(),
        })
}

/// Runs `incus` with `args`, which change something, to completion and returns its standard
/// output.
async fn incus(args: &[&str]) -> Result<String, IncusError> {
    let mut command = command();
    command.args(args);
    finish(command.output().await, args)
}

/// Runs `incus` with `args`, which only read, and returns its standard output, stopping it
/// after [`READ_TIMEOUT`].
async fn read(args: &[&str]) -> Result<String, IncusError> {
    let mut command = command();
    command.args(args);
    match tokio::time::timeout(READ_TIMEOUT, command.output()).await {
        Ok(output) => finish(output, args),
        Err(_) => Err(IncusError::TimedOut {
            command: args.join(" "),
        }),
    }
}

/// Returns an `incus` command in a process group of its own: a terminal's Ctrl-C reaches
/// its whole foreground process group, and an interrupted `incus init` could still create
/// the VM after gh-runner looked for it.
///
/// Dropping the command's future kills it, so a call cut short at a deadline leaves no
/// process behind.
fn command() -> Command {
    let mut command = Command::new("incus");
    command.stdin(Stdio::null()).kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(CREATE_NEW_PROCESS_GROUP);
    command
}

/// The Windows process creation flag that also keeps Ctrl-C away from the new process.
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

fn finish(
    output: std::io::Result<std::process::Output>,
    args: &[&str],
) -> Result<String, IncusError> {
    let output = output.map_err(IncusError::Spawn)?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if stderr.contains("unix.socket") && stderr.contains("permission denied") {
        return Err(IncusError::NoAccess);
    }
    Err(IncusError::Failed {
        command: args.join(" "),
        stderr,
    })
}

fn parse<T: serde::de::DeserializeOwned>(command: &[&str], json: &str) -> Result<T, IncusError> {
    serde_json::from_str(json).map_err(|source| IncusError::Json {
        command: command.join(" "),
        source,
    })
}

/// An image as `incus image list --format json` describes it.
#[derive(Debug, Deserialize)]
struct Image {
    fingerprint: String,
    size: u64,
    aliases: Vec<Alias>,
}

#[derive(Debug, Deserialize)]
struct Alias {
    name: String,
}

/// A storage pool as `incus storage list --format json` describes it.
#[derive(Debug, Deserialize)]
struct Pool {
    name: String,
    driver: String,
}

/// An instance as `incus list --format json` describes it.
#[derive(Debug, Deserialize)]
struct Instance {
    name: String,
    architecture: String,
    expanded_config: HashMap<String, String>,
    expanded_devices: BTreeMap<String, HashMap<String, String>>,
    state: Option<State>,
}

#[derive(Debug, Deserialize)]
struct State {
    network: Option<HashMap<String, Interface>>,
}

/// A guest network interface, as the incus agent reports it.
#[derive(Debug, Deserialize)]
struct Interface {
    hwaddr: String,
    addresses: Vec<InterfaceAddress>,
}

#[derive(Debug, Deserialize)]
struct InterfaceAddress {
    family: String,
    address: String,
    scope: String,
}

/// A DHCP lease or static assignment of a managed network.
#[derive(Debug, Deserialize)]
struct Lease {
    hwaddr: String,
    address: String,
}

/// The instance's network interface: its MAC address, and its managed network, if any.
#[derive(Debug, PartialEq, Eq)]
struct Nic {
    hwaddr: String,
    network: Option<String>,
}

impl Instance {
    /// Returns the first network interface device, with the MAC address it has: the one
    /// its device sets, or else the one incus generated.
    fn nic(&self) -> Option<Nic> {
        self.expanded_devices.iter().find_map(|(device, config)| {
            if config.get("type").map(String::as_str) != Some("nic") {
                return None;
            }
            let hwaddr = config.get("hwaddr").or_else(|| {
                self.expanded_config
                    .get(&format!("volatile.{device}.hwaddr"))
            })?;
            Some(Nic {
                hwaddr: hwaddr.clone(),
                network: config.get("network").cloned(),
            })
        })
    }

    /// Returns the IPv4 address the incus agent reports for `nic`, which only guests with
    /// the agent have.
    ///
    /// The guest names its interfaces itself, so the interface is found by MAC address.
    /// That also skips other interfaces with global addresses, such as Docker's bridge.
    fn agent_address(&self, nic: &Nic) -> Option<Ipv4Addr> {
        let interfaces = self.state.as_ref()?.network.as_ref()?;
        interfaces
            .values()
            .filter(|interface| interface.hwaddr.eq_ignore_ascii_case(&nic.hwaddr))
            .flat_map(|interface| &interface.addresses)
            .filter(|address| address.family == "inet" && address.scope == "global")
            .find_map(|address| address.address.parse().ok())
    }

    /// Returns the guest OS from the image's `os` property.
    fn os(&self) -> GuestOs {
        match self.expanded_config.get("image.os") {
            Some(os) if os.eq_ignore_ascii_case("windows") => GuestOs::Windows,
            _ => GuestOs::Linux,
        }
    }

    fn arch(&self) -> Result<Arch, IncusError> {
        match self.architecture.as_str() {
            "x86_64" => Ok(Arch::X64),
            "aarch64" => Ok(Arch::Arm64),
            _ => Err(IncusError::Architecture {
                name: self.name.clone(),
                architecture: self.architecture.clone(),
            }),
        }
    }
}

/// Returns the IPv4 address leased to `nic`; managed networks also list IPv6 addresses.
fn lease_address(leases: &[Lease], nic: &Nic) -> Option<Ipv4Addr> {
    leases
        .iter()
        .filter(|lease| lease.hwaddr.eq_ignore_ascii_case(&nic.hwaddr))
        .find_map(|lease| lease.address.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::{
        GIB, Incus, Instance, Lease, Nic, SPARE_SPACE, instance, lease_address, missing_space,
        parse, read,
    };
    use gh_runner_core::provider::{Arch, Destroyed, GuestOs, Provider as _, VmSpec};
    use indoc::indoc;
    use std::net::{IpAddr, Ipv4Addr};
    use std::num::NonZeroU32;
    use std::path::Path;

    /// Each filesystem incus writes to needs two copies of the image, and the spare space.
    #[test]
    fn a_filesystem_needs_two_copies_and_the_spare_space() {
        let size = 60 * GIB;
        let enough = 2 * size + SPARE_SPACE;
        let pool = Path::new("/var/lib/incus/storage-pools/default");

        assert_eq!(missing_space("win25", size, pool, enough), None);
        assert_eq!(
            missing_space("win25", size, pool, enough - 1).as_deref(),
            Some(
                "the filesystem of /var/lib/incus/storage-pools/default has 129 GiB free, and \
                 a VM of win25 needs 120 GiB there, and 10 GiB to spare"
            )
        );
    }

    /// An instance with the incus agent, trimmed from `incus list --format json`: the guest
    /// names its interface `enp5s0` and also runs Docker's bridge.
    const WITH_AGENT: &str = indoc! {r#"{
        "name": "gh-runner-host-ubuntu22-2c-2g-abc123",
        "architecture": "x86_64",
        "expanded_config": {
            "image.os": "ubuntu",
            "volatile.eth0.hwaddr": "10:66:6a:10:b0:26"
        },
        "expanded_devices": {
            "eth0": {"name": "eth0", "network": "incusbr0", "type": "nic"},
            "root": {"path": "/", "pool": "default", "type": "disk"}
        },
        "state": {
            "network": {
                "docker0": {
                    "hwaddr": "02:42:00:00:00:01",
                    "addresses": [{"family": "inet", "address": "172.17.0.1", "scope": "global"}]
                },
                "enp5s0": {
                    "hwaddr": "10:66:6a:10:b0:26",
                    "addresses": [
                        {"family": "inet6", "address": "fd42::1", "scope": "global"},
                        {"family": "inet", "address": "10.144.119.20", "scope": "global"}
                    ]
                },
                "lo": {
                    "hwaddr": "",
                    "addresses": [{"family": "inet", "address": "127.0.0.1", "scope": "local"}]
                }
            }
        }
    }"#};

    /// A Windows instance without the agent: its state has no network.
    const WITHOUT_AGENT: &str = indoc! {r#"{
        "name": "gh-runner-host-win25-2c-2g-abc123",
        "architecture": "x86_64",
        "expanded_config": {
            "image.os": "Windows",
            "volatile.eth0.hwaddr": "10:66:6A:7C:97:C6"
        },
        "expanded_devices": {
            "eth0": {"name": "eth0", "network": "incusbr0", "type": "nic"}
        },
        "state": {"network": null}
    }"#};

    #[test]
    fn agent_address_is_the_nics_ipv4_address() {
        let instance: Instance = serde_json::from_str(WITH_AGENT).unwrap();
        let nic = instance.nic().unwrap();
        assert_eq!(
            nic,
            Nic {
                hwaddr: "10:66:6a:10:b0:26".to_owned(),
                network: Some("incusbr0".to_owned()),
            }
        );
        assert_eq!(
            instance.agent_address(&nic),
            Some(Ipv4Addr::new(10, 144, 119, 20))
        );
        assert_eq!(instance.os(), GuestOs::Linux);
        assert_eq!(instance.arch().unwrap(), Arch::X64);
    }

    /// Without the agent, the address comes from the network's IPv4 lease for the NIC's MAC
    /// address, compared case-insensitively.
    #[test]
    fn agentless_address_comes_from_the_lease() {
        let instance: Instance = serde_json::from_str(WITHOUT_AGENT).unwrap();
        let nic = instance.nic().unwrap();
        assert_eq!(instance.agent_address(&nic), None);
        assert_eq!(instance.os(), GuestOs::Windows);

        let leases: Vec<Lease> = serde_json::from_str(
            indoc! {r#"[
                {"hostname": "incusbr0.gw", "hwaddr": "", "address": "10.144.119.1", "type": "gateway"},
                {"hostname": "w", "hwaddr": "10:66:6a:7c:97:c6", "address": "fd42::2", "type": "dynamic"},
                {"hostname": "w", "hwaddr": "10:66:6a:7c:97:c6", "address": "10.144.119.250", "type": "dynamic"}
            ]"#},
        )
        .unwrap();
        assert_eq!(
            lease_address(&leases, &nic),
            Some(Ipv4Addr::new(10, 144, 119, 250))
        );
        assert_eq!(lease_address(&leases[..2], &nic), None);
    }

    /// A bridged interface with its own MAC address has no managed network, yet the agent
    /// still reports its address.
    #[test]
    fn agent_address_without_a_managed_network() {
        let instance: Instance = serde_json::from_str(
            indoc! {r#"{
                "name": "gh-runner-host-ubuntu22-2c-2g-abc123",
                "architecture": "aarch64",
                "expanded_config": {"image.os": "ubuntu"},
                "expanded_devices": {
                    "eth0": {"type": "nic", "nictype": "bridged", "parent": "br0", "hwaddr": "00:16:3e:00:00:01"}
                },
                "state": {"network": {"enp5s0": {
                    "hwaddr": "00:16:3e:00:00:01",
                    "addresses": [{"family": "inet", "address": "192.168.1.20", "scope": "global"}]
                }}}
            }"#},
        )
        .unwrap();
        let nic = instance.nic().unwrap();
        assert_eq!(nic.network, None);
        assert_eq!(
            instance.agent_address(&nic),
            Some(Ipv4Addr::new(192, 168, 1, 20))
        );
        assert_eq!(instance.arch().unwrap(), Arch::Arm64);
    }

    /// Launches a small VM through the provider, checks its address against the network's
    /// DHCP lease, which agentless guests rely on, and deletes it again.
    #[tokio::test]
    #[ignore = "creates an incus VM from images:ubuntu/24.04/cloud; run it by hand"]
    async fn smoke_launch_and_destroy() {
        // A fresh name, so the test never touches an instance it did not create.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let name = format!("gh-runner-smoke-{}-{nanos}", std::process::id());
        let spec = VmSpec {
            name: name.clone(),
            image: "images:ubuntu/24.04/cloud".to_owned(),
            cpus: NonZeroU32::new(2).unwrap(),
            memory: "2GiB".parse().unwrap(),
            disk: Some("12GiB".parse().unwrap()),
            location: None,
        };
        let incus = Incus::default();
        let launched = incus.launch(&spec).await;
        let lease = match &launched {
            Ok(_) => lease_of(&name).await,
            Err(err) => Err(err.to_string()),
        };
        let autostart = instance(&name)
            .await
            .map(|instance| instance.expanded_config.get("boot.autostart").cloned())
            .map_err(|err| err.to_string());
        // Delete before asserting, so a failed assertion leaves no VM behind; the second
        // deletion finds the VM absent.
        let first = incus
            .destroy(&name, None)
            .await
            .map_err(|err| err.to_string());
        let second = incus
            .destroy(&name, None)
            .await
            .map_err(|err| err.to_string());

        let vm = launched.unwrap();
        assert_eq!(vm.os, GuestOs::Linux);
        assert_eq!(vm.arch, Arch::X64);
        assert_eq!(lease.unwrap().map(IpAddr::V4), Some(vm.address));
        // A host that restarts leaves the VM stopped for the next start to delete.
        assert_eq!(autostart.unwrap().as_deref(), Some("false"));
        assert_eq!(first.unwrap(), Destroyed::Deleted);
        assert_eq!(second.unwrap(), Destroyed::Absent);
    }

    async fn lease_of(name: &str) -> Result<Option<Ipv4Addr>, String> {
        let instance = instance(name).await.map_err(|err| err.to_string())?;
        let nic = instance.nic().ok_or("no NIC")?;
        let network = nic.network.clone().ok_or("no managed network")?;
        let command = [
            "network",
            "list-leases",
            network.as_str(),
            "--format",
            "json",
        ];
        let output = read(&command).await.map_err(|err| err.to_string())?;
        let leases: Vec<Lease> = parse(&command, &output).map_err(|err| err.to_string())?;
        Ok(lease_address(&leases, &nic))
    }
}
