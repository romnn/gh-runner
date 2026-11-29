//! The incus provider of gh-runner.
//!
//! It runs every job in a fresh incus VM created from the runner's base image, and deletes the VM
//! when the job ends.
//! It drives incus through the `incus` command line with `--format json`, so it uses the user's
//! incus remotes, projects and permissions.
//! A VM's location is the default remote and its current project when the VM is located, and
//! the configured storage pool, written as `<remote>:<project>` or `<remote>:<project>/<pool>`.
//! Every command names that remote and project, so switching either later does not lose a VM.

use gh_runner_core::provider::{
    Arch, BoxFuture, Claim, GuestOs, LaunchError, Location, Owner, Provider, ProviderError, Vm,
    VmSpec,
};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::Instant;

/// How long a started VM may take to get an IPv4 address.
const ADDRESS_TIMEOUT: Duration = Duration::from_mins(10);

/// How often to look for the address while the VM boots.
const ADDRESS_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// The config key that marks an instance as gh-runner's.
///
/// `incus init` sets it in the instance's own config to the instance's name, which carries its
/// owner, so neither a profile nor a copy under another name passes as gh-runner's.
const MARKER_KEY: &str = "user.gh-runner";

/// The value of [`MARKER_KEY`] on the VMs of gh-runner 0.1, which carried no owner.
const RECORDED_MARKER: &str = "1";

/// How long a command that only reads may take.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Creates and deletes incus VMs.
#[derive(Debug, Default)]
pub struct Incus;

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
    /// An instance to delete lacks the marker of this gh-runner installation.
    #[error("instance {name} is not this gh-runner installation's; not deleting it")]
    NotCreatedByGhRunner {
        /// The instance's name.
        name: String,
    },
    /// A location is not one this provider wrote.
    #[error("{location} is not an incus location of the form <remote>:<project>[/<pool>]")]
    Location {
        /// The location.
        location: String,
    },
    /// `incus remote get-default` or `incus project get-current` printed nothing.
    #[error("`incus {command}` printed nothing")]
    Empty {
        /// The command's arguments.
        command: String,
    },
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
    fn locate<'a>(
        &'a self,
        configured: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Location, ProviderError>> {
        Box::pin(async move {
            let remote = current(&["remote", "get-default"]).await?;
            let project = current(&["project", "get-current"]).await?;
            let place = Place {
                remote: &remote,
                project: &project,
                pool: configured,
            };
            Ok(place.location())
        })
    }

    fn launch<'a>(&'a self, vm: &'a VmSpec) -> BoxFuture<'a, Result<Vm, LaunchError>> {
        Box::pin(async move {
            launch(vm)
                .await
                .map_err(|err| LaunchError::Other(Box::new(err)))
        })
    }

    /// Lists the VM instances of the location's remote and project, on its storage pool when
    /// it names one, whose own config carries the marker for their name.
    fn inventory<'a>(
        &'a self,
        location: &'a Location,
        owner: &'a Owner,
    ) -> BoxFuture<'a, Result<Vec<String>, ProviderError>> {
        Box::pin(async move {
            let place = Place::parse(location)?;
            let remote = format!("{}:", place.remote);
            let command = [
                "list",
                &remote,
                "--project",
                place.project,
                "--format",
                "json",
            ];
            let instances: Vec<Instance> = parse(&command, &read(&command).await?)?;
            Ok(instances
                .into_iter()
                .filter(|instance| instance.is_owned_by(owner, place.pool))
                .map(|instance| instance.name)
                .collect())
        })
    }

    /// Deletes the instance by name in the location's remote and project, which knows its own
    /// storage pool, and only when its own config carries the marker the claim asks for.
    fn destroy<'a>(
        &'a self,
        name: &'a str,
        location: &'a Location,
        claim: Claim<'a>,
    ) -> BoxFuture<'a, Result<(), ProviderError>> {
        Box::pin(async move {
            let place = Place::parse(location)?;
            match instance(&place, name).await {
                Ok(instance) if instance.is_claimed(claim) => {}
                Ok(_) => {
                    return Err(IncusError::NotCreatedByGhRunner {
                        name: name.to_owned(),
                    }
                    .into());
                }
                Err(IncusError::Missing { .. }) => return Ok(()),
                Err(err) => return Err(err.into()),
            }
            let target = place.instance(name);
            match incus(&["delete", "--force", &target, "--project", place.project]).await {
                Ok(_) => Ok(()),
                Err(IncusError::Failed { stderr, .. }) if stderr.contains("Instance not found") => {
                    Ok(())
                }
                Err(err) => Err(err.into()),
            }
        })
    }
}

/// An incus location: a remote, a project in it, and the storage pool, if one is configured.
#[derive(Debug, PartialEq, Eq)]
struct Place<'a> {
    remote: &'a str,
    project: &'a str,
    pool: Option<&'a str>,
}

impl<'a> Place<'a> {
    /// Reads `location`, as [`Place::location`] wrote it.
    ///
    /// incus allows no `:` in a remote's name and no `/` in a project's, so the first of each
    /// ends the part before it.
    fn parse(location: &'a Location) -> Result<Self, IncusError> {
        let invalid = || IncusError::Location {
            location: location.to_string(),
        };
        let (remote, rest) = location.as_str().split_once(':').ok_or_else(invalid)?;
        let (project, pool) = match rest.split_once('/') {
            Some((project, pool)) => (project, Some(pool)),
            None => (rest, None),
        };
        if remote.is_empty() || project.is_empty() || pool.is_some_and(str::is_empty) {
            return Err(invalid());
        }
        Ok(Self {
            remote,
            project,
            pool,
        })
    }

    fn location(&self) -> Location {
        let Self {
            remote,
            project,
            pool,
        } = self;
        Location::new(match pool {
            Some(pool) => format!("{remote}:{project}/{pool}"),
            None => format!("{remote}:{project}"),
        })
    }

    /// Returns how commands name the instance or network `name` on the remote.
    fn instance(&self, name: &str) -> String {
        format!("{}:{name}", self.remote)
    }
}

/// Runs `incus` with `args`, which print one current setting, and returns it.
async fn current(args: &[&str]) -> Result<String, IncusError> {
    let value = read(args).await?.trim().to_owned();
    if value.is_empty() {
        return Err(IncusError::Empty {
            command: args.join(" "),
        });
    }
    Ok(value)
}

async fn launch(vm: &VmSpec) -> Result<Vm, IncusError> {
    let name = vm.name.as_str();
    let place = Place::parse(&vm.location)?;
    let target = place.instance(name);
    let cpus = format!("limits.cpu={}", vm.cpus);
    let memory = format!("limits.memory={}MiB", vm.memory.whole_mib());
    let marker = format!("{MARKER_KEY}={name}");
    // Secure Boot is off because the Windows image turns on test signing, as GitHub's does, and
    // incus refuses to start an image that requires it off while it is on.
    // The image keeps its own remote, if it names one, and comes from the default remote
    // otherwise.
    let mut init = vec![
        "init",
        &vm.image,
        &target,
        "--project",
        place.project,
        "--vm",
        "-c",
        &cpus,
        "-c",
        &memory,
        "-c",
        "security.secureboot=false",
        "-c",
        &marker,
    ];
    if let Some(pool) = place.pool {
        init.extend(["-s", pool]);
    }
    let root = vm
        .disk
        .map(|disk| format!("root,size={}MiB", disk.whole_mib()));
    if let Some(root) = &root {
        init.extend(["-d", root]);
    }
    incus(&init).await?;
    incus(&["start", &target, "--project", place.project]).await?;

    // Wait for an address
    let deadline = Instant::now() + ADDRESS_TIMEOUT;
    loop {
        let instance = instance(&place, name).await?;
        let nic = instance.nic().ok_or_else(|| IncusError::NoNetwork {
            name: name.to_owned(),
        })?;
        let mut address = instance.agent_address(&nic);
        if address.is_none()
            && let Some(network) = &nic.network
        {
            // Guests without the incus agent, such as Windows, report no addresses; the managed
            // network's DHCP lease for the interface's MAC address has it instead.
            let network = place.instance(network);
            let command = [
                "network",
                "list-leases",
                &network,
                "--project",
                place.project,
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

async fn instance(place: &Place<'_>, name: &str) -> Result<Instance, IncusError> {
    let target = place.instance(name);
    let command = [
        "list",
        &target,
        "--project",
        place.project,
        "--format",
        "json",
    ];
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
    command.args(args).kill_on_drop(true);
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
fn command() -> Command {
    let mut command = Command::new("incus");
    command.stdin(Stdio::null());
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

/// An instance as `incus list --format json` describes it.
#[derive(Debug, Deserialize)]
struct Instance {
    name: String,
    /// `virtual-machine` or `container`.
    #[serde(rename = "type")]
    kind: String,
    architecture: String,
    /// The instance's own config, without what its profiles add.
    config: HashMap<String, String>,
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
    /// Returns whether the instance is a VM of `owner` on `pool`, when one is given: its name
    /// has the owner's shape, and its own config marks it with that name.
    fn is_owned_by(&self, owner: &Owner, pool: Option<&str>) -> bool {
        self.kind == "virtual-machine"
            && self.is_claimed(Claim::Owner(owner))
            && pool.is_none_or(|pool| self.root_pool() == Some(pool))
    }

    /// Returns whether `claim` holds: the instance's own config carries the marker for its
    /// name and its name is the owner's, or the marker of gh-runner 0.1 for a recorded VM.
    fn is_claimed(&self, claim: Claim<'_>) -> bool {
        let marker = self.config.get(MARKER_KEY).map(String::as_str);
        match claim {
            Claim::Owner(owner) => owner.owns(&self.name) && marker == Some(self.name.as_str()),
            Claim::Record => marker == Some(RECORDED_MARKER),
        }
    }

    /// Returns the storage pool of the root disk, the disk device mounted at `/`.
    fn root_pool(&self) -> Option<&str> {
        self.expanded_devices.values().find_map(|config| {
            let disk = config.get("type").map(String::as_str) == Some("disk")
                && config.get("path").map(String::as_str) == Some("/");
            disk.then(|| config.get("pool").map(String::as_str))
                .flatten()
        })
    }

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
    use super::{Incus, Instance, Lease, Nic, Place, instance, lease_address, parse, read};
    use gh_runner_core::provider::{Arch, Claim, GuestOs, Location, Owner, Provider as _, VmSpec};
    use std::net::{IpAddr, Ipv4Addr};
    use std::num::NonZeroU32;

    /// An instance with the incus agent, trimmed from `incus list --format json`: the guest
    /// names its interface `enp5s0` and also runs Docker's bridge.
    const WITH_AGENT: &str = r#"{
        "name": "gh-runner-host-ubuntu22-2c-2g-abc123",
        "type": "virtual-machine",
        "architecture": "x86_64",
        "config": {},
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
    }"#;

    /// A Windows instance without the agent: its state has no network.
    const WITHOUT_AGENT: &str = r#"{
        "name": "gh-runner-host-win25-2c-2g-abc123",
        "type": "virtual-machine",
        "architecture": "x86_64",
        "config": {},
        "expanded_config": {
            "image.os": "Windows",
            "volatile.eth0.hwaddr": "10:66:6A:7C:97:C6"
        },
        "expanded_devices": {
            "eth0": {"name": "eth0", "network": "incusbr0", "type": "nic"}
        },
        "state": {"network": null}
    }"#;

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
            r#"[
                {"hostname": "incusbr0.gw", "hwaddr": "", "address": "10.144.119.1", "type": "gateway"},
                {"hostname": "w", "hwaddr": "10:66:6a:7c:97:c6", "address": "fd42::2", "type": "dynamic"},
                {"hostname": "w", "hwaddr": "10:66:6a:7c:97:c6", "address": "10.144.119.250", "type": "dynamic"}
            ]"#,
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
            r#"{
                "name": "gh-runner-host-ubuntu22-2c-2g-abc123",
                "type": "virtual-machine",
                "architecture": "aarch64",
                "config": {},
                "expanded_config": {"image.os": "ubuntu"},
                "expanded_devices": {
                    "eth0": {"type": "nic", "nictype": "bridged", "parent": "br0", "hwaddr": "00:16:3e:00:00:01"}
                },
                "state": {"network": {"enp5s0": {
                    "hwaddr": "00:16:3e:00:00:01",
                    "addresses": [{"family": "inet", "address": "192.168.1.20", "scope": "global"}]
                }}}
            }"#,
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

    /// A location names the remote and the project, and the storage pool when one is
    /// configured, and reads back as written.
    #[test]
    fn locations_name_remote_project_and_pool() {
        let place = Place {
            remote: "local",
            project: "default",
            pool: Some("fast:pool"),
        };
        let location = place.location();
        assert_eq!(location.as_str(), "local:default/fast:pool");
        assert_eq!(Place::parse(&location).unwrap(), place);

        let without_pool = Location::new("remote:project".to_owned());
        assert_eq!(Place::parse(&without_pool).unwrap().pool, None);
        for invalid in ["default", ":project", "remote:", "remote:project/"] {
            assert!(
                Place::parse(&Location::new(invalid.to_owned())).is_err(),
                "{invalid}"
            );
        }
    }

    /// An instance as `incus list` describes it, named `name`, of `kind`, with `config` as
    /// its own config, `expanded` as its expanded config, and its root disk on `pool`.
    fn listed(name: &str, kind: &str, config: &str, expanded: &str, pool: &str) -> Instance {
        serde_json::from_str(&format!(
            r#"{{
                "name": "{name}",
                "type": "{kind}",
                "architecture": "x86_64",
                "config": {config},
                "expanded_config": {expanded},
                "expanded_devices": {{"root": {{"path": "/", "pool": "{pool}", "type": "disk"}}}},
                "state": null
            }}"#
        ))
        .unwrap()
    }

    /// Only a VM whose own config marks it with its own name, which has the owner's shape,
    /// on the location's pool counts as the owner's.
    #[test]
    fn only_the_owners_marked_vms_are_listed() {
        let owner = Owner::parse("abc123").unwrap();
        let name = "gh-runner-host-small-2c-2g-abc123x9y8z7";
        let marked = format!(r#"{{"user.gh-runner": "{name}"}}"#);

        // The owner's VM, on the pool and without a pool to check
        let vm = listed(name, "virtual-machine", &marked, "{}", "gh-runner");
        assert!(vm.is_owned_by(&owner, Some("gh-runner")));
        assert!(vm.is_owned_by(&owner, None));
        assert!(vm.is_claimed(Claim::Owner(&owner)));

        // On another pool, as a container, or for another owner
        assert!(!vm.is_owned_by(&owner, Some("default")));
        let container = listed(name, "container", &marked, "{}", "gh-runner");
        assert!(!container.is_owned_by(&owner, None));
        assert!(!vm.is_owned_by(&Owner::parse("zzz999").unwrap(), None));

        // A copy under another name keeps the marker of the original.
        let copy = "gh-runner-host-small-2c-2g-abc123aaaaaa";
        let copied = listed(copy, "virtual-machine", &marked, "{}", "gh-runner");
        assert!(!copied.is_owned_by(&owner, None));
        assert!(!copied.is_claimed(Claim::Owner(&owner)));

        // A profile cannot confer the marker.
        let from_profile = listed(name, "virtual-machine", "{}", &marked, "gh-runner");
        assert!(!from_profile.is_owned_by(&owner, None));

        // A user's VM with a similar name, the base image's build VM, and a VM of gh-runner 0.1
        for (other, config) in [
            ("gh-runner-host-small-2c-2g-mine", "{}"),
            ("gh-runner-build-ubuntu22", "{}"),
            (
                "gh-runner-host-small-2c-2g-abc123x9y8z7",
                r#"{"user.gh-runner": "1"}"#,
            ),
        ] {
            let vm = listed(other, "virtual-machine", config, "{}", "gh-runner");
            assert!(!vm.is_owned_by(&owner, None), "{other} {config}");
        }

        // The VM of gh-runner 0.1 is claimed by its record alone.
        let recorded = listed(
            name,
            "virtual-machine",
            r#"{"user.gh-runner": "1"}"#,
            "{}",
            "p",
        );
        assert!(recorded.is_claimed(Claim::Record));
        assert!(!vm.is_claimed(Claim::Record));
    }

    /// Launches a small VM through the provider, checks its address against the network's
    /// DHCP lease, which agentless guests rely on, and deletes it again.
    #[tokio::test]
    #[ignore = "creates an incus VM from images:ubuntu/24.04/cloud; run it by hand"]
    async fn smoke_launch_and_destroy() {
        // A fresh name of an owner of its own, so the test never touches an instance it did
        // not create.
        let owner = Owner::parse("smoke0").unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let name = format!("gh-runner-smoke-smoke0{:06}", nanos % 1_000_000);
        let location = Incus.locate(None).await.unwrap();
        let spec = VmSpec {
            name: name.clone(),
            image: "images:ubuntu/24.04/cloud".to_owned(),
            cpus: NonZeroU32::new(2).unwrap(),
            memory: "2GiB".parse().unwrap(),
            disk: Some("12GiB".parse().unwrap()),
            location: location.clone(),
        };
        let launched = Incus.launch(&spec).await;
        let lease = match &launched {
            Ok(_) => lease_of(&location, &name).await,
            Err(err) => Err(err.to_string()),
        };
        let listed = Incus
            .inventory(&location, &owner)
            .await
            .map_err(|err| err.to_string());
        // Delete before asserting, so a failed assertion leaves no VM behind; deleting twice
        // succeeds.
        let first = Incus
            .destroy(&name, &location, Claim::Owner(&owner))
            .await
            .map_err(|err| err.to_string());
        let second = Incus
            .destroy(&name, &location, Claim::Owner(&owner))
            .await
            .map_err(|err| err.to_string());

        let vm = launched.unwrap();
        assert_eq!(vm.os, GuestOs::Linux);
        assert_eq!(vm.arch, Arch::X64);
        assert_eq!(lease.unwrap().map(IpAddr::V4), Some(vm.address));
        assert_eq!(listed.unwrap(), [name]);
        first.unwrap();
        second.unwrap();
    }

    async fn lease_of(location: &Location, name: &str) -> Result<Option<Ipv4Addr>, String> {
        let place = Place::parse(location).map_err(|err| err.to_string())?;
        let instance = instance(&place, name)
            .await
            .map_err(|err| err.to_string())?;
        let nic = instance.nic().ok_or("no NIC")?;
        let network = place.instance(&nic.network.clone().ok_or("no managed network")?);
        let command = [
            "network",
            "list-leases",
            &network,
            "--project",
            place.project,
            "--format",
            "json",
        ];
        let output = read(&command).await.map_err(|err| err.to_string())?;
        let leases: Vec<Lease> = parse(&command, &output).map_err(|err| err.to_string())?;
        Ok(lease_address(&leases, &nic))
    }
}
